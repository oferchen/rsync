//! Positioned extended-attribute reads (macOS).
//!
//! The macOS kernel returns at most 64 MiB from one `getxattr(2)` call for the
//! resource fork (`com.apple.ResourceFork`). Upstream re-issues the call with a
//! rising `position` until the whole value is read; the `xattr` crate and
//! `rustix` issue a single positionless call and would truncate it.
//!
//! upstream: lib/sysxattrs.c:95-115 `sys_lgetxattr()` (`GETXATTR_FETCH_LIMIT`).

use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Reads the whole value of attribute `name` on `path`, or `Ok(None)` when it
/// is absent (`ENOATTR`).
///
/// The size is probed first (a size-0 call returns the full length, uncapped
/// by the fetch limit), then read in chunks with a rising `position`. An
/// ordinary attribute completes in one call. A value that shrinks between the
/// probe and the read is returned at its read length.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] for a NUL byte in `path` or `name`,
/// otherwise the operating system's error unchanged.
pub fn read_full(path: &Path, name: &[u8], follow_symlinks: bool) -> io::Result<Option<Vec<u8>>> {
    let options = if follow_symlinks {
        0
    } else {
        libc::XATTR_NOFOLLOW
    };
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "xattr name contains NUL byte"))?;

    let total = match getxattr(&c_path, &c_name, &mut [], 0, options) {
        Ok(total) => total,
        Err(err) if err.raw_os_error() == Some(libc::ENOATTR) => return Ok(None),
        Err(err) => return Err(err),
    };

    let mut buf = vec![0u8; total];
    let mut offset = 0;
    while offset < total {
        let position = u32::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "xattr value exceeds 4 GiB"))?;
        match getxattr(&c_path, &c_name, &mut buf[offset..], position, options) {
            Ok(0) => break,
            Ok(got) => offset += got,
            Err(err) if err.raw_os_error() == Some(libc::ENOATTR) => return Ok(None),
            Err(err) => return Err(err),
        }
    }
    buf.truncate(offset);
    Ok(Some(buf))
}

/// The kernel's single-call ceiling for the resource fork.
/// upstream: lib/sysxattrs.c:28 `GETXATTR_FETCH_LIMIT`.
const FETCH_LIMIT: usize = 64 * 1024 * 1024;

/// Reads attribute `name` of `path` without following a final symlink, as
/// upstream's `get_xattr_data()` does on macOS.
///
/// A size query, then `sys_lgetxattr()`, which continues a resource fork
/// past the 64 MiB ceiling with positioned calls and stops at the first
/// failing or empty one. Nothing is retried; see
/// [`crate::xattr_staged::StagedRead`].
///
/// upstream: lib/sysxattrs.c:95-115 `sys_lgetxattr()`.
pub fn read_staged(path: &Path, name: &[u8]) -> crate::xattr_staged::StagedRead {
    use crate::xattr_staged::{StagedRead, staged};
    let invalid = |what| io::Error::new(io::ErrorKind::InvalidInput, what);
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return StagedRead::Query(invalid("path contains NUL byte"));
    };
    let Ok(c_name) = CString::new(name) else {
        return StagedRead::Query(invalid("xattr name contains NUL byte"));
    };
    let options = libc::XATTR_NOFOLLOW;
    staged(
        || getxattr(&c_path, &c_name, &mut [], 0, options),
        |buf| {
            let first = getxattr(&c_path, &c_name, buf, 0, options)?;
            if first != FETCH_LIMIT || first >= buf.len() {
                return Ok(first);
            }
            let mut retrieved = first;
            while retrieved < buf.len() {
                let Ok(position) = u32::try_from(retrieved) else {
                    break;
                };
                match getxattr(&c_path, &c_name, &mut buf[retrieved..], position, options) {
                    Ok(got) if got > 0 => retrieved += got,
                    _ => break,
                }
            }
            Ok(retrieved)
        },
    )
}

/// One `getxattr(2)` call into `buf` at `position`; an empty `buf` queries the
/// value's size.
#[allow(unsafe_code)]
fn getxattr(
    path: &CStr,
    name: &CStr,
    buf: &mut [u8],
    position: u32,
    options: libc::c_int,
) -> io::Result<usize> {
    let value = if buf.is_empty() {
        std::ptr::null_mut()
    } else {
        buf.as_mut_ptr().cast::<libc::c_void>()
    };
    // SAFETY: `path` and `name` are NUL-terminated C strings that outlive the
    // call. `value` is null with size 0 (a size query) or points at `buf`,
    // which is valid for writes of `buf.len()` bytes for the whole call.
    let ret = unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            value,
            buf.len(),
            position,
            options,
        )
    };
    usize::try_from(ret).map_err(|_| io::Error::last_os_error())
}
