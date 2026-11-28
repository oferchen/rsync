use super::entry::MAX_BATCH_NAME_LEN;
use super::*;
use core::client::HumanReadableMode;

/// Helper to parse arguments without the program name being auto-detected.
fn parse_test_args<I, S>(args: I) -> Result<ParsedArgs, clap::Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let iter = std::iter::once("rsync".to_string())
        .chain(args.into_iter().map(|s| s.as_ref().to_string()));
    parse_args(iter)
}

#[test]
fn delete_modes_are_mutually_exclusive_two_flags() {
    let result = parse_test_args(["-r", "--delete-before", "--delete-after", "src/", "dst/"]);
    assert!(result.is_err());
    let err = result.unwrap_err();
    // upstream: options.c:2391-2393 exact wording.
    assert!(
        err.to_string()
            .contains("You may not combine multiple --delete-WHEN options.")
    );
}

#[test]
fn delete_modes_are_mutually_exclusive_three_flags() {
    let result = parse_test_args([
        "-r",
        "--delete-before",
        "--delete-during",
        "--delete-after",
        "src/",
        "dst/",
    ]);
    assert!(result.is_err());
}

#[test]
fn delete_requires_recursive_or_dirs() {
    let result = parse_test_args(["--delete", "src/", "dst/"]);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("--recursive"));
}

#[test]
fn delete_with_recursive_succeeds() {
    let result = parse_test_args(["-r", "--delete", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.delete_mode.is_enabled());
}

#[test]
fn delete_with_dirs_succeeds() {
    let result = parse_test_args(["-d", "--delete", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.delete_mode.is_enabled());
}

#[test]
fn delete_excluded_activates_delete_mode() {
    let result = parse_test_args(["-r", "--delete-excluded", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.delete_mode.is_enabled());
}

#[test]
fn max_delete_does_not_activate_delete_mode() {
    // upstream: options.c:2363-2366 - `--max-delete` never enables deletion; it
    // only caps the count once an explicit `--delete*` has enabled it.
    let result = parse_test_args(["-r", "--max-delete=10", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(!parsed.delete_mode.is_enabled());
}

#[test]
fn perms_flag_only() {
    let result = parse_test_args(["--perms", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.perms, Some(true));
}

#[test]
fn no_perms_flag_only() {
    let result = parse_test_args(["--no-perms", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.perms, Some(false));
}

#[test]
fn neither_perms_flag() {
    let result = parse_test_args(["src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.perms, None);
}

#[test]
fn perms_then_no_perms_uses_last() {
    let result = parse_test_args(["--perms", "--no-perms", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.perms, Some(false));
}

#[test]
fn no_perms_then_perms_uses_last() {
    let result = parse_test_args(["--no-perms", "--perms", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.perms, Some(true));
}

#[test]
fn multiple_perms_alternations() {
    let result = parse_test_args([
        "--perms",
        "--no-perms",
        "--perms",
        "--no-perms",
        "--perms",
        "src/",
        "dst/",
    ]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.perms, Some(true));
}

#[test]
fn prune_empty_dirs_flag() {
    let result = parse_test_args(["--prune-empty-dirs", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.prune_empty_dirs, Some(true));
}

#[test]
fn no_prune_empty_dirs_flag() {
    let result = parse_test_args(["--no-prune-empty-dirs", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.prune_empty_dirs, Some(false));
}

#[test]
fn omit_link_times_flag() {
    let result = parse_test_args(["--omit-link-times", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.omit_link_times, Some(true));
}

// upstream: options.c:2572-2573 - `--list-only` does NOT set dry_run (only -n
// does). The receiver skips destination writes under list_only independently
// (run_client mode selection + TransferFlags::skip_dest_writes), so the two
// must stay decoupled or the server args wrongly pack the compact 'n' letter.
#[test]
fn list_only_does_not_enable_dry_run() {
    let result = parse_test_args(["--list-only", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(!parsed.dry_run, "list-only must not force dry_run");
    assert!(parsed.list_only);
}

#[test]
fn dry_run_without_list_only() {
    let result = parse_test_args(["--dry-run", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.dry_run);
    assert!(!parsed.list_only);
}

#[test]
fn archive_mode_sets_recursive() {
    let result = parse_test_args(["-a", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.recursive);
}

#[test]
fn archive_no_recursive_override() {
    let result = parse_test_args(["-a", "--no-recursive", "src/", "dst/"]);
    assert!(result.is_ok());
    let _parsed = result.unwrap();
}

#[test]
fn backup_dir_implies_backup() {
    let result = parse_test_args(["--backup-dir=/tmp/backup", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.backup);
}

#[test]
fn backup_suffix_does_not_imply_backup() {
    // upstream: options.c:2511-2513 - only `--backup-dir` implies `--backup`; a
    // bare `--suffix` sets the suffix string without enabling backups.
    let result = parse_test_args(["--suffix=.bak", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(!parsed.backup);
}

#[test]
fn usermap_twice_concatenates() {
    let result = parse_test_args(["--usermap=0:1000", "--usermap=100:2000", "src/", "dst/"]);
    let parsed = result.expect("multiple --usermap should succeed");
    assert_eq!(
        parsed.usermap,
        Some(std::ffi::OsString::from("0:1000,100:2000"))
    );
}

#[test]
fn groupmap_twice_concatenates() {
    let result = parse_test_args(["--groupmap=0:1000", "--groupmap=100:2000", "src/", "dst/"]);
    let parsed = result.expect("multiple --groupmap should succeed");
    assert_eq!(
        parsed.groupmap,
        Some(std::ffi::OsString::from("0:1000,100:2000"))
    );
}

#[test]
fn empty_rsh_uses_env() {
    let result = parse_test_args(["--rsh=", "src/", "dst/"]);
    assert!(result.is_ok());
    let _parsed = result.unwrap();
}

#[test]
fn verbose_flag() {
    let result = parse_test_args(["-v", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.verbosity > 0);
}

#[test]
fn multiple_verbose_flags() {
    let result = parse_test_args(["-vvv", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.verbosity >= 3);
}

#[test]
fn quiet_flag_reduces_verbosity() {
    let result = parse_test_args(["-q", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.verbosity, 0);
}

#[test]
fn compress_flag() {
    let result = parse_test_args(["-z", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.compress);
}

#[test]
fn no_compress_flag() {
    let result = parse_test_args(["--no-compress", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.no_compress);
}

#[test]
fn valid_port() {
    let result = parse_test_args(["--port=8873", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.daemon_port, Some(8873));
}

#[test]
fn port_max_value() {
    let result = parse_test_args(["--port=65535", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.daemon_port, Some(65535));
}

#[test]
fn help_flag() {
    let result = parse_test_args(["--help"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert!(parsed.show_help);
}

#[test]
fn version_flag() {
    let result = parse_test_args(["--version"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.show_version, 1);
}

#[test]
fn checksum_flag() {
    let result = parse_test_args(["-c", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.checksum, Some(true));
}

#[test]
fn times_flag() {
    let result = parse_test_args(["-t", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.times, Some(true));
}

#[test]
fn no_times_flag() {
    let result = parse_test_args(["--no-times", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.times, Some(false));
}

#[test]
fn aes_flag() {
    let result = parse_test_args(["--aes", "src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.prefer_aes_gcm, Some(true));
}

#[test]
fn aes_default_is_none() {
    let result = parse_test_args(["src/", "dst/"]);
    assert!(result.is_ok());
    let parsed = result.unwrap();
    assert_eq!(parsed.prefer_aes_gcm, None);
}

#[test]
fn human_readable_single_short_h_is_enabled() {
    let parsed = parse_test_args(["-h", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::DecimalUnits));
}

#[test]
fn human_readable_double_short_hh_is_combined() {
    let parsed = parse_test_args(["-hh", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::BinaryUnits));
}

#[test]
fn human_readable_long_flag_is_enabled() {
    let parsed = parse_test_args(["--human-readable", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::DecimalUnits));
}

#[test]
fn human_readable_explicit_argument_is_rejected() {
    // upstream: options.c:626 declares -h/--human-readable as POPT_ARG_NONE, so
    // `--human-readable=N` errors with "option does not take an argument".
    assert!(parse_test_args(["--human-readable=2", "src/", "dst/"]).is_err());
    assert!(parse_test_args(["--human-readable=0", "src/", "dst/"]).is_err());
}

#[test]
fn human_readable_no_flag_is_raw_level_zero() {
    // upstream: options.c:627 resets human_readable to 0 (raw digits, width 11).
    let parsed = parse_test_args(["--no-human-readable", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::Raw));
}

#[test]
fn human_readable_not_specified_is_none() {
    // None resolves to the upstream default level 1 (comma-grouped) downstream.
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, None);
}

#[test]
fn human_readable_no_h_then_h_prefers_h() {
    // upstream: overrides_with semantics - the later flag wins, so -h re-enables
    // suffix formatting after --no-h.
    let parsed = parse_test_args(["--no-h", "-h", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::DecimalUnits));
}

#[test]
fn human_readable_two_bare_long_flags_is_combined() {
    let parsed =
        parse_test_args(["--human-readable", "--human-readable", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::BinaryUnits));
}

#[test]
fn human_readable_two_separate_short_flags_is_combined() {
    let parsed = parse_test_args(["-h", "-h", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.human_readable, Some(HumanReadableMode::BinaryUnits));
}

#[test]
fn ssh_cipher_parses_comma_separated_list() {
    let parsed = parse_test_args([
        "--ssh-cipher",
        "aes256-gcm,chacha20-poly1305",
        "src/",
        "dst/",
    ])
    .expect("parse");
    assert_eq!(
        parsed.ssh_cipher,
        vec!["aes256-gcm".to_string(), "chacha20-poly1305".to_string()]
    );
}

#[test]
fn ssh_cipher_defaults_to_empty() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert!(parsed.ssh_cipher.is_empty());
}

#[test]
fn ssh_connect_timeout_parses_seconds() {
    let parsed = parse_test_args(["--ssh-connect-timeout", "30", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_connect_timeout, Some(30));
}

#[test]
fn ssh_connect_timeout_defaults_to_none() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_connect_timeout, None);
}

#[test]
fn ssh_keepalive_parses_seconds() {
    let parsed = parse_test_args(["--ssh-keepalive", "60", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_keepalive, Some(60));
}

#[test]
fn ssh_keepalive_zero_disables() {
    let parsed = parse_test_args(["--ssh-keepalive", "0", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_keepalive, Some(0));
}

#[test]
fn ssh_identity_single_file() {
    let parsed = parse_test_args([
        "--ssh-identity",
        "/home/user/.ssh/id_ed25519",
        "src/",
        "dst/",
    ])
    .expect("parse");
    assert_eq!(
        parsed.ssh_identity,
        vec![std::path::PathBuf::from("/home/user/.ssh/id_ed25519")]
    );
}

#[test]
fn ssh_identity_multiple_files() {
    let parsed = parse_test_args([
        "--ssh-identity",
        "/home/user/.ssh/id_ed25519",
        "--ssh-identity",
        "/home/user/.ssh/id_rsa",
        "src/",
        "dst/",
    ])
    .expect("parse");
    assert_eq!(parsed.ssh_identity.len(), 2);
}

#[test]
fn ssh_no_agent_flag() {
    let parsed = parse_test_args(["--ssh-no-agent", "src/", "dst/"]).expect("parse");
    assert!(parsed.ssh_no_agent);
}

#[test]
fn ssh_no_agent_defaults_to_false() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert!(!parsed.ssh_no_agent);
}

#[test]
fn ssh_strict_host_key_checking_yes() {
    let parsed =
        parse_test_args(["--ssh-strict-host-key-checking", "yes", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_strict_host_key_checking, Some("yes".to_string()));
}

#[test]
fn ssh_strict_host_key_checking_defaults_to_none() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_strict_host_key_checking, None);
}

#[test]
fn ssh_ipv6_flag() {
    let parsed = parse_test_args(["--ssh-ipv6", "src/", "dst/"]).expect("parse");
    assert!(parsed.ssh_ipv6);
}

#[test]
fn ssh_ipv6_defaults_to_false() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert!(!parsed.ssh_ipv6);
}

#[test]
fn ssh_port_parses_number() {
    let parsed = parse_test_args(["--ssh-port", "2222", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_port, Some(2222));
}

#[test]
fn ssh_port_defaults_to_none() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.ssh_port, None);
}

#[test]
fn jump_host_single_value() {
    let parsed =
        parse_test_args(["--jump-host", "bastion.example.com", "src/", "dst/"]).expect("parse");
    assert_eq!(
        parsed.jump_host.as_deref(),
        Some(std::ffi::OsStr::new("bastion.example.com"))
    );
}

#[test]
fn jump_host_multi_hop_value() {
    let parsed = parse_test_args([
        "--jump-host",
        "alice@a.example.com,bob@b.example.com",
        "src/",
        "dst/",
    ])
    .expect("parse");
    assert_eq!(
        parsed.jump_host.as_deref(),
        Some(std::ffi::OsStr::new(
            "alice@a.example.com,bob@b.example.com"
        ))
    );
}

#[test]
fn jump_host_with_port() {
    let parsed = parse_test_args([
        "--jump-host",
        "user@bastion.example.com:2200",
        "src/",
        "dst/",
    ])
    .expect("parse");
    assert_eq!(
        parsed.jump_host.as_deref(),
        Some(std::ffi::OsStr::new("user@bastion.example.com:2200"))
    );
}

#[test]
fn jump_host_empty_value_filtered() {
    let parsed = parse_test_args(["--jump-host", "", "src/", "dst/"]).expect("parse");
    assert!(parsed.jump_host.is_none());
}

#[test]
fn jump_host_defaults_to_none() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert!(parsed.jump_host.is_none());
}

#[test]
fn zero_copy_default_is_auto() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.zero_copy_policy, fast_io::ZeroCopyPolicy::Auto);
}

#[test]
fn zero_copy_flag_sets_enabled() {
    let parsed = parse_test_args(["--zero-copy", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.zero_copy_policy, fast_io::ZeroCopyPolicy::Enabled);
}

#[test]
fn no_zero_copy_flag_sets_disabled() {
    let parsed = parse_test_args(["--no-zero-copy", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.zero_copy_policy, fast_io::ZeroCopyPolicy::Disabled);
}

#[test]
fn parallel_delta_default_is_true() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert!(parsed.parallel_delta_scan);
}

#[test]
fn parallel_delta_flag_sets_true() {
    let parsed = parse_test_args(["--parallel-delta", "src/", "dst/"]).expect("parse");
    assert!(parsed.parallel_delta_scan);
}

#[test]
fn no_parallel_delta_flag_sets_false() {
    let parsed = parse_test_args(["--no-parallel-delta", "src/", "dst/"]).expect("parse");
    assert!(!parsed.parallel_delta_scan);
}

#[test]
fn parallel_delta_last_flag_wins() {
    let enabled = parse_test_args(["--no-parallel-delta", "--parallel-delta", "src/", "dst/"])
        .expect("parse");
    assert!(enabled.parallel_delta_scan);

    let disabled = parse_test_args(["--parallel-delta", "--no-parallel-delta", "src/", "dst/"])
        .expect("parse");
    assert!(!disabled.parallel_delta_scan);
}

#[test]
fn zero_copy_then_no_zero_copy_last_wins() {
    let parsed = parse_test_args(["--zero-copy", "--no-zero-copy", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.zero_copy_policy, fast_io::ZeroCopyPolicy::Disabled);
}

#[test]
fn no_zero_copy_then_zero_copy_last_wins() {
    let parsed = parse_test_args(["--no-zero-copy", "--zero-copy", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.zero_copy_policy, fast_io::ZeroCopyPolicy::Enabled);
}

#[test]
fn zero_copy_is_independent_from_io_uring() {
    let parsed = parse_test_args(["--no-zero-copy", "--io-uring", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.zero_copy_policy, fast_io::ZeroCopyPolicy::Disabled);
    assert_eq!(parsed.io_uring_policy, fast_io::IoUringPolicy::Enabled);
}

#[test]
fn simd_defaults_to_none() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.simd_override, None);
}

#[test]
fn simd_accepts_each_canonical_level() {
    for (input, expected) in [
        ("auto", checksums::SimdLevel::Auto),
        ("avx512", checksums::SimdLevel::Avx512),
        ("avx2", checksums::SimdLevel::Avx2),
        ("sse4", checksums::SimdLevel::Sse4),
        ("neon", checksums::SimdLevel::Neon),
        ("none", checksums::SimdLevel::None),
    ] {
        let arg = format!("--simd={input}");
        let parsed = parse_test_args([arg.as_str(), "src/", "dst/"])
            .unwrap_or_else(|err| panic!("parse failed for {input}: {err}"));
        assert_eq!(
            parsed.simd_override,
            Some(expected),
            "level {input} parsed incorrectly",
        );
    }
}

#[test]
fn simd_accepts_aliases() {
    let parsed = parse_test_args(["--simd=AVX-512", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.simd_override, Some(checksums::SimdLevel::Avx512));

    let parsed = parse_test_args(["--simd=sse4.1", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.simd_override, Some(checksums::SimdLevel::Sse4));

    let parsed = parse_test_args(["--simd=scalar", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.simd_override, Some(checksums::SimdLevel::None));
}

#[test]
fn simd_rejects_unknown_levels() {
    let result = parse_test_args(["--simd=avx1024", "src/", "dst/"]);
    let err = result.expect_err("unknown level should fail");
    assert!(err.to_string().contains("--simd"));
    assert!(err.to_string().contains("avx1024"));
}

/// `--reflink` defaults to `auto`, which surfaces as
/// [`fast_io::CowPolicy::Auto`] so the existing default reflink path is
/// preserved when neither the binary nor the tri-state form is given.
#[test]
fn reflink_default_is_auto() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
    assert_eq!(parsed.cow_policy, fast_io::CowPolicy::Auto);
}

#[test]
fn reflink_auto_parses() {
    let parsed = parse_test_args(["--reflink=auto", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.cow_policy, fast_io::CowPolicy::Auto);
}

#[test]
fn reflink_always_parses_to_required() {
    let parsed = parse_test_args(["--reflink=always", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.cow_policy, fast_io::CowPolicy::Required);
}

#[test]
fn reflink_never_parses_to_disabled() {
    let parsed = parse_test_args(["--reflink=never", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.cow_policy, fast_io::CowPolicy::Disabled);
}

/// Any value outside the tri-state vocabulary must fail at parse time
/// with the canonical "expected one of ..." error message.
#[test]
fn reflink_bogus_value_errors_at_parse_time() {
    let err = parse_test_args(["--reflink=bogus", "src/", "dst/"]).expect_err("parse must fail");
    let rendered = err.to_string();
    assert!(
        rendered.contains("--reflink"),
        "error must mention the flag: {rendered}"
    );
    assert!(
        rendered.contains("auto") && rendered.contains("always") && rendered.contains("never"),
        "error must list valid values: {rendered}"
    );
}

/// `--reflink` after `--cow`/`--no-cow` wins, matching upstream
/// left-to-right option processing.
#[test]
fn reflink_after_binary_form_overrides() {
    let parsed = parse_test_args(["--no-cow", "--reflink=always", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.cow_policy, fast_io::CowPolicy::Required);
}

/// `--no-cow` after `--reflink=always` wins.
#[test]
fn binary_form_after_reflink_overrides() {
    let parsed = parse_test_args(["--reflink=always", "--no-cow", "src/", "dst/"]).expect("parse");
    assert_eq!(parsed.cow_policy, fast_io::CowPolicy::Disabled);
}

/// `--reflink=never` is wire-equivalent to `--no-cow` once parsed.
#[test]
fn reflink_never_matches_no_cow() {
    let from_reflink =
        parse_test_args(["--reflink=never", "src/", "dst/"]).expect("parse reflink form");
    let from_binary = parse_test_args(["--no-cow", "src/", "dst/"]).expect("parse binary form");
    assert_eq!(from_reflink.cow_policy, from_binary.cow_policy);
}

/// upstream: `testsuite/exclude.test:173` uses `-f:C` to inject the
/// dir-merge .cvsignore rule via the packed short-arg form. Verify the
/// pre-Clap expansion routes `:C` through to the filter list as the rule.
#[test]
fn filter_short_arg_packed_colon_rule() {
    let parsed = parse_test_args(["-f:C", "src/", "dst/"]).expect("parse -f:C");
    assert_eq!(parsed.filters, vec![std::ffi::OsString::from(":C")]);
}

/// `-f-C` is the packed spelling for `-f` with value `-C` (cvs-style
/// exclude). It must round-trip through the parser without being mistaken
/// for an unknown option or the `-C` short.
#[test]
fn filter_short_arg_packed_dash_rule() {
    let parsed = parse_test_args(["-f-C", "src/", "dst/"]).expect("parse -f-C");
    assert_eq!(parsed.filters, vec![std::ffi::OsString::from("-C")]);
    assert!(!parsed.cvs_exclude);
}

/// Spaced form `-f :C` must produce the same filter rule as the packed form.
#[test]
fn filter_short_arg_spaced_colon_rule() {
    let parsed = parse_test_args(["-f", ":C", "src/", "dst/"]).expect("parse -f :C");
    assert_eq!(parsed.filters, vec![std::ffi::OsString::from(":C")]);
}

/// Combined invocation from `testsuite/exclude.test`: `-f:C -f-C` injects
/// the two cvs-exclude filter rules in order.
#[test]
fn filter_short_arg_packed_pair_matches_exclude_test() {
    let parsed = parse_test_args(["-f:C", "-f-C", "src/", "dst/"]).expect("parse -f:C -f-C");
    assert_eq!(
        parsed.filters,
        vec![
            std::ffi::OsString::from(":C"),
            std::ffi::OsString::from("-C"),
        ]
    );
}

/// `-f:C` may also appear inside a flag cluster (`-avvf:C`). The leading
/// flags are split out and the trailing value option keeps its packed rule.
#[test]
fn filter_short_arg_packed_inside_flag_cluster() {
    let parsed = parse_test_args(["-avvf:C", "src/", "dst/"]).expect("parse -avvf:C");
    assert_eq!(parsed.filters, vec![std::ffi::OsString::from(":C")]);
    assert!(parsed.archive);
}

#[test]
fn checksum_threads_defaults_to_none() {
    let parsed = parse_test_args(["src/", "dst/"]).expect("parse without flag");
    assert_eq!(parsed.checksum_threads, None);
}

#[test]
fn checksum_threads_accepts_auto_zero_one_and_n() {
    use crate::frontend::arguments::ChecksumThreadsSetting;
    for (arg, expected) in [
        ("auto", ChecksumThreadsSetting::Auto),
        ("AUTO", ChecksumThreadsSetting::Auto),
        ("0", ChecksumThreadsSetting::Auto),
        ("1", ChecksumThreadsSetting::Sequential),
        ("8", ChecksumThreadsSetting::Capped(8)),
    ] {
        let parsed = parse_test_args([&format!("--checksum-threads={arg}"), "src/", "dst/"])
            .unwrap_or_else(|e| panic!("parse --checksum-threads={arg}: {e}"));
        assert_eq!(parsed.checksum_threads, Some(expected), "value {arg}");
    }
}

#[test]
fn checksum_threads_rejects_invalid_and_out_of_range() {
    for arg in ["nope", "-1", "2048", ""] {
        let result = parse_test_args([&format!("--checksum-threads={arg}"), "src/", "dst/"]);
        assert!(result.is_err(), "value {arg:?} must be rejected");
    }
}

/// Builds `count` repetitions of a single alt-dest option plus operands.
fn alt_dest_args(flag: &str, count: usize) -> Vec<String> {
    let mut args: Vec<String> = (0..count)
        .map(|index| format!("{flag}=dir{index}"))
        .collect();
    args.push("src/".to_string());
    args.push("dst/".to_string());
    args
}

/// upstream: options.c:1898-1903 accepts up to `MAX_BASIS_DIRS` (rsync.h:204)
/// alt-dest args; the boundary itself must not be rejected.
#[test]
fn alt_dest_limit_accepts_twenty() {
    let result = parse_test_args(alt_dest_args("--link-dest", 20));
    assert!(result.is_ok(), "20 alt-dest dirs must be accepted");
}

/// upstream: options.c:1899-1901 rejects the 21st alt-dest arg with the verbatim
/// `ERROR: at most 20 <opt> args may be specified` message and RERR_SYNTAX. The
/// exact wording matters because it is observable output a drop-in must mirror.
#[test]
fn alt_dest_limit_rejects_twenty_one() {
    let result = parse_test_args(alt_dest_args("--link-dest", 21));
    let err = result.expect_err("21 alt-dest dirs must be rejected");
    assert_eq!(err.kind(), clap::error::ErrorKind::TooManyValues);
    assert!(
        err.to_string()
            .contains("ERROR: at most 20 --link-dest args may be specified"),
        "unexpected message: {err}"
    );
}

/// The cap counts the shared `basis_dir[]` array, so it fires for whichever of
/// the three alt-dest option types is in use and names that option verbatim
/// (upstream: `alt_dest_opt(0)`). Every type must be capped identically.
#[test]
fn alt_dest_limit_enforced_for_each_type() {
    for flag in ["--compare-dest", "--copy-dest", "--link-dest"] {
        assert!(
            parse_test_args(alt_dest_args(flag, 20)).is_ok(),
            "20 {flag} dirs must be accepted"
        );
        let err = parse_test_args(alt_dest_args(flag, 21))
            .expect_err(&format!("21 {flag} dirs must be rejected"));
        assert!(
            err.to_string()
                .contains(&format!("ERROR: at most 20 {flag} args may be specified")),
            "unexpected message for {flag}: {err}"
        );
    }
}

/// The `basis_dir[]` array is shared, but upstream forbids mixing the three
/// alt-dest types (options.c:1889-1895). So a "combined" total spanning types
/// (here 10 `--compare-dest` + 11 `--link-dest`) can never reach the count
/// check - the first arg of a second type is refused before it. This proves
/// only one type ever populates the shared array, which is why the cap is
/// enforced per type in effect.
#[test]
fn alt_dest_types_cannot_be_mixed() {
    let mut args: Vec<String> = (0..10).map(|i| format!("--compare-dest=c{i}")).collect();
    args.extend((0..11).map(|i| format!("--link-dest=l{i}")));
    args.push("src/".to_string());
    args.push("dst/".to_string());

    let err = parse_test_args(args).expect_err("mixed alt-dest types must be rejected");
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    assert_eq!(
        err.to_string(),
        "error: rsync: ERROR: the --link-dest option conflicts with the --compare-dest option\n"
    );
}

/// upstream: options.c:1889-1903 checks each alt-dest arg as it is parsed, the
/// type first and the count second, so the refusal a user sees is the one the
/// earliest offending arg triggers. The type line names the offending arg's
/// option and then the option the first alt-dest arg fixed
/// (`alt_dest_opt(want_dest_type)`, `alt_dest_opt(0)`); swapping the two would
/// tell the user to drop the wrong option. Each line was measured on rsync
/// 3.5.2.
#[test]
fn alt_dest_refusals_follow_command_line_order() {
    let repeat = |flag: &str, count: usize| -> Vec<String> {
        (0..count).map(|i| format!("{flag}=d{i}")).collect()
    };
    let rows: [(Vec<String>, &str); 5] = [
        (
            vec!["--compare-dest=a".into(), "--link-dest=b".into()],
            "ERROR: the --link-dest option conflicts with the --compare-dest option",
        ),
        (
            vec!["--link-dest=b".into(), "--compare-dest=a".into()],
            "ERROR: the --compare-dest option conflicts with the --link-dest option",
        ),
        (
            vec!["--copy-dest=a".into(), "--link-dest=b".into()],
            "ERROR: the --link-dest option conflicts with the --copy-dest option",
        ),
        (
            [repeat("--link-dest", 20), repeat("--copy-dest", 1)].concat(),
            "ERROR: the --copy-dest option conflicts with the --link-dest option",
        ),
        (
            [repeat("--link-dest", 21), repeat("--copy-dest", 1)].concat(),
            "ERROR: at most 20 --link-dest args may be specified",
        ),
    ];
    for (mut argv, expected) in rows {
        argv.extend(["src/".to_string(), "dst/".to_string()]);
        let err = parse_test_args(&argv).expect_err("the alt-dest args must be refused");
        assert_eq!(
            err.to_string(),
            format!("error: rsync: {expected}\n"),
            "{argv:?}"
        );
    }
}

/// A `clap` failure that popt also refuses is reworded as popt's line, naming
/// the token as typed, so a script that matches rsync's stderr keeps working.
///
/// upstream: options.c:2087-2090 formats `poptBadOption()`: `poptStrerror()`,
/// and option_error() (options.c:933) prints it behind `rsync: `. A value
/// joined to a switch is `POPT_ERROR_UNWANTEDARG` (popt/popt.c:1367-1369,
/// text at popt.c:1640); a value-taking option with no token left is
/// `POPT_ERROR_NOARG` (popt.c:1392-1394, text at popt.c:1638), and
/// `poptBadOption()` (popt.c:1627) names the whole cluster it sat in. Each
/// line was measured on rsync 3.5.2.
#[test]
fn popt_refusals_replace_clap_wording() {
    let rows: [(&[&str], &str); 6] = [
        (
            &["--version=extra"],
            "--version=extra: option does not take an argument",
        ),
        (
            &["--verbose=1", "src/", "dst/"],
            "--verbose=1: option does not take an argument",
        ),
        (
            &["src/", "dst/", "--delete=x"],
            "--delete=x: option does not take an argument",
        ),
        (&["--port"], "--port: missing argument"),
        (&["-e"], "-e: missing argument"),
        (&["-ve"], "-ve: missing argument"),
    ];
    for (argv, expected) in rows {
        let err = parse_test_args(argv).expect_err("popt refuses this command line");
        assert_eq!(
            err.to_string(),
            format!("error: rsync: {expected}\n"),
            "{argv:?}"
        );
    }
}

/// Every option popt converts to a number is refused with popt's line, so a
/// script that matches rsync's stderr sees the same text from oc.
///
/// upstream: options.c:670, 751, 782-785, 832, 834, 855, 863 and 864 are the
/// `POPT_ARG_INT` rows of `long_options[]`. popt/popt.c:1081-1096 reads the
/// value with `strtoll(val, &end, 0)` and answers `POPT_ERROR_BADNUMBER`
/// (text at popt.c:1652) for an unread tail; popt.c:1149-1152 answers
/// `POPT_ERROR_OVERFLOW` (popt.c:1654) outside `int`. `poptBadOption()`
/// (popt.c:1627) names the last token popt read: the option when the value is
/// joined to it, the value when it is a token of its own - whatever that
/// token looks like (popt.c:1392-1412), so `--port --verbose` names
/// `--verbose`. Each line was measured on rsync 3.5.2.
#[test]
fn popt_number_refusals_name_the_token_popt_read() {
    const BAD: &str = "invalid numeric value";
    const RANGE: &str = "number too large or too small";
    for option in [
        "--modify-window",
        "--max-delete",
        "--compress-level",
        "--zl",
        "--compress-threads",
        "--zt",
        "--timeout",
        "--contimeout",
        "--port",
        "--protocol",
        "--checksum-seed",
    ] {
        let rows: [(Vec<String>, String); 7] = [
            (
                vec![format!("{option}=abc")],
                format!("{option}=abc: {BAD}"),
            ),
            (vec![option.into(), "abc".into()], format!("abc: {BAD}")),
            (
                vec![option.into(), "--verbose".into()],
                format!("--verbose: {BAD}"),
            ),
            (
                vec![format!("{option}=99999999999")],
                format!("{option}=99999999999: {RANGE}"),
            ),
            (
                vec![format!("{option}=2147483648")],
                format!("{option}=2147483648: {RANGE}"),
            ),
            (
                vec![format!("{option}=-2147483649")],
                format!("{option}=-2147483649: {RANGE}"),
            ),
            (
                vec![format!("{option}=99999999999999999999999")],
                format!("{option}=99999999999999999999999: {RANGE}"),
            ),
        ];
        for (mut argv, expected) in rows {
            argv.extend(["src/".to_string(), "dst/".to_string()]);
            let err = parse_test_args(&argv).expect_err("popt refuses this number");
            assert_eq!(
                err.to_string(),
                format!("error: rsync: {expected}\n"),
                "{argv:?}"
            );
        }
    }
}

/// The spellings and the argv order popt's refusal depends on, each line
/// measured on rsync 3.5.2: trailing garbage, a bare `0x` or sign and a `9`
/// after an octal `0` are unread tails (`strtoll` base 0); `-@` is
/// `--modify-window` (options.c:670) and its token is the whole cluster; the
/// first refusal in command-line order is the one reported.
#[test]
fn popt_number_refusals_follow_strtoll_and_argv_order() {
    let rows: [(&[&str], &str); 15] = [
        (&["--port=12 "], "--port=12 : invalid numeric value"),
        (&["--port=12x"], "--port=12x: invalid numeric value"),
        (&["--port=1.5"], "--port=1.5: invalid numeric value"),
        (&["--port=0x"], "--port=0x: invalid numeric value"),
        (&["--port=-"], "--port=-: invalid numeric value"),
        (&["--port=09"], "--port=09: invalid numeric value"),
        (
            &["--checksum-seed=4294967295"],
            "--checksum-seed=4294967295: number too large or too small",
        ),
        (&["-@abc"], "-@abc: invalid numeric value"),
        (&["-@", "abc"], "abc: invalid numeric value"),
        (&["-@=abc"], "-@=abc: invalid numeric value"),
        (&["-v@abc"], "-v@abc: invalid numeric value"),
        (
            &["-@99999999999"],
            "-@99999999999: number too large or too small",
        ),
        (
            &["--port=abc", "--timeout=xyz"],
            "--port=abc: invalid numeric value",
        ),
        (
            &["--timeout=xyz", "--version=1"],
            "--timeout=xyz: invalid numeric value",
        ),
        (
            &["--version=1", "--timeout=xyz"],
            "--version=1: option does not take an argument",
        ),
    ];
    for (options, expected) in rows {
        let argv: Vec<&str> = options.iter().copied().chain(["src/", "dst/"]).collect();
        let err = parse_test_args(&argv).expect_err("popt refuses this command line");
        assert_eq!(
            err.to_string(),
            format!("error: rsync: {expected}\n"),
            "{argv:?}"
        );
    }
}

/// popt accepts every spelling `strtoll(val, &end, 0)` reads to the end
/// (popt/popt.c:1081-1096): leading whitespace, a sign, hex, octal and the
/// empty string, which is 0, and it takes the next token as the value even
/// when that token starts with a dash (popt.c:1392-1412). rsync 3.5.2 exits 0
/// for each spelling here. The parsers behind the option table see the number
/// popt stored.
#[test]
fn popt_number_spellings_are_read_as_popt_reads_them() {
    let parsed = parse_test_args([
        "--timeout=0x10",
        "--contimeout",
        " 12",
        "--max-delete=010",
        "--modify-window=+2",
        "--compress-level=",
        "--zt",
        "",
        "--checksum-seed=-0x7",
        "--protocol=0x1e",
        "src/",
        "dst/",
    ])
    .expect("popt accepts every spelling");
    assert_eq!(parsed.timeout, Some("16".into()));
    assert_eq!(parsed.contimeout, Some("12".into()));
    assert_eq!(parsed.max_delete, Some("8".into()));
    assert_eq!(parsed.modify_window, Some("2".into()));
    assert_eq!(parsed.compress_level, Some("0".into()));
    assert_eq!(parsed.compress_threads, Some("0".into()));
    assert_eq!(parsed.checksum_seed, Some(-7));
    assert_eq!(parsed.protocol, Some("30".into()));

    let parsed = parse_test_args(["--max-delete", "-5", "src/", "dst/"])
        .expect("a value that starts with a dash is still the value");
    assert_eq!(parsed.max_delete, Some("-5".into()));

    let rows: [(&[&str], &str); 4] = [
        (&["-@", "0x2"], "2"),
        (&["-@=2"], "2"),
        (&["-@="], "0"),
        (&["-v@", " 2"], "2"),
    ];
    for (options, expected) in rows {
        let argv: Vec<&str> = options.iter().copied().chain(["src/", "dst/"]).collect();
        let parsed = parse_test_args(&argv).expect("popt accepts every spelling");
        assert_eq!(parsed.modify_window, Some(expected.into()), "{argv:?}");
    }
}

/// A `--port` that popt accepts but that is not a TCP port is refused, so a
/// typo cannot silently dial a different port. This is a deliberate
/// difference from rsync 3.5.2: options.c:855 reads `--port` into an int that
/// nothing range-checks, main.c:1613-1614 replaces a negative port with the
/// default, and socket.c:395 passes any other value to getaddrinfo() in
/// decimal, where glibc keeps its low 16 bits (`--port=70000` dials 4464).
/// The refusal borrows popt's overflow text and names the token as typed.
#[test]
fn port_outside_u16_is_refused() {
    for (option, expected) in [
        ("--port=0x2261", 8801),
        ("--port=", 0),
        ("--port=0", 0),
        ("--port=65535", 65535),
    ] {
        let parsed = parse_test_args([option, "src/", "dst/"]).expect("the port is in range");
        assert_eq!(parsed.daemon_port, Some(expected), "{option}");
    }

    let rows: [(&[&str], &str); 6] = [
        (&["--port=70000"], "--port=70000"),
        (&["--port=65536"], "--port=65536"),
        (&["--port=0x10000"], "--port=0x10000"),
        (&["--port=-1"], "--port=-1"),
        (&["--port", "70000"], "70000"),
        (&["--port", "-5"], "-5"),
    ];
    for (options, token) in rows {
        let argv: Vec<&str> = options.iter().copied().chain(["src/", "dst/"]).collect();
        let err = parse_test_args(&argv).expect_err("the port is out of range");
        assert_eq!(
            err.to_string(),
            format!("error: rsync: {token}: number too large or too small\n"),
            "{argv:?}"
        );
    }
}

/// upstream: options.c:2350 uses `strlen(batch_name) > MAX_BATCH_NAME_LEN`, so a
/// name of exactly MAX_BATCH_NAME_LEN (256) bytes is the boundary and must be
/// accepted. This is observable behaviour a drop-in must not regress: rejecting
/// a legal name would break scripts that upstream rsync accepts.
#[test]
fn batch_name_at_max_len_accepted() {
    let name = "a".repeat(MAX_BATCH_NAME_LEN);
    let result = parse_test_args([
        format!("--write-batch={name}"),
        "src/".into(),
        "dst/".into(),
    ]);
    assert!(
        result.is_ok(),
        "batch name of exactly {MAX_BATCH_NAME_LEN} bytes must be accepted"
    );
}

/// upstream: options.c:2350-2355 rejects a batch name longer than
/// MAX_BATCH_NAME_LEN with the verbatim message
/// `the batch-file name must be 256 characters or less.` and exits
/// `RERR_SYNTAX` (1). The exact wording and the syntax exit code are both
/// observable output a drop-in must mirror byte-for-byte, so this test asserts
/// the message text and the `ValueValidation` kind (which
/// `clap_parse_error_exit_code` maps to 1, unlike the `--checksum-choice`
/// special case that maps to 4).
#[test]
fn batch_name_over_max_len_rejected_with_exact_message() {
    let name = "a".repeat(MAX_BATCH_NAME_LEN + 1);
    let err = parse_test_args([
        format!("--write-batch={name}"),
        "src/".into(),
        "dst/".into(),
    ])
    .expect_err("batch name over the cap must be rejected");
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    assert!(
        err.to_string()
            .contains("the batch-file name must be 256 characters or less."),
        "unexpected message: {err}"
    );
}

/// upstream: options.c:813-815 - `--write-batch`, `--only-write-batch`, and
/// `--read-batch` all set the same `batch_name`, so the length cap fires for
/// whichever one is present. `--read-batch` takes a dest-only operand.
#[test]
fn batch_name_cap_enforced_for_each_option() {
    let over = "a".repeat(MAX_BATCH_NAME_LEN + 1);
    let at = "a".repeat(MAX_BATCH_NAME_LEN);
    for (flag, extra) in [
        ("--write-batch", vec!["src/", "dst/"]),
        ("--only-write-batch", vec!["src/", "dst/"]),
        ("--read-batch", vec!["dst/"]),
    ] {
        let build = |name: &str| {
            let mut args = vec![format!("{flag}={name}")];
            args.extend(extra.iter().map(|s| (*s).to_string()));
            args
        };
        assert!(
            parse_test_args(build(&over)).is_err(),
            "{flag} name over the cap must be rejected"
        );
        assert!(
            parse_test_args(build(&at)).is_ok(),
            "{flag} name of exactly {MAX_BATCH_NAME_LEN} bytes must be accepted"
        );
    }
}

/// A local `--X -M--X` pairing of a FLAG option parses, with the `-M` payload
/// applying rather than colliding with the local occurrence.
///
/// upstream: options.c:3251-3258 appends `remote_options[]` after the
/// serialized local options in the child's argv, and popt has no
/// duplicate-occurrence error, so the child of a local transfer accepts the
/// repeat with the last occurrence winning. clap's "cannot be used multiple
/// times" rejection of the folded re-parse was oc-invented.
#[test]
fn remote_option_repeating_a_local_flag_is_accepted() {
    let parsed = parse_test_args(["--partial", "-M--partial", "src/", "dst/"])
        .expect("--partial -M--partial must parse on a local transfer");
    assert!(parsed.partial, "the flag must still be in effect");
}

/// A local `--X=a -M--X=b` pairing of a VALUE option parses, and the `-M`
/// payload wins: upstream's child sees the remote option LAST
/// (options.c:3185-3192), and popt's last-wins occurrence handling makes it
/// authoritative on the applying side.
#[test]
fn remote_option_repeating_a_local_value_option_last_wins() {
    let parsed = parse_test_args(["--block-size=700", "-M--block-size=1024", "src/", "dst/"])
        .expect("--block-size -M--block-size must parse on a local transfer");
    assert_eq!(
        parsed.block_size.as_deref(),
        Some(std::ffi::OsStr::new("1024")),
        "the -M payload is appended after the local occurrence and wins"
    );
}

/// Repeated `-M` values that both duplicate local options still parse; the
/// remote list is preserved verbatim for forwarding.
#[test]
fn repeated_remote_options_duplicating_local_options_are_accepted() {
    let parsed = parse_test_args([
        "--partial",
        "--stats",
        "-M--partial",
        "-M--stats",
        "src/",
        "dst/",
    ])
    .expect("repeated -M duplicates must parse on a local transfer");
    assert_eq!(
        parsed.remote_options,
        vec![
            std::ffi::OsString::from("--partial"),
            std::ffi::OsString::from("--stats"),
        ],
        "the -M payloads stay stored verbatim (options.c:1769-1777)"
    );
}

/// `-M--X` WITHOUT a local `--X` keeps applying on a local transfer (the
/// pre-existing fold behavior the duplicate fix must not disturb).
#[test]
fn remote_option_alone_still_applies_locally() {
    let parsed = parse_test_args(["-M--partial", "src/", "dst/"])
        .expect("-M--partial alone must parse on a local transfer");
    assert!(parsed.partial, "the folded -M value must be applied");
}

/// Class-level drift guard: NO long option in the clap table may report
/// clap's "cannot be used multiple times" for the local `--X -M--X` shape.
///
/// upstream: popt re-runs the option's `parse_arguments()` case on every
/// occurrence (no duplicate diagnostic exists), so the child of a local
/// transfer accepts every such repeat; any other rejection (conflicts,
/// invalid values, mode checks) is allowed here because upstream has those
/// too. Iterating the live option table keeps newly added options inside the
/// invariant.
#[test]
fn no_long_option_rejects_its_own_remote_option_duplicate() {
    let command = crate::frontend::command_builder::clap_command("rsync");
    for arg in command.get_arguments() {
        let Some(long) = arg.get_long() else {
            continue;
        };
        let spelling = match arg.get_action() {
            clap::ArgAction::SetTrue | clap::ArgAction::SetFalse => format!("--{long}"),
            clap::ArgAction::Set => format!("--{long}=1"),
            _ => continue, // Count/Append accept repeats by construction.
        };
        let forwarded = format!("-M{spelling}");
        let result = parse_test_args([spelling.as_str(), forwarded.as_str(), "src/", "dst/"]);
        if let Err(error) = result {
            let text = error.to_string();
            assert!(
                !text.contains("cannot be used multiple times"),
                "--{long}: local + -M duplicate must not be a clap \
                 duplicate-occurrence error: {text}"
            );
        }
    }
}

/// A plainly repeated flag (`--X --X`, no `-M` involved) parses on the
/// primary command.
///
/// upstream: popt has no duplicate-occurrence diagnostic - options.c:1526
/// re-runs the option's case per occurrence - so `rsync --partial --partial`
/// exits 0. clap's "cannot be used multiple times" rejection was oc-invented.
#[test]
fn plain_duplicate_flag_is_accepted() {
    let parsed = parse_test_args(["--partial", "--partial", "src/", "dst/"])
        .expect("--partial --partial must parse like popt");
    assert!(parsed.partial, "the repeated flag must still be in effect");
}

/// A plainly repeated VALUE option resolves to the LAST value, in both
/// orders, mirroring popt's occurrence loop. Oracle: rsync 3.5.0
/// `--debug=deltasum2` reports `blength=1024` for `--block-size=700
/// --block-size=1024` and `blength=700` for the reverse.
#[test]
fn plain_duplicate_value_option_last_wins() {
    let parsed = parse_test_args(["--block-size=700", "--block-size=1024", "src/", "dst/"])
        .expect("repeated --block-size must parse like popt");
    assert_eq!(
        parsed.block_size.as_deref(),
        Some(std::ffi::OsStr::new("1024")),
        "the last occurrence must win"
    );
    let parsed = parse_test_args(["--block-size=1024", "--block-size=700", "src/", "dst/"])
        .expect("repeated --block-size must parse like popt");
    assert_eq!(
        parsed.block_size.as_deref(),
        Some(std::ffi::OsStr::new("700")),
        "the last occurrence must win in the reverse order too"
    );
}

/// `--max-size` repeats resolve to the last value in both orders. Oracle:
/// rsync 3.5.0 `-rn -v --max-size=1 --max-size=1M` lists a 1000-byte file
/// (last 1M wins) and the reverse order skips it (last 1 wins).
#[test]
fn plain_duplicate_max_size_last_wins() {
    let parsed = parse_test_args(["--max-size=1", "--max-size=1M", "src/", "dst/"])
        .expect("repeated --max-size must parse like popt");
    assert_eq!(parsed.max_size.as_deref(), Some(std::ffi::OsStr::new("1M")));
    let parsed = parse_test_args(["--max-size=1M", "--max-size=1", "src/", "dst/"])
        .expect("repeated --max-size must parse like popt");
    assert_eq!(parsed.max_size.as_deref(), Some(std::ffi::OsStr::new("1")));
}

/// `--timeout` repeats parse and keep the last value (rsync 3.5.0 accepts
/// `--timeout=99 --timeout=7` with exit 0).
#[test]
fn plain_duplicate_timeout_last_wins() {
    let parsed = parse_test_args(["--timeout=99", "--timeout=7", "src/", "dst/"])
        .expect("repeated --timeout must parse like popt");
    assert_eq!(parsed.timeout.as_deref(), Some(std::ffi::OsStr::new("7")));
}

/// Declared `--X`/`--no-X` override pairs keep their LAST-WINS relationship
/// after the duplicate relaxation: the self-override is appended to the
/// pair's declared `overrides_with`, never substituted for it.
#[test]
fn no_x_pair_override_survives_duplicate_relaxation() {
    let parsed = parse_test_args(["--recursive", "--no-recursive", "src/", "dst/"])
        .expect("--recursive --no-recursive must parse");
    assert!(!parsed.recursive, "the later --no-recursive must win");
    let parsed = parse_test_args(["--no-recursive", "--recursive", "src/", "dst/"])
        .expect("--no-recursive --recursive must parse");
    assert!(parsed.recursive, "the later --recursive must win");
}

/// Count actions still ACCUMULATE across repeats - the last-wins
/// self-override must not touch them.
#[test]
fn count_actions_still_accumulate_across_repeats() {
    let parsed = parse_test_args(["-v", "-v", "src/", "dst/"]).expect("repeated -v must parse");
    assert_eq!(parsed.verbosity, 2, "-v -v must still count to 2");
    let parsed = parse_test_args(["--old-args", "--old-args", "src/", "dst/"])
        .expect("repeated --old-args must parse");
    assert_eq!(
        parsed.old_args,
        Some(2),
        "--old-args --old-args must still reach level 2 (options.c:1648)"
    );
}

/// Class-level drift guard: NO long option in the clap table may report
/// clap's "cannot be used multiple times" for the plain `--X --X` shape.
///
/// upstream: the rsync 3.5.0 binary contains no such diagnostic at all -
/// popt re-runs the option's `parse_arguments()` case per occurrence
/// (options.c:1508), so every plain repeat is accepted with the last value
/// winning. Any other rejection (conflicts, invalid values, mode checks) is
/// allowed here because upstream has those too. Iterating the live option
/// table keeps newly added options inside the invariant.
#[test]
fn no_long_option_rejects_its_own_plain_duplicate() {
    let command = crate::frontend::command_builder::clap_command("rsync");
    for arg in command.get_arguments() {
        let Some(long) = arg.get_long() else {
            continue;
        };
        let spelling = match arg.get_action() {
            clap::ArgAction::SetTrue | clap::ArgAction::SetFalse => format!("--{long}"),
            clap::ArgAction::Set => format!("--{long}=1"),
            _ => continue, // Count/Append accept repeats by construction.
        };
        let result = parse_test_args([spelling.as_str(), spelling.as_str(), "src/", "dst/"]);
        if let Err(error) = result {
            let text = error.to_string();
            assert!(
                !text.contains("cannot be used multiple times"),
                "--{long}: a plain duplicate must not be a clap \
                 duplicate-occurrence error: {text}"
            );
        }
    }
}

/// The reorder-buffer spill flags were oc-only and never consumed, so they
/// were removed. Like any unrecognised option they must reach the operand
/// list and be refused there with the popt wording, instead of being
/// silently accepted.
// upstream: options.c long_options[] has no spill option.
#[test]
fn removed_spill_options_are_rejected_as_unknown() {
    for flag in [
        "--spill-threshold-bytes=1M",
        "--spill-dir=/tmp/x",
        "--no-spill",
    ] {
        let parsed = parse_test_args([flag, "src/", "dst/"]).expect("parse");
        assert!(
            parsed.remainder.contains(&std::ffi::OsString::from(flag)),
            "{flag} must be left over as an unknown option"
        );
        let refused = crate::frontend::execution::extract_operands(parsed.remainder)
            .expect_err("removed spill option must be refused");
        assert_eq!(
            refused.refusal_line("rsync"),
            format!("rsync: {flag}: unknown option")
        );
    }
}
