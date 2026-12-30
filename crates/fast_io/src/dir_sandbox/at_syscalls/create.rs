//! create-class SEC-1.h cutover: `mkdirat`, `symlinkat`, `linkat`,
//! `mknodat`, `mkfifoat`.
//!
//! Each primitive anchors the new entry on a parent dirfd so a TOCTOU
//! swap on a mid-path component cannot redirect the create to an
//! attacker-chosen parent. The `*_via_sandbox_or_fallback` adaptors
//! pick the sandbox fast path for single-component leaves and fall back
//! to the path-based `std`/`fast_io` entry points otherwise.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::lstat::single_component_leaf;
use super::nested::{ParentAnchor, anchor_parent};

/// Issue `mkdirat(dirfd, name, mode)`.
///
/// The leaf is resolved relative to `dirfd`. `mkdirat(2)` creates the
/// new directory atomically beneath the dirfd, so a TOCTOU swap on a
/// mid-path component between the receiver's decide-to-create moment
/// and the syscall cannot redirect the create to an attacker-chosen
/// parent: the parent is pinned by the dirfd that was opened at
/// receiver setup.
///
/// `name` must not contain an interior NUL byte; callers that pull
/// names from `Path::file_name` cannot trigger this (paths cannot
/// contain NUL on Unix).
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `EEXIST` when `name` already exists beneath `dirfd`.
/// - `ENOENT` when an intermediate component of `name` is missing.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `EACCES` when the caller lacks write permission on `dirfd`.
/// - `EINVAL` when `name` contains an interior NUL byte.
pub fn mkdirat(dirfd: BorrowedFd<'_>, name: &OsStr, mode: u32) -> io::Result<()> {
    let mode = nix::sys::stat::Mode::from_bits_retain(mode as libc::mode_t);
    Ok(nix::sys::stat::mkdirat(dirfd, name, mode)?)
}

/// Issue `symlinkat(target, dirfd, name)`.
///
/// The link entry is created beneath `dirfd` so a TOCTOU swap on a
/// mid-path component cannot redirect the create to an attacker-chosen
/// parent. The link **target** string is written verbatim into the
/// symlink and is never resolved by `symlinkat(2)` itself: a malicious
/// or non-existent target is therefore not a TOCTOU concern for this
/// helper (the receiver decides whether to follow the link later).
///
/// `name` and `target` must not contain interior NUL bytes; callers
/// that pull names from `Path::file_name` cannot trigger this.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `EEXIST` when `name` already exists beneath `dirfd`.
/// - `ENOENT` when an intermediate component of `name` is missing.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `EACCES` when the caller lacks write permission on `dirfd`.
/// - `EINVAL` when `name` or `target` contains an interior NUL byte.
pub fn symlinkat(target: &Path, dirfd: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    Ok(nix::unistd::symlinkat(target, dirfd, name)?)
}

/// Issue `linkat(old_dirfd, old_name, new_dirfd, new_name, 0)`.
///
/// Both endpoints are resolved relative to their respective dirfds.
/// `flags == 0` means the source must not be a symlink (the standard
/// "follow nothing" hardlink semantics rsync uses; see `hlink.c`).
/// Pinning the new parent to `new_dirfd` closes the TOCTOU window
/// between leader-path resolution and link creation.
///
/// `old_name` and `new_name` must not contain interior NUL bytes;
/// callers that pull names from `Path::file_name` cannot trigger this.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `EEXIST` when `new_name` already exists beneath `new_dirfd`.
/// - `ENOENT` when `old_name` does not exist beneath `old_dirfd`, or
///   when an intermediate component of `new_name` is missing.
/// - `EXDEV` when the two paths resolve to different filesystems.
/// - `EPERM` when the underlying filesystem refuses hardlinks
///   (e.g., directories, or filesystems without hardlink support).
/// - `EACCES` when the caller lacks the required permissions.
/// - `EINVAL` when either name contains an interior NUL byte.
pub fn linkat(
    old_dirfd: BorrowedFd<'_>,
    old_name: &OsStr,
    new_dirfd: BorrowedFd<'_>,
    new_name: &OsStr,
) -> io::Result<()> {
    let flags = nix::fcntl::AtFlags::empty();
    Ok(nix::unistd::linkat(
        old_dirfd, old_name, new_dirfd, new_name, flags,
    )?)
}

/// Issue `mknodat(dirfd, name, mode, dev)`.
///
/// `mode` carries the file-type bits (`S_IFCHR`, `S_IFBLK`, `S_IFIFO`,
/// `S_IFSOCK`, `S_IFREG`) alongside the permission bits, exactly as
/// upstream's `do_mknod_at()` passes `file->mode` through. The leaf is
/// resolved relative to `dirfd` and `mknodat(2)` never follows a symlink
/// standing at it, so neither a mid-path swap nor a leaf plant can
/// redirect the new node.
///
/// This calls the platform C library's `mknodat` symbol rather than
/// issuing the raw syscall, matching the path-based `mknod()` this
/// module's callers came from: `fakeroot`/`fakeroot-ng` fake `CAP_MKNOD`
/// by `LD_PRELOAD`-interposing that symbol, and a raw syscall is never
/// intercepted. Upstream calls libc `mknodat()` for the same reason.
///
/// `name` must not contain an interior NUL byte; callers that pull names
/// from `Path::file_name` cannot trigger this.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `EEXIST` when `name` already exists beneath `dirfd`.
/// - `EPERM` when the caller lacks `CAP_MKNOD` for a device node.
/// - `EINVAL`/`EOPNOTSUPP` when the filesystem cannot materialise this
///   node type (sockets outside Linux; see [`mkfifoat`] for the FIFO
///   retry upstream performs on that failure).
/// - `EINVAL` when `name` contains an interior NUL byte (translated from
///   [`std::ffi::NulError`]).
///
/// upstream: syscall.c:4837-4845 do_mknod_at() - mknodat() on the walked parent
pub fn mknodat(dirfd: BorrowedFd<'_>, name: &OsStr, mode: u32, dev: u64) -> io::Result<()> {
    #[cfg(any(test, feature = "test-seams"))]
    if let Some(error) = crate::test_seams::mknodat_failure() {
        return Err(error);
    }
    let c_name =
        CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;

    // SAFETY:
    // - `dirfd.as_raw_fd()` returns the raw fd of a `BorrowedFd<'_>`
    //   whose lifetime is bound to the borrow and outlives the syscall.
    // - `c_name.as_ptr()` is a valid NUL-terminated C string borrowed
    //   for the duration of the call; the kernel does not retain the
    //   pointer past return.
    // - `mode` and `dev` are plain integers the kernel interprets; an
    //   unsupported combination is rejected with an errno, never UB.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::mknodat(
            dirfd.as_raw_fd(),
            c_name.as_ptr(),
            mode as libc::mode_t,
            dev as libc::dev_t,
        )
    };

    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Issue `mkfifoat(dirfd, name, mode)`.
///
/// The type-specific retry for the one node kind `mknodat(2)` cannot
/// always make: the BSDs, macOS and Solaris reject `S_IFIFO` there. The
/// capability is filesystem-dependent, so upstream decides it per call
/// rather than probing at build time, and the retry stays on the SAME
/// held dirfd so the confinement guarantee is unchanged.
///
/// `name` must not contain an interior NUL byte.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim, plus `EINVAL` when
/// `name` contains an interior NUL byte.
///
/// upstream: syscall.c:4847-4865 do_mknod_at() - the mkfifoat() retry
pub fn mkfifoat(dirfd: BorrowedFd<'_>, name: &OsStr, mode: u32) -> io::Result<()> {
    let c_name =
        CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;

    // SAFETY: same argument shape as `mknodat` above - a borrowed fd that
    // outlives the call, a NUL-terminated name the kernel does not retain,
    // and a mode the kernel validates itself.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::mkfifoat(dirfd.as_raw_fd(), c_name.as_ptr(), mode as libc::mode_t) };

    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Issue `mknodat` on the already-confined `dirfd`, then apply upstream's
/// per-type retry when the filesystem cannot make the node in a single call.
///
/// `dirfd` is a confined parent - a sandbox anchor or an ownership-walked
/// parent - and never `AT_FDCWD` except on the explicit `--insecure-links`
/// opt-out path. Because there is no dirfd-relative `bind(2)`, the socket arm
/// fails with `EOPNOTSUPP` rather than re-resolving a potentially unsafe parent
/// by path; a FIFO that `mknodat(2)` rejects (the BSDs, macOS, Solaris) is
/// retried with `mkfifoat` on the SAME dirfd so the confinement guarantee is
/// unchanged. The capability is filesystem-dependent, so the retry is decided
/// per call rather than probed at build time.
///
/// # Errors
///
/// The `mknodat(2)` / `mkfifoat(2)` errno verbatim, or `EOPNOTSUPP` for a
/// socket beneath a real dirfd.
///
/// upstream: syscall.c:4839-4867 do_mknod_at() - mknodat() then the per-call
/// mkfifoat() retry and the S_ISSOCK EOPNOTSUPP arm.
pub(crate) fn mknodat_with_retry(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    mode: u32,
    dev: u64,
) -> io::Result<()> {
    let Err(error) = mknodat(dirfd, name, mode, dev) else {
        return Ok(());
    };
    // Computed in `mode_t` space so the mask needs no cast to a concrete width:
    // `S_IFMT` is `u16` on Apple targets and `u32` on Linux.
    let node_type = (mode as libc::mode_t) & libc::S_IFMT;
    if node_type == libc::S_IFIFO {
        mkfifoat(dirfd, name, mode)
    } else if node_type == libc::S_IFSOCK {
        Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
    } else {
        Err(error)
    }
}

/// Write the `--fake-super` regular-file placeholder for a special node against
/// the confined `dirfd`.
///
/// Mirrors upstream's `am_root < 0` branch: the node's privileged metadata is
/// carried in a `%stat` xattr elsewhere, and the on-disk representation is an
/// inert `0600` regular file created relative to the verified parent so the
/// confinement guarantee does not depend on which representation is in use. The
/// leaf is unlinked first and re-created `O_EXCL | O_NOFOLLOW`: `unlinkat(2)`
/// never follows a terminal symlink and the create refuses one, so a planted
/// leaf cannot redirect the placeholder.
///
/// # Errors
///
/// The `unlinkat(2)` / `openat(2)` errno verbatim.
///
/// upstream: syscall.c:4830-4836 / 1336-1356 do_mknod_at() - the fake-super
/// placeholder created against the held dirfd.
pub(crate) fn fake_super_placeholder_at(dirfd: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    match super::unlinkat(dirfd, name, super::UnlinkFlags::File) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    super::openat(
        dirfd,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )
    .map(drop)
}

/// Create a special node - or its `--fake-super` placeholder - at `name`
/// beneath the confined `dirfd`.
///
/// `path_bind_allowed` tells whether rsync 3.5.2 would go on to bind a socket
/// by path here: a name without a parent, or the `--insecure-links` opt-out.
/// Such a socket keeps the `mknodat(2)` errno, so that the caller can report
/// it or bind the socket itself. Any other socket fails with `EOPNOTSUPP`.
///
/// upstream: syscall.c:4851-4865 do_mknod_at() - the S_ISSOCK arm
fn create_special_leaf(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    mode: u32,
    dev: u64,
    fake_super: bool,
    path_bind_allowed: bool,
) -> io::Result<()> {
    if fake_super {
        fake_super_placeholder_at(dirfd, name)
    } else if path_bind_allowed && (mode as libc::mode_t) & libc::S_IFMT == libc::S_IFSOCK {
        mknodat(dirfd, name, mode, dev)
    } else {
        mknodat_with_retry(dirfd, name, mode, dev)
    }
}

/// Issue `mkdirat` against `dir_path` when the `sandbox` root is the
/// immediate parent.
///
/// SEC-1.h adaptor for callers that already have an absolute path:
/// - When `sandbox` is `Some`, `dir_path` equals
///   `dest_dir.join(relative_path)`, and `relative_path` has a single
///   component, the helper resolves the leaf through the sandbox dirfd
///   so a mid-syscall symlink swap on the leaf cannot redirect the
///   create to an attacker-chosen parent.
/// - In every other case the helper applies upstream's three-arm
///   `do_mkdir_at()` contract to `dir_path` through
///   [`ConfinedFallback`](crate::ConfinedFallback), so a foreign-owned symlink
///   on the parent chain is refused instead of followed.
///
/// # Errors
///
/// Surfaces either the [`mkdirat`] error or, on the
/// [`ConfinedFallback`](crate::ConfinedFallback) tail, that op's error
/// verbatim - including the ownership walk's refusal.
pub fn mkdirat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    dir_path: &Path,
    mode: u32,
) -> io::Result<()> {
    if let Some(sandbox) = sandbox
        && let Some(leaf) = single_component_leaf(dest_dir, relative_path, dir_path)
    {
        return mkdirat(sandbox.current_dirfd(), leaf, mode);
    }
    if let ParentAnchor::Anchored { dirfd, name } =
        anchor_parent(sandbox, dest_dir, relative_path, dir_path)?
    {
        return mkdirat(dirfd.as_fd(), name, mode);
    }
    crate::ConfinedFallback::confined().mkdir_at(dir_path, mode)
}

/// Create every missing directory of the relative `path`, each beneath the
/// process cwd through the confined walk, as upstream's `make_path()` does for
/// a receiver that has not entered its destination yet.
///
/// [`make_path_beneath`] with the cwd as the anchor.
///
/// # Errors
///
/// As [`make_path_beneath`].
pub fn make_path_beneath_cwd(path: &Path, mode: u32) -> io::Result<()> {
    make_path_beneath(rustix::fs::CWD, path, mode)
}

/// Create every missing directory of the relative `path`, each beneath the
/// directory `anchor` holds through the confined walk.
///
/// Each new component is `mkdirat` against its parent, and that parent is
/// reached with the walk that follows an in-tree relative symlink and refuses
/// one that leaves the tree, such as an absolute target, with `ELOOP`. No
/// ownership is judged and no refusal line is printed: that is the
/// `secure_relpath_active()` arm of `do_mkdir_at()`, not the operator-path one.
///
/// # Upstream Reference
///
/// - `util1.c:232-267` `make_path()` - the deepest directory is
///   tried first and the walk climbs only on `ENOENT`, so the failure is the
///   errno of the deepest `do_mkdir_at()` that did not find a missing parent;
///   the missing components are then created top-down (util1.c:271-285).
/// - `syscall.c:2640-2666` `do_mkdir_at()` -
///   `secure_relative_dirfd(NULL, dirpath)` then `mkdirat()`.
/// - `syscall.c:3729-3733` `secure_relative_open()` - an
///   absolute path is `EINVAL`.
///
/// # Errors
///
/// `EINVAL` for an absolute `path`, the walk's `ELOOP` for an escaping
/// component, or the first `mkdirat` error other than `EEXIST` on an existing
/// directory (util1.c:245-247).
pub fn make_path_beneath(anchor: BorrowedFd<'_>, path: &Path, mode: u32) -> io::Result<()> {
    if path.is_absolute() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let names: Vec<&OsStr> = path.iter().collect();
    let mut present = names.len();
    while present > 0 {
        match mkdir_beneath(anchor, &names[..present], mode) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => present -= 1,
            Err(e) => return Err(e),
        }
    }
    for depth in present + 1..=names.len() {
        mkdir_beneath(anchor, &names[..depth], mode)?;
    }
    Ok(())
}

/// One `do_mkdir_at()` of `make_path()`: `mkdirat` the last of `names` against
/// its parent, reached by the walk beneath `anchor`. `EEXIST` on a directory
/// is success; on anything else it stays `EEXIST` (util1.c:245-247).
fn mkdir_beneath(anchor: BorrowedFd<'_>, names: &[&OsStr], mode: u32) -> io::Result<()> {
    let Some((leaf, parent)) = names.split_last() else {
        return Ok(());
    };
    let parent: std::path::PathBuf = parent.iter().collect();
    let dirfd = if parent.as_os_str().is_empty() {
        None
    } else {
        Some(walk_parent_beneath(anchor, &parent)?)
    };
    let at = dirfd.as_ref().map_or(anchor, AsFd::as_fd);
    match mkdirat(at, leaf, mode) {
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && rustix::fs::statat(at, *leaf, rustix::fs::AtFlags::empty())
                    .is_ok_and(|st| rustix::fs::FileType::from_raw_mode(st.st_mode).is_dir()) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// Walks to `parent` beneath `anchor` with the errno upstream's secure
/// relative walk reports: a non-directory as the last component is `ENOTDIR`,
/// one before it is `ELOOP`.
///
/// upstream: syscall.c:3759-3761 `secure_relative_open()` - an intermediate
/// component that fails to descend with `ENOTDIR` is reported as `ELOOP`.
fn walk_parent_beneath(anchor: BorrowedFd<'_>, parent: &Path) -> io::Result<std::os::fd::OwnedFd> {
    crate::dir_sandbox::walk_beneath(anchor, parent).map_err(|error| {
        let intermediate = error.raw_os_error() == Some(libc::ENOTDIR)
            && parent.parent().is_some_and(|above| {
                !above.as_os_str().is_empty()
                    && crate::dir_sandbox::walk_beneath(anchor, above)
                        .is_err_and(|e| e.raw_os_error() == Some(libc::ENOTDIR))
            });
        if intermediate {
            io::Error::from_raw_os_error(libc::ELOOP)
        } else {
            error
        }
    })
}

/// Open the directory `path` names beneath the directory `anchor` holds
/// through the confined walk, as a daemon serving an unchrooted module enters
/// a destination beneath the module root.
///
/// An in-tree relative symlink is followed; one that leaves the tree, such as
/// an absolute target, is refused with `ELOOP`. No ownership is judged and no
/// refusal line is printed. `.` components are skipped, so `.` itself opens
/// the anchor.
///
/// The anchor is the module root's own descriptor, never the process cwd: oc
/// does not `chdir()` into an unchrooted module, so a session is not tied to a
/// process-wide working directory another session could also be using.
///
/// # Upstream Reference
///
/// - `util1.c:1552-1568` `change_dir()` - the `am_daemon &&
///   (!am_chrooted || module_dirlen) && !symlink_optout_allowed()` arm,
///   `secure_relative_dirfd(NULL, dir)` then `fchdir()`.
/// - `syscall.c:3886-3893` - an absolute path or a `..`
///   component is `EINVAL`.
///
/// # Errors
///
/// `EINVAL` for an absolute path or a `..` component, `ELOOP` for an escape
/// or a non-directory before the last component, otherwise the walk's
/// `openat`/`readlinkat` errno.
pub fn open_dir_beneath(anchor: BorrowedFd<'_>, path: &Path) -> io::Result<std::os::fd::OwnedFd> {
    let relative = plain_relative(path)?;
    if relative.as_os_str().is_empty() {
        return rustix::fs::openat(
            anchor,
            ".",
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .map_err(io::Error::from);
    }
    walk_parent_beneath(anchor, &relative)
}

/// One `do_mkdir()` of the directory `path` names beneath the directory
/// `anchor` holds: its parent is reached through the confined walk first,
/// then the last component is `mkdirat` against it.
///
/// Deliberate deviation: upstream's `do_mkdir()` (`syscall.c:2588-2595`) is a
/// plain `mkdir()` that follows a parent symlink leaving the tree and makes
/// the directory outside it; only the `change_dir#2` that follows
/// (`main.c:890-894`) refuses it. Here the escape is refused with `ELOOP`
/// before anything is made. Every other parent failure is the walk's plain
/// errno, the one that `mkdir()` would have reported.
///
/// # Errors
///
/// `EINVAL` for an absolute path, a `..` component or no name; `ELOOP` for an
/// escaping parent; otherwise the walk's or the `mkdirat` errno.
pub fn create_dir_beneath(anchor: BorrowedFd<'_>, path: &Path, mode: u32) -> io::Result<()> {
    let relative = plain_relative(path)?;
    let Some(leaf) = relative.file_name() else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    let parent = relative
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| crate::dir_sandbox::walk_beneath(anchor, parent))
        .transpose()?;
    mkdirat(parent.as_ref().map_or(anchor, AsFd::as_fd), leaf, mode)
}

/// `path` as the plain names of a walk beneath an anchor, without `.`.
///
/// upstream: syscall.c:3886-3893 - an absolute path or a `..` component is
/// `EINVAL`.
fn plain_relative(path: &Path) -> io::Result<std::path::PathBuf> {
    let mut relative = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(name) => relative.push(name),
            std::path::Component::CurDir => {}
            _ => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        }
    }
    Ok(relative)
}

/// Create every missing directory of `dir_path`, which is
/// `dest_dir.join(relative_dir)`, beneath the `sandbox` root.
///
/// upstream `make_path()` (`util1.c:190-241`) issues `do_mkdir_at()` for each
/// missing prefix, so every component is created and entered relative to the
/// pinned destination, never re-resolved from the absolute path. Here:
/// - a directory the sandbox already holds is present, so nothing is issued;
/// - otherwise each component is `mkdirat` against its parent's descriptor
///   (an existing one is accepted) and entered with the sandbox walk, which
///   follows an in-tree directory symlink and refuses an escape;
/// - with no sandbox, or a `relative_dir` that is not plain names, each
///   ancestor goes through [`ConfinedFallback`](crate::ConfinedFallback)'s
///   three-arm `do_mkdir_at()` contract.
///
/// # Errors
///
/// The first `mkdirat` or walk error other than `EEXIST`, or the fallback's.
pub fn create_dir_all_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_dir: &Path,
    dir_path: &Path,
    mode: u32,
) -> io::Result<()> {
    let plain = relative_dir
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if let Some(sandbox) = sandbox
        && plain
        && dest_dir.join(relative_dir) == dir_path
    {
        if sandbox.held_parent(relative_dir).is_some() {
            return Ok(());
        }
        let mut held: Option<std::os::fd::OwnedFd> = None;
        for name in relative_dir {
            let parent = held
                .as_ref()
                .map_or_else(|| sandbox.current_dirfd(), AsFd::as_fd);
            match mkdirat(parent, name, mode) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
            held = Some(crate::dir_sandbox::walk_beneath(parent, Path::new(name))?);
        }
        return Ok(());
    }
    let mut missing: Vec<&Path> = dir_path.ancestors().take_while(|p| !p.is_dir()).collect();
    missing.reverse();
    for dir in missing {
        match crate::ConfinedFallback::confined().mkdir_at(dir, mode) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Issue `symlinkat` against `link_path` when the `sandbox` root is
/// the immediate parent.
///
/// SEC-1.h adaptor for callers that already have an absolute path:
/// - When `sandbox` is `Some`, `link_path` equals
///   `dest_dir.join(relative_path)`, and `relative_path` has a single
///   component, the helper resolves the leaf through the sandbox dirfd
///   so a mid-syscall symlink swap on the leaf cannot redirect the
///   create to an attacker-chosen parent.
/// - In every other case the helper applies upstream's three-arm
///   `do_symlink_at()` contract to `link_path` through
///   [`ConfinedFallback`](crate::ConfinedFallback), so a foreign-owned symlink
///   on the parent chain is refused instead of followed.
///
/// # Errors
///
/// Surfaces either the [`symlinkat`] error or, on the
/// [`ConfinedFallback`](crate::ConfinedFallback) tail, that op's error
/// verbatim - including the ownership walk's refusal.
pub fn symlinkat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    link_path: &Path,
    target: &Path,
) -> io::Result<()> {
    if let Some(sandbox) = sandbox
        && let Some(leaf) = single_component_leaf(dest_dir, relative_path, link_path)
    {
        return symlinkat(target, sandbox.current_dirfd(), leaf);
    }
    if let ParentAnchor::Anchored { dirfd, name } =
        anchor_parent(sandbox, dest_dir, relative_path, link_path)?
    {
        return symlinkat(target, dirfd.as_fd(), name);
    }
    crate::ConfinedFallback::confined().symlink_at(target, link_path)
}

/// Materialise a FIFO, socket or device node at `node_path` beneath a confined
/// parent dirfd, mirroring the every-type body of upstream's `do_mknod_at()`.
///
/// The receiver creates the special nodes named in the file list; a
/// path-based `mknod(2)` on `dest_dir.join(relative_path)` re-resolves every
/// parent component through the ambient namespace, so a parent flipped to a
/// symlink between the receiver's decide-to-create moment and the syscall
/// redirects the new node outside the transfer root. This adaptor closes that
/// window exactly as the sibling `*_via_sandbox_or_fallback` helpers do:
///
/// - `sandbox` present and `relative_path` a single component: create the leaf
///   against the sandbox dirfd.
/// - `relative_path` nested and its parent resolves beneath the sandbox anchor
///   (`openat2(RESOLVE_BENEATH)` on Linux, the `ds_descend` port elsewhere):
///   create the leaf against that parent dirfd.
/// - otherwise the walk beneath the pinned destination
///   ([`ConfinedFallback::transfer_relative`](crate::ConfinedFallback::transfer_relative)):
///   a symlink that leaves the destination is refused, whoever owns it.
///   There is deliberately no path from a walk *failure* to a plain full-path
///   `mknod` - a refusal that retries unconfined is not a refusal. The one
///   path-based create is arm 1, taken only under the explicit
///   `--insecure-links` opt-out, which is upstream's `return do_mknod(pathname)`.
///
/// `mode` carries the file-type bits (`S_IFIFO`, `S_IFSOCK`, `S_IFCHR`,
/// `S_IFBLK`) with the permission bits, exactly as upstream forwards
/// `file->mode`; `dev` is the device word (`0` for a FIFO or socket). `fake_super` selects the `0600` regular-file
/// placeholder, created against the SAME verified parent.
///
/// # Errors
///
/// The terminal `mknodat`/`mkfifoat`/`openat` errno, or the walk's
/// refusal (`ELOOP` / `EXDEV`). A nested socket that `mknodat(2)` cannot make
/// is `EOPNOTSUPP`; a top-level one keeps the `mknodat(2)` errno, because
/// upstream binds that one by path and the caller decides about it.
///
/// upstream: syscall.c:1886-1949 do_mknod_at() - the secure_relpath
/// arm (split parent + mknodat on the held dirfd), including the mkfifoat retry
/// and the S_ISSOCK EOPNOTSUPP refusal for a nested node.
pub fn mknodat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    node_path: &Path,
    mode: u32,
    dev: u64,
    fake_super: bool,
) -> io::Result<()> {
    if let Some(sandbox) = sandbox
        && let Some(leaf) = single_component_leaf(dest_dir, relative_path, node_path)
    {
        return create_special_leaf(sandbox.current_dirfd(), leaf, mode, dev, fake_super, true);
    }
    if let ParentAnchor::Anchored { dirfd, name } =
        anchor_parent(sandbox, dest_dir, relative_path, node_path)?
    {
        return create_special_leaf(dirfd.as_fd(), name, mode, dev, fake_super, false);
    }
    match crate::ConfinedFallback::transfer_relative().parent_at(node_path)? {
        Some((parent, leaf)) => create_special_leaf(
            parent.as_fd(),
            leaf.as_os_str(),
            mode,
            dev,
            fake_super,
            single_component_leaf(dest_dir, relative_path, node_path).is_some(),
        ),
        // Arm 1: the explicit `--insecure-links` opt-out, upstream's
        // `return do_mknod(pathname)`; the caller supplies the path-based op,
        // exactly as upstream's `dfd >= 0 ? ..._atfd(...) : ...(fname)` ternary.
        None => create_special_leaf(
            rustix::fs::CWD,
            node_path.as_os_str(),
            mode,
            dev,
            fake_super,
            true,
        ),
    }
}

/// How a `--link-dest` hard link resolves its two parents, chosen the way
/// rsync 3.5.2 chooses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkDestArm {
    /// A non-daemon receiver: both parents through the ownership walk, which
    /// follows a symlink owned by uid 0 or the euid and refuses any other.
    /// Under the opt-out the walk resolves nothing and the link is made by
    /// path, as `do_link()`.
    OwnerWalk,
    /// A daemon receiver: the new name anchored beneath the module.
    ModuleAnchored,
}

/// The arm [`link_dest_via_sandbox_or_fallback`] takes for this session.
///
/// upstream: generator.c:1449-1455 sets `operator_path_resolve` from `op = !am_daemon`
/// around `hard_link_one()`; syscall.c:1571-1572 returns `do_link()` under the
/// operator arm when `symlink_optout_allowed()`, which the ownership walk's
/// resolver mirrors by resolving no parent.
#[must_use]
pub fn link_dest_arm() -> LinkDestArm {
    if crate::confinement::session_is_daemon() {
        LinkDestArm::ModuleAnchored
    } else {
        LinkDestArm::OwnerWalk
    }
}

/// Hard-links the alternate-basis file `basis_path` to `new_path` beneath
/// `dest_dir`, resolving both parents as rsync 3.5.2's `do_link_at()` does
/// for the arm [`link_dest_arm`] picks.
///
/// upstream: syscall.c:1547-1707 `do_link_at()` - `owner_walk_parent()` on
/// both sides under `operator_path_resolve`, else each parent through
/// `secure_relative_open()`.
///
/// # Errors
///
/// The `linkat(2)` error, or the walk's refusal (`ELOOP` for a symlink the
/// arm does not trust).
pub fn link_dest_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    basis_path: &Path,
    dest_dir: &Path,
    new_relative: &Path,
    new_path: &Path,
) -> io::Result<()> {
    match link_dest_arm() {
        LinkDestArm::OwnerWalk => {
            link_between_parents(crate::ConfinedFallback::confined(), basis_path, new_path)
        }
        LinkDestArm::ModuleAnchored => match sandbox {
            Some(_) => linkat_via_sandbox_or_fallback(
                sandbox,
                basis_path,
                dest_dir,
                new_relative,
                new_path,
            ),
            None => link_between_parents(
                crate::ConfinedFallback::transfer_relative(),
                basis_path,
                new_path,
            ),
        },
    }
}

/// Hard-links `old_path` to `new_path`, both named by the transfer.
///
/// A parent beneath the pinned destination is resolved without leaving it, any
/// other through the ownership walk. Directories of the destination are held for
/// the next link.
///
/// upstream: rsync 3.5.3 syscall.c `do_link_at_from()` with
/// `operator_path_resolve` clear, as hlink.c `hard_link_one()` calls it.
///
/// # Errors
///
/// The `linkat(2)` error, or the walk's refusal (`ELOOP`).
pub fn link_transfer_relative(old_path: &Path, new_path: &Path) -> io::Result<()> {
    if let Some(linked) = crate::destination_at::link_held(old_path, new_path) {
        return linked;
    }
    link_between_parents(
        crate::ConfinedFallback::transfer_relative(),
        old_path,
        new_path,
    )
}

/// `linkat()` between the parents `walk` resolves for each side; a side the
/// walk leaves unconfined is named from the working directory.
fn link_between_parents(
    walk: crate::ConfinedFallback,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<()> {
    let old_parent = walk.parent_at(old_path)?;
    let new_parent = walk.parent_at(new_path)?;
    let (old_fd, old_name) = match &old_parent {
        Some((fd, leaf)) => (fd.as_fd(), leaf.as_os_str()),
        None => (rustix::fs::CWD, old_path.as_os_str()),
    };
    let (new_fd, new_name) = match &new_parent {
        Some((fd, leaf)) => (fd.as_fd(), leaf.as_os_str()),
        None => (rustix::fs::CWD, new_path.as_os_str()),
    };
    linkat(old_fd, old_name, new_fd, new_name)
}

/// Issue `linkat` against `new_path` when the `sandbox` root is the
/// immediate parent of the new entry.
///
/// SEC-1.h adaptor for hardlink follower creation:
/// - When `sandbox` is `Some`, `new_path` equals
///   `dest_dir.join(new_relative)`, and `new_relative` has a single
///   component, the helper anchors the **new** endpoint on the
///   sandbox dirfd so a mid-syscall symlink swap on the follower's
///   parent cannot redirect the create to an attacker-chosen
///   directory. The **old** (leader) endpoint stays on `AT_FDCWD`:
///   the leader path is tracked by the receiver-managed
///   `HardlinkApplyTracker`, may live under a different parent than
///   `dest_dir` for cross-segment hardlinks, and SEC-1 explicitly
///   limits this cutover to single-component leaves under
///   `dest_dir`.
/// - In every other case the helper falls back to
///   [`fast_io::hard_link`](crate::hard_link), a direct `linkat(2)`
///   syscall that preserves [`std::fs::hard_link`] error semantics
///   (`EXDEV`, `EPERM`, ...).
///
/// # Errors
///
/// Surfaces either the [`linkat`] error or the
/// [`fast_io::hard_link`](crate::hard_link) error verbatim, depending
/// on which path was taken.
pub fn linkat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    leader_path: &Path,
    dest_dir: &Path,
    new_relative: &Path,
    new_path: &Path,
) -> io::Result<()> {
    let Some(sandbox) = sandbox else {
        return crate::hard_link(leader_path, new_path);
    };
    // The leader is named beneath the sandbox root when it lies inside the
    // destination, which spares the kernel the walk from `/` for every link
    // and ties the lookup to the pinned root. It is resolved as the absolute
    // path was - intermediate symlinks followed, the final name not - and a
    // leader outside the destination stays on `AT_FDCWD`.
    let (old_dirfd, old_name): (libc::c_int, &OsStr) = match leader_beneath(dest_dir, leader_path) {
        Some(relative) => (sandbox.current_dirfd().as_raw_fd(), relative.as_os_str()),
        None => (libc::AT_FDCWD, leader_path.as_os_str()),
    };
    let leader_c = CString::new(old_name.as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let link_into = |new_dirfd: BorrowedFd<'_>, leaf: &OsStr| -> io::Result<()> {
        let new_c = CString::new(leaf.as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY:
        // - `old_dirfd` is `AT_FDCWD` or the sandbox's descriptor and
        //   `new_dirfd` is borrowed from its owner; both outlive the syscall.
        // - Both C strings are valid NUL-terminated and borrowed for the
        //   duration of the call.
        // - `flags == 0` matches the standard rsync hardlink shape.
        #[allow(unsafe_code)]
        let rc = unsafe {
            libc::linkat(
                old_dirfd,
                leader_c.as_ptr(),
                new_dirfd.as_raw_fd(),
                new_c.as_ptr(),
                0,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    if let Some(leaf) = single_component_leaf(dest_dir, new_relative, new_path) {
        return link_into(sandbox.current_dirfd(), leaf);
    }
    // Consecutive followers in one directory share the held parent instead
    // of opening it once each. A failure through it is not final: the held
    // descriptor is dropped and the link is tried again through a fresh
    // `RESOLVE_BENEATH` open, whose verdict is the one reported.
    if let Some((parent, leaf)) = held_parent_and_leaf(sandbox, dest_dir, new_relative, new_path) {
        if link_into(parent.as_fd(), leaf).is_ok() {
            return Ok(());
        }
        sandbox.release_held_parent();
    }
    if let ParentAnchor::Anchored { dirfd, name } =
        anchor_parent(Some(sandbox), dest_dir, new_relative, new_path)?
    {
        return link_into(dirfd.as_fd(), name);
    }
    crate::hard_link(leader_path, new_path)
}

/// The held descriptor for `new_relative`'s parent and the leaf name, when
/// `new_path` is `dest_dir` joined with a multi-component `new_relative` and
/// [`DirSandbox::held_parent`](crate::dir_sandbox::DirSandbox::held_parent)
/// reaches the parent.
fn held_parent_and_leaf<'a>(
    sandbox: &crate::dir_sandbox::DirSandbox,
    dest_dir: &Path,
    new_relative: &'a Path,
    new_path: &Path,
) -> Option<(std::sync::Arc<std::os::fd::OwnedFd>, &'a OsStr)> {
    let parent = new_relative.parent()?;
    let leaf = new_relative.file_name()?;
    if parent.as_os_str().is_empty() || dest_dir.join(new_relative) != new_path {
        return None;
    }
    Some((sandbox.held_parent(parent)?, leaf))
}

/// `leader_path` relative to `dest_dir`, when it lies inside it and every
/// remaining component is a plain name.
fn leader_beneath<'a>(dest_dir: &Path, leader_path: &'a Path) -> Option<&'a Path> {
    let relative = leader_path.strip_prefix(dest_dir).ok()?;
    let plain = relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    (plain && !relative.as_os_str().is_empty()).then_some(relative)
}

/// Publish an anonymous `O_TMPFILE` inode at `dest`, confining `dest`'s parent
/// beneath `root`.
///
/// This is the `linkat(2)` counterpart of
/// [`confined_rename`](super::rename::confined_rename). The `O_TMPFILE` write
/// strategy stages the payload in an unnamed inode and gives it a name only at
/// commit, so `linkat` - not `rename` - is the operation that publishes the
/// file. It therefore needs the same confinement: without it a destination
/// parent flipped to a symlink between the decision to commit and the syscall
/// redirects the transferred file outside the tree, which is the escape
/// upstream's `rename-fullpath-symlink-race` test demonstrates.
///
/// Only the destination is anchored. The source is the `/proc/self/fd/N` magic
/// link naming the staged inode - not a tree path - and `AT_SYMLINK_FOLLOW` is
/// required for the kernel to resolve it, so confining it is meaningless.
///
/// # Upstream Reference
///
/// - `syscall.c:1709` `do_link_at()` - resolves the parent of each
///   side and issues `linkat` against the resulting dirfd.
/// - `syscall.c:3506` `ds_descend()` - the per-component walk that
///   refuses an absolute symlink target.
///
/// # Errors
///
/// - `ELOOP` when a component of the destination parent is a refused symlink
///   or a climb above `root`. Deliberately **not** `EXDEV`, which callers treat
///   as cross-device and answer with a copy+remove fallback.
/// - Otherwise the `linkat(2)` errno verbatim, including `EEXIST` when `dest`
///   already exists and a genuine `EXDEV`.
#[cfg(unix)]
pub fn confined_link_anonymous(staged: BorrowedFd<'_>, root: &Path, dest: &Path) -> io::Result<()> {
    use super::rename::anchor_confined_endpoint;

    let proc_path = format!("/proc/self/fd/{}", staged.as_raw_fd());
    let c_old = CString::new(proc_path).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;

    let endpoint = anchor_confined_endpoint(root, dest)?;
    let (new_dirfd, new_name) = endpoint.resolved();
    let c_new = CString::new(new_name.as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;

    // SAFETY:
    // - `c_old`/`c_new` are valid NUL-terminated C strings borrowed for the
    //   duration of the call; the kernel does not retain the pointers.
    // - `new_dirfd` is either the walked parent (kept open by `endpoint`) or
    //   `AT_FDCWD`; both outlive the syscall.
    // - `AT_SYMLINK_FOLLOW` is required so the kernel resolves the
    //   `/proc/self/fd/N` magic link to the staged inode.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            c_old.as_ptr(),
            new_dirfd.as_raw_fd(),
            c_new.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };

    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Create `dest` exclusively, with its parent confined beneath `root`.
///
/// This is the direct-write counterpart of [`confined_rename`](super::confined_rename)
/// and [`confined_link_anonymous`]: the parent is resolved by the same
/// per-component walk through `anchor_confined_endpoint`, then the leaf is
/// created with `O_CREAT | O_EXCL | O_NOFOLLOW` relative to that dirfd. A
/// destination parent flipped to a symlink between the decision to write and
/// the create therefore cannot redirect the new file out of the tree.
///
/// Upstream never needs this primitive because `receiver.c` always stages into
/// a `.name.XXXXXX` temp and commits with a rename, so its confinement comes
/// from `do_rename_at()`. oc's direct-write strategy skips that staging as an
/// optimisation for a not-yet-existing destination, which drops the invariant
/// unless the create is confined here.
///
/// `O_EXCL` is retained from the unconfined path: it is what makes a
/// concurrent writer lose the race with `EEXIST` rather than silently share
/// the file. The creation mode is `0o666` for the same reason - that is what
/// `std::fs::OpenOptions` passes, so confining the create does not also change
/// the mode a `--no-perms` copy leaves behind.
///
/// # Upstream Reference
///
/// - `syscall.c:3506` `ds_descend()` - the per-component walk.
/// - `rsync-3.5.1/receiver.c` - upstream's always-stage-then-rename shape.
///
/// # Errors
///
/// - `ELOOP` when a parent component is a refused symlink (an absolute target,
///   or one climbing above the anchor). Deliberately not `EXDEV`, which
///   callers treat as cross-device and retry by another route.
/// - `EEXIST` when `dest` already exists.
/// - Otherwise the underlying `openat(2)` error verbatim.
pub fn confined_create_new(root: &Path, dest: &Path) -> io::Result<std::fs::File> {
    use super::rename::anchor_confined_endpoint;

    let endpoint = anchor_confined_endpoint(root, dest)?;
    let (dirfd, name) = endpoint.resolved();
    Ok(std::fs::File::from(open_create_new(dirfd, name)?))
}

/// `openat(dirfd, name, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0666)`:
/// a fresh regular file that cannot land on an existing name or a symlink.
pub(super) fn open_create_new(
    dirfd: BorrowedFd<'_>,
    name: &(impl nix::NixPath + ?Sized),
) -> io::Result<std::os::fd::OwnedFd> {
    use nix::{fcntl::OFlag, sys::stat::Mode};
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mode = Mode::from_bits_retain(0o666);
    Ok(nix::fcntl::openat(dirfd, name, flags, mode)?)
}
