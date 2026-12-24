//! Receiver-side implied-include validation of received file-list names.
//!
//! CVE-2022-29154: a malicious rsync sender can append extra entries to the
//! file list that the client never requested, causing the receiver to write
//! files outside the intended set. Upstream records each requested source arg
//! as an implied include (`exclude.c:add_implied_include`) and rejects any
//! received name not covered by it (`flist.c:1366-1370 recv_file_entry`,
//! `exit_cleanup(RERR_UNSUPPORTED)`). These tests encode that invariant: an
//! injected name aborts with exit code 4, while every legitimately requested
//! name (and its implied parent directories) passes. They also prove the
//! upstream skip conditions (`trust_sender_args`, no recorded source args).

use std::io;

use protocol::flist::FileEntry;

use super::super::super::ReceiverContext;
use super::super::support::{test_config, test_handshake};

#[test]
fn injected_name_rejected_with_exit_code_4() {
    // `oc-rsync -r host:dir dest` requests only `dir`; a sender that also
    // streams `evil` is exploiting CVE-2022-29154 and must be refused.
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("dir".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("dir/wanted.txt".into(), 10, 0o644));
    ctx.file_list
        .push(FileEntry::new_file("evil".into(), 20, 0o644));

    let err = ctx.recheck_received_implied_includes().unwrap_err();
    // io::ErrorKind::Unsupported maps to ExitCode::Unsupported (4), matching
    // upstream exit_cleanup(RERR_UNSUPPORTED).
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        err.to_string(),
        "ERROR: rejecting unrequested file-list name: evil"
    );
}

/// A sender-injected non-UTF-8 name whose lossy UTF-8 rendering collides with
/// the requested arg must still be refused: upstream compares raw bytes
/// (exclude.c:1002 rule_matches over `char *`), so `caf\x80` never matches an
/// implied include built from `caf\xe9`. The historical lossy conversion
/// folded both onto U+FFFD and accepted the injection (task-224 defect).
#[cfg(unix)]
#[test]
fn injected_non_utf8_alias_rejected_with_exit_code_4() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"caf\xe9".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    // The requested byte-exact name passes...
    ctx.file_list.push(FileEntry::new_directory(
        OsStr::from_bytes(b"caf\xe9").into(),
        0o755,
    ));
    ctx.recheck_received_implied_includes()
        .expect("requested raw-byte name is covered");

    // ...but the lossy-colliding injected name is refused.
    ctx.file_list.push(FileEntry::new_file(
        OsStr::from_bytes(b"caf\x80").into(),
        10,
        0o644,
    ));
    let err = ctx.recheck_received_implied_includes().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
}

#[test]
fn requested_names_and_subtree_pass() {
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("dir".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("dir/a.txt".into(), 10, 0o644));
    ctx.file_list
        .push(FileEntry::new_file("dir/sub/b.txt".into(), 10, 0o644));

    ctx.recheck_received_implied_includes()
        .expect("names under the requested directory must pass");
}

#[test]
fn relative_implied_parent_directories_pass() {
    // `-R host:a/b/c` keeps the full path and implies parents `a` and `a/b`;
    // those directory entries arrive in the list and must not be rejected.
    let mut config = test_config();
    config.flags.recursive = true;
    config.flags.relative = true;
    config.connection.implied_source_args = vec![b"a/b/c".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("a".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("a/b".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("a/b/c".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("a/b/c/leaf".into(), 10, 0o644));

    ctx.recheck_received_implied_includes()
        .expect("implied parent directories of a relative arg must pass");
}

#[test]
fn relative_sibling_injection_rejected() {
    // The implied parent `a` is a directory rule only: a sibling file `a/evil`
    // next to the requested `a/b/c` was never requested and must be refused.
    let mut config = test_config();
    config.flags.recursive = true;
    config.flags.relative = true;
    config.connection.implied_source_args = vec![b"a/b/c".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory("a".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("a/evil".into(), 20, 0o644));

    let err = ctx.recheck_received_implied_includes().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        err.to_string(),
        "ERROR: rejecting unrequested file-list name: a/evil"
    );
}

#[test]
fn wildcard_arg_stays_active_and_admits_matching_names() {
    // upstream 3.4.4 does NOT disable the check for wildcard args; it builds a
    // FILTRULE_WILD rule (exclude.c:579). A `d*` request admits matching names
    // yet still rejects a non-matching injection.
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"d*".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory("data".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("data/file".into(), 10, 0o644));
    ctx.recheck_received_implied_includes()
        .expect("names matching the wildcard request must pass");

    ctx.file_list
        .push(FileEntry::new_file("evil".into(), 20, 0o644));
    let err = ctx.recheck_received_implied_includes().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        err.to_string(),
        "ERROR: rejecting unrequested file-list name: evil"
    );
}

#[test]
fn daemon_files_from_subdir_entry_passes_without_module_strip() {
    // Regression: `oc-rsync --files-from=LIST rsync://host/m/ dst/` selecting a
    // subdirectory entry `sub/d.txt`. The forwarded files-from entries are the
    // implied source args and are already module-relative, so upstream records
    // them with skip_daemon_module=0 (io.c:445,482) even on a daemon
    // connection. Stripping the leading path component would turn `sub/d.txt`
    // into `d.txt` and wrongly reject the arriving `sub/d.txt` as unrequested.
    // --files-from defaults relative_paths=1 and xfer_dirs=1 (options.c:2359,
    // 2620) with recursion off, so the received `sub` dir and `sub/d.txt` file
    // must both pass.
    let mut config = test_config();
    config.flags.relative = true;
    config.flags.dirs = true;
    config.flags.recursive = false;
    config.connection.is_daemon_connection = true;
    config.connection.implied_skip_daemon_module = false;
    config.connection.implied_source_args = vec![b"a.txt".to_vec(), b"sub/d.txt".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("a.txt".into(), 10, 0o644));
    ctx.file_list
        .push(FileEntry::new_directory("sub".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("sub/d.txt".into(), 10, 0o644));

    ctx.recheck_received_implied_includes()
        .expect("a files-from subdir entry on a daemon pull must not be rejected");
}

#[test]
fn daemon_files_from_still_rejects_unrequested_name() {
    // The guard must remain intact: an entry the files-from list never named
    // (CVE-2022-29154) is still refused on a daemon files-from pull.
    let mut config = test_config();
    config.flags.relative = true;
    config.flags.dirs = true;
    config.flags.recursive = false;
    config.connection.is_daemon_connection = true;
    config.connection.implied_skip_daemon_module = false;
    config.connection.implied_source_args = vec![b"a.txt".to_vec(), b"sub/d.txt".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_file("evil".into(), 20, 0o644));

    let err = ctx.recheck_received_implied_includes().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        err.to_string(),
        "ERROR: rejecting unrequested file-list name: evil"
    );
}

#[test]
fn daemon_module_operand_still_strips_module_name() {
    // A raw daemon `module/path` operand (no --files-from) keeps
    // skip_daemon_module=1 (main.c:1645): the module name `m` is stripped so
    // the requested `path` and its subtree are validated against the received
    // names, which arrive module-relative.
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.is_daemon_connection = true;
    config.connection.implied_skip_daemon_module = true;
    config.connection.implied_source_args = vec![b"m/dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory("dir".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("dir/file".into(), 10, 0o644));

    ctx.recheck_received_implied_includes()
        .expect("module-stripped daemon operand must admit its own subtree");
}

#[test]
fn trust_sender_skips_implied_check() {
    // upstream: options.c:2731-2733 / exclude.c:579 - trust_sender_args makes
    // add_implied_include() a no-op, so the implied list is empty and the
    // receiver performs no name validation.
    let mut config = test_config();
    config.trust_sender = true;
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_file("evil".into(), 20, 0o644));

    ctx.recheck_received_implied_includes()
        .expect("trust_sender must skip the implied-include check");
}

#[test]
fn no_source_args_is_a_no_op() {
    // A push or server-receiver never records source args: the check must not
    // disturb a normal transfer.
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_file("anything".into(), 20, 0o644));

    ctx.recheck_received_implied_includes()
        .expect("no recorded source args means nothing to validate");
}

/// A malicious daemon-sender that omits `XMIT_NO_CONTENT_DIR` from an implied
/// parent must not widen the receiver's `--delete` scope.
///
/// Shape of the PoC the rsync 3.5.0 testsuite drives (`malicious-sender-delete-
/// scope`): `-rR --delete rsync://host/m/dir/file` asks for one leaf, so `dir`
/// is reachable only as its parent. An honest sender encodes that pair as
/// `XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR` (oc: `top_dir` without `content_dir`);
/// a sender that drops the second flag would otherwise get `delete_in_dir()`
/// run on `dest/dir`, sweeping siblings the client never named.
///
/// upstream: `flist.c:1459-1481` `recv_file_entry()`.
#[test]
fn implied_parent_dir_is_downgraded_whatever_the_sender_sent() {
    let mut config = test_config();
    config.flags.relative = true;
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"m/dir/file".to_vec()];
    config.connection.implied_skip_daemon_module = true;
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);

    // The malicious encoding: a content dir where the honest sender would have
    // cleared the flag.
    let mut parent = FileEntry::new_directory("dir".into(), 0o755);
    parent.set_content_dir(true);
    ctx.file_list.push(parent);
    ctx.file_list
        .push(FileEntry::new_file("dir/file".into(), 12, 0o644));

    ctx.downgrade_implied_parent_dirs()
        .expect("downgrade never fails on a well-formed list");

    assert!(
        !ctx.file_list[0].content_dir(),
        "an implied parent must not stay a content dir: the deletion pass \
         would sweep its pre-existing siblings"
    );
    assert!(
        ctx.file_list[0].top_dir(),
        "upstream re-asserts XMIT_TOP_DIR alongside XMIT_NO_CONTENT_DIR, \
         which is oc's FLAG_IMPLIED_DIR encoding"
    );
}

/// A directory that arrives with neither flag, under a name the client only
/// asked for as a parent, is an implied parent as well. The list `e/k`,
/// `d/../e` asks for `e` only through `e/k`: a sender lists the second line as
/// `e`, and `--no-implied-dirs` must then leave the attributes of `e` alone.
/// A line that names `e` itself keeps it a requested directory.
///
/// upstream: `flist.c:1468-1479` tests `!(xflags & XMIT_NO_CONTENT_DIR) ||
/// !(xflags & XMIT_TOP_DIR)`.
#[test]
fn a_directory_without_either_flag_is_downgraded_when_only_a_parent() {
    for (second, implied) in [(&b"d/../e"[..], true), (&b"e"[..], false)] {
        let mut config = test_config();
        config.flags.relative = true;
        config.flags.dirs = true;
        config.connection.implied_source_args = vec![b"e/k".to_vec(), second.to_vec()];
        let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);

        let mut dir = FileEntry::new_directory("e".into(), 0o711);
        dir.set_top_dir(false);
        dir.set_content_dir(false);
        ctx.file_list.push(dir);

        ctx.downgrade_implied_parent_dirs()
            .expect("downgrade never fails on a well-formed list");

        assert_eq!(
            (ctx.file_list[0].top_dir(), ctx.file_list[0].content_dir()),
            (implied, false),
            "second line {}",
            String::from_utf8_lossy(second)
        );
    }
}

/// Non-vacuity companion: a directory the client *requested* keeps its content
/// flag, so the downgrade cannot be passing the test above by clearing the flag
/// on everything.
///
/// upstream: `exclude.c:1178-1180` - a non-directory-only include rule names a
/// requested leaf, so the entry is legitimately a content dir.
#[test]
fn a_requested_directory_keeps_its_content_flag() {
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);

    let mut requested = FileEntry::new_directory("dir".into(), 0o755);
    requested.set_content_dir(true);
    ctx.file_list.push(requested);

    ctx.downgrade_implied_parent_dirs()
        .expect("downgrade never fails on a well-formed list");

    assert!(
        ctx.file_list[0].content_dir(),
        "the client asked for `dir` itself, so --delete legitimately scopes to it"
    );
}

/// A `/***` entry names its directory as content, not as a parent only. A
/// written trailing `/` is what sets FILTRULE_DIRECTORY (exclude.c:287-290);
/// `a/***` has none, and its WILD3 rule matches the directory `a` first, so
/// `is_implied_parent_dir("a")` is false (exclude.c:1174-1177) and the entry
/// keeps the content flag the sender sent. `a/**` adds the parent rule `a/`
/// instead, so its `a` is downgraded.
///
/// upstream: `flist.c:1466-1488` `recv_file_entry()`.
#[test]
fn a_star_suffix_entry_decides_its_directory_like_upstream() {
    for (entry, keeps_content) in [(&b"a/***"[..], true), (&b"a/**"[..], false)] {
        let mut config = test_config();
        config.flags.relative = true;
        config.flags.recursive = true;
        config.connection.implied_source_args = vec![entry.to_vec()];
        let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);

        let mut dir = FileEntry::new_directory("a".into(), 0o755);
        dir.set_content_dir(true);
        ctx.file_list.push(dir);

        ctx.downgrade_implied_parent_dirs()
            .expect("downgrade never fails on a well-formed list");

        assert_eq!(
            ctx.file_list[0].content_dir(),
            keeps_content,
            "entry {}",
            String::from_utf8_lossy(entry)
        );
    }
}

/// A filename that failed `--iconv` conversion is cleared to "" (upstream
/// flist.c:1067-1070 sets `thisname[0] = '\0'`) but the entry stays active with
/// its real file-type bits, and upstream still runs it through
/// `check_filter(&implied_filter_list, "", ...)` at flist.c:1650, which returns
/// `<= 0` for the empty name and aborts with RERR_UNSUPPORTED (exit 4). The
/// sender kept the entry active and will send its data, so the receiver must
/// reject it here rather than letting the request reach the per-file
/// cleared-index guard (exit 2/23). This is the pull cell: an unmappable
/// CJK filename pulled with `--iconv=ASCII,UTF-8`.
#[test]
fn iconv_emptied_name_rejected_with_exit_code_4() {
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    // A regular-file entry whose name iconv cleared to "": still active
    // (retains S_IFREG bits), never requested, so it must be refused.
    ctx.file_list
        .push(FileEntry::new_file("".into(), 10, 0o644));

    let err = ctx.recheck_received_implied_includes().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert_eq!(
        err.to_string(),
        "ERROR: rejecting unrequested file-list name: "
    );
}

/// A locally cleared tombstone - an entry with an empty name AND no S_IFMT
/// mode bits, e.g. a `--prune-empty-dirs` slot that `clear_file()` zeroed
/// (prune.rs) - never existed at upstream's recv-time check (flist.c:1366-1374 runs
/// before flist_sort_and_clean's prune pass), so the receiver's post-receive
/// recheck must treat it as a no-op. Distinguished from an iconv-emptied entry
/// by the absence of file-type bits.
#[test]
fn cleared_tombstone_empty_name_is_a_noop() {
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"dir".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("dir/wanted.txt".into(), 10, 0o644));
    // A pruned/cleared tombstone: empty name, mode fully zeroed.
    let mut tombstone = FileEntry::new_file("".into(), 0, 0o644);
    tombstone.set_mode(0);
    ctx.file_list.push(tombstone);

    ctx.recheck_received_implied_includes()
        .expect("a mode-0 cleared tombstone is a no-op, not an unrequested name");
}

/// CVE-2026-70461 over-match direction: `--files-from` names `a\`, and a
/// hostile sender also offers `a/x`. rsync 3.5.2 doubles the non-wild entry's
/// backslash before appending `/**` (exclude.c:640-646), so its rules are
/// `/a\` and `/a\\/**`, neither of which admits `a/x`; the receiver refuses it
/// (flist.c:1372-1375) and exits RERR_UNSUPPORTED. A single, undoubled
/// backslash would make the `/**` rule `/a\/**`, which wildmatch reads as
/// `/a/**`, and accept the unrequested name.
#[test]
fn a_name_outside_a_trailing_backslash_entry_is_refused() {
    let mut config = test_config();
    config.flags.recursive = true;
    config.connection.implied_source_args = vec![b"a\\".to_vec()];
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("a\\".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("a\\/x".into(), 1, 0o644));
    ctx.file_list
        .push(FileEntry::new_file("a/x".into(), 1, 0o644));

    let err = ctx.recheck_received_implied_includes().unwrap_err();
    assert_eq!(
        err.to_string(),
        "ERROR: rejecting unrequested file-list name: a/x"
    );
    assert_eq!(crate::error::rerr_for_io_error(&err), 4, "RERR_UNSUPPORTED");
}

/// A name that is not valid UTF-8 is checked on its received bytes on every
/// platform. `--files-from` names `caf\xe9` (Latin-1): its own entry and
/// `caf\xe9/x` are requested, while `caf\xef/x` is not and is refused with
/// RERR_UNSUPPORTED. A lossy rendering would turn both bytes into U+FFFD and
/// the two names into one, so the second would be accepted.
///
/// upstream: flist.c:1368-1374 - the check runs on the raw `thisname`.
#[test]
fn a_non_utf8_name_is_checked_on_its_received_bytes() {
    let received = |name: &[u8], mode: u32| {
        FileEntry::from_raw_bytes(
            name.to_vec(),
            1,
            mode,
            0,
            0,
            protocol::flist::FileFlags::default(),
        )
    };
    let config = || {
        let mut config = test_config();
        config.flags.recursive = true;
        config.connection.implied_source_args = vec![b"caf\xe9".to_vec()];
        config
    };

    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config());
    ctx.file_list.push(received(b"caf\xe9", 0o040755));
    ctx.file_list.push(received(b"caf\xe9/x", 0o100644));
    ctx.recheck_received_implied_includes()
        .expect("the requested non-UTF-8 entry and its child are covered");

    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config());
    ctx.file_list.push(received(b"caf\xe9", 0o040755));
    ctx.file_list.push(received(b"caf\xef/x", 0o100644));
    let err = ctx
        .recheck_received_implied_includes()
        .expect_err("a name the entry does not cover is refused");
    assert!(
        err.to_string()
            .starts_with("ERROR: rejecting unrequested file-list name: "),
        "{err}"
    );
    assert_eq!(crate::error::rerr_for_io_error(&err), 4, "RERR_UNSUPPORTED");
}
