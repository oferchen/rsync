//! Extended-attribute access by descriptor or path (Linux).
//!
//! Safe wrappers over `fsetxattr`/`lsetxattr`, `fremovexattr`/`lremovexattr`
//! and the size-query-then-read pair, for callers outside the I/O owner crate.

use std::io;
use std::os::fd::BorrowedFd;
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
fn query(target: XattrTarget<'_>, name: &str) -> rustix::io::Result<usize> {
    match target {
        XattrTarget::Fd(fd) => rustix::fs::fgetxattr_query(fd, name),
        XattrTarget::Path(path) => rustix::fs::getxattr_query(path, name),
        XattrTarget::NoFollow(path) => rustix::fs::lgetxattr_query(path, name),
    }
}

/// Reads attribute `name`'s value into `buf`, returning its length.
fn get(target: XattrTarget<'_>, name: &str, buf: &mut [u8]) -> rustix::io::Result<usize> {
    match target {
        XattrTarget::Fd(fd) => rustix::fs::fgetxattr(fd, name, buf),
        XattrTarget::Path(path) => rustix::fs::getxattr(path, name, buf),
        XattrTarget::NoFollow(path) => rustix::fs::lgetxattr(path, name, buf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::fd::AsFd;

    const NAME: &str = "user.oc_rsync_test";

    /// A file on a filesystem that stores user xattrs, or `None` (reported)
    /// when the temp filesystem refuses them.
    fn xattr_file() -> Option<(tempfile::TempDir, std::path::PathBuf)> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        File::create(&path).expect("create");
        match set(XattrTarget::Path(&path), NAME, b"probe") {
            Ok(()) => Some((dir, path)),
            Err(e) if e.raw_os_error() == Some(libc::EOPNOTSUPP) => {
                eprintln!("skipping: the temp filesystem does not store user xattrs");
                None
            }
            Err(e) => panic!("probe setxattr: {e}"),
        }
    }

    #[test]
    fn read_full_returns_the_value_set_through_each_target() {
        let Some((_dir, path)) = xattr_file() else {
            return;
        };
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
        let Some((_dir, path)) = xattr_file() else {
            return;
        };
        remove(XattrTarget::NoFollow(&path), NAME).expect("remove the probe");
        assert_eq!(
            read_full(XattrTarget::Path(&path), NAME).expect("read"),
            None
        );
        let err = remove(XattrTarget::NoFollow(&path), NAME).expect_err("already removed");
        assert_eq!(err.raw_os_error(), Some(libc::ENODATA));
    }

    #[test]
    fn an_empty_value_reads_back_empty_not_absent() {
        let Some((_dir, path)) = xattr_file() else {
            return;
        };
        set(XattrTarget::NoFollow(&path), NAME, b"").expect("set empty");
        assert_eq!(
            read_full(XattrTarget::Path(&path), NAME).expect("read"),
            Some(Vec::new())
        );
    }
}
