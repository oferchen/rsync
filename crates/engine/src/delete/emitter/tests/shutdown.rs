//! A shutdown signal ends the drain before its next removal.
//!
//! upstream: rsync.c:896 sig_int() ends the generator between two
//! delete_item() calls, so the entries it had not reached stay and nothing is
//! reported for them.

use std::io;
use std::path::PathBuf;

use super::super::super::{DeleteEntryKind, DeletePlanMap, DirTraversalCursor};
use super::super::{DeleteEmitter, DeleteFs, RealDeleteFs};
use super::{ScriptedDeleteFs, entry, plan};

/// Clears the process-global shutdown flag when the test ends.
struct ClearFlag;

impl Drop for ClearFlag {
    fn drop(&mut self) {
        fast_io::signal::reset_shutdown_for_testing();
    }
}

fn cursor() -> DirTraversalCursor {
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);
    cursor
}

fn paths(fs: &ScriptedDeleteFs) -> Vec<PathBuf> {
    fs.events().into_iter().map(|event| event.path).collect()
}

#[test]
fn a_signal_stops_the_plan_before_its_next_entry() {
    let _flag = ClearFlag;
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("a", DeleteEntryKind::File),
            entry("b", DeleteEntryKind::File),
        ],
    ));
    let mut emitter = DeleteEmitter::new(ScriptedDeleteFs::new().signal_at("d/a"), plans, cursor());

    let error = emitter.emit_all().expect_err("the drain stops");

    assert!(fast_io::signal::is_shutdown_error(&error), "{error}");
    assert_eq!(paths(emitter.fs()), [PathBuf::from("d/a")]);
    assert_eq!(emitter.stats().files, 1);
    assert_eq!(emitter.exit_code(), 0, "a stop is not a failed deletion");
}

/// A removal that failed before the signal is still reported.
///
/// upstream: delete.c:374-375 - delete_item() prints the failure at once.
#[test]
fn a_failure_before_the_signal_is_kept() {
    let _flag = ClearFlag;
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("a", DeleteEntryKind::File),
            entry("b", DeleteEntryKind::File),
            entry("c", DeleteEntryKind::File),
        ],
    ));
    let fs = ScriptedDeleteFs::new()
        .fail("d/a", io::ErrorKind::PermissionDenied)
        .signal_at("d/b");
    let mut emitter = DeleteEmitter::new(fs, plans, cursor());

    assert!(
        emitter
            .emit_until_stopped()
            .expect("a stop is not an error")
    );

    assert_eq!(paths(emitter.fs()), [PathBuf::from("d/b")]);
    let failed: Vec<_> = emitter
        .take_failures()
        .into_iter()
        .map(|failure| failure.path)
        .collect();
    assert_eq!(failed, [PathBuf::from("d/a")]);
}

/// The last entry of a doomed directory is gone, so only the check before the
/// `rmdir` keeps the directory.
#[test]
fn a_signal_keeps_the_directory_whose_last_entry_was_removed() {
    let _flag = ClearFlag;
    let plans = DeletePlanMap::new();
    plans.insert(plan("d", vec![entry("sub", DeleteEntryKind::Dir)]));
    plans.insert(plan("d/sub", vec![entry("last", DeleteEntryKind::File)]));
    let fs = ScriptedDeleteFs::new().signal_at("d/sub/last");
    let mut emitter = DeleteEmitter::new(fs, plans, cursor());

    let error = emitter.emit_all().expect_err("the drain stops");

    assert!(fast_io::signal::is_shutdown_error(&error), "{error}");
    assert_eq!(paths(emitter.fs()), [PathBuf::from("d/sub/last")]);
    assert_eq!(emitter.stats().dirs, 0);
}

/// A directory removed as a whole tree stops inside the tree.
#[test]
fn a_raised_flag_stops_a_whole_tree_removal() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let tree = tmp.path().join("tree");
    std::fs::create_dir(&tree).expect("mkdir");
    std::fs::write(tree.join("kept"), b"x").expect("write");
    let _flag = ClearFlag;
    fast_io::signal::mark_shutdown();

    let error = RealDeleteFs::default()
        .remove_dir_all(&tree)
        .expect_err("the removal stops");

    assert!(fast_io::signal::is_shutdown_error(&error), "{error}");
    assert!(tree.join("kept").exists());
}

/// The part of a tree a stop left behind is neither counted nor reported as a
/// failed deletion, and the drain ends there.
#[test]
fn a_stopped_tree_removal_is_not_a_failed_deletion() {
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("tree", DeleteEntryKind::Dir),
            entry("z", DeleteEntryKind::File),
        ],
    ));
    let fs = ScriptedDeleteFs::new().fail("d/tree", io::ErrorKind::Interrupted);
    let mut emitter = DeleteEmitter::new(fs, plans, cursor());

    let error = emitter.emit_all().expect_err("the drain stops");

    assert!(fast_io::signal::is_shutdown_error(&error), "{error}");
    assert!(paths(emitter.fs()).is_empty());
    assert_eq!(emitter.stats().dirs, 0);
    assert_eq!(emitter.exit_code(), 0);
    assert!(emitter.take_failures().is_empty());
}
