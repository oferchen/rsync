use super::common::*;
use super::*;

#[test]
fn bwlimit_invalid_value_reports_error() {
    let (code, stdout, stderr) =
        run_with_args([OsString::from(RSYNC), OsString::from("--bwlimit=oops")]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    assert!(rendered.contains("--bwlimit=oops is invalid"));
    assert_contains_client_trailer(&rendered);
}

#[test]
fn bwlimit_rejects_small_fractional_values() {
    let (code, stdout, stderr) =
        run_with_args([OsString::from(RSYNC), OsString::from("--bwlimit=0.4")]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    assert!(rendered.contains("--bwlimit=0.4 is too small (min: 512 or 0 for unlimited)",));
}

/// The refusal names the maximum, so the user can pick a value that works.
///
/// Measured with rsync 3.5.3.
#[cfg(target_pointer_width = "64")]
#[test]
fn bwlimit_above_the_maximum_names_it() {
    for value in ["9999999999999999999G", "2T", "0-1"] {
        let error = parse_bandwidth_limit(OsStr::new(value)).expect_err("above the maximum");
        let expected = format!("--bwlimit={value} is too large (max: 2.00Ti)");
        assert_eq!(error.text(), expected);
    }
}

/// An empty value meant "no limit", so an unset variable in a script lifted
/// the limit it was meant to set.
///
/// upstream: rsync 3.5.3 options.c parse_size_arg() - a size needs a digit.
#[test]
fn bwlimit_without_a_digit_is_invalid() {
    for value in ["", "K"] {
        let error = parse_bandwidth_limit(OsStr::new(value)).expect_err("no digit");
        assert_eq!(error.text(), format!("--bwlimit={value} is invalid"));
    }
}

#[test]
fn bwlimit_accepts_decimal_suffixes() {
    let limit = parse_bandwidth_limit(OsStr::new("1.5M"))
        .expect("parse succeeds")
        .expect("limit available");
    assert_eq!(limit.bytes_per_second().get(), 1_572_864);
}

#[test]
fn bwlimit_accepts_decimal_base_specifier() {
    let limit = parse_bandwidth_limit(OsStr::new("10KB"))
        .expect("parse succeeds")
        .expect("limit available");
    // upstream: options.c:2122 quantizes --bwlimit to whole KiB, so 10000 bytes
    // rounds to 10 KiB (10240 B/s) rather than pacing at the exact decimal value.
    assert_eq!(limit.bytes_per_second().get(), 10_240);
}

#[test]
fn bwlimit_rejects_burst_component() {
    // upstream: options.c:2118 parse_size_arg(bwlimit_arg, 'K', ...) - the client
    // --bwlimit is a bare size; a `:BURST` suffix is not valid size syntax.
    let error = parse_bandwidth_limit(OsStr::new("4M:32K"))
        .expect_err("a colon/burst component must be rejected");
    let rendered = format!("{error}");
    assert!(rendered.contains("--bwlimit=4M:32K is invalid"));
}

#[test]
fn bwlimit_zero_disables_limit() {
    let limit = parse_bandwidth_limit(OsStr::new("0")).expect("parse succeeds");
    assert!(limit.is_none());
}

#[test]
fn bwlimit_rejects_whitespace_wrapped_argument() {
    let error = parse_bandwidth_limit(OsStr::new(" 1M \t"))
        .expect_err("whitespace-wrapped bwlimit should fail");
    let rendered = format!("{error}");
    assert!(rendered.contains("--bwlimit= 1M \t is invalid"));
}

#[test]
fn bwlimit_accepts_leading_plus_sign() {
    let limit = parse_bandwidth_limit(OsStr::new("+2M"))
        .expect("parse succeeds")
        .expect("limit available");
    assert_eq!(limit.bytes_per_second().get(), 2_097_152);
}

#[test]
fn bwlimit_rejects_negative_values() {
    let (code, stdout, stderr) =
        run_with_args([OsString::from(RSYNC), OsString::from("--bwlimit=-1")]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("diagnostic is valid UTF-8");
    assert!(rendered.contains("--bwlimit=-1 is invalid"));
}
