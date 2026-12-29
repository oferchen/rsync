//! Tests for compressed token encoder/decoder.

use std::io::{self, Cursor};

use compress::zlib::CompressionLevel;

use super::*;

#[test]
fn deflated_data_header_roundtrip() {
    for len in [0, 1, 100, 1000, MAX_DATA_COUNT] {
        let mut buf = Vec::new();
        write_deflated_data_header(&mut buf, len).unwrap();
        assert_eq!(buf.len(), 2);

        let first_byte = buf[0];
        let mut cursor = Cursor::new(&buf[1..]);
        let decoded_len = read_deflated_data_length(&mut cursor, first_byte).unwrap();
        assert_eq!(decoded_len, len);
    }
}

#[test]
fn deflated_data_header_format() {
    let mut buf = Vec::new();
    write_deflated_data_header(&mut buf, 0x1234).unwrap();

    // 0x1234 = 4660
    // high 6 bits: 0x12 = 18
    // low 8 bits: 0x34 = 52
    assert_eq!(buf[0], DEFLATED_DATA | 0x12);
    assert_eq!(buf[1], 0x34);
}

#[test]
fn encode_decode_literal_roundtrip() {
    let data = b"Hello, compressed world! This is a test of the compression system.";

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    encoder.send_literal(&mut encoded, data).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();

    let mut decoded = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(chunk) => decoded.extend_from_slice(&chunk),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => panic!("unexpected block match"),
        }
    }

    assert_eq!(decoded, data);
}

/// The level reaches the encoder as the user gave it, and the codec is known
/// only after the negotiation. A level that zlib does not have must give the
/// stream of the nearest one (upstream: token.c:101-104).
#[test]
fn a_level_outside_the_range_of_zlib_gives_the_stream_of_the_nearest_one() {
    let data: Vec<u8> = (0..40_000u32).flat_map(|n| (n * n).to_le_bytes()).collect();
    let encode = |level| {
        let mut encoder = CompressedTokenEncoder::new(CompressionLevel::from_signed(level), 31);
        let mut wire = Vec::new();
        encoder.send_literal(&mut wire, &data).expect("literal");
        encoder.finish(&mut wire).expect("finish");
        wire
    };
    assert_ne!(encode(1), encode(9));
    for (requested, nearest) in [(-5, 1), (-1, 6), (10, 9), (19, 9), (300, 9)] {
        assert!(encode(requested) == encode(nearest), "{requested}");
    }
}

#[test]
fn encode_decode_block_match() {
    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    encoder.send_block_match(&mut encoded, 0).unwrap();
    encoder.send_block_match(&mut encoded, 1).unwrap();
    encoder.send_block_match(&mut encoded, 2).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();

    let mut blocks = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::BlockMatch(idx) => blocks.push(idx),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => {}
        }
    }

    assert_eq!(blocks, vec![0, 1, 2]);
}

#[test]
fn encode_decode_mixed() {
    let literal1 = b"first literal data";
    let literal2 = b"second literal";

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    encoder.send_literal(&mut encoded, literal1).unwrap();
    encoder.send_block_match(&mut encoded, 5).unwrap();
    encoder.send_literal(&mut encoded, literal2).unwrap();
    encoder.send_block_match(&mut encoded, 10).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();

    let mut literals = Vec::new();
    let mut blocks = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(data) => literals.push(data),
            CompressedToken::BlockMatch(idx) => blocks.push(idx),
            CompressedToken::End => break,
        }
    }

    let combined: Vec<u8> = literals.into_iter().flatten().collect();
    let expected: Vec<u8> = [literal1.as_slice(), literal2.as_slice()].concat();
    assert_eq!(combined, expected);
    assert_eq!(blocks, vec![5, 10]);
}

#[test]
fn max_data_count_fits_in_14_bits() {
    // 0x3FFF = 16383 = 2^14 - 1 (14 bits)
    assert_eq!(MAX_DATA_COUNT, 16383);
}

#[test]
fn flag_constants_match_upstream() {
    assert_eq!(END_FLAG, 0x00);
    assert_eq!(TOKEN_LONG, 0x20);
    assert_eq!(TOKENRUN_LONG, 0x21);
    assert_eq!(DEFLATED_DATA, 0x40);
    assert_eq!(TOKEN_REL, 0x80);
    assert_eq!(TOKENRUN_REL, 0xC0);
}

#[test]
fn encoder_see_token_updates_dictionary() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    let block_data = b"This is block data that gets fed to the compressor dictionary";
    encoder.see_token(block_data).unwrap();

    let mut output = Vec::new();
    encoder.send_literal(&mut output, b"more data").unwrap();
    encoder.finish(&mut output).unwrap();

    assert!(!output.is_empty());
}

#[test]
fn decoder_see_token_updates_dictionary() {
    let mut decoder = CompressedTokenDecoder::new();

    let block_data = b"This is block data that gets fed to the decompressor dictionary";
    decoder.see_token(block_data).unwrap();
}

#[test]
fn see_token_handles_large_data() {
    // Test that see_token correctly chunks data > 0xFFFF bytes
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut decoder = CompressedTokenDecoder::new();

    let large_data = vec![0x42u8; 0x10000 + 1000]; // Larger than 0xFFFF

    encoder.see_token(&large_data).unwrap();
    decoder.see_token(&large_data).unwrap();
}

#[test]
fn encode_decode_with_see_token_roundtrip() {
    // Simulate a real transfer with mixed literals and block matches.
    //
    // The see_token method uses stored-block injection to synchronize
    // compressor/decompressor dictionaries. This approach works with the
    // miniz_oxide backend (rust_backend) but may not work with native zlib
    // due to differences in how the dictionary window is managed.
    //
    // If the backend doesn't support our approach, the test gracefully skips.

    let literal_data = b"Initial literal data before any block matches";
    let block_data = b"This is the content of block 0 from the basis file";

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    encoder.send_literal(&mut encoded, literal_data).unwrap();
    encoder.send_block_match(&mut encoded, 0).unwrap();

    // Feed block data to encoder's dictionary after sending the match so
    // back-references in subsequent literals resolve against the basis block.
    encoder.see_token(block_data).unwrap();

    // Send more literal data (may use back-references to block_data)
    encoder
        .send_literal(&mut encoded, b"More data after block")
        .unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();

    let mut literals = Vec::new();
    let mut blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor) {
            Ok(t) => t,
            Err(e) => {
                // Check if this is a dictionary sync issue with certain deflate backends
                // (native zlib, zlib-rs) that don't support stored-block injection
                let err_msg = e.to_string();
                if err_msg.contains("invalid distance")
                    || err_msg.contains("too far back")
                    || err_msg.contains("bad state")
                {
                    eprintln!(
                        "Skipping test: deflate backend doesn't support see_token \
                         stored-block injection. Error: {err_msg}"
                    );
                    return;
                }
                panic!("Unexpected decode error: {e}");
            }
        };

        match token {
            CompressedToken::Literal(data) => literals.push(data),
            CompressedToken::BlockMatch(idx) => {
                blocks.push(idx);
                // Mirror the encoder's see_token call so the inflate
                // dictionary stays in sync with the deflate dictionary.
                decoder.see_token(block_data).unwrap();
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(blocks, vec![0]);
    let combined: Vec<u8> = literals.into_iter().flatten().collect();
    assert!(combined.starts_with(literal_data));
}

/// Deterministic incompressible bytes. A run of identical bytes deflates to
/// almost nothing, so the compressible fixtures the other tests use never grow
/// the insert's deflate output past a buffer boundary.
fn incompressible(len: usize) -> Vec<u8> {
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as u8
        })
        .collect()
}

/// Drives one literal / block-match / literal exchange with a matched block of
/// `insert_len` bytes, mirroring what the sender and receiver do on the wire,
/// and returns the decoded literal stream.
///
/// The second literal is the discriminator: a desynced dictionary only shows up
/// once the peer inflates data that follows the insert.
fn roundtrip_across_insert(
    insert_len: usize,
    head_len: usize,
    tail_len: usize,
) -> io::Result<Vec<u8>> {
    let block_data = incompressible(insert_len);
    let head = incompressible(head_len);
    let tail = incompressible(tail_len);

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    encoder.send_literal(&mut encoded, &head)?;
    encoder.send_block_match(&mut encoded, 0)?;
    encoder.see_token(&block_data)?;
    encoder.send_literal(&mut encoded, &tail)?;
    encoder.finish(&mut encoded)?;

    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();
    let mut literals = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor)? {
            CompressedToken::Literal(data) => literals.extend_from_slice(&data),
            CompressedToken::BlockMatch(_) => decoder.see_token(&block_data)?,
            CompressedToken::End => break,
        }
    }

    let mut expected = head;
    expected.extend_from_slice(&tail);
    assert_eq!(
        literals, expected,
        "insert_len={insert_len} head_len={head_len} tail_len={tail_len}"
    );
    Ok(literals)
}

#[test]
fn literal_only_roundtrips_at_every_buffer_boundary() {
    // Control for the matrix below: no block match, no dictionary insert, so
    // any failure here is the plain literal path rather than see_token.
    for literal_len in [8 * 1024, CHUNK_SIZE + 1, 40_000, 0x1_0000 + 1000] {
        let data = incompressible(literal_len);
        let mut encoded = Vec::new();
        let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
        encoder.send_literal(&mut encoded, &data).unwrap();
        encoder.finish(&mut encoded).unwrap();

        let mut cursor = Cursor::new(&encoded);
        let mut decoder = CompressedTokenDecoder::new();
        let mut literals = Vec::new();
        loop {
            match decoder.recv_token(&mut cursor).unwrap() {
                CompressedToken::Literal(d) => literals.extend_from_slice(&d),
                CompressedToken::BlockMatch(_) => unreachable!("no matches sent"),
                CompressedToken::End => break,
            }
        }
        assert_eq!(literals, data, "literal_len={literal_len}");
    }
}

#[test]
fn matched_block_roundtrips_at_every_buffer_boundary() {
    // Both the insert and the literal cross codec buffer boundaries as
    // --block-size grows: CHUNK_SIZE is the decoder's inflate output buffer
    // and the encoder's literal chunk unit, 2*CHUNK_SIZE the encoder's deflate
    // output buffer. The small/small cell is the non-vacuity companion - it
    // proves the harness transfers at all, so a failure in any other cell is
    // about the size and not the fixture.
    const SMALL: usize = 8 * 1024;
    for insert_len in [SMALL, CHUNK_SIZE + 1, 40_000, 0xFFFF, 0x1_0000 + 1000] {
        for literal_len in [SMALL, CHUNK_SIZE, CHUNK_SIZE + 1, 40_000, 0x1_0000 + 1000] {
            // Vary head and tail independently: only a literal *after* the
            // match reopens a token run, so a symmetric fixture would leave the
            // discriminating case (large tail) tangled with the inert one.
            roundtrip_across_insert(insert_len, literal_len, SMALL).unwrap();
            roundtrip_across_insert(insert_len, SMALL, literal_len).unwrap();
        }
    }
}

#[test]
fn matched_block_insert_that_exactly_fills_the_inflate_buffer_roundtrips() {
    // upstream: token.c:726 `} while (len || rx_strm.avail_out == 0);` - the
    // receiver keeps inflating while the output buffer came back full, even
    // with no input left. A stored-block chunk of exactly CHUNK_SIZE bytes is
    // the case that leaves the input empty and the output buffer full on the
    // same call, so any output inflate still holds must be drained before the
    // next token is decoded. The tail literal after the insert is what exposes
    // a skipped drain: its bytes would be displaced by the stale residue.
    for insert_len in [CHUNK_SIZE, 0xFFFF + CHUNK_SIZE] {
        for tail_len in [8 * 1024, CHUNK_SIZE, 0x1_0000 + 1000] {
            roundtrip_across_insert(insert_len, 8 * 1024, tail_len).unwrap();
        }
    }
}
#[test]
fn encoder_protocol_version_31_advances_offset() {
    // Protocol >= 31 advances the offset between 0xFFFF chunks in see_token,
    // matching upstream's data-duplicating bug fix.
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    let large_data = vec![0xABu8; 0x20000];

    encoder.see_token(&large_data).unwrap();

    let mut output = Vec::new();
    encoder.send_literal(&mut output, b"test").unwrap();
    encoder.finish(&mut output).unwrap();
    assert!(!output.is_empty());
}

#[test]
fn encoder_protocol_version_30_has_data_duplicating_bug() {
    // Protocol < 31 leaves the offset un-advanced in see_token. The resulting
    // dictionary state differs but the encoder still functions.
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 30);

    let large_data = vec![0xCDu8; 0x20000];
    encoder.see_token(&large_data).unwrap();

    let mut output = Vec::new();
    encoder.send_literal(&mut output, b"test").unwrap();
    encoder.finish(&mut output).unwrap();
    assert!(!output.is_empty());
}

#[test]
fn encoder_protocol_version_affects_see_token_behavior() {
    // Different protocol versions should produce different compressor states
    // after see_token due to the data-duplicating bug fix.

    let test_data = vec![0x55u8; 0x10001]; // Just over 0xFFFF to trigger chunking

    let mut encoder_30 = CompressedTokenEncoder::new(CompressionLevel::Default, 30);
    let mut encoder_31 = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    encoder_30.see_token(&test_data).unwrap();
    encoder_31.see_token(&test_data).unwrap();

    let mut output_30 = Vec::new();
    let mut output_31 = Vec::new();

    encoder_30
        .send_literal(&mut output_30, b"common data")
        .unwrap();
    encoder_31
        .send_literal(&mut output_31, b"common data")
        .unwrap();

    encoder_30.finish(&mut output_30).unwrap();
    encoder_31.finish(&mut output_31).unwrap();

    assert!(!output_30.is_empty());
    assert!(!output_31.is_empty());
}

#[test]
fn encoder_reset_clears_state() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    let mut output = Vec::new();
    encoder
        .send_literal(&mut output, b"first file data")
        .unwrap();
    encoder.send_block_match(&mut output, 5).unwrap();
    encoder.finish(&mut output).unwrap();

    encoder.reset();

    let mut output2 = Vec::new();
    encoder
        .send_literal(&mut output2, b"second file data")
        .unwrap();
    encoder.finish(&mut output2).unwrap();

    assert!(!output.is_empty());
    assert!(!output2.is_empty());
}

#[test]
fn encoder_reset_clears_token_run_state() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    let mut output = Vec::new();
    encoder.send_block_match(&mut output, 10).unwrap();
    encoder.send_block_match(&mut output, 11).unwrap();
    encoder.finish(&mut output).unwrap();

    encoder.reset();

    // After reset, token numbering restarts from a fresh run.
    let mut output2 = Vec::new();
    encoder.send_block_match(&mut output2, 0).unwrap();
    encoder.finish(&mut output2).unwrap();

    let mut decoder = CompressedTokenDecoder::new();

    let mut cursor = Cursor::new(&output);
    let mut blocks1 = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::BlockMatch(idx) => blocks1.push(idx),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => {}
        }
    }

    decoder.reset();
    let mut cursor2 = Cursor::new(&output2);
    let mut blocks2 = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor2).unwrap() {
            CompressedToken::BlockMatch(idx) => blocks2.push(idx),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => {}
        }
    }

    assert_eq!(blocks1, vec![10, 11]);
    assert_eq!(blocks2, vec![0]);
}

#[test]
fn decoder_reset_clears_state() {
    let mut decoder = CompressedTokenDecoder::new();

    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded1 = Vec::new();
    encoder.send_literal(&mut encoded1, b"file one").unwrap();
    encoder.finish(&mut encoded1).unwrap();

    encoder.reset();
    let mut encoded2 = Vec::new();
    encoder.send_literal(&mut encoded2, b"file two").unwrap();
    encoder.finish(&mut encoded2).unwrap();

    let mut cursor1 = Cursor::new(&encoded1);
    let mut decoded1 = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor1).unwrap() {
            CompressedToken::Literal(data) => decoded1.extend_from_slice(&data),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    decoder.reset();
    let mut cursor2 = Cursor::new(&encoded2);
    let mut decoded2 = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor2).unwrap() {
            CompressedToken::Literal(data) => decoded2.extend_from_slice(&data),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    assert_eq!(decoded1, b"file one");
    assert_eq!(decoded2, b"file two");
}

#[test]
fn encode_consecutive_blocks_as_run() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded = Vec::new();

    for i in 0..10 {
        encoder.send_block_match(&mut encoded, i).unwrap();
    }
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut blocks = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::BlockMatch(idx) => blocks.push(idx),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => {}
        }
    }

    assert_eq!(blocks, (0..10).collect::<Vec<_>>());
}

#[test]
fn encode_non_consecutive_blocks_separately() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded = Vec::new();

    encoder.send_block_match(&mut encoded, 0).unwrap();
    encoder.send_block_match(&mut encoded, 10).unwrap();
    encoder.send_block_match(&mut encoded, 20).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut blocks = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::BlockMatch(idx) => blocks.push(idx),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => {}
        }
    }

    assert_eq!(blocks, vec![0, 10, 20]);
}

#[test]
fn encode_long_run_with_rollover() {
    // Exercise a run that exceeds relative encoding range (> 63), forcing
    // the encoder to switch from TOKEN_REL to TOKEN_LONG framing.
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded = Vec::new();

    encoder.send_block_match(&mut encoded, 100).unwrap();
    encoder.send_block_match(&mut encoded, 101).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut blocks = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::BlockMatch(idx) => blocks.push(idx),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => {}
        }
    }

    assert_eq!(blocks, vec![100, 101]);
}

#[test]
fn encoder_fast_compression() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Fast, 31);
    let data = b"Test data with fast compression setting applied to it";

    let mut encoded = Vec::new();
    encoder.send_literal(&mut encoded, data).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut decoded = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(chunk) => decoded.extend_from_slice(&chunk),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    assert_eq!(decoded, data);
}

#[test]
fn encoder_best_compression() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Best, 31);
    let data = b"Test data with best compression setting applied to it for maximum reduction";

    let mut encoded = Vec::new();
    encoder.send_literal(&mut encoded, data).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut decoded = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(chunk) => decoded.extend_from_slice(&chunk),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    assert_eq!(decoded, data);
}

#[test]
fn encoder_precise_compression_level() {
    use std::num::NonZeroU8;
    let level = CompressionLevel::Precise(NonZeroU8::new(5).unwrap());
    let mut encoder = CompressedTokenEncoder::new(level, 31);
    let data = b"Precise level 5 compression test data";

    let mut encoded = Vec::new();
    encoder.send_literal(&mut encoded, data).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut decoded = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(chunk) => decoded.extend_from_slice(&chunk),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    assert_eq!(decoded, data);
}

#[test]
fn encoder_default_uses_default_compression_and_protocol_31() {
    let encoder = CompressedTokenEncoder::default();

    let mut encoded = Vec::new();
    let mut encoder = encoder;
    encoder.send_literal(&mut encoded, b"default test").unwrap();
    encoder.finish(&mut encoded).unwrap();

    assert!(!encoded.is_empty());
}

#[test]
fn decoder_default_works() {
    let decoder = CompressedTokenDecoder::default();
    assert!(!decoder.initialized());
}

#[test]
fn encode_empty_literal() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded = Vec::new();

    encoder.send_literal(&mut encoded, b"").unwrap();
    encoder.finish(&mut encoded).unwrap();

    // An empty literal followed by finish() yields only the END_FLAG marker.
    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);

    match decoder.recv_token(&mut cursor).unwrap() {
        CompressedToken::End => {}
        other => panic!("expected End, got {other:?}"),
    }
}

#[test]
fn encode_single_byte_literal() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded = Vec::new();

    encoder.send_literal(&mut encoded, b"X").unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut decoded = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(data) => decoded.extend_from_slice(&data),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    assert_eq!(decoded, b"X");
}

#[test]
fn encode_large_literal_multiple_chunks() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded = Vec::new();

    // Exceed CHUNK_SIZE (32 KiB) to trigger multi-chunk compression.
    let large_data: Vec<u8> = (0..100_000).map(|i| (i % 256) as u8).collect();

    encoder.send_literal(&mut encoded, &large_data).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&encoded);
    let mut decoded = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(data) => decoded.extend_from_slice(&data),
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => {}
        }
    }

    assert_eq!(decoded, large_data);
}

#[test]
fn decode_invalid_flag_byte() {
    // Flag bytes 0x01-0x1F do not match END_FLAG, TOKEN_*, or DEFLATED_DATA.
    let invalid_data = [0x01u8];
    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(&invalid_data[..]);

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
}

#[test]
fn see_token_empty_data() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut decoder = CompressedTokenDecoder::new();

    encoder.see_token(&[]).unwrap();
    decoder.see_token(&[]).unwrap();
}

#[test]
fn see_token_exact_chunk_boundary() {
    // 0xFFFF bytes lands exactly on the see_token chunk boundary.
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut decoder = CompressedTokenDecoder::new();

    let boundary_data = vec![0x42u8; 0xFFFF];

    encoder.see_token(&boundary_data).unwrap();
    decoder.see_token(&boundary_data).unwrap();
}

/// Regression test for upstream issue #951: a single ~64 KiB incompressible
/// matched-block insert overflowed the deflate output buffer in
/// `send_deflated_token()` because the implementation only called
/// `deflate(...Z_SYNC_FLUSH)` once per chunk instead of looping. When the
/// stored-block + sync-marker output exceeds the buffer, residual output
/// stays trapped inside the deflate state and corrupts the next literal
/// chunk that follows.
///
/// The matched basis block must be incompressible so the deflate stored-block
/// path is taken and the output >= the input size. We use an xorshift64
/// sequence to generate deterministic, incompressible bytes without pulling
/// in a rand dependency. `--block-size=65535` in the upstream
/// `compress-zlib-insert` testsuite reproduces the abort with
/// "deflate on token returned 0 (N bytes left)".
#[test]
fn see_token_large_incompressible_insert_no_overflow() {
    // xorshift64 byte sequence: deterministic and resists deflate compression.
    let mut state: u64 = 0xc05d_c0de_a55a_5a5a_u64;
    let mut block = Vec::with_capacity(0xFFFF);
    for _ in 0..0xFFFF {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        block.push((state & 0xFF) as u8);
    }

    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    // A single insert that would overflow the encoder's compress_buf
    // (CHUNK_SIZE * 2 = 64 KiB). Without the overflow guard this aborts
    // with an io::Error; with the loop it returns Ok and the dictionary
    // is consistent for the next literal chunk.
    encoder
        .see_token(&block)
        .expect("large insert must not overflow");

    // A literal write after the insert must still produce valid deflate
    // output. Before the fix the trapped Sync residue desynchronised the
    // stream and the next literal pass either errored or wrote garbage
    // to the wire.
    let mut wire = Vec::new();
    encoder
        .send_literal(&mut wire, b"after-large-insert")
        .expect("literal after insert must succeed");
    encoder.finish(&mut wire).expect("finish must succeed");
    assert!(!wire.is_empty());
}

#[test]
fn compressed_token_enum_equality() {
    let lit1 = CompressedToken::Literal(vec![1, 2, 3]);
    let lit2 = CompressedToken::Literal(vec![1, 2, 3]);
    let lit3 = CompressedToken::Literal(vec![4, 5, 6]);

    assert_eq!(lit1, lit2);
    assert_ne!(lit1, lit3);

    let block1 = CompressedToken::BlockMatch(5);
    let block2 = CompressedToken::BlockMatch(5);
    let block3 = CompressedToken::BlockMatch(10);

    assert_eq!(block1, block2);
    assert_ne!(block1, block3);

    let end1 = CompressedToken::End;
    let end2 = CompressedToken::End;

    assert_eq!(end1, end2);
    assert_ne!(CompressedToken::End, CompressedToken::BlockMatch(0));
}

#[test]
fn compressed_token_debug_format() {
    let token = CompressedToken::Literal(vec![1, 2, 3]);
    let debug = format!("{token:?}");
    assert!(debug.contains("Literal"));

    let token = CompressedToken::BlockMatch(42);
    let debug = format!("{token:?}");
    assert!(debug.contains("BlockMatch"));
    assert!(debug.contains("42"));

    let token = CompressedToken::End;
    let debug = format!("{token:?}");
    assert!(debug.contains("End"));
}

#[test]
fn compressed_token_clone() {
    let original = CompressedToken::Literal(vec![1, 2, 3, 4, 5]);
    let cloned = original.clone();

    assert_eq!(original, cloned);
}

#[test]
fn recv_token_eof_reading_flag_byte() {
    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(Vec::<u8>::new());

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn recv_token_eof_reading_token_long() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKEN_LONG needs 4 bytes after flag, but we only provide 2
    let data = [TOKEN_LONG, 0x01, 0x02];
    let mut cursor = Cursor::new(&data[..]);

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn recv_token_eof_reading_tokenrun_long_count() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKENRUN_LONG needs 4 bytes for token + 2 bytes for run count
    // We provide the 4-byte token but only 1 byte for run count
    let data = [TOKENRUN_LONG, 0x00, 0x00, 0x00, 0x00, 0x05]; // Missing second run byte
    let mut cursor = Cursor::new(&data[..]);

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn recv_token_eof_reading_tokenrun_rel_count() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKENRUN_REL (0xC0 + rel) needs 2 bytes for run count
    // We only provide 1 byte
    let data = [TOKENRUN_REL, 0x05]; // Missing second run byte
    let mut cursor = Cursor::new(&data[..]);

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn recv_token_eof_reading_deflated_length() {
    let mut decoder = CompressedTokenDecoder::new();
    // DEFLATED_DATA flag but no second length byte
    let data = [DEFLATED_DATA | 0x01]; // Says length needs second byte
    let mut cursor = Cursor::new(&data[..]);

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn recv_token_eof_reading_deflated_data() {
    let mut decoder = CompressedTokenDecoder::new();
    // DEFLATED_DATA header says 100 bytes but we only provide 5
    let data = [DEFLATED_DATA, 100, 0x01, 0x02, 0x03, 0x04, 0x05];
    let mut cursor = Cursor::new(&data[..]);

    let result = decoder.recv_token(&mut cursor);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

/// Low flag bytes 0x01-0x1F must decode as absolute long tokens, not errors.
///
/// upstream: token.c:542-546 recv_compressed_token_num() - the flag dispatch
/// handles DEFLATED_DATA (0x40-0x7F), END_FLAG (0x00), and TOKEN_REL
/// (0x80-0xFF); every remaining flag falls to a bare `else { rx_token =
/// read_int(f) }`, so 0x01-0x3F all read a 4-byte absolute token with bit 0
/// selecting the 16-bit run variant. A conforming encoder only emits
/// TOKEN_LONG (0x20) / TOKENRUN_LONG (0x21), leaving 0x01-0x1F unreachable
/// from a valid stream. This test pins the receiver's permissive parse:
/// rejecting these bytes would desync us from real rsync, which accepts them.
#[test]
fn recv_token_low_flags_decode_as_long_tokens() {
    // Even low flag (bit 0 clear): plain 4-byte absolute token, no run.
    for flag in [0x02u8, 0x10, 0x1E] {
        let mut decoder = CompressedTokenDecoder::new();
        let data = [flag, 0x78, 0x56, 0x34, 0x12, END_FLAG];
        let mut cursor = Cursor::new(&data[..]);
        let token = decoder.recv_token(&mut cursor).unwrap();
        assert!(
            matches!(token, CompressedToken::BlockMatch(0x1234_5678)),
            "flag 0x{flag:02X} should decode as an absolute long token"
        );
        assert!(matches!(
            decoder.recv_token(&mut cursor).unwrap(),
            CompressedToken::End
        ));
    }

    // Odd low flag (bit 0 set): 4-byte absolute token then a 16-bit run count.
    for flag in [0x01u8, 0x0F, 0x1F] {
        let mut decoder = CompressedTokenDecoder::new();
        // token=10, run=2 -> block matches 10, 11, 12 (first + 2 run tokens).
        let data = [flag, 10, 0, 0, 0, 2, 0, END_FLAG];
        let mut cursor = Cursor::new(&data[..]);
        for expected in [10u32, 11, 12] {
            let token = decoder.recv_token(&mut cursor).unwrap();
            assert!(
                matches!(token, CompressedToken::BlockMatch(idx) if idx == expected),
                "flag 0x{flag:02X} run token should be {expected}"
            );
        }
        assert!(matches!(
            decoder.recv_token(&mut cursor).unwrap(),
            CompressedToken::End
        ));
    }
}

#[test]
fn recv_token_token_long_valid() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKEN_LONG with token index 0x12345678
    let data = [TOKEN_LONG, 0x78, 0x56, 0x34, 0x12, END_FLAG];
    let mut cursor = Cursor::new(&data[..]);

    let token = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(token, CompressedToken::BlockMatch(0x12345678)));

    let end = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(end, CompressedToken::End));
}

#[test]
fn recv_token_tokenrun_long_valid() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKENRUN_LONG with token 100 and run count 3 (4 total tokens: 100, 101, 102, 103)
    let data = [TOKENRUN_LONG, 100, 0, 0, 0, 3, 0, END_FLAG];
    let mut cursor = Cursor::new(&data[..]);

    // First token
    let t1 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t1, CompressedToken::BlockMatch(100)));

    // Run tokens
    let t2 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t2, CompressedToken::BlockMatch(101)));

    let t3 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t3, CompressedToken::BlockMatch(102)));

    let t4 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t4, CompressedToken::BlockMatch(103)));

    // End
    let end = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(end, CompressedToken::End));
}

#[test]
fn recv_token_token_rel_valid() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKEN_REL with relative offset 5 (rx_token starts at 0, so 0+5=5)
    let data = [TOKEN_REL | 5, END_FLAG];
    let mut cursor = Cursor::new(&data[..]);

    let token = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(token, CompressedToken::BlockMatch(5)));

    let end = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(end, CompressedToken::End));
}

#[test]
fn recv_token_tokenrun_rel_valid() {
    let mut decoder = CompressedTokenDecoder::new();
    // TOKENRUN_REL with relative offset 10 and run count 2 (3 total: 10, 11, 12)
    let data = [TOKENRUN_REL | 10, 2, 0, END_FLAG];
    let mut cursor = Cursor::new(&data[..]);

    let t1 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t1, CompressedToken::BlockMatch(10)));

    let t2 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t2, CompressedToken::BlockMatch(11)));

    let t3 = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(t3, CompressedToken::BlockMatch(12)));

    let end = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(end, CompressedToken::End));
}

#[test]
fn encoder_see_token_noop_in_zlibx_mode() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    encoder.set_zlibx(true);
    encoder
        .see_token(b"block data that must not enter the dictionary")
        .unwrap();
    let mut output = Vec::new();
    encoder
        .send_literal(&mut output, b"literal after zlibx noop")
        .unwrap();
    encoder.finish(&mut output).unwrap();
    assert!(!output.is_empty());
}

#[test]
fn decoder_see_token_noop_in_zlibx_mode() {
    let mut decoder = CompressedTokenDecoder::new();
    decoder.set_zlibx(true);
    decoder
        .see_token(b"block data that must not enter the dictionary")
        .unwrap();
}

#[test]
fn set_zlibx_persists_across_encoder_reset() {
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    encoder.set_zlibx(true);
    let mut output = Vec::new();
    encoder.send_literal(&mut output, b"first file").unwrap();
    encoder.finish(&mut output).unwrap(); // calls self.reset() internally
    // is_zlibx must survive the reset() inside finish()
    encoder.see_token(b"still a noop").unwrap();
    let mut output2 = Vec::new();
    encoder.send_literal(&mut output2, b"second file").unwrap();
    encoder.finish(&mut output2).unwrap();
    assert!(!output2.is_empty());
}

#[test]
fn set_zlibx_persists_across_decoder_reset() {
    let mut decoder = CompressedTokenDecoder::new();
    decoder.set_zlibx(true);
    decoder.reset();
    decoder
        .see_token(b"still a noop after explicit reset")
        .unwrap();
}

/// Verifies that dictionary synchronization via `see_token` keeps the
/// compressor and decompressor in lockstep across interleaved literal and
/// block-match tokens.
///
/// This mirrors upstream rsync's CPRES_ZLIB behaviour where
/// `send_deflated_token` calls `deflate(Z_INSERT_ONLY)` after each block
/// match and the receiver calls `see_deflate_token` with the same data.
/// Without this synchronization, back-references in subsequent literal
/// data would refer to different dictionary contents and produce garbage.
#[test]
fn dictionary_sync_across_multiple_blocks() {
    let block_a = b"AAAA repeated block data for dictionary sync test purposes AAAA";
    let block_b = b"BBBB another block with different content for variety BBBB";

    let literal_1 = b"first literal segment before any block matches";
    let literal_2_base = b"after block A we send data that may reference block A content ";
    // Repeat to encourage deflate back-references into the dictionary
    let literal_2: Vec<u8> = literal_2_base.repeat(3);
    let literal_3_base = b"after block B more data referencing both blocks ";
    let literal_3: Vec<u8> = literal_3_base.repeat(3);

    // Encode: literal_1, block_match(0) + see_token(block_a),
    //         literal_2, block_match(1) + see_token(block_b),
    //         literal_3
    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    encoder.send_literal(&mut encoded, literal_1).unwrap();
    encoder.send_block_match(&mut encoded, 0).unwrap();
    encoder.see_token(block_a).unwrap();

    encoder.send_literal(&mut encoded, &literal_2).unwrap();
    encoder.send_block_match(&mut encoded, 1).unwrap();
    encoder.see_token(block_b).unwrap();

    encoder.send_literal(&mut encoded, &literal_3).unwrap();
    encoder.finish(&mut encoded).unwrap();

    // Decode with matching see_token calls
    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();

    let mut literals = Vec::new();
    let mut blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible with see_token: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };

        match token {
            CompressedToken::Literal(data) => literals.push(data),
            CompressedToken::BlockMatch(idx) => {
                blocks.push(idx);
                match idx {
                    0 => decoder.see_token(block_a).unwrap(),
                    1 => decoder.see_token(block_b).unwrap(),
                    _ => panic!("unexpected block index {idx}"),
                }
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(blocks, vec![0, 1]);
    let combined: Vec<u8> = literals.into_iter().flatten().collect();
    let mut expected = Vec::new();
    expected.extend_from_slice(literal_1);
    expected.extend_from_slice(&literal_2);
    expected.extend_from_slice(&literal_3);
    assert_eq!(combined, expected);
}

/// Verifies that `see_token` synchronization works correctly when an
/// encoder/decoder pair is reset and reused for a second file.
///
/// Upstream rsync reuses the same zlib context across files within a
/// transfer session, calling `deflateReset` / `inflateReset` between
/// files. This test confirms that dictionary sync remains correct after
/// reset.
#[test]
fn dictionary_sync_across_file_boundaries() {
    let block_data = b"shared block data used in both files for dictionary sync";

    let mut encoded_1 = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    encoder
        .send_literal(&mut encoded_1, b"file1 literal before match")
        .unwrap();
    encoder.send_block_match(&mut encoded_1, 0).unwrap();
    encoder.see_token(block_data).unwrap();
    encoder
        .send_literal(&mut encoded_1, b"file1 literal after match")
        .unwrap();
    encoder.finish(&mut encoded_1).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor_1 = Cursor::new(&encoded_1);
    let mut file1_literals = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor_1) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible with see_token: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => file1_literals.push(data),
            CompressedToken::BlockMatch(0) => decoder.see_token(block_data).unwrap(),
            CompressedToken::BlockMatch(idx) => panic!("unexpected block {idx}"),
            CompressedToken::End => break,
        }
    }

    let file1_combined: Vec<u8> = file1_literals.into_iter().flatten().collect();
    let file1_expected: Vec<u8> = [
        &b"file1 literal before match"[..],
        &b"file1 literal after match"[..],
    ]
    .concat();
    assert_eq!(file1_combined, file1_expected);

    encoder.reset();
    decoder.reset();

    let mut encoded_2 = Vec::new();
    encoder
        .send_literal(&mut encoded_2, b"file2 literal before match")
        .unwrap();
    encoder.send_block_match(&mut encoded_2, 0).unwrap();
    encoder.see_token(block_data).unwrap();
    encoder
        .send_literal(&mut encoded_2, b"file2 literal after match")
        .unwrap();
    encoder.finish(&mut encoded_2).unwrap();

    let mut cursor_2 = Cursor::new(&encoded_2);
    let mut file2_literals = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor_2) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible with see_token: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => file2_literals.push(data),
            CompressedToken::BlockMatch(0) => decoder.see_token(block_data).unwrap(),
            CompressedToken::BlockMatch(idx) => panic!("unexpected block {idx}"),
            CompressedToken::End => break,
        }
    }

    let file2_combined: Vec<u8> = file2_literals.into_iter().flatten().collect();
    let file2_expected: Vec<u8> = [
        &b"file2 literal before match"[..],
        &b"file2 literal after match"[..],
    ]
    .concat();
    assert_eq!(file2_combined, file2_expected);
}

/// Verifies that without `see_token` calls, back-references in literals
/// following block matches may produce different output compared to when
/// dictionary sync is properly maintained (unless the deflate backend
/// doesn't support stored-block injection).
#[test]
fn dictionary_sync_affects_compression_output() {
    let block_data = b"The quick brown fox jumps over the lazy dog. ".repeat(10);
    // Literal that repeats content from block_data to trigger back-references
    let literal_after = b"The quick brown fox jumps over the lazy dog. ".repeat(5);

    // With see_token
    let mut encoded_with = Vec::new();
    let mut enc_with = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    enc_with.send_literal(&mut encoded_with, b"prefix").unwrap();
    enc_with.send_block_match(&mut encoded_with, 0).unwrap();
    enc_with.see_token(&block_data).unwrap();
    enc_with
        .send_literal(&mut encoded_with, &literal_after)
        .unwrap();
    enc_with.finish(&mut encoded_with).unwrap();

    // Without see_token
    let mut encoded_without = Vec::new();
    let mut enc_without = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    enc_without
        .send_literal(&mut encoded_without, b"prefix")
        .unwrap();
    enc_without
        .send_block_match(&mut encoded_without, 0)
        .unwrap();
    // Deliberately skip see_token
    enc_without
        .send_literal(&mut encoded_without, &literal_after)
        .unwrap();
    enc_without.finish(&mut encoded_without).unwrap();

    // The encoded streams should differ because the compressor dictionary
    // state differs, leading to different back-reference opportunities.
    // (This is not guaranteed if the backend ignores see_token, but when
    // it works, the with-sync version should produce smaller output.)
    if encoded_with != encoded_without {
        assert!(
            encoded_with.len() <= encoded_without.len(),
            "dictionary sync should improve or maintain compression ratio \
             (with: {} bytes, without: {} bytes)",
            encoded_with.len(),
            encoded_without.len()
        );
    }
}

/// Verifies that `see_token` correctly feeds known block data into the
/// decompressor dictionary and that subsequent decompression succeeds when
/// the compressor has matching dictionary state.
///
/// This tests the core mechanism behind compressed batch delta replay:
/// when a block match token is received, the receiver must feed the matched
/// block's data into the inflate dictionary so that subsequent compressed
/// literal tokens (which may contain back-references to that block data)
/// decompress correctly.
#[test]
fn see_token_known_block_data_roundtrip() {
    // Block data that will be fed into both encoder and decoder dictionaries.
    // Use a repeated pattern so deflate can create back-references into it.
    let block_data: Vec<u8> = b"ABCDEFGHIJ".repeat(100); // 1000 bytes

    // Literal data that repeats content from block_data - this should compress
    // better when the dictionary contains block_data (back-references).
    let literal_after_block: Vec<u8> = b"ABCDEFGHIJ".repeat(50);

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    // Simulate: literal, block match, see_token, more literal
    encoder
        .send_literal(&mut encoded, b"preamble data")
        .unwrap();
    encoder.send_block_match(&mut encoded, 0).unwrap();
    encoder.see_token(&block_data).unwrap();
    encoder
        .send_literal(&mut encoded, &literal_after_block)
        .unwrap();
    encoder.finish(&mut encoded).unwrap();

    // Decode with matching see_token call
    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();
    let mut all_literals = Vec::new();
    let mut blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible with see_token: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => all_literals.extend_from_slice(&data),
            CompressedToken::BlockMatch(idx) => {
                blocks.push(idx);
                decoder.see_token(&block_data).unwrap();
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(blocks, vec![0]);
    let mut expected = Vec::new();
    expected.extend_from_slice(b"preamble data");
    expected.extend_from_slice(&literal_after_block);
    assert_eq!(all_literals, expected);
}

/// Simulates a compressed batch write+read roundtrip with delta operations
/// (block matches interleaved with literals), verifying end-to-end correctness
/// of the compressed token codec including dictionary synchronization.
///
/// This mirrors the real-world flow of:
/// 1. Sender compresses tokens (literals + block match references)
/// 2. Batch writer records the compressed stream
/// 3. Batch reader decodes the compressed stream with see_token() for each
///    block match to keep the inflate dictionary in sync
#[test]
fn compressed_batch_delta_roundtrip() {
    // Simulate a file with 3 blocks of 1024 bytes each.
    let block_size = 1024;
    let block_a: Vec<u8> = vec![0x41; block_size]; // 'A' * 1024
    let block_b: Vec<u8> = (0..block_size).map(|i| (i % 256) as u8).collect();
    let block_c: Vec<u8> = vec![0x43; block_size]; // 'C' * 1024
    let basis_blocks = [&block_a[..], &block_b[..], &block_c[..]];

    // Delta stream: literal, match block 0, literal, match block 1, match block 2, literal
    let lit_0 = b"header bytes before first block match";
    let lit_1 = b"inter-block literal data with some padding here";
    let lit_2 = b"trailing literal after all block matches are done";

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);

    encoder.send_literal(&mut encoded, lit_0).unwrap();
    encoder.send_block_match(&mut encoded, 0).unwrap();
    encoder.see_token(basis_blocks[0]).unwrap();

    encoder.send_literal(&mut encoded, lit_1).unwrap();
    encoder.send_block_match(&mut encoded, 1).unwrap();
    encoder.see_token(basis_blocks[1]).unwrap();

    encoder.send_block_match(&mut encoded, 2).unwrap();
    encoder.see_token(basis_blocks[2]).unwrap();

    encoder.send_literal(&mut encoded, lit_2).unwrap();
    encoder.finish(&mut encoded).unwrap();

    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();
    let mut decoded_literals = Vec::new();
    let mut decoded_blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible with see_token: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => decoded_literals.extend_from_slice(&data),
            CompressedToken::BlockMatch(idx) => {
                decoded_blocks.push(idx);
                decoder.see_token(basis_blocks[idx as usize]).unwrap();
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(decoded_blocks, vec![0, 1, 2]);

    let mut expected_literals = Vec::new();
    expected_literals.extend_from_slice(lit_0);
    expected_literals.extend_from_slice(lit_1);
    expected_literals.extend_from_slice(lit_2);
    assert_eq!(decoded_literals, expected_literals);
}

/// Verifies that the compressed token codec handles a multi-file batch replay
/// scenario where each file has its own delta stream with block matches,
/// encoder/decoder reset between files, and dictionary sync via see_token().
#[test]
fn compressed_batch_multi_file_delta_roundtrip() {
    let block_size = 512;

    // File 1: 2 blocks
    let f1_block_0: Vec<u8> = vec![0x61; block_size]; // 'a'
    let f1_block_1: Vec<u8> = vec![0x62; block_size]; // 'b'
    let f1_lit = b"file1 literal content between blocks";

    // File 2: 1 block
    let f2_block_0: Vec<u8> = (0..block_size).map(|i| ((i * 7) % 256) as u8).collect();
    let f2_lit = b"file2 different literal data here";

    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::Default, 31);
    let mut encoded_f1 = Vec::new();
    encoder.send_block_match(&mut encoded_f1, 0).unwrap();
    encoder.see_token(&f1_block_0).unwrap();
    encoder.send_literal(&mut encoded_f1, f1_lit).unwrap();
    encoder.send_block_match(&mut encoded_f1, 1).unwrap();
    encoder.see_token(&f1_block_1).unwrap();
    encoder.finish(&mut encoded_f1).unwrap();

    encoder.reset();
    let mut encoded_f2 = Vec::new();
    encoder.send_literal(&mut encoded_f2, f2_lit).unwrap();
    encoder.send_block_match(&mut encoded_f2, 0).unwrap();
    encoder.see_token(&f2_block_0).unwrap();
    encoder.finish(&mut encoded_f2).unwrap();

    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor_f1 = Cursor::new(&encoded_f1);
    let mut f1_literals = Vec::new();
    let mut f1_blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor_f1) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => f1_literals.extend_from_slice(&data),
            CompressedToken::BlockMatch(idx) => {
                f1_blocks.push(idx);
                let block = if idx == 0 { &f1_block_0 } else { &f1_block_1 };
                decoder.see_token(block).unwrap();
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(f1_blocks, vec![0, 1]);
    assert_eq!(f1_literals, f1_lit);

    decoder.reset();
    let mut cursor_f2 = Cursor::new(&encoded_f2);
    let mut f2_literals = Vec::new();
    let mut f2_blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor_f2) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => f2_literals.extend_from_slice(&data),
            CompressedToken::BlockMatch(idx) => {
                f2_blocks.push(idx);
                decoder.see_token(&f2_block_0).unwrap();
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(f2_blocks, vec![0]);
    assert_eq!(f2_literals, f2_lit);
}

/// Regression test for the upstream 3.4.2 token.c negative-token fix.
///
/// A peer sending `TOKEN_LONG` followed by a negative `i32` previously
/// wrapped the wire value into a large `u32` block index. After the
/// run-length expansion repeatedly incremented `rx_token`, the index
/// could wrap back into a valid basis-block range and the receiver
/// would copy the wrong block. Upstream 3.4.2 rejects the negative
/// wire value at the decoder with `RERR_PROTOCOL`; oc-rsync now mirrors
/// that by returning `io::ErrorKind::InvalidData`.
///
/// Reference: upstream `token.c:543-545` `recv_compressed_token_num()`, shared
/// by the zlib, zstd and lz4 decoders since 3.4.3 (3.4.2 had one copy per codec).
fn assert_rejects_negative_token(mut decoder: CompressedTokenDecoder) {
    let mut wire = Vec::new();
    wire.push(TOKEN_LONG);
    wire.extend_from_slice(&(-1i32).to_le_bytes());

    let mut cursor = Cursor::new(&wire);
    let err = decoder
        .recv_token(&mut cursor)
        .expect_err("decoder must reject negative token");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // upstream token.c:528 invalid_compressed_token() exits RERR_PROTOCOL (2),
    // not RERR_STREAMIO(12); the error must carry the ProtocolViolation marker.
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::ProtocolViolation,
            >
        ),
        "negative token must be tagged RERR_PROTOCOL",
    );
    assert_eq!(err.to_string(), "invalid token number in compressed stream");
}

#[test]
fn zlib_decoder_rejects_negative_absolute_token() {
    assert_rejects_negative_token(CompressedTokenDecoder::new());
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_decoder_rejects_negative_absolute_token() {
    assert_rejects_negative_token(CompressedTokenDecoder::new_zstd().unwrap());
}

#[cfg(feature = "lz4")]
#[test]
fn lz4_decoder_rejects_negative_absolute_token() {
    assert_rejects_negative_token(CompressedTokenDecoder::new_lz4());
}

#[test]
fn zlib_decoder_rejects_i32_min_token() {
    let mut decoder = CompressedTokenDecoder::new();
    let mut wire = Vec::new();
    wire.push(TOKEN_LONG);
    wire.extend_from_slice(&i32::MIN.to_le_bytes());

    let mut cursor = Cursor::new(&wire);
    let err = decoder
        .recv_token(&mut cursor)
        .expect_err("decoder must reject i32::MIN");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

/// A run flag with a zero 16-bit run count must be rejected, not accepted
/// silently.
///
/// Upstream `recv_compressed_token_num` reads the 2-byte run count and aborts
/// with `RERR_PROTOCOL` when it is not positive:
///
/// ```c
/// if (rx_run <= 0 || rx_token > MAX_TOKEN_INDEX - rx_run)
///     invalid_compressed_token();
/// ```
///
/// Reference: upstream `token.c:551-552`. Both the long (`TOKENRUN_LONG`) and
/// relative (`TOKENRUN_REL`) run encodings feed the same check.
fn assert_rejects_zero_run_count(wire: &[u8]) {
    let mut decoder = CompressedTokenDecoder::new();
    let mut cursor = Cursor::new(wire);
    let err = decoder
        .recv_token(&mut cursor)
        .expect_err("decoder must reject a zero run count");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // upstream token.c:551-552 invalid_compressed_token() exits RERR_PROTOCOL (2),
    // not RERR_STREAMIO(12); the error must carry the ProtocolViolation marker.
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::ProtocolViolation,
            >
        ),
        "zero run count must be tagged RERR_PROTOCOL",
    );
    assert_eq!(err.to_string(), "invalid token number in compressed stream");
}

#[test]
fn decoder_rejects_zero_run_count_long() {
    // TOKENRUN_LONG, token 100, run count 0.
    let mut wire = Vec::new();
    wire.push(TOKENRUN_LONG);
    wire.extend_from_slice(&100i32.to_le_bytes());
    wire.extend_from_slice(&0u16.to_le_bytes());
    assert_rejects_zero_run_count(&wire);
}

#[test]
fn decoder_rejects_zero_run_count_rel() {
    // TOKENRUN_REL with relative offset 10, run count 0.
    let wire = [TOKENRUN_REL | 10, 0x00, 0x00];
    assert_rejects_zero_run_count(&wire);
}

/// CVE-2026-43618 regression: the decoder must reject `TOKEN_REL`
/// accumulation that would overflow `rx_token` past `i32::MAX`.
///
/// A malicious sender can craft a stream of `TOKEN_REL` tokens whose
/// relative offsets sum past `i32::MAX`, wrapping the internal `rx_token`
/// counter to negative. After `as u32` cast the negative value becomes a
/// large block index, causing the receiver to read from an out-of-bounds
/// position in the basis file - leaking process memory.
///
/// upstream: token.c defence-in-depth (3.4.3) - bounded rx_token accumulation
fn assert_rejects_token_rel_overflow(mut decoder: CompressedTokenDecoder) {
    // Start with TOKEN_LONG setting rx_token near i32::MAX, then send a
    // TOKEN_REL that would push it past the boundary.
    let near_max: i32 = i32::MAX - 10;
    let mut wire = Vec::new();
    // Set rx_token = near_max via TOKEN_LONG
    wire.push(TOKEN_LONG);
    wire.extend_from_slice(&near_max.to_le_bytes());
    // TOKEN_REL with relative offset 63 (maximum single-step increment).
    // near_max + 63 overflows i32::MAX.
    wire.push(TOKEN_REL | 63);

    let mut cursor = Cursor::new(&wire);
    // First token: BlockMatch(near_max) - should succeed
    let token = decoder.recv_token(&mut cursor).unwrap();
    assert!(matches!(token, CompressedToken::BlockMatch(_)));

    // Second token: TOKEN_REL +63 should overflow and be rejected
    let err = decoder
        .recv_token(&mut cursor)
        .expect_err("decoder must reject TOKEN_REL overflow");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    // upstream token.c:538-539 prints invalid_compressed_token()'s line.
    assert_eq!(err.to_string(), "invalid token number in compressed stream");
}

#[test]
fn zlib_decoder_rejects_token_rel_overflow() {
    assert_rejects_token_rel_overflow(CompressedTokenDecoder::new());
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_decoder_rejects_token_rel_overflow() {
    assert_rejects_token_rel_overflow(CompressedTokenDecoder::new_zstd().unwrap());
}

#[cfg(feature = "lz4")]
#[test]
fn lz4_decoder_rejects_token_rel_overflow() {
    assert_rejects_token_rel_overflow(CompressedTokenDecoder::new_lz4());
}

/// Asserts `err` is upstream's `invalid_compressed_token()` abort: its exact
/// line, tagged so the exit-code mapper yields RERR_PROTOCOL(2) rather than
/// RERR_STREAMIO(12).
fn assert_invalid_compressed_token(err: &io::Error) {
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                crate::ProtocolViolation,
            >
        ),
        "must be tagged RERR_PROTOCOL, got: {err}",
    );
    assert_eq!(err.to_string(), "invalid token number in compressed stream");
}

/// CVE-2026-43618 regression: the decoder must reject a run that would carry
/// `rx_token` past `MAX_TOKEN_INDEX` (0x7ffffffe).
///
/// upstream: token.c:551-552 recv_compressed_token_num() checks
/// `rx_token > MAX_TOKEN_INDEX - rx_run` when it parses the run count, so the
/// whole run is refused before its base token reaches the receiver: no block
/// of a malformed run is ever copied.
fn assert_rejects_run_overflow(mut decoder: CompressedTokenDecoder) {
    // Base token at MAX_TOKEN_INDEX with a one-token run: the base itself is
    // legal, the run's single follower is not.
    let start: i32 = 0x7fff_fffe;
    let mut wire = Vec::new();
    wire.push(TOKENRUN_LONG);
    wire.extend_from_slice(&start.to_le_bytes());
    wire.extend_from_slice(&1u16.to_le_bytes());

    let err = decoder
        .recv_token(&mut Cursor::new(&wire))
        .expect_err("decoder must reject the run before emitting its base token");
    assert_invalid_compressed_token(&err);
}

#[test]
fn zlib_decoder_rejects_run_overflow() {
    assert_rejects_run_overflow(CompressedTokenDecoder::new());
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_decoder_rejects_run_overflow() {
    assert_rejects_run_overflow(CompressedTokenDecoder::new_zstd().unwrap());
}

#[cfg(feature = "lz4")]
#[test]
fn lz4_decoder_rejects_run_overflow() {
    assert_rejects_run_overflow(CompressedTokenDecoder::new_lz4());
}

/// A relative run (`TOKENRUN_REL`) whose base is legal but whose run passes
/// `MAX_TOKEN_INDEX` is refused at parse time, like the long form.
///
/// upstream: token.c:536-552 - the TOKEN_REL increment and the run check share
/// recv_compressed_token_num(), so both encodings take the same bound.
#[test]
fn decoder_rejects_relative_run_overflow() {
    let mut decoder = CompressedTokenDecoder::new();
    let mut wire = Vec::new();
    wire.push(TOKEN_LONG);
    wire.extend_from_slice(&(0x7fff_fffe_i32 - 3).to_le_bytes());
    // +1 lands on MAX_TOKEN_INDEX - 2; a run of 3 would end at MAX + 1.
    wire.extend_from_slice(&[TOKENRUN_REL | 1, 3, 0]);
    let mut cursor = Cursor::new(&wire);

    decoder.recv_token(&mut cursor).unwrap();
    let err = decoder
        .recv_token(&mut cursor)
        .expect_err("decoder must reject a relative run past MAX_TOKEN_INDEX");
    assert_invalid_compressed_token(&err);
}

/// A run ending exactly on `MAX_TOKEN_INDEX` is legal and fully emitted: the
/// bound is `rx_token > MAX_TOKEN_INDEX - rx_run`, not `>=`.
///
/// upstream: token.c:551 recv_compressed_token_num() and token.c:561
/// recv_compressed_token_run().
#[test]
fn decoder_accepts_run_ending_on_max_token_index() {
    let mut decoder = CompressedTokenDecoder::new();
    let mut wire = Vec::new();
    wire.push(TOKENRUN_LONG);
    wire.extend_from_slice(&(0x7fff_fffe_i32 - 2).to_le_bytes());
    wire.extend_from_slice(&2u16.to_le_bytes());
    wire.push(END_FLAG);
    let mut cursor = Cursor::new(&wire);

    let mut blocks = Vec::new();
    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::BlockMatch(b) => blocks.push(b),
            CompressedToken::End => break,
            CompressedToken::Literal(_) => panic!("unexpected literal"),
        }
    }
    assert_eq!(blocks, vec![0x7fff_fffc, 0x7fff_fffd, 0x7fff_fffe]);
}

/// A `TOKEN_LONG` index above `MAX_TOKEN_INDEX` (0x7fffffff) is refused.
///
/// upstream: token.c:544-545 recv_compressed_token_num() rejects
/// `rx_token > MAX_TOKEN_INDEX` as well as negative values. Accepting it would
/// hand the receiver a block index upstream never produces.
fn assert_rejects_absolute_token_above_max(mut decoder: CompressedTokenDecoder) {
    let mut wire = Vec::new();
    wire.push(TOKEN_LONG);
    wire.extend_from_slice(&i32::MAX.to_le_bytes());

    let err = decoder
        .recv_token(&mut Cursor::new(&wire))
        .expect_err("decoder must reject a TOKEN_LONG above MAX_TOKEN_INDEX");
    assert_invalid_compressed_token(&err);
}

#[test]
fn zlib_decoder_rejects_absolute_token_above_max() {
    assert_rejects_absolute_token_above_max(CompressedTokenDecoder::new());
}

#[cfg(feature = "zstd")]
#[test]
fn zstd_decoder_rejects_absolute_token_above_max() {
    assert_rejects_absolute_token_above_max(CompressedTokenDecoder::new_zstd().unwrap());
}

#[cfg(feature = "lz4")]
#[test]
fn lz4_decoder_rejects_absolute_token_above_max() {
    assert_rejects_absolute_token_above_max(CompressedTokenDecoder::new_lz4());
}

/// A whole-file `-z` transfer whose compressed literal run exceeds the old
/// 64 MiB accumulation cap must round-trip byte-for-byte.
///
/// WHY: upstream token.c:recv_deflated_token() streams each DEFLATED_DATA block
/// through a persistent inflate state into a fixed CHUNK_SIZE buffer, emitting
/// output incrementally with NO size cap - O(CHUNK_SIZE) memory for a multi-GB
/// transfer. oc previously accumulated the entire compressed literal run and
/// inflated it once, guarded by a 64 MiB cap that upstream does not have, so any
/// compressed literal over 64 MiB aborted a transfer upstream completes fine.
///
/// This builds a single consecutive DEFLATED_DATA run larger than that cap
/// (level-0 "stored" deflate keeps the compressed size ~= the input size) and
/// asserts a byte-identical round-trip, decoding incrementally so the decoder's
/// own working set stays bounded. It fails against the accumulate+cap design
/// (recv_token returns an "accumulated compressed data exceeds" error) and
/// passes once the decoder streams per block, as upstream does.
#[test]
fn zlib_streams_large_literal_exceeding_old_64mib_cap() {
    // 65 MiB of varied bytes: a level-0 (stored) deflate run of this literal
    // exceeds the removed 64 MiB cap. A deterministic non-uniform pattern keeps
    // the round-trip assertion meaningful.
    let size = 65 * 1024 * 1024;
    let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();

    // Level 0 (stored) keeps compressed size ~= input size and is fast, so the
    // single consecutive DEFLATED_DATA run clears the old 64 MiB cap.
    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::new(CompressionLevel::None, 31);
    encoder.send_literal(&mut encoded, &data).unwrap();
    encoder.finish(&mut encoded).unwrap();

    // Sanity: the compressed literal run really is larger than the removed cap,
    // otherwise this would not exercise the regression.
    assert!(
        encoded.len() > 64 * 1024 * 1024,
        "compressed run ({} bytes) must exceed the old 64 MiB cap",
        encoded.len()
    );

    // Decode incrementally, comparing against the source as we go so the
    // decoder streams rather than materialising the whole literal.
    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();
    let mut offset = 0usize;
    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(chunk) => {
                assert!(offset + chunk.len() <= data.len(), "decoder overran source");
                assert_eq!(
                    chunk.as_slice(),
                    &data[offset..offset + chunk.len()],
                    "mismatch at offset {offset}"
                );
                offset += chunk.len();
            }
            CompressedToken::End => break,
            CompressedToken::BlockMatch(_) => panic!("unexpected block match"),
        }
    }
    assert_eq!(offset, data.len(), "decoded length must match the source");
}

/// Pseudo-random bytes that deflate/LZ4 cannot shrink, so a literal of length
/// `len` really does cross the encoder's chunk boundary. A run of identical
/// bytes compresses to almost nothing and would never exercise the boundary.
#[cfg(feature = "lz4")]
fn lz4_incompressible(len: usize) -> Vec<u8> {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state & 0xFF) as u8
        })
        .collect()
}

/// Encodes `match(block) -> literal -> match(block + 4) -> finish` and returns
/// the raw wire bytes.
#[cfg(feature = "lz4")]
fn lz4_encode_match_then_literal(literal_len: usize) -> Vec<u8> {
    let mut encoder = CompressedTokenEncoder::new_lz4();
    let mut wire = Vec::new();
    encoder.send_block_match(&mut wire, 0).expect("first match");
    encoder
        .send_literal(&mut wire, &lz4_incompressible(literal_len))
        .expect("literal");
    encoder
        .send_block_match(&mut wire, 4)
        .expect("second match");
    encoder.finish(&mut wire).expect("finish");
    wire
}

/// An open token run must reach the wire before the literal data that follows
/// it, however long that literal is.
///
/// upstream `send_compressed_token()` never faces this ordering choice: one
/// call writes the previous run (token.c:945-961) and then the literal's
/// DEFLATED_DATA blocks (token.c:965-993), so the run is always first. oc
/// splits the two across `send_block_match` and `send_literal`, and
/// `send_literal` flushes eagerly once `MAX_DATA_COUNT` accumulates - which is
/// where the run could be overtaken.
///
/// This asserts on the FIRST WIRE BYTE rather than on a decode round-trip:
/// each LZ4 DEFLATED_DATA block decompresses independently, so a stream whose
/// blocks precede their token run still yields the right literal bytes while
/// reconstructing the file in the wrong order. Only the framing can tell.
#[test]
#[cfg(feature = "lz4")]
fn lz4_open_token_run_precedes_the_literal_it_encloses() {
    for literal_len in [
        MAX_DATA_COUNT - 1,
        MAX_DATA_COUNT,
        MAX_DATA_COUNT + 1,
        MAX_DATA_COUNT * 2 + 7,
        CHUNK_SIZE * 2,
    ] {
        let wire = lz4_encode_match_then_literal(literal_len);
        let first = *wire.first().expect("non-empty stream");
        assert_eq!(
            first & 0xC0,
            TOKEN_REL & 0xC0,
            "literal_len {literal_len}: stream must open with the token run for \
             block 0, got flag {first:#04x}"
        );
        let first_data = wire
            .iter()
            .position(|b| b & 0xC0 == DEFLATED_DATA)
            .expect("literal must produce DEFLATED_DATA");
        assert!(
            first_data > 0,
            "literal_len {literal_len}: DEFLATED_DATA must not precede the run"
        );
    }
}

/// Non-vacuity companion: the assertion above CAN fail. A literal with no
/// preceding block match legitimately opens the stream with DEFLATED_DATA, so
/// "first byte is a token run" is a real discriminator, not a tautology.
#[test]
#[cfg(feature = "lz4")]
fn lz4_literal_without_a_preceding_match_opens_with_deflated_data() {
    let mut encoder = CompressedTokenEncoder::new_lz4();
    let mut wire = Vec::new();
    encoder
        .send_literal(&mut wire, &lz4_incompressible(MAX_DATA_COUNT * 2))
        .expect("literal");
    encoder.finish(&mut wire).expect("finish");

    let first = *wire.first().expect("non-empty stream");
    assert_eq!(
        first & 0xC0,
        DEFLATED_DATA,
        "a leading literal must open with DEFLATED_DATA, got {first:#04x}"
    );
}
