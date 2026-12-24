//! The directories a `--files-from` transfer enters, and the failure to enter
//! its source argument.

use std::fmt;
use std::io;

/// The directory part of a `--files-from` line, entered.
pub(in crate::generator) enum LineDir {
    /// Entered as `chdir()` does; the confinement root judges it when `.` is
    /// looked at.
    #[cfg(unix)]
    Held(fast_io::FilesFromBase),
    /// The attributes read while entering it.
    Entered(fast_io::EntryMetadata),
}

impl LineDir {
    /// The attributes of `.` in this directory.
    ///
    /// # Errors
    ///
    /// `ELOOP` when the directory lies outside the confinement root.
    pub(in crate::generator) fn dot(&self) -> io::Result<fast_io::EntryMetadata> {
        match self {
            #[cfg(unix)]
            Self::Held(dir) => dir.dot_metadata(),
            Self::Entered(metadata) => Ok(metadata.clone()),
        }
    }
}

/// A `--files-from` source argument the sender cannot enter.
///
/// upstream: flist.c:2799-2803 `send_file_list()` -
/// `rsyserr(FERROR_XFER, errno, "change_dir %s failed", full_fname(argv[0]))`,
/// then `exit_cleanup(RERR_FILESELECT)` whatever the errno.
#[derive(Debug)]
pub struct FilesFromBaseError {
    fname: String,
    source: io::Error,
}

impl FilesFromBaseError {
    /// Returns the failure carried by `error`, if it is one.
    #[must_use]
    pub fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }

    /// Wraps `source` for `fname` (already rendered by `full_fname()`) as an
    /// `io::Error` of the cause's kind.
    pub fn into_io(fname: String, source: io::Error) -> io::Error {
        io::Error::new(source.kind(), Self { fname, source })
    }
}

impl fmt::Display for FilesFromBaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cause = logging::upstream_errno_text(&self.source);
        write!(f, "change_dir {} failed: {cause}", self.fname)
    }
}

impl std::error::Error for FilesFromBaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Any errno ends the run with RERR_FILESELECT, not with the code its kind
    /// would give.
    #[test]
    fn a_base_failure_is_exit_3_with_upstreams_line() {
        const ENOTDIR: i32 = 20;
        let source = io::Error::from_raw_os_error(ENOTDIR);
        let error = FilesFromBaseError::into_io("\"/x/f\"".to_owned(), source);
        assert_eq!(crate::error::rerr_for_io_error(&error), 3);
        let failed = FilesFromBaseError::of(&error).expect("carried");
        assert_eq!(
            failed.to_string(),
            "change_dir \"/x/f\" failed: Not a directory (20)"
        );
    }
}
