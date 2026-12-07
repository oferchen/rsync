//! Error-classification and continue-on-error tests for the delete emitter.
//!
//! Mirrors upstream `delete.c:141-164` continue-on-error semantics and the
//! `cleanup.c:_exit_cleanup()` exit-code mapping.

use std::io;
use std::path::PathBuf;

use super::super::super::{DeleteEntryKind, DeletePlanMap, DirTraversalCursor};
use super::super::policy::{IOERR_GENERAL, IOERR_VANISHED_ONLY};
use super::super::{
    DeleteEmitter, DeleteEvent, EMITTER_PARTIAL_EXIT_CODE, EMITTER_VANISHED_EXIT_CODE,
    EmitterErrorPolicy,
};
use super::{ScriptedDeleteFs, entry, plan};

#[test]
fn non_empty_dir_is_emptied_before_its_rmdir() {
    // The directory `d/sub` has a published nested plan with two
    // entries. Upstream `delete_item` runs `delete_dir_contents` before
    // it ever calls `rmdir` (`delete.c:205-226`), so the nested plan
    // must drain (in plan order) and only then may the directory itself
    // be removed. The recording fake accepts any `rmdir`, so an emitter
    // that tried `rmdir` first would record `d/sub` alone and never
    // reach the contents.
    let fs = ScriptedDeleteFs::new();
    let plans = DeletePlanMap::new();
    plans.insert(plan("d", vec![entry("sub", DeleteEntryKind::Dir)]));
    plans.insert(plan(
        "d/sub",
        vec![
            entry("inner-file", DeleteEntryKind::File),
            entry("inner-link", DeleteEntryKind::Symlink),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter.emit_all().expect("drain succeeds");

    // Expected sequence: inner-file unlink, inner-link unlink, then the
    // single rmdir(sub).
    let events = emitter.fs().events();
    assert_eq!(
        events,
        vec![
            DeleteEvent {
                path: PathBuf::from("d/sub/inner-file"),
                kind: DeleteEntryKind::File,
            },
            DeleteEvent {
                path: PathBuf::from("d/sub/inner-link"),
                kind: DeleteEntryKind::Symlink,
            },
            DeleteEvent {
                path: PathBuf::from("d/sub"),
                kind: DeleteEntryKind::Dir,
            },
        ],
    );
    assert_eq!(emitter.io_error(), 0);
    assert_eq!(emitter.stats().dirs, 1);
}

#[test]
fn non_empty_dir_after_peel_reports_notice_without_error() {
    // The directory `d/sub` still holds filtered/perishable content after
    // its nested plan drains, so the retried `rmdir` reports ENOTEMPTY a
    // second time. Upstream (delete.c:178-180 / :260-262) prints
    // "cannot delete non-empty directory: <dir>" via FINFO and treats the
    // outcome as DR_NOT_EMPTY: the user must learn the directory survived,
    // but the run neither counts it as deleted nor records an I/O error, so
    // the exit code stays 0. The scripted ENOTEMPTY models the post-peel
    // rmdir failing. The emitter hands the directory back; its caller prints
    // the notice with the transfer-relative name.
    let fs = ScriptedDeleteFs::new().fail("d/sub", io::ErrorKind::DirectoryNotEmpty);
    let plans = DeletePlanMap::new();
    plans.insert(plan("d", vec![entry("sub", DeleteEntryKind::Dir)]));
    plans.insert(plan("d/sub", vec![entry("inner", DeleteEntryKind::File)]));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter
        .emit_all()
        .expect("drain succeeds despite non-empty dir");

    // The peeled entry was unlinked, but the surviving directory is neither
    // counted nor treated as an error.
    assert_eq!(
        emitter.fs().events(),
        vec![DeleteEvent {
            path: PathBuf::from("d/sub/inner"),
            kind: DeleteEntryKind::File,
        }],
    );
    assert_eq!(emitter.stats().dirs, 0);
    assert_eq!(emitter.io_error(), 0);
    assert_eq!(emitter.exit_code(), 0);

    assert_eq!(emitter.take_not_empty(), vec![PathBuf::from("d/sub")]);
}

#[test]
fn dir_without_plan_is_peeled_via_remove_dir_all() {
    // When `d/orphan` has no published plan, the directory must route
    // through `DeleteFs::remove_dir_all`, mirroring upstream's
    // `delete_dir_contents` peel ahead of the `rmdir`.
    let fs = ScriptedDeleteFs::new();
    let plans = DeletePlanMap::new();
    plans.insert(plan("d", vec![entry("orphan", DeleteEntryKind::Dir)]));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter.emit_all().expect("drain succeeds");

    // The recorder logs `remove_dir_all` as a single Dir event on
    // the directory path.
    assert_eq!(
        emitter.fs().events(),
        vec![DeleteEvent {
            path: PathBuf::from("d/orphan"),
            kind: DeleteEntryKind::Dir,
        }],
    );
    assert_eq!(emitter.io_error(), 0);
    assert_eq!(emitter.stats().dirs, 1);
}

#[test]
fn nonfatal_error_in_middle_keeps_draining_and_sets_io_error() {
    // The middle entry fails with EBUSY (Other). Continue policy is
    // on by default, so subsequent entries must still process and
    // io_error must reflect IOERR_GENERAL.
    let fs = ScriptedDeleteFs::new().fail("d/middle", io::ErrorKind::Other);
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("first", DeleteEntryKind::File),
            entry("middle", DeleteEntryKind::File),
            entry("last", DeleteEntryKind::File),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter.emit_all().expect("drain succeeds on non-fatal err");

    let paths: Vec<PathBuf> = emitter
        .fs()
        .events()
        .iter()
        .map(|e| e.path.clone())
        .collect();
    // `middle` was never recorded because it errored before the
    // recording branch. `first` and `last` both succeeded.
    assert_eq!(
        paths,
        vec![PathBuf::from("d/first"), PathBuf::from("d/last")],
    );
    assert_eq!(emitter.io_error(), IOERR_GENERAL);
    assert_eq!(emitter.exit_code(), EMITTER_PARTIAL_EXIT_CODE);
    // Only successful entries bump the stats.
    assert_eq!(emitter.stats().files, 2);
}

#[test]
fn eperm_is_nonfatal_and_continues() {
    // EPERM on a destination entry is NOT fatal: upstream
    // (delete.c:259-270) logs FERROR_XFER, sets io_error |= IOERR_GENERAL,
    // and keeps deleting the remaining siblings. The drain must therefore
    // process `third`, record IOERR_GENERAL, and finish without surfacing
    // an aborting error.
    let fs = ScriptedDeleteFs::new().fail("d/second", io::ErrorKind::PermissionDenied);
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("first", DeleteEntryKind::File),
            entry("second", DeleteEntryKind::File),
            entry("third", DeleteEntryKind::File),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter
        .emit_all()
        .expect("EPERM is non-fatal and the drain continues");

    let paths: Vec<PathBuf> = emitter
        .fs()
        .events()
        .iter()
        .map(|e| e.path.clone())
        .collect();
    // `second` errored before the recording branch; `first` and `third`
    // both succeeded because the drain did not abort.
    assert_eq!(
        paths,
        vec![PathBuf::from("d/first"), PathBuf::from("d/third")]
    );
    assert_eq!(emitter.io_error(), IOERR_GENERAL);
    assert_eq!(emitter.exit_code(), EMITTER_PARTIAL_EXIT_CODE);
    assert_eq!(emitter.stats().files, 2);
}

#[test]
fn ignore_errors_suppresses_io_error_flag() {
    // With ignore_errors=true the drain still continues but
    // io_error stays zero - matching upstream `--ignore-errors`.
    let fs = ScriptedDeleteFs::new().fail("d/bad", io::ErrorKind::Other);
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("ok", DeleteEntryKind::File),
            entry("bad", DeleteEntryKind::File),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let policy = EmitterErrorPolicy {
        ignore_errors: true,
        continue_on_error: true,
    };
    let mut emitter = DeleteEmitter::with_policy(fs, plans, cursor, policy);
    emitter.emit_all().expect("drain succeeds");

    assert_eq!(emitter.io_error(), 0);
    assert_eq!(emitter.exit_code(), 0);
    assert_eq!(emitter.stats().files, 1);
}

#[test]
fn vanished_only_maps_to_exit_24() {
    // NotFound on a destination entry is a vanished-race; when it's
    // the sole failure, the run must report exit code 24
    // (RERR_VANISHED), not 23.
    let fs = ScriptedDeleteFs::new().fail("d/gone", io::ErrorKind::NotFound);
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("here", DeleteEntryKind::File),
            entry("gone", DeleteEntryKind::File),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter.emit_all().expect("drain succeeds");

    assert_eq!(emitter.io_error(), IOERR_VANISHED_ONLY);
    assert_eq!(emitter.exit_code(), EMITTER_VANISHED_EXIT_CODE);
    assert_eq!(emitter.stats().files, 1);
}

#[test]
fn continue_off_aborts_on_first_nonfatal_error() {
    // continue_on_error=false stops at the first non-fatal failure
    // and surfaces the error to the caller.
    let fs = ScriptedDeleteFs::new().fail("d/two", io::ErrorKind::Other);
    let plans = DeletePlanMap::new();
    plans.insert(plan(
        "d",
        vec![
            entry("one", DeleteEntryKind::File),
            entry("two", DeleteEntryKind::File),
            entry("three", DeleteEntryKind::File),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let policy = EmitterErrorPolicy {
        ignore_errors: false,
        continue_on_error: false,
    };
    let mut emitter = DeleteEmitter::with_policy(fs, plans, cursor, policy);
    emitter
        .emit_all()
        .expect_err("non-fatal failure aborts when continue is off");

    let paths: Vec<PathBuf> = emitter
        .fs()
        .events()
        .iter()
        .map(|e| e.path.clone())
        .collect();
    assert_eq!(paths, vec![PathBuf::from("d/one")]);
    assert_eq!(emitter.io_error(), IOERR_GENERAL);
}

#[test]
fn dir_with_an_undeletable_child_is_reported_non_empty_without_an_rmdir() {
    // upstream: delete.c:158-163, :210-213 - a child that cannot be
    // removed makes its directory DR_NOT_EMPTY: the notice is printed and
    // no rmdir is attempted. An rmdir here would add a second error line
    // for the directory (ELOOP below an escaping symlink) that rsync
    // never prints.
    let fs = ScriptedDeleteFs::new().fail("d/sub/stuck", io::ErrorKind::PermissionDenied);
    let plans = DeletePlanMap::new();
    plans.insert(plan("d", vec![entry("sub", DeleteEntryKind::Dir)]));
    plans.insert(plan(
        "d/sub",
        vec![
            entry("gone", DeleteEntryKind::File),
            entry("stuck", DeleteEntryKind::File),
        ],
    ));
    let mut cursor = DirTraversalCursor::new(PathBuf::from("d"));
    cursor.observe_segment(PathBuf::from("d"), &[]);

    let mut emitter = DeleteEmitter::new(fs, plans, cursor);
    emitter.emit_all().expect("drain succeeds on non-fatal err");

    let removed: Vec<PathBuf> = emitter.fs().events().into_iter().map(|e| e.path).collect();
    assert_eq!(removed, vec![PathBuf::from("d/sub/gone")]);
    assert_eq!(emitter.take_not_empty(), vec![PathBuf::from("d/sub")]);
    let failed: Vec<PathBuf> = emitter
        .take_failures()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(failed, vec![PathBuf::from("d/sub/stuck")]);
    assert_eq!(emitter.stats().dirs, 0);
    assert_eq!(emitter.exit_code(), EMITTER_PARTIAL_EXIT_CODE);
}
