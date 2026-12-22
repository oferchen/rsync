//! The failure to enter the source argument of a `--files-from` transfer.

use std::fmt;
use std::io;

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
