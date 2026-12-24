//! Platform-specific dispatch functions for file copy operations.
//!
//! Each function is gated with `#[cfg]` attributes to compile only on
//! the appropriate platform, with stubs on unsupported platforms.

use std::io;
use std::path::Path;

use super::types::{CopyMethod, CopyResult};

/// Linux: try `FICLONE` (instant CoW), then `copy_file_range`, then `std::fs::copy`.
///
/// The dispatch chain prioritizes zero-data-copy methods:
/// 1. `FICLONE` ioctl - instant reflink on Btrfs/XFS/bcachefs (same device only)
/// 2. `copy_file_range` - zero-copy in kernel space (files >= 64KB)
/// 3. `std::fs::copy` - portable buffered fallback
#[cfg(target_os = "linux")]
pub(super) fn platform_copy_impl(src: &Path, dst: &Path, size_hint: u64) -> io::Result<CopyResult> {
    use std::fs::File;

    // REFLINK-2: skip the FICLONE attempt when the source and the
    // destination's parent directory are known to be on different filesystem
    // devices - the ioctl would only fail with EXDEV after we created (and
    // would then have to remove) the destination. An unknown result (`None`,
    // e.g. a stat error) still attempts the clone, which records the outcome.
    let cross_device = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_some_and(|parent| {
            matches!(crate::same_fs::paths_same_device(src, parent), Some(false))
        });

    // upstream: does not use FICLONE; this is an oc-rsync optimization.
    if !cross_device {
        match try_ficlone_impl(src, dst) {
            Ok(()) => return Ok(CopyResult::new(0, CopyMethod::Ficlone)),
            Err(_) => {
                let _ = std::fs::remove_file(dst);
            }
        }
    }

    // Matches the threshold used by the copy_file_range module.
    const CFR_THRESHOLD: u64 = 64 * 1024;

    if size_hint >= CFR_THRESHOLD {
        let source = File::open(src)?;
        let destination = File::create(dst)?;
        match crate::copy_file_range::copy_file_contents(&source, &destination, size_hint) {
            Ok(bytes) => {
                return Ok(CopyResult::new(bytes, CopyMethod::CopyFileRange));
            }
            Err(_) => {
                let _ = std::fs::remove_file(dst);
            }
        }
    }

    let bytes = std::fs::copy(src, dst)?;
    Ok(CopyResult::new(bytes, CopyMethod::StandardCopy))
}

/// macOS: try `clonefile` (CoW), then `fcopyfile` (kernel-accelerated), then `std::fs::copy`.
///
/// The dispatch chain prioritizes zero-data-copy methods:
/// 1. `clonefile` - instant CoW on APFS (fails on cross-device, HFS+, etc.)
/// 2. `fcopyfile` - kernel-accelerated data copy via file descriptors
/// 3. `std::fs::copy` - portable buffered fallback
#[cfg(target_os = "macos")]
pub(super) fn platform_copy_impl(
    src: &Path,
    dst: &Path,
    _size_hint: u64,
) -> io::Result<CopyResult> {
    match clonefile_impl(src, dst) {
        Ok(()) => {
            return Ok(CopyResult::new(0, CopyMethod::Clonefile));
        }
        Err(_) => {
            let _ = std::fs::remove_file(dst);
        }
    }

    // fcopyfile is a kernel-accelerated data-only copy faster than userspace
    // buffered copy on all macOS filesystems.
    match fcopyfile_impl(src, dst) {
        Ok(()) => {
            let metadata = std::fs::metadata(dst)?;
            return Ok(CopyResult::new(metadata.len(), CopyMethod::Copyfile));
        }
        Err(_) => {
            let _ = std::fs::remove_file(dst);
        }
    }

    let bytes = std::fs::copy(src, dst)?;
    Ok(CopyResult::new(bytes, CopyMethod::StandardCopy))
}

/// Windows: a block clone on a ReFS volume, otherwise `std::fs::copy`.
///
/// `FSCTL_DUPLICATE_EXTENTS_TO_FILE` is O(1) regardless of file size when both
/// files reside on the same ReFS volume.
#[cfg(target_os = "windows")]
pub(super) fn platform_copy_impl(
    src: &Path,
    dst: &Path,
    _size_hint: u64,
) -> io::Result<CopyResult> {
    let is_refs =
        crate::refs_detect::is_refs_filesystem(dst.parent().unwrap_or(dst)).unwrap_or(false);

    if is_refs {
        match try_refs_reflink_impl(src, dst) {
            Ok(()) => return Ok(CopyResult::new(0, CopyMethod::ReFsReflink)),
            Err(_) => {
                let _ = std::fs::remove_file(dst);
            }
        }
    }

    let bytes = std::fs::copy(src, dst)?;
    Ok(CopyResult::new(bytes, CopyMethod::StandardCopy))
}

/// Fallback for platforms without specialized copy optimizations.
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub(super) fn platform_copy_impl(
    src: &Path,
    dst: &Path,
    _size_hint: u64,
) -> io::Result<CopyResult> {
    let bytes = std::fs::copy(src, dst)?;
    Ok(CopyResult::new(bytes, CopyMethod::StandardCopy))
}

/// macOS `clonefile` FFI wrapper.
///
/// Used by both `platform_copy_impl` and the standalone `try_clonefile` function.
/// Isolated from the engine's `clonefile` module to avoid circular dependencies.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub(super) fn clonefile_impl(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let src_c = CString::new(src.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "source path contains null byte",
        )
    })?;
    let dst_c = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination path contains null byte",
        )
    })?;

    // SAFETY: Both pointers are valid, null-terminated C strings derived from
    // OsStr. The clonefile syscall is safe to call with valid path arguments.
    // Errors are returned via errno and converted to io::Error.
    let ret = unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };

    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// macOS `fcopyfile` FFI wrapper.
///
/// Uses `fcopyfile(3)` with `COPYFILE_DATA` to perform a kernel-accelerated
/// data-only copy between open file descriptors.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub(super) fn fcopyfile_impl(src: &Path, dst: &Path) -> io::Result<()> {
    use std::fs::File;
    use std::os::fd::AsRawFd;

    let src_file = File::open(src)?;
    let dst_file = File::create(dst)?;

    let src_fd = src_file.as_raw_fd();
    let dst_fd = dst_file.as_raw_fd();

    // fcopyfile(from_fd, to_fd, state, flags)
    // state=NULL means no progress callbacks or custom state.
    // COPYFILE_DATA copies only the data fork, not metadata.
    // SAFETY: Both file descriptors are valid and open, owned by the File
    // values above which outlive the call. NULL state is explicitly allowed
    // by the fcopyfile API. Errors are returned via the function return value
    // and errno.
    let ret = unsafe { libc::fcopyfile(src_fd, dst_fd, std::ptr::null_mut(), libc::COPYFILE_DATA) };

    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn clonefile_impl(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "clonefile is only available on macOS",
    ))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn fcopyfile_impl(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "fcopyfile is only available on macOS",
    ))
}

/// Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` reflink wrapper.
///
/// Creates a copy-on-write block clone on ReFS volumes. Both source and
/// destination must reside on the same ReFS volume. The ioctl requires
/// cluster-aligned offsets and byte count, so this function queries the
/// cluster size and rounds the file size up to the nearest cluster boundary.
///
/// # Constraints
///
/// - Both files must be on the same ReFS volume.
/// - ReFS cluster size is queried at runtime (typically 4KB or 64KB).
/// - The destination file is created and pre-sized to match the source.
/// - On failure, the caller is responsible for cleaning up the destination.
///
/// # References
///
/// - upstream: ReFS block cloning is an oc-rsync optimization (no upstream equivalent).
/// - Microsoft docs: `FSCTL_DUPLICATE_EXTENTS_TO_FILE` control code.
#[cfg(target_os = "windows")]
pub(super) fn try_refs_reflink_impl(src: &Path, dst: &Path) -> io::Result<()> {
    use super::refs_clone::{clone_whole, cluster_size, open_destination, open_source};

    let source = open_source(src)?;
    if source.metadata()?.len() == 0 {
        std::fs::File::create(dst)?;
        return Ok(());
    }
    let destination = open_destination(dst, true)?;
    let cluster_size = cluster_size(&destination)?;
    clone_whole(&source, &destination, cluster_size)
}

/// Windows ReFS partial-file reflink via `FSCTL_DUPLICATE_EXTENTS_TO_FILE`.
///
/// Clones a range of blocks from `src` into `dst` at the specified offsets.
/// Both `src_offset`, `dst_offset`, and `byte_count` must be cluster-aligned
/// (this function queries the cluster size and rounds accordingly). The
/// destination file must already exist and be large enough to hold the cloned
/// range at the target offset.
///
/// # Arguments
///
/// * `src` - Source file path (must exist and be readable)
/// * `dst` - Destination file path (must exist and be writable)
/// * `src_offset` - Byte offset in the source file to start cloning from
/// * `dst_offset` - Byte offset in the destination file to clone into
/// * `byte_count` - Number of bytes to clone (rounded up to cluster boundary)
///
/// # Constraints
///
/// - Both files must be on the same ReFS volume.
/// - Offsets and byte_count are rounded up to the volume's cluster size.
/// - The destination must be pre-sized to accommodate `dst_offset + aligned_byte_count`.
/// - On failure, partial state may remain - the caller should clean up.
///
/// # References
///
/// - upstream: ReFS block cloning is an oc-rsync optimization (no upstream equivalent).
/// - Microsoft docs: `FSCTL_DUPLICATE_EXTENTS_TO_FILE` control code.
#[cfg(target_os = "windows")]
pub(super) fn try_refs_reflink_range_impl(
    src: &Path,
    dst: &Path,
    src_offset: u64,
    dst_offset: u64,
    byte_count: u64,
) -> io::Result<()> {
    use super::refs_clone::{cluster_size, duplicate_extents, open_destination, open_source};

    if byte_count == 0 {
        return Ok(());
    }
    // The caller pre-creates and pre-sizes the destination for a partial clone.
    let destination = open_destination(dst, false)?;
    let cluster_size = cluster_size(&destination)?;
    let params = compute_duplicate_extents_params(src_offset, dst_offset, byte_count, cluster_size);
    duplicate_extents(&open_source(src)?, &destination, &params)
}

/// Non-Windows stub for partial ReFS reflink.
#[cfg(not(target_os = "windows"))]
pub(super) fn try_refs_reflink_range_impl(
    _src: &Path,
    _dst: &Path,
    _src_offset: u64,
    _dst_offset: u64,
    _byte_count: u64,
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ReFS reflink is only available on Windows",
    ))
}

/// Non-Windows stub for ReFS reflink.
#[cfg(not(target_os = "windows"))]
pub(super) fn try_refs_reflink_impl(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ReFS reflink is only available on Windows",
    ))
}

/// Linux `FICLONE` ioctl wrapper using `rustix::fs::ioctl_ficlone`.
///
/// REFLINK-2: consults [`super::cow_detect::detect_cow_support`] against
/// the destination's parent directory before attempting the ioctl. When
/// the per-mountpoint cache says `No`, returns `ErrorKind::Unsupported`
/// immediately so the dispatch falls through without paying the
/// create-destination + EOPNOTSUPP round-trip. For `Yes`/`Probable` the
/// FICLONE attempt runs, and any error outcome is recorded so the next
/// caller on the same mount skips the syscall.
///
/// Creates the destination file, then attempts a reflink clone from the source.
/// On success, source and destination share storage blocks (copy-on-write).
/// On failure this function removes any destination it created, so the caller
/// never needs to unlink; the `CowSupport::No` short-circuit creates nothing.
#[cfg(target_os = "linux")]
pub(super) fn try_ficlone_impl(src: &Path, dst: &Path) -> io::Result<()> {
    use std::fs::File;
    use std::os::fd::AsFd;

    use super::cow_detect::{CowSupport, detect_cow_support, record_probe_outcome};

    let probe_path = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(dst);
    match detect_cow_support(probe_path) {
        Ok(CowSupport::No) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "destination filesystem does not support FICLONE",
            ));
        }
        Ok(CowSupport::Yes | CowSupport::Probable) | Err(_) => {}
    }

    let source = File::open(src)?;
    let destination = File::create(dst)?;

    // rustix::fs::ioctl_ficlone is fully safe - it uses AsFd/BorrowedFd
    // for compile-time fd validity, and wraps the FICLONE ioctl internally.
    match rustix::fs::ioctl_ficlone(destination.as_fd(), source.as_fd()) {
        Ok(()) => Ok(()),
        Err(e) => {
            // EOPNOTSUPP / EXDEV / EINVAL all mean reflink is unavailable
            // on this mount. Cache the outcome so future copies bypass
            // the syscall on this mountpoint.
            let raw = e.raw_os_error();
            if matches!(raw, libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL) {
                let _ = record_probe_outcome(probe_path, CowSupport::No);
            }
            // We created `dst` above via File::create; clean up the empty
            // inode ourselves so the caller never issues an unlink. The
            // CowSupport::No short-circuit returns before File::create and
            // therefore leaves nothing to remove - matching upstream rsync,
            // which does no filesystem-capability probe on the receive path.
            drop(destination);
            let _ = std::fs::remove_file(dst);
            Err(io::Error::from_raw_os_error(raw))
        }
    }
}

/// Stub for non-Linux platforms where FICLONE is unavailable.
#[cfg(not(target_os = "linux"))]
pub(super) fn try_ficlone_impl(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "FICLONE is only available on Linux",
    ))
}

/// Computed parameters for the `FSCTL_DUPLICATE_EXTENTS_TO_FILE` ioctl.
///
/// Encapsulates the cluster-aligned offsets and byte count derived from
/// user-supplied (unaligned) values. This struct is used both by the actual
/// ioctl call and by unit tests that verify alignment arithmetic without
/// requiring a ReFS volume.
#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DuplicateExtentsParams {
    /// Source file offset, rounded down to cluster boundary.
    pub source_offset: u64,
    /// Destination file offset, rounded down to cluster boundary.
    pub target_offset: u64,
    /// Byte count, rounded up so that `source_offset + byte_count` covers
    /// the original `[src_offset, src_offset + count)` range on a cluster
    /// boundary.
    pub byte_count: u64,
}

/// Computes cluster-aligned parameters for `FSCTL_DUPLICATE_EXTENTS_TO_FILE`.
///
/// The ioctl requires all three fields - source offset, target offset, and
/// byte count - to be multiples of the filesystem cluster size. This function
/// rounds offsets down and the end position up, guaranteeing the original
/// byte range is fully covered.
///
/// # Arguments
///
/// * `src_offset` - Unaligned source file offset
/// * `dst_offset` - Unaligned destination file offset
/// * `byte_count` - Unaligned number of bytes to clone
/// * `cluster_size` - Filesystem cluster size in bytes (must be > 0)
///
/// # Panics
///
/// Panics if `cluster_size` is zero (callers must validate beforehand).
#[cfg(any(target_os = "windows", test))]
pub(super) fn compute_duplicate_extents_params(
    src_offset: u64,
    dst_offset: u64,
    byte_count: u64,
    cluster_size: u64,
) -> DuplicateExtentsParams {
    debug_assert!(cluster_size > 0, "cluster_size must be positive");

    let aligned_src = (src_offset / cluster_size) * cluster_size;
    let aligned_dst = (dst_offset / cluster_size) * cluster_size;
    let end = src_offset + byte_count;
    let aligned_end = end.div_ceil(cluster_size) * cluster_size;

    DuplicateExtentsParams {
        source_offset: aligned_src,
        target_offset: aligned_dst,
        byte_count: aligned_end - aligned_src,
    }
}

/// macOS supports reflink via `clonefile` on APFS.
#[cfg(target_os = "macos")]
pub(super) fn platform_supports_reflink() -> bool {
    true
}

/// Linux supports reflink via `FICLONE` ioctl on Btrfs, XFS (reflink enabled),
/// and bcachefs. Returns `true` as a capability indicator - individual clone
/// operations may still fail on unsupported filesystems (ext4, tmpfs, NFS).
#[cfg(target_os = "linux")]
pub(super) fn platform_supports_reflink() -> bool {
    true
}

/// Windows supports reflink via `FSCTL_DUPLICATE_EXTENTS_TO_FILE` on ReFS only.
/// Returns `true` as a capability indicator - individual clone operations will
/// only be attempted when `is_refs_filesystem` returns true for the destination
/// path, and may still fail on NTFS or cross-volume scenarios.
#[cfg(target_os = "windows")]
pub(super) fn platform_supports_reflink() -> bool {
    true
}

/// Other platforms do not support reflink.
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub(super) fn platform_supports_reflink() -> bool {
    false
}

/// Linux: prefer `FICLONE` (instant CoW) regardless of size.
///
/// FICLONE is O(1) and free when the filesystem supports it. The actual
/// dispatch falls back to `copy_file_range` then standard copy at runtime.
#[cfg(target_os = "linux")]
pub(super) fn platform_preferred_method(_size: u64) -> CopyMethod {
    CopyMethod::Ficlone
}

/// macOS: prefer `clonefile` regardless of size (instant CoW).
///
/// Runtime fallback chain: `clonefile` -> `fcopyfile` -> `std::fs::copy`.
#[cfg(target_os = "macos")]
pub(super) fn platform_preferred_method(_size: u64) -> CopyMethod {
    CopyMethod::Clonefile
}

/// Other platforms: standard copy.
///
/// Windows clones on ReFS volumes, which this advisory method cannot see
/// without a path; `platform_copy_impl` selects the method at run time.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn platform_preferred_method(_size: u64) -> CopyMethod {
    CopyMethod::StandardCopy
}
