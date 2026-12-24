//! open/readlink SEC-1.s cutover: `openat`, `readlinkat`, and their
//! `*_via_sandbox_or_fallback` adaptors.
//!
//! [`openat`] returns an owned [`File`] resolved relative to a parent
//! dirfd; callers pass `O_NOFOLLOW` to refuse a terminal symlink swap.
//! [`readlinkat`] reads a symlink target without following it. The
//! fallback paths translate the libc `O_*` bits the stdlib exposes onto
//! [`std::fs::OpenOptions`] / [`std::fs::read_link`].

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};

use super::lstat::single_component_leaf;
use super::nested::{ParentAnchor, anchor_parent};

/// Issue `openat(dirfd, name, flags, mode)` and return the resulting
/// [`File`].
///
/// The leaf is resolved relative to `dirfd`. The caller chooses `flags`;
/// pass `libc::O_NOFOLLOW` to refuse a terminal symlink swap on `name`.
/// `mode` is consulted by the kernel only when `flags` includes
/// `O_CREAT` (otherwise it is ignored) and is interpreted as the
/// requested permission bits with the active umask applied.
///
/// `name` must not contain an interior NUL byte; callers that pull names
/// from `Path::file_name` cannot trigger this (paths cannot contain NUL
/// on Unix).
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `ENOENT` when `name` does not exist beneath `dirfd` and `O_CREAT`
///   is absent from `flags`.
/// - `EEXIST` when `O_CREAT | O_EXCL` is set and `name` already exists.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `ELOOP` when `flags` includes `O_NOFOLLOW` and `name` is a symlink.
/// - `EACCES` when the caller lacks the required permissions on `dirfd`.
/// - `EINVAL` when `name` contains an interior NUL byte.
pub fn openat(dirfd: BorrowedFd<'_>, name: &OsStr, flags: i32, mode: u32) -> io::Result<File> {
    use nix::{fcntl::OFlag, sys::stat::Mode};
    let mode = Mode::from_bits_retain(mode as libc::mode_t);
    let fd = nix::fcntl::openat(dirfd, name, OFlag::from_bits_retain(flags), mode)?;
    Ok(File::from(fd))
}

/// Issue `openat` against `link_path` when the `sandbox` root is the
/// immediate parent.
///
/// SEC-1.s adaptor for callers that already have an absolute path:
/// - When `sandbox` is `Some`, `link_path` equals
///   `dest_dir.join(relative_path)`, and `relative_path` has a single
///   component, the helper resolves the leaf through the sandbox dirfd
///   so a mid-syscall symlink swap on the leaf cannot redirect the
///   open to an attacker-chosen inode.
/// - For a longer `relative_path` the parent is resolved beneath the sandbox
///   dirfd. A symlink that stays inside is followed; one that leaves is
///   refused, whoever owns it.
/// - Without a sandbox the parent is resolved beneath the pinned destination
///   ([`ConfinedFallback::transfer_relative`](crate::ConfinedFallback::transfer_relative)),
///   with the same refusals. Under the `--insecure-links` opt-out it is a
///   plain open.
///
/// That tail used to translate the flag word onto [`std::fs::OpenOptions`],
/// which cannot express `O_NOFOLLOW` or `O_DIRECTORY` and dropped them
/// silently - so a caller asking not to follow the leaf was given a following
/// open and no error. `ConfinedFallback::open_at` issues a real `openat(2)`,
/// which honours the whole flag word on both arms, and on arm 2 adds
/// `O_NOFOLLOW` the way upstream does
/// (`rsync-3.5.2/syscall.c:1727`).
///
/// Typical temp-file creation passes
/// `flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW`,
/// `mode = 0o600`; inplace-destination opens pass
/// `flags = libc::O_RDWR | libc::O_NOFOLLOW`, `mode = 0`. The exact
/// bitmask is left to the caller for flexibility.
///
/// # Errors
///
/// Surfaces either the [`openat`] error or, on the
/// [`ConfinedFallback`](crate::ConfinedFallback) tail, that op's error
/// verbatim: `ELOOP` when the parent lies behind a symlink that leaves the
/// destination, and when the leaf is a symlink.
///
/// upstream: syscall.c:1007-1053 `do_symlink_at()` - the `--fake-super` file is
/// opened in the directory `secure_relative_dirfd()` returned.
pub fn openat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    link_path: &Path,
    flags: i32,
    mode: u32,
) -> io::Result<File> {
    if let Some(sandbox) = sandbox
        && let Some(leaf) = single_component_leaf(dest_dir, relative_path, link_path)
    {
        return openat(sandbox.current_dirfd(), leaf, flags, mode);
    }
    // A nested path in a directory the sandbox already holds opens against
    // that descriptor instead of walking the whole path again. The leaf gets
    // `O_NOFOLLOW` as the confined arm below gives it; any failure goes to
    // that arm, whose verdict is the one reported.
    // upstream: rsync-3.5.2/syscall.c:3926 held_dfd_for() + do_mkstemp_atfd().
    if let Some(sandbox) = sandbox
        && let Some((dirfd, leaf)) =
            super::nested::held_leaf(sandbox, dest_dir, relative_path, link_path)
    {
        match openat(dirfd.as_fd(), leaf, flags | libc::O_NOFOLLOW, mode) {
            Ok(file) => return Ok(file),
            Err(_) => sandbox.release_held_parent(),
        }
    }
    if let ParentAnchor::Anchored { dirfd, name } =
        anchor_parent(sandbox, dest_dir, relative_path, link_path)?
    {
        return openat(dirfd.as_fd(), name, flags | libc::O_NOFOLLOW, mode);
    }
    crate::ConfinedFallback::transfer_relative().open_at(link_path, flags, mode)
}

/// Open a delta basis beneath the destination sandbox and require it to be
/// a regular file.
///
/// The parent resolves through the held, single-component or anchored arms
/// shared with the other `*_via_sandbox_or_fallback` adaptors, and the leaf
/// opens with `O_NOFOLLOW | O_NONBLOCK`, so neither a swapped parent nor a
/// planted leaf symlink can select a file outside the tree. Without a
/// sandbox, or for a path outside `dest_dir`, it falls back to
/// [`open_basis_nofollow`](crate::open_basis_nofollow).
///
/// upstream: rsync-3.5.2/receiver.c:1086-1093 - a basis in the entry's own
/// directory opens via `held_dfd_for()` + `do_open_atfd()`.
///
/// # Errors
///
/// Surfaces the open error, `ELOOP` for a leaf symlink, the confined walk's
/// refusal, or `InvalidInput` when the basis is not a regular file.
pub fn open_basis_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    full_path: &Path,
) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    match super::nested::at_dest_leaf(
        sandbox,
        dest_dir,
        relative_path,
        full_path,
        |dirfd, leaf| openat(dirfd, leaf, flags, 0),
    )? {
        Some(file) => crate::nofollow_open::require_regular_basis(file),
        None => crate::open_basis_nofollow(full_path),
    }
}

/// Open an existing destination entry for writing beneath the destination
/// sandbox, refusing a leaf symlink.
///
/// Serves the receiver's post-transfer truncate and hole punch and its
/// `--write-devices` target. Without a sandbox, or for a path outside
/// `dest_dir`, it opens `full_path` for writing by path.
///
/// upstream: rsync-3.5.2/syscall.c:3926-3939 held_dfd_for()
///
/// # Errors
///
/// Surfaces the open error, `ELOOP` for a leaf symlink, or the confined
/// walk's refusal.
pub fn open_write_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    full_path: &Path,
) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    match super::nested::at_dest_leaf(
        sandbox,
        dest_dir,
        relative_path,
        full_path,
        |dirfd, leaf| openat(dirfd, leaf, flags, 0),
    )? {
        Some(file) => Ok(file),
        None => std::fs::OpenOptions::new().write(true).open(full_path),
    }
}

/// Create a new destination entry beneath the destination sandbox, refusing
/// an existing name and a leaf symlink.
///
/// The parent resolves through the root, the held directory or the anchored
/// walk the other `*_via_sandbox_or_fallback` helpers share, so a parent
/// swapped for a symlink to an absolute path, or one climbing above the
/// destination, is refused whoever owns it. Without a sandbox, or for a path
/// outside `dest_dir`, the parent is resolved by
/// [`ConfinedFallback::transfer_relative`](crate::ConfinedFallback::transfer_relative).
///
/// upstream: rsync-3.5.2/receiver.c:441-451 `open_tmpfile()` -
/// `held_dfd_for()` + `do_mkstemp_atfd()`, else `secure_mkstemp()`, whose
/// transfer-path arm takes the parent from `secure_relative_dirfd()`
/// (syscall.c:3606-3660).
///
/// # Errors
///
/// `EEXIST` when the name exists, `ELOOP` or `EXDEV` when the walk refuses a
/// component or the leaf is a symlink, otherwise the open error.
pub fn create_new_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    full_path: &Path,
    mode: u32,
) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    match super::nested::at_dest_leaf(
        sandbox,
        dest_dir,
        relative_path,
        full_path,
        |dirfd, leaf| openat(dirfd, leaf, flags, mode),
    )? {
        Some(file) => Ok(file),
        None => crate::ConfinedFallback::transfer_relative().open_at(full_path, flags, mode),
    }
}

/// Open an in-place output beneath the destination sandbox.
///
/// Every arm of the chain - the `O_CREAT` open, the `protected_regular` retry
/// and the read-only recovery's probe and reopen - resolves the leaf with
/// `O_NOFOLLOW` against the same held, single-component or anchored parent, so
/// an `EACCES` never hands the retry to a path resolver a swapped parent could
/// redirect. Without a sandbox, or for a path outside `dest_dir`, it runs the
/// path-based chain of [`open_inplace_output`](crate::open_inplace_output).
///
/// upstream: rsync-3.5.2/receiver.c:1212-1241 - `secure_recv_open()` and its
/// `EACCES` recovery arms, all through the same resolver.
///
/// # Errors
///
/// Surfaces the last anchored arm's error, or the path chain's error.
pub fn open_inplace_output_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    full_path: &Path,
    truncate: bool,
) -> io::Result<File> {
    let mut write_flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    if truncate {
        write_flags |= libc::O_TRUNC;
    }
    let anchored = super::nested::at_dest_leaf(
        sandbox,
        dest_dir,
        relative_path,
        full_path,
        |dirfd, leaf| {
            crate::inplace_open::inplace_chain(
                |create| {
                    let create = if create { libc::O_CREAT } else { 0 };
                    // upstream: receiver.c:1222 - created 0600 until
                    // set_file_attrs() applies the final mode.
                    openat(dirfd, leaf, write_flags | create, 0o600)
                },
                || {
                    openat(
                        dirfd,
                        leaf,
                        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        0,
                    )
                },
            )
        },
    )?;
    match anchored {
        Some(file) => Ok(file),
        None => crate::open_inplace_output(full_path, truncate, crate::InplaceResolution::Direct),
    }
}

/// Issue `readlinkat(dirfd, name, buf, size)` and return the link
/// target as a [`PathBuf`].
///
/// The leaf is resolved relative to `dirfd`. `readlinkat(2)` never
/// follows the terminal symlink (it reads the contents of the link
/// itself), so a TOCTOU swap on the leaf cannot redirect the call to a
/// different inode.
///
/// `name` must not contain an interior NUL byte; callers that pull
/// names from `Path::file_name` cannot trigger this.
///
/// # Errors
///
/// Surfaces the underlying syscall error verbatim. Notable cases:
/// - `ENOENT` when `name` does not exist beneath `dirfd`.
/// - `EINVAL` when `name` is not a symbolic link.
/// - `ENOTDIR` when `dirfd` is not a directory.
/// - `EACCES` when the caller lacks search permission on `dirfd`.
/// - `EINVAL` when `name` contains an interior NUL byte.
pub fn readlinkat(dirfd: BorrowedFd<'_>, name: &OsStr) -> io::Result<PathBuf> {
    Ok(PathBuf::from(nix::fcntl::readlinkat(dirfd, name)?))
}

/// Issue `readlinkat` against `link_path` when the `sandbox` root is
/// the immediate parent.
///
/// SEC-1.s adaptor for callers that already have an absolute path:
/// - When `sandbox` is `Some`, `link_path` equals
///   `dest_dir.join(relative_path)`, and `relative_path` has a single
///   component, the helper resolves the leaf through the sandbox dirfd
///   so a mid-syscall symlink swap on the leaf cannot redirect the
///   read to a different symlink inode.
/// - In every other case the helper falls back to
///   [`std::fs::read_link`] on `link_path`.
///
/// # Errors
///
/// Surfaces either the [`readlinkat`] error or the
/// [`std::fs::read_link`] error verbatim, depending on which path was
/// taken.
pub fn readlinkat_via_sandbox_or_fallback(
    sandbox: Option<&crate::dir_sandbox::DirSandbox>,
    dest_dir: &Path,
    relative_path: &Path,
    link_path: &Path,
) -> io::Result<PathBuf> {
    if let Some(sandbox) = sandbox
        && let Some(leaf) = single_component_leaf(dest_dir, relative_path, link_path)
    {
        return readlinkat(sandbox.current_dirfd(), leaf);
    }
    std::fs::read_link(link_path)
}

/// Open the directory the supplied dirfd refers to as a fresh `File`
/// suitable for handing to `fdopendir(3)`.
///
/// `openat(dirfd, ".", ...)` returns a fresh fd that points at the same
/// inode as `dirfd` without aliasing the caller's borrowed handle.
/// `O_NOFOLLOW` is omitted because the leaf is `.` (a directory by
/// definition); `O_DIRECTORY` is set so a kernel race that swapped the
/// inode to a non-directory between `openat` and the kernel reaching it
/// would surface as `ENOTDIR`.
pub(super) fn openat_dot(dirfd: BorrowedFd<'_>) -> io::Result<File> {
    openat(
        dirfd,
        OsStr::new("."),
        libc::O_DIRECTORY | libc::O_RDONLY | libc::O_CLOEXEC,
        0,
    )
}
