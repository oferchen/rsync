//! Exit-code fidelity with upstream rsync 3.4.4 for argument-validation
//! failures. Each case is verified against the real upstream binary.

use super::common::*;
use super::*;

/// upstream: checksum.c:174-175 and compat.c:194-195 print the cause with a
/// bare `rprintf(FERROR, ...)` - no program-name prefix - and then
/// `exit_cleanup(RERR_UNSUPPORTED)` prints the code-4 trailer on its own line.
fn assert_unsupported_name(code: i32, stderr: &[u8], cause: &str) {
    assert_eq!(code, 4);
    let rendered = String::from_utf8_lossy(stderr);
    let mut lines = rendered.lines();
    assert_eq!(lines.next(), Some(cause), "got: {rendered}");
    assert!(
        lines.next().is_some_and(
            |line| line.starts_with("rsync error: requested action not supported (code 4)")
        ),
        "got: {rendered}"
    );
}

/// upstream: rsync.c:136-139 setup_iconv() - an unopenable charset prints the
/// bare `iconv_open(...)` line, then the code-4 trailer tagged with the role
/// the client already holds: the sender on a local copy or push, the
/// Receiver on a pull (main.c:686-700 call it after start_client() chose).
#[cfg(feature = "iconv")]
fn assert_iconv_refusal(args: &[&str], role_tag: &str) {
    let mut argv = vec![OsString::from(RSYNC)];
    argv.extend(args.iter().map(OsString::from));
    let (code, _stdout, stderr) = run_with_args(argv);
    assert_unsupported_name(code, &stderr, r#"iconv_open("UTF-8", "bogus") failed"#);
    let rendered = String::from_utf8_lossy(&stderr);
    let trailer = rendered.lines().nth(1).unwrap_or_default();
    assert!(trailer.contains(role_tag), "got: {rendered}");
    assert_eq!(rendered.lines().count(), 2, "got: {rendered}");
}

#[cfg(feature = "iconv")]
#[test]
fn unopenable_iconv_charset_on_a_local_copy_tags_the_sender() {
    assert_iconv_refusal(&["--iconv=bogus", "source", "dest"], "[sender=");
}

/// The local half is opened first (rsync.c:136), so the post-comma peer
/// charset never reaches the line.
#[cfg(feature = "iconv")]
#[test]
fn unopenable_local_half_of_an_iconv_pair_is_named() {
    assert_iconv_refusal(&["--iconv=bogus,utf8", "source", "dest"], "[sender=");
}

#[cfg(feature = "iconv")]
#[test]
fn unopenable_iconv_charset_on_a_pull_tags_the_receiver() {
    assert_iconv_refusal(&["--iconv=bogus", "host:source", "dest"], "[Receiver=");
}

/// upstream: --help exits from option parsing (options.c usage()) before
/// setup_iconv() ever runs, so a bad charset cannot mask it.
#[cfg(feature = "iconv")]
#[test]
fn help_wins_over_an_unopenable_iconv_charset() {
    let (code, stdout, _stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--help"),
        OsString::from("--iconv=bogus"),
    ]);
    assert_eq!(code, 0);
    assert!(!stdout.is_empty());
}

/// upstream: compat.c:195 `unknown compress name` -> RERR_UNSUPPORTED
/// (errcode.h:28 `RERR_UNSUPPORTED 4`), not RERR_SYNTAX.
#[test]
fn invalid_compress_choice_returns_unsupported() {
    let (code, _stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-choice=invalid"),
        OsString::from("source"),
        OsString::from("dest"),
    ]);
    assert_unsupported_name(code, &stderr, "unknown compress name: invalid");
}

/// An empty `--compress-choice=` is likewise an unusable name (exit 4).
#[test]
fn empty_compress_choice_returns_unsupported() {
    let (code, _stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-choice="),
        OsString::from("source"),
        OsString::from("dest"),
    ]);
    assert_unsupported_name(code, &stderr, "unknown compress name: ");
}

/// upstream: options.c:2455-2458 - `--compress-choice=auto` is nulled out so
/// normal codec negotiation runs; it is accepted (exit 0), not rejected.
#[test]
fn compress_choice_auto_is_accepted() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    std::fs::write(&source, b"data").expect("write source");
    let (code, _stdout, _stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-choice=auto"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);
    assert_eq!(code, 0, "--compress-choice=auto should be accepted");
    assert!(destination.exists());
}

/// upstream: options.c:2455 only special-cases the exact token `auto`;
/// `--compress-choice=auto,auto` is an unknown compress name (exit 4).
#[test]
fn compress_choice_auto_auto_returns_unsupported() {
    let (code, _stdout, _stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--compress-choice=auto,auto"),
        OsString::from("source"),
        OsString::from("dest"),
    ]);
    assert_eq!(code, 4);
}

/// The list names the files, so there is one source and at most one
/// destination. Without any operand the names of the list were taken for the
/// operands themselves.
///
/// upstream: rsync 3.5.3 options.c parse_arguments() - `argc > 2` prints the
/// usage and exits with RERR_SYNTAX; main.c start_client() does so for none.
#[test]
fn files_from_with_a_wrong_operand_count_returns_syntax_error() {
    let temp = test_support::create_tempdir();
    let list = temp.path().join("list");
    std::fs::write(&list, b"file\n").expect("write list");
    let mut list_arg = OsString::from("--files-from=");
    list_arg.push(list.as_os_str());

    let cells: [&[&str]; 2] = [&["a", "b", "c"], &[]];
    for operands in cells {
        let mut args = vec![OsString::from(RSYNC), list_arg.clone()];
        args.extend(operands.iter().map(OsString::from));
        let (code, stdout, stderr) = run_with_args(args);
        let stderr = String::from_utf8_lossy(&stderr);
        assert_eq!(code, 1, "{operands:?}: {stderr}");
        assert!(stdout.is_empty(), "{operands:?}: usage goes to stderr");
        assert!(stderr.contains("Usage:"), "{operands:?}: {stderr}");
        assert!(
            stderr.contains("rsync error: syntax or usage error (code 1)"),
            "{operands:?}: {stderr}"
        );
    }
}

/// upstream: checksum.c:174 `unknown checksum name` -> RERR_UNSUPPORTED (4).
#[test]
fn invalid_checksum_choice_returns_unsupported() {
    let (code, _stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--checksum-choice=invalid"),
        OsString::from("source"),
        OsString::from("dest"),
    ]);
    assert_unsupported_name(code, &stderr, "unknown checksum name: invalid");
}

/// An empty `--checksum-choice=` is likewise an unusable name (exit 4).
#[test]
fn empty_checksum_choice_returns_unsupported() {
    let (code, _stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--checksum-choice="),
        OsString::from("source"),
        OsString::from("dest"),
    ]);
    assert_unsupported_name(code, &stderr, "unknown checksum name: ");
}

/// upstream: exclude.c:1256-1257 parse_rule_tok returns NULL for an empty rule, so a
/// blank `--filter` value is a no-op and the transfer succeeds (exit 0).
#[test]
fn empty_filter_is_accepted_as_noop() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    std::fs::write(&source, b"data").expect("write source");
    let (code, _stdout, _stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--filter="),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);
    assert_eq!(code, 0);
    assert!(destination.exists());
}

/// A blank `--exclude=`/`--include=` value is also a no-op (exit 0).
#[test]
fn empty_exclude_and_include_are_accepted_as_noop() {
    for flag in ["--exclude=", "--include="] {
        let temp = test_support::create_tempdir();
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("dest.txt");
        std::fs::write(&source, b"data").expect("write source");
        let (code, _stdout, _stderr) = run_with_args([
            OsString::from(RSYNC),
            OsString::from(flag),
            source.into_os_string(),
            destination.clone().into_os_string(),
        ]);
        assert_eq!(code, 0, "{flag} should be accepted as a no-op");
        assert!(destination.exists(), "{flag} transfer should complete");
    }
}

/// A whitespace-only `--filter=" "` is NOT empty: a top-level `--filter` never
/// carries FILTRULE_WORD_SPLIT, so the space reaches the prefix switch and
/// upstream (exclude.c:1363) raises "Unknown filter rule" (RERR_SYNTAX = 1).
#[test]
fn whitespace_only_filter_is_still_rejected() {
    let (code, _stdout, _stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--filter= "),
        OsString::from("source"),
        OsString::from("dest"),
    ]);
    assert_ne!(code, 0);
}
