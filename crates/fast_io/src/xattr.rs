//! Extended-attribute access by descriptor or path (Linux).
//!
//! Safe wrappers over `fsetxattr`/`lsetxattr`, `fremovexattr`/`lremovexattr`,
//! `getxattrat` and the size-query-then-read pair, for callers outside the
//! I/O owner crate.

use std::ffi::{CStr, c_int};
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

/// How [`read_staged_fd`] and [`read_staged_at`] reach an entry through a
/// held descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorArm {
    /// `getxattrat(2)` (Linux 6.13): the kernel reads beneath the descriptor
    /// itself, with no path to build or resolve.
    Getxattrat,
    /// `lgetxattr(2)` on the descriptor's `/proc/self/fd/N` link.
    Procfs,
}
/// The arm descriptor reads take: `getxattrat(2)` when the probe found it
/// ([`getxattrat_support`]), else the `/proc/self/fd` link when procfs is
/// mounted, else `None`. Decided once per process.
pub fn descriptor_arm() -> Option<DescriptorArm> {
    #[cfg(any(test, feature = "test-seams"))]
    if let Some(arm) = crate::test_seams::forced_xattr_arm() {
        return Some(arm);
    }
    static ARM: std::sync::OnceLock<Option<DescriptorArm>> = std::sync::OnceLock::new();
    *ARM.get_or_init(|| arm_for(getxattrat_support(), proc_fd_mounted()))
}
/// The descriptor arm for a probe result and procfs presence.
fn arm_for(support: GetxattratSupport, proc_mounted: bool) -> Option<DescriptorArm> {
    if support.is_supported() {
        Some(DescriptorArm::Getxattrat)
    } else {
        proc_mounted.then_some(DescriptorArm::Procfs)
    }
}
/// What the once-per-process `getxattrat(2)` probe answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GetxattratSupport {
    /// `EINVAL`: the one answer of a kernel that implements the call and
    /// lets this process make it.
    Supported,
    /// Any other answer, so the call is never made in this process: the
    /// errno, or `None` for a success no kernel gives.
    Unsupported(Option<i32>),
    /// No syscall number was checked for this architecture; no call is made.
    NotBuilt,
}
impl GetxattratSupport {
    /// Whether descriptor reads may use `getxattrat(2)`.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
    /// The probe's raw answer, classified.
    fn from_answer(answer: Result<usize, i32>) -> Self {
        match answer {
            Err(libc::EINVAL) => Self::Supported,
            Err(errno) => Self::Unsupported(Some(errno)),
            Ok(_) => Self::Unsupported(None),
        }
    }
    /// The line logged once per process when a built arm is switched off,
    /// naming the probe's answer and where reads go instead.
    fn notice(self, proc_mounted: bool) -> Option<String> {
        let answer = match self {
            Self::Supported | Self::NotBuilt => return None,
            Self::Unsupported(None) => "success".to_owned(),
            Self::Unsupported(Some(errno)) => {
                format!("{} ({})", errno_name(errno), logging::strerror(errno))
            }
        };
        let route = if proc_mounted {
            "xattr reads go through /proc/self/fd"
        } else {
            "/proc/self/fd is not mounted, xattr reads go by path"
        };
        Some(format!(
            "getxattrat(2) unavailable: probe returned {answer}; {route}"
        ))
    }
}
/// The symbolic name of the errnos a probe is expected to meet.
fn errno_name(errno: i32) -> String {
    match errno {
        libc::ENOSYS => "ENOSYS".to_owned(),
        libc::EPERM => "EPERM".to_owned(),
        libc::EACCES => "EACCES".to_owned(),
        _ => format!("errno {errno}"),
    }
}
/// Whether this process may call `getxattrat(2)`, decided by one probe
/// before first use and never revised: an error from a real read after a
/// passing probe is that read's error.
///
/// The probe passes a `struct xattr_args` size of 0. A kernel with the call
/// rejects that with `EINVAL` before it reads any argument or path
/// (fs/xattr.c `getxattrat`, `usize < XATTR_ARGS_SIZE_VER0`: lines 872-873
/// in Linux 6.13, 889-890 in 7.3), so the answer depends on no file. A
/// kernel without the call answers `ENOSYS`, as does a seccomp filter such as
/// podman's default profile; Docker's older default profile answers `EPERM`
/// (its `defaultErrnoRet`). Anything but `EINVAL` switches the arm off for
/// the process, logged once at `--debug=IO` level 1, the level of the
/// io_uring probe's line.
pub fn getxattrat_support() -> GetxattratSupport {
    static SUPPORT: std::sync::OnceLock<GetxattratSupport> = std::sync::OnceLock::new();
    probe_once(&SUPPORT, at::probe, proc_fd_mounted())
}
/// `cell`'s probe result, running `probe` and logging its notice the first
/// time only.
fn probe_once(
    cell: &std::sync::OnceLock<GetxattratSupport>,
    probe: impl FnOnce() -> Option<Result<usize, i32>>,
    proc_mounted: bool,
) -> GetxattratSupport {
    *cell.get_or_init(|| {
        let support = probe().map_or(GetxattratSupport::NotBuilt, GetxattratSupport::from_answer);
        if let Some(line) = support.notice(proc_mounted) {
            logging::debug_log!(Io, 1, "{line}");
        }
        support
    })
}
/// Whether descriptor reads ([`read_staged_fd`], [`read_staged_at`]) are
/// available ([`descriptor_arm`] is not `None`).
///
/// A chroot without `/proc` on a kernel without `getxattrat(2)` answers `false`, and the caller reads by
/// path instead, as upstream always does.
pub fn fd_reads_supported() -> bool {
    descriptor_arm().is_some()
}
/// Whether `/proc/self/fd` is mounted.
pub(crate) fn proc_fd_mounted() -> bool {
    Path::new("/proc/self/fd").is_dir()
}
/// The `Unsupported` query failure of a descriptor read with no arm.
fn no_descriptor_arm() -> crate::xattr_staged::StagedRead {
    crate::xattr_staged::StagedRead::Query(io::Error::new(
        io::ErrorKind::Unsupported,
        "neither getxattrat(2) nor /proc/self/fd is available",
    ))
}
/// Room for a `NAME_MAX` leaf or an `XATTR_NAME_MAX` name, both 255 bytes
/// (linux/limits.h), and its NUL.
const NAME_BUF: usize = 256;
/// `bytes` NUL-terminated in `buf` without allocating. Longer than the
/// kernel accepts is `too_long`, the errno the kernel itself gives; an
/// interior NUL is `EINVAL`.
fn nul_terminated<'a>(
    buf: &'a mut [u8; NAME_BUF],
    bytes: &[u8],
    too_long: i32,
) -> io::Result<&'a CStr> {
    let Some(slot) = buf.get_mut(..=bytes.len()) else {
        return Err(io::Error::from_raw_os_error(too_long));
    };
    slot[..bytes.len()].copy_from_slice(bytes);
    slot[bytes.len()] = 0;
    CStr::from_bytes_with_nul(slot).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}
/// The raw `getxattrat(2)` call, on the architectures whose syscall number
/// was checked against the kernel's uapi headers.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
mod at {
    use std::ffi::{CStr, c_int, c_long};
    use std::io;
    use std::os::fd::RawFd;
    /// `__NR_getxattrat`: /usr/include/asm/unistd_64.h:381 on x86_64, and
    /// /usr/include/asm-generic/unistd.h:846, the table aarch64 uses.
    const SYS_GETXATTRAT: c_long = 464;
    /// `struct xattr_args`, /usr/include/linux/xattr.h:25-29: `value` is an
    /// `__aligned_u64`, so the struct is 16 bytes, 8-aligned.
    #[repr(C, align(8))]
    struct XattrArgs {
        value: u64,
        size: u32,
        flags: u32,
    }
    /// The support probe's raw answer: the call with a `struct xattr_args`
    /// size of 0, which a kernel with the call refuses with `EINVAL` before
    /// it reads any other argument (see `super::getxattrat_support`).
    pub(super) fn probe() -> Option<Result<usize, i32>> {
        Some(
            call(libc::AT_FDCWD, c"", 0, c"", &mut [], 0)
                .map_err(|error| error.raw_os_error().unwrap_or(0)),
        )
    }
    /// `getxattrat(dirfd, path, at_flags, name, {buf, buf.len(), 0})`: the
    /// value's length, or the size query when `buf` is empty.
    pub(super) fn getxattrat(
        dirfd: RawFd,
        path: &CStr,
        at_flags: c_int,
        name: &CStr,
        buf: &mut [u8],
    ) -> io::Result<usize> {
        call(dirfd, path, at_flags, name, buf, size_of::<XattrArgs>())
    }
    /// The raw call, passing the first `args_len` bytes of the arguments
    /// (at most the whole struct).
    #[allow(unsafe_code)]
    fn call(
        dirfd: RawFd,
        path: &CStr,
        at_flags: c_int,
        name: &CStr,
        buf: &mut [u8],
        args_len: usize,
    ) -> io::Result<usize> {
        let mut args = XattrArgs {
            value: buf.as_mut_ptr().addr() as u64,
            size: u32::try_from(buf.len()).unwrap_or(u32::MAX),
            flags: 0,
        };
        let args_len = args_len.min(size_of::<XattrArgs>());
        // SAFETY: rustix 1.1.6, nix 0.31.3 and libc 0.2.191 have no
        // getxattrat binding, so it is called raw. `path` and `name` are
        // NUL-terminated and outlive the call; `args` is a live, aligned
        // `struct xattr_args` and the kernel reads at most `args_len` bytes
        // of it, never more than its size; the kernel writes at most
        // `args.size` bytes, never more than `buf.len()`, into `buf`, which
        // is exclusively borrowed for the call.
        let rc = unsafe {
            libc::syscall(
                SYS_GETXATTRAT,
                dirfd,
                path.as_ptr(),
                at_flags,
                name.as_ptr(),
                &raw mut args,
                args_len,
            )
        };
        usize::try_from(rc).map_err(|_| io::Error::last_os_error())
    }
}
/// Without a checked syscall number the call is never made: descriptor
/// reads take the `/proc/self/fd` arm.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
mod at {
    use std::ffi::{CStr, c_int};
    use std::io;
    use std::os::fd::RawFd;
    pub(super) fn probe() -> Option<Result<usize, i32>> {
        None
    }
    pub(super) fn getxattrat(
        _dirfd: RawFd,
        _path: &CStr,
        _at_flags: c_int,
        _name: &CStr,
        _buf: &mut [u8],
    ) -> io::Result<usize> {
        Err(io::Error::from_raw_os_error(libc::ENOSYS))
    }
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
/// Attribute `name` read through `getxattrat(2)` as `sized_read` reads it.
fn read_staged_getxattrat(
    dirfd: RawFd,
    path: &CStr,
    at_flags: c_int,
    name: &[u8],
    expected_len: usize,
) -> crate::xattr_staged::StagedRead {
    let mut buf = [0; NAME_BUF];
    let name = match nul_terminated(&mut buf, name, libc::ERANGE) {
        Ok(name) => name,
        Err(error) => return crate::xattr_staged::StagedRead::Query(error),
    };
    sized_read(
        expected_len,
        || at::getxattrat(dirfd, path, at_flags, name, &mut []),
        |value| at::getxattrat(dirfd, path, at_flags, name, value),
    )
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
/// Reads attribute `name` of the entry open as descriptor `fd`: one read of
/// `expected_len` bytes, or upstream's size query and read when that one
/// cannot return the value (see `sized_read`), never retrying.
///
/// The read is `getxattrat(2)` on the descriptor itself (`AT_EMPTY_PATH`),
/// or, on a kernel without it, `getxattr(2)` on the descriptor's
/// `/proc/self/fd/N` link, which the kernel resolves to the open entry
/// without a path walk ([`descriptor_arm`]). Either way a held read
/// descriptor is reused rather than reopened. `fd` must stay open for the
/// call. A value that changes between the query and the read is reported, as
/// upstream reports it, rather than read again. Every failure is a
/// [`crate::xattr_staged::StagedRead`] stage; with no arm
/// ([`fd_reads_supported`] false) the query stage is `Unsupported`.
pub fn read_staged_fd(
    fd: RawFd,
    name: &[u8],
    expected_len: usize,
) -> crate::xattr_staged::StagedRead {
    use crate::xattr_staged::StagedRead;
    match descriptor_arm() {
        Some(DescriptorArm::Getxattrat) => {
            read_staged_getxattrat(fd, c"", libc::AT_EMPTY_PATH, name, expected_len)
        }
        Some(DescriptorArm::Procfs) => {
            let mut buf = [0; PROC_FD_PATH_MAX];
            match proc_fd_path(&mut buf, fd, None) {
                Ok(link) => read_staged_link(link, true, name, expected_len),
                Err(error) => StagedRead::Query(error),
            }
        }
        None => no_descriptor_arm(),
    }
}

/// Reads attribute `name` of the entry `leaf` names in the directory open as
/// `dir`, never following a symlinked `leaf`, as [`read_staged_fd`] reads.
///
/// The read is `getxattrat(2)` with `AT_SYMLINK_NOFOLLOW` on `dir` and
/// `leaf`, or, on a kernel without it, `lgetxattr(2)` on
/// `/proc/self/fd/<dir>/<leaf>` ([`descriptor_arm`]): the kernel looks
/// `leaf` up in the held directory, so no parent is walked by path and
/// nothing is opened - the reads upstream's `get_xattr_data()` makes,
/// against a confined parent. A `leaf` with a `/` would walk further and is
/// refused with `EINVAL` at the query. With no arm ([`fd_reads_supported`]
/// false) the query stage is `Unsupported`.
///
/// upstream: xattrs.c:197-240 `get_xattr_data()` with fd -1.
pub fn read_staged_at(
    dir: BorrowedFd<'_>,
    leaf: &std::ffi::OsStr,
    name: &[u8],
    expected_len: usize,
) -> crate::xattr_staged::StagedRead {
    use crate::xattr_staged::StagedRead;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    if leaf.as_bytes().contains(&b'/') {
        return StagedRead::Query(io::Error::from_raw_os_error(libc::EINVAL));
    }
    match descriptor_arm() {
        Some(DescriptorArm::Getxattrat) => {
            let mut buf = [0; NAME_BUF];
            match nul_terminated(&mut buf, leaf.as_bytes(), libc::ENAMETOOLONG) {
                Ok(leaf) => read_staged_getxattrat(
                    dir.as_raw_fd(),
                    leaf,
                    libc::AT_SYMLINK_NOFOLLOW,
                    name,
                    expected_len,
                ),
                Err(error) => StagedRead::Query(error),
            }
        }
        Some(DescriptorArm::Procfs) => {
            let mut buf = [0; PROC_FD_PATH_MAX];
            match proc_fd_path(&mut buf, dir.as_raw_fd(), Some(leaf.as_bytes())) {
                Ok(link) => read_staged_link(link, false, name, expected_len),
                Err(error) => StagedRead::Query(error),
            }
        }
        None => no_descriptor_arm(),
    }
}
/// [`read_staged`] by a NUL-terminated path, following a final symlink only
/// when `follow` is set.
fn read_staged_link(
    path: &CStr,
    follow: bool,
    name: &[u8],
    expected_len: usize,
) -> crate::xattr_staged::StagedRead {
    use rustix::fs::{getxattr, getxattr_query, lgetxattr, lgetxattr_query};
    sized_read(
        expected_len,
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
    use std::os::fd::{AsFd, AsRawFd};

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
        crate::test_seams::for_each_xattr_arm(|_| {
            let (dir, path) = xattr_file();
            std::os::unix::fs::symlink(&path, dir.path().join("link")).expect("symlink");
            let parent = File::open(dir.path()).expect("open the parent");
            let leaf = path.file_name().expect("leaf");
            assert_eq!(
                outcome(read_staged_at(parent.as_fd(), leaf, NAME.as_bytes(), LEN)),
                Ok(b"probe".to_vec())
            );
            assert_eq!(
                outcome(read_staged_at(
                    parent.as_fd(),
                    "link".as_ref(),
                    NAME.as_bytes(),
                    LEN
                )),
                Err(Some(libc::ENODATA)),
                "the link has no user xattr; its target's value must not be read"
            );
        });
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
    /// A descriptor read reaches the open entry's value whether the length
    /// the file list found still holds, is unknown, or is shorter or longer
    /// than the value now.
    #[test]
    fn a_descriptor_read_returns_the_open_entrys_value() {
        crate::test_seams::for_each_xattr_arm(|arm| {
            let (_dir, path) = xattr_file();
            let file = File::open(&path).expect("open");
            for expected_len in [LEN, 0, 2, 40] {
                assert_eq!(
                    outcome(read_staged_fd(
                        file.as_raw_fd(),
                        NAME.as_bytes(),
                        expected_len
                    )),
                    Ok(b"probe".to_vec()),
                    "{arm:?}, expected_len {expected_len}"
                );
            }
        });
    }
    /// One read answers a value still the length the file list found, or
    /// shorter; a value that grew, vanished or has no known length costs
    /// upstream's size query and read too, and a vanished one fails at the
    /// query, where upstream reports it. A zero length is never passed as a
    /// read buffer, which the kernel would take for a size query.
    #[test]
    fn a_value_of_the_listed_length_or_shorter_costs_one_call() {
        crate::test_seams::for_each_xattr_arm(|arm| {
            let (dir, path) = xattr_file();
            let parent = File::open(dir.path()).expect("open the parent");
            let leaf = path.file_name().expect("leaf");
            let read = |expected_len| {
                let before = crate::test_seams::xattr_calls();
                let read = read_staged_at(parent.as_fd(), leaf, NAME.as_bytes(), expected_len);
                let calls = crate::test_seams::xattr_calls() - before;
                let read = match read {
                    StagedRead::Query(error) => Err(error.raw_os_error()),
                    other => outcome(other).map_err(|_| None),
                };
                (read, calls)
            };
            let probe = Ok(b"probe".to_vec());
            assert_eq!(read(LEN), (probe.clone(), 1), "unchanged, {arm:?}");
            assert_eq!(read(40), (probe.clone(), 1), "shrunk, {arm:?}");
            assert_eq!(read(2), (probe.clone(), 3), "grown, {arm:?}");
            assert_eq!(read(0), (probe, 2), "length unknown, {arm:?}");
            set(XattrTarget::NoFollow(&path), NAME, b"").expect("set empty");
            assert_eq!(read(LEN), (Ok(Vec::new()), 1), "emptied, {arm:?}");
            assert_eq!(read(0), (Ok(Vec::new()), 1), "empty, {arm:?}");
            remove(XattrTarget::NoFollow(&path), NAME).expect("remove");
            assert_eq!(read(LEN), (Err(Some(libc::ENODATA)), 2), "removed, {arm:?}");
        });
    }
    /// The real probe: a kernel older than 6.13 answers `ENOSYS`; a 6.13 or
    /// later kernel answers `EINVAL` unless a seccomp filter answers first,
    /// in which case the arm is off and the reason is printed. Descriptor
    /// reads then take the arm the probe chose.
    #[test]
    fn a_kernel_with_getxattrat_reads_through_it() {
        let support = getxattrat_support();
        let release = crate::test_seams::kernel_release();
        eprintln!("getxattrat probe on kernel {release}: {support:?}");
        if crate::test_seams::kernel_has_getxattrat() {
            if !support.is_supported() {
                eprintln!(
                    "getxattrat arm NOT RUN: kernel {release} has the call but the probe got {support:?} (a seccomp filter)"
                );
            }
        } else {
            assert_eq!(support, GetxattratSupport::Unsupported(Some(libc::ENOSYS)));
        }
        assert_eq!(descriptor_arm(), arm_for(support, proc_fd_mounted()));
    }
    /// Only `EINVAL` from the probe turns the arm on; `ENOSYS`, `EPERM`, any
    /// other errno and a success all leave procfs (or nothing) in charge.
    #[test]
    fn only_einval_from_the_probe_turns_the_arm_on() {
        let classify = GetxattratSupport::from_answer;
        assert_eq!(classify(Err(libc::EINVAL)), GetxattratSupport::Supported);
        for errno in [libc::ENOSYS, libc::EPERM, libc::EACCES, libc::EFAULT] {
            let support = classify(Err(errno));
            assert_eq!(support, GetxattratSupport::Unsupported(Some(errno)));
            assert_eq!(arm_for(support, true), Some(DescriptorArm::Procfs));
            assert_eq!(arm_for(support, false), None);
        }
        assert_eq!(classify(Ok(0)), GetxattratSupport::Unsupported(None));
        assert_eq!(
            arm_for(GetxattratSupport::Supported, false),
            Some(DescriptorArm::Getxattrat)
        );
        assert_eq!(
            arm_for(GetxattratSupport::NotBuilt, true),
            Some(DescriptorArm::Procfs)
        );
    }
    /// The probe runs once however often support is asked for, and an
    /// unsupported answer logs exactly one `--debug=IO` line naming the
    /// errno and its text; a passing probe logs nothing.
    #[test]
    fn an_unsupported_probe_is_logged_once_with_its_errno() {
        let mut io = logging::VerbosityConfig::default();
        io.debug.io = 1;
        let cases = [
            (
                Some(Err(libc::ENOSYS)),
                true,
                Some(
                    "getxattrat(2) unavailable: probe returned ENOSYS (Function not implemented); xattr reads go through /proc/self/fd",
                ),
            ),
            (
                Some(Err(libc::EPERM)),
                true,
                Some(
                    "getxattrat(2) unavailable: probe returned EPERM (Operation not permitted); xattr reads go through /proc/self/fd",
                ),
            ),
            (
                Some(Err(libc::EBADF)),
                false,
                Some(
                    "getxattrat(2) unavailable: probe returned errno 9 (Bad file descriptor); /proc/self/fd is not mounted, xattr reads go by path",
                ),
            ),
            (
                Some(Ok(0)),
                true,
                Some(
                    "getxattrat(2) unavailable: probe returned success; xattr reads go through /proc/self/fd",
                ),
            ),
            (Some(Err(libc::EINVAL)), true, None),
            (None, true, None),
        ];
        for (answer, proc_mounted, line) in cases {
            logging::init(io.clone());
            logging::drain_events();
            let cell = std::sync::OnceLock::new();
            let probes = std::cell::Cell::new(0);
            for _ in 0..50 {
                probe_once(
                    &cell,
                    || {
                        probes.set(probes.get() + 1);
                        answer
                    },
                    proc_mounted,
                );
            }
            assert_eq!(probes.get(), 1, "{answer:?}");
            let lines: Vec<String> = logging::drain_events()
                .into_iter()
                .map(|event| match event {
                    logging::DiagnosticEvent::Debug {
                        flag: logging::DebugFlag::Io,
                        level: 1,
                        message,
                        ..
                    } => message,
                    other => panic!("unexpected event {other:?}"),
                })
                .collect();
            assert_eq!(
                lines,
                line.map(str::to_owned).into_iter().collect::<Vec<_>>(),
                "{answer:?}"
            );
        }
    }
    /// At default verbosity the line is not printed: default output stays
    /// rsync 3.5.2's.
    #[test]
    fn the_unsupported_line_is_silent_by_default() {
        logging::init(logging::VerbosityConfig::default());
        logging::drain_events();
        probe_once(
            &std::sync::OnceLock::new(),
            || Some(Err(libc::ENOSYS)),
            true,
        );
        assert!(logging::drain_events().is_empty());
    }
    /// After a passing probe a real read's error is that read's error: it is
    /// reported as such and the arm stays on.
    #[test]
    fn a_read_error_after_a_passing_probe_keeps_the_arm() {
        if !getxattrat_support().is_supported() {
            eprintln!(
                "NOT RUN: getxattrat(2) unsupported here ({:?})",
                getxattrat_support()
            );
            return;
        }
        let read = sized_read(
            LEN,
            || Err(io::Error::from_raw_os_error(libc::EPERM)),
            |_| Err(io::Error::from_raw_os_error(libc::EPERM)),
        );
        assert_eq!(outcome(read), Err(Some(libc::EPERM)));
        let (dir, _) = xattr_file();
        let parent = File::open(dir.path()).expect("open the parent");
        assert_eq!(
            outcome(read_staged_at(
                parent.as_fd(),
                "absent".as_ref(),
                NAME.as_bytes(),
                LEN
            )),
            Err(Some(libc::ENOENT))
        );
        assert_eq!(getxattrat_support(), GetxattratSupport::Supported);
        assert_eq!(descriptor_arm(), Some(DescriptorArm::Getxattrat));
    }
    /// Both arms refuse a leaf or attribute name longer than the kernel
    /// accepts with the kernel's own errno, and one holding a NUL with
    /// `EINVAL`, never truncating it into another name; the longest legal
    /// leaf is looked up.
    #[test]
    fn both_arms_refuse_overlong_and_nul_names_alike() {
        crate::test_seams::for_each_xattr_arm(|arm| {
            let (dir, path) = xattr_file();
            let parent = File::open(dir.path()).expect("open the parent");
            let beneath = |leaf: &std::ffi::OsStr, name: &[u8]| {
                outcome(read_staged_at(parent.as_fd(), leaf, name, LEN))
            };
            let leaf = path.file_name().expect("leaf");
            let longest = "y".repeat(255);
            assert_eq!(
                beneath(longest.as_ref(), NAME.as_bytes()),
                Err(Some(libc::ENOENT)),
                "{arm:?}"
            );
            let overlong = "y".repeat(256);
            assert_eq!(
                beneath(overlong.as_ref(), NAME.as_bytes()),
                Err(Some(libc::ENAMETOOLONG)),
                "{arm:?}"
            );
            let name = format!("user.{}", "x".repeat(251));
            assert_eq!(
                beneath(leaf, name.as_bytes()),
                Err(Some(libc::ERANGE)),
                "{arm:?}"
            );
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                beneath(std::ffi::OsStr::from_bytes(b"f\0g"), NAME.as_bytes()),
                Err(Some(libc::EINVAL)),
                "{arm:?}"
            );
        });
    }
    /// A leaf with a `/` would walk past the held parent, so it is refused
    /// before any lookup: an existing file one level down stays unread.
    #[test]
    fn a_read_beneath_a_directory_refuses_a_multi_component_leaf() {
        crate::test_seams::for_each_xattr_arm(|_| {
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
                    NAME.as_bytes(),
                    LEN
                )),
                Err(Some(libc::EINVAL))
            );
        });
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
        crate::test_seams::for_each_xattr_arm(|_| {
            let (dir, path) = xattr_file();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            let parent = File::open(dir.path()).expect("open the parent");
            let leaf = path.file_name().expect("leaf");
            assert_eq!(
                outcome(read_staged_at(parent.as_fd(), leaf, NAME.as_bytes(), LEN)),
                outcome(read_staged(XattrTarget::NoFollow(&path), NAME, LEN)),
            );
        });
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
