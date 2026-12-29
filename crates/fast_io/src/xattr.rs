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
    read_loop(target, name)
}

/// Reads one attribute value with a single call when it can, else with
/// upstream's size query and read.
///
/// The one call is a read into a buffer of `expected_len` bytes, the value's
/// length when the file list read it. A value of that length, or one that
/// shrank since, is what it returns. When it fails - `ERANGE` for a value
/// that grew, or any other error - or when `expected_len` is 0, where a
/// zero-size buffer would be a size query, the size query and read run
/// instead, so every failure is reported at the stage and with the text
/// those two calls give.
///
/// upstream: xattrs.c:197-240 `get_xattr_data()` always makes both calls;
/// the calls made here differ by design, what is reported does not.
fn sized_read(
    expected_len: usize,
    query: impl FnOnce() -> io::Result<usize>,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> crate::xattr_staged::StagedRead {
    let mut counted = |buf: &mut [u8]| {
        #[cfg(any(test, feature = "test-seams"))]
        crate::test_seams::count_xattr_call();
        read(buf)
    };
    if expected_len > 0 {
        let mut buf = vec![0; expected_len];
        if let Ok(got) = counted(&mut buf) {
            buf.truncate(got);
            return crate::xattr_staged::StagedRead::Value(buf);
        }
    }
    crate::xattr_staged::staged(
        || {
            #[cfg(any(test, feature = "test-seams"))]
            crate::test_seams::count_xattr_call();
            query()
        },
        counted,
    )
}

/// Reads attribute `name` of `target`: one read of `expected_len` bytes, or
/// upstream's size query and read when that one cannot return the value.
///
/// A value that changes between the query and the read is reported, as
/// upstream reports it, rather than read again. Every failure is a
/// [`crate::xattr_staged::StagedRead`] stage.
///
/// upstream: xattrs.c:197-240 `get_xattr_data()`.
pub fn read_staged<N: rustix::path::Arg + Copy>(
    target: XattrTarget<'_>,
    name: N,
    expected_len: usize,
) -> crate::xattr_staged::StagedRead {
    sized_read(
        expected_len,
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
    use std::os::fd::AsFd;

    const NAME: &str = "user.oc_rsync_test";
    /// The length of the value [`xattr_file`] sets.
    const LEN: usize = b"probe".len();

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
        match read_staged(XattrTarget::NoFollow(&path), NAME, LEN) {
            StagedRead::Value(value) => assert_eq!(value, b"probe"),
            other => panic!("expected the value, got {other:?}"),
        }
    }

    #[test]
    fn staged_read_of_a_missing_attribute_fails_at_the_query() {
        let (_dir, path) = xattr_file();
        match read_staged(XattrTarget::NoFollow(&path), "user.oc_rsync_absent", LEN) {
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

    /// One read answers a value still the length the file list found, or
    /// shorter; a value that grew, vanished or has no known length costs
    /// upstream's size query and read too, and a vanished one fails at the
    /// query, where upstream reports it. A zero length is never passed as a
    /// read buffer, which the kernel would take for a size query.
    #[test]
    fn a_value_of_the_listed_length_or_shorter_costs_one_call() {
        let (_dir, path) = xattr_file();
        let read = |expected_len| {
            let before = crate::test_seams::xattr_calls();
            let read = read_staged(XattrTarget::NoFollow(&path), NAME, expected_len);
            let calls = crate::test_seams::xattr_calls() - before;
            let read = match read {
                StagedRead::Value(value) => Ok(value),
                StagedRead::Query(error) => Err(error.raw_os_error()),
                other => panic!("expected a value or a query failure, got {other:?}"),
            };
            (read, calls)
        };
        let probe = Ok(b"probe".to_vec());
        assert_eq!(read(LEN), (probe.clone(), 1), "unchanged");
        assert_eq!(read(40), (probe.clone(), 1), "shrunk");
        assert_eq!(read(2), (probe.clone(), 3), "grown");
        assert_eq!(read(0), (probe, 2), "length unknown");
        set(XattrTarget::NoFollow(&path), NAME, b"").expect("set empty");
        assert_eq!(read(LEN), (Ok(Vec::new()), 1), "emptied");
        assert_eq!(read(0), (Ok(Vec::new()), 1), "empty");
        remove(XattrTarget::NoFollow(&path), NAME).expect("remove");
        assert_eq!(read(LEN), (Err(Some(libc::ENODATA)), 2), "removed");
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
