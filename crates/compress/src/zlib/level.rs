//! Compression level types and validation for the zlib encoder.

use std::num::NonZeroU8;

use flate2::Compression;
use thiserror::Error;

use crate::algorithm::clamp_zlib_level;

/// Compression levels recognised by the zlib encoder.
///
/// upstream: token.c:55 `init_compression_level()` clamps zlib levels into
/// `1..=9`, treats `0` as "compression off" and defaults to 6 -
/// `Z_DEFAULT_COMPRESSION` is -1, which upstream remaps to 6 rather than
/// passing through.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompressionLevel {
    /// No compression (level 0) - data is stored without deflation.
    None,
    /// Favour speed over compression ratio.
    Fast,
    /// Use zlib's default balance between speed and ratio.
    Default,
    /// Favour the best possible compression ratio.
    Best,
    /// Use an explicit codec level. Values above 9 are for zstd; zlib takes
    /// them as 9.
    Precise(NonZeroU8),
    /// Use an explicit signed codec level that a [`NonZeroU8`] cannot express.
    ///
    /// This exists for zstd, whose valid `--compress-level` range extends below
    /// zero down to `ZSTD_minCLevel()`. Upstream passes those negative "fast"
    /// levels straight to `ZSTD_c_compressionLevel` (token.c:73,751), so they
    /// must survive end to end rather than being collapsed into the unsigned
    /// [`Precise`](Self::Precise) range. The level is parsed before the codec is
    /// known, so zlib can get one too and brings it into its own range.
    PreciseSigned(i32),
}

impl CompressionLevel {
    /// Creates a [`CompressionLevel`] value from an explicit numeric level.
    ///
    /// Level 0 returns [`CompressionLevel::None`] (no compression).
    /// Levels 1-9 return [`CompressionLevel::Precise`].
    ///
    /// # Errors
    ///
    /// Returns [`CompressionLevelError`] when `level` falls outside the inclusive
    /// range `0..=9` accepted by zlib.
    pub fn from_numeric(level: u32) -> Result<Self, CompressionLevelError> {
        if level > 9 {
            return Err(CompressionLevelError::new(level));
        }

        if level == 0 {
            return Ok(Self::None);
        }

        let as_u8 = u8::try_from(level).map_err(|_| CompressionLevelError::new(level))?;
        let precise = NonZeroU8::new(as_u8).ok_or_else(|| CompressionLevelError::new(level))?;
        Ok(Self::Precise(precise))
    }

    /// Constructs a [`CompressionLevel::Precise`] variant from the provided zlib level.
    #[must_use]
    pub const fn precise(level: NonZeroU8) -> Self {
        Self::Precise(level)
    }

    /// Builds a level from an already-range-checked signed codec level.
    ///
    /// Used by the zstd clamp path, whose valid range includes negative "fast"
    /// levels down to `ZSTD_minCLevel()`. A positive level (`1..=255`) becomes
    /// [`Precise`](Self::Precise); any value a [`NonZeroU8`] cannot hold (i.e. a
    /// negative one) becomes [`PreciseSigned`](Self::PreciseSigned), preserving
    /// the sign so it reaches `ZSTD_c_compressionLevel` unchanged.
    #[must_use]
    pub fn from_signed(level: i32) -> Self {
        match u8::try_from(level).ok().and_then(NonZeroU8::new) {
            Some(value) => Self::Precise(value),
            None => Self::PreciseSigned(level),
        }
    }
}

/// The only way from a requested level to one that zlib accepts. flate2 panics
/// on a level above 9, so every zlib stream takes its level from here.
///
/// upstream: token.c:55-104 `init_compression_level()`
impl From<CompressionLevel> for Compression {
    fn from(level: CompressionLevel) -> Self {
        let requested = |level| {
            clamp_zlib_level(level).map_or(Self::none(), |level| Self::new(u32::from(level.get())))
        };
        match level {
            CompressionLevel::None => Self::none(),
            CompressionLevel::Fast => Self::fast(),
            CompressionLevel::Default => Self::default(),
            CompressionLevel::Best => Self::best(),
            CompressionLevel::Precise(value) => requested(i32::from(value.get())),
            CompressionLevel::PreciseSigned(value) => requested(value),
        }
    }
}

/// Error returned when a requested compression level falls outside the
/// permissible zlib range.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Error)]
#[error("compression level {level} is outside the supported range 0-9")]
pub struct CompressionLevelError {
    level: u32,
}

impl CompressionLevelError {
    /// Creates a new error capturing the unsupported compression level.
    pub(crate) const fn new(level: u32) -> Self {
        Self { level }
    }

    /// Returns the invalid compression level that triggered the error.
    #[must_use]
    pub const fn level(&self) -> u32 {
        self.level
    }
}
