//! One process's charset against the UTF-8 wire.

use std::sync::{Mutex, PoisonError};

use platform::iconv::Fault;

use super::error::OpenError;

#[cfg(all(feature = "iconv", not(unix)))]
#[path = "tables.rs"]
mod backend;
#[cfg(not(feature = "iconv"))]
#[path = "passthrough.rs"]
mod backend;
#[cfg(all(feature = "iconv", unix))]
use platform::iconv as backend;

use backend::Iconv;

/// The charset of every name on the wire.
///
/// upstream: rsync.h UTF8_CHARSET
pub(super) const WIRE_CHARSET: &str = "UTF-8";

/// What a conversion does with a byte it cannot convert.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BadBytes {
    /// The conversion fails.
    Refuse,
    /// The byte is copied as it is and the conversion goes on after it.
    ///
    /// upstream: rsync.h ICB_INCLUDE_BAD, ICB_INCLUDE_INCOMPLETE
    Copy,
}

/// Both conversions of one charset, as `setup_iconv()` opens them.
///
/// upstream: rsync.c setup_iconv() - `ic_send` and `ic_recv`.
pub(super) struct Charset {
    name: String,
    to_wire: Mutex<Iconv>,
    from_wire: Mutex<Iconv>,
}

impl Charset {
    /// Opens the charset `name` in both directions. An empty name and `.` stand
    /// for the charset of the locale.
    ///
    /// The order decides which direction a failure names.
    pub(super) fn open(name: &str) -> Result<Self, OpenError> {
        let name = if name.is_empty() || name == "." {
            platform::locale::name_charset()
        } else {
            name.to_owned()
        };
        let open = |to: &str, from: &str| match Iconv::open(to, from) {
            Ok(conversion) => Ok(Mutex::new(conversion)),
            Err(_) => Err(OpenError {
                to: to.to_owned(),
                from: from.to_owned(),
            }),
        };
        Ok(Self {
            to_wire: open(WIRE_CHARSET, &name)?,
            from_wire: open(&name, WIRE_CHARSET)?,
            name,
        })
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }

    /// Converts a name of this charset to UTF-8, and tells whether bad bytes
    /// were copied.
    pub(super) fn to_wire(&self, name: &[u8], bad: BadBytes) -> Result<(Vec<u8>, bool), Fault> {
        convert(&self.to_wire, name, bad)
    }

    /// Converts a UTF-8 name to this charset, and tells whether bad bytes were
    /// copied.
    pub(super) fn decode_wire(&self, name: &[u8], bad: BadBytes) -> Result<(Vec<u8>, bool), Fault> {
        convert(&self.from_wire, name, bad)
    }
}

/// Converts one whole name.
///
/// Unlike `iconvbufs()` this ends with a flush: a charset that builds a character
/// from several parts keeps the last letter back until then.
///
/// upstream: rsync.c iconvbufs() with ICB_INIT
fn convert(
    conversion: &Mutex<Iconv>,
    name: &[u8],
    bad: BadBytes,
) -> Result<(Vec<u8>, bool), Fault> {
    // A conversion starts with a reset, so a panic in another one leaves
    // nothing behind that matters here.
    let mut conversion = conversion.lock().unwrap_or_else(PoisonError::into_inner);
    conversion.reset();
    let mut output = Vec::with_capacity(name.len() + name.len() / 2);
    let mut rest = name;
    let mut copied = false;
    while let Err(stopped) = conversion.convert(rest, &mut output) {
        if bad == BadBytes::Refuse {
            return Err(stopped.fault);
        }
        let (byte, after) = rest[stopped.consumed..].split_at(1);
        output.extend_from_slice(byte);
        rest = after;
        copied = true;
    }
    conversion.finish(&mut output);
    // UTF-16 and UCS-2 write a NUL byte into almost every name. A name ends at a
    // NUL byte, so two names could become one.
    if bad == BadBytes::Refuse && output.contains(&0) {
        return Err(Fault::Invalid);
    }
    Ok((output, copied))
}
