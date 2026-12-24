//! Tests for option combinations that enable or override related flags.
//!
//! Validates implicit flag activation and override behavior matching
//! upstream rsync semantics.

use cli::test_utils::parse_args;

#[test]
fn test_backup_flag_alone() {
    let args = parse_args(["oc-rsync", "--backup", "src", "dest"]).unwrap();
    assert!(args.backup, "--backup flag should enable backup mode");
    assert_eq!(args.backup_dir, None);
    assert_eq!(args.backup_suffix, None);
}

#[test]
fn test_backup_dir_implies_backup() {
    let args = parse_args(["oc-rsync", "--backup-dir=/backups", "src", "dest"]).unwrap();
    assert!(
        args.backup,
        "--backup-dir should implicitly enable backup mode"
    );
    assert_eq!(args.backup_dir, Some("/backups".into()));
}

#[test]
fn test_backup_suffix_does_not_imply_backup() {
    // upstream: options.c:2502-2513 - `--suffix` sets the suffix string but does
    // not enable backups; only `--backup`/`--backup-dir` do.
    let args = parse_args(["oc-rsync", "--suffix=.bak", "src", "dest"]).unwrap();
    assert!(
        !args.backup,
        "--suffix must not implicitly enable backup mode"
    );
    assert_eq!(args.backup_suffix, Some(".bak".into()));
}

#[test]
fn test_backup_dir_and_suffix_together() {
    let args = parse_args(["oc-rsync", "--backup-dir=/tmp", "--suffix=~", "src", "dest"]).unwrap();
    assert!(args.backup);
    assert_eq!(args.backup_dir, Some("/tmp".into()));
    assert_eq!(args.backup_suffix, Some("~".into()));
}

#[test]
fn test_no_backup_options() {
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert!(!args.backup, "Backup should be disabled by default");
    assert_eq!(args.backup_dir, None);
    assert_eq!(args.backup_suffix, None);
}

#[test]
fn test_compress_flag_alone() {
    let args = parse_args(["oc-rsync", "--compress", "src", "dest"]).unwrap();
    assert!(args.compress, "--compress should enable compression");
    assert!(!args.no_compress);
}

#[test]
fn test_no_compress_flag_alone() {
    let args = parse_args(["oc-rsync", "--no-compress", "src", "dest"]).unwrap();
    assert!(!args.compress, "--no-compress should disable compression");
    assert!(args.no_compress);
}

#[test]
fn test_compress_level_overrides_no_compress() {
    let args = parse_args([
        "oc-rsync",
        "--no-compress",
        "--compress-level=6",
        "src",
        "dest",
    ])
    .unwrap();
    assert!(
        args.compress,
        "--compress-level should override --no-compress"
    );
    assert_eq!(args.compress_level, Some("6".into()));
}

#[test]
fn test_compress_level_enables_compression() {
    let args = parse_args(["oc-rsync", "--compress-level=9", "src", "dest"]).unwrap();
    assert!(
        args.compress,
        "--compress-level should implicitly enable compression"
    );
    assert_eq!(args.compress_level, Some("9".into()));
}

#[test]
fn test_compress_level_zero_disables_compression() {
    let args = parse_args(["oc-rsync", "--compress-level=0", "src", "dest"]).unwrap();
    assert!(
        !args.compress,
        "--compress-level=0 should disable compression"
    );
    assert_eq!(args.compress_level, Some("0".into()));
}

#[test]
fn test_checksum_choice_none_parses() {
    // upstream: checksum.c:63 lists `none` as a valid checksum-choice name.
    let args = parse_args(["oc-rsync", "--checksum-choice=none", "src", "dest"]).unwrap();
    let choice = args.checksum_choice.expect("checksum_choice must be set");
    assert!(
        choice.transfer_is_none(),
        "--checksum-choice=none should select the none transfer algorithm"
    );
}

#[test]
fn test_checksum_choice_none_via_cc_alias() {
    let args = parse_args(["oc-rsync", "--cc=none", "src", "dest"]).unwrap();
    let choice = args.checksum_choice.expect("checksum_choice must be set");
    assert!(choice.transfer_is_none());
}

#[test]
fn test_no_compression_by_default() {
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert!(!args.compress, "Compression should be disabled by default");
    assert!(!args.no_compress);
    assert_eq!(args.compress_level, None);
}

#[test]
fn test_partial_flag_alone() {
    let args = parse_args(["oc-rsync", "--partial", "src", "dest"]).unwrap();
    assert!(args.partial, "--partial flag should enable partial mode");
    assert_eq!(args.partial_dir, None);
}

#[test]
fn test_partial_dir_implies_partial() {
    let args = parse_args(["oc-rsync", "--partial-dir=/tmp/.rsync", "src", "dest"]).unwrap();
    assert!(
        args.partial,
        "--partial-dir should implicitly enable partial mode"
    );
    assert_eq!(args.partial_dir, Some("/tmp/.rsync".into()));
}

#[test]
fn test_no_partial_disables_partial() {
    let args = parse_args(["oc-rsync", "--partial", "--no-partial", "src", "dest"]).unwrap();
    assert!(!args.partial, "--no-partial should override --partial");
}

/// The last of `--partial`, `-P` and `--no-partial` decides, `--no-progress`
/// has no say, and any partial directory turns partial mode on.
///
/// upstream: options.c:787-791, :1765-1773, :2630-2667. The kept files of
/// rsync 3.5.2 after an interrupt follow this table.
#[test]
fn test_partial_mode_and_directory_by_option_order() {
    for (options, partial, directory) in [
        (&["-P", "--no-progress"][..], true, None),
        (&["--no-progress", "-P"], true, None),
        (&["-P", "--no-partial"], false, None),
        (&["--no-partial", "-P"], true, None),
        (&["--no-partial", "--partial"], true, None),
        (&["-P", "--partial", "--no-partial"], false, None),
        (&["--partial-dir=."], true, None),
        (&["--partial-dir="], true, None),
        (&["--partial-dir=x/.."], true, None),
        (&["--partial-dir=.", "--no-partial"], true, None),
        (&["--partial-dir=p", "--no-partial"], true, Some("p")),
        (&["--no-partial", "--partial-dir=p"], true, Some("p")),
        (&["--inplace", "--partial"], false, None),
        (&["--partial", "--append"], false, None),
        (&["-P", "--write-devices"], false, None),
        (&["--partial", "--no-inplace"], true, None),
    ] {
        let argv = ["oc-rsync"]
            .into_iter()
            .chain(options.iter().copied())
            .chain(["src", "dest"]);
        let args = parse_args(argv).unwrap();
        assert_eq!(args.partial, partial, "partial mode of {options:?}");
        assert_eq!(
            args.partial_dir,
            directory.map(Into::into),
            "partial directory of {options:?}"
        );
    }
}

#[test]
fn test_partial_disabled_by_default() {
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert!(!args.partial, "Partial mode should be disabled by default");
    assert_eq!(args.partial_dir, None);
}

#[test]
fn test_open_noatime_flag_alone() {
    let args = parse_args(["oc-rsync", "--open-noatime", "src", "dest"]).unwrap();
    assert!(args.open_noatime, "--open-noatime should be enabled");
    assert!(!args.no_open_noatime);
}

#[test]
fn test_no_open_noatime_overrides() {
    let args = parse_args([
        "oc-rsync",
        "--open-noatime",
        "--no-open-noatime",
        "src",
        "dest",
    ])
    .unwrap();
    assert!(
        !args.open_noatime,
        "--no-open-noatime should override --open-noatime"
    );
    assert!(args.no_open_noatime);
}

#[test]
fn test_open_noatime_disabled_by_default() {
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert!(
        !args.open_noatime,
        "open-noatime should be disabled by default"
    );
    assert!(!args.no_open_noatime);
}
