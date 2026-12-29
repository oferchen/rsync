//! Bandwidth limit argument parsing compatible with upstream rsync.
//!
//! The parsers mirror the `--bwlimit` syntax accepted by upstream rsync's
//! `options.c:parse_size_arg()`. Supported features include binary and decimal
//! suffixes (`K`, `M`, `G`, `T`, `P`, `B`, `iB`), fractional values with
//! dot or comma separators, leading `+`/`-` signs, and optional `+1`/`-1`
//! adjustment modifiers. Scientific notation is rejected, matching upstream.
//! The leading sign and the unconditional comma separator are oc extensions.

use std::num::NonZeroU64;

use thiserror::Error;

mod components;

pub use components::BandwidthLimitComponents;

use crate::size_arg::{SizeArgError, parse_size_arg};

/// Largest byte rate `--bwlimit` accepts.
///
/// Peers keep the rate as an `int` in KiB, so nothing larger can be forwarded.
/// Where a pointer has 32 bits, the largest size is the lower bound.
///
/// upstream: rsync 3.5.3 options.c parse_arguments(), `OPT_BWLIMIT` -
/// `bytes_max` is `INT_MAX * 1024 + 511`, or `SIZE_ARG_MAX` when that is less.
pub const MAX_BANDWIDTH_BYTES: u64 = {
    let int_kib = i32::MAX as u64 * 1024 + 511;
    let size_arg_max = (usize::MAX / 2) as u64;
    if int_kib < size_arg_max {
        int_kib
    } else {
        size_arg_max
    }
};

/// Errors returned when parsing a bandwidth limit fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
pub enum BandwidthParseError {
    /// The argument did not follow rsync's recognised syntax.
    #[error("invalid bandwidth limit syntax")]
    Invalid,
    /// The requested rate was too small (less than 512 bytes per second).
    #[error("bandwidth limit is below the minimum of 512 bytes per second")]
    TooSmall,
    /// The requested rate is above [`MAX_BANDWIDTH_BYTES`].
    #[error("bandwidth limit exceeds the supported range")]
    TooLarge,
}

impl From<SizeArgError> for BandwidthParseError {
    fn from(error: SizeArgError) -> Self {
        match error {
            SizeArgError::Invalid => Self::Invalid,
            SizeArgError::TooLarge => Self::TooLarge,
        }
    }
}

/// Parses a `--bwlimit` style argument into an optional byte-per-second limit.
///
/// The function mirrors upstream rsync's behaviour. Inputs must match the
/// syntax accepted by `parse_size_arg()` which rejects embedded or surrounding
/// whitespace. `Ok(None)` denotes an unlimited transfer rate (users may specify
/// `0` for this effect). Successful parses return the rounded byte-per-second
/// limit as [`NonZeroU64`].
/// upstream: options.c:1269 parse_size_arg() - suffix/multiplier/adjust parsing
#[doc(alias = "--bwlimit")]
pub fn parse_bandwidth_argument(text: &str) -> Result<Option<NonZeroU64>, BandwidthParseError> {
    if text.as_bytes().iter().all(u8::is_ascii_whitespace) {
        return Err(BandwidthParseError::Invalid);
    }

    // Deviation from upstream: a leading '+'/'-' is accepted here (a negative
    // rate is rejected once the magnitude is known); upstream's parse_size_arg()
    // fails on any sign before the digits. Everything after the sign is a plain
    // size argument with a default suffix of 'K', matching upstream's
    // `parse_size_arg(bwlimit_arg, 'K', ...)`.
    let mut start = 0usize;
    let mut negative = false;
    if let Some(&first) = text.as_bytes().first() {
        match first {
            b'+' => start = 1,
            b'-' => {
                negative = true;
                start = 1;
            }
            _ => {}
        }
    }

    if start == text.len() {
        return Err(BandwidthParseError::Invalid);
    }

    let parsed = parse_size_arg(&text[start..], b'K').map_err(BandwidthParseError::from)?;

    if negative {
        return Err(BandwidthParseError::Invalid);
    }

    let bytes = parsed.bytes;
    if bytes == 0 {
        return Ok(None);
    }

    if bytes < 512 {
        return Err(BandwidthParseError::TooSmall);
    }
    if bytes > u128::from(MAX_BANDWIDTH_BYTES) {
        return Err(BandwidthParseError::TooLarge);
    }

    // upstream: options.c:2122 `bwlimit = (size + 512) / 1024` rounds the parsed
    // byte rate to whole KiB, and every pacing calculation then uses that KiB
    // value (io.c:2473,2478,2491). Quantize identically so a byte or decimal
    // suffix paces at the same rate as upstream rather than at its exact parsed
    // byte count: `1500B` -> 1 KiB (1024 B/s), `1MB` -> 977 KiB (1000448 B/s). A
    // default `K` suffix is already a whole-KiB multiple, so it is unaffected.
    // The `< 512` minimum is enforced above (as upstream's `parse_size_arg`
    // floor), so `kib` is always >= 1 here and the result is never zero.
    let kib = bytes
        .checked_add(512)
        .ok_or(BandwidthParseError::TooLarge)?
        / 1024;
    let rounded_bytes = kib.checked_mul(1024).ok_or(BandwidthParseError::TooLarge)?;

    let bytes_u64 = u64::try_from(rounded_bytes).map_err(|_| BandwidthParseError::TooLarge)?;
    NonZeroU64::new(bytes_u64)
        .ok_or(BandwidthParseError::TooSmall)
        .map(Some)
}

/// Parses a bandwidth limit into a [`BandwidthLimitComponents`].
///
/// The rate follows the same suffix and multiplier rules as
/// [`parse_bandwidth_argument`]. A rate of `0` produces an unlimited
/// configuration. Surrounding whitespace is rejected to match upstream rsync's
/// strict parsing. Upstream has no `:BURST` component, so a colon is rejected as
/// invalid size syntax.
/// upstream: options.c:2118 parse_size_arg(bwlimit_arg, 'K', "bwlimit", 512, -1, True)
#[doc(alias = "--bwlimit")]
pub fn parse_bandwidth_limit(text: &str) -> Result<BandwidthLimitComponents, BandwidthParseError> {
    let trimmed = text.trim_matches(|ch: char| ch.is_ascii_whitespace());

    if trimmed.len() != text.len() {
        return Err(BandwidthParseError::Invalid);
    }

    parse_bandwidth_argument(trimmed).map(|rate| match rate {
        Some(rate) => BandwidthLimitComponents::new(Some(rate)),
        None => BandwidthLimitComponents::with_internal_flags(None, true),
    })
}

#[cfg(test)]
mod tests;
