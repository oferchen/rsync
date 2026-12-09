//! Extended-attribute access by descriptor or path (Linux).
//!
//! Safe wrappers over `fsetxattr`/`lsetxattr`, `fremovexattr`/`lremovexattr`
//! and the size-query-then-read pair, for callers outside the I/O owner crate.

use std::ffi::CStr;
use std::io;
use std::os::fd::{BorrowedFd, RawFd};
use std::path::Path;

/// Tries upstream allows when the value grows between the size query and the
/// read. upstream: lib/acl.c:276-315 `read_full_xattr()`.
const READ_TRIES: usize = 8;

/// The file whose extended attributes are accessed.
#[derive(Clone, Copy, Debug)]
pub enum XattrTarget<'a> {
    /// An open descriptor (`f*xattr`).
    Fd(BorrowedFd<'a>),
    /// A path whose final symlink is followed (`*xattr`).
    Path(&'a Path),
    /// A path whose final symlink is not followed (`l*xattr`).
    NoFollow(&'a Path),
}

/// Sets attribute `name` of `target` to `value`, creating or replacing it.
///
/// # Errors
///
/// Returns the operating system's error unchanged.
pub fn set(target: XattrTarget<'_>, name: &str, value: &[u8]) -> io::Result<()> {
    let flags = rustix::fs::XattrFlags::empty();
    match target {
        XattrTarget::Fd(fd) => rustix::fs::fsetxattr(fd, name, value, flags),
        XattrTarget::Path(path) => rustix::fs::setxattr(path, name, value, flags),
        XattrTarget::NoFollow(path) => rustix::fs::lsetxattr(path, name, value, flags),
    }
    .map_err(io::Error::from)
}

/// Removes attribute `name` from `target`.
///
/// # Errors
///
/// Returns the operating system's error unchanged; an absent attribute is
/// `ENODATA`.
pub fn remove(target: XattrTarget<'_>, name: &str) -> io::Result<()> {
    match target {
        XattrTarget::Fd(fd) => rustix::fs::fremovexattr(fd, name),
        XattrTarget::Path(path) => rustix::fs::removexattr(path, name),
        XattrTarget::NoFollow(path) => rustix::fs::lremovexattr(path, name),
    }
    .map_err(io::Error::from)
}

/// Reads the whole value of attribute `name`, or `None` when it is absent.
///
/// The size is queried first and the read retried while the value outgrows
/// the buffer (`ERANGE`), up to upstream's eight tries.
///
/// # Errors
///
/// Returns the operating system's error, and `ERANGE` when the value kept
/// growing on every try.
pub fn read_full(target: XattrTarget<'_>, name: &str) -> io::Result<Option<Vec<u8>>> {
    read_loop(target, name)
}

/// Whether descriptor reads ([`read_staged_fd`], [`read_staged_at`]) are
/// available: `/proc/self/fd` is mounted. A chroot without `/proc` answers `false`, and the caller reads
/// by path instead, as upstream always does.
pub fn fd_reads_supported() -> bool {
    static PROC_FD_MOUNTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PROC_FD_MOUNTED.get_or_init(|| Path::new("/proc/self/fd").is_dir())
}
/// Room for `/proc/self/fd/<fd>/<leaf>` and its NUL: the prefix, the longest
/// descriptor number and a `NAME_MAX` (255-byte) leaf.
const PROC_FD_PATH_MAX: usize = "/proc/self/fd/".len() + 10 + 1 + 255 + 1;
/// Writes `/proc/self/fd/<fd>`, then `/<leaf>` when a leaf is given, into
/// `buf` as a NUL-terminated path without allocating, since a request re-reads
/// one value per entry. A leaf longer than a directory entry can be is
/// `ENAMETOOLONG`, as the lookup would report; one holding a NUL is `EINVAL`.
fn proc_fd_path<'a>(
    buf: &'a mut [u8; PROC_FD_PATH_MAX],
    fd: RawFd,
    leaf: Option<&[u8]>,
) -> io::Result<&'a CStr> {
    use std::io::Write;
    let mut rest = &mut buf[..];
    let fits = write!(rest, "/proc/self/fd/{fd}").is_ok()
        && leaf.is_none_or(|leaf| rest.write_all(b"/").is_ok() && rest.write_all(leaf).is_ok())
        && rest.write_all(&[0]).is_ok();
    if !fits {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    let len = PROC_FD_PATH_MAX - rest.len();
    CStr::from_bytes_with_nul(&buf[..len]).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}
/// Reads attribute `name` of the entry open as descriptor `fd` with one size
/// query and one read, never retrying.
///
/// The read goes through the descriptor's `/proc/self/fd/N` link, which the
/// kernel resolves to the open entry itself without a path walk, so a held
/// read descriptor is reused rather than reopened. `fd` must stay open for
/// the call; only its number is used. A value that changes between the two
/// calls is reported, as upstream reports it, rather than read again. Every
/// failure is a [`crate::xattr_staged::StagedRead`] stage; without
/// `/proc/self/fd` ([`fd_reads_supported`] false) the query stage is
/// `Unsupported`.
pub fn read_staged_fd(fd: RawFd, name: &[u8]) -> crate::xattr_staged::StagedRead {
    use crate::xattr_staged::StagedRead;
    if !fd_reads_supported() {
        return StagedRead::Query(io::Error::new(
            io::ErrorKind::Unsupported,
            "/proc/self/fd is not mounted",
        ));
    }
    let mut buf = [0; PROC_FD_PATH_MAX];
    match proc_fd_path(&mut buf, fd, None) {
        Ok(link) => read_staged_link(link, true, name),
        Err(error) => StagedRead::Query(error),
    }
}

/// Reads attribute `name` of the entry `leaf` names in the directory open as
/// `dir`, never following a symlinked `leaf`, with one size query and one
/// read.
///
/// The read is `lgetxattr(2)` on `/proc/self/fd/<dir>/<leaf>`: the kernel
/// resolves the descriptor link to the held directory and looks `leaf` up in
/// it, so no parent is walked by path and nothing is opened - the two calls
/// upstream's `get_xattr_data()` makes, against a confined parent. A `leaf`
/// with a `/` would walk further and is refused with `EINVAL` at the query.
/// Without `/proc/self/fd` ([`fd_reads_supported`] false) the query stage is
/// `Unsupported`.
///
/// upstream: xattrs.c:197-240 `get_xattr_data()` with fd -1.
pub fn read_staged_at(
    dir: BorrowedFd<'_>,
    leaf: &std::ffi::OsStr,
    name: &[u8],
) -> crate::xattr_staged::StagedRead {
    use crate::xattr_staged::StagedRead;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    if !fd_reads_supported() {
        return StagedRead::Query(io::Error::new(
            io::ErrorKind::Unsupported,
            "/proc/self/fd is not mounted",
        ));
    }
    if leaf.as_bytes().contains(&b'/') {
        return StagedRead::Query(io::Error::from_raw_os_error(libc::EINVAL));
    }
    let mut buf = [0; PROC_FD_PATH_MAX];
    match proc_fd_path(&mut buf, dir.as_raw_fd(), Some(leaf.as_bytes())) {
        Ok(link) => read_staged_link(link, false, name),
        Err(error) => StagedRead::Query(error),
    }
}
/// [`read_staged`] by a NUL-terminated path, following a final symlink only
/// when `follow` is set.
fn read_staged_link(path: &CStr, follow: bool, name: &[u8]) -> crate::xattr_staged::StagedRead {
    use rustix::fs::{getxattr, getxattr_query, lgetxattr, lgetxattr_query};
    crate::xattr_staged::staged(
        || {
            if follow {
                getxattr_query(path, name)
            } else {
                lgetxattr_query(path, name)
            }
            .map_err(io::Error::from)
        },
        |buf| {
            if follow {
                getxattr(path, name, buf)
            } else {
                lgetxattr(path, name, buf)
            }
            .map_err(io::Error::from)
        },
    )
}

/// [`read_staged_fd`] for a [`XattrTarget`].
pub fn read_staged<N: rustix::path::Arg + Copy>(
    target: XattrTarget<'_>,
    name: N,
) -> crate::xattr_staged::StagedRead {
    crate::xattr_staged::staged(
        || query(target, name).map_err(io::Error::from),
        |buf| get(target, name, buf).map_err(io::Error::from),
    )
}

/// The size-query-then-read loop behind [`read_full`].
fn read_loop<N: rustix::path::Arg + Copy>(
    target: XattrTarget<'_>,
    name: N,
) -> io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    for _ in 0..READ_TRIES {
        let size = match query(target, name) {
            Ok(size) => size,
            Err(rustix::io::Errno::NODATA) => return Ok(None),
            Err(errno) => return Err(errno.into()),
        };
        buf.resize(size.max(1), 0);
        match get(target, name, &mut buf) {
            Ok(len) => {
                buf.truncate(len);
                return Ok(Some(buf));
            }
            Err(rustix::io::Errno::RANGE) => {}
            Err(rustix::io::Errno::NODATA) => return Ok(None),
            Err(errno) => return Err(errno.into()),
        }
    }
    Err(rustix::io::Errno::RANGE.into())
}

/// The size of attribute `name`'s value.
fn query<N: rustix::path::Arg>(target: XattrTarget<'_>, name: N) -> rustix::io::Result<usize> {
    match target {
        XattrTarget::Fd(fd) => rustix::fs::fgetxattr_query(fd, name),
        XattrTarget::Path(path) => rustix::fs::getxattr_query(path, name),
        XattrTarget::NoFollow(path) => rustix::fs::lgetxattr_query(path, name),
    }
}

/// Reads attribute `name`'s value into `buf`, returning its length.
fn get<N: rustix::path::Arg>(
    target: XattrTarget<'_>,
    name: N,
    buf: &mut [u8],
) -> rustix::io::Result<usize> {
    match target {
        XattrTarget::Fd(fd) => rustix::fs::fgetxattr(fd, name, buf),
        XattrTarget::Path(path) => rustix::fs::getxattr(path, name, buf),
        XattrTarget::NoFollow(path) => rustix::fs::lgetxattr(path, name, buf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xattr_staged::StagedRead;
    use std::fs::File;
    use std::os::fd::{AsFd, AsRawFd};

    const NAME: &str = "user.oc_rsync_test";

    /// A file carrying `NAME = "probe"`. A temp filesystem that refuses user
    /// xattrs fails the test rather than letting it report a pass unrun.
    fn xattr_file() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        File::create(&path).expect("create");
        set(XattrTarget::Path(&path), NAME, b"probe")
            .expect("the temp filesystem must store user xattrs");
        (dir, path)
    }

    #[test]
    fn staged_read_returns_the_value_the_query_announced() {
        let (_dir, path) = xattr_file();
        match read_staged(XattrTarget::NoFollow(&path), NAME) {
            StagedRead::Value(value) => assert_eq!(value, b"probe"),
            other => panic!("expected the value, got {other:?}"),
        }
    }

    #[test]
    fn staged_read_of_a_missing_attribute_fails_at_the_query() {
        let (_dir, path) = xattr_file();
        match read_staged(XattrTarget::NoFollow(&path), "user.oc_rsync_absent") {
            StagedRead::Query(error) => {
                assert_eq!(
                    error.raw_os_error(),
                    Some(rustix::io::Errno::NODATA.raw_os_error())
                );
            }
            other => panic!("expected a query failure, got {other:?}"),
        }
    }

    #[test]
    fn read_full_returns_the_value_set_through_each_target() {
        let (_dir, path) = xattr_file();
        let file = File::open(&path).expect("open");
        let value = vec![0xa5; 300];
        set(XattrTarget::Fd(file.as_fd()), NAME, &value).expect("fsetxattr");
        for target in [
            XattrTarget::Fd(file.as_fd()),
            XattrTarget::Path(&path),
            XattrTarget::NoFollow(&path),
        ] {
            assert_eq!(
                read_full(target, NAME).expect("read").as_deref(),
                Some(&value[..])
            );
        }
    }

    #[test]
    fn an_absent_attribute_reads_as_none_and_removes_as_enodata() {
        let (_dir, path) = xattr_file();
        remove(XattrTarget::NoFollow(&path), NAME).expect("remove the probe");
        assert_eq!(
            read_full(XattrTarget::Path(&path), NAME).expect("read"),
            None
        );
        let err = remove(XattrTarget::NoFollow(&path), NAME).expect_err("already removed");
        assert_eq!(err.raw_os_error(), Some(libc::ENODATA));
    }

    /// A staged read's value, or the errno of the stage that failed.
    fn outcome(read: StagedRead) -> Result<Vec<u8>, Option<i32>> {
        match read {
            StagedRead::Value(value) => Ok(value),
            StagedRead::Query(error) | StagedRead::Read { error, .. } => Err(error.raw_os_error()),
            StagedRead::Short { .. } => Err(None),
        }
    }

    /// The leaf read through the parent reaches the entry `lgetxattr(2)`
    /// reads: the file's value through a file leaf, and the link itself -
    /// never its target - through a symlink leaf.
    #[test]
    fn a_read_beneath_a_directory_never_follows_a_symlinked_leaf() {
        let (dir, path) = xattr_file();
        std::os::unix::fs::symlink(&path, dir.path().join("link")).expect("symlink");
        let parent = File::open(dir.path()).expect("open the parent");
        let leaf = path.file_name().expect("leaf");
        assert_eq!(
            outcome(read_staged_at(parent.as_fd(), leaf, NAME.as_bytes())),
            Ok(b"probe".to_vec())
        );
        assert_eq!(
            outcome(read_staged_at(
                parent.as_fd(),
                "link".as_ref(),
                NAME.as_bytes()
            )),
            Err(Some(libc::ENODATA)),
            "the link has no user xattr; its target's value must not be read"
        );
    }

    /// The path built for a request fits every legal name: the longest
    /// directory entry beneath the largest descriptor number, byte for byte.
    #[test]
    fn the_proc_fd_path_fits_the_longest_leaf_beneath_the_largest_descriptor() {
        let leaf = [b'x'; 255];
        let mut buf = [0; PROC_FD_PATH_MAX];
        let path = proc_fd_path(&mut buf, RawFd::MAX, Some(&leaf)).expect("fits");
        let mut expected = format!("/proc/self/fd/{}/", RawFd::MAX).into_bytes();
        expected.extend_from_slice(&leaf);
        assert_eq!(path.to_bytes(), &expected[..]);
        let mut buf = [0; PROC_FD_PATH_MAX];
        let link = proc_fd_path(&mut buf, 7, None).expect("fits");
        assert_eq!(link.to_bytes(), b"/proc/self/fd/7");
    }
    /// A name no directory entry can have is refused with the errno the
    /// lookup itself gives, not truncated into another name.
    #[test]
    fn a_leaf_no_directory_entry_can_hold_is_refused() {
        let mut buf = [0; PROC_FD_PATH_MAX];
        let err = proc_fd_path(&mut buf, RawFd::MAX, Some(&[b'x'; 256])).expect_err("too long");
        assert_eq!(err.raw_os_error(), Some(libc::ENAMETOOLONG));
        let mut buf = [0; PROC_FD_PATH_MAX];
        let err = proc_fd_path(&mut buf, 3, Some(b"a\0b")).expect_err("interior NUL");
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
    }
    /// A descriptor read reaches the open entry's value through its link.
    #[test]
    fn a_descriptor_read_returns_the_open_entrys_value() {
        let (_dir, path) = xattr_file();
        let file = File::open(&path).expect("open");
        assert_eq!(
            outcome(read_staged_fd(file.as_raw_fd(), NAME.as_bytes())),
            Ok(b"probe".to_vec())
        );
    }
    /// A leaf with a `/` would walk past the held parent, so it is refused
    /// before any lookup: an existing file one level down stays unread.
    #[test]
    fn a_read_beneath_a_directory_refuses_a_multi_component_leaf() {
        let (dir, path) = xattr_file();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).expect("mkdir");
        let nested = sub.join("f");
        std::fs::rename(&path, &nested).expect("move the file down");
        let parent = File::open(dir.path()).expect("open the parent");
        assert_eq!(
            outcome(read_staged_at(
                parent.as_fd(),
                "sub/f".as_ref(),
                NAME.as_bytes()
            )),
            Err(Some(libc::EINVAL))
        );
    }
    /// The read stage never follows a symlinked leaf either, not only the
    /// size query before it: a leaf swapped for a symlink between the two
    /// calls must not hand back its target's value.
    /// upstream: xattrs.c:197-240 get_xattr_data() - both calls are lgetxattr.
    #[test]
    fn a_no_follow_read_stage_never_follows_a_symlinked_leaf() {
        let (dir, path) = xattr_file();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        let mut buf = [0u8; 16];
        assert_eq!(get(XattrTarget::NoFollow(&path), NAME, &mut buf), Ok(5));
        assert_eq!(
            get(XattrTarget::NoFollow(&link), NAME, &mut buf),
            Err(rustix::io::Errno::NODATA),
            "the link has no user xattr; its target's value must not be read"
        );
    }

    /// The read beneath a directory needs no read permission on the entry,
    /// as `lgetxattr(2)` needs none: a mode-000 file has exactly the outcome
    /// a path `lgetxattr` has - the kernel's own namespace check (`EACCES`
    /// for `user.*` without read access, a value for root) decides.
    #[test]
    fn a_read_beneath_a_directory_matches_a_path_read_without_read_permission() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = xattr_file();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let parent = File::open(dir.path()).expect("open the parent");
        let leaf = path.file_name().expect("leaf");
        assert_eq!(
            outcome(read_staged_at(parent.as_fd(), leaf, NAME.as_bytes())),
            outcome(read_staged(XattrTarget::NoFollow(&path), NAME)),
        );
    }
    #[test]
    fn an_empty_value_reads_back_empty_not_absent() {
        let (_dir, path) = xattr_file();
        set(XattrTarget::NoFollow(&path), NAME, b"").expect("set empty");
        assert_eq!(
            read_full(XattrTarget::Path(&path), NAME).expect("read"),
            Some(Vec::new())
        );
    }
}
