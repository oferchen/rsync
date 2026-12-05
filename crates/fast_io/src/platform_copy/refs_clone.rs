//! Windows ReFS block cloning through `FSCTL_DUPLICATE_EXTENTS_TO_FILE`.
//!
//! Files are opened with `std::fs::OpenOptions`, so every handle is owned by
//! a `File` and closed on every return path. Only the cluster-size query and
//! the ioctl itself remain FFI calls.
//!
//! upstream: ReFS block cloning is an oc-rsync optimization (no upstream equivalent).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, GetDiskFreeSpaceW};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE};

use super::dispatch::DuplicateExtentsParams;

/// Returns the cluster size of the volume holding `path`.
///
/// Every offset and length passed to the clone ioctl must be a multiple of it.
#[allow(unsafe_code)]
pub(super) fn cluster_size(path: &Path) -> io::Result<u64> {
    let root = path.ancestors().last().unwrap_or(path);
    let root_wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut sectors_per_cluster, mut bytes_per_sector) = (0u32, 0u32);
    let (mut free_clusters, mut total_clusters) = (0u32, 0u32);

    // SAFETY: `root_wide` is a NUL-terminated UTF-16 string that outlives the
    // call, and the four out-pointers address live stack `u32`s. The
    // `windows` crate's safe wrappers are not a dependency of fast_io, so the
    // windows-sys binding is called directly.
    let ok = unsafe {
        GetDiskFreeSpaceW(
            root_wide.as_ptr(),
            &raw mut sectors_per_cluster,
            &raw mut bytes_per_sector,
            &raw mut free_clusters,
            &raw mut total_clusters,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    match u64::from(sectors_per_cluster) * u64::from(bytes_per_sector) {
        0 => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cluster size is zero",
        )),
        size => Ok(size),
    }
}

/// Opens the clone source for reading, letting other readers share it.
pub(super) fn open_source(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

/// Opens the clone destination for read and write with exclusive access.
///
/// `create` truncates or creates the file (`CREATE_ALWAYS`); otherwise the
/// file must already exist (`OPEN_EXISTING`).
pub(super) fn open_destination(path: &Path, create: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(create)
        .share_mode(0)
        .open(path)
}

/// Clones the cluster-aligned range in `params` from `src` into `dst`.
#[allow(unsafe_code)]
pub(super) fn duplicate_extents(
    src: &File,
    dst: &File,
    params: &DuplicateExtentsParams,
) -> io::Result<()> {
    let to_i64 = |v: u64| {
        i64::try_from(v)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "clone range exceeds i64"))
    };
    let data = DUPLICATE_EXTENTS_DATA {
        FileHandle: src.as_raw_handle(),
        SourceFileOffset: to_i64(params.source_offset)?,
        TargetFileOffset: to_i64(params.target_offset)?,
        ByteCount: to_i64(params.byte_count)?,
    };
    let mut bytes_returned = 0u32;

    // SAFETY: both handles are owned by `File`s borrowed for the whole call,
    // `data` is a fully initialised DUPLICATE_EXTENTS_DATA whose size is
    // passed alongside it, no output buffer is requested, and
    // `bytes_returned` is a live stack `u32`. No OVERLAPPED is passed, so the
    // call is synchronous and nothing is referenced after it returns.
    let ok = unsafe {
        DeviceIoControl(
            dst.as_raw_handle(),
            FSCTL_DUPLICATE_EXTENTS_TO_FILE,
            std::ptr::from_ref(&data).cast(),
            std::mem::size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
            std::ptr::null_mut(),
            0,
            &raw mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
