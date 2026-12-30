//! Per-directory delete over INC_RECURSE segments (`delete_in_segment`).
//!
//! Under INC_RECURSE a directory's names arrive in its own sub-list, possibly
//! long after the walk started. Upstream deletes in a directory only when that
//! sub-list becomes `cur_flist` and probes only that list
//! (generator.c:3317-3335, generator.c:408), so a name is never judged before
//! its directory's complete list is in hand. These tests pin that scope, the
//! gates upstream applies before `delete_in_dir()` touches a directory, and the
//! run-wide state the per-directory deletes share: one `--max-delete` budget
//! reported once (generator.c:3454-3459), one `NDX_DEL_STATS` tally, and the
//! sticky `IOERR_GENERAL` guard (generator.c:365-372).
//!
//! Every fixture is the same four-segment tree: segment 0 is the root's
//! sub-list (`.`, `a`, `b`, `c`), and segments 1-3 hold `a/k`, `b/k` and `c/k`,
//! each parented on its directory's `dir_flist` slot.

use std::ffi::OsString;
use std::path::Path;

use protocol::CompatibilityFlags;
use protocol::codec::NDX_FLIST_OFFSET;
use protocol::flist::{FileEntry, FileListWriter};

use super::super::super::ReceiverContext;
use super::super::super::directory::FailedDirectories;
use super::super::super::file_list::DirFlist;
use super::super::super::stats::TransferStats;
use super::super::super::transfer::DeletePassPhase;
use super::super::support::{TestDeletionWriter, test_config, test_handshake};
use crate::config::ServerConfig;
use crate::generator::io_error_flags::{IOERR_DEL_LIMIT, IOERR_GENERAL};

const DIRS: [&str; 3] = ["a", "b", "c"];

/// Destination with `k` (listed) and `x` (extraneous) in every directory, plus
/// an extraneous `x` at the root.
fn populate(dest: &Path) {
    std::fs::write(dest.join("x"), b"x").unwrap();
    for dir in DIRS {
        std::fs::create_dir(dest.join(dir)).unwrap();
        std::fs::write(dest.join(dir).join("k"), b"k").unwrap();
        std::fs::write(dest.join(dir).join("x"), b"x").unwrap();
    }
}

/// `--delete-during` receiver config for `dest`, adjusted by `tweak`.
fn config(dest: &Path, tweak: impl FnOnce(&mut ServerConfig)) -> ServerConfig {
    let mut config = test_config();
    config.flags.delete = true;
    config.args = vec![OsString::from(dest.as_os_str())];
    tweak(&mut config);
    config
}

/// Receiver holding the four segments of the fixture tree.
fn receiver(config: ServerConfig) -> ReceiverContext {
    let mut handshake = test_handshake();
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = vec![FileEntry::new_directory(".".into(), 0o755)].into();
    ctx.file_list.extend(
        DIRS.iter()
            .map(|dir| FileEntry::new_directory((*dir).into(), 0o755)),
    );
    ctx.file_list.extend(
        DIRS.iter()
            .map(|dir| FileEntry::new_file(format!("{dir}/k").into(), 1, 0o644)),
    );
    ctx.ndx_segments = vec![(0, 1), (4, 6), (5, 8), (6, 10)];
    ctx.segment_parent_dir_ndx = vec![Some(0), Some(1), Some(2), Some(3)];
    ctx.dir_flist = DirFlist::with_active([".", "a", "b", "c"]);
    ctx
}

/// Runs `delete_in_segment` for `segment`, with nothing failed.
fn delete_segment(
    ctx: &mut ReceiverContext,
    segment: usize,
    dest: &Path,
    stats: &mut TransferStats,
) -> std::io::Result<()> {
    ctx.delete_in_segment(
        segment,
        dest,
        #[cfg(unix)]
        None,
        &FailedDirectories::new(),
        &mut TestDeletionWriter,
        stats,
    )
}

fn exists(dest: &Path, rel: &str) -> bool {
    dest.join(rel).symlink_metadata().is_ok()
}

/// Counts drained Info events whose message is `text`.
fn count_info(text: &str) -> usize {
    logging::drain_events()
        .into_iter()
        .filter(|event| {
            matches!(event, logging::DiagnosticEvent::Info { message, .. } if message == text)
        })
        .count()
}

/// Walking only the root's sub-list deletes the root's extraneous entry and
/// nothing inside `a`, `b` or `c`, whose own sub-lists decide them later. A
/// keep-set wider than the one sub-list would see those directories with no
/// children and condemn their listed `k` files.
#[test]
fn root_segment_deletes_only_in_the_root() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |_| {}));
    let mut stats = TransferStats::default();

    delete_segment(&mut ctx, 0, dest, &mut stats).unwrap();

    assert!(!exists(dest, "x"), "the root's extraneous entry is deleted");
    for dir in DIRS {
        assert!(exists(dest, &format!("{dir}/k")), "{dir}/k is listed");
        assert!(
            exists(dest, &format!("{dir}/x")),
            "{dir}/x waits for {dir}'s own sub-list"
        );
    }
}

/// A name protects only the entry of the same directory: an `x` the segment
/// lists under another directory does not shield `a/x`.
///
/// upstream: generator.c:408 `flist_find_ignore_dirness()` compares full
/// names through `f_name_cmp()`, dirname included.
#[test]
fn a_same_named_entry_of_another_directory_protects_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |_| {}));
    ctx.file_list
        .whole_mut()
        .insert(5, FileEntry::new_file("c/x".into(), 1, 0o644));
    ctx.ndx_segments = vec![(0, 1), (4, 6), (6, 9), (7, 11)];
    let mut stats = TransferStats::default();

    delete_segment(&mut ctx, 1, dest, &mut stats).unwrap();

    assert!(!exists(dest, "a/x"), "c/x must not protect a/x");
    assert!(exists(dest, "a/k"));
}

/// Each segment deletes in its own parent only, and the counts accumulate into
/// the single tally the goodbye `NDX_DEL_STATS` frame carries.
///
/// upstream: delete.c:350-365 bumps one global `stats.deleted_*`, written once
/// by main.c:251-264 `write_del_stats()`.
#[test]
fn segment_deletions_accumulate_into_one_tally() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |_| {}));
    let mut stats = TransferStats::default();

    for segment in 0..4 {
        delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
    }

    for dir in DIRS {
        assert!(exists(dest, &format!("{dir}/k")));
        assert!(!exists(dest, &format!("{dir}/x")));
    }
    assert_eq!(ctx.effective_del_stats().files, 4);
    assert_eq!(stats.io_error, 0);
}

/// `--max-delete=2` over three directories with one extraneous file each:
/// the cap spans the segments, so exactly two are deleted, the third is
/// counted as skipped, and nothing is reported until the walk ends - then one
/// warning and `IOERR_DEL_LIMIT`.
///
/// upstream: delete.c:307-308 tests the run-wide `stats.deleted_files`, and
/// generator.c:3454-3459 reports `skipped_deletes` once after every deletion.
#[test]
fn max_delete_budget_spans_segments_and_reports_once() {
    logging::init(logging::VerbosityConfig::from_verbose_level(0));
    let _ = logging::drain_events();
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    for dir in DIRS {
        std::fs::create_dir(dest.join(dir)).unwrap();
        std::fs::write(dest.join(dir).join("x"), b"x").unwrap();
    }
    let mut ctx = receiver(config(dest, |c| c.deletion.max_delete = Some(2)));
    let mut stats = TransferStats::default();

    for segment in 0..4 {
        delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
    }

    let survivors: Vec<_> = DIRS
        .iter()
        .filter(|dir| exists(dest, &format!("{dir}/x")))
        .collect();
    assert_eq!(survivors, [&"c"], "the cap stops the third deletion");
    assert_eq!(ctx.skipped_deletes.get(), 1);
    let warning = "Deletions stopped due to --max-delete limit (1 skipped)";
    assert_eq!(count_info(warning), 0, "nothing is reported mid-walk");
    assert_eq!(stats.io_error & IOERR_DEL_LIMIT, 0);

    let mut writer = WarningCapture::default();
    assert_eq!(
        ctx.finish_delete_limit(&mut writer, ctx.skipped_deletes.get()),
        IOERR_DEL_LIMIT
    );
    assert_eq!(
        writer.warnings,
        [format!("{warning}\n")],
        "one warning for the whole walk, framed for the client as MSG_WARNING"
    );
}

/// Records the `MSG_WARNING` frames a server receiver sends its client.
#[derive(Default)]
struct WarningCapture {
    warnings: Vec<String>,
}

impl std::io::Write for WarningCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl crate::writer::MsgInfoSender for WarningCapture {
    fn send_msg_info(&mut self, _data: &[u8]) -> std::io::Result<()> {
        Ok(())
    }

    fn send_msg_warning(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.warnings
            .push(String::from_utf8_lossy(data).into_owned());
        Ok(())
    }
}

/// A general I/O error folded in before segment 2 stops every later
/// deletion, earlier ones stand, and the notice prints once; `--ignore-errors`
/// keeps deleting.
///
/// upstream: generator.c:365-372 - the sticky `io_error & IOERR_GENERAL &&
/// !ignore_errors` test with its static `already_warned`.
#[test]
fn io_error_before_a_segment_stops_later_deletes() {
    logging::init(logging::VerbosityConfig::from_verbose_level(0));
    let _ = logging::drain_events();
    let notice = "IO error encountered -- skipping file deletion";
    for ignore_errors in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest);
        let mut ctx = receiver(config(dest, |c| {
            // A pulling client prints the notice itself; a server forwards it.
            c.connection.client_mode = true;
            c.deletion.ignore_errors = ignore_errors;
        }));
        let mut stats = TransferStats::default();

        for segment in 0..4 {
            if segment == 2 {
                stats.io_error |= IOERR_GENERAL;
            }
            delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
        }

        assert!(!exists(dest, "a/x"), "a was walked before the error");
        for dir in ["b", "c"] {
            assert_eq!(
                exists(dest, &format!("{dir}/x")),
                !ignore_errors,
                "{dir}/x (ignore_errors={ignore_errors})"
            );
        }
        assert_eq!(
            count_info(notice),
            usize::from(!ignore_errors),
            "notice count (ignore_errors={ignore_errors})"
        );
    }
}

/// All sub-lists are in before the walk starts, and `b`'s trailer carries an
/// I/O error: `a`, walked before `b`, is still deleted in. `--hard-links`
/// reads lists ahead, so there the error counts for `a` too.
///
/// upstream: generator.c:3376-3377 reads the next list only once the current
/// one is done; generator.c:3309-3315 is the `--hard-links` lookahead.
#[test]
fn a_later_lists_trailer_error_does_not_stop_an_earlier_directory() {
    logging::init(logging::VerbosityConfig::from_verbose_level(0));
    // (hard_links, ignore_errors, what is left of [a/x, b/x, c/x])
    for (hard_links, ignore_errors, left) in [
        (false, false, [false, true, true]),
        (true, false, [true, true, true]),
        (false, true, [false, false, false]),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest);
        let mut handshake = test_handshake();
        handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
        let mut ctx = ReceiverContext::new_for_test(
            &handshake,
            config(dest, |c| {
                c.connection.client_mode = true;
                c.flags.hard_links = hard_links;
                c.deletion.ignore_errors = ignore_errors;
            }),
        );
        let mut writer = FileListWriter::new(ctx.protocol());
        let mut encode = |entries: &[FileEntry], io_error| {
            let mut wire = Vec::new();
            for entry in entries {
                writer.write_entry(&mut wire, entry).unwrap();
            }
            writer.write_end(&mut wire, io_error).unwrap();
            std::io::Cursor::new(wire)
        };
        let root = [".", "a", "b", "c"].map(|d| FileEntry::new_directory(d.into(), 0o755));
        ctx.receive_file_list(&mut encode(&root, None)).unwrap();
        for (slot, dir) in (1..).zip(DIRS) {
            let list = [FileEntry::new_file(format!("{dir}/k").into(), 1, 0o644)];
            let io_error = (dir == "b").then_some(IOERR_GENERAL);
            ctx.receive_one_extra_segment(&mut encode(&list, io_error), NDX_FLIST_OFFSET - slot, 0)
                .unwrap();
        }
        assert_eq!(
            ctx.list_io_error_at(4),
            ctx.flist_reader_io_error(),
            "a segment without a recorded value takes every error received"
        );
        let mut stats = TransferStats::default();

        for segment in 0..4 {
            stats.io_error |= ctx.list_io_error_at(segment);
            delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
        }

        assert_eq!(
            DIRS.map(|dir| exists(dest, &format!("{dir}/x"))),
            left,
            "hard_links={hard_links} ignore_errors={ignore_errors}"
        );
        assert_eq!(
            stats.io_error & IOERR_GENERAL != 0,
            !ignore_errors,
            "the error still reaches the exit code"
        );
    }
}

/// A parent that is not a content directory (an implied `--relative` parent)
/// is never scanned, and neither is one whose creation failed.
///
/// upstream: generator.c:3328-3337 - `FLAG_MISSING_DIR` skips the directory,
/// and without `FLAG_CONTENT_DIR` it only gets change_local_filter_dir().
#[test]
fn non_content_and_failed_parents_are_not_scanned() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |_| {}));
    ctx.dir_flist.revoke_content_dir(Path::new("a"));
    let mut failed = FailedDirectories::new();
    failed.mark_failed("b");
    let mut stats = TransferStats::default();

    for segment in 1..4 {
        ctx.delete_in_segment(
            segment,
            dest,
            #[cfg(unix)]
            None,
            &failed,
            &mut TestDeletionWriter,
            &mut stats,
        )
        .unwrap();
    }

    assert!(exists(dest, "a/x"), "a is not a content directory");
    assert!(exists(dest, "b/x"), "b failed to be created");
    assert!(!exists(dest, "c/x"), "c is scanned");
}

/// A segment that is not resident - reclaimed, or never received - has no
/// names to build a keep-set from, so the per-directory delete refuses rather
/// than deleting against nothing.
#[test]
fn delete_in_a_reclaimed_or_missing_segment_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |_| {}));
    ctx.first_segment_idx = 2;
    let mut stats = TransferStats::default();

    for segment in [1, 4] {
        assert!(
            delete_segment(&mut ctx, segment, dest, &mut stats).is_err(),
            "segment {segment} is not resident"
        );
    }
    for dir in DIRS {
        assert!(exists(dest, &format!("{dir}/x")), "nothing is deleted");
    }
    assert!(exists(dest, "x"));
}

/// A whole-list sweep after a segment was reclaimed would build its keep-set
/// without that segment's names, so it fails the transfer in every build
/// instead of deleting. The `--delete-delay` execution, which replays victims
/// already decided, is not a sweep and still runs.
#[test]
fn whole_list_sweep_after_reclaim_fails_and_deletes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |_| {}));
    ctx.flist_eof = true;
    ctx.first_segment_idx = 1;
    let mut stats = TransferStats::default();

    let result = ctx.run_receiver_delete_pass(
        DeletePassPhase::Early,
        dest,
        #[cfg(unix)]
        None,
        &mut TestDeletionWriter,
        &mut stats,
    );

    assert!(result.is_err(), "an incomplete keep-set must not be swept");
    assert!(exists(dest, "x"));
    for dir in DIRS {
        assert!(exists(dest, &format!("{dir}/x")), "nothing is deleted");
    }

    let mut delay = receiver(config(dest, |c| c.deletion.late_delete = true));
    delay.flist_eof = true;
    delay.first_segment_idx = 1;
    delay
        .run_receiver_delete_pass(
            DeletePassPhase::Late,
            dest,
            #[cfg(unix)]
            None,
            &mut TestDeletionWriter,
            &mut stats,
        )
        .expect("the delay execution needs no file list");
}

/// A per-directory `.rsync-filter` that an earlier segment already landed in
/// the root protects a matching entry of a later segment's directory; with the
/// merge file absent the same entry is deleted (the opposed control).
///
/// upstream: generator.c:375 delete_in_dir() -> change_local_filter_dir()
/// reloads the destination merge files as each sub-list is walked, so a merge
/// file the walk has already transferred governs every later directory.
#[test]
fn rsync_filter_landed_by_an_earlier_segment_protects_a_later_child() {
    for landed in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest);
        std::fs::write(dest.join("a/old.bak"), b"bak").unwrap();
        if landed {
            std::fs::write(dest.join(".rsync-filter"), b"- *.bak\n").unwrap();
        }
        let mut ctx = receiver(config(dest, |_| {}));
        ctx.file_list
            .whole_mut()
            .insert(4, FileEntry::new_file(".rsync-filter".into(), 8, 0o644));
        ctx.ndx_segments = vec![(0, 1), (5, 7), (6, 9), (7, 11)];
        let mut chain = ::filters::FilterChain::empty();
        chain.add_merge_config(::filters::DirMergeConfig::new(".rsync-filter"));
        ctx.set_filter_chain(chain);
        let mut stats = TransferStats::default();

        delete_segment(&mut ctx, 1, dest, &mut stats).unwrap();

        assert_eq!(exists(dest, "a/old.bak"), landed, "landed={landed}");
        assert!(!exists(dest, "a/x"), "an unprotected extra is deleted");
        assert!(exists(dest, "a/k"));
    }
}

/// `--delete-delay` records each segment's victims without unlinking them;
/// the late site unlinks them all after the walk.
///
/// upstream: generator.c:413-414 remember_delete() inside delete_in_dir(),
/// generator.c:3449-3450 do_delayed_deletions() after generate_files()'s walk.
#[test]
fn delete_delay_collects_per_segment_and_unlinks_late() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path();
    populate(dest);
    let mut ctx = receiver(config(dest, |c| c.deletion.late_delete = true));
    ctx.flist_eof = true;
    let mut stats = TransferStats::default();

    for segment in 0..4 {
        delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
    }
    assert!(exists(dest, "x"), "nothing is unlinked during the walk");
    for dir in DIRS {
        assert!(exists(dest, &format!("{dir}/x")));
    }
    assert_eq!(ctx.delayed_delete_victims.len(), 4);

    ctx.run_receiver_delete_pass(
        DeletePassPhase::Late,
        dest,
        #[cfg(unix)]
        None,
        &mut TestDeletionWriter,
        &mut stats,
    )
    .unwrap();
    assert!(!exists(dest, "x"));
    for dir in DIRS {
        assert!(!exists(dest, &format!("{dir}/x")));
        assert!(exists(dest, &format!("{dir}/k")));
    }
    assert_eq!(ctx.effective_del_stats().files, 4);
}

/// Without a delete mode, or in `--list-only`, the per-directory delete does
/// nothing.
#[test]
fn per_directory_delete_needs_a_during_walk_mode() {
    type Tweak = fn(&mut ServerConfig);
    let cases: [(&str, Tweak); 3] = [
        ("no --delete", |c| c.flags.delete = false),
        ("--list-only", |c| c.flags.list_only = true),
        ("--delete-after", |c| {
            c.deletion.delete_after = true;
            c.deletion.late_delete = true;
        }),
    ];
    for (name, tweak) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest);
        let mut ctx = receiver(config(dest, tweak));
        let mut stats = TransferStats::default();

        for segment in 0..4 {
            delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
        }
        assert!(exists(dest, "x"), "{name}: nothing is deleted");
        assert!(exists(dest, "a/x"), "{name}: nothing is deleted");
    }
}

/// A general I/O error that arrives mid-walk withholds only the decisions made
/// after it. `--delete-during` has already unlinked the extras of the
/// directories walked first; `--delete-delay` has only recorded them, and its
/// late execution must still unlink them - it is not a second decision point.
/// Both modes end with the same tree: `x` and `a/x` gone, `b/x` and `c/x`
/// kept. Gating the delay execution on the error leaves the recorded victims
/// behind, diverging from upstream.
///
/// upstream: generator.c:365-372 gates delete_in_dir(), which is where
/// generator.c:412-414 remember_delete() records a delay victim;
/// generator.c:317-339 do_delayed_deletions() replays every record with no
/// io_error test.
#[test]
fn io_error_mid_walk_keeps_delay_victims_recorded_before_it() {
    for delay in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path();
        populate(dest);
        let mut ctx = receiver(config(dest, |c| c.deletion.late_delete = delay));
        ctx.flist_eof = true;
        let mut stats = TransferStats::default();

        for segment in 0..4 {
            if segment == 2 {
                stats.io_error |= IOERR_GENERAL;
                assert_eq!(
                    exists(dest, "a/x"),
                    delay,
                    "at the error, only during has unlinked a/x (delay={delay})"
                );
            }
            delete_segment(&mut ctx, segment, dest, &mut stats).unwrap();
        }
        ctx.run_receiver_delete_pass(
            DeletePassPhase::Late,
            dest,
            #[cfg(unix)]
            None,
            &mut TestDeletionWriter,
            &mut stats,
        )
        .unwrap();

        for (rel, kept) in [("x", false), ("a/x", false), ("b/x", true), ("c/x", true)] {
            assert_eq!(exists(dest, rel), kept, "{rel} (delay={delay})");
        }
    }
}

/// The `--hard-links` lookahead waits for the sender, so it runs only where an
/// error that arrives later could still stop a deletion of the walk.
///
/// upstream: generator.c `generate_files()` (the lookahead, and when
/// `delete_in_dir()` is called), `delete_in_dir()` (`!ignore_errors`).
#[test]
fn hard_link_lookahead_runs_only_where_an_error_can_stop_a_deletion() {
    type Tweak = fn(&mut ServerConfig);
    let cases: [(&str, Tweak, bool); 7] = [
        ("--delete-during", |_| {}, true),
        ("--delete-delay", |c| c.deletion.late_delete = true, true),
        ("--dry-run", |c| c.flags.dry_run = true, true),
        ("no -H", |c| c.flags.hard_links = false, false),
        ("no --delete", |c| c.flags.delete = false, false),
        (
            "--ignore-errors",
            |c| c.deletion.ignore_errors = true,
            false,
        ),
        ("--list-only", |c| c.flags.list_only = true, false),
    ];
    for (name, tweak, wanted) in cases {
        let ctx = receiver(config(Path::new("/unused"), |c| {
            c.flags.hard_links = true;
            tweak(c);
        }));
        assert_eq!(ctx.needs_hard_link_lookahead(), wanted, "{name}");
    }
}
