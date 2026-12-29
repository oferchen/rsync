//! UTS-19.f: receiver-side mode-0 sentinel handler for
//! `--delete-missing-args`.
//!
//! Exercises [`crate::receiver::ReceiverContext::process_missing_args_sentinels`]
//! end-to-end against a real on-disk destination. The sender writes a mode-0
//! sentinel entry into the wire flist for a vanished top-level source; the
//! receiver must consume the entry, delete the named destination path, and
//! perform no further filesystem creation for that entry.
//!
//! # Upstream Reference
//!
//! - `generator.c:2157-2163` - `missing_args == 2 && file->mode == 0`
//!   branch that calls `delete_item()` when the destination exists and
//!   falls through (no creation) otherwise.

use std::ffi::OsString;
use std::io::Cursor;

use protocol::flist::{FileEntry, FileListWriter};
use tempfile::TempDir;

use super::super::super::ReceiverContext;
#[cfg(unix)]
use super::super::support::CapturingDeletionWriter;
use super::super::support::{TestDeletionWriter, test_config, test_handshake};

/// Builds a wire-encoded file list containing the supplied entries.
fn encode_flist(entries: &[FileEntry]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let handshake = test_handshake();
    let mut writer = FileListWriter::new(handshake.protocol);
    for entry in entries {
        writer.write_entry(&mut bytes, entry).unwrap();
    }
    writer.write_end(&mut bytes, None).unwrap();
    bytes
}

/// Constructs a mode-0 sentinel entry whose name matches a top-level
/// destination path (`flist.c:3352-3358`, `make_file()` + `file->mode = 0`).
fn sentinel_entry(name: &str) -> FileEntry {
    let mut entry = FileEntry::new_file(name.into(), 0, 0);
    entry.set_mode(0);
    entry
}

/// Receiver consumes a mode-0 sentinel entry and deletes the named
/// destination file when `--delete-missing-args` is in effect.
///
/// Why this matters: without the receiver-side branch, the sentinel is
/// silently dropped (mode 0 is neither file/dir/symlink/special), so the
/// transfer exits cleanly but the destination retains the stale file -
/// observable as "missing-arg file was not deleted" in upstream interop.
#[test]
fn receiver_consumes_mode_zero_sentinel_and_deletes_destination() {
    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    // Pre-existing destination file that the sentinel must remove.
    std::fs::write(dest.join("ghost.txt"), b"stale").unwrap();
    // Sibling file that is NOT a sentinel target - must survive.
    std::fs::write(dest.join("keep.txt"), b"keep me").unwrap();

    // Receive the wire flist: a root directory plus the mode-0 sentinel.
    let mut data = Vec::new();
    data.extend_from_slice(&encode_flist(&[
        FileEntry::new_directory(".".into(), 0o755),
        sentinel_entry("ghost.txt"),
    ]));

    let handshake = test_handshake();
    let mut config = test_config();
    config.file_selection.delete_missing_args = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    let mut cursor = Cursor::new(&data[..]);
    let count = ctx.receive_file_list(&mut cursor).unwrap();
    assert_eq!(count, 2);

    // Drive the sentinel handler against the real destination.
    ctx.process_missing_args_sentinels(
        dest,
        #[cfg(unix)]
        None,
        &mut TestDeletionWriter,
    )
    .unwrap();

    assert!(
        !dest.join("ghost.txt").exists(),
        "sentinel must delete the named destination file",
    );
    assert!(
        dest.join("keep.txt").exists(),
        "non-sentinel sibling must be preserved",
    );
}

/// When `--delete-missing-args` is off, sentinel entries (if any) must NOT
/// trigger deletion. Upstream guards the `delete_item()` call on
/// `missing_args == 2`; the receiver mirrors that guard via the config flag.
#[test]
fn receiver_ignores_sentinel_when_delete_missing_args_off() {
    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    std::fs::write(dest.join("ghost.txt"), b"stale").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    // delete_missing_args left default (false).
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list.push(sentinel_entry("ghost.txt"));

    ctx.process_missing_args_sentinels(
        dest,
        #[cfg(unix)]
        None,
        &mut TestDeletionWriter,
    )
    .unwrap();

    assert!(
        dest.join("ghost.txt").exists(),
        "sentinel must not trigger deletion without --delete-missing-args",
    );
}

/// Missing destination path is a no-op (mirrors upstream's `statret == 0`
/// guard at `generator.c:2160`).
#[test]
fn receiver_sentinel_for_missing_destination_is_noop() {
    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    let handshake = test_handshake();
    let mut config = test_config();
    config.file_selection.delete_missing_args = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list.push(sentinel_entry("never-existed.txt"));

    // Should not error even though the destination path does not exist.
    ctx.process_missing_args_sentinels(
        dest,
        #[cfg(unix)]
        None,
        &mut TestDeletionWriter,
    )
    .unwrap();
}

/// `--dry-run` reports the deletion and leaves the destination alone.
///
/// Why this matters: upstream still reaches `delete_item()` under `dry_run`;
/// only `do_unlink()` turns into a no-op (syscall.c:1240-1242), so
/// `log_delete()` tells the user what a real run would remove. Staying silent
/// hides the one effect `--delete-missing-args` has.
#[cfg(unix)]
#[test]
fn receiver_sentinel_dry_run_reports_without_deleting() {
    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    std::fs::write(dest.join("ghost.txt"), b"stale").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.file_selection.delete_missing_args = true;
    config.flags.dry_run = true;
    config.connection.client_mode = false;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list.push(sentinel_entry("ghost.txt"));

    let mut writer = CapturingDeletionWriter::default();
    ctx.process_missing_args_sentinels(dest, None, &mut writer)
        .unwrap();

    assert!(
        dest.join("ghost.txt").exists(),
        "dry_run must not perform any deletion",
    );
    assert_eq!(writer.lines, vec!["*deleting   ghost.txt".to_owned()]);
}

/// Under `--delete` a mode-0 sentinel naming a populated directory removes
/// it with its contents: `del_opts` carries `DEL_RECURSE` for `delete_mode`
/// (generator.c:1995), so `delete_dir_contents()` empties it first.
#[test]
fn receiver_sentinel_removes_directory_recursively_under_delete() {
    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    let dir = dest.join("ghost-dir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("inner.txt"), b"inner").unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.file_selection.delete_missing_args = true;
    config.flags.delete = true;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list.push(sentinel_entry("ghost-dir"));

    ctx.process_missing_args_sentinels(
        dest,
        #[cfg(unix)]
        None,
        &mut TestDeletionWriter,
    )
    .unwrap();

    assert!(
        !dir.exists(),
        "sentinel must remove the named directory and its contents",
    );
}

/// Without `--delete` or `--force` a populated directory survives its
/// sentinel, and only the notice reaches the client.
///
/// Why this matters: `del_opts` lacks `DEL_RECURSE` here (generator.c:1995),
/// so upstream's `delete_dir_contents()` refuses any populated directory
/// (delete.c:258-261) and reports `cannot delete non-empty directory: %s` at
/// FINFO (delete.c:260-263). Recursing anyway silently destroys a whole tree
/// the user never asked to delete. An empty directory is still removed.
#[cfg(unix)]
#[test]
fn receiver_sentinel_keeps_populated_directory_without_del_recurse() {
    let temp_dir = TempDir::new().unwrap();
    let dest = temp_dir.path();

    let dir = dest.join("ghost-dir");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/inner.txt"), b"inner").unwrap();
    std::fs::create_dir(dest.join("empty-dir")).unwrap();

    let handshake = test_handshake();
    let mut config = test_config();
    config.file_selection.delete_missing_args = true;
    config.connection.client_mode = false;
    config.args = vec![OsString::from(dest.to_str().unwrap())];
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    ctx.file_list
        .push(FileEntry::new_directory(".".into(), 0o755));
    ctx.file_list.push(sentinel_entry("empty-dir"));
    ctx.file_list.push(sentinel_entry("ghost-dir"));

    let mut writer = CapturingDeletionWriter::default();
    ctx.process_missing_args_sentinels(dest, None, &mut writer)
        .unwrap();

    assert!(
        dir.join("sub/inner.txt").is_file(),
        "a populated directory must be kept without DEL_RECURSE",
    );
    assert!(
        !dest.join("empty-dir").exists(),
        "an empty directory is still removed",
    );
    // The removal travels as MSG_DELETED like any other deletion
    // (log.c:1061), so a pushing client itemizes it.
    assert_eq!(
        writer.lines,
        vec![
            "*deleting   empty-dir/".to_owned(),
            "cannot delete non-empty directory: ghost-dir".to_owned(),
        ],
    );
}
