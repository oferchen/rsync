//! Class-level tests for the equal-weak-checksum chain bound
//! ([`MAX_CHAIN_LEN`], upstream `match.c`, CVE-2026-70453).
//!
//! The signature that populates a chain is peer-supplied, so a hostile peer
//! can hand the sender thousands of basis blocks sharing one weak checksum.
//! Without a bound, every source offset walks the whole chain and the scan
//! degrades to `O(source_len * chain_len)`.
//!
//! These tests are written over the whole class - chain length and the
//! candidate's position within the chain, swept across the boundary - rather
//! than over one hand-picked case, so a regression cannot slip through by
//! moving the cap or the counter.

use super::*;
use crate::{DeltaGenerator, DeltaToken, apply_delta};
use checksums::RollingDigest;
use protocol::ProtocolVersion;
use signature::{SignatureLayoutParams, calculate_signature_layout, generate_file_signature};
use std::num::{NonZeroU8, NonZeroU32};

/// Block length of the crafted basis. Must exceed [`SITE_STRIDE`] so both
/// halves of a site pair land inside the same block.
const BLOCK_LEN: usize = 2048;

/// Distance between the two bytes of a site pair.
///
/// The rolling sum weights byte `k` by `BLOCK_LEN - k`, so a `+d` at `i` and a
/// `-d` at `i + stride` shifts `s2` by `d * stride`. Choosing `d = 64` and
/// `stride = 1024` gives `65536`, which is zero modulo the 16-bit `s2`.
const SITE_STRIDE: usize = 1024;

/// Builds a `BLOCK_LEN`-byte block whose rolling checksum is exactly `(0, 0)`
/// - identical to an all-zero window - but whose content is not all-zero.
///
/// Each set bit of `variant` toggles one site pair: byte `site` becomes `+64`
/// and byte `site + SITE_STRIDE` becomes `-64` under the signed-byte
/// interpretation upstream uses (`checksum.c`, `schar *buf`). `s1` is
/// unchanged (`+64 - 64`) and `s2` shifts by a multiple of `2^16`, so every
/// variant collides on the weak checksum while differing in content, and
/// therefore in its strong checksum.
fn crafted_block(variant: u32) -> Vec<u8> {
    let mut block = vec![0u8; BLOCK_LEN];
    for bit in 0..12 {
        if variant & (1 << bit) != 0 {
            let site = bit * 64;
            block[site] = 0x40;
            block[site + SITE_STRIDE] = 0xC0;
        }
    }
    block
}

/// Concatenates `n_blocks` distinct crafted blocks into a hostile basis.
///
/// Variant 0 is skipped because it is the all-zero block, which would match an
/// all-zero probe window and mask the chain walk under test.
fn hostile_basis(n_blocks: u32) -> Vec<u8> {
    let mut basis = Vec::with_capacity(n_blocks as usize * BLOCK_LEN);
    for variant in 1..=n_blocks {
        basis.extend_from_slice(&crafted_block(variant));
    }
    basis
}

fn index_over(basis: &[u8], block_len: u32) -> DeltaSignatureIndex {
    index_with_csum_length(basis, block_len, 16)
}

/// Index whose strong sums are sized for `csum_length` the way the
/// generator sizes them (`SHORT_SUM_LENGTH` = 2 in the first pass).
fn index_with_csum_length(basis: &[u8], block_len: u32, csum_length: u8) -> DeltaSignatureIndex {
    let params = SignatureLayoutParams::new(
        basis.len() as u64,
        Some(NonZeroU32::new(block_len).expect("non-zero block length")),
        ProtocolVersion::NEWEST,
        NonZeroU8::new(csum_length).expect("non-zero checksum length"),
    );
    let layout = calculate_signature_layout(params).expect("layout");
    let signature =
        generate_file_signature(basis, layout, SignatureAlgorithm::Md4).expect("signature");
    DeltaSignatureIndex::from_signature(&signature, SignatureAlgorithm::Md4).expect("index")
}

fn block_bytes(basis: &[u8], position: usize) -> &[u8] {
    &basis[position * BLOCK_LEN..(position + 1) * BLOCK_LEN]
}

/// Probes the index with the exact content of basis block `position`.
fn probe(index: &DeltaSignatureIndex, basis: &[u8], position: usize) -> Option<usize> {
    let window = block_bytes(basis, position);
    index.find_match_bytes(RollingDigest::from_bytes(window), window)
}

/// The construction the rest of this module rests on: every crafted block
/// shares the all-zero window's rolling checksum, so they all land in one
/// chain, yet no two share a strong checksum.
#[test]
fn crafted_blocks_collide_on_the_weak_checksum_only() {
    let basis = hostile_basis(64);
    let index = index_over(&basis, BLOCK_LEN as u32);

    let zero_window = vec![0u8; BLOCK_LEN];
    let zero_digest = RollingDigest::from_bytes(&zero_window);

    for position in 0..64 {
        let block = index.block(position);
        assert_eq!(
            block.rolling(),
            zero_digest,
            "block {position} must collide with the all-zero window",
        );
    }
    for position in 1..64 {
        assert_ne!(
            index.block(0).strong(),
            index.block(position).strong(),
            "blocks 0 and {position} must differ on the strong checksum",
        );
    }
    // The whole chain really is one chain: every crafted block is reachable
    // from the same lookup key.
    assert_eq!(
        index.lookup_probe(zero_digest.sum1(), zero_digest.sum2()),
        64,
        "all crafted blocks must share one lookup chain",
    );
}

/// Zero-based position at which the chain walk reaches basis block `block`
/// in an `n_blocks`-entry chain.
///
/// upstream: match.c:98-110 `build_hash_table()` head-inserts, so the walk
/// visits the highest block index first.
fn chain_rank(n_blocks: u32, block: usize) -> u32 {
    n_blocks - 1 - block as u32
}

/// CLASS TEST over the candidate's position in the chain.
///
/// upstream `match.c` counts candidates that reach the strong-checksum compare
/// and abandons the offset once the count would exceed `MAX_CHAIN_LEN`. A
/// basis block is reachable exactly while its [`chain_rank`] is below the
/// bound.
#[test]
fn candidate_is_reachable_exactly_below_the_bound() {
    let n_blocks = MAX_CHAIN_LEN + 200;
    let basis = hostile_basis(n_blocks);
    let index = index_over(&basis, BLOCK_LEN as u32);

    let ranks = [
        0,
        1,
        2,
        MAX_CHAIN_LEN / 2,
        MAX_CHAIN_LEN - 2,
        MAX_CHAIN_LEN - 1,
        MAX_CHAIN_LEN,
        MAX_CHAIN_LEN + 1,
        n_blocks - 1,
    ];

    for rank in ranks {
        let position = (n_blocks - 1 - rank) as usize;
        assert_eq!(chain_rank(n_blocks, position), rank);
        let found = probe(&index, &basis, position);
        if rank < MAX_CHAIN_LEN {
            assert_eq!(
                found,
                Some(position),
                "block {position} at chain rank {rank} is within the bound \
                 and must still match",
            );
        } else {
            assert_eq!(
                found, None,
                "block {position} at chain rank {rank} is past the bound, so \
                 the walk must have stopped and reported a non-match",
            );
        }
    }
}

/// CLASS TEST over chain length. However long the chain grows, the walk stops
/// at the bound: the first candidate (the highest block index) always matches
/// and block 0, walked last, matches only while the chain is short enough to
/// reach it.
#[test]
fn bound_holds_across_chain_lengths() {
    for n_blocks in [
        1u32,
        2,
        16,
        MAX_CHAIN_LEN - 1,
        MAX_CHAIN_LEN,
        MAX_CHAIN_LEN + 1,
    ] {
        let basis = hostile_basis(n_blocks);
        let index = index_over(&basis, BLOCK_LEN as u32);

        let first = (n_blocks - 1) as usize;
        assert_eq!(
            probe(&index, &basis, first),
            Some(first),
            "the first candidate must match at chain length {n_blocks}",
        );

        let expected = (chain_rank(n_blocks, 0) < MAX_CHAIN_LEN).then_some(0);
        assert_eq!(
            probe(&index, &basis, 0),
            expected,
            "block 0 is the last candidate at chain length {n_blocks}",
        );
    }
}

/// Reaching the bound must never corrupt a transfer. An all-zero source over
/// the hostile basis matches nothing, so the delta is pure literal data - and
/// applying it must still reproduce the source byte for byte.
#[test]
fn skipped_data_is_sent_literally_not_corrupted() {
    let n_blocks = MAX_CHAIN_LEN + 200;
    let basis = hostile_basis(n_blocks);
    let index = index_over(&basis, BLOCK_LEN as u32);

    let source = vec![0u8; 8 * BLOCK_LEN];
    let script = DeltaGenerator::new()
        .generate(std::io::Cursor::new(source.clone()), &index)
        .expect("generate");

    assert!(
        script
            .tokens()
            .iter()
            .all(|token| matches!(token, DeltaToken::Literal(_))),
        "no crafted block matches an all-zero window, so the delta is literal",
    );

    let mut rebuilt = Vec::new();
    apply_delta(std::io::Cursor::new(&basis), &mut rebuilt, &index, &script).expect("apply");
    assert_eq!(
        rebuilt, source,
        "the delta must reproduce the source exactly"
    );
}

/// NEUTRALITY. On an honest basis the bound is inert: no chain comes close to
/// it, so the bound cannot change which blocks the matcher finds and cannot
/// perturb the emitted delta.
#[test]
fn bound_is_inert_on_a_realistic_basis() {
    const HONEST_BLOCK_LEN: u32 = 512;
    const HONEST_BLOCKS: usize = 10_000;

    let mut basis = vec![0u8; HONEST_BLOCKS * HONEST_BLOCK_LEN as usize];
    let mut state: u32 = 0x1234_5678;
    for byte in &mut basis {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = (state >> 24) as u8;
    }
    let index = index_over(&basis, HONEST_BLOCK_LEN);

    let longest = (0..index.block_count())
        .map(|position| {
            let rolling = index.block(position).rolling();
            index.lookup_probe(rolling.sum1(), rolling.sum2())
        })
        .max()
        .expect("at least one block");

    assert!(
        (longest as u32) < MAX_CHAIN_LEN,
        "longest honest chain was {longest}, which reaches the bound of \
         {MAX_CHAIN_LEN}; the bound would stop being observably neutral",
    );

    // End to end: an unmodified source over an honest basis must still resolve
    // to pure Copy tokens.
    let script = DeltaGenerator::new()
        .generate(std::io::Cursor::new(basis.clone()), &index)
        .expect("generate");
    assert!(
        script
            .tokens()
            .iter()
            .all(|token| matches!(token, DeltaToken::Copy { .. })),
        "an identical source must match every block",
    );
}

/// Literal bytes of the delta for `source` over `basis`, after checking that
/// the delta rebuilds the source.
fn literal_bytes_of(basis: &[u8], source: &[u8]) -> u64 {
    let index = index_over(basis, BLOCK_LEN as u32);
    let script = DeltaGenerator::new()
        .generate(std::io::Cursor::new(source), &index)
        .expect("generate");
    let mut rebuilt = Vec::new();
    apply_delta(std::io::Cursor::new(basis), &mut rebuilt, &index, &script).expect("apply");
    assert_eq!(rebuilt, source, "the delta must reproduce the source");
    script.literal_bytes()
}

/// CLASS TEST over chain length for the `want_i` hint at the start of a file.
///
/// upstream: match.c:178-180 starts `want_i` at 0, but `check_want_i`
/// (:336-349) is reached only after the capped walk confirmed a match. A
/// source that is exactly basis block 0 therefore matches only while block 0
/// sits below the bound; past it, upstream sends the window as literal data
/// even though the hint names the right block.
#[test]
fn want_i_hint_at_the_file_start_does_not_bypass_the_bound() {
    for n_blocks in [MAX_CHAIN_LEN - 1, MAX_CHAIN_LEN, MAX_CHAIN_LEN + 1] {
        let basis = hostile_basis(n_blocks);
        let source = block_bytes(&basis, 0).to_vec();
        let expected = if chain_rank(n_blocks, 0) < MAX_CHAIN_LEN {
            0
        } else {
            BLOCK_LEN as u64
        };
        assert_eq!(
            literal_bytes_of(&basis, &source),
            expected,
            "block 0 at chain rank {} of a {n_blocks}-block chain",
            chain_rank(n_blocks, 0),
        );
    }
}

/// CLASS TEST over chain length for the hint after a match.
///
/// upstream: match.c:349 sets `want_i = i + 1` after matching block `i`, and
/// the next offset runs the same capped walk. A unique leading block followed
/// by the first crafted block matches the second block only while that block
/// sits below the bound.
#[test]
fn want_i_hint_after_a_match_does_not_bypass_the_bound() {
    for n_crafted in [MAX_CHAIN_LEN, MAX_CHAIN_LEN + 1, MAX_CHAIN_LEN + 2] {
        let unique = vec![1u8; BLOCK_LEN];
        let mut basis = unique.clone();
        basis.extend_from_slice(&hostile_basis(n_crafted));
        let mut source = unique;
        source.extend_from_slice(block_bytes(&basis, 1));
        // Basis block 1 is the first crafted block, walked last of the chain.
        let rank = n_crafted - 1;
        let expected = if rank < MAX_CHAIN_LEN {
            0
        } else {
            BLOCK_LEN as u64
        };
        assert_eq!(
            literal_bytes_of(&basis, &source),
            expected,
            "the hinted block at chain rank {rank} of a {n_crafted}-block chain",
        );
    }
}

/// upstream: match.c:339-344 `check_want_i` takes the hint only when its strong
/// sum equals the window's. A hinted block that shares the weak sum but not
/// the content must lose to the chain's strong match, or the copy rebuilds
/// the wrong bytes.
#[test]
fn want_i_hint_with_a_weak_only_collision_is_not_taken() {
    let unique = vec![1u8; BLOCK_LEN];
    let mut basis = unique.clone();
    basis.extend_from_slice(&hostile_basis(2));
    // The hint after block 0 names block 1; the window is block 2's content.
    let mut source = unique;
    source.extend_from_slice(block_bytes(&basis, 2));
    assert_eq!(literal_bytes_of(&basis, &source), 0);
}

/// upstream: match.c:341 `sum == s->sums[want_i].sum1` - `check_want_i`
/// compares the weak sum as well as the first `s2length` bytes of the strong
/// sum. In the first pass `s2length` is short (2 bytes for a small file), so
/// a strong prefix alone does not prove equal content: a hinted block with
/// another weak sum and a colliding 2-byte strong prefix must lose to the
/// chain's match, or the copy rebuilds the hinted block's bytes.
#[test]
fn want_i_hint_with_a_short_strong_collision_is_not_taken() {
    const LEN: usize = 256;
    let unique = vec![1u8; LEN];
    let target: Vec<u8> = (0..LEN).map(|i| (i * 7 + 3) as u8).collect();
    let target_strong = SignatureAlgorithm::Md4.compute_truncated(&target, 2);
    let hint = (1u32..1 << 22)
        .map(|n| {
            let mut block = target.clone();
            block[..4].copy_from_slice(&n.to_le_bytes());
            block
        })
        .find(|block| {
            SignatureAlgorithm::Md4
                .compute_truncated(block, 2)
                .as_slice()
                == target_strong.as_slice()
        })
        .expect("a 2-byte strong prefix collision within 2^22 candidates");

    // Block 0 matches first, so the hint names block 1; the window is block 2.
    let basis = [unique.as_slice(), &hint, &target].concat();
    let index = index_with_csum_length(&basis, LEN as u32, 2);
    assert_eq!(index.strong_length(), 2, "first-pass s2length");
    assert_eq!(index.blocks[1].strong(), index.blocks[2].strong());
    assert_ne!(index.blocks[1].rolling(), index.blocks[2].rolling());

    let source = [unique.as_slice(), &target].concat();
    let script = DeltaGenerator::new()
        .generate(std::io::Cursor::new(&source), &index)
        .expect("generate");
    let mut rebuilt = Vec::new();
    apply_delta(std::io::Cursor::new(&basis), &mut rebuilt, &index, &script).expect("apply");
    assert_eq!(rebuilt, source, "the hinted block's bytes were copied");
    assert_eq!(script.literal_bytes(), 0);
}

/// Pins the cap to upstream's literal value. oc must not invent a different
/// limit: a smaller one starts sending literals where upstream sends a Copy,
/// a larger one leaves the DoS window open.
#[test]
fn bound_matches_upstream_max_chain_len() {
    assert_eq!(
        MAX_CHAIN_LEN, 1024,
        "upstream match.c defines MAX_CHAIN_LEN as 1024",
    );
}
