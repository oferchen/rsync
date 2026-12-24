//! The refusal of a client's option that names a directory the module hides.

use std::fmt;
use std::io;

/// A basis directory or an absolute `--partial-dir` that the daemon module's
/// rules exclude. The session ends with `RERR_SYNTAX`.
///
/// upstream: main.c:1284-1287 do_server_recv() prints this text with
/// `rprintf(FERROR, ...)` before it exits.
#[derive(Clone, Copy, Debug)]
pub struct OptionsRejected;

impl OptionsRejected {
    /// Returns the refusal carried by `error`, if it is one.
    #[must_use]
    pub fn of(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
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
