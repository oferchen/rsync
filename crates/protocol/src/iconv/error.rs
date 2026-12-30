//! Error types for charset conversion.

use platform::iconv::Fault;

/// A charset pair that the host cannot convert.
///
/// Its text is the line rsync prints before it exits with `RERR_UNSUPPORTED`.
///
/// upstream: rsync.c setup_iconv()
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("iconv_open(\"{to}\", \"{from}\") failed")]
pub struct OpenError {
    /// The charset to convert to.
    pub to: String,
    /// The charset to convert from.
    pub from: String,
}

/// The process of rsync that converts a name at some point.
///
/// A local copy converts twice, as rsync's two processes do: from the source's
/// charset to UTF-8, and from UTF-8 to the destination's charset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionSide {
    /// The process whose charset is the converter's local one.
    Local,
    /// The process whose charset is the converter's remote one.
    Remote,
}

/// A name that has no exact form in the other charset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", super::skip::strerror(*.fault))]
pub struct ConversionError {
    /// Whose charset could not hold or read the name.
    pub side: ConversionSide,
    /// What is wrong with the name.
    pub fault: Fault,
}

impl ConversionError {
    pub(super) const fn local(fault: Fault) -> Self {
        Self {
            side: ConversionSide::Local,
            fault,
        }
    }

    pub(super) const fn remote(fault: Fault) -> Self {
        Self {
            side: ConversionSide::Remote,
            fault,
        }
    }
}
