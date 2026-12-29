//! The refusal of a client's options that a server cannot carry out.

use std::fmt;
use std::io;

/// Why the options were rejected. Every reason has the same text for the
/// client and its own exit code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OptionsRejected {
    /// A basis directory or an absolute `--partial-dir` that the daemon
    /// module's rules exclude.
    ///
    /// upstream: main.c:1398-1401 do_server_recv() prints this text with
    /// `rprintf(FERROR, ...)` before it exits.
    HiddenDirectory,
    /// A file has to be sent, but only the server does a dry run.
    ///
    /// In a push the client waits for a checksum header that a dry run does
    /// not send. In a pull it sends one that a dry run reads as the next file
    /// index. rsync 3.5.2 ends with this code when it reads the wrong value.
    ///
    /// upstream: io.c:2375-2417 read_sum_head(), rsync.c:1069
    /// read_ndx_and_attrs()
    OneSidedDryRun,
}

impl OptionsRejected {
    /// Returns the refusal carried by `error`, if it is one.
    #[must_use]
    pub fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }

    /// The exit code of the session, as in rsync 3.5.2.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::HiddenDirectory => 1,
            Self::OneSidedDryRun => 2,
        }
    }
}

impl fmt::Display for OptionsRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Your options have been rejected by the server.")
    }
}

impl std::error::Error for OptionsRejected {}

impl From<OptionsRejected> for io::Error {
    fn from(refusal: OptionsRejected) -> Self {
        Self::new(io::ErrorKind::InvalidInput, refusal)
    }
}
