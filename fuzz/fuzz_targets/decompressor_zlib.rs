#![no_main]

//! Fuzz target for the raw deflate streaming decompressor.
//!
//! rsync's wire compression uses raw deflate (no zlib header / Adler-32
//! trailer) per upstream `deflateInit2(..., -MAX_WBITS, ...)`. The same
//! decoder is the entry point regardless of whether the backend resolves to
//! `zlib-ng`, `zlib-rs`, or `miniz_oxide` at build time, so this target
//! provides feature-agnostic coverage of the decode path.
//!
//! Invariants enforced per input:
//!
//! 1. The decoder may return an error but must never panic.
//! 2. Output never exceeds the raw-deflate format's own expansion bound,
//!    `oc_rsync_fuzz::DEFLATE_MAX_RATIO`.
//!
//! # Running
//!
//! ```bash
//! cargo +nightly fuzz run decompressor_zlib
//! ```

use std::io::Read;

use libfuzzer_sys::fuzz_target;

use compress::zlib::{CountingZlibDecoder, decompress_to_vec};
use oc_rsync_fuzz::{DEFLATE_MAX_RATIO, assert_deflate_expansion_bounded};
/// Absolute cap on bytes pulled out of the streaming decoder so we cannot
/// stall the fuzzer when an input expands without bound before the ratio
/// check fires.
const READ_BUDGET: u64 = 8 * 1024 * 1024;

fuzz_target!(|data: &[u8]| {
    // Streaming decoder path.
    let mut decoder = CountingZlibDecoder::new(data);
    let mut sink = Vec::new();
    let limit = std::cmp::min(
        READ_BUDGET,
        (data.len() as u64)
            .saturating_mul(DEFLATE_MAX_RATIO)
            .saturating_add(1),
    );
    let _ = (&mut decoder).take(limit).read_to_end(&mut sink);
    assert_deflate_expansion_bounded(data.len(), sink.len());

    // One-shot helper path. Guarded by an input-size ceiling because the
    // helper has no internal expansion cap - a zip-bomb stream could
    // otherwise blow the fuzzer's memory budget before the ratio check
    // fires.
    if data.len() <= 4096 {
        if let Ok(out) = decompress_to_vec(data) {
            assert_deflate_expansion_bounded(data.len(), out.len());
        }
    }
});
