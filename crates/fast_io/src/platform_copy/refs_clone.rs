//! Windows ReFS block cloning through `FSCTL_DUPLICATE_EXTENTS_TO_FILE`.
//!
//! Files are opened with `std::fs::OpenOptions`, so every handle is owned by
//! a `File` and closed on every return path. Only the two ioctls are FFI calls.
//!
//! upstream: ReFS block cloning is an oc-rsync optimization (no upstream equivalent).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_GET_INTEGRITY_INFORMATION,
    FSCTL_GET_INTEGRITY_INFORMATION_BUFFER,
};

use super::dispatch::DuplicateExtentsParams;

/// The cluster size of the ReFS volume that holds the open `entry`, a file or a
/// directory. Every offset and length passed to the clone ioctl must be a
/// multiple of it.
///
/// # Errors
///
/// The refusal of a file system that is not ReFS.
#[allow(unsafe_code)]
pub(crate) fn cluster_size(entry: &File) -> io::Result<u64> {
    let mut found = FSCTL_GET_INTEGRITY_INFORMATION_BUFFER::default();
    let mut returned = 0u32;

    // SAFETY: `entry` is borrowed for the whole call, `found` is a live value
    // of the size that is passed with it, and no input buffer is given. No
    // OVERLAPPED is passed, so the call is synchronous and nothing is
    // referenced after it returns. The `windows` crate's safe wrappers are not
    // a dependency of fast_io.
    let ok = unsafe {
        DeviceIoControl(
            entry.as_raw_handle(),
            FSCTL_GET_INTEGRITY_INFORMATION,
            std::ptr::null(),
            0,
            (&raw mut found).cast(),
            size_of::<FSCTL_GET_INTEGRITY_INFORMATION_BUFFER>() as u32,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    match found.ClusterSizeInBytes {
        0 => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cluster size is zero",
        )),
        size => Ok(u64::from(size)),
    }
}

/// [`cluster_size`] of `directory`, or `None` when it is not on ReFS. The
/// answer for the last directory is kept, so the files of one directory cost
/// one question.
pub(crate) fn directory_cluster_size(directory: &Arc<File>) -> Option<u64> {
    static LAST: Mutex<Option<(Weak<File>, Option<u64>)>> = Mutex::new(None);

    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((asked, answer)) = last.as_ref()
        && std::ptr::eq(asked.as_ptr(), Arc::as_ptr(directory))
    {
        return *answer;
    }
    let answer = cluster_size(directory).ok();
    *last = Some((Arc::downgrade(directory), answer));
    answer
}

/// Makes the empty file `destination` a clone of `source`: both share the
/// blocks until one is written.
///
/// # Errors
///
/// The error of a call; `destination` may then have any size.
pub(crate) fn clone_whole(source: &File, destination: &File, cluster_size: u64) -> io::Result<()> {
    let size = source.metadata()?.len();
    let aligned = size.next_multiple_of(cluster_size);
    // The ioctl clones whole clusters, so the destination must cover the
    // aligned length first; it is trimmed back to the real size afterwards.
    destination.set_len(aligned)?;
    for piece in pieces(aligned) {
        duplicate_extents(source, destination, &piece)?;
    }
    destination.set_len(size)
}

/// The most that one clone call gets. The limit is just below 4 GiB
/// (<https://learn.microsoft.com/windows/win32/fileio/block-cloning>); this is
/// a multiple of every cluster size.
const PIECE: u64 = 1 << 31;

/// The clone calls for a file of `length` bytes.
fn pieces(length: u64) -> impl Iterator<Item = DuplicateExtentsParams> {
    (0..length.div_ceil(PIECE)).map(move |index| {
        let offset = index * PIECE;
        DuplicateExtentsParams {
            source_offset: offset,
            target_offset: offset,
            byte_count: PIECE.min(length - offset),
        }
    })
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
            size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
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

#[cfg(test)]
mod tests {
    use super::{PIECE, pieces};

    #[test]
    fn pieces_cover_the_file_and_stay_below_the_limit() {
        let lengths = [(65_536, 1), (PIECE, 1), (PIECE + 65_536, 2), (5 << 30, 3)];
        for (length, count) in lengths {
            let mut end = 0;
            let mut calls = 0;
            for piece in pieces(length) {
                assert_eq!(piece.source_offset, end, "{length}");
                assert_eq!(piece.target_offset, end, "{length}");
                assert!(
                    piece.byte_count > 0 && piece.byte_count < 4 << 30,
                    "{length}"
                );
                end += piece.byte_count;
                calls += 1;
            }
            assert_eq!((end, calls), (length, count), "{length}");
        }
        assert_eq!(pieces(0).count(), 0);
    }
}
