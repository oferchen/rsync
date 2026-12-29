//! Receiver-side filter chain: protect rules gate `delete_extraneous_files`
//! and an empty chain is a no-op. Verifies the set/get accessor pair on
//! `ReceiverContext`.

use std::ffi::OsString;

use protocol::flist::FileEntry;

use super::super::super::ReceiverContext;
use super::super::support::{TestDeletionWriter, test_config, test_handshake};

#[test]
fn receiver_filter_chain_protects_from_deletion() {
    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    // Create files at destination (extra files that should be deleted)
    std::fs::write(dest.join("normal.txt"), b"delete me").unwrap();
    std::fs::write(dest.join("protected.conf"), b"keep me").unwrap();
    std::fs::write(dest.join("source.txt"), b"from sender").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.delete = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // File list includes "." and "source.txt" - anything else at dest is extraneous
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("source.txt".into(), 11, 0o644));

    // Set up filter chain with protect rule for *.conf
    let global =
        ::filters::FilterSet::from_rules([::filters::FilterRule::protect("*.conf")]).unwrap();
    ctx.set_filter_chain(::filters::FilterChain::new(global));

    let mut writer = TestDeletionWriter;
    let (stats, _) = ctx
        .delete_extraneous_files(
            dest,
            #[cfg(unix)]
            None,
            &mut writer,
        )
        .unwrap();

    // normal.txt should be deleted (not in file list, not protected)
    assert!(
        !dest.join("normal.txt").exists(),
        "normal.txt should be deleted"
    );

    // protected.conf should survive due to protect rule
    assert!(
        dest.join("protected.conf").exists(),
        "protected.conf should be protected from deletion"
    );

    // source.txt should survive (it's in the file list)
    assert!(dest.join("source.txt").exists());

    assert!(stats.files >= 1); // At least normal.txt was deleted
}

#[test]
fn receiver_filter_chain_empty_allows_all_deletions() {
    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    std::fs::write(dest.join("file1.txt"), b"data1").unwrap();
    std::fs::write(dest.join("file2.log"), b"data2").unwrap();
    std::fs::write(dest.join("keep.txt"), b"keep").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.delete = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // File list has "." and "keep.txt" - file1/file2 are extraneous
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("keep.txt".into(), 4, 0o644));

    // Empty filter chain - all deletions should proceed
    let mut writer = TestDeletionWriter;
    let (stats, _) = ctx
        .delete_extraneous_files(
            dest,
            #[cfg(unix)]
            None,
            &mut writer,
        )
        .unwrap();

    assert!(!dest.join("file1.txt").exists());
    assert!(!dest.join("file2.log").exists());
    assert!(dest.join("keep.txt").exists());
    assert_eq!(stats.files, 2);
}

/// Regression test for the upstream-testsuite `daemon-delete-stats` failure.
///
/// The test's daemon config carries a global `exclude = ? foobar.baz` rule.
/// Single-character glob `?` previously caused deletion to skip every
/// top-level extraneous file because `delete_extraneous_files()` queried the
/// filter chain with `"./<name>"`. The descendant matcher `?/**` derived
/// from the bare `?` pattern then treated `.` as a single-character parent
/// directory and incorrectly excluded the candidate, leaving
/// `delete.txt` in place. The fix is to strip the implicit `.` prefix
/// before consulting the filter chain at the deletion root.
#[test]
fn single_char_wildcard_exclude_does_not_block_top_level_deletion() {
    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    std::fs::write(dest.join("delete.txt"), b"delete\n").unwrap();
    std::fs::write(dest.join("keep.txt"), b"keep\n").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.delete = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Source advertises only `.` and `keep.txt`; `delete.txt` is extraneous.
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("keep.txt".into(), 5, 0o644));

    // Daemon-level `exclude = ? foobar.baz` reproduction.
    let global = ::filters::FilterSet::from_rules([
        ::filters::FilterRule::exclude("?"),
        ::filters::FilterRule::exclude("foobar.baz"),
    ])
    .unwrap();
    ctx.set_filter_chain(::filters::FilterChain::new(global));

    let mut writer = TestDeletionWriter;
    let (stats, _) = ctx
        .delete_extraneous_files(
            dest,
            #[cfg(unix)]
            None,
            &mut writer,
        )
        .unwrap();

    assert!(
        !dest.join("delete.txt").exists(),
        "delete.txt must be deleted despite the `?` exclude rule"
    );
    assert!(dest.join("keep.txt").exists(), "keep.txt must survive");
    assert_eq!(stats.files, 1);
}

/// Data-loss regression: an implied (non-content) subdirectory under
/// `--files-from` / `--relative` must NOT be scanned for deletion, so a stale
/// destination file inside it survives - exactly as upstream preserves it.
///
/// Upstream only calls `generator.c:delete_in_dir()` for a file-list directory
/// that carries `FLAG_CONTENT_DIR` (generator.c:443, 2364, 3328). An implied
/// parent dir created to hold a `--files-from` entry has that flag cleared
/// (`flist.c:2251 flags & ~FLAG_CONTENT_DIR`), so it is never a delete-scan
/// target and its extraneous contents are left in place. Registering every
/// file-list directory as a scan target (keying it off the parent-of-a-visible
/// child) deleted `subdir/stale.txt` here, which upstream keeps - a silent
/// data loss. The content-dir gate on `dirs_to_scan` restores parity.
///
/// The sibling content-dir case (`FileEntry::new_directory` defaults
/// `content_dir() == true`) is covered by
/// `delete_ordinary_subdir_succeeds_with_no_io_error`, which still deletes the
/// extraneous child - proving the gate does not over-suppress real recursion
/// targets.
#[test]
fn implied_non_content_subdir_is_not_scanned_for_deletion() {
    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    // The `--files-from` entry `subdir/file` was transferred; `stale.txt` is a
    // pre-existing destination file inside the implied subdir.
    let subdir = dest.join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    std::fs::write(subdir.join("file"), b"from sender").unwrap();
    std::fs::write(subdir.join("stale.txt"), b"pre-existing").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.delete = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Mirror the wire flist for `--files-from subdir/file`: the root `.` and
    // the parent `subdir` are implied dirs (FLAG_CONTENT_DIR clear); only
    // `subdir/file` is an actual transferred entry.
    let mut root = FileEntry::new_directory(".".into(), 0o755);
    root.set_content_dir(false);
    ctx.file_list.push(root);
    let mut implied = FileEntry::new_directory("subdir".into(), 0o755);
    implied.set_content_dir(false);
    ctx.file_list.push(implied);
    ctx.file_list
        .push(FileEntry::new_file("subdir/file".into(), 11, 0o644));

    let mut writer = TestDeletionWriter;
    let (stats, _) = ctx
        .delete_extraneous_files(
            dest,
            #[cfg(unix)]
            None,
            &mut writer,
        )
        .unwrap();

    // The stale file in the implied subdir must survive - upstream never scans
    // a non-content dir for deletion.
    assert!(
        subdir.join("stale.txt").exists(),
        "stale.txt in an implied (non-content) subdir must be preserved"
    );
    assert!(
        subdir.join("file").exists(),
        "the transferred file must survive"
    );
    assert_eq!(
        stats.total(),
        0,
        "no deletions should occur when the only dirs are implied (non-content)"
    );
}

#[test]
fn receiver_set_and_get_filter_chain() {
    let handshake = test_handshake();
    let config = test_config();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Default filter chain should be empty
    assert!(ctx.filter_chain().is_empty());

    // Set a chain with rules
    let global =
        ::filters::FilterSet::from_rules([::filters::FilterRule::exclude("*.bak")]).unwrap();
    let chain = ::filters::FilterChain::new(global);
    ctx.set_filter_chain(chain);

    assert!(!ctx.filter_chain().is_empty());
}

/// A local-client pull never reads a wire filter list, but its own CLI
/// `--filter`/`--exclude`/`--include` rules must still reach the receiver's
/// `filter_chain` so consumers that read it - the `--prune-empty-dirs` pass -
/// honour the client's rules. Before this fix the client path built only the
/// deletion chain and left `filter_chain` empty, so prune silently ignored a
/// client-side rule.
///
/// upstream: `exclude.c:parse_filter_str()` parses argv rules into the single
/// `filter_list` that `flist.c:3769 is_excluded()` consults during prune.
#[test]
fn client_pull_populates_filter_chain_from_cli_rules() {
    use protocol::filters::{FilterRuleWireFormat, RuleType};

    let handshake = test_handshake();
    let mut config = test_config();
    config.connection.client_mode = true;
    config.connection.filter_rules = vec![FilterRuleWireFormat {
        rule_type: RuleType::Protect,
        pattern: "emptyprot".into(),
        ..FilterRuleWireFormat::default()
    }];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // A client-mode receiver starts with an empty chain and only gets one
    // when it compiles its own CLI rules (no wire list is ever read).
    assert!(ctx.filter_chain().is_empty());
    ctx.populate_client_filter_chains().unwrap();

    // The client's own rule now lives in filter_chain, and it is a
    // receiver-side rule (protect) so the prune reprieve can see it.
    assert!(
        !ctx.filter_chain().is_empty(),
        "client CLI filter rules must populate filter_chain"
    );
    assert!(
        !ctx.filter_chain()
            .allows_deletion(std::path::Path::new("emptyprot"), true),
        "the client's protect rule must be visible to the prune reprieve"
    );
}

/// UTS-16.b.7 regression: an ordinary in-module subdir deletion must succeed
/// with no io_error bits set, even when the sandbox is plumbed. Pins the
/// "no over-correction" invariant: the chdir-symlink-race fix in
/// `delete_extraneous_files` must not poison legitimate sweeps with
/// `IOERR_GENERAL`.
///
/// upstream: generator.c:delete_in_dir() - the legitimate path issues a
/// successful `secure_relative_open` and never touches io_error.
#[cfg(unix)]
#[test]
fn delete_ordinary_subdir_succeeds_with_no_io_error() {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Arc;

    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    // Canonicalize so the sandbox open does not trip on macOS
    // `/tmp -> /private/tmp` under RESOLVE_NO_SYMLINKS.
    let dest = std::fs::canonicalize(temp_dir.path()).unwrap();

    // Build an in-module subdir with an extraneous file that should be deleted.
    let subdir = dest.join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    std::fs::write(subdir.join("keep.txt"), b"keep").unwrap();
    std::fs::write(subdir.join("extraneous.txt"), b"extraneous").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.delete = true;
    config.args = vec![OsString::from(
        std::str::from_utf8(dest.as_os_str().as_bytes()).unwrap(),
    )];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Sender's flist: "." + subdir + subdir/keep.txt. extraneous.txt is missing.
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("subdir".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_file("subdir/keep.txt".into(), 4, 0o644));

    let sandbox = Arc::new(::fast_io::DirSandbox::open_root(&dest).expect("open sandbox"));

    let mut writer = TestDeletionWriter;
    let (stats, io_error_bits) = ctx
        .delete_extraneous_files(&dest, Some(&sandbox), &mut writer)
        .expect("delete pass must not surface io::Error on legitimate trees");

    assert_eq!(
        io_error_bits, 0,
        "ordinary subdir deletion must not set IOERR_GENERAL"
    );
    assert_eq!(stats.files, 1, "extraneous.txt should be deleted");
    assert!(
        !subdir.join("extraneous.txt").exists(),
        "extraneous.txt must be removed"
    );
    assert!(
        subdir.join("keep.txt").exists(),
        "keep.txt must survive a clean sweep"
    );
}

/// A destination subdirectory replaced by a symlink that leaves the
/// destination is no directory to sweep: it is passed over without an error.
///
/// upstream: generator.c:451-453 `do_delete_pass()`.
#[cfg(unix)]
#[test]
fn delete_pass_passes_over_an_escaping_dir_symlink() {
    assert_escaping_dir_symlink_keeps_the_outside_tree(false);
}

/// Under `--keep-dirlinks` the symlink is listed, as rsync 3.5.2 lists it, but
/// nothing below it is removed: each removal goes through the confined unlink,
/// which refuses and reports the transfer error that lifts the exit code to 23.
///
/// upstream: flist.c:2413 - `get_dirlist()` opens with a plain `opendir()`;
/// syscall.c:1250-1310 - `do_unlink_at()` resolves the parent with
/// `secure_relative_dirfd()`, which refuses the escape with `ELOOP`.
#[cfg(unix)]
#[test]
fn delete_below_an_escaping_dir_symlink_removes_nothing() {
    assert_escaping_dir_symlink_keeps_the_outside_tree(true);
}

#[cfg(unix)]
fn assert_escaping_dir_symlink_keeps_the_outside_tree(keep_dirlinks: bool) {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::sync::Arc;

    use tempfile::TempDir;

    let temp_dir = TempDir::new().unwrap();
    let parent = std::fs::canonicalize(temp_dir.path()).unwrap();

    // The "sensitive" tree the attacker wants the receiver's scan
    // (and any follow-up unlink) to land on - sits outside the
    // destination root.
    let outside = parent.join("outside");
    std::fs::create_dir(&outside).unwrap();
    let outside_sentinel = outside.join("sentinel");
    std::fs::write(&outside_sentinel, b"must-survive").unwrap();

    let dest = parent.join("dest");
    std::fs::create_dir(&dest).unwrap();

    // The destination subdir is swapped for a symlink to the tree above.
    let attack_link = dest.join("symlinkattack");
    symlink(&outside, &attack_link).unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.delete = true;
    config.flags.keep_dirlinks = keep_dirlinks;
    config.args = vec![OsString::from(
        std::str::from_utf8(dest.as_os_str().as_bytes()).unwrap(),
    )];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // The file list names `symlinkattack/` as a directory holding only
    // `keep.txt`, so `sentinel` in the linked tree is extraneous.
    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list
        .push(FileEntry::new_directory("symlinkattack".into(), 0o755));
    ctx.file_list.push(FileEntry::new_file(
        "symlinkattack/keep.txt".into(),
        4,
        0o644,
    ));

    let sandbox = Arc::new(::fast_io::DirSandbox::open_root(&dest).expect("open sandbox"));

    let mut writer = TestDeletionWriter;
    let (stats, _io_error_bits) = ctx
        .delete_extraneous_files(&dest, Some(&sandbox), &mut writer)
        .expect("a refused removal is reported, not fatal");

    assert_eq!(stats.total(), 0, "nothing below the link may be removed");
    assert_eq!(
        ctx.got_xfer_error.get(),
        keep_dirlinks,
        "only a refused removal lifts the exit code to 23"
    );

    assert!(
        outside.is_dir(),
        "the outside tree must survive the refused scan"
    );
    assert!(
        outside_sentinel.is_file(),
        "the outside sentinel file must survive untouched"
    );
    assert_eq!(
        std::fs::read(&outside_sentinel).unwrap(),
        b"must-survive",
        "the outside sentinel contents must be untouched"
    );

    // The link is in the file list as a directory, so it is not a victim.
    assert!(
        attack_link
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "the planted symlink must remain in place (scan refusal closes the window without unlinking)"
    );
}
