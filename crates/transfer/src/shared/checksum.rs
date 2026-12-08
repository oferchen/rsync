//! Checksum factory for creating signature algorithms from negotiated parameters.
//!
//! This module provides [`ChecksumFactory`] which centralizes the logic for
//! converting protocol-layer checksum algorithms to engine-layer signature
//! algorithms. It eliminates code duplication between generator and receiver.
//!
//! # Upstream Reference
//!
//! - `checksum.c:sum_init()` - Checksum algorithm initialization
//! - `checksum.c:get_checksum2()` - Seed handling for different algorithms
//!
//! # Example
//!
//! ```ignore
//! use core::server::shared::ChecksumFactory;
//! use protocol::{ChecksumAlgorithm, CompatibilityFlags, NegotiationResult};
//!
//! let factory = ChecksumFactory::from_negotiation(
//!     Some(&negotiation_result),
//!     protocol_version,
//!     checksum_seed,
//!     Some(&compat_flags),
//! );
//!
//! let signature_algorithm = factory.signature_algorithm();
//! let digest_len = factory.digest_length();
//! ```

use checksums::strong::Md5Seed;
use engine::signature::SignatureAlgorithm;
use protocol::{ChecksumAlgorithm, CompatibilityFlags, NegotiationResult, ProtocolVersion};

/// Factory for creating checksum-related types from negotiated parameters.
///
/// This factory encapsulates the logic for:
/// - Converting protocol-layer [`ChecksumAlgorithm`] to engine-layer [`SignatureAlgorithm`]
/// - Handling seed configuration (legacy vs proper order for MD5)
/// - Providing consistent digest lengths across the codebase
///
/// # MD5 Seed Ordering
///
/// For MD5, the `CHECKSUM_SEED_FIX` compatibility flag determines hash ordering:
/// - Flag set (protocol 30+): seed hashed before data (proper order)
/// - Flag not set (legacy): seed hashed after data
///
/// # XXHash Seed Handling
///
/// XXHash variants (XXH64, XXH3, XXH128) use the checksum seed directly as
/// their internal seed parameter.
#[derive(Debug, Clone, Copy)]
pub struct ChecksumFactory {
    /// The negotiated checksum algorithm.
    algorithm: ChecksumAlgorithm,
    /// The checksum seed value.
    seed: i32,
    /// Whether to use proper (protocol 30+) seed ordering for MD5.
    use_proper_seed_order: bool,
}

impl ChecksumFactory {
    /// Creates a new ChecksumFactory from negotiation results.
    ///
    /// # Arguments
    ///
    /// * `negotiated` - Optional negotiation result from protocol 30+ capability exchange
    /// * `protocol` - The negotiated protocol version
    /// * `seed` - The checksum seed (random value exchanged during setup)
    /// * `compat_flags` - Optional compatibility flags from protocol setup
    ///
    /// # Algorithm Selection
    ///
    /// - If `negotiated` is `Some`, uses the negotiated checksum algorithm
    /// - If `negotiated` is `None` and protocol >= 30, defaults to MD5
    /// - If `negotiated` is `None` and protocol < 30, defaults to MD4
    #[must_use]
    pub fn from_negotiation(
        negotiated: Option<&NegotiationResult>,
        protocol: ProtocolVersion,
        seed: i32,
        compat_flags: Option<&CompatibilityFlags>,
    ) -> Self {
        let algorithm = if let Some(neg) = negotiated {
            neg.checksum
        } else if protocol.uses_varint_encoding() {
            ChecksumAlgorithm::MD5
        } else {
            ChecksumAlgorithm::MD4
        };

        let use_proper_seed_order =
            compat_flags.is_some_and(|flags| flags.contains(CompatibilityFlags::CHECKSUM_SEED_FIX));

        Self {
            algorithm,
            seed,
            use_proper_seed_order,
        }
    }

    /// Creates a ChecksumFactory with explicit algorithm and seed configuration.
    ///
    /// This is useful for testing or when the algorithm is known directly.
    #[must_use]
    pub const fn new(algorithm: ChecksumAlgorithm, seed: i32, use_proper_seed_order: bool) -> Self {
        Self {
            algorithm,
            seed,
            use_proper_seed_order,
        }
    }

    /// Returns the checksum algorithm.
    #[must_use]
    pub const fn algorithm(&self) -> ChecksumAlgorithm {
        self.algorithm
    }

    /// Returns the checksum seed.
    #[must_use]
    pub const fn seed(&self) -> i32 {
        self.seed
    }

    /// Returns whether proper seed ordering is enabled for MD5.
    #[must_use]
    pub const fn uses_proper_seed_order(&self) -> bool {
        self.use_proper_seed_order
    }

    /// Converts the checksum algorithm to a signature algorithm for the engine layer.
    ///
    /// This method handles the conversion from protocol-layer checksum algorithms
    /// to engine-layer signature algorithms, including proper seed configuration.
    ///
    /// # Returns
    ///
    /// The appropriate [`SignatureAlgorithm`] for use with the delta engine.
    #[must_use]
    pub const fn signature_algorithm(&self) -> SignatureAlgorithm {
        let seed_u64 = self.seed as u64;

        match self.algorithm {
            // upstream: checksum.c:376-396 get_checksum2() - MD4 appends the 4-byte LE seed
            // after the data when `checksum_seed != 0`. A zero seed is the
            // "no seed" case and produces an unseeded digest.
            ChecksumAlgorithm::None => {
                if self.seed == 0 {
                    SignatureAlgorithm::Md4
                } else {
                    SignatureAlgorithm::Md4Seeded { seed: self.seed }
                }
            }
            ChecksumAlgorithm::MD4 => {
                if self.seed == 0 {
                    SignatureAlgorithm::Md4
                } else {
                    SignatureAlgorithm::Md4Seeded { seed: self.seed }
                }
            }
            ChecksumAlgorithm::MD5 => {
                let seed_config = if self.use_proper_seed_order {
                    Md5Seed::proper(self.seed)
                } else {
                    Md5Seed::legacy(self.seed)
                };
                SignatureAlgorithm::Md5 { seed_config }
            }
            // upstream: checksum.c:324-337 get_checksum2() - SHA-1 hashes the
            // 4-byte LE seed before the data when `checksum_seed != 0`.
            ChecksumAlgorithm::SHA1 => SignatureAlgorithm::Sha1Seeded { seed: self.seed },
            ChecksumAlgorithm::XXH64 => SignatureAlgorithm::Xxh64 { seed: seed_u64 },
            ChecksumAlgorithm::XXH3 => SignatureAlgorithm::Xxh3 { seed: seed_u64 },
            ChecksumAlgorithm::XXH128 => SignatureAlgorithm::Xxh3_128 { seed: seed_u64 },
        }
    }

    /// Returns the digest length for the checksum algorithm.
    ///
    /// This is the number of bytes in the final hash output.
    ///
    /// # Digest Lengths
    ///
    /// | Algorithm | Digest Length |
    /// |-----------|---------------|
    /// | MD4       | 16 bytes      |
    /// | MD5       | 16 bytes      |
    /// | SHA1      | 20 bytes      |
    /// | XXH64     | 8 bytes       |
    /// | XXH3      | 8 bytes       |
    /// | XXH128    | 16 bytes      |
    #[must_use]
    pub const fn digest_length(&self) -> usize {
        match self.algorithm {
            ChecksumAlgorithm::None | ChecksumAlgorithm::MD4 | ChecksumAlgorithm::MD5 => 16,
            ChecksumAlgorithm::SHA1 => 20,
            ChecksumAlgorithm::XXH64 | ChecksumAlgorithm::XXH3 => 8,
            ChecksumAlgorithm::XXH128 => 16,
        }
    }

    /// Returns a legacy MD5 seed configuration.
    ///
    /// This is a convenience method for creating the seed configuration
    /// used with legacy protocols (< 30) or when CHECKSUM_SEED_FIX is not set.
    #[must_use]
    pub const fn legacy_md5_seed(&self) -> Md5Seed {
        Md5Seed::legacy(self.seed)
    }

    /// Returns a proper MD5 seed configuration.
    ///
    /// This is a convenience method for creating the seed configuration
    /// used with protocol 30+ when CHECKSUM_SEED_FIX is set.
    #[must_use]
    pub const fn proper_md5_seed(&self) -> Md5Seed {
        Md5Seed::proper(self.seed)
    }

    /// Returns the MD5 seed configuration based on the factory's settings.
    #[must_use]
    pub const fn md5_seed(&self) -> Md5Seed {
        if self.use_proper_seed_order {
            Md5Seed::proper(self.seed)
        } else {
            Md5Seed::legacy(self.seed)
        }
    }
}

impl Default for ChecksumFactory {
    /// Creates a default factory with MD4 algorithm and zero seed.
    ///
    /// This is primarily useful for testing.
    fn default() -> Self {
        Self {
            algorithm: ChecksumAlgorithm::MD4,
            seed: 0,
            use_proper_seed_order: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protocol(version: u8) -> ProtocolVersion {
        ProtocolVersion::try_from(version).unwrap()
    }

    #[test]
    fn from_negotiation_with_negotiated_algorithm() {
        let negotiated = NegotiationResult {
            checksum: ChecksumAlgorithm::XXH3,
            compression: protocol::CompressionAlgorithm::Zlib,
        };
        let factory =
            ChecksumFactory::from_negotiation(Some(&negotiated), protocol(31), 12345, None);

        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::XXH3));
        assert_eq!(factory.seed(), 12345);
        assert!(!factory.uses_proper_seed_order());
    }

    #[test]
    fn from_negotiation_defaults_to_md5_for_protocol_30() {
        let factory = ChecksumFactory::from_negotiation(None, protocol(30), 42, None);

        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::MD5));
    }

    #[test]
    fn from_negotiation_defaults_to_md4_for_protocol_29() {
        let factory = ChecksumFactory::from_negotiation(None, protocol(29), 42, None);

        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::MD4));
    }

    #[test]
    fn from_negotiation_respects_checksum_seed_fix_flag() {
        let compat_flags = CompatibilityFlags::CHECKSUM_SEED_FIX;
        let factory =
            ChecksumFactory::from_negotiation(None, protocol(31), 100, Some(&compat_flags));

        assert!(factory.uses_proper_seed_order());
    }

    #[test]
    fn from_negotiation_without_checksum_seed_fix_flag() {
        let compat_flags = CompatibilityFlags::INC_RECURSE;
        let factory =
            ChecksumFactory::from_negotiation(None, protocol(31), 100, Some(&compat_flags));

        assert!(!factory.uses_proper_seed_order());
    }

    #[test]
    fn new_creates_factory_with_explicit_values() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::SHA1, 999, true);

        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::SHA1));
        assert_eq!(factory.seed(), 999);
        assert!(factory.uses_proper_seed_order());
    }

    #[test]
    fn default_creates_md4_with_zero_seed() {
        let factory = ChecksumFactory::default();

        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::MD4));
        assert_eq!(factory.seed(), 0);
        assert!(!factory.uses_proper_seed_order());
    }

    #[test]
    fn signature_algorithm_none_returns_md4() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::None, 0, false);
        assert!(matches!(
            factory.signature_algorithm(),
            SignatureAlgorithm::Md4
        ));
    }

    #[test]
    fn signature_algorithm_md4() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD4, 0, false);
        assert!(matches!(
            factory.signature_algorithm(),
            SignatureAlgorithm::Md4
        ));
    }

    #[test]
    fn signature_algorithm_md4_with_seed_returns_md4_seeded() {
        // upstream: checksum.c:376-396 - MD4 appends checksum_seed when != 0
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD4, 0x12345678, false);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Md4Seeded { seed } = sig {
            assert_eq!(seed, 0x12345678);
        } else {
            panic!("Expected Md4Seeded signature algorithm, got {sig:?}");
        }
    }

    #[test]
    fn signature_algorithm_md4_with_zero_seed_returns_unseeded_md4() {
        // upstream: checksum.c:394 - `if (checksum_seed)` skips append when 0
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD4, 0, false);
        assert!(matches!(
            factory.signature_algorithm(),
            SignatureAlgorithm::Md4
        ));
    }

    #[test]
    fn signature_algorithm_none_with_seed_returns_md4_seeded() {
        // ChecksumAlgorithm::None falls back to MD4 semantics; seed must
        // still be honoured to mirror upstream behaviour.
        let factory = ChecksumFactory::new(ChecksumAlgorithm::None, 42, false);
        let sig = factory.signature_algorithm();
        assert!(matches!(sig, SignatureAlgorithm::Md4Seeded { seed: 42 }));
    }

    #[test]
    fn signature_algorithm_md5_legacy_seed() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 12345, false);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Md5 { seed_config } = sig {
            assert!(!seed_config.proper_order);
        } else {
            panic!("Expected Md5 signature algorithm");
        }
    }

    #[test]
    fn signature_algorithm_md5_proper_seed() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 12345, true);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Md5 { seed_config } = sig {
            assert!(seed_config.proper_order);
        } else {
            panic!("Expected Md5 signature algorithm");
        }
    }

    #[test]
    fn signature_algorithm_sha1() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::SHA1, 0, false);
        assert!(matches!(
            factory.signature_algorithm(),
            SignatureAlgorithm::Sha1Seeded { seed: 0 }
        ));
    }

    /// The negotiated seed must reach the SHA-1 block sum; an unseeded sum
    /// matches no block against an rsync 3.5.2 peer, whose seed is non-zero
    /// unless `--checksum-seed=0` (upstream: checksum.c:331-334).
    #[test]
    fn signature_algorithm_sha1_carries_the_seed() {
        use std::fmt::Write as _;
        let factory = ChecksumFactory::new(ChecksumAlgorithm::SHA1, 0x1234_5678, true);
        let sig = factory.signature_algorithm();
        assert!(matches!(
            sig,
            SignatureAlgorithm::Sha1Seeded { seed: 0x1234_5678 }
        ));
        let got: String = sig
            .compute_truncated(b"rsync block", 20)
            .as_slice()
            .iter()
            .fold(String::new(), |mut out, b| {
                let _ = write!(out, "{b:02x}");
                out
            });
        assert_eq!(got, "d7c6e33d84be9c7e7aefcd4503b3fc4b67ce0a56");
    }

    #[test]
    fn signature_algorithm_xxh64_with_seed() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH64, 42, false);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Xxh64 { seed } = sig {
            assert_eq!(seed, 42);
        } else {
            panic!("Expected Xxh64 signature algorithm");
        }
    }

    #[test]
    fn signature_algorithm_xxh3_with_seed() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH3, 99, false);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Xxh3 { seed } = sig {
            assert_eq!(seed, 99);
        } else {
            panic!("Expected Xxh3 signature algorithm");
        }
    }

    #[test]
    fn signature_algorithm_xxh128_with_seed() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH128, 1000, false);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Xxh3_128 { seed } = sig {
            assert_eq!(seed, 1000);
        } else {
            panic!("Expected Xxh3_128 signature algorithm");
        }
    }

    #[test]
    fn digest_length_none() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::None, 0, false);
        assert_eq!(factory.digest_length(), 16);
    }

    #[test]
    fn digest_length_md4() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD4, 0, false);
        assert_eq!(factory.digest_length(), 16);
    }

    #[test]
    fn digest_length_md5() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 0, false);
        assert_eq!(factory.digest_length(), 16);
    }

    #[test]
    fn digest_length_sha1() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::SHA1, 0, false);
        assert_eq!(factory.digest_length(), 20);
    }

    #[test]
    fn digest_length_xxh64() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH64, 0, false);
        assert_eq!(factory.digest_length(), 8);
    }

    #[test]
    fn digest_length_xxh3() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH3, 0, false);
        assert_eq!(factory.digest_length(), 8);
    }

    #[test]
    fn digest_length_xxh128() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH128, 0, false);
        assert_eq!(factory.digest_length(), 16);
    }

    #[test]
    fn legacy_md5_seed_returns_legacy_config() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 555, false);
        let seed = factory.legacy_md5_seed();
        assert!(!seed.proper_order);
    }

    #[test]
    fn proper_md5_seed_returns_proper_config() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 555, false);
        let seed = factory.proper_md5_seed();
        assert!(seed.proper_order);
    }

    #[test]
    fn md5_seed_respects_factory_setting_legacy() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 777, false);
        let seed = factory.md5_seed();
        assert!(!seed.proper_order);
    }

    #[test]
    fn md5_seed_respects_factory_setting_proper() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::MD5, 777, true);
        let seed = factory.md5_seed();
        assert!(seed.proper_order);
    }

    #[test]
    fn factory_clone_preserves_values() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH3, 123, true);
        let cloned = factory;

        assert!(matches!(cloned.algorithm(), ChecksumAlgorithm::XXH3));
        assert_eq!(cloned.seed(), 123);
        assert!(cloned.uses_proper_seed_order());
    }

    #[test]
    fn all_algorithms_produce_valid_signature() {
        let algorithms = [
            ChecksumAlgorithm::None,
            ChecksumAlgorithm::MD4,
            ChecksumAlgorithm::MD5,
            ChecksumAlgorithm::SHA1,
            ChecksumAlgorithm::XXH64,
            ChecksumAlgorithm::XXH3,
            ChecksumAlgorithm::XXH128,
        ];

        for algo in algorithms {
            let factory = ChecksumFactory::new(algo, 42, false);
            let _sig = factory.signature_algorithm();
            let _len = factory.digest_length();
        }
    }

    #[test]
    fn negative_seed_handled_correctly() {
        let factory = ChecksumFactory::new(ChecksumAlgorithm::XXH64, -1, false);
        let sig = factory.signature_algorithm();

        if let SignatureAlgorithm::Xxh64 { seed } = sig {
            // -1 as i32 becomes a large positive u64
            assert_eq!(seed, u64::MAX);
        } else {
            panic!("Expected Xxh64");
        }
    }

    #[test]
    fn protocol_version_boundary_28_uses_md4() {
        let factory = ChecksumFactory::from_negotiation(None, protocol(28), 0, None);
        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::MD4));
    }

    #[test]
    fn protocol_version_boundary_31_uses_md5() {
        let factory = ChecksumFactory::from_negotiation(None, protocol(31), 0, None);
        assert!(matches!(factory.algorithm(), ChecksumAlgorithm::MD5));
    }

    #[test]
    fn compat_flags_combined_with_checksum_seed_fix() {
        let compat_flags = CompatibilityFlags::INC_RECURSE | CompatibilityFlags::CHECKSUM_SEED_FIX;
        let factory = ChecksumFactory::from_negotiation(None, protocol(31), 0, Some(&compat_flags));
        assert!(factory.uses_proper_seed_order());
    }
}
