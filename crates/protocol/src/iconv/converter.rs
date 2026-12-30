//! Filename encoding converter between local and remote character sets.
//!
//! Provides both strict and lossy conversion modes:
//!
//! - **Strict** (`remote_to_local`, `local_to_remote`): returns `Err` on
//!   unconvertible bytes. Used by callers that need to handle failures
//!   explicitly (e.g., flist reader/writer which skip the entry and set
//!   `io_error`).
//!
//! - **Lossy** (`remote_to_local_lossy`, `local_to_remote_lossy`): mirrors
//!   upstream `iconvbufs()` with `ICB_INCLUDE_BAD`, copying unconvertible
//!   bytes to the output verbatim and returning a [`ConversionOutcome`]
//!   indicating whether any verbatim pass-through occurred. Used by callers
//!   that must not corrupt bad bytes (e.g., `read_line(RL_CONVERT)`,
//!   `send_protected_args`).
//!
//! # Upstream Reference
//!
//! - `rsync.c:185` `iconvbufs()` - central conversion with `ICB_INCLUDE_BAD`
//!   flag controlling whether invalid bytes are passed through or cause errors.
//! - `flist.c:1086` - recv uses `ICB_INIT` only (strict).
//! - `io.c:1562-1563` - `read_line(RL_CONVERT)` uses `ICB_INCLUDE_BAD` (lossy).
//! - `rsync.c:311` - `send_protected_args` uses `ICB_INCLUDE_BAD` (lossy).

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use super::charset::{BadBytes, Charset, WIRE_CHARSET};
use super::error::{ConversionError, OpenError};

/// Result of a lossy encoding conversion.
///
/// Contains the converted bytes and metadata about whether any bytes were
/// passed through verbatim during conversion. This mirrors upstream rsync's
/// `iconvbufs()` with `ICB_INCLUDE_BAD` set, where unconvertible bytes are
/// copied to the output verbatim rather than causing an error.
#[derive(Debug, Clone)]
pub struct ConversionOutcome<'a> {
    /// The converted bytes. When `had_replacements` is true, some source
    /// bytes were copied through verbatim because they could not be converted.
    pub output: Cow<'a, [u8]>,
    /// Whether any source bytes were passed through verbatim (i.e. any byte
    /// was unconvertible under `ICB_INCLUDE_BAD`).
    pub had_replacements: bool,
}

/// Converts file names between a local and a remote charset.
///
/// The conversion always goes through UTF-8, the charset of the wire. When the
/// remote charset is `UTF-8` this is one of rsync's processes; otherwise it is
/// both processes of a local copy, one after the other. A name is converted, and
/// so checked, even when both charsets are the same.
///
/// The charsets are opened once, in [`FilenameConverter::new`]. Clones share
/// them, and a lock keeps two threads out of the same conversion.
///
/// upstream: rsync.c setup_iconv()
#[derive(Clone)]
pub struct FilenameConverter {
    local: Arc<Charset>,
    /// `None` when the remote side is the wire itself.
    remote: Option<Arc<Charset>>,
}

impl fmt::Debug for FilenameConverter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilenameConverter")
            .field("local", &self.local_encoding_name())
            .field("remote", &self.remote_encoding_name())
            .finish()
    }
}

/// Two converters are equal when they convert between the same charsets.
impl PartialEq for FilenameConverter {
    fn eq(&self, other: &Self) -> bool {
        self.local_encoding_name() == other.local_encoding_name()
            && self.remote_encoding_name() == other.remote_encoding_name()
    }
}

impl Eq for FilenameConverter {}

impl FilenameConverter {
    /// Opens the conversion between two charsets.
    ///
    /// The names are those of the host's `iconv_open(3)`. `.` and an empty name
    /// stand for the charset of the locale.
    ///
    /// The host may load a charset from disk, so this has to run before the
    /// process gives up access to the file system.
    ///
    /// # Errors
    ///
    /// Returns the pair that the host cannot open, with rsync's message.
    pub fn new(local_charset: &str, remote_charset: &str) -> Result<Self, OpenError> {
        let local = Arc::new(Charset::open(local_charset)?);
        let remote = if remote_charset == WIRE_CHARSET {
            None
        } else {
            Some(Arc::new(Charset::open(remote_charset)?))
        };
        Ok(Self { local, remote })
    }

    /// Converts a received name to the local charset.
    ///
    /// # Errors
    ///
    /// Fails when a byte sequence is not valid or a character has no form in
    /// the target charset, as `iconvbufs()` does without `ICB_INCLUDE_BAD`.
    pub fn remote_to_local<'a>(&self, bytes: &'a [u8]) -> Result<Cow<'a, [u8]>, ConversionError> {
        self.receive(bytes, BadBytes::Refuse)
            .map(|(name, _)| Cow::Owned(name))
    }

    /// Converts a local name to the remote charset.
    ///
    /// # Errors
    ///
    /// Fails when a byte sequence is not valid or a character has no form in
    /// the target charset, as `iconvbufs()` does without `ICB_INCLUDE_BAD`.
    pub fn local_to_remote<'a>(&self, bytes: &'a [u8]) -> Result<Cow<'a, [u8]>, ConversionError> {
        self.send(bytes, BadBytes::Refuse)
            .map(|(name, _)| Cow::Owned(name))
    }

    /// Converts a received name to the local charset and copies each byte that
    /// cannot be converted as it is.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:1562-1563` - `read_line(RL_CONVERT)` uses `ICB_INCLUDE_BAD`
    #[must_use]
    pub fn remote_to_local_lossy<'a>(&self, bytes: &'a [u8]) -> ConversionOutcome<'a> {
        outcome(bytes, self.receive(bytes, BadBytes::Copy))
    }

    /// Converts a local name to the remote charset and copies each byte that
    /// cannot be converted as it is.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:311` - `send_protected_args` uses `ICB_INCLUDE_BAD`
    #[must_use]
    pub fn local_to_remote_lossy<'a>(&self, bytes: &'a [u8]) -> ConversionOutcome<'a> {
        outcome(bytes, self.send(bytes, BadBytes::Copy))
    }

    /// Returns a local name as it goes over the wire, in UTF-8, with each byte
    /// that cannot be converted copied as it is. For messages.
    #[must_use]
    pub fn wire_name(&self, name: &[u8]) -> Vec<u8> {
        self.local
            .to_wire(name, BadBytes::Copy)
            .map_or_else(|_| name.to_vec(), |(wire, _)| wire)
    }

    /// Returns the local charset's name.
    #[must_use]
    pub fn local_encoding_name(&self) -> &str {
        self.local.name()
    }

    /// Returns the remote charset's name.
    #[must_use]
    pub fn remote_encoding_name(&self) -> &str {
        self.remote
            .as_ref()
            .map_or(WIRE_CHARSET, |charset| charset.name())
    }

    fn send(&self, name: &[u8], bad: BadBytes) -> Result<(Vec<u8>, bool), ConversionError> {
        let (wire, copied) = self
            .local
            .to_wire(name, bad)
            .map_err(ConversionError::local)?;
        let Some(remote) = &self.remote else {
            return Ok((wire, copied));
        };
        let (name, copied_again) = remote
            .decode_wire(&wire, bad)
            .map_err(ConversionError::remote)?;
        Ok((name, copied || copied_again))
    }

    fn receive(&self, name: &[u8], bad: BadBytes) -> Result<(Vec<u8>, bool), ConversionError> {
        let (wire, copied) = match &self.remote {
            Some(remote) => {
                let (wire, copied) = remote.to_wire(name, bad).map_err(ConversionError::remote)?;
                (Cow::Owned(wire), copied)
            }
            None => (Cow::Borrowed(name), false),
        };
        let (name, copied_again) = self
            .local
            .decode_wire(&wire, bad)
            .map_err(ConversionError::local)?;
        Ok((name, copied || copied_again))
    }
}

/// Wraps the result of a conversion that copies bad bytes, which cannot fail.
fn outcome(
    source: &[u8],
    result: Result<(Vec<u8>, bool), ConversionError>,
) -> ConversionOutcome<'_> {
    match result {
        Ok((name, had_replacements)) => ConversionOutcome {
            output: Cow::Owned(name),
            had_replacements,
        },
        Err(_) => ConversionOutcome {
            output: Cow::Borrowed(source),
            had_replacements: true,
        },
    }
}
