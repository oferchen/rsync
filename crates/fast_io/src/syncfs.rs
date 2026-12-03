//! Whole-filesystem sync with `syncfs(2)`.
//!
//! A deferred-sync batch flushes the filesystem once instead of calling
//! `fsync` per file. Only Linux has `syncfs`; elsewhere the call reports
//! `Unsupported` so the caller falls back to per-file syncs.

use std::fs::File;
use std::io;

/// Flushes every dirty buffer of the filesystem holding `file`.
///
/// # Errors
///
/// Returns the `syncfs(2)` error on Linux, and `ErrorKind::Unsupported` on
/// every other platform.
#[cfg(target_os = "linux")]
pub fn sync_filesystem(file: &File) -> io::Result<()> {
    rustix::fs::syncfs(file).map_err(io::Error::from)
}

/// Flushes every dirty buffer of the filesystem holding `file`.
///
/// # Errors
///
/// Always `ErrorKind::Unsupported`: this platform has no `syncfs(2)`.
#[cfg(not(target_os = "linux"))]
pub fn sync_filesystem(_file: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "syncfs not available",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn syncs_the_filesystem_of_an_open_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").expect("write");
        sync_filesystem(&File::open(&path).expect("open")).expect("syncfs");
    }

    /// The descriptor must reach the kernel: an `O_PATH` descriptor makes
    /// `syncfs` fail with EBADF, which a stub that ignored its argument and
    /// returned `Ok` would never report.
    #[cfg(target_os = "linux")]
    #[test]
    fn reports_the_kernel_error_for_a_path_only_descriptor() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(dir.path())
            .expect("O_PATH open");
        let err = sync_filesystem(&file).expect_err("O_PATH fd");
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn is_unsupported_without_syncfs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").expect("write");
        let err = sync_filesystem(&File::open(&path).expect("open")).expect_err("unsupported");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
