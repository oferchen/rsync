//! Destination file preallocation via `fallocate(2)`.
//!
//! On Linux, reserves disk blocks for a file's eventual length before writing
//! begins, reducing fragmentation on extent-based filesystems (ext4, xfs, NTFS).
//! Mirrors upstream rsync's `do_fallocate()` (`syscall.c`), which the receiver
//! calls when `--preallocate` is set. On platforms without `fallocate` upstream
//! compiles the preallocation path out (`SUPPORT_PREALLOCATION` undefined), so
//! this is a no-op there.

use std::fs::File;
use std::io;

#[cfg(target_os = "linux")]
use rustix::fs::{FallocateFlags, fallocate};

/// Preallocates disk blocks for `file`'s eventual `length` bytes.
///
/// With `keep_size` the call passes `FALLOC_FL_KEEP_SIZE`, so the logical size
/// stays put, and returns the reserved length: `length` perturbed by one, as
/// upstream does. Without it the file is allocated at full size, so a later
/// hole punch can free the blocks, and the return is the allocated block
/// bytes (`st_blocks * 512`), or the perturbed length when `fstat` fails. A
/// zero `length` (or one that overflows the signed syscall argument) is a
/// no-op returning `0`.
///
/// # Errors
///
/// Returns the underlying `fallocate` error. Callers must mirror upstream's
/// `rsyserr(FWARNING, ...)` and continue: preallocation is an optimization, and
/// its failure (an unsupported filesystem, `ENOSPC`, ...) must never abort the
/// transfer.
///
/// upstream: `syscall.c:2799-2841` `do_fallocate()`
#[cfg(target_os = "linux")]
pub fn preallocate(file: &File, length: u64, keep_size: bool) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    // fallocate's offset/length args are signed; skip when length would
    // overflow i64 (also covers the `length + 1` perturbation below).
    if length == 0 || length >= i64::MAX as u64 {
        return Ok(0);
    }
    // upstream: syscall.c:2811-2814 - perturb the length by one so it never
    // exactly matches the file's eventual size.
    let length = if length & 1 == 1 {
        length + 1
    } else {
        length - 1
    };
    // upstream: syscall.c:2807 - KEEP_SIZE only when sparse_files <= 0; the
    // caller decides, since it knows whether holes will be punched.
    let flags = if keep_size {
        FallocateFlags::KEEP_SIZE
    } else {
        FallocateFlags::empty()
    };
    fallocate(file, flags, 0, length)
        .map_err(|err| io::Error::from_raw_os_error(err.raw_os_error()))?;
    if keep_size {
        // upstream: syscall.c:2832-2841 - the reserved length, so the receiver
        // can trim an overestimate (receiver.c:668).
        return Ok(length);
    }
    // upstream: syscall.c:2826-2831 - st_blocks * S_BLKSIZE, or the length
    // when fstat fails.
    Ok(file.metadata().map_or(length, |meta| meta.blocks() * 512))
}

/// No-op preallocation for platforms without `fallocate`.
///
/// Upstream compiles the preallocation
/// path out entirely (`SUPPORT_PREALLOCATION` undefined), so this is a no-op
/// that reports no reserved extent.
/// upstream: syscall.c - SUPPORT_PREALLOCATION guards the whole feature.
#[cfg(not(target_os = "linux"))]
pub fn preallocate(_file: &File, _length: u64, _keep_size: bool) -> io::Result<u64> {
    Ok(0)
}

/// Reserves blocks for the byte range `[0, length)` with one `fallocate(2)` call.
///
/// With `keep_size` the call passes `FALLOC_FL_KEEP_SIZE`, so the blocks are
/// reserved without moving the logical end of file; only Linux has that flag.
/// Without it the reservation may extend the file to `length`.
///
/// # Errors
///
/// Returns the kernel's error unchanged, so a caller can tell an unsupported
/// mode (`EOPNOTSUPP`, `ENOSYS`, `EINVAL`) from a real failure such as
/// `ENOSPC`. `keep_size` off Linux returns `Unsupported` without a syscall.
#[cfg(unix)]
pub fn reserve(file: &File, keep_size: bool, length: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let flags = if keep_size {
        rustix::fs::FallocateFlags::KEEP_SIZE
    } else {
        rustix::fs::FallocateFlags::empty()
    };
    #[cfg(not(target_os = "linux"))]
    let flags = if keep_size {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "FALLOC_FL_KEEP_SIZE is Linux-only",
        ));
    } else {
        rustix::fs::FallocateFlags::empty()
    };
    rustix::fs::fallocate(file, flags, 0, length).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preallocate_zero_length_is_noop() {
        let f = tempfile::tempfile().expect("tempfile");
        assert_eq!(preallocate(&f, 0, true).expect("prealloc"), 0);
    }

    #[test]
    fn preallocate_absurd_length_is_noop() {
        let f = tempfile::tempfile().expect("tempfile");
        assert_eq!(preallocate(&f, u64::MAX, true).expect("prealloc"), 0);
    }

    // Preallocation reserves blocks up front so the eventual write lands in one
    // contiguous extent; verify st_blocks reflects the reservation before any
    // bytes are written. Linux-only: fallocate is the only tier that reserves
    // without changing the logical size. Degrades gracefully if the temp
    // filesystem (e.g. tmpfs) does not support fallocate.
    #[cfg(target_os = "linux")]
    #[test]
    fn preallocate_reserves_blocks_without_growing_size() {
        use std::os::unix::fs::MetadataExt;

        let f = tempfile::tempfile().expect("tempfile");
        let one_mib: u64 = 1024 * 1024;
        match preallocate(&f, one_mib, true) {
            Ok(len) => {
                // An even length is perturbed down by one, as upstream does.
                assert_eq!(len, one_mib - 1, "KEEP_SIZE reports the reserved length");
                let meta = f.metadata().expect("metadata");
                // Logical size stays 0 (KEEP_SIZE); blocks are reserved.
                assert_eq!(meta.len(), 0, "KEEP_SIZE must not grow logical size");
                let reserved = meta.blocks() * 512;
                assert!(
                    reserved + 512 >= one_mib,
                    "expected ~{one_mib} bytes reserved, got {reserved}"
                );
            }
            // tmpfs and other filesystems reject fallocate; the transfer must
            // still succeed, so a rejection here is an acceptable degrade.
            Err(err) => {
                let raw = err.raw_os_error();
                assert!(
                    matches!(raw, Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::ENOSPC)),
                    "unexpected preallocate error: {err}"
                );
            }
        }
    }

    /// Without `KEEP_SIZE` (the `--sparse` case) the file is allocated at full
    /// size, so a later hole punch can free blocks, and the return is the
    /// allocated bytes rather than the length: the sparse writer punches every
    /// zero run below it. upstream: syscall.c:2807, :2826-2831.
    #[cfg(target_os = "linux")]
    #[test]
    fn preallocate_without_keep_size_allocates_full_size_and_returns_blocks() {
        use std::os::unix::fs::MetadataExt;

        let f = tempfile::tempfile().expect("tempfile");
        let one_mib: u64 = 1024 * 1024;
        let len =
            preallocate(&f, one_mib, false).expect("full-size fallocate on the temp filesystem");
        let meta = f.metadata().expect("metadata");
        assert_eq!(
            meta.len(),
            one_mib - 1,
            "without KEEP_SIZE the size moves to the perturbed length"
        );
        assert_eq!(len, meta.blocks() * 512, "the return is st_blocks * 512");
        assert!(
            len >= one_mib - 1,
            "every byte of the length is allocated: {len}"
        );
    }

    /// A full-size reservation extends the file to the requested length.
    #[cfg(unix)]
    #[test]
    fn reserve_without_keep_size_extends_the_file() {
        let f = tempfile::tempfile().expect("tempfile");
        reserve(&f, false, 8192).expect("reserve");
        assert_eq!(f.metadata().expect("metadata").len(), 8192);
    }

    /// `KEEP_SIZE` leaves the logical size alone; the caller relies on that to
    /// keep a reservation invisible until data is written.
    #[cfg(target_os = "linux")]
    #[test]
    fn reserve_with_keep_size_leaves_the_size() {
        let f = tempfile::tempfile().expect("tempfile");
        reserve(&f, true, 8192).expect("reserve");
        assert_eq!(f.metadata().expect("metadata").len(), 0);
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn reserve_with_keep_size_is_unsupported_off_linux() {
        let f = tempfile::tempfile().expect("tempfile");
        let err = reserve(&f, true, 8192).expect_err("no KEEP_SIZE");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
