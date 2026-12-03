//! NTFS reparse points opened without being followed, and their raw
//! `REPARSE_DATA_BUFFER`.
//!
//! No upstream counterpart: upstream rsync runs under Cygwin on Windows and
//! never reads reparse data itself.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

use crate::to_extended_path;

/// Largest `REPARSE_DATA_BUFFER` the kernel returns
/// (`MAXIMUM_REPARSE_DATA_BUFFER_SIZE`, `winnt.h`).
pub const MAXIMUM_DATA_SIZE: usize = 16 * 1024;

/// Opens `path` itself rather than the target it points at.
///
/// `FILE_FLAG_OPEN_REPARSE_POINT` stops the open from following the reparse
/// point and `FILE_FLAG_BACKUP_SEMANTICS` lets directories (junctions,
/// directory symlinks, mount points) open too. Only `FILE_READ_ATTRIBUTES`
/// is requested, and read and write sharing stay allowed so a concurrent
/// enumerator is never blocked. The path goes through [`to_extended_path`]
/// so entries past `MAX_PATH` stay reachable.
///
/// # Errors
///
/// Returns the `CreateFileW` error with its raw OS code.
pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(to_extended_path(path))
}

/// Reads the reparse data of an entry opened with [`open`]
/// (`FSCTL_GET_REPARSE_POINT`), truncated to the bytes the kernel returned.
///
/// # Errors
///
/// Returns the `DeviceIoControl` error with its raw OS code, for example
/// `ERROR_NOT_A_REPARSE_POINT` for an ordinary file.
pub fn read_data(handle: &impl AsRawHandle) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0u8; MAXIMUM_DATA_SIZE];
    let mut returned: u32 = 0;
    // SAFETY: the handle is borrowed open for the whole call; `buffer` is
    // `MAXIMUM_DATA_SIZE` writable bytes, the length passed; `returned` is a
    // live local; the control code takes no input buffer and the call is
    // synchronous (no OVERLAPPED).
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            ptr::null(),
            0,
            buffer.as_mut_ptr().cast(),
            MAXIMUM_DATA_SIZE as u32,
            &raw mut returned,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    buffer.truncate(returned as usize);
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `IO_REPARSE_TAG_MOUNT_POINT` (`winnt.h`), the tag of a junction.
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

    /// A junction opens as itself and its data carries the mount-point tag;
    /// following it would have opened the target directory, which has none.
    #[test]
    fn junction_data_carries_the_mount_point_tag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        std::fs::create_dir(&target).expect("create target");
        let status = std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/j")
            .arg(&link)
            .arg(&target)
            .status()
            .expect("run mklink");
        assert!(status.success(), "mklink /j failed: {status}");

        let data = read_data(&open(&link).expect("open junction")).expect("read data");
        let tag = u32::from_le_bytes(data[..4].try_into().expect("tag bytes"));
        assert_eq!(tag, IO_REPARSE_TAG_MOUNT_POINT);
    }

    #[test]
    fn ordinary_file_has_no_reparse_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"x").expect("write");
        let err = read_data(&open(&file).expect("open file")).expect_err("not a reparse point");
        // ERROR_NOT_A_REPARSE_POINT
        assert_eq!(err.raw_os_error(), Some(4390));
    }

    #[test]
    fn open_of_a_missing_path_reports_not_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = open(&dir.path().join("missing")).expect_err("missing path");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
