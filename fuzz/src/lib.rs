//! Helpers shared by the fuzz targets in `fuzz_targets/`.

/// Longest back-reference a deflate match can copy (RFC 1951 section 3.2.5).
const DEFLATE_MAX_MATCH: u64 = 258;

/// Fewest input bits one match can cost: a 1-bit length code plus a 1-bit
/// distance code in a dynamic-Huffman block (RFC 1951 section 3.2.7).
const DEFLATE_MIN_MATCH_BITS: u64 = 2;

/// Largest output-per-input-byte ratio any raw-deflate stream can reach (1032).
///
/// Literals and stored blocks expand less, and block headers only consume
/// input, so no valid or malformed stream can exceed it.
///
/// The decoders impose no cap of their own, just as upstream
/// token.c:recv_deflated_token() keeps inflating each DEFLATED_DATA block
/// into its AVAIL_OUT_SIZE(CHUNK_SIZE) dbuf until the input is consumed; that
/// buffer bounds each returned chunk, never the total.
pub const DEFLATE_MAX_RATIO: u64 = DEFLATE_MAX_MATCH * 8 / DEFLATE_MIN_MATCH_BITS;

/// Asserts `output_len` bytes inflated from `input_len` bytes of raw deflate
/// stay within [`DEFLATE_MAX_RATIO`]. Zero-length input may produce up to a
/// single byte before the ratio applies.
pub fn assert_deflate_expansion_bounded(input_len: usize, output_len: usize) {
    let allowed = (input_len as u64)
        .saturating_mul(DEFLATE_MAX_RATIO)
        .saturating_add(1);
    assert!(
        (output_len as u64) <= allowed,
        "deflate expansion exceeded {DEFLATE_MAX_RATIO}x: input={input_len} output={output_len}",
    );
}

/// Largest decoded size of one zstd block: `Block_Maximum_Size` is the
/// smaller of `Window_Size` and 128 KiB (RFC 8878 section 3.1.1.2.4), and
/// libzstd rejects a larger decoded block as corruption
/// (zstd_decompress.c `ZSTD_decompressContinue()`, "Decompressed Block Size
/// Exceeds Maximum").
const ZSTD_BLOCK_MAXIMUM_SIZE: u64 = 128 * 1024;

/// Fewest input bytes a zstd block that decodes to anything costs: the
/// 3-byte `Block_Header` plus at least one content byte, which is exactly an
/// `RLE_Block` (RFC 8878 sections 3.1.1.2 and 3.1.1.2.2).
const ZSTD_MIN_OUTPUT_BLOCK_BYTES: u64 = 4;

/// Little-endian magic numbers of the pre-v0.8 frame formats libzstd still
/// decodes with its default `legacy` feature (lib/legacy/zstd_legacy.h
/// `ZSTD_isLegacy()`): v0.1 `0xFD2FB51E` and v0.2-v0.7 `0xFD2FB522`-`0xFD2FB527`.
const ZSTD_LEGACY_MAGICS: [[u8; 4]; 7] = [
    [0x1E, 0xB5, 0x2F, 0xFD],
    [0x22, 0xB5, 0x2F, 0xFD],
    [0x23, 0xB5, 0x2F, 0xFD],
    [0x24, 0xB5, 0x2F, 0xFD],
    [0x25, 0xB5, 0x2F, 0xFD],
    [0x26, 0xB5, 0x2F, 0xFD],
    [0x27, 0xB5, 0x2F, 0xFD],
];

/// Asserts `output_len` bytes decoded from the zstd stream `input` stay
/// within the format's bound.
///
/// The bound is per block, not a fixed ratio: each block decodes to at most
/// `Block_Maximum_Size` and every block that decodes to anything costs at
/// least 4 input bytes, while frame headers, checksums and skippable frames
/// only consume input. So `output <= floor(input / 4) * 128 KiB`. A 4-byte
/// `RLE_Block` alone reaches 128 KiB, which is why no small constant ratio
/// can hold.
///
/// A pre-v0.8 legacy frame has no such bound: its decoders cap an RLE block
/// but not the decoded size of a compressed block. A legacy frame can start
/// only at a frame boundary, so its magic is somewhere in `input`; when one
/// is, the bound is not asserted.
pub fn assert_zstd_expansion_bounded(input: &[u8], output_len: usize) {
    if input
        .windows(4)
        .any(|window| ZSTD_LEGACY_MAGICS.iter().any(|magic| window == magic))
    {
        return;
    }
    let allowed = zstd_max_output(input.len());
    assert!(
        (output_len as u64) <= allowed,
        "zstd output exceeded the block bound {allowed}: input={} output={output_len}",
        input.len(),
    );
}

/// The most bytes [`assert_zstd_expansion_bounded`] allows from `input_len`
/// bytes of zstd1 frames.
#[must_use]
pub fn zstd_max_output(input_len: usize) -> u64 {
    (input_len as u64 / ZSTD_MIN_OUTPUT_BLOCK_BYTES).saturating_mul(ZSTD_BLOCK_MAXIMUM_SIZE)
}
