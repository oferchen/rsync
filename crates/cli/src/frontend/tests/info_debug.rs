use super::common::*;
use super::*;

#[cfg(unix)]
#[test]
fn info_progress2_enables_progress_output() {
    use std::os::unix::fs::FileTypeExt;

    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("info-fifo.in");
    mkfifo_for_tests(&source, 0o600).expect("mkfifo");

    let destination = tmp.path().join("info-fifo.out");
    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--info=progress2"),
        OsString::from("--specials"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("progress output is UTF-8");
    assert!(!rendered.contains("info-fifo.in"));
    assert!(rendered.contains("to-chk=0/1"));
    assert!(rendered.contains("0B/s"));

    let metadata = std::fs::symlink_metadata(&destination).expect("stat destination");
    assert!(metadata.file_type().is_fifo());
}

#[test]
fn info_none_disables_progress_output() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("info-none.txt");
    let destination = tmp.path().join("info-none.out");
    std::fs::write(&source, b"payload").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--progress"),
        OsString::from("--info=none"),
        source.into_os_string(),
        destination.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    assert!(!rendered.contains("to-chk"));
    assert!(rendered.trim().is_empty());
}

#[test]
fn progress_implies_name_shows_directory_names() {
    let tmp = test_support::create_tempdir();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("sub")).expect("mkdir");
    std::fs::write(src.join("sub/f.txt"), b"hi").expect("write source");
    let dst = tmp.path().join("dst");

    let mut src_arg = src.into_os_string();
    src_arg.push("/");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--progress"),
        OsString::from("-r"),
        src_arg,
        dst.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    // upstream options.c:2566-2570: the `--progress`/`-P` flag sets do_progress,
    // which bumps NAME to 1, so created directories print their name line even
    // without `-v`. `--info=progress2` (Overall) does NOT set do_progress and
    // stays name-free (info_progress2_enables_progress_output).
    assert!(
        rendered.contains("sub/"),
        "bare --progress should print directory name line: {rendered:?}"
    );
}

#[test]
fn info_help_lists_supported_flags() {
    let (code, stdout, stderr) = run_with_args([OsStr::new(RSYNC), OsStr::new("--info=help")]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, INFO_HELP_TEXT.as_bytes());
}

#[test]
fn debug_help_lists_supported_flags() {
    let (code, stdout, stderr) = run_with_args([OsStr::new(RSYNC), OsStr::new("--debug=help")]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    assert_eq!(stdout, DEBUG_HELP_TEXT.as_bytes());
}

#[test]
fn info_rejects_unknown_flag() {
    let (code, stdout, stderr) = run_with_args([OsStr::new(RSYNC), OsStr::new("--info=unknown")]);

    assert_eq!(code, 1);
    assert!(stdout.is_empty());
    let rendered = String::from_utf8(stderr).expect("stderr utf8");
    // upstream: options.c:484-487 - a bare rprintf(FERROR) with no program-name
    // prefix, then exit_cleanup(RERR_SYNTAX) prints the trailer on its own line.
    let mut lines = rendered.lines();
    assert_eq!(
        lines.next(),
        Some(r#"Unknown --info item: "unknown""#),
        "got: {rendered}"
    );
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("rsync error: syntax or usage error (code 1)")),
        "got: {rendered}"
    );
}

#[test]
fn info_accepts_comma_separated_tokens() {
    let flags = vec![OsString::from("progress,name2,stats")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert!(matches!(settings.progress, ProgressSetting::PerFile));
    assert_eq!(settings.name, Some(NameOutputLevel::UpdatedAndUnchanged));
    assert_eq!(settings.stats, Some(1));
}

#[test]
fn info_backup_flag_parsing() {
    let flags = vec![OsString::from("backup")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.backup, Some(1));

    let flags = vec![OsString::from("backup0")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.backup, Some(0));

    // `nobackup` is not an upstream word; `backup0` above is the silencer.
    let _ = parse_info_flags(&[OsString::from("nobackup")])
        .expect_err("a negation prefix is not an upstream info word");
}

#[test]
fn info_flist_levels() {
    let flags = vec![OsString::from("flist")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(1));

    let flags = vec![OsString::from("flist2")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(2));

    // upstream clamps to MAX_OUT_LEVEL rather than rejecting an over-range level.
    let flags = vec![OsString::from("flist3")];
    let settings = parse_info_flags(&flags).expect("an over-range level is clamped, not rejected");
    assert_eq!(settings.flist, Some(3));
}

#[test]
fn info_stats_levels() {
    let flags = vec![OsString::from("stats")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(1));

    let flags = vec![OsString::from("stats2")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(2));

    let flags = vec![OsString::from("stats3")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(3));

    let flags = vec![OsString::from("stats4")];
    let settings = parse_info_flags(&flags).expect("an over-range level is clamped, not rejected");
    assert_eq!(settings.stats, Some(4));

    // MAX_OUT_LEVEL is the ceiling: anything above it lands on 4.
    let flags = vec![OsString::from("stats9")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(4));
}

#[test]
fn info_negation_prefixes_are_rejected() {
    // upstream: options.c parse_output_words - `no<word>` / `-<word>` are
    // unknown names and exit RERR_SYNTAX; `<word>0` is the portable silencer.
    for token in ["nodel", "-skip"] {
        let _ = parse_info_flags(&[OsString::from(token)])
            .expect_err("a negation prefix is not an upstream info word");
    }

    let settings = parse_info_flags(&[OsString::from("copy0")]).expect("flags parse");
    assert_eq!(settings.copy, Some(0));
}

#[test]
fn info_skips_empty_segments() {
    // upstream: options.c parse_output_words does `if (!len) continue;`, so an
    // empty item is skipped and the surrounding words still apply.
    let flags = vec![OsString::from("progress,,stats")];
    let settings = parse_info_flags(&flags).expect("an empty item is skipped, not an error");
    assert_eq!(settings.progress, ProgressSetting::PerFile);
    assert_eq!(settings.stats, Some(1));
}

#[test]
fn debug_accepts_comma_separated_tokens() {
    let flags = vec![OsString::from("io,proto")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert!(!settings.help_requested);
    assert_eq!(settings.io, Some(1));
    assert_eq!(settings.proto, Some(1));
}

#[test]
fn debug_accepts_oc_accelerated_io_categories() {
    let flags = vec![OsString::from("iouring,clone,sockopt,iocp")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.iouring, Some(1));
    assert_eq!(settings.clone, Some(1));
    assert_eq!(settings.sockopt, Some(1));
    assert_eq!(settings.iocp, Some(1));

    // Case-insensitive parsing mirrors upstream parse_output_words().
    let flags = vec![OsString::from("IOURING,CLONE")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.iouring, Some(1));
    assert_eq!(settings.clone, Some(1));
}

#[test]
fn debug_all_includes_oc_accelerated_io_categories() {
    let flags = vec![OsString::from("all")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.iouring, Some(1));
    assert_eq!(settings.clone, Some(1));
    assert_eq!(settings.sockopt, Some(1));
    assert_eq!(settings.iocp, Some(1));
}

#[test]
fn debug_flist_levels() {
    let flags = vec![OsString::from("flist")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(1));

    let flags = vec![OsString::from("flist2")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(2));

    let flags = vec![OsString::from("flist4")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(4));

    // upstream: options.c:464-465 - levels above MAX_OUT_LEVEL (4) are clamped, not rejected
    let flags = vec![OsString::from("flist5")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(4));
}

#[test]
fn debug_io_levels() {
    let flags = vec![OsString::from("io")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.io, Some(1));

    let flags = vec![OsString::from("io3")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.io, Some(3));

    let flags = vec![OsString::from("io4")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.io, Some(4));

    // upstream: options.c:464-465 - levels above MAX_OUT_LEVEL (4) are clamped, not rejected
    let flags = vec![OsString::from("io5")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.io, Some(4));
}

#[test]
fn debug_negation_prefixes_are_rejected() {
    for token in ["nodel", "-filter"] {
        let _ = parse_debug_flags(&[OsString::from(token)])
            .expect_err("a negation prefix is not an upstream debug word");
    }

    let settings = parse_debug_flags(&[OsString::from("recv0")]).expect("flags parse");
    assert_eq!(settings.recv, Some(0));
}

#[test]
fn debug_all_and_none() {
    let flags = vec![OsString::from("all")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.io, Some(1));
    assert_eq!(settings.proto, Some(1));
    assert_eq!(settings.flist, Some(1));

    let flags = vec![OsString::from("none")];
    let settings = parse_debug_flags(&flags).expect("flags parse");
    assert_eq!(settings.io, Some(0));
    assert_eq!(settings.proto, Some(0));
    assert_eq!(settings.flist, Some(0));
}

#[test]
fn debug_skips_empty_segments() {
    let flags = vec![OsString::from("deltasum,,io")];
    let settings = parse_debug_flags(&flags).expect("an empty item is skipped, not an error");
    assert_eq!(settings.deltasum, Some(1));
    assert_eq!(settings.io, Some(1));
}

#[test]
fn info_name_emits_filenames_without_verbose() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("name.txt");
    let destination = tmp.path().join("name.out");
    std::fs::write(&source, b"name-info").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--info=name"),
        source.into_os_string(),
        destination.clone().into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    assert!(rendered.contains("name.txt"));
    // upstream: main.c:466-475 output_summary - the `sent ... total size`
    // trailer prints only under `--stats` or `-v` (INFO_GTE(STATS, 1)).
    // `--info=name` sets INFO_NAME alone, so the trailer is absent; verified
    // against rsync 3.4.4 which emits just the filename line.
    assert!(!rendered.contains("sent"));
    assert_eq!(
        std::fs::read(destination).expect("read destination"),
        b"name-info"
    );
}

#[test]
fn info_name0_suppresses_verbose_output() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("quiet.txt");
    let destination = tmp.path().join("quiet.out");
    std::fs::write(&source, b"quiet").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-v"),
        OsString::from("--info=name0"),
        source.into_os_string(),
        destination.into_os_string(),
    ]);

    assert_eq!(code, 0);
    if cfg!(unix) {
        assert!(
            stderr.is_empty(),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    assert!(!rendered.contains("quiet.txt"));
    assert!(rendered.contains("sent"));
}

#[test]
fn info_flist0_suppresses_incremental_banner_at_verbose() {
    // upstream: flist.c:2775 gates "sending incremental file list" on
    // `inc_recurse && INFO_GTE(FLIST, 1) && !am_server`. `-v` raises FLIST to 1
    // (options.c info_verbosity[1]), so the banner normally prints; a following
    // `--info=flist0` drops FLIST back to 0 and must suppress the banner even
    // though `-v` is still in effect. The `created directory` notice and the
    // name listing stay because they are gated on the NAME category, which `-v`
    // leaves at 1 - proving the gate is per-category, not a raw verbose level.
    let tmp = test_support::create_tempdir();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("sub")).expect("mkdir");
    std::fs::write(src.join("sub/f.txt"), b"hi").expect("write source");
    let dst = tmp.path().join("dst");

    let mut src_arg = src.into_os_string();
    src_arg.push("/");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-a"),
        OsString::from("-v"),
        OsString::from("--info=flist0"),
        src_arg,
        dst.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    assert!(
        !rendered.contains("sending incremental file list"),
        "--info=flist0 must suppress the banner even at -v: {rendered:?}"
    );
    assert!(
        rendered.contains("created directory"),
        "NAME (still 1 at -v) keeps the created-directory notice: {rendered:?}"
    );
    assert!(
        rendered.contains("sub/"),
        "NAME listing stays under --info=flist0: {rendered:?}"
    );
}

#[test]
fn info_name0_suppresses_created_directory_notice_at_verbose() {
    // upstream: main.c:829-830 gates `created directory %s` on
    // `INFO_GTE(NAME, 1) || stdout_format_has_i`. `-v` raises NAME to 1, so the
    // notice normally prints; `--info=name0` drops NAME to 0 and must suppress
    // it even at `-v`. The incremental-file-list banner stays because it is
    // gated on the FLIST category, which `-v` leaves at 1.
    let tmp = test_support::create_tempdir();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("sub")).expect("mkdir");
    std::fs::write(src.join("sub/f.txt"), b"hi").expect("write source");
    let dst = tmp.path().join("dst");

    let mut src_arg = src.into_os_string();
    src_arg.push("/");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-a"),
        OsString::from("-v"),
        OsString::from("--info=name0"),
        src_arg,
        dst.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    assert!(
        !rendered.contains("created directory"),
        "--info=name0 must suppress the created-directory notice at -v: {rendered:?}"
    );
    assert!(
        rendered.contains("sending incremental file list"),
        "FLIST (still 1 at -v) keeps the incremental banner: {rendered:?}"
    );
}

#[test]
fn info_name2_reports_unchanged_entries() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("unchanged.txt");
    let destination = tmp.path().join("unchanged.out");
    std::fs::write(&source, b"unchanged").expect("write source");

    let initial = run_with_args([
        OsString::from(RSYNC),
        source.clone().into_os_string(),
        destination.clone().into_os_string(),
    ]);
    assert_eq!(initial.0, 0);
    assert!(initial.1.is_empty());
    #[cfg(unix)]
    assert!(
        initial.2.is_empty(),
        "unexpected stderr from initial copy: {}",
        String::from_utf8_lossy(&initial.2)
    );

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--info=name2"),
        source.into_os_string(),
        destination.into_os_string(),
    ]);

    assert_eq!(code, 0);
    if cfg!(unix) {
        assert!(
            stderr.is_empty(),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    assert!(rendered.contains("unchanged.txt"));
}

#[test]
fn info_flag_captured_in_parsed_args() {
    let parsed = crate::frontend::arguments::parse_args(
        ["rsync", "--info=name", "src/", "dst/"]
            .iter()
            .map(std::string::ToString::to_string),
    )
    .expect("parse");
    assert!(!parsed.info.is_empty());
}

#[test]
fn info_flag_multiple_values_captured() {
    let parsed = crate::frontend::arguments::parse_args(
        ["rsync", "--info=name", "--info=stats2", "src/", "dst/"]
            .iter()
            .map(std::string::ToString::to_string),
    )
    .expect("parse");
    // With value_delimiter(','), clap splits tokens individually
    assert!(parsed.info.len() >= 2);
}

#[test]
fn info_flag_comma_separated_captured() {
    let parsed = crate::frontend::arguments::parse_args(
        ["rsync", "--info=name,stats2,copy", "src/", "dst/"]
            .iter()
            .map(std::string::ToString::to_string),
    )
    .expect("parse");
    // clap with value_delimiter splits "name,stats2,copy" into 3 values
    assert!(parsed.info.len() >= 3);
}

#[test]
fn debug_flag_captured_in_parsed_args() {
    let parsed = crate::frontend::arguments::parse_args(
        ["rsync", "--debug=io", "src/", "dst/"]
            .iter()
            .map(std::string::ToString::to_string),
    )
    .expect("parse");
    assert!(!parsed.debug.is_empty());
}

#[test]
fn info_unknown_flag_exit_code_1() {
    let (code, _stdout, stderr) = run_with_args([OsStr::new(RSYNC), OsStr::new("--info=notaflag")]);
    assert_eq!(code, 1);
    let rendered = String::from_utf8(stderr).expect("stderr utf8");
    assert!(rendered.contains(r#"Unknown --info item: ""#));
    assert!(rendered.contains("notaflag"));
}

#[test]
fn debug_rejects_unknown_flag() {
    let (code, _stdout, stderr) =
        run_with_args([OsStr::new(RSYNC), OsStr::new("--debug=notaflag")]);
    assert_eq!(code, 1);
    let rendered = String::from_utf8(stderr).expect("stderr utf8");
    // upstream: options.c:484-487 - a bare rprintf(FERROR) with no program-name
    // prefix, then exit_cleanup(RERR_SYNTAX) prints the trailer on its own line.
    let mut lines = rendered.lines();
    assert_eq!(
        lines.next(),
        Some(r#"Unknown --debug item: "notaflag""#),
        "got: {rendered}"
    );
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("rsync error: syntax or usage error (code 1)")),
        "got: {rendered}"
    );
}

// End-to-end companion for the parser-level pin in
// `execution::flags::tests::a_whitespace_padded_word_is_an_unknown_item_not_a_trimmed_one`:
// no layer between argv and `parse_debug_flags` may re-introduce a trim.
//
// upstream: options.c:449-455 skips only ZERO-LENGTH comma segments and
// options.c:475 then compares the raw bytes, so ` flist` is an unknown item.
// MEASURED: `rsync --debug=" flist"` from rsync 3.5.0 prints
// `Unknown --debug item: " flist"` and exits 1.
#[test]
fn debug_rejects_a_whitespace_padded_flag_through_the_cli() {
    let (code, _stdout, stderr) = run_with_args([OsStr::new(RSYNC), OsStr::new("--debug= flist")]);
    assert_eq!(code, 1);
    let rendered = String::from_utf8(stderr).expect("stderr utf8");
    assert!(
        rendered.contains(r#"Unknown --debug item: " flist""#),
        "padded item must be reported verbatim: {rendered:?}"
    );
}

// Non-vacuity companion: the unpadded spelling must still reach the parser and
// be accepted, so the pin above cannot be met by rejecting every `--debug`.
//
// The trailing `--debug=help` is what makes the cell exit rather than start a
// transfer; it is parsed AFTER `flist`, so `--debug=bogus --debug=help` exits 1
// on this same path. (`--version` would NOT work here: it short-circuits before
// `--debug` is parsed at all, which would make this control vacuous.)
#[test]
fn debug_still_accepts_the_unpadded_flag_through_the_cli() {
    let (code, _stdout, stderr) = run_with_args([
        OsStr::new(RSYNC),
        OsStr::new("--debug=flist"),
        OsStr::new("--debug=help"),
    ]);
    assert_eq!(code, 0, "stderr: {:?}", String::from_utf8_lossy(&stderr));

    let (code, _stdout, _stderr) = run_with_args([
        OsStr::new(RSYNC),
        OsStr::new("--debug=bogus"),
        OsStr::new("--debug=help"),
    ]);
    assert_eq!(code, 1, "the control must discriminate an unknown item");
}

#[test]
fn info_stats0_suppresses_verbose_stats() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("nostats.txt");
    let destination = tmp.path().join("nostats.out");
    std::fs::write(&source, b"nostats").expect("write source");

    // -v normally enables stats, but --info=stats0 should suppress it
    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-v"),
        OsString::from("--info=stats0"),
        source.into_os_string(),
        destination.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    // Stats block should not appear
    assert!(!rendered.contains("Number of files:"));
}

#[test]
fn info_all_enables_comprehensive_output() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("all.txt");
    let destination = tmp.path().join("all.out");
    std::fs::write(&source, b"all-info").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("--info=all"),
        source.into_os_string(),
        destination.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    // all should enable name output and stats
    assert!(rendered.contains("all.txt"));
    assert!(rendered.contains("sent"));
}

#[test]
fn info_none_suppresses_verbose_name_output() {
    let tmp = test_support::create_tempdir();
    let source = tmp.path().join("none.txt");
    let destination = tmp.path().join("none.out");
    std::fs::write(&source, b"none-test").expect("write source");

    let (code, stdout, stderr) = run_with_args([
        OsString::from(RSYNC),
        OsString::from("-v"),
        OsString::from("--info=none"),
        source.into_os_string(),
        destination.into_os_string(),
    ]);

    assert_eq!(code, 0);
    assert!(stderr.is_empty());
    let rendered = String::from_utf8(stdout).expect("stdout utf8");
    // --info=none should suppress filename output that -v normally enables
    assert!(!rendered.contains("none.txt"));
}

#[test]
fn info_all_upstream_keywords_are_accepted() {
    let keywords = [
        "backup", "copy", "del", "flist", "misc", "mount", "name", "nonreg", "progress", "remove",
        "skip", "stats", "symsafe",
    ];
    for keyword in &keywords {
        let flags = vec![OsString::from(*keyword)];
        let result = parse_info_flags(&flags);
        assert!(
            result.is_ok(),
            "info keyword '{keyword}' should be accepted"
        );
    }
}

#[test]
fn info_all_upstream_keywords_with_level_0() {
    let keywords = [
        "backup0",
        "copy0",
        "del0",
        "flist0",
        "misc0",
        "mount0",
        "name0",
        "nonreg0",
        "progress0",
        "remove0",
        "skip0",
        "stats0",
        "symsafe0",
    ];
    for keyword in &keywords {
        let flags = vec![OsString::from(*keyword)];
        let result = parse_info_flags(&flags);
        assert!(
            result.is_ok(),
            "info keyword '{keyword}' with level 0 should be accepted"
        );
    }
}

#[test]
fn info_all_upstream_keywords_reject_a_no_prefix() {
    for word in [
        "backup", "copy", "del", "flist", "misc", "mount", "name", "nonreg", "progress", "remove",
        "skip", "stats", "symsafe",
    ] {
        let token = format!("no{word}");
        let _ = parse_info_flags(&[OsString::from(token.clone())])
            .expect_err(&format!("`{token}` is not an upstream info word"));
    }
}

#[test]
fn info_all_upstream_keywords_reject_a_dash_prefix() {
    for word in [
        "backup", "copy", "del", "flist", "misc", "mount", "name", "nonreg", "progress", "remove",
        "skip", "stats", "symsafe",
    ] {
        let token = format!("-{word}");
        let _ = parse_info_flags(&[OsString::from(token.clone())])
            .expect_err(&format!("`{token}` is not an upstream info word"));
    }
}

#[test]
fn info_typical_rsync_quiet_pattern() {
    // rsync --info=none -- suppress everything
    let flags = vec![OsString::from("none")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.progress, ProgressSetting::Disabled);
    assert_eq!(settings.stats, Some(0));
    assert_eq!(settings.name, Some(NameOutputLevel::Disabled));
}

#[test]
fn info_typical_rsync_verbose_pattern() {
    // rsync --info=flist2,name2,del,copy,misc2 -- like -vv
    let flags = vec![OsString::from("flist2,name2,del,copy,misc2")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.flist, Some(2));
    assert_eq!(settings.name, Some(NameOutputLevel::UpdatedAndUnchanged));
    assert_eq!(settings.del, Some(1));
    assert_eq!(settings.copy, Some(1));
    assert_eq!(settings.misc, Some(2));
}

#[test]
fn info_typical_rsync_progress_only() {
    // rsync --info=progress2 -- overall progress only
    let flags = vec![OsString::from("progress2")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.progress, ProgressSetting::Overall);
    // Other flags not set
    assert_eq!(settings.name, None);
    assert_eq!(settings.stats, None);
}

#[test]
fn info_typical_rsync_stats_only() {
    // rsync --info=stats2 -- detailed stats only
    let flags = vec![OsString::from("stats2")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(2));
    assert_eq!(settings.name, None);
    assert_eq!(settings.progress, ProgressSetting::default());
}

#[test]
fn info_case_sensitive_flag_names() {
    // Flag names should be case-insensitive in the CLI flags parser
    // (the apply function lowercases before matching)
    let flags = vec![OsString::from("STATS")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(1));
}

#[test]
fn info_mixed_case_keyword_accepted() {
    let flags = vec![OsString::from("Stats")];
    let settings = parse_info_flags(&flags).expect("flags parse");
    assert_eq!(settings.stats, Some(1));
}
