//! Strong checksum algorithm definitions for signature generation.

use std::fmt;

use checksums::strong::{
    Md4, Md5, Md5Seed, Sha1, StrongDigest, Xxh3, Xxh3_128, Xxh64, md4_digest_batch,
    md5_digest_batch,
};

/// Stack-allocated buffer for strong checksum digests, avoiding heap allocation
/// in the delta matching hot path.
///
/// Sized to hold the largest supported digest (SHA-1, 20 bytes). All other
/// algorithms produce 8 or 16 bytes, so this fits comfortably on the stack.
#[derive(Clone, Copy)]
pub struct DigestBuf {
    buf: [u8; Self::MAX_LEN],
    len: u8,
}

impl DigestBuf {
    /// Maximum digest length across all supported algorithms (SHA-1 = 20 bytes).
    pub const MAX_LEN: usize = 20;

    /// Returns the digest bytes as a slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }

    /// Returns the length of the digest in bytes.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Returns `true` if the digest buffer is empty.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies digest bytes from `src`, truncated to `len`.
    ///
    /// The actual stored length is `min(len, src.len(), MAX_LEN)`.
    #[inline]
    pub fn from_slice(src: &[u8], len: usize) -> Self {
        debug_assert!(len <= Self::MAX_LEN);
        let mut buf = [0u8; Self::MAX_LEN];
        let copy_len = len.min(src.len()).min(Self::MAX_LEN);
        buf[..copy_len].copy_from_slice(&src[..copy_len]);
        Self {
            buf,
            len: copy_len as u8,
        }
    }
}

impl fmt::Debug for DigestBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DigestBuf({:02x?})", self.as_slice())
    }
}

impl PartialEq for DigestBuf {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for DigestBuf {}

/// Strong checksum strategies supported by the signature generator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignatureAlgorithm {
    /// MD4 with no seed, used by upstream rsync for historical protocol
    /// versions when `checksum_seed` is zero.
    Md4,
    /// MD4 with rsync's checksum seed appended after the data, mirroring
    /// upstream `get_checksum2()` (`checksum.c:322`, MD4 branch at 376-412).
    ///
    /// Used by protocol versions below 30 when `checksum_seed != 0`. The
    /// seed value is encoded as four little-endian bytes appended to the
    /// hash input, exactly as `SIVAL(buf1, len, checksum_seed)` does.
    Md4Seeded {
        /// Checksum seed (`checksum_seed`) negotiated during protocol setup.
        seed: i32,
    },
    /// MD5, the protocol 30+ default when no checksum name is negotiated.
    ///
    /// Supports optional seeded hashing with configurable ordering for protocol
    /// compatibility. The `seed_config` determines whether the seed is hashed
    /// before or after the file data, controlled by the `CF_CHKSUM_SEED_FIX`
    /// compatibility flag (upstream: checksum.c:360 `proper_seed_order`).
    Md5 {
        /// Seed configuration for MD5 checksum calculation.
        seed_config: Md5Seed,
    },
    /// SHA-1, available when both peers advertise it, with no checksum seed.
    Sha1,
    /// SHA-1 with rsync's checksum seed hashed before the data.
    ///
    /// upstream: checksum.c:324-337 get_checksum2() - the OpenSSL arm, which
    /// is the only SHA-1 implementation, feeds the 4 little-endian seed bytes
    /// first when `checksum_seed != 0`. A zero seed hashes the data alone.
    Sha1Seeded {
        /// Checksum seed (`checksum_seed`) negotiated during protocol setup.
        seed: i32,
    },
    /// XXH64, available in newer protocol combinations with an explicit seed.
    Xxh64 {
        /// Seed applied to the XXH64 instance.
        seed: u64,
    },
    /// XXH3/64, negotiated alongside modern protocol extensions.
    Xxh3 {
        /// Seed applied to the XXH3/64 instance.
        seed: u64,
    },
    /// XXH3/128, used when both peers support the extended checksum.
    Xxh3_128 {
        /// Seed applied to the XXH3/128 instance.
        seed: u64,
    },
}

impl SignatureAlgorithm {
    /// Returns the full digest width produced by the algorithm in bytes.
    #[inline]
    #[must_use]
    pub const fn digest_len(self) -> usize {
        match self {
            Self::Md4 | Self::Md4Seeded { .. } | Self::Md5 { .. } => 16,
            Self::Sha1 | Self::Sha1Seeded { .. } => Sha1::DIGEST_LEN,
            Self::Xxh64 { .. } | Self::Xxh3 { .. } => 8,
            Self::Xxh3_128 { .. } => 16,
        }
    }

    /// Computes a strong digest truncated to `len` bytes, returning a
    /// stack-allocated [`DigestBuf`] to avoid heap allocation in the hot path.
    #[inline]
    pub fn compute_truncated(self, data: &[u8], len: usize) -> DigestBuf {
        let effective_len = len.min(self.digest_len()).min(DigestBuf::MAX_LEN);
        match self {
            Self::Md4 => DigestBuf::from_slice(Md4::digest(data).as_ref(), effective_len),
            Self::Md4Seeded { seed } => {
                DigestBuf::from_slice(Md4::digest_with_seed(seed, data).as_ref(), effective_len)
            }
            Self::Md5 { seed_config } => DigestBuf::from_slice(
                Md5::digest_with_seed(seed_config, data).as_ref(),
                effective_len,
            ),
            Self::Sha1 => DigestBuf::from_slice(Sha1::digest(data).as_ref(), effective_len),
            Self::Sha1Seeded { seed } => {
                let mut h = Sha1::new();
                // upstream: checksum.c:331-334 - the seed precedes the data
                if seed != 0 {
                    h.update(&seed.to_le_bytes());
                }
                h.update(data);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Xxh64 { seed } => {
                DigestBuf::from_slice(Xxh64::digest(seed, data).as_ref(), effective_len)
            }
            Self::Xxh3 { seed } => {
                DigestBuf::from_slice(Xxh3::digest(seed, data).as_ref(), effective_len)
            }
            Self::Xxh3_128 { seed } => {
                DigestBuf::from_slice(Xxh3_128::digest(seed, data).as_ref(), effective_len)
            }
        }
    }

    /// Computes strong digests for a batch of data slices, each truncated to `len` bytes.
    ///
    /// For MD4 and unseeded MD5, this uses SIMD-accelerated batch hashing (AVX2/AVX-512/NEON)
    /// to process multiple blocks in parallel. Other algorithms fall back to sequential
    /// per-element computation.
    ///
    /// Returns a `Vec` of [`DigestBuf`] in the same order as the input slices.
    pub fn compute_truncated_batch(self, blocks: &[&[u8]], len: usize) -> Vec<DigestBuf> {
        let effective_len = len.min(self.digest_len()).min(DigestBuf::MAX_LEN);

        match self {
            Self::Md4 => {
                let digests = md4_digest_batch(blocks);
                digests
                    .into_iter()
                    .map(|d| DigestBuf::from_slice(d.as_ref(), effective_len))
                    .collect()
            }
            Self::Md5 {
                seed_config:
                    Md5Seed {
                        value: None,
                        proper_order: _,
                    },
            } => {
                let digests = md5_digest_batch(blocks);
                digests
                    .into_iter()
                    .map(|d| DigestBuf::from_slice(d.as_ref(), effective_len))
                    .collect()
            }
            _ => {
                // Seeded MD4 cannot use the SIMD batch path because the per-block
                // input includes a 4-byte LE seed suffix appended after the data.
                // upstream: checksum.c:393-396 get_checksum2().
                blocks
                    .iter()
                    .map(|data| self.compute_truncated(data, len))
                    .collect()
            }
        }
    }

    /// Computes a strong digest over two non-contiguous slices, truncated to `len` bytes.
    ///
    /// Uses the streaming `update()` + `finalize()` API to hash both slices
    /// without copying them into a contiguous buffer first. This avoids O(n)
    /// rotation when computing strong checksums over a wrapped ring buffer.
    #[inline]
    pub fn compute_truncated_slices(self, a: &[u8], b: &[u8], len: usize) -> DigestBuf {
        if b.is_empty() {
            return self.compute_truncated(a, len);
        }
        let effective_len = len.min(self.digest_len()).min(DigestBuf::MAX_LEN);
        match self {
            Self::Md4 => {
                let mut h = Md4::new();
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Md4Seeded { seed } => {
                let mut h = Md4::new();
                h.update(a);
                h.update(b);
                // upstream: checksum.c:393-396 - append seed as 4 LE bytes
                if seed != 0 {
                    h.update(&seed.to_le_bytes());
                }
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Md5 { seed_config } => {
                let mut h = Md5::with_seed(seed_config);
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Sha1 => {
                let mut h = Sha1::new();
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Sha1Seeded { seed } => {
                let mut h = Sha1::new();
                if seed != 0 {
                    h.update(&seed.to_le_bytes());
                }
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Xxh64 { seed } => {
                let mut h = Xxh64::with_seed(seed);
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Xxh3 { seed } => {
                let mut h = Xxh3::with_seed(seed);
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
            Self::Xxh3_128 { seed } => {
                let mut h = Xxh3_128::with_seed(seed);
                h.update(a);
                h.update(b);
                DigestBuf::from_slice(h.finalize().as_ref(), effective_len)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md4_digest_len() {
        assert_eq!(SignatureAlgorithm::Md4.digest_len(), 16);
    }

    #[test]
    fn md5_digest_len() {
        let algo = SignatureAlgorithm::Md5 {
            seed_config: Md5Seed::none(),
        };
        assert_eq!(algo.digest_len(), 16);
    }

    #[test]
    fn sha1_digest_len() {
        assert_eq!(SignatureAlgorithm::Sha1.digest_len(), 20);
    }

    #[test]
    fn xxh64_digest_len() {
        let algo = SignatureAlgorithm::Xxh64 { seed: 0 };
        assert_eq!(algo.digest_len(), 8);
    }

    #[test]
    fn xxh3_digest_len() {
        let algo = SignatureAlgorithm::Xxh3 { seed: 0 };
        assert_eq!(algo.digest_len(), 8);
    }

    #[test]
    fn xxh3_128_digest_len() {
        let algo = SignatureAlgorithm::Xxh3_128 { seed: 0 };
        assert_eq!(algo.digest_len(), 16);
    }

    #[test]
    fn compute_truncated_shorter_than_full() {
        let algo = SignatureAlgorithm::Md4;
        let data = b"test data";
        let truncated = algo.compute_truncated(data, 8);
        assert_eq!(truncated.len(), 8);
    }

    #[test]
    fn compute_truncated_at_full_length() {
        let algo = SignatureAlgorithm::Md4;
        let data = b"test data";
        let truncated = algo.compute_truncated(data, 16);
        assert_eq!(truncated.len(), 16);
    }

    #[test]
    fn compute_truncated_longer_than_full() {
        let algo = SignatureAlgorithm::Xxh64 { seed: 42 };
        let data = b"test data";
        let truncated = algo.compute_truncated(data, 16);
        assert_eq!(truncated.len(), 8);
    }

    #[test]
    fn algorithm_clone() {
        let algo = SignatureAlgorithm::Md4;
        let cloned = algo;
        assert_eq!(algo, cloned);
    }

    #[test]
    fn algorithm_debug() {
        let algo = SignatureAlgorithm::Md4;
        let debug = format!("{algo:?}");
        assert!(debug.contains("Md4"));
    }

    #[test]
    fn algorithm_eq() {
        let algo1 = SignatureAlgorithm::Xxh64 { seed: 42 };
        let algo2 = SignatureAlgorithm::Xxh64 { seed: 42 };
        let algo3 = SignatureAlgorithm::Xxh64 { seed: 0 };
        assert_eq!(algo1, algo2);
        assert_ne!(algo1, algo3);
    }

    /// Verifies that `compute_truncated_slices` produces identical output to
    /// `compute_truncated` for all supported algorithms.
    #[test]
    fn compute_truncated_slices_matches_contiguous() {
        let data = b"hello world, this is test data for slices";
        let split_at = 13;
        let (a, b) = data.split_at(split_at);

        let algorithms: Vec<SignatureAlgorithm> = vec![
            SignatureAlgorithm::Md4,
            SignatureAlgorithm::Md5 {
                seed_config: Md5Seed::none(),
            },
            SignatureAlgorithm::Sha1,
            SignatureAlgorithm::Xxh64 { seed: 42 },
            SignatureAlgorithm::Xxh3 { seed: 99 },
            SignatureAlgorithm::Xxh3_128 { seed: 7 },
        ];

        for algo in algorithms {
            let contiguous = algo.compute_truncated(data, algo.digest_len());
            let split = algo.compute_truncated_slices(a, b, algo.digest_len());
            assert_eq!(
                contiguous.as_slice(),
                split.as_slice(),
                "mismatch for {algo:?}"
            );
        }
    }

    /// A non-zero seed is hashed as 4 little-endian bytes BEFORE the block,
    /// or an rsync 3.5.2 peer matches no block under `--checksum-choice=sha1`.
    /// Expected digests are SHA-1 of the bytes upstream feeds the digest.
    ///
    /// upstream: `checksum.c:324-337` get_checksum2() OpenSSL arm.
    #[test]
    fn sha1_seeded_prepends_le_seed_like_upstream() {
        use std::fmt::Write as _;
        let data: &[u8] = b"rsync block";
        let cases: [(i32, &str); 3] = [
            // sha1(78 56 34 12 || data)
            (0x1234_5678, "d7c6e33d84be9c7e7aefcd4503b3fc4b67ce0a56"),
            // sha1(fe ff ff ff || data): a negative seed keeps its bit pattern
            (-2, "215205cbf55b64cdbc4d18a5451c56d4e8eed549"),
            // sha1(data): `if (checksum_seed)` skips a zero seed
            (0, "fb3eb00477c8dd3693f46683a283bf98604f297e"),
        ];
        for (seed, hex) in cases {
            let algo = SignatureAlgorithm::Sha1Seeded { seed };
            let whole = algo.compute_truncated(data, 20);
            let got: String = whole.as_slice().iter().fold(String::new(), |mut out, b| {
                let _ = write!(out, "{b:02x}");
                out
            });
            assert_eq!(got, hex, "seed {seed:#x}");
            let (head, tail) = data.split_at(4);
            assert_eq!(algo.compute_truncated_slices(head, tail, 20), whole);
            assert_eq!(algo.compute_truncated_batch(&[data], 20)[0], whole);
            assert_eq!(
                algo.compute_truncated(data, 2).as_slice(),
                &whole.as_slice()[..2]
            );
        }
    }

    /// Verifies seeded MD4 matches upstream's "append 4 LE seed bytes after
    /// data" semantics for both the contiguous and split-slice paths.
    ///
    /// upstream: `checksum.c:376-412` get_checksum2() MD4 branch.
    #[test]
    fn md4_seeded_signature_matches_upstream_format() {
        let data: &[u8] = b"two-block payload that splits across slices";
        let seed: i32 = 0x0BADF00Du32 as i32;

        // Reference: append seed bytes manually, then plain MD4.
        let mut reference_buf = data.to_vec();
        reference_buf.extend_from_slice(&seed.to_le_bytes());
        let reference = SignatureAlgorithm::Md4.compute_truncated(&reference_buf, 16);

        let seeded = SignatureAlgorithm::Md4Seeded { seed }.compute_truncated(data, 16);
        assert_eq!(seeded.as_slice(), reference.as_slice());

        let (head, tail) = data.split_at(11);
        let seeded_split =
            SignatureAlgorithm::Md4Seeded { seed }.compute_truncated_slices(head, tail, 16);
        assert_eq!(seeded_split.as_slice(), reference.as_slice());

        let blocks: Vec<&[u8]> = vec![data, b"second block"];
        let batch = SignatureAlgorithm::Md4Seeded { seed }.compute_truncated_batch(&blocks, 16);
        let per_elem: Vec<DigestBuf> = blocks
            .iter()
            .map(|d| SignatureAlgorithm::Md4Seeded { seed }.compute_truncated(d, 16))
            .collect();
        for (b, s) in batch.iter().zip(per_elem.iter()) {
            assert_eq!(b.as_slice(), s.as_slice());
        }

        // Zero seed must agree with unseeded MD4 (upstream: `if (checksum_seed)`).
        let zero_seed_unseeded =
            SignatureAlgorithm::Md4Seeded { seed: 0 }.compute_truncated(data, 16);
        let unseeded = SignatureAlgorithm::Md4.compute_truncated(data, 16);
        assert_eq!(zero_seed_unseeded.as_slice(), unseeded.as_slice());

        // Non-zero seed must produce a different digest from unseeded MD4.
        assert_ne!(seeded.as_slice(), unseeded.as_slice());
    }

    /// Verifies that `compute_truncated_slices` with an empty second slice
    /// delegates to `compute_truncated`.
    #[test]
    fn compute_truncated_slices_empty_second_slice() {
        let data = b"single slice data";
        let algo = SignatureAlgorithm::Md4;
        let contiguous = algo.compute_truncated(data, 16);
        let split = algo.compute_truncated_slices(data, &[], 16);
        assert_eq!(contiguous.as_slice(), split.as_slice());
    }

    /// Verifies truncation works correctly with the two-slice variant.
    #[test]
    fn compute_truncated_slices_respects_truncation() {
        let data = b"truncation test data here";
        let (a, b) = data.split_at(10);
        let algo = SignatureAlgorithm::Md4;

        let full = algo.compute_truncated_slices(a, b, 16);
        let truncated = algo.compute_truncated_slices(a, b, 8);
        assert_eq!(truncated.len(), 8);
        assert_eq!(truncated.as_slice(), &full.as_slice()[..8]);
    }

    /// Verifies batch computation matches per-element computation for all algorithms.
    #[test]
    fn compute_truncated_batch_matches_sequential() {
        let inputs: Vec<Vec<u8>> = (0..20)
            .map(|i| {
                (0..100 + i * 7)
                    .map(|j| ((j * 17 + i * 31) % 256) as u8)
                    .collect()
            })
            .collect();

        let algorithms: Vec<SignatureAlgorithm> = vec![
            SignatureAlgorithm::Md4,
            SignatureAlgorithm::Md5 {
                seed_config: Md5Seed::none(),
            },
            SignatureAlgorithm::Md5 {
                seed_config: Md5Seed::proper(42),
            },
            SignatureAlgorithm::Sha1,
            SignatureAlgorithm::Xxh64 { seed: 0 },
            SignatureAlgorithm::Xxh3 { seed: 99 },
            SignatureAlgorithm::Xxh3_128 { seed: 7 },
        ];

        for algo in algorithms {
            let len = algo.digest_len();
            let refs: Vec<&[u8]> = inputs.iter().map(std::vec::Vec::as_slice).collect();
            let batch = algo.compute_truncated_batch(&refs, len);
            let sequential: Vec<DigestBuf> = inputs
                .iter()
                .map(|v| algo.compute_truncated(v, len))
                .collect();

            assert_eq!(
                batch.len(),
                sequential.len(),
                "length mismatch for {algo:?}"
            );
            for (i, (b, s)) in batch.iter().zip(sequential.iter()).enumerate() {
                assert_eq!(
                    b.as_slice(),
                    s.as_slice(),
                    "digest mismatch at index {i} for {algo:?}"
                );
            }
        }
    }

    /// Verifies batch computation with a single element matches per-element.
    #[test]
    fn compute_truncated_batch_single_element() {
        let data = b"single block data for batch test";
        let algo = SignatureAlgorithm::Md4;

        let batch = algo.compute_truncated_batch(&[data.as_slice()], 16);
        let single = algo.compute_truncated(data, 16);

        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].as_slice(), single.as_slice());
    }

    /// Verifies batch computation with empty input returns empty.
    #[test]
    fn compute_truncated_batch_empty_input() {
        let algo = SignatureAlgorithm::Md4;
        let batch = algo.compute_truncated_batch(&[], 16);
        assert!(batch.is_empty());
    }

    /// Verifies batch truncation works correctly.
    #[test]
    fn compute_truncated_batch_respects_truncation() {
        let data: Vec<&[u8]> = vec![b"block1", b"block2", b"block3"];
        let algo = SignatureAlgorithm::Md4;

        let full = algo.compute_truncated_batch(&data, 16);
        let truncated = algo.compute_truncated_batch(&data, 8);

        assert_eq!(full.len(), truncated.len());
        for (f, t) in full.iter().zip(truncated.iter()) {
            assert_eq!(t.len(), 8);
            assert_eq!(t.as_slice(), &f.as_slice()[..8]);
        }
    }
}
