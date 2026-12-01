#![no_main]

//! Fuzz target for the zstd streaming decompressor.
//!
//! Compressed input received over the rsync wire is fully untrusted: a
//! malicious peer can craft a frame that triggers excessive memory use
//! (zip-bomb) or an arithmetic edge case inside the decoder. This target
//! drives [`CountingZstdDecoder`] with arbitrary bytes and the convenience
//! [`decompress_to_vec`] helper, then enforces two invariants:
//!
//! 1. The decoder may return an error but must never panic.
//! 2. The total decompressed size stays within the zstd format's own
//!    block bound, `oc_rsync_fuzz::assert_zstd_expansion_bounded`.
//!
//! # Running
//!
//! ```bash
//! cargo +nightly fuzz run decompressor_zstd
//! ```

use std::io::Read;

use libfuzzer_sys::fuzz_target;

use compress::zstd::{CountingZstdDecoder, decompress_to_vec};
use oc_rsync_fuzz::{assert_zstd_expansion_bounded, zstd_max_output};

/// Absolute cap on bytes pulled out of the streaming decoder so we cannot
/// stall the fuzzer when an input expands without bound before the ratio
/// check fires.
const READ_BUDGET: u64 = 8 * 1024 * 1024;

fuzz_target!(|data: &[u8]| {
    // Streaming decoder path.
    if let Ok(mut decoder) = CountingZstdDecoder::new(data) {
        let mut sink = Vec::new();
        let limit = std::cmp::min(READ_BUDGET, zstd_max_output(data.len()).saturating_add(1));
        let _ = (&mut decoder).take(limit).read_to_end(&mut sink);
        assert_zstd_expansion_bounded(data, sink.len());
    }

    // One-shot helper path. Guarded by an input-size ceiling because the
    // helper has no internal expansion cap - a zip-bomb frame could
    // otherwise blow the fuzzer's memory budget before the ratio check
    // fires.
    if data.len() <= 4096 {
        if let Ok(out) = decompress_to_vec(data) {
            assert_zstd_expansion_bounded(data, out.len());
        }
    }
});
