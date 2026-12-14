//! Classification of I/O errors that indicate the target filesystem does not
//! support extended ACLs.

use std::io;

/// Returns `true` when an I/O error indicates an unsupported filesystem
/// (FAT/VFAT, network mounts without ACL support, missing kernel xattrs).
///
/// Mirrors upstream's `no_acl_syscall_error()` (`lib/sysacls.c:2922-2944`),
/// which only swallows `ENOSYS`, `ENOTSUP`, and `EINVAL` (and `ENOENT` on
/// macOS for the directory-ACL quirk at `lib/sysacls.c:2924-2927`). `EPERM`
/// and `ENOENT` on Linux are surfaced like the `rsyserr(FERROR_XFER, ...)`
/// arms of `acls.c:set_rsync_acl()` so the receiver does not silently drop an
/// ACL apply that the kernel rejected, for example when a non-root receiver
/// carries an unmappable UID/GID in a named ACL entry.
///
/// Deviation from upstream: `ENODATA`, `ErrorKind::Unsupported`,
/// `ErrorKind::InvalidInput` and error messages containing "not supported",
/// "invalid argument" or "no data" are also treated as unsupported.
pub(super) fn is_unsupported_error(e: &io::Error) -> bool {
    if matches!(
        e.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
    ) {
        return true;
    }

    match e.raw_os_error() {
        Some(
            fast_io::errno::ENOTSUP
            | fast_io::errno::ENOSYS
            | fast_io::errno::EINVAL
            | fast_io::errno::ENODATA,
        ) => {
            return true;
        }
        // upstream: lib/sysacls.c:2924-2927 - macOS reports ENOENT for the
        // directory-ACL quirk; Linux/FreeBSD surface ENOENT to the caller.
        #[cfg(target_os = "macos")]
        Some(fast_io::errno::ENOENT) => return true,
        _ => {}
    }

    let msg = e.to_string().to_lowercase();
    msg.contains("not supported") || msg.contains("invalid argument") || msg.contains("no data")
}

/// Restores the errno of an exacl failure.
///
/// exacl 0.13.0's `path_err()` (src/failx.rs:60-62) rebuilds the OS error as
/// `File "<path>": <error>`, so the errno survives only as the rendered
/// ` (os error N)` suffix. Upstream prints `strerror(errno) (errno)` for a
/// failed `sys_acl_get_file()` (acls.c:752-755), which needs the number back.
pub(super) fn with_os_errno(error: io::Error) -> io::Error {
    logging::errno_in_message(&error).map_or(error, io::Error::from_raw_os_error)
}

#[cfg(test)]
mod errno_tests {
    use super::*;
    /// The line upstream prints names the errno; exacl's own wrapped error
    /// for a missing file must come back as `ENOENT`, not as its text.
    #[test]
    fn exacl_path_error_regains_its_errno() {
        let dir = tempfile::tempdir().expect("tempdir");
        let error = exacl::getfacl(dir.path().join("missing"), None)
            .expect_err("a missing file has no ACL to read");
        assert_eq!(
            with_os_errno(error).raw_os_error(),
            Some(fast_io::errno::ENOENT)
        );
    }
    /// An error without an OS errno is left as it is.
    #[test]
    fn non_os_error_is_unchanged() {
        let error = with_os_errno(io::Error::other("bad ACL entry"));
        assert_eq!(error.raw_os_error(), None);
        assert_eq!(error.to_string(), "bad ACL entry");
    }
}
