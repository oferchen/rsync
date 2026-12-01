//! Helpers shared by the fuzz targets in `fuzz_targets/`.

/// Longest back-reference a deflate match can copy (RFC 1951 section 3.2.5).
const DEFLATE_MAX_MATCH: u64 = 258;

/// Fewest input bits one match can cost: a 1-bit length code plus a 1-bit
/// distance code in a dynamic-Huffman block (RFC 1951 section 3.2.7).
const DEFLATE_MIN_MATCH_BITS: u64 = 2;

/// Largest output-per-input-byte ratio any raw-deflate stream can reach
/// (1032). Literals and stored blocks expand less, and block headers only
/// consume input, so no valid or malformed stream can exceed it.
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
