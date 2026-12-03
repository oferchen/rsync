//! File-attribute calls that must reach the C library symbols, not raw
//! syscalls.
//!
//! fakeroot and fakeroot-ng fake privileged operations for an unprivileged
//! process by `LD_PRELOAD`-interposing the libc `chown`, `chmod` and `stat`
//! families. rustix issues raw syscalls that bypass the interposer: an
//! ownership change then fails with `EPERM`, and a later stat reports the real
//! owner and mode instead of the faked ones. Upstream rsync calls the libc
//! functions throughout (`syscall.c` `do_lchown()`, `do_fchown()`,
//! `do_fchmod()`, `do_lstat()`), so these go through `nix`, which does too.

use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;

use nix::fcntl::{AT_FDCWD, AtFlags};
use nix::sys::stat::{Mode, fchmod as nix_fchmod, lstat as nix_lstat};
use nix::unistd::{Gid, Uid, fchown as nix_fchown, fchownat};

/// The mode and ownership `lstat(2)` reports for one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeOwner {
    /// `st_mode`: file-type and permission bits.
    pub mode: u32,
    /// `st_uid`.
    pub uid: u32,
    /// `st_gid`.
    pub gid: u32,
}

/// Changes the owner and group of `path`, resolved from the working directory.
///
/// `None` leaves that id unchanged. With `follow_symlinks` false a final
/// symlink is changed itself, as `lchown(2)` does.
/// upstream: syscall.c:do_lchown().
///
/// # Errors
///
/// Returns the `fchownat(2)` error unchanged.
pub fn chown_path(
    path: &Path,
    owner: Option<u32>,
    group: Option<u32>,
    follow_symlinks: bool,
) -> io::Result<()> {
    let flag = if follow_symlinks {
        AtFlags::empty()
    } else {
        AtFlags::AT_SYMLINK_NOFOLLOW
    };
    fchownat(
        AT_FDCWD,
        path,
        owner.map(Uid::from_raw),
        group.map(Gid::from_raw),
        flag,
    )
    .map_err(io::Error::from)
}

/// Changes the owner and group of the open file `fd`; `None` leaves that id
/// unchanged. upstream: syscall.c:do_fchown().
///
/// # Errors
///
/// Returns the `fchown(2)` error unchanged.
pub fn fchown(fd: BorrowedFd<'_>, owner: Option<u32>, group: Option<u32>) -> io::Result<()> {
    nix_fchown(fd, owner.map(Uid::from_raw), group.map(Gid::from_raw)).map_err(io::Error::from)
}

/// Sets the permission bits of the open file `fd`; bits outside `0o7777` are
/// ignored. upstream: syscall.c:do_fchmod().
///
/// # Errors
///
/// Returns the `fchmod(2)` error unchanged.
pub fn fchmod(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    nix_fchmod(fd, Mode::from_bits_truncate(mode as libc::mode_t)).map_err(io::Error::from)
}

/// Reads the mode and ownership of `path` without following a final symlink.
/// upstream: syscall.c:do_lstat().
///
/// # Errors
///
/// Returns the `lstat(2)` error unchanged.
#[allow(clippy::useless_conversion)] // REASON: mode_t is u32 on Linux but u16 on macOS
pub fn lstat_mode_owner(path: &Path) -> io::Result<ModeOwner> {
    let stat = nix_lstat(path).map_err(io::Error::from)?;
    Ok(ModeOwner {
        mode: u32::from(stat.st_mode),
        uid: stat.st_uid,
        gid: stat.st_gid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::fd::AsFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    #[test]
    fn lstat_reports_the_link_itself_not_its_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        fs::write(&target, b"x").expect("write");
        let link = dir.path().join("link");
        symlink(&target, &link).expect("symlink");

        let expected = fs::symlink_metadata(&link).expect("lstat");
        let got = lstat_mode_owner(&link).expect("lstat_mode_owner");
        assert_eq!(got.mode, expected.mode());
        assert_eq!((got.uid, got.gid), (expected.uid(), expected.gid()));
        assert_ne!(got.mode, fs::metadata(&target).expect("stat").mode());
    }

    #[test]
    fn fchmod_sets_the_permission_bits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        let file = fs::File::create(&path).expect("create");
        fchmod(file.as_fd(), 0o640).expect("fchmod");
        assert_eq!(
            fs::metadata(&path).expect("stat").permissions().mode() & 0o7777,
            0o640
        );
    }

    /// Chowning to the caller's own ids needs no privilege, so this runs for
    /// any user; `None` must leave an id alone rather than reset it.
    #[test]
    fn chown_to_own_ids_succeeds_and_none_keeps_the_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        let file = fs::File::create(&path).expect("create");
        let meta = fs::metadata(&path).expect("stat");

        chown_path(&path, Some(meta.uid()), None, false).expect("chown_path");
        fchown(file.as_fd(), None, Some(meta.gid())).expect("fchown");
        let after = fs::metadata(&path).expect("stat");
        assert_eq!((after.uid(), after.gid()), (meta.uid(), meta.gid()));
    }

    #[test]
    fn chown_of_a_missing_path_reports_not_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = chown_path(&dir.path().join("missing"), None, None, true).expect_err("missing");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
