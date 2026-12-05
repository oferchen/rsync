//! Destination file preallocation via `fallocate(FALLOC_FL_KEEP_SIZE)`.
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

/// Preallocates disk blocks for `file`'s eventual `length` bytes without
/// changing the file's logical size.
///
/// Always uses `FALLOC_FL_KEEP_SIZE` and returns the number of bytes reserved,
/// which is `length` perturbed by one as upstream does. The caller trims the
/// file to its received length when this overshoots it. A zero `length` (or
/// one that overflows the signed syscall argument) is a no-op returning `0`.
///
/// Deviation from upstream: 3.5.2 `do_fallocate()` drops `KEEP_SIZE` when
/// `--sparse` is also active and then returns the allocated block bytes
/// (`syscall.c:2807`, `:2826-2831`).
///
/// # Errors
///
/// Returns the underlying `fallocate` error. Callers must mirror upstream's
/// `rsyserr(FWARNING, ...)` and continue: preallocation is an optimization, and
/// its failure (an unsupported filesystem, `ENOSPC`, ...) must never abort the
/// transfer.
///
/// upstream: `syscall.c:2799` `do_fallocate()`
#[cfg(target_os = "linux")]
pub fn preallocate(file: &File, length: u64) -> io::Result<u64> {
    // fallocate's offset/length args are signed; skip when length would
    // overflow i64 (also covers the `length + 1` perturbation below).
    if length == 0 || length >= i64::MAX as u64 {
        return Ok(0);
    }
    // upstream: syscall.c:2811-2814 - perturb the length by one so it never
    // exactly matches the file's eventual size (only observable on the
    // KEEP_SIZE-unavailable fallback, but replicated for fidelity).
    let length = if length & 1 == 1 {
        length + 1
    } else {
        length - 1
    };
    // upstream: syscall.c:2807 picks KEEP_SIZE only when sparse_files <= 0.
    // upstream: syscall.c:2832-2841 - under KEEP_SIZE the reserved length is
    // returned so the receiver can trim an overestimate (receiver.c:668).
    match fallocate(file, FallocateFlags::KEEP_SIZE, 0, length) {
        Ok(()) => Ok(length),
        Err(err) => Err(io::Error::from_raw_os_error(err.raw_os_error())),
    }
}

/// No-op preallocation for platforms without `fallocate`.
///
/// Upstream compiles the preallocation
/// path out entirely (`SUPPORT_PREALLOCATION` undefined), so this is a no-op
/// that reports no reserved extent.
/// upstream: syscall.c - SUPPORT_PREALLOCATION guards the whole feature.
#[cfg(not(target_os = "linux"))]
pub fn preallocate(_file: &File, _length: u64) -> io::Result<u64> {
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
        assert_eq!(preallocate(&f, 0).expect("prealloc"), 0);
    }

    #[test]
    fn preallocate_absurd_length_is_noop() {
        let f = tempfile::tempfile().expect("tempfile");
        assert_eq!(preallocate(&f, u64::MAX).expect("prealloc"), 0);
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
        match preallocate(&f, one_mib) {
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
