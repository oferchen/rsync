//! Confined directory enumeration for the source-tree scan.
//!
//! The scan that discovers a directory's entries is a confinement decision in
//! its own right, separate from the open that later reads a file's contents.
//! Enumerating by path lets a parent component raced into a symlink redirect
//! the whole listing, so names from outside the transfer root enter the file
//! list and are then copied out - the escape
//! `sender-scan-dir-escape` catches.
//!
//! Resolving the directory and then calling `read_dir` on the same path does
//! not close it: the parent can flip between the two, and the second lookup
//! walks the new target. The directory has to be *opened* through the confined
//! walk and enumerated from that descriptor, so the names come from the
//! directory the walk adjudicated and nothing else.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.1/flist.c` `send_directory()` enumerates the descriptor its
//!   confined open produced, not the path it was asked for.
//! - `rsync-3.5.2/syscall.c:3103` `ds_descend()` - the per-component walk this
//!   anchors on, shared with the content open.

use std::ffi::OsString;
use std::io;
use std::path::Path;

use crate::confined_open::validate_relative;

/// Lists the names in `root`/`relative`, resolving every component of
/// `relative` beneath `root` and reading the entries from the resulting
/// descriptor.
///
/// `.` and `..` are omitted, matching what a caller building child paths
/// needs and what upstream's scan skips. Order is whatever the filesystem
/// returns; callers that need determinism sort, exactly as they do for
/// `fs::read_dir`.
///
/// # Errors
///
/// Propagates the walk's refusal (an absolute symlink target, a `..` above
/// the anchor, an excluded component) so a refused scan is never mistaken for
/// an empty directory. Returns [`io::ErrorKind::Unsupported`] on non-Unix,
/// where there is no dirfd model to anchor on.
pub fn read_dir_confined(root: &Path, relative: &Path) -> io::Result<Vec<OsString>> {
    validate_relative(relative)?;
    imp::read_dir_confined(root, relative)
}

/// Enumerates an already-open directory descriptor.
///
/// The descriptor is borrowed, never consumed: `fdopendir` takes ownership of
/// whatever it is handed and `closedir` releases it, so this hands over a
/// duplicate and leaves the caller's own descriptor untouched.
///
/// Shared with [`crate::pinned_root::read_dir`], which anchors the scan on the
/// daemon's pinned module root rather than on a confined walk - the same
/// enumeration of a descriptor either way, so it is written once.
///
/// # Errors
///
/// The `dup`/`fdopendir` error. A `readdir` error is indistinguishable from
/// end-of-stream and is treated as the end, matching upstream's
/// `while ((di = readdir(d)) != NULL)` scan loop (`flist.c` `send_directory()`).
#[cfg(unix)]
pub(crate) fn read_dir_names_at(dirfd: std::os::fd::BorrowedFd<'_>) -> io::Result<Vec<OsString>> {
    imp::read_names(dirfd)
}

/// Lists the entry names of `dir`, a descriptor already opened `O_RDONLY`,
/// without reopening it.
///
/// [`read_dir_names_at`] reopens `"."` beneath its descriptor, which needs
/// search permission on the directory. A leaf the caller opened readable
/// itself needs only read permission, as upstream's `fdopendir()` of the leaf
/// `ona_open()` returned does.
///
/// upstream: `rsync-3.5.2/syscall.c:662-674` - `ona_open()` opens a
/// non-symlink leaf with the caller's flags, and `flist.c:2266` lists it.
#[cfg(unix)]
pub(crate) fn read_dir_names_owned(dir: std::os::fd::OwnedFd) -> io::Result<Vec<OsString>> {
    imp::read_names_owned(dir)
}

#[cfg(unix)]
mod imp {
    use super::{OsString, Path, io};

    use std::ffi::CStr;
    use std::os::fd::{BorrowedFd, IntoRawFd};
    use std::os::unix::ffi::OsStrExt;

    use crate::dir_sandbox::{ConfinePolicy, DirSandbox};

    pub(super) fn read_dir_confined(root: &Path, relative: &Path) -> io::Result<Vec<OsString>> {
        // The same walk the content open uses: the root is operator-trusted
        // and opened plainly, every component of `relative` is adjudicated.
        let sandbox = DirSandbox::open_dest_anchor_confined(
            root,
            relative,
            ConfinePolicy::operator_trusted(),
        )?;
        read_names(sandbox.root_dirfd())
    }

    /// Enumerates `dirfd` through a fresh read-capable open of it.
    ///
    /// A held directory fd may be traversal-only (`O_PATH` on Linux), which
    /// cannot be read; listing needs read permission, so the directory is
    /// reopened `O_RDONLY` exactly as upstream's `secure_opendir()` opens the
    /// directory it enumerates. A searchable but unreadable directory
    /// therefore fails here with `EACCES`, as upstream's does.
    ///
    /// upstream: `rsync-3.5.2/syscall.c:3455-3457` - "Callers that read
    /// directory entries ... must continue to use `O_RDONLY | O_DIRECTORY`".
    pub(super) fn read_names(dirfd: BorrowedFd<'_>) -> io::Result<Vec<OsString>> {
        let readable = crate::dir_sandbox::at_syscalls::openat(
            dirfd,
            std::ffi::OsStr::new("."),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            0,
        )?;
        read_names_owned(std::os::fd::OwnedFd::from(readable))
    }

    /// Enumerates `readable`, a directory descriptor open for reading that this
    /// function takes ownership of.
    #[allow(unsafe_code)]
    pub(super) fn read_names_owned(readable: std::os::fd::OwnedFd) -> io::Result<Vec<OsString>> {
        let raw = readable.into_raw_fd();

        // SAFETY: `raw` is an open directory descriptor this function solely
        // owns, taken from the `OwnedFd` passed in and shared with nobody.
        // `fdopendir` takes that ownership on success; on failure it does not,
        // which is why the error arm closes `raw` itself.
        let dir = unsafe { libc::fdopendir(raw) };
        if dir.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so ownership of `raw` never
            // transferred and this is the only close of it.
            unsafe { libc::close(raw) };
            return Err(error);
        }

        let mut names = Vec::new();
        loop {
            // SAFETY: `dir` is the live `DIR*` returned above, not yet closed.
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                // A NULL return is end-of-stream. `readdir` also reports an
                // error this way, distinguished only by `errno`; upstream's
                // scan loop (`while ((di = readdir(d)) != NULL)`,
                // `flist.c` `send_directory()`) treats NULL as the end, and
                // this mirrors that rather than inventing a stricter rule.
                break;
            }
            // SAFETY: `entry` points at a `dirent` owned by `dir` and valid
            // until the next `readdir`/`closedir`; `d_name` is a NUL-
            // terminated array within it, copied out before either happens.
            let name = unsafe { CStr::from_ptr(std::ptr::addr_of!((*entry).d_name).cast()) };
            let name = name.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            names.push(std::ffi::OsStr::from_bytes(name).to_owned());
        }

        // SAFETY: `dir` is live and this is its only close; the descriptor
        // `fdopendir` took ownership of is released with it.
        unsafe { libc::closedir(dir) };
        Ok(names)
    }
}

#[cfg(not(unix))]
mod imp {
    use super::{OsString, Path, io};

    pub(super) fn read_dir_confined(_root: &Path, _relative: &Path) -> io::Result<Vec<OsString>> {
        // No dirfd model to anchor on, matching the platform limitation the
        // sibling confined open already documents.
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}
