//! chmod/chown/utimes SEC-1.i cutover.
//!
//! Anchors the metadata-mutating `*at` syscalls (`fchmodat`,
//! `fchownat`, `utimensat`) on a parent dirfd and exposes the
//! `*_via_sandbox_or_fallback` adaptors plus the symlink-race-safe
//! [`secure_chmod_at`] that walks the parent through
//! [`crate::secure_open_dir`].

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use filetime::FileTime;

use super::lstat::single_component_leaf;

/// Issue `fchmodat(dirfd, name, mode, flags)`.
///
/// The leaf is resolved relative to `dirfd`. When `follow_symlinks` is
/// `false` the helper passes `AT_SYMLINK_NOFOLLOW` so a symlink at the
/// leaf is not chased into a different inode. On Linux the `chmod` on a
/// symlink is a no-op (kernels return `EOPNOTSUPP`) but `AT_SYMLINK_NOFOLLOW`
/// is still the correct flag because it ensures the kernel never resolves
/// the link first.
///
/// `name` must not contain an interior NUL byte; callers that pull names
/// from `Path::file_name` cannot trigger this.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `ENOENT` when `name` does not exist beneath `dirfd`.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `EPERM` when the caller is not the owner and is not privileged.
/// - `EOPNOTSUPP` on Linux when called on a symlink with
///   `AT_SYMLINK_NOFOLLOW`.
/// - `EINVAL` when `name` contains an interior NUL byte.
pub fn fchmodat(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    mode: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    use nix::sys::stat::{FchmodatFlags, Mode};
    let flags = if follow_symlinks {
        FchmodatFlags::FollowSymlink
    } else {
        FchmodatFlags::NoFollowSymlink
    };
    let mode = Mode::from_bits_retain(mode as libc::mode_t);
    Ok(nix::sys::stat::fchmodat(dirfd, name, mode, flags)?)
}

/// Issue `fchownat(dirfd, name, uid, gid, flags)`.
///
/// The leaf is resolved relative to `dirfd`. When `follow_symlinks` is
/// `false` the helper passes `AT_SYMLINK_NOFOLLOW` so the call has
/// `lchown(2)` semantics — the symlink itself is reowned rather than the
/// target it points at.
///
/// `uid` / `gid` of `u32::MAX` map to `(uid_t)-1` / `(gid_t)-1`, the
/// "leave unchanged" sentinel `fchownat(2)` recognises.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `ENOENT` when `name` does not exist beneath `dirfd`.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `EPERM` when the caller lacks `CAP_CHOWN` (Linux) or is not root
///   on a BSD/macOS target.
/// - `EINVAL` when `name` contains an interior NUL byte.
pub fn fchownat(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    uid: u32,
    gid: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    use nix::unistd::{Gid, Uid};
    let uid = Some(Uid::from_raw(uid));
    let gid = Some(Gid::from_raw(gid));
    Ok(nix::unistd::fchownat(
        dirfd,
        name,
        uid,
        gid,
        at_flags(follow_symlinks),
    )?)
}

/// Issue `utimensat(dirfd, name, [atime, mtime], flags)` with nanosecond
/// precision.
///
/// The leaf is resolved relative to `dirfd`. When `follow_symlinks` is
/// `false` the helper passes `AT_SYMLINK_NOFOLLOW`, matching the behaviour
/// of [`crate::set_path_times`] with `follow_symlinks` false.
///
/// Times are passed as [`filetime::FileTime`] for parity with the rest of
/// the metadata path which already standardises on that type.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `ENOENT` when `name` does not exist beneath `dirfd`.
/// - `EACCES` when the caller lacks permission and the times are not
///   `UTIME_OMIT`.
/// - `EINVAL` when `name` contains an interior NUL byte.
pub fn utimensat(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    atime: FileTime,
    mtime: FileTime,
    follow_symlinks: bool,
) -> io::Result<()> {
    utimensat_omit(dirfd, name, Some(atime), Some(mtime), follow_symlinks)
}

/// Chmod `link_path` through the destination sandbox.
///
/// When `sandbox` is `Some` and `link_path` is `dest_dir.join(relative_path)`,
/// the leaf is changed with `fchmodat` against its parent resolved beneath the
/// sandbox (the arms of `at_dest_leaf`), so a directory swapped for a symlink
/// anywhere above the leaf cannot redirect the chmod out of the tree. In every
/// other case the helper falls back to [`std::fs::set_permissions`].
///
/// `follow_symlinks` controls whether the anchored arm passes
/// `AT_SYMLINK_NOFOLLOW`. The fallback uses [`std::fs::set_permissions`]
/// regardless because the standard library has no `lchmod`-equivalent;
/// callers that need symlink-no-follow semantics on the fallback path
/// must short-circuit before reaching this helper.
///
/// upstream: rsync-3.5.1/syscall.c do_chmod_at()
///
/// # Errors
///
/// Surfaces the anchored `fchmodat` error, the confined walk's refusal, or
/// the [`std::fs::set_permissions`] error verbatim.
pub fn fchmodat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    link_path: &Path,
    mode: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    let chmod_at = |dirfd: BorrowedFd<'_>, name: &OsStr| {
        secure_chmod_at_dirfd(dirfd, name, mode, follow_symlinks)
    };
    if super::nested::at_dest_leaf(sandbox, dest_dir, relative_path, link_path, chmod_at)?.is_some()
    {
        return Ok(());
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(link_path, std::fs::Permissions::from_mode(mode))
}

/// Chmod `path` after walking its parent through [`secure_open_dir`].
///
/// Symlink-race-safe variant of [`std::fs::set_permissions`] that
/// mirrors upstream `syscall.c:do_chmod_at()` (rsync 3.4.3+). The parent
/// directory of `path` is opened with `openat2(RESOLVE_BENEATH |
/// RESOLVE_NO_SYMLINKS)` on Linux 5.6+ or `open(O_NOFOLLOW | O_DIRECTORY
/// | O_CLOEXEC)` elsewhere, then `fchmodat` is anchored on that dirfd
/// against the leaf basename. A symlink inserted into any parent
/// component of `path` causes the open to fail with `ELOOP` (or `EXDEV`
/// for `..` escapes under `openat2`), so a TOCTOU swap cannot redirect
/// the chmod to an attacker-chosen inode outside the carrier directory.
///
/// `follow_symlinks` selects the leaf arm, and neither arm follows a leaf
/// symlink: `true` chmods a file, directory or special entry as upstream's
/// `do_fchmodat_nofollow()` does, refusing a symlink leaf with `ELOOP`;
/// `false` passes `AT_SYMLINK_NOFOLLOW` to change a symlink's own mode.
///
/// Falls back to [`std::fs::set_permissions`] when `path` has no parent
/// component (root, single-component) - there is nothing to walk in that
/// case.
///
/// [`secure_open_dir`]: crate::secure_open_dir
///
/// # Errors
///
/// Surfaces either the [`secure_open_dir`](crate::secure_open_dir) error
/// or the [`fchmodat`] error verbatim. The notable security cases are
/// `ELOOP` (parent symlink), `EXDEV` (parent `..` escape under
/// `openat2`), and `ENOTDIR` (parent component is not a directory).
pub fn secure_chmod_at(path: &Path, mode: u32, follow_symlinks: bool) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => {
            use std::os::unix::fs::PermissionsExt;
            return std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
        }
    };
    let leaf = path
        .file_name()
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let dirfd = crate::secure_open_dir(parent)?;
    chmodat_with_chmod_setgid_semantics(dirfd.as_fd(), leaf, mode, follow_symlinks)
}

/// `fchmodat` with the set-group-ID semantics `chmod(2)` has on this platform.
///
/// Upstream reaches every mode change through `do_chmod()` -> `chmod(2)`
/// (syscall.c:900). oc anchors the same change on a walked parent dirfd for
/// symlink-race safety, which means it issues `fchmodat(2)` instead - and the
/// two syscalls do NOT agree about `S_ISGID` for an unprivileged caller.
///
/// MEASURED on macOS 26.5 (euid 501, caller owns the target), same inode and
/// same mode word for both calls:
///
/// | requested            | `chmod(2)`         | `fchmodat(2)` |
/// |----------------------|--------------------|---------------|
/// | `0755`               | -                  | ok            |
/// | `0755 \| S_ISUID`    | ok -> `04755`      | ok -> `04755` |
/// | `0755 \| S_ISGID`    | ok -> `00755`      | **EPERM**     |
/// | `0755 \| both`       | ok -> `04755`      | **EPERM**     |
///
/// So the kernel silently MASKS a set-group-ID bit it will not grant when the
/// request arrives through `chmod`, but REFUSES the identical request through
/// `fchmodat`. Linux masks on both, which is why this is not observable there.
///
/// Left unhandled, that turns `--chmod=a+s` into a fatal `EPERM` for an
/// ordinary user on macOS where upstream completes with exit 0 - measured
/// against the real rsync 3.5.0 binary, which leaves `drwsr-xr-x`.
///
/// This helper restores upstream's semantics WITHOUT giving up the anchor:
/// on refusal it retries the same anchored `fchmodat` once with `S_ISGID`
/// cleared, which is exactly the mode the platform's own `chmod` would have
/// applied. The retry cannot mask a genuine permission error - a caller that
/// does not own the target is refused for the setgid-free mode too, and that
/// error propagates.
///
/// upstream: rsync-3.5.1 syscall.c:1774 `do_chmod()` -> `chmod(2)`; rsync.c:806-818
/// `set_file_attrs()` treats the chmod result as fatal for a non-symlink, which
/// is why the refusal must not reach it.
fn chmodat_with_chmod_setgid_semantics(
    dirfd: BorrowedFd<'_>,
    leaf: &OsStr,
    mode: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    if follow_symlinks {
        return chmod_entry_nofollow(dirfd, leaf, mode);
    }
    fchmodat_nofollow_setgid_retry(dirfd, leaf, mode)
}

/// The set-group-ID bit, spelled as the POSIX-fixed literal: `libc::S_ISGID`
/// is `u16` on macOS but already `u32` on Linux, so neither `u32::from` nor
/// an `as` cast is lint-clean on both platforms.
const SETGID: u32 = 0o2000;

/// `fchmodat(AT_SYMLINK_NOFOLLOW)`, retried once without `S_ISGID` on `EPERM`
/// (see [`chmodat_with_chmod_setgid_semantics`] for the macOS measurement).
fn fchmodat_nofollow_setgid_retry(
    dirfd: BorrowedFd<'_>,
    leaf: &OsStr,
    mode: u32,
) -> io::Result<()> {
    match fchmodat(dirfd, leaf, mode, false) {
        Err(error) if error.raw_os_error() == Some(libc::EPERM) && mode & SETGID != 0 => {
            fchmodat(dirfd, leaf, mode & !SETGID, false)
        }
        other => other,
    }
}

/// Chmod a non-symlink leaf without ever following a symlink there.
///
/// Port of upstream `do_fchmodat_nofollow()`: `lstat` the leaf and refuse a
/// symlink with `ELOOP`; open a regular file, directory or (Linux only) FIFO
/// `O_NOFOLLOW` and `fchmod` the descriptor, so the mode lands on the inode
/// that was opened. An open that fails because the leaf was raced to a
/// symlink is refused; any other open failure (an unreadable file) falls
/// through to `fchmodat(AT_SYMLINK_NOFOLLOW)`. On Linux an unsupported
/// no-follow chmod tries raw `fchmodat2` and, failing that, warns and leaves
/// the mode unset rather than follow the leaf.
///
/// oc keeps its `S_ISGID` retry on the pathname calls, matching what the
/// descriptor path's `fchmod` already does on macOS.
///
/// upstream: rsync-3.5.2 syscall.c:1842 `do_fchmodat_nofollow()`
fn chmod_entry_nofollow(dirfd: BorrowedFd<'_>, leaf: &OsStr, mode: u32) -> io::Result<()> {
    use nix::fcntl::OFlag;
    use nix::sys::stat::Mode;

    let mode = mode & 0o7777;
    let st = super::metadata::fstatat_nofollow(dirfd, leaf)?;
    if st.is_symlink() {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    // POSIX-fixed `S_IFMT` / `S_IFIFO`, literal for the same reason as SETGID.
    let is_fifo = st.mode() & 0o170_000 == 0o010_000;
    // Never open a FIFO outside Linux: the descriptor would make this process
    // a reader and wake a blocked writer. upstream: syscall.c:1858-1890.
    if !cfg!(target_os = "linux") && is_fifo {
        return fchmodat_nofollow_setgid_retry(dirfd, leaf, mode);
    }
    if st.is_file() || st.is_dir() || is_fifo {
        let flags = OFlag::O_RDONLY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_NOCTTY
            | OFlag::O_CLOEXEC;
        match nix::fcntl::openat(dirfd, leaf, flags, Mode::empty()) {
            Ok(fd) => {
                let mode = Mode::from_bits_retain(mode as libc::mode_t);
                return Ok(nix::sys::stat::fchmod(&fd, mode)?);
            }
            Err(errno) if is_symlink_refusal(errno) => return Err(errno.into()),
            Err(_) => {}
        }
    }
    chmod_fallthrough(dirfd, leaf, mode)
}

/// The errno an `O_NOFOLLOW` open returns for a symlink: Linux and Solaris
/// `ELOOP`, FreeBSD `EMLINK`, NetBSD `EFTYPE`. upstream: syscall.c:1900-1912.
fn is_symlink_refusal(errno: nix::errno::Errno) -> bool {
    use nix::errno::Errno;
    #[cfg(any(target_os = "macos", target_os = "netbsd"))]
    if errno == Errno::EFTYPE {
        return true;
    }
    matches!(errno, Errno::ELOOP | Errno::EMLINK)
}

#[cfg(not(target_os = "linux"))]
fn chmod_fallthrough(dirfd: BorrowedFd<'_>, leaf: &OsStr, mode: u32) -> io::Result<()> {
    fchmodat_nofollow_setgid_retry(dirfd, leaf, mode)
}

/// Linux tail of `do_fchmodat_nofollow()`: a no-follow chmod the C library or
/// kernel cannot do is retried through `fchmodat2`, then skipped with
/// upstream's warning - never turned into a following chmod.
/// upstream: syscall.c:1921-1941
#[cfg(target_os = "linux")]
fn chmod_fallthrough(dirfd: BorrowedFd<'_>, leaf: &OsStr, mode: u32) -> io::Result<()> {
    let unsupported =
        |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS));
    match fchmodat_nofollow_setgid_retry(dirfd, leaf, mode) {
        Err(e) if unsupported(&e) => {}
        other => return other,
    }
    match fchmodat2_nofollow(dirfd, leaf, mode) {
        Err(e)
            if !matches!(
                e.raw_os_error(),
                Some(libc::ENOSYS | libc::EPERM | libc::ENOTSUP)
            ) =>
        {
            return Err(e);
        }
        Ok(()) => return Ok(()),
        Err(_) => {}
    }
    logging::emit_warning(format!(
        "do_chmod: no symlink-safe chmod for \"{}\"; mode not set",
        leaf.to_string_lossy()
    ));
    Ok(())
}

/// Raw `fchmodat2(dirfd, leaf, mode, AT_SYMLINK_NOFOLLOW)`, which neither
/// libc nor nix wraps where the C library predates it.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
fn fchmodat2_nofollow(dirfd: BorrowedFd<'_>, leaf: &OsStr, mode: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let name =
        CString::new(leaf.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: `dirfd` is a live borrowed descriptor and `name` a NUL-terminated
    // string that outlives the call; the kernel reads both and writes nothing.
    // nix 0.31 and libc expose no safe fchmodat2 wrapper.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::syscall(
            libc::SYS_fchmodat2,
            dirfd.as_raw_fd(),
            name.as_ptr(),
            mode,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// libc defines no `SYS_fchmodat2` for this architecture, so upstream's
/// `#ifdef SYS_fchmodat2` arm compiles out here too.
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "x86"))
))]
fn fchmodat2_nofollow(_dirfd: BorrowedFd<'_>, _leaf: &OsStr, _mode: u32) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

/// Chmod the single-component leaf `name` under an already-open parent dirfd.
///
/// Shared-dirfd variant of [`secure_chmod_at`]: the caller resolved `parent`
/// through the SAME [`secure_open_dir`](crate::secure_open_dir) walk that
/// [`secure_chmod_at`] performs internally, so the symlink-race confinement is
/// byte-identical - this only skips re-walking the parent when several metadata
/// attributes are applied to one file in a row (`fchownat`/`utimensat`/`fchmodat`
/// all anchored on one resolved parent instead of three). `name` must be a
/// single-component leaf beneath `parent`. Preserves the macOS set-group-ID
/// retry via `chmodat_with_chmod_setgid_semantics`.
///
/// # Errors
///
/// Surfaces the [`fchmodat`] error verbatim; see [`secure_chmod_at`] for the
/// notable security cases (they are guaranteed by the caller's identical walk).
pub fn secure_chmod_at_dirfd(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    mode: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    chmodat_with_chmod_setgid_semantics(parent, name, mode, follow_symlinks)
}

/// Change the mode of `path` the way upstream `do_chmod()` does.
///
/// `lchmod` is tried first, so a symlink is never followed where the platform
/// can change a mode without following (macOS). Only when it cannot
/// (`ENOTSUP`, `ENOSYS` - Linux refuses a symlink so) does a non-symlink fall
/// back to `chmod(2)`, which follows a final-component symlink; a symlink is
/// then left as it is. `mode` is the full `st_mode` word, file type included,
/// as upstream passes it.
///
/// upstream: rsync-3.5.2 syscall.c:1774 `do_chmod()`
///
/// # Errors
///
/// The `lchmod` errno, or the `chmod(2)` errno after the fallback.
pub fn chmod_path(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let bits = mode & 0o7777;
    match fchmodat(nix::fcntl::AT_FDCWD, path.as_os_str(), bits, false) {
        Err(e)
            if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS))
                && mode & 0o170_000 != 0o120_000 =>
        {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits))
        }
        other => other,
    }
}

/// Chown the single-component leaf `name` under an already-open parent dirfd.
///
/// Shared-dirfd variant of [`secure_chown_at`]; see [`secure_chmod_at_dirfd`]
/// for why sharing the resolved parent preserves confinement exactly. Uses the
/// libc `fchownat(2)` symbol (via [`fchownat`]) so `fakeroot`'s `LD_PRELOAD`
/// interposition observes the ownership change, identical to the anchored op in
/// [`secure_chown_at`].
///
/// # Errors
///
/// Surfaces the [`fchownat`] error verbatim.
pub fn secure_chown_at_dirfd(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    uid: u32,
    gid: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    fchownat(parent, name, uid, gid, follow_symlinks)
}

/// Set atime/mtime on the single-component leaf `name` under an already-open
/// parent dirfd, with `None` slots left unchanged (`UTIME_OMIT`).
///
/// Shared-dirfd variant of [`secure_utimes_at`]; see [`secure_chmod_at_dirfd`]
/// for why sharing the resolved parent preserves confinement exactly. The
/// syscall never opens the target inode, so a peerless FIFO cannot block it.
///
/// # Errors
///
/// Surfaces the underlying `utimensat(2)` error verbatim, or `EINVAL` when
/// `name` contains an interior NUL byte.
pub fn secure_utimes_at_dirfd(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    follow_symlinks: bool,
) -> io::Result<()> {
    utimensat_omit(parent, name, atime, mtime, follow_symlinks)
}

/// Path-based `chown(2)` / `lchown(2)` on `link_path` through the libc
/// symbol.
///
/// The no-sandbox fallback for the lchown-class cutover. Uses the libc
/// `chown`/`lchown` symbol (not a raw syscall) so `fakeroot`'s
/// `LD_PRELOAD` interposition observes the ownership change; a raw
/// syscall would bypass fakeroot and drop every file to `0:0` under an
/// unprivileged fakeroot session.
///
/// `follow_symlinks = false` selects `lchown` so a symlink leaf is
/// reowned rather than its target.
fn chown_path_libc(link_path: &Path, uid: u32, gid: u32, follow_symlinks: bool) -> io::Result<()> {
    let c_path = CString::new(link_path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY:
    // - `c_path.as_ptr()` is a valid NUL-terminated C string borrowed for
    //   the duration of the call.
    // - `uid as uid_t` / `gid as gid_t` are identity casts on every
    //   supported target (`uid_t` / `gid_t` are `u32`); `u32::MAX` maps to
    //   the `(uid_t)-1` / `(gid_t)-1` "leave unchanged" sentinel.
    // - Both `chown(2)` and `lchown(2)` are present on every supported
    //   Unix target.
    #[allow(unsafe_code)]
    let rc = unsafe {
        if follow_symlinks {
            libc::chown(c_path.as_ptr(), uid as libc::uid_t, gid as libc::gid_t)
        } else {
            libc::lchown(c_path.as_ptr(), uid as libc::uid_t, gid as libc::gid_t)
        }
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Chown `path` after walking its parent through
/// [`secure_open_dir`](crate::secure_open_dir).
///
/// Symlink-race-safe counterpart to a path-based `fchownat(AT_FDCWD,
/// path, ..., AT_SYMLINK_NOFOLLOW)`. `AT_SYMLINK_NOFOLLOW` only guards the
/// leaf component; a symlink swapped into any *ancestor* directory is
/// still followed, redirecting the chown to an attacker-chosen inode
/// outside the receiver's confinement. This helper mirrors
/// [`secure_chmod_at`]: the parent directory of `path` is opened with
/// `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` on Linux 5.6+ or
/// `open(O_NOFOLLOW | O_DIRECTORY | O_CLOEXEC)` elsewhere, then `fchownat`
/// is anchored on that dirfd against the leaf basename. A symlink inserted
/// into any parent component causes the open to fail with `ELOOP` (or
/// `EXDEV` for `..` escapes under `openat2`), so a TOCTOU swap cannot
/// redirect the chown.
///
/// `follow_symlinks` controls only the leaf: `false` passes
/// `AT_SYMLINK_NOFOLLOW` so a swap-to-symlink at the leaf is reowned
/// rather than chased into a different inode.
///
/// `uid` / `gid` of `u32::MAX` map to `(uid_t)-1` / `(gid_t)-1`, the
/// `fchownat(2)` "leave unchanged" sentinel.
///
/// Falls back to a path-based libc `chown`/`lchown` when `path` has no
/// parent component (single-component name in the cwd) - there is no
/// ancestor to walk in that case.
///
/// upstream: syscall.c `do_lchown()` moved under the module dirfd
/// (rsync 3.4.3+, CVE-2026-29518 fd-relative resolution).
///
/// # Errors
///
/// Surfaces either the [`secure_open_dir`](crate::secure_open_dir) error
/// or the [`fchownat`] error verbatim. The notable security cases are
/// `ELOOP` (parent symlink), `EXDEV` (parent `..` escape under
/// `openat2`), and `ENOTDIR` (parent component is not a directory).
pub fn secure_chown_at(path: &Path, uid: u32, gid: u32, follow_symlinks: bool) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => return chown_path_libc(path, uid, gid, follow_symlinks),
    };
    let leaf = path
        .file_name()
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let dirfd = crate::secure_open_dir(parent)?;
    fchownat(dirfd.as_fd(), leaf, uid, gid, follow_symlinks)
}

/// `AT_SYMLINK_NOFOLLOW` unless the leaf is to be followed.
fn at_flags(follow_symlinks: bool) -> nix::fcntl::AtFlags {
    if follow_symlinks {
        nix::fcntl::AtFlags::empty()
    } else {
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW
    }
}

/// A `utimensat` slot, with `None` mapped to `UTIME_OMIT` so the
/// corresponding timestamp is left unchanged.
fn omit_timespec(time: Option<FileTime>) -> nix::sys::time::TimeSpec {
    use nix::sys::time::TimeSpec;
    time.map_or(TimeSpec::UTIME_OMIT, |time| {
        TimeSpec::new(time.unix_seconds() as _, time.nanoseconds().into())
    })
}

/// Issue `utimensat(dirfd, name, [atime, mtime], flags)` where either
/// slot may be `None` (mapped to `UTIME_OMIT`).
fn utimensat_omit(
    dirfd: BorrowedFd<'_>,
    name: &(impl nix::NixPath + ?Sized),
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    follow_symlinks: bool,
) -> io::Result<()> {
    use nix::sys::stat::UtimensatFlags;
    let flags = if follow_symlinks {
        UtimensatFlags::FollowSymlink
    } else {
        UtimensatFlags::NoFollowSymlink
    };
    let (atime, mtime) = (omit_timespec(atime), omit_timespec(mtime));
    Ok(nix::sys::stat::utimensat(
        dirfd, name, &atime, &mtime, flags,
    )?)
}

/// Set atime/mtime on `path`, resolved against the working directory, with
/// `None` slots left unchanged (`UTIME_OMIT`).
///
/// The unanchored form behind [`crate::file_times::set_path_times`], for
/// callers that hold no parent directory descriptor.
pub(crate) fn utimensat_path(
    path: &Path,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    follow_symlinks: bool,
) -> io::Result<()> {
    utimensat_omit(nix::fcntl::AT_FDCWD, path, atime, mtime, follow_symlinks)
}

/// Set atime/mtime on `path` after walking its parent through
/// [`secure_open_dir`](crate::secure_open_dir), with `None` slots left
/// unchanged (`UTIME_OMIT`).
///
/// Symlink-race-safe counterpart to a path-based `utimensat(AT_FDCWD,
/// path, ...)`. Like [`secure_chown_at`] and [`secure_chmod_at`] the
/// parent directory is opened with strict resolution and the `utimensat`
/// is anchored on that dirfd, so a symlink swapped into any ancestor
/// component is rejected (`ELOOP` / `EXDEV`) before the timestamps are
/// written. The syscall never opens the target inode, so a peerless FIFO
/// cannot block the call.
///
/// `follow_symlinks = false` passes `AT_SYMLINK_NOFOLLOW`, matching
/// [`crate::set_path_times`] with `follow_symlinks` false; `true` follows a
/// symlink leaf, matching it with `follow_symlinks` true.
///
/// Falls back to a path-based `utimensat(AT_FDCWD, ...)` when `path` has
/// no parent component (single-component name in the cwd).
///
/// upstream: syscall.c `do_utime()`/`set_times()` under the module dirfd
/// (rsync 3.4.3+, CVE-2026-29518 fd-relative resolution).
///
/// # Errors
///
/// Surfaces either the [`secure_open_dir`](crate::secure_open_dir) error
/// or the underlying `utimensat(2)` error verbatim.
pub fn secure_utimes_at(
    path: &Path,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    follow_symlinks: bool,
) -> io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            let leaf = path
                .file_name()
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
            let dirfd = crate::secure_open_dir(parent)?;
            utimensat_omit(dirfd.as_fd(), leaf, atime, mtime, follow_symlinks)
        }
        _ => utimensat_omit(nix::fcntl::AT_FDCWD, path, atime, mtime, follow_symlinks),
    }
}

/// Issue `fchownat` against `link_path` when the `sandbox` root is the
/// immediate parent.
///
/// SEC-1.i adaptor for the lchown-class cutover. Behaves like
/// [`fchmodat_via_sandbox_or_fallback`] but reowns instead of rechmoding.
/// Pass `follow_symlinks = false` for `lchown` semantics so a swap-to-symlink
/// at the leaf cannot redirect the chown into an attacker-chosen target.
///
/// `uid` / `gid` of `u32::MAX` are interpreted as "leave unchanged" per
/// `fchownat(2)`'s `(uid_t)-1` / `(gid_t)-1` sentinel.
///
/// # Errors
///
/// Surfaces either the [`fchownat`] error or the underlying
/// [`rustix::fs::chownat`] error verbatim, depending on which path was
/// taken.
pub fn fchownat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    link_path: &Path,
    uid: u32,
    gid: u32,
    follow_symlinks: bool,
) -> io::Result<()> {
    if let Some(sandbox) = sandbox
        && let Some(leaf) = single_component_leaf(dest_dir, relative_path, link_path)
    {
        return fchownat(sandbox.current_dirfd(), leaf, uid, gid, follow_symlinks);
    }
    // Fallback uses the libc `chown`/`lchown` symbol so the no-sandbox
    // path preserves symlink-no-follow semantics that std does not
    // expose. Callers depending on the sandbox path picking up
    // AT_SYMLINK_NOFOLLOW still get matching behaviour on the fallback.
    chown_path_libc(link_path, uid, gid, follow_symlinks)
}

/// Set the times of `link_path` through the destination sandbox, leaving a
/// `None` slot unchanged (`UTIME_OMIT`).
///
/// When `sandbox` is `Some` and `link_path` is `dest_dir.join(relative_path)`,
/// the leaf is changed with `utimensat` against its parent resolved beneath
/// the sandbox (the arms of `at_dest_leaf`). In every other case the same
/// `utimensat` is issued against the path.
///
/// `follow_symlinks = false` passes `AT_SYMLINK_NOFOLLOW` on either arm.
///
/// upstream: rsync-3.5.1/syscall.c do_utimensat_at()
///
/// # Errors
///
/// Surfaces the `utimensat(2)` error or the confined walk's refusal
/// verbatim, or `EINVAL` when `link_path` contains an interior NUL byte.
pub fn utimensat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    link_path: &Path,
    atime: Option<FileTime>,
    mtime: Option<FileTime>,
    follow_symlinks: bool,
) -> io::Result<()> {
    let utimes_at = |dirfd: BorrowedFd<'_>, name: &OsStr| {
        secure_utimes_at_dirfd(dirfd, name, atime, mtime, follow_symlinks)
    };
    if super::nested::at_dest_leaf(sandbox, dest_dir, relative_path, link_path, utimes_at)?
        .is_some()
    {
        return Ok(());
    }
    utimensat_path(link_path, atime, mtime, follow_symlinks)
}

#[cfg(test)]
mod tests {
    /// `chmodat_with_chmod_setgid_semantics` spells the set-group-ID bit as a
    /// literal because `libc::S_ISGID` has a different width per platform. Pin
    /// the literal against libc so a wrong value cannot go unnoticed.
    ///
    /// Both sides widen to `u64`, which is a real conversion on every supported
    /// platform - comparing in `u32` would be a no-op cast on Linux.
    #[test]
    fn setgid_literal_matches_libc() {
        assert_eq!(u64::from(libc::S_ISGID), 0o2000);
    }
}
