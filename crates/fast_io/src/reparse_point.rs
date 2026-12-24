//! NTFS reparse points opened without being followed, and their raw
//! `REPARSE_DATA_BUFFER`.
//!
//! No upstream counterpart: upstream rsync runs under Cygwin on Windows and
//! never reads reparse data itself.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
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

/// `IO_REPARSE_TAG_MOUNT_POINT` (`winnt.h`), the tag of a junction and of a
/// volume mount point.
pub(crate) const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// `IO_REPARSE_TAG_SYMLINK` (`winnt.h`).
pub(crate) const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// `SYMLINK_FLAG_RELATIVE` ([MS-FSCC] 2.1.2.4).
pub(crate) const SYMLINK_FLAG_RELATIVE: u32 = 1;

/// Where a reparse point that `std` calls a symlink leads.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkTarget {
    /// A symlink whose target is relative to its own directory.
    Relative(PathBuf),
    /// The root of a volume, by its stored name: a mounted folder. A junction made by hand to the
    /// root of a volume carries the same data and cannot be told apart.
    Volume(OsString),
    /// Any other target: absolute, from the root of the drive, a junction, or
    /// data this crate does not know.
    Other,
}

/// Reads where the link `path` leads, without following it.
///
/// # Errors
///
/// The error of [`open`] or [`read_data`].
pub fn link_target(path: &Path) -> io::Result<LinkTarget> {
    target_of(&open(path)?)
}

/// [`link_target`] of an entry that is open already.
///
/// # Errors
///
/// The error of [`read_data`].
pub(crate) fn target_of(link: &File) -> io::Result<LinkTarget> {
    Ok(parse_link_target(&read_data(link)?))
}

/// [`link_target`] of a `REPARSE_DATA_BUFFER`; short data is
/// [`LinkTarget::Other`].
fn parse_link_target(data: &[u8]) -> LinkTarget {
    let u16_at = |at: usize| {
        data.get(at..at + 2)
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
    };
    let u32_at = |at: usize| Some(u32::from(u16_at(at)?) | u32::from(u16_at(at + 2)?) << 16);
    let name = |names: usize| {
        let start = names + usize::from(u16_at(8)?);
        let bytes = data.get(start..start + usize::from(u16_at(10)?))?;
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        Some(OsString::from_wide(&units))
    };
    let target = match u32_at(0) {
        Some(IO_REPARSE_TAG_SYMLINK) => {
            let relative = u32_at(16).is_some_and(|flags| flags & SYMLINK_FLAG_RELATIVE != 0);
            name(20)
                .map(PathBuf::from)
                .filter(|target| relative && !target.as_os_str().is_empty())
                .filter(|target| !target.has_root())
                .map(LinkTarget::Relative)
        }
        Some(IO_REPARSE_TAG_MOUNT_POINT) => name(16)
            .filter(|target| is_volume_root(target))
            .map(LinkTarget::Volume),
        _ => None,
    };
    target.unwrap_or(LinkTarget::Other)
}

/// Whether `target` is exactly `\??\Volume{GUID}\`, as Windows stores it for a
/// mounted folder.
///
/// Cygwin tests only the start (`winsup/cygwin/path.cc:2638-2644`, 3.6.12) and
/// so also enters a folder on a volume. No Windows tool mounts one; it is a
/// junction made by hand.
fn is_volume_root(target: &OsStr) -> bool {
    const PREFIX: &str = r"\??\Volume{";
    const GUID_LEN: usize = 36;
    target.to_str().is_some_and(|target| {
        target
            .get(..PREFIX.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(PREFIX))
            && target.get(PREFIX.len() + GUID_LEN..) == Some(r"}\")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `REPARSE_DATA_BUFFER` with `target` as its substitute name.
    fn data(tag: u32, flags: Option<u32>, target: &str) -> Vec<u8> {
        let name: Vec<u8> = target.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = u16::try_from(name.len()).expect("length");
        let mut data = tag.to_le_bytes().to_vec();
        data.extend([0; 4]);
        for field in [0, len, 0, 0] {
            data.extend(field.to_le_bytes());
        }
        data.extend(flags.into_iter().flat_map(u32::to_le_bytes));
        data.extend(name);
        data
    }

    /// Only a relative symlink may be followed; whatever is not understood
    /// must not be.
    #[test]
    fn link_targets_are_told_apart() {
        const VOLUME: &str = r"\??\Volume{1c428ef6-0000-0000-0000-010000000000}\";
        let symlink = |flags, target| data(IO_REPARSE_TAG_SYMLINK, Some(flags), target);
        let mount = |target| data(IO_REPARSE_TAG_MOUNT_POINT, None, target);
        let folder = format!("{VOLUME}k");
        let relative = LinkTarget::Relative(PathBuf::from(r"..\a"));
        for (data, expected) in [
            (symlink(1, r"..\a"), relative),
            (symlink(1, r"\a"), LinkTarget::Other),
            (symlink(1, ""), LinkTarget::Other),
            (symlink(0, r"\??\C:\a"), LinkTarget::Other),
            (symlink(0, VOLUME), LinkTarget::Other),
            (mount(VOLUME), LinkTarget::Volume(VOLUME.into())),
            (mount(&folder), LinkTarget::Other),
            (mount(r"\??\C:\a"), LinkTarget::Other),
            (data(0xA000_001D, None, "a"), LinkTarget::Other),
            (Vec::new(), LinkTarget::Other),
        ] {
            assert_eq!(parse_link_target(&data), expected, "{data:x?}");
        }
        let cut = &symlink(1, r"..\a")[..22];
        assert_eq!(parse_link_target(cut), LinkTarget::Other);
    }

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
