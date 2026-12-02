//! Option-parsing/interaction parity with upstream rsync 3.5.1 (`options.c`).
//!
//! Each test pins an upstream validation or interaction rule so that oc-rsync
//! rejects, clamps, or accepts option combinations byte-for-byte the way the
//! reference implementation does.

use cli::test_utils::parse_args;
use core::client::DeleteMode;

// upstream: options.c:2363-2366,2341-2355 - `--max-delete` only caps the count
// and must never enable deletion. Promoting it silently deletes extraneous
// destination files (data loss).
#[test]
fn max_delete_alone_does_not_enable_deletion() {
    let args = parse_args(["oc-rsync", "--max-delete=5", "--dirs", "src", "dest"]).unwrap();
    assert_eq!(args.delete_mode, DeleteMode::Disabled);
    assert_eq!(args.max_delete, Some("5".into()));
}

// With an explicit `--delete`, the cap is retained alongside the enabled mode.
#[test]
fn max_delete_with_delete_caps_and_enables() {
    let args = parse_args([
        "oc-rsync",
        "--delete",
        "--max-delete=5",
        "--dirs",
        "src",
        "dest",
    ])
    .unwrap();
    assert_eq!(args.delete_mode, DeleteMode::DuringDefault);
    assert_eq!(args.max_delete, Some("5".into()));
}

// upstream: options.c:2363-2366 - a negative `--max-delete` is clamped to a 0
// cap and parsing continues; it is not an error and does not enable deletion.
#[test]
fn negative_max_delete_is_accepted_and_does_not_enable_deletion() {
    let args = parse_args(["oc-rsync", "--max-delete=-1", "--dirs", "src", "dest"]).unwrap();
    assert_eq!(args.delete_mode, DeleteMode::Disabled);
    assert_eq!(args.max_delete, Some("-1".into()));
}

// upstream: options.c:739-740,2336 - `--delete-during`/`--del` and
// `--delete-delay` share the single `delete_during` term, so combining them is
// NOT a conflict.
#[test]
fn delete_during_and_delay_share_a_when_term() {
    let result = parse_args([
        "oc-rsync",
        "--dirs",
        "--del",
        "--delete-delay",
        "src",
        "dest",
    ]);
    assert!(result.is_ok(), "unexpected error: {:?}", result.err());
}

// upstream: options.c:2391-2395 - distinct WHEN phases conflict with the exact
// wording below.
#[test]
fn multiple_delete_when_phases_use_upstream_wording() {
    let err = parse_args([
        "oc-rsync",
        "--delete-before",
        "--delete-after",
        "--dirs",
        "src",
        "dest",
    ])
    .unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    assert!(
        err.to_string()
            .contains("You may not combine multiple --delete-WHEN options."),
        "wrong wording: {err}"
    );
}

// upstream: options.c:2368-2384,2356-2360 - `--delete` needs a resolved
// xfer_dirs. `--files-from` sets xfer_dirs=1, so `--delete --files-from` is
// permitted even without `-r`/`-d`.
#[test]
fn delete_with_files_from_is_permitted_without_recursive() {
    let result = parse_args([
        "oc-rsync",
        "--delete",
        "--files-from=list.txt",
        "src",
        "dest",
    ]);
    assert!(result.is_ok(), "unexpected error: {:?}", result.err());
}

// upstream: options.c:2383-2384 - `--list-only` also resolves xfer_dirs, permitting
// `--delete` without `-r`/`-d`.
#[test]
fn delete_with_list_only_is_permitted_without_recursive() {
    let result = parse_args(["oc-rsync", "--delete", "--list-only", "src"]);
    assert!(result.is_ok(), "unexpected error: {:?}", result.err());
}

// upstream: options.c:2411-2415 - without `-r`/`-d` (and no files-from/list-only
// to resolve xfer_dirs), `--delete` is rejected. option_error() (options.c:933)
// prints the cause after the program name, so the prefix is part of the line.
#[test]
fn delete_without_dirs_is_rejected() {
    let err = parse_args(["oc-rsync", "--delete", "src", "dest"]).unwrap_err();
    assert!(
        err.to_string().contains(
            "oc-rsync: --delete does not work without --recursive (-r) or --dirs (-d).\n"
        ),
        "wrong wording: {err}"
    );
}

// upstream: options.c:2291-2295 - `--fake-super` conflicts with `-XX`.
#[test]
fn fake_super_conflicts_with_double_x() {
    let err = parse_args(["oc-rsync", "--fake-super", "-XX", "src", "dest"]).unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    assert!(
        err.to_string().contains("--fake-super conflicts with -XX"),
        "wrong wording: {err}"
    );
}

// A single `-X` with `--fake-super` is fine.
#[test]
fn fake_super_with_single_x_is_accepted() {
    let result = parse_args(["oc-rsync", "--fake-super", "-X", "src", "dest"]);
    assert!(result.is_ok(), "unexpected error: {:?}", result.err());
}

// upstream: options.c:2323-2327 - `--read-batch` with `--files-from` is an error.
#[test]
fn read_batch_conflicts_with_files_from() {
    let err = parse_args([
        "oc-rsync",
        "--read-batch=b",
        "--files-from=list.txt",
        "src",
        "dest",
    ])
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("--read-batch cannot be used with --files-from"),
        "wrong wording: {err}"
    );
}

// upstream: options.c:2328-2349 - `--read-batch` with `--remove-source-files`.
#[test]
fn read_batch_conflicts_with_remove_source_files() {
    let err = parse_args([
        "oc-rsync",
        "--read-batch=b",
        "--remove-source-files",
        "src",
        "dest",
    ])
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("--read-batch cannot be used with --remove-source-files"),
        "wrong wording: {err}"
    );
}

// upstream: options.c:2350-2355 - a batch-file name longer than
// MAX_BATCH_NAME_LEN (options.c:231 = 256) is rejected verbatim and
// exits RERR_SYNTAX (1). A name of exactly 256 bytes is the boundary and must
// be accepted (the check is `strlen(batch_name) > MAX_BATCH_NAME_LEN`).
#[test]
fn write_batch_name_length_cap_matches_upstream() {
    let at = "a".repeat(256);
    parse_args(["oc-rsync", &format!("--write-batch={at}"), "src", "dest"])
        .expect("256-byte batch name must be accepted");

    let over = "a".repeat(257);
    let err =
        parse_args(["oc-rsync", &format!("--write-batch={over}"), "src", "dest"]).unwrap_err();
    assert!(
        err.to_string()
            .contains("the batch-file name must be 256 characters or less."),
        "wrong wording: {err}"
    );
}

// upstream: options.c:2505-2510 - a `--suffix` containing a slash is rejected,
// printed through option_error() with the program-name prefix.
#[test]
fn suffix_with_slash_is_rejected() {
    let err = parse_args(["oc-rsync", "--suffix=a/b", "src", "dest"]).unwrap_err();
    assert!(
        err.to_string()
            .contains("oc-rsync: --suffix cannot contain slashes: a/b\n"),
        "wrong wording: {err}"
    );
}

// upstream: options.c:2536-2541 - an empty `--suffix` without `--backup-dir`.
#[test]
fn empty_suffix_without_backup_dir_is_rejected() {
    let err = parse_args(["oc-rsync", "--suffix=", "src", "dest"]).unwrap_err();
    assert!(
        err.to_string()
            .contains("--suffix cannot be empty without a --backup-dir"),
        "wrong wording: {err}"
    );
}

// An empty `--suffix` paired with `--backup-dir` is valid.
#[test]
fn empty_suffix_with_backup_dir_is_accepted() {
    let result = parse_args(["oc-rsync", "--suffix=", "--backup-dir=bak", "src", "dest"]);
    assert!(result.is_ok(), "unexpected error: {:?}", result.err());
}

// upstream: options.c:2502-2513 - `--suffix` alone does not enable backups.
#[test]
fn suffix_alone_does_not_enable_backup() {
    let args = parse_args(["oc-rsync", "--suffix=.bak", "src", "dest"]).unwrap();
    assert!(!args.backup, "--suffix must not imply --backup");
    assert_eq!(args.backup_suffix, Some(".bak".into()));
}

// upstream: options.c:2514-2527,2536-2540 - "./" pairs and a lone "." are
// stripped from --backup-dir; an empty result is the destination itself and,
// with the "" default suffix, is refused with this exact text.
#[test]
fn backup_dir_naming_the_destination_is_refused() {
    for spelling in [".", "./", "././", "./.", ""] {
        let arg = format!("--backup-dir={spelling}");
        let err = parse_args(["oc-rsync", arg.as_str(), "src", "dest"]).unwrap_err();
        assert!(
            err.to_string()
                .contains("--suffix cannot be empty when --backup-dir is the same as the dest dir"),
            "{arg}: wrong wording: {err}"
        );
    }
}

// upstream: options.c:2525-2527 - with a non-empty suffix the destination-named
// backup dir is dropped while --backup stays on (make_backups = 1).
#[test]
fn backup_dir_naming_the_destination_with_a_suffix_drops_the_dir() {
    let args = parse_args(["oc-rsync", "--backup-dir=./.", "--suffix=~", "src", "dest"]).unwrap();
    assert!(args.backup);
    assert_eq!(args.backup_dir, None);
    assert_eq!(args.backup_suffix, Some("~".into()));
}

// upstream: options.c:2514-2517 - only the leading "./" pairs and a trailing
// lone "." are removed. ".//" therefore becomes "/", which rsync 3.5.2 then
// uses as an absolute backup dir (measured: exit 11 for a non-root user).
#[test]
fn backup_dir_keeps_what_follows_the_dot_prefix() {
    let cases = [
        ("././b", "b"),
        ("./b/./c", "b/./c"),
        ("b/.", "b/."),
        (".//", "/"),
    ];
    for (given, kept) in cases {
        let arg = format!("--backup-dir={given}");
        let args = parse_args(["oc-rsync", arg.as_str(), "src", "dest"]).unwrap();
        assert_eq!(args.backup_dir, Some(kept.into()), "{arg}");
    }
}

// The strip keeps non-UTF-8 bytes after the prefix verbatim.
#[cfg(unix)]
#[test]
fn backup_dir_dot_prefix_strip_keeps_non_utf8_bytes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let arg = OsStr::from_bytes(b"--backup-dir=./b\xff");
    let args = parse_args([
        OsStr::new("oc-rsync"),
        arg,
        OsStr::new("src"),
        OsStr::new("dest"),
    ])
    .unwrap();
    assert_eq!(
        args.backup_dir.as_deref().map(OsStrExt::as_bytes),
        Some(&b"b\xff"[..])
    );
}
