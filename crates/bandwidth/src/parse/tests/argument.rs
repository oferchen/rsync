use super::{BandwidthParseError, NonZeroU64, parse_bandwidth_argument};
use proptest::prelude::*;

#[test]
fn parse_bandwidth_accepts_binary_units() {
    let limit = parse_bandwidth_argument("12M").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(12 * 1024 * 1024));
}

#[test]
fn parse_bandwidth_accepts_decimal_units() {
    // 12 MB = 12_000_000 bytes (decimal), rounded to whole KiB for pacing
    // (options.c:2122 `bwlimit = (size + 512) / 1024` -> 11_719 KiB).
    let limit = parse_bandwidth_argument("12MB").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(12_000_256));
}

#[test]
fn parse_bandwidth_quantizes_effective_rate_to_whole_kib() {
    // upstream: options.c:2122 `bwlimit = (size + 512) / 1024`, then every pacing
    // calculation uses that whole-KiB value (io.c:2473,2478,2491). A byte or
    // decimal suffix must therefore pace at the KiB-rounded rate, not its exact
    // parsed byte count, or oc would throttle at a different speed than upstream.
    // `1500B` -> 1 KiB, `1MB` -> 977 KiB.
    let byte_rate = parse_bandwidth_argument("1500B").expect("parse succeeds");
    assert_eq!(byte_rate, NonZeroU64::new(1024));

    let mega = parse_bandwidth_argument("1MB").expect("parse succeeds");
    assert_eq!(mega, NonZeroU64::new(977 * 1024));
    assert_eq!(mega, NonZeroU64::new(1_000_448));
}

#[test]
fn parse_bandwidth_accepts_explicit_byte_suffix() {
    // A byte suffix skips the suffix multiplier; the accepted 512-byte floor
    // then rounds up to the 1 KiB pacing rate (options.c:2122).
    let limit = parse_bandwidth_argument("512b").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(1024));

    let uppercase = parse_bandwidth_argument("512B").expect("parse succeeds");
    assert_eq!(uppercase, limit);

    let too_small = parse_bandwidth_argument("10b").unwrap_err();
    assert_eq!(too_small, BandwidthParseError::TooSmall);
}

#[test]
fn parse_bandwidth_rejects_space_between_value_and_suffix() {
    let error = parse_bandwidth_argument("1 M").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_numeric_separators() {
    for text in ["1_000K", "2M_", "4G__1", "1e3_", "_1K"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid, "input: {text}");
    }
}

#[test]
fn parse_bandwidth_accepts_iec_suffixes() {
    let limit = parse_bandwidth_argument("1MiB").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(1_048_576));
}

#[test]
fn parse_bandwidth_accepts_trailing_decimal_point() {
    let limit = parse_bandwidth_argument("1.").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(1024));
}

#[test]
fn parse_bandwidth_rejects_exponent_notation() {
    // upstream: options.c:parse_size_arg() has no scientific notation; a
    // trailing 'e'/'E' hits the suffix switch's default case and fails.
    for text in ["1e3b", "2.5e2K", "1e3MB"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid, "input: {text}");
    }
}

#[test]
fn parse_bandwidth_accepts_large_unit_suffixes() {
    let gibibytes = parse_bandwidth_argument("1G").expect("parse succeeds");
    assert_eq!(gibibytes, NonZeroU64::new(1_024u64.pow(3)));

    let tebibytes = parse_bandwidth_argument("1.5TiB").expect("parse succeeds");
    assert_eq!(tebibytes, NonZeroU64::new(3 * 1_024u64.pow(4) / 2));

    let pebibytes = parse_bandwidth_argument("0.001P").expect("parse succeeds");
    assert_eq!(pebibytes, NonZeroU64::new(1_125_899_907_072));
}

#[test]
fn parse_bandwidth_accepts_zero_for_unlimited() {
    assert_eq!(parse_bandwidth_argument("0").expect("parse"), None);
}

#[test]
fn parse_bandwidth_rejects_small_values() {
    let error = parse_bandwidth_argument("0.25K").unwrap_err();
    assert_eq!(error, BandwidthParseError::TooSmall);
}

#[test]
fn parse_bandwidth_rejects_invalid_suffix() {
    let error = parse_bandwidth_argument("10Q").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_non_ascii_characters() {
    for text in ["10µ", "\u{FF11}\u{FF12}M"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_handles_fractional_values() {
    let limit = parse_bandwidth_argument("0.5M").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(512 * 1024));
}

#[test]
fn parse_bandwidth_accepts_leading_decimal_without_integer_part() {
    let limit = parse_bandwidth_argument(".5M").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(512 * 1024));
}

#[test]
fn parse_bandwidth_accepts_leading_plus_sign() {
    let limit = parse_bandwidth_argument("+1M").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(1_048_576));
}

#[test]
fn parse_bandwidth_honours_postfix_adjustments_for_byte_suffix() {
    // The +1/-1 adjustment applies exactly (601 / 599 bytes); both sub-KiB
    // rates then round to the 1 KiB pacing floor (options.c:2122).
    let incremented = parse_bandwidth_argument("600b+1").expect("parse succeeds");
    assert_eq!(incremented, NonZeroU64::new(1024));

    let decremented = parse_bandwidth_argument("600b-1").expect("parse succeeds");
    assert_eq!(decremented, NonZeroU64::new(1024));
}

#[test]
fn parse_bandwidth_rejects_missing_digits_after_sign() {
    for text in ["+", "-", " + "] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_accepts_comma_fraction_separator() {
    let limit = parse_bandwidth_argument("0,5M").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(512 * 1024));
}

#[test]
fn parse_bandwidth_rejects_surrounding_whitespace() {
    let error = parse_bandwidth_argument("\t 2M \n").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_accepts_positive_adjustment() {
    let limit = parse_bandwidth_argument("1K+1").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(1024));
}

#[test]
fn parse_bandwidth_rejects_whitespace_before_adjustment() {
    let error = parse_bandwidth_argument("1K +1").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_whitespace_within_adjustment() {
    for text in ["1K+ 1", "1K + 1", "1K- 1"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_rejects_incomplete_iec_suffix() {
    for text in ["1Ki", "1Mi", "1Mi+", "1Mi-", "1Mi:"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_rejects_scientific_notation_without_suffix() {
    assert_eq!(
        parse_bandwidth_argument("1e3").unwrap_err(),
        BandwidthParseError::Invalid
    );
    assert_eq!(
        parse_bandwidth_argument("1E3").unwrap_err(),
        BandwidthParseError::Invalid
    );
}

#[test]
fn parse_bandwidth_rejects_scientific_notation_with_suffix() {
    assert_eq!(
        parse_bandwidth_argument("2.5e2M").unwrap_err(),
        BandwidthParseError::Invalid
    );
}

#[test]
fn parse_bandwidth_rejects_negative_scientific_notation() {
    assert_eq!(
        parse_bandwidth_argument("1e-1M").unwrap_err(),
        BandwidthParseError::Invalid
    );
}

#[test]
fn parse_bandwidth_rejects_non_unit_adjustment_value() {
    let error = parse_bandwidth_argument("1K+ 2").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_honours_negative_adjustment_for_small_values() {
    let limit = parse_bandwidth_argument("0.001M-1").expect("parse succeeds");
    assert_eq!(limit, NonZeroU64::new(0x400));
}

#[test]
fn parse_bandwidth_negative_adjustment_can_trigger_too_small() {
    let error = parse_bandwidth_argument("0.0001M-1").unwrap_err();
    assert_eq!(error, BandwidthParseError::TooSmall);
}

#[test]
fn parse_bandwidth_rejects_trailing_data_after_adjustment() {
    let error = parse_bandwidth_argument("1K+1extra").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_adjustments_other_than_one() {
    for text in ["1K+2", "1K-2", "1M+3"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_rejects_incomplete_exponent() {
    for text in ["1e", "1e+", "1E-", "1e "] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_rejects_negative_values() {
    let error = parse_bandwidth_argument("-1M").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn bandwidth_parse_error_display_matches_expected_messages() {
    assert_eq!(
        BandwidthParseError::Invalid.to_string(),
        "invalid bandwidth limit syntax"
    );
    assert_eq!(
        BandwidthParseError::TooSmall.to_string(),
        "bandwidth limit is below the minimum of 512 bytes per second"
    );
    assert_eq!(
        BandwidthParseError::TooLarge.to_string(),
        "bandwidth limit exceeds the supported range"
    );
}

#[test]
fn parse_bandwidth_rejects_overflow() {
    let error = parse_bandwidth_argument("999999999999999999999999999999P").unwrap_err();
    assert_eq!(error, BandwidthParseError::TooLarge);
}

#[test]
fn parse_bandwidth_rejects_exponent_marker() {
    // No scientific notation: 'e' is an invalid suffix, not an exponent marker.
    let error = parse_bandwidth_argument("1e2000M").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_empty_string() {
    let error = parse_bandwidth_argument("").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_whitespace_only() {
    for text in [" ", "\t", "\n", "  \t\n  "] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid);
    }
}

#[test]
fn parse_bandwidth_boundary_minimum_value() {
    // 512 bytes is the minimum accepted input; it rounds up to the 1 KiB pacing
    // rate (options.c:2122).
    let at_minimum = parse_bandwidth_argument("512b").expect("parse succeeds");
    assert_eq!(at_minimum, NonZeroU64::new(1024));

    // 511 bytes should be rejected
    let below_minimum = parse_bandwidth_argument("511b").unwrap_err();
    assert_eq!(below_minimum, BandwidthParseError::TooSmall);
}

/// The rate travels to the peer as an `int` in KiB. A larger one was accepted
/// here and could only fail there.
///
/// Measured with rsync 3.5.3: 2147483647 is accepted, and so is every byte
/// count that rounds to it.
#[cfg(target_pointer_width = "64")]
#[test]
fn parse_bandwidth_stops_at_the_largest_int_of_kib() {
    let largest = NonZeroU64::new(i32::MAX as u64 * 1024);
    for text in ["2147483647", "2147483647K", "2199023255039b"] {
        assert_eq!(parse_bandwidth_argument(text), Ok(largest), "{text}");
    }
    for text in ["2199023255040b", "2147483648K", "2T-1", "2T", "9999P"] {
        assert_eq!(
            parse_bandwidth_argument(text),
            Err(BandwidthParseError::TooLarge),
            "{text}"
        );
    }
}

#[test]
fn parse_bandwidth_accepts_mixed_case_suffix() {
    // Binary suffixes (case-insensitive for single letter)
    let lower_k = parse_bandwidth_argument("1k").expect("parse succeeds");
    let upper_k = parse_bandwidth_argument("1K").expect("parse succeeds");
    assert_eq!(lower_k, upper_k);

    let lower_m = parse_bandwidth_argument("1m").expect("parse succeeds");
    let upper_m = parse_bandwidth_argument("1M").expect("parse succeeds");
    assert_eq!(lower_m, upper_m);
}

#[test]
fn parse_bandwidth_accepts_decimal_suffix_case_variations() {
    // Decimal suffixes: KB, Kb, kB, kb are all 1000-based (1000 bytes), then
    // rounded to the 1 KiB pacing rate (options.c:2122 `(1000 + 512) / 1024`).
    let upper = parse_bandwidth_argument("1KB").expect("parse succeeds");
    let mixed1 = parse_bandwidth_argument("1Kb").expect("parse succeeds");
    let mixed2 = parse_bandwidth_argument("1kB").expect("parse succeeds");
    let lower = parse_bandwidth_argument("1kb").expect("parse succeeds");

    let expected = NonZeroU64::new(1024);
    assert_eq!(upper, expected);
    assert_eq!(mixed1, expected);
    assert_eq!(mixed2, expected);
    assert_eq!(lower, expected);
}

#[test]
fn parse_bandwidth_rejects_multiple_decimal_points() {
    let error = parse_bandwidth_argument("1.2.3M").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_multiple_commas() {
    let error = parse_bandwidth_argument("1,2,3M").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_mixed_decimal_separators() {
    let error = parse_bandwidth_argument("1.2,3M").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_handles_very_small_fractions() {
    // Very small fractions: 0.0005M = 524.288 bytes, rounds to 1024 (1K boundary)
    let tiny = parse_bandwidth_argument("0.0005M").expect("parse succeeds");
    assert_eq!(tiny, NonZeroU64::new(1024));
}

#[test]
fn parse_bandwidth_rejects_only_decimal_point() {
    let error = parse_bandwidth_argument(".").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_only_suffix() {
    for text in ["K", "M", "G", "MB", "KiB"] {
        let error = parse_bandwidth_argument(text).unwrap_err();
        assert_eq!(error, BandwidthParseError::Invalid, "input: {text}");
    }
}

proptest! {
    #[test]
    fn parse_round_trips_when_limit_is_multiple_of_1024(value in 1u64..1_000_000u64) {
        let text = format!("{value}K");
        let parsed = parse_bandwidth_argument(&text).expect("parse succeeds");
        let expected = NonZeroU64::new(value * 1024).expect("non-zero");
        prop_assert_eq!(parsed, Some(expected));
    }
}

#[test]
fn parse_bandwidth_negative_adjustment_below_zero_is_too_large() {
    // 0.0001K truncates to 0 bytes; the `-1` adjustment drives the size below
    // zero, which upstream (and now oc) reports as "too large", not unlimited.
    // upstream: options.c:parse_size_arg() -> `size += atoi; if (size < 0) fail`.
    let error = parse_bandwidth_argument("0.0001K-1").unwrap_err();
    assert_eq!(error, BandwidthParseError::TooLarge);
}

#[test]
fn parse_bandwidth_handles_very_small_value_with_minus_one_adjustment() {
    // 0.00001M ~ 0.01 bytes falls below the 512-byte minimum even before the
    // `-1` adjustment, so the parser reports TooSmall rather than Invalid.
    let error = parse_bandwidth_argument("0.00001M-1").unwrap_err();
    assert_eq!(error, BandwidthParseError::TooSmall);
}

#[test]
fn parse_bandwidth_exponent_sign_at_end_rejected() {
    // Input like "1e+" where + is the sign but no digits follow.
    let error = parse_bandwidth_argument("1e+").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);

    let error = parse_bandwidth_argument("1e-").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_empty_first_byte_fallthrough() {
    // When the first character is a digit the sign-prefix branch is skipped.
    let result = parse_bandwidth_argument("1K").expect("parse succeeds");
    assert_eq!(result, NonZeroU64::new(1024));
}

#[test]
fn parse_bandwidth_fractional_with_adjustment_edge_cases() {
    // Test adjustment with fractional values near minimum
    // 0.5K = 512 bytes, but gets rounded to 1024 due to 1024-byte alignment
    let at_half = parse_bandwidth_argument("0.5K").expect("parse succeeds");
    assert_eq!(at_half, NonZeroU64::new(1024));

    // 512b = 512 bytes (accepted floor), rounded to the 1 KiB pacing rate
    let at_min = parse_bandwidth_argument("512b").expect("parse succeeds");
    assert_eq!(at_min, NonZeroU64::new(1024));

    // 512b-1 = 511 bytes, below minimum
    let below_min = parse_bandwidth_argument("512b-1").unwrap_err();
    assert_eq!(below_min, BandwidthParseError::TooSmall);
}

#[test]
fn parse_bandwidth_handles_all_large_unit_suffixes_with_values() {
    // Ensure all unit suffixes work with various values
    // Test case-insensitivity for all suffixes
    for (suffix_lower, suffix_upper) in [('g', 'G'), ('t', 'T'), ('p', 'P')] {
        let lower = parse_bandwidth_argument(&format!("1{suffix_lower}"));
        let upper = parse_bandwidth_argument(&format!("1{suffix_upper}"));
        assert_eq!(
            lower, upper,
            "Case insensitivity failed for {suffix_lower}/{suffix_upper}"
        );
    }
}

#[test]
fn parse_bandwidth_handles_decimal_b_variants() {
    // Decimal base variants (b suffix after K/M/G etc), rounded to whole KiB for
    // pacing (options.c:2122 `bwlimit = (size + 512) / 1024`).
    // GB = 1000^3 bytes -> 976_563 KiB.
    let gb = parse_bandwidth_argument("1GB").expect("parse succeeds");
    assert_eq!(gb, NonZeroU64::new(1_000_000_512));

    // TB = 1000^4 bytes, already an exact multiple of 1024, so it is unchanged.
    let tb = parse_bandwidth_argument("1TB").expect("parse succeeds");
    assert_eq!(tb, NonZeroU64::new(1_000_000_000_000));
}

#[test]
fn parse_bandwidth_rejects_invalid_iec_middle_char() {
    // Test incomplete IEC suffix where second char is not 'b' or 'B'
    let error = parse_bandwidth_argument("1KiX").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_accepts_all_iec_variants() {
    // Test all IEC suffix variants (KiB, MiB, GiB, TiB, PiB)
    let kib = parse_bandwidth_argument("1KiB").expect("parse succeeds");
    assert_eq!(kib, NonZeroU64::new(1024));

    let mib = parse_bandwidth_argument("1MiB").expect("parse succeeds");
    assert_eq!(mib, NonZeroU64::new(1024 * 1024));

    let gib = parse_bandwidth_argument("1GiB").expect("parse succeeds");
    assert_eq!(gib, NonZeroU64::new(1024u64.pow(3)));

    let tib = parse_bandwidth_argument("1TiB").expect("parse succeeds");
    assert_eq!(tib, NonZeroU64::new(1024u64.pow(4)));
}

#[test]
fn parse_bandwidth_rejects_only_exponent() {
    // Just "e" or "E" without a number
    let error = parse_bandwidth_argument("e").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);

    let error = parse_bandwidth_argument("E").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_accepts_very_long_fractional_part() {
    // Test with many decimal places
    let result = parse_bandwidth_argument("1.123456789M").expect("parse succeeds");
    assert!(result.is_some());
}

#[test]
fn parse_bandwidth_handles_zero_with_suffix() {
    // Zero with various suffixes should all be unlimited
    assert_eq!(parse_bandwidth_argument("0K").expect("parse"), None);
    assert_eq!(parse_bandwidth_argument("0M").expect("parse"), None);
    assert_eq!(parse_bandwidth_argument("0G").expect("parse"), None);
    assert_eq!(parse_bandwidth_argument("0b").expect("parse"), None);
}

#[test]
fn parse_bandwidth_handles_zero_fractional() {
    // 0.0 should be unlimited
    assert_eq!(parse_bandwidth_argument("0.0M").expect("parse"), None);
    assert_eq!(parse_bandwidth_argument("0.00K").expect("parse"), None);
}

#[test]
fn parse_bandwidth_rejects_exponent_with_explicit_positive_sign() {
    // "1e+3K": no scientific notation, so 'e' is an invalid suffix.
    let error = parse_bandwidth_argument("1e+3K").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_double_exponent() {
    // Multiple exponents should fail
    let error = parse_bandwidth_argument("1e2e3K").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_rejects_exponent_after_trailing_decimal() {
    // "1.e2K": the trailing decimal is fine, but 'e' is an invalid suffix.
    let error = parse_bandwidth_argument("1.e2K").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_handles_adjustment_boundary_at_minimum() {
    // 513b-1 = 512 bytes, the accepted floor, which rounds to the 1 KiB pacing
    // rate (options.c:2122).
    let result = parse_bandwidth_argument("513b-1").expect("parse succeeds");
    assert_eq!(result, NonZeroU64::new(1024));
}

#[test]
fn parse_bandwidth_rejects_exponent_marker_followed_by_non_digit_non_sign() {
    // "1eK" - 'e' is not a recognised suffix, so the parser rejects the input.
    let error = parse_bandwidth_argument("1eK").unwrap_err();
    assert_eq!(error, BandwidthParseError::Invalid);
}

#[test]
fn parse_bandwidth_with_digit_first_character() {
    let result = parse_bandwidth_argument("5K").expect("parse succeeds");
    assert_eq!(result, NonZeroU64::new(5120));
}

#[test]
fn parse_bandwidth_with_decimal_first_character() {
    // .5K = 512 bytes, but with 1024-byte alignment, rounds to 1024.
    let result = parse_bandwidth_argument(".5K").expect("parse succeeds");
    assert_eq!(result, NonZeroU64::new(1024));
}
