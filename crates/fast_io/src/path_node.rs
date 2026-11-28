//! Path-based FIFO and special-file creation, resolved from the process
//! working directory with no confinement.
//!
//! These are the plain `mkfifo(3)` / `mknod(2)` forms for callers that hold a
//! path and no directory descriptor: the macOS arms of the metadata crate's
//! special-file creation (Apple has no usable `mknodat`) and test fixtures.
//! Every path component is resolved by the kernel, symlinks included, so a
//! receiver writing beneath an untrusted destination must use the confined
//! forms instead: [`crate::dir_sandbox::at_syscalls::mknodat`],
//! [`crate::dir_sandbox::at_syscalls::mkfifoat`] or
//! [`crate::mknodat_via_sandbox_or_fallback`].

use std::io;
use std::path::Path;

use nix::sys::stat::{Mode, SFlag, mknod as nix_mknod};
use nix::unistd::mkfifo as nix_mkfifo;

/// Creates a FIFO at `path` with the permission bits of `mode`.
///
/// `mode` is anything that widens to `u32`, so a caller passes the
/// platform's `mode_t` (`u16` on Apple, `u32` elsewhere) without converting.
///
/// Path-based and unconfined; see the module documentation for the confined
/// `mkfifoat` form. Bits of `mode` outside the permission mask are ignored,
/// as `mkfifo(3)` ignores them.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when `mode` does not fit the
/// platform's `mode_t` (16 bits on Apple targets) or `path` holds a NUL byte.
/// Other errors come from `mkfifo(3)` unchanged, for example
/// [`io::ErrorKind::AlreadyExists`].
pub fn mkfifo(path: &Path, mode: impl Into<u32>) -> io::Result<()> {
    let mode = narrow::<libc::mode_t, u32>(mode.into(), "mode")?;
    nix_mkfifo(path, Mode::from_bits_truncate(mode)).map_err(io::Error::from)
}

/// Creates the node `mode` names (`S_IFIFO`, `S_IFCHR`, `S_IFBLK`, ...) at
/// `path`, with `mode`'s permission bits and device number `dev`.
///
/// Path-based and unconfined; see the module documentation for the confined
/// `mknodat` form.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when `mode` does not fit `mode_t`
/// or `dev` does not fit `dev_t` (a signed 32-bit value on Apple targets).
/// Other errors come from `mknod(2)` unchanged, for example
/// [`io::ErrorKind::PermissionDenied`] for a device node without privilege.
pub fn mknod(path: &Path, mode: impl Into<u32>, dev: u64) -> io::Result<()> {
    let mode = narrow::<libc::mode_t, u32>(mode.into(), "mode")?;
    let dev = narrow::<libc::dev_t, _>(dev, "device number")?;
    nix_mknod(
        path,
        SFlag::from_bits_truncate(mode),
        Mode::from_bits_truncate(mode),
        dev,
    )
    .map_err(io::Error::from)
}

/// Converts `value` to the platform's C type, refusing a value that does not
/// fit instead of truncating it into a different mode or device.
fn narrow<T: TryFrom<U>, U>(value: U, what: &str) -> io::Result<T> {
    T::try_from(value).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} out of range for this platform"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    #[test]
    fn mkfifo_creates_a_fifo_with_the_permission_bits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fifo");
        mkfifo(&path, 0o640_u32).expect("mkfifo");
        let metadata = fs::symlink_metadata(&path).expect("stat");
        assert!(metadata.file_type().is_fifo());
        // The umask can only clear bits, so 0o640 & !umask stays within 0o640.
        assert_eq!(metadata.permissions().mode() & !0o640 & 0o777, 0);
    }

    #[test]
    fn mknod_with_s_ififo_creates_a_fifo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("node");
        mknod(&path, libc::S_IFIFO | 0o600, 0).expect("mknod");
        assert!(
            fs::symlink_metadata(&path)
                .expect("stat")
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn an_existing_name_reports_already_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("taken");
        fs::write(&path, b"x").expect("write");
        let error = mkfifo(&path, 0o600_u32).expect_err("existing name");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    /// Apple's `mode_t` is `u16`: a wider mode must be refused, not truncated
    /// into a different file type or permission set. Runs on every target by
    /// narrowing to Apple's type explicitly.
    #[test]
    fn narrowing_refuses_a_mode_wider_than_apple_mode_t() {
        let error = narrow::<u16, u32>(0x1_0000 | 0o600, "mode").expect_err("wide mode");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            narrow::<u16, u32>(0o100_644, "mode").expect("fits"),
            0o100_644
        );
    }

    /// Apple's `dev_t` is `i32`: a wider device number must be refused, not
    /// truncated into another device.
    #[test]
    fn narrowing_refuses_a_device_wider_than_apple_dev_t() {
        let error = narrow::<i32, u64>(1 << 31, "device number").expect_err("wide dev");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            narrow::<i32, u64>(0x0102, "device number").expect("fits"),
            0x0102
        );
    }

    /// The real Apple types: neither call creates anything for a value that
    /// does not fit.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn apple_refuses_wide_mode_and_device_without_creating_anything() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("wide");
        let fifo = libc::S_IFIFO | 0o600;
        for result in [
            mkfifo(&path, 0x1_0000_u32 | 0o600),
            mknod(&path, 0x1_0000_u32 | u32::from(fifo), 0),
            mknod(&path, fifo, 1 << 31),
        ] {
            assert_eq!(
                result.expect_err("out of range").kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(fs::symlink_metadata(&path).is_err(), "nothing was created");
    }
}
