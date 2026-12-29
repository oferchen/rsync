// Multi-source `--delete` convergence pins, measured against upstream rsync
// 3.5.0 (flist.c:2827 send_file_list folds every operand into ONE flist;
// flist.c:3710-3728 flist_sort_and_clean keeps the FIRST duplicate;
// generator.c:2362-2365 delete_in_dir sweeps each merged-flist directory once,
// during the walk; generator.c:425-457 do_delete_pass for --delete-before;
// generator.c:3451-3452 for --delete-after).
//
// Each test pins a cell of the measured upstream matrix that oc formerly
// diverged on, plus two already-correct control cells that must not move.

/// Builds the shared two-source fixture:
/// `srcA/{a.txt, common.txt=contentA, sub/{fileA.txt, shared.txt=sharedA}}`,
/// `srcB/{b.txt, common.txt=contentB, sub/{fileB.txt, shared.txt=sharedB}}`,
/// `dest/{junk.txt, a.txt, b.txt, common.txt=stale, sub/{junk_sub.txt, fileB.txt}}`.
/// Every dest entry except `junk.txt`/`sub/junk_sub.txt` is protected by one
/// of the sources; `common.txt` and `sub/shared.txt` are duplicate names whose
/// FIRST source must win.
fn multi_source_delete_fixture(temp: &tempfile::TempDir) -> (PathBuf, PathBuf, PathBuf) {
    let src_a = temp.path().join("srcA");
    let src_b = temp.path().join("srcB");
    let dest = temp.path().join("dest");
    fs::create_dir_all(src_a.join("sub")).expect("create srcA");
    fs::create_dir_all(src_b.join("sub")).expect("create srcB");
    fs::create_dir_all(dest.join("sub")).expect("create dest");
    fs::write(src_a.join("a.txt"), b"onlyA").expect("write a");
    fs::write(src_a.join("common.txt"), b"contentA").expect("write commonA");
    fs::write(src_a.join("sub/fileA.txt"), b"subA").expect("write fileA");
    fs::write(src_a.join("sub/shared.txt"), b"sharedA").expect("write sharedA");
    fs::write(src_b.join("b.txt"), b"onlyB").expect("write b");
    fs::write(src_b.join("common.txt"), b"contentB").expect("write commonB");
    fs::write(src_b.join("sub/fileB.txt"), b"subB").expect("write fileB");
    fs::write(src_b.join("sub/shared.txt"), b"sharedB").expect("write sharedB");
    fs::write(dest.join("junk.txt"), b"junk").expect("write junk");
    fs::write(dest.join("a.txt"), b"onlyA").expect("write dest a");
    fs::write(dest.join("b.txt"), b"onlyB").expect("write dest b");
    fs::write(dest.join("common.txt"), b"stale").expect("write dest common");
    fs::write(dest.join("sub/junk_sub.txt"), b"subjunk").expect("write junk_sub");
    // Stale content (different size) so the quick check always re-copies it,
    // making the sub/ transfer deterministic for the timing pin.
    fs::write(dest.join("sub/fileB.txt"), b"stale-subB").expect("write dest fileB");
    (src_a, src_b, dest)
}

/// Appends a trailing separator so the operand copies its CONTENTS.
fn contents_operand(path: &Path) -> std::ffi::OsString {
    let mut operand = path.to_path_buf().into_os_string();
    operand.push(std::path::MAIN_SEPARATOR.to_string());
    operand
}

fn record_index(
    records: &[LocalCopyRecord],
    action: &LocalCopyAction,
    relative: &str,
) -> Option<usize> {
    records
        .iter()
        .position(|r| r.action() == action && r.relative_path() == Path::new(relative))
}

/// Upstream matrix cell `--delete srcA/ srcB/ dest/`: the merged flist
/// protects every source's entries from the sweep, deletes exactly the two
/// extraneous names, and the FIRST source's copy of a duplicate name wins at
/// every depth (flist.c:3710-3728 "keep the first one").
#[test]
fn multi_source_delete_protects_siblings_and_first_source_wins() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        contents_operand(&src_a),
        contents_operand(&src_b),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(!dest.join("junk.txt").exists(), "extraneous root entry");
    assert!(
        !dest.join("sub/junk_sub.txt").exists(),
        "extraneous sub entry"
    );
    assert_eq!(report.summary().items_deleted(), 2);
    assert!(dest.join("a.txt").exists(), "srcA entry must survive");
    assert!(dest.join("b.txt").exists(), "srcB entry must survive");
    assert!(dest.join("sub/fileA.txt").exists());
    assert!(dest.join("sub/fileB.txt").exists());
    assert_eq!(
        fs::read(dest.join("common.txt")).expect("read common"),
        b"contentA",
        "duplicate root name: FIRST source wins (flist.c:3710-3728)"
    );
    assert_eq!(
        fs::read(dest.join("sub/shared.txt")).expect("read shared"),
        b"sharedA",
        "duplicate nested name: FIRST source wins (flist.c:3710-3728)"
    );

    // Upstream itemizes a duplicate name once - the later copy is dropped
    // from the merged flist, never transferred.
    let common_records = report
        .records()
        .iter()
        .filter(|r| r.relative_path() == Path::new("common.txt"))
        .count();
    assert_eq!(common_records, 1, "one record per merged duplicate name");
    let shared_records = report
        .records()
        .iter()
        .filter(|r| r.relative_path() == Path::new("sub/shared.txt"))
        .count();
    assert_eq!(shared_records, 1, "one record per merged nested duplicate");
}

/// Upstream `--delete` (delete-during) sweeps a directory as the generator
/// reaches it, BEFORE that directory's transfers (generator.c:2362-2365) -
/// never as one deferred pass after every transfer. Formerly oc downgraded a
/// multi-source during sweep to an end-of-run pass.
#[test]
fn multi_source_delete_during_sweeps_each_directory_before_its_transfers() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        contents_operand(&src_a),
        contents_operand(&src_b),
        dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");
    let records = report.records();

    let junk_deleted = record_index(records, &LocalCopyAction::EntryDeleted, "junk.txt")
        .expect("junk.txt deletion record");
    let junk_sub_deleted =
        record_index(records, &LocalCopyAction::EntryDeleted, "sub/junk_sub.txt")
            .expect("sub/junk_sub.txt deletion record");
    let first_copy = records
        .iter()
        .position(|r| matches!(r.action(), LocalCopyAction::DataCopied))
        .expect("at least one copy record");
    let file_b_copied = record_index(records, &LocalCopyAction::DataCopied, "sub/fileB.txt")
        .expect("sub/fileB.txt copy record");

    assert!(
        junk_deleted < first_copy,
        "root sweep must precede the root's transfers (delete at {junk_deleted}, first copy at {first_copy})"
    );
    assert!(
        junk_sub_deleted < file_b_copied,
        "sub/ sweep must precede sub/'s remaining transfers (delete at {junk_sub_deleted}, copy at {file_b_copied})"
    );
}

/// Upstream matrix cell `--delete-before srcA/ srcB/ dest/`: one delete pass
/// over the merged flist (generator.c:425-457 do_delete_pass) - a later
/// source's pass must never remove what an earlier source just copied.
/// Formerly oc ran an unprotected pass per source and srcB's pass deleted
/// srcA's freshly copied `a.txt` and `sub/fileA.txt`.
#[test]
fn multi_source_delete_before_preserves_earlier_sources_copies() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        contents_operand(&src_a),
        contents_operand(&src_b),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .delete_before(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest.join("a.txt").exists(),
        "srcA file must survive srcB's pass"
    );
    assert!(
        dest.join("sub/fileA.txt").exists(),
        "srcA nested file must survive srcB's pass"
    );
    assert!(dest.join("b.txt").exists());
    assert!(dest.join("sub/fileB.txt").exists());
    assert!(!dest.join("junk.txt").exists());
    assert!(!dest.join("sub/junk_sub.txt").exists());
    assert_eq!(report.summary().items_deleted(), 2);
}

/// Upstream matrix cell `--delete-after srcA/ srcB/ dest/`: deletions run
/// after every transfer (generator.c:3451-3452) and the duplicate-name winner
/// is still the FIRST source.
#[test]
fn multi_source_delete_after_keeps_end_phase_and_first_source_wins() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        contents_operand(&src_a),
        contents_operand(&src_b),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .delete_after(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");
    let records = report.records();

    assert_eq!(
        fs::read(dest.join("common.txt")).expect("read common"),
        b"contentA",
        "duplicate root name: FIRST source wins under --delete-after too"
    );
    assert_eq!(report.summary().items_deleted(), 2);

    let last_copy = records
        .iter()
        .rposition(|r| matches!(r.action(), LocalCopyAction::DataCopied))
        .expect("copy records");
    let first_delete = records
        .iter()
        .position(|r| matches!(r.action(), LocalCopyAction::EntryDeleted))
        .expect("delete records");
    assert!(
        last_copy < first_delete,
        "--delete-after must delete only after every transfer"
    );
}

/// Upstream matrix cell `--delete srcA/ srcB dest/`: the named directory
/// operand is an entry of the merged flist, so the root sweep must never
/// remove `dest/srcB` - in either operand order. Formerly oc copied the srcB
/// tree and then deleted it wholesale.
#[test]
fn named_directory_operand_survives_sibling_delete_sweep() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        contents_operand(&src_a),
        src_b.into_os_string(),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest.join("srcB").is_dir(),
        "named operand's tree must survive"
    );
    assert!(dest.join("srcB/b.txt").exists());
    assert!(dest.join("srcB/sub/fileB.txt").exists());
    // Extraneous entries unprotected by the merged view are still deleted:
    // junk.txt, b.txt (srcB lands under dest/srcB, not the root), and the
    // sub/ strays srcB no longer protects.
    assert!(!dest.join("junk.txt").exists());
    assert!(!dest.join("b.txt").exists());
    assert!(!dest.join("sub/junk_sub.txt").exists());
    assert!(!dest.join("sub/fileB.txt").exists());
    assert_eq!(report.summary().items_deleted(), 4);
}

/// Same cell with the operand order reversed (`srcB srcA/ dest/`): protection
/// must not depend on which operand queues its sweep first.
#[test]
fn named_directory_operand_first_survives_later_source_sweep() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        src_b.into_os_string(),
        contents_operand(&src_a),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest.join("srcB").is_dir(),
        "named operand's tree must survive"
    );
    assert!(dest.join("srcB/b.txt").exists());
    assert!(!dest.join("junk.txt").exists());
}

/// Upstream matrix cell `--delete srcB/b.txt srcA/ dest/`: a named FILE
/// operand is a merged-flist entry too and must survive the sibling source's
/// root sweep - even though the sweep is queued by an operand processed later.
#[test]
fn named_file_operand_survives_sibling_delete_sweep() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        src_b.join("b.txt").into_os_string(),
        contents_operand(&src_a),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest.join("b.txt").exists(),
        "named file operand must survive the sibling source's sweep"
    );
    assert_eq!(fs::read(dest.join("b.txt")).expect("read b"), b"onlyB");
    assert!(!dest.join("junk.txt").exists());
}

/// Non-vacuity control: the single-source cell already matched upstream and
/// must not move - `b.txt` has no protector here, so it IS deleted along with
/// the strays, and the timing machinery is untouched for one source.
#[test]
fn single_source_delete_cell_unchanged() {
    let temp = tempdir().expect("tempdir");
    let (src_a, _src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![contents_operand(&src_a), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(!dest.join("junk.txt").exists());
    assert!(!dest.join("b.txt").exists(), "unprotected without srcB");
    assert!(!dest.join("sub/junk_sub.txt").exists());
    assert!(
        !dest.join("sub/fileB.txt").exists(),
        "unprotected without srcB"
    );
    assert!(dest.join("a.txt").exists());
    assert!(dest.join("sub/fileA.txt").exists());
    assert_eq!(report.summary().items_deleted(), 4);
}

/// Dry-run cell: upstream reports each deletion once because the merged
/// flist's directory is swept once (generator.c:2362-2365). Two operands
/// visiting the same destination directory must not re-report the sweep the
/// first visit already decided - observable only under `--dry-run`, where no
/// unlink empties the directory between visits.
#[test]
fn multi_source_delete_dry_run_reports_each_deletion_once() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        contents_operand(&src_a),
        contents_operand(&src_b),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::DryRun, options)
        .expect("dry run succeeds");

    let deletion_records = report
        .records()
        .iter()
        .filter(|r| matches!(r.action(), LocalCopyAction::EntryDeleted))
        .count();
    assert_eq!(
        deletion_records, 2,
        "each extraneous entry is reported exactly once"
    );
    assert!(dest.join("junk.txt").exists(), "dry run must not delete");
}

/// Non-vacuity control: two no-trailing-slash operands never sweep the
/// destination ROOT (upstream's flist has no "." entry, so `dest/junk.txt`
/// survives) - already correct before the convergence and pinned so the new
/// root pass cannot over-reach.
#[test]
fn named_operands_without_contents_copy_leave_destination_root_alone() {
    let temp = tempdir().expect("tempdir");
    let (src_a, src_b, dest) = multi_source_delete_fixture(&temp);
    let operands = vec![
        src_a.into_os_string(),
        src_b.into_os_string(),
        dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest.join("junk.txt").exists(),
        "root is not part of the transfer"
    );
    assert!(dest.join("sub/junk_sub.txt").exists());
    assert!(dest.join("srcA/a.txt").exists());
    assert!(dest.join("srcB/b.txt").exists());
    assert_eq!(report.summary().items_deleted(), 0);
}

/// `--delete` with several operands when one of them cannot be read: what is
/// left of the extra files in the directories of the others.
///
/// upstream: generator.c:365-373 deletes nothing once IOERR_GENERAL is known.
mod delete_with_a_failing_operand {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Timing {
        Before,
        During,
        Delay,
        After,
    }

    const TIMINGS: [Timing; 4] = [Timing::Before, Timing::During, Timing::Delay, Timing::After];

    fn options(timing: Timing) -> LocalCopyOptions {
        let options = LocalCopyOptions::default();
        match timing {
            Timing::Before => options.delete_before(true),
            Timing::During => options.delete_during(),
            Timing::Delay => options.delete_delay(true),
            Timing::After => options.delete_after(true),
        }
    }

    /// The source files `s/{a,b,z}/k` and `s/q/b/k`, and `old` in the
    /// destination `d` and in each of its directories.
    fn fixture() -> tempfile::TempDir {
        let temp = tempdir().expect("tempdir");
        for dir in ["s/a", "s/b", "s/z", "s/q/b"] {
            fs::create_dir_all(temp.path().join(dir)).expect("source directory");
            fs::write(temp.path().join(dir).join("k"), b"k").expect("source file");
        }
        for dir in ["d", "d/a", "d/b", "d/z"] {
            fs::create_dir_all(temp.path().join(dir)).expect("destination directory");
            fs::write(temp.path().join(dir).join("old"), b"old").expect("extra file");
        }
        temp
    }

    /// Copies `operands`, which must fail, and returns the names of the
    /// directories whose `old` is left, `.` for the destination itself.
    #[track_caller]
    fn left(
        temp: &tempfile::TempDir,
        operands: &[&str],
        options: LocalCopyOptions,
    ) -> Vec<&'static str> {
        let source = temp.path().join("s");
        let mut args: Vec<OsString> = operands
            .iter()
            .map(|operand| {
                // The dot marks where a --relative name starts, unless the
                // operand has its own.
                let mut arg = source.clone().into_os_string();
                arg.push(if operand.contains("/./") { "/" } else { "/./" });
                arg.push(operand);
                arg
            })
            .collect();
        args.push(temp.path().join("d").into_os_string());
        let copy_links = options.copy_links_enabled();
        let plan = LocalCopyPlan::from_operands(&args).expect("plan");
        let error = plan
            .execute_with_options(LocalCopyExecution::Apply, options)
            .expect_err("an operand fails");
        // A symlink without a referent among merged contents still exits 24.
        let codes: &[i32] = if copy_links { &[23, 24] } else { &[23] };
        assert!(codes.contains(&error.exit_code()), "{operands:?}: {error}");
        [".", "a", "b", "z"]
            .into_iter()
            .filter(|dir| temp.path().join("d").join(dir).join("old").exists())
            .collect()
    }

    /// upstream: flist.c:3033-3037 - ENOENT is a transfer error only.
    #[test]
    fn a_missing_operand_stops_no_deletion() {
        for timing in TIMINGS {
            for inc_recurse in [false, true] {
                for (operands, expected) in [
                    (["b", "nosuch"], vec![".", "a", "z"]),
                    (["nosuch", "b"], vec![".", "a", "z"]),
                    (["b/", "nosuch"], vec![]),
                ] {
                    let temp = fixture();
                    let left = left(&temp, &operands, options(timing).inc_recurse(inc_recurse));
                    // `b/` names its contents: `a`, `b` and `z` are extra.
                    assert_eq!(left, expected, "{operands:?} {timing:?} {inc_recurse}");
                }
            }
        }
    }

    /// The missing operand hides no read error further down: where upstream has
    /// the whole list first, or reads ahead for hard links, nothing is deleted.
    ///
    /// upstream: generator.c:365-373 and generator.c:3309-3315.
    #[cfg(unix)]
    #[test]
    fn a_missing_operand_hides_no_later_read_error() {
        let whole_list_first = [
            options(Timing::Before),
            options(Timing::Before).inc_recurse(true),
            options(Timing::During).inc_recurse(false),
            options(Timing::Delay).inc_recurse(false),
            options(Timing::During).inc_recurse(true).hard_links(true),
            options(Timing::After),
        ];
        for (index, options) in whole_list_first.into_iter().enumerate() {
            for operands in [["a", "b", "nosuch"], ["nosuch", "a", "b"]] {
                let temp = fixture();
                let sub = temp.path().join("s/b/sub");
                fs::create_dir(&sub).expect("source directory");
                std::os::unix::fs::symlink("gone", sub.join("link")).expect("dangling link");
                let options = options.clone().recursive(true).copy_links(true);
                assert_eq!(
                    left(&temp, &operands, options),
                    [".", "a", "b", "z"],
                    "{operands:?} {index}"
                );
            }
        }
    }

    /// `b/sub` cannot be read. With `--hard-links` upstream knows that before it
    /// deletes in `a`, without them only when it reaches `b/sub`. When `b/sub`
    /// can be read, `--hard-links` stops no deletion.
    ///
    /// upstream: generator.c:3309-3315 and generator.c:365-373.
    #[cfg(unix)]
    #[test]
    fn hard_links_make_a_later_read_error_known_first() {
        use std::os::unix::fs::PermissionsExt;

        if rustix::process::geteuid().is_root() {
            return;
        }
        for timing in [Timing::During, Timing::Delay] {
            for (mode, hard_links, expected) in [
                (0o000, true, &["a", "b", "z"][..]),
                (0o000, false, &["z"][..]),
                (0o755, true, &[][..]),
                (0o755, false, &[][..]),
            ] {
                let temp = fixture();
                let (source, dest) = (temp.path().join("s"), temp.path().join("d"));
                let closed = source.join("b/sub");
                fs::create_dir(&closed).expect("source directory");
                let chmod = |mode| {
                    fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).expect("chmod");
                };
                chmod(mode);
                let mut args: Vec<OsString> = ["a", "b", "z"]
                    .map(|name| source.join(name).into_os_string())
                    .into();
                args.push(dest.clone().into_os_string());
                let result = LocalCopyPlan::from_operands(&args)
                    .expect("plan")
                    .execute_with_options(
                        LocalCopyExecution::Apply,
                        options(timing)
                            .inc_recurse(true)
                            .recursive(true)
                            .hard_links(hard_links),
                    );
                chmod(0o755);
                let cell = format!("{timing:?} {mode:o} {hard_links}");
                let code = result.err().map(|error| error.exit_code());
                assert_eq!(code, (mode == 0).then_some(23), "{cell}");
                let kept: Vec<_> = ["a", "b", "z"]
                    .into_iter()
                    .filter(|dir| dest.join(dir).join("old").exists())
                    .collect();
                assert_eq!(kept, expected, "{cell}");
            }
        }
    }

    /// Copies 60 files from `a` before `b`, which holds a dangling link. rsync
    /// 3.5.2 keeps `a/sub/old` when it removes the source files, because it
    /// waits for the first 50 of them and hears of the error meanwhile. A dry
    /// run does not wait, there or here, and names the deletion.
    ///
    /// upstream: generator.c:2864-2865 and io.c:1460-1475.
    #[cfg(unix)]
    #[test]
    fn a_read_error_arrives_early_when_source_files_are_removed() {
        use LocalCopyExecution::{Apply, DryRun};

        for timing in [Timing::During, Timing::Delay] {
            for (remove, mode, early) in [
                (true, Apply, true),
                (false, Apply, false),
                (true, DryRun, false),
                (false, DryRun, false),
            ] {
                let cell = format!("{timing:?} {remove} {mode:?}");
                let temp = fixture();
                let (source, dest) = (temp.path().join("s"), temp.path().join("d"));
                for index in 0..60 {
                    let file = source.join(format!("a/n{index:02}"));
                    fs::write(file, b"n").expect("source file");
                }
                fs::create_dir(source.join("a/sub")).expect("source directory");
                fs::create_dir(dest.join("a/sub")).expect("destination directory");
                fs::write(dest.join("a/sub/old"), b"old").expect("extra file");
                std::os::unix::fs::symlink("gone", source.join("b/link")).expect("dangling link");
                let mut args: Vec<OsString> = ["a", "b", "z"]
                    .map(|name| source.join(".").join(name).into_os_string())
                    .into();
                args.push(dest.clone().into_os_string());
                let mut deleted = Vec::new();
                let mut handler = |record: LocalCopyRecord| {
                    if *record.action() == LocalCopyAction::EntryDeleted {
                        deleted.push(record.relative_path().to_path_buf());
                    }
                };
                let error = LocalCopyPlan::from_operands_with_relative(&args, true)
                    .expect("plan")
                    .execute_with_options_and_handler(
                        mode,
                        options(timing)
                            .inc_recurse(true)
                            .recursive(true)
                            .relative_paths(true)
                            .copy_links(true)
                            .remove_source_files(remove),
                        Some(&mut handler),
                    )
                    .expect_err("dangling link");
                assert!([23, 24].contains(&error.exit_code()), "{cell}: {error}");
                deleted.sort();
                let expected: &[&Path] = if early {
                    &[]
                } else {
                    &[Path::new("a/old"), Path::new("a/sub/old")]
                };
                assert_eq!(deleted, expected, "{cell}");
                for extra in ["a/old", "a/sub/old"] {
                    let kept = early || mode == DryRun;
                    assert_eq!(dest.join(extra).exists(), kept, "{cell}: {extra}");
                }
                assert!(dest.join("b/old").exists() && dest.join("z/old").exists());
            }
        }
    }

    /// Copies `s/b` and `s/q/b` with the merge file `s/q/b/.rules` holding
    /// `rules`, which must end the run before anything is deleted or copied and
    /// without a notice that deletions were skipped. `check` gets the error.
    #[track_caller]
    fn fatal_merge_file(rules: &str, check: impl Fn(&LocalCopyError, &str)) {
        use logging::{DiagnosticEvent, VerbosityConfig, drain_events, init};

        for timing in TIMINGS {
            for inc_recurse in [false, true] {
                for mode in [LocalCopyExecution::DryRun, LocalCopyExecution::Apply] {
                    let cell = format!("{timing:?} {inc_recurse} {mode:?}");
                    let temp = fixture();
                    let (source, dest) = (temp.path().join("s"), temp.path().join("d"));
                    fs::write(source.join("q/b/.rules"), rules).expect("merge file");
                    let args = [source.join("b"), source.join("q/b"), dest.clone()]
                        .map(PathBuf::into_os_string);
                    init(VerbosityConfig::from_verbose_level(0));
                    drain_events();
                    let error = LocalCopyPlan::from_operands(&args)
                        .expect("plan")
                        .execute_with_options(
                            mode,
                            options(timing)
                                .inc_recurse(inc_recurse)
                                .with_filter_program(Some(rules_program())),
                        )
                        .expect_err("fatal merge file");
                    check(&error, &cell);
                    for dir in [".", "a", "b", "z"] {
                        assert!(dest.join(dir).join("old").exists(), "{cell}: {dir}/old");
                        assert!(!dest.join(dir).join("k").exists(), "{cell}: {dir}/k");
                    }
                    let notice = drain_events().into_iter().any(|event| {
                        matches!(event, DiagnosticEvent::Info { message, .. }
                                if message.contains("skipping file deletion"))
                    });
                    assert!(!notice, "{cell}");
                }
            }
        }
    }

    /// Reads `.rules` in every directory.
    fn rules_program() -> FilterProgram {
        FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
            ".rules",
            DirMergeOptions::default(),
        ))])
        .expect("program compiles")
    }

    /// A rule that cannot be parsed is no read error. The sender exits on it
    /// while the receiver still waits for the list, so nothing is deleted or
    /// copied, and nobody is told that deletions were skipped.
    ///
    /// upstream: exclude.c:132-136 exits without setting `io_error`, so
    /// generator.c:365-373 has nothing to report.
    #[test]
    fn a_bad_merge_file_in_a_later_operand_ends_the_run() {
        fatal_merge_file("bogus rule\n", |error, cell| {
            assert_eq!(error.exit_code(), 1, "{cell}: {error}");
            let text = error.to_string();
            assert!(
                text.contains("Unknown filter rule: <rule from ")
                    && text.contains(".rules line 1>"),
                "{cell}: {text}"
            );
        });
    }

    /// The same for a merge file that names a file which does not exist.
    ///
    /// upstream: exclude.c:1721-1737. The exit code there is 11 (#9308).
    #[test]
    fn a_missing_nested_merge_file_in_a_later_operand_ends_the_run() {
        fatal_merge_file(". missing\n", |_, _| {});
    }

    /// Runs `s/b`, `extra` with `--relative` in every delete mode and asserts
    /// that the run is refused by `name` with nothing deleted or copied.
    #[track_caller]
    fn refused_relative_operand(
        extra: &str,
        name: &str,
        options: impl Fn(LocalCopyOptions) -> LocalCopyOptions,
    ) {
        for timing in TIMINGS {
            for inc_recurse in [false, true] {
                for mode in [LocalCopyExecution::DryRun, LocalCopyExecution::Apply] {
                    let cell = format!("{extra} {timing:?} {inc_recurse} {mode:?}");
                    let temp = fixture();
                    let root = |operand: &str| {
                        let mut arg = temp.path().join("s").into_os_string();
                        arg.push("/./");
                        arg.push(operand);
                        arg
                    };
                    let dest = temp.path().join("d");
                    let args = [root("b"), root(extra), dest.clone().into_os_string()];
                    let error = LocalCopyPlan::from_operands_with_relative(&args, true)
                        .expect("plan")
                        .execute_with_options(
                            mode,
                            options(
                                self::options(timing)
                                    .inc_recurse(inc_recurse)
                                    .relative_paths(true),
                            ),
                        )
                        .expect_err("refused operand");
                    assert_eq!(error.exit_code(), 1, "{cell}: {error}");
                    assert_eq!(
                        error.to_string(),
                        format!("found \"..\" dir in relative path: {name}"),
                        "{cell}"
                    );
                    for dir in [".", "a", "b", "z"] {
                        assert!(dest.join(dir).join("old").exists(), "{cell}: {dir}/old");
                        assert!(!dest.join(dir).join("k").exists(), "{cell}: {dir}/k");
                    }
                }
            }
        }
    }

    /// The sender exits on such an operand while it builds the first file list,
    /// so the operands ahead of it are neither swept nor copied, whether or not
    /// the name exists and whatever a missing argument would do.
    ///
    /// upstream: flist.c:2986-2995.
    #[test]
    fn a_parent_dir_in_a_later_relative_operand_ends_the_run() {
        refused_relative_operand("b/../no", "b/../no", |options| options);
        refused_relative_operand("q/../b/", "q/../b", |options| options);
        refused_relative_operand("b/../no", "b/../no", |options| {
            options.ignore_missing_args(true)
        });
        refused_relative_operand("b/../no", "b/../no", |options| {
            options.delete_missing_args(true)
        });
    }

    /// A `..` ahead of the `/./` only says where the name starts, and the
    /// source directory of `--files-from` is no name at all.
    ///
    /// upstream: flist.c:2899 and flist.c:2951-2961.
    #[test]
    fn a_parent_dir_outside_the_relative_name_is_accepted() {
        let run = |operand: &str, files_from: bool| {
            let temp = fixture();
            let args =
                [temp.path().join(operand), temp.path().join("d")].map(PathBuf::into_os_string);
            let result = LocalCopyPlan::from_operands_with_relative(&args, true)
                .expect("plan")
                .execute_with_options(
                    LocalCopyExecution::Apply,
                    LocalCopyOptions::default()
                        .relative_paths(true)
                        .files_from(files_from),
                );
            (temp, result)
        };
        let (temp, result) = run("s/q/.././b", false);
        result.expect("the name is `b`");
        assert!(temp.path().join("d/b/k").exists());

        // The source directory `s/./q/..` with the line `b`.
        let (_temp, result) = run("s/./q/.././b", true);
        if let Err(error) = result {
            assert!(
                !matches!(
                    error.kind(),
                    LocalCopyErrorKind::ParentDirInRelativePath { .. }
                ),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    mod read_errors {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};

        /// A referent that cannot be followed makes listing `s/<dir>` fail for
        /// every user under `--copy-links`.
        fn dangle(temp: &tempfile::TempDir, dir: &str) {
            symlink("nowhere", temp.path().join("s").join(dir).join("gone")).expect("symlink");
        }

        /// The second operand supplies the same destination directory as the
        /// first, so its error is known before that directory is swept.
        ///
        /// upstream: flist.c:2759-2777 reads directories of one name into one
        /// list; flist.c:3097-3105 reads those of `b/` with the first list.
        #[test]
        fn a_merged_operand_with_a_read_error_ends_the_pass() {
            for timing in TIMINGS {
                for inc_recurse in [false, true] {
                    for operands in [["b", "q/b"], ["b/", "q/b/"]] {
                        let temp = fixture();
                        dangle(&temp, "q/b");
                        let options = options(timing).copy_links(true).inc_recurse(inc_recurse);
                        assert_eq!(
                            left(&temp, &operands, options),
                            [".", "a", "b", "z"],
                            "{operands:?} {timing:?} {inc_recurse}"
                        );
                    }
                }
            }
        }

        /// Directories that cannot be opened, or opened but not searched.
        #[test]
        fn a_merged_operand_without_permission_ends_the_pass() {
            if rustix::process::geteuid().is_root() {
                return;
            }
            for timing in TIMINGS {
                for mode in [0o000, 0o444] {
                    for operands in [["b", "q/b"], ["b/", "q/b/"]] {
                        let temp = fixture();
                        let closed = temp.path().join("s/q/b");
                        fs::set_permissions(&closed, fs::Permissions::from_mode(mode))
                            .expect("close");
                        let left = left(&temp, &operands, options(timing).inc_recurse(true));
                        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755))
                            .expect("reopen");
                        assert_eq!(
                            left,
                            [".", "a", "b", "z"],
                            "{operands:?} {timing:?} {mode:o}"
                        );
                    }
                }
            }
        }

        /// `b/` names the contents of `b` and `b` the directory, so both are in
        /// the list. If the second is dropped, `d/b` is an extra directory and
        /// is deleted with everything in it. `a.b` sorts ahead of `a`: its error
        /// comes after the sweep of the destination itself, before any other.
        ///
        /// upstream: flist.c:2914-2922, flist.c:3692-3729, generator.c:365-373.
        #[test]
        fn a_directory_named_with_its_contents_is_kept_after_a_read_error() {
            for (timing, expected) in [
                (Timing::Before, &[".", "a", "b", "z"][..]),
                (Timing::During, &["a", "b"][..]),
                (Timing::Delay, &["a", "b"][..]),
                (Timing::After, &[".", "a", "b", "z"][..]),
            ] {
                for operands in [["b/", "a", "b"], ["b", "a", "b/"]] {
                    let temp = fixture();
                    fs::create_dir(temp.path().join("s/b/a.b")).expect("subdirectory");
                    dangle(&temp, "b/a.b");
                    let options = options(timing).copy_links(true).inc_recurse(true);
                    assert_eq!(
                        left(&temp, &operands, options),
                        expected,
                        "{operands:?} {timing:?}"
                    );
                    assert!(temp.path().join("d/k").exists(), "{operands:?} {timing:?}");
                    assert!(
                        temp.path().join("d/b/k").exists(),
                        "{operands:?} {timing:?}"
                    );
                }
            }
        }

        /// With incremental recursion the error arrives with the contents of
        /// `b`, so `a`, which sorts ahead of it, is swept and `z` is not, in
        /// whatever order the operands are given. Known from the start, it
        /// stops every deletion. With hard links to keep, upstream reads more
        /// lists ahead and nothing is deleted in a tree as small as this one.
        ///
        /// upstream: generator.c:3290-3291, :3309-3315 and :3328-3337.
        #[test]
        fn a_read_error_ends_the_pass_at_its_directory() {
            let all = vec![".", "a", "b", "z"];
            let from_b = vec![".", "b", "z"];
            for (timing, inc_recurse, relative, hard_links, expected) in [
                (Timing::During, true, false, false, &from_b),
                (Timing::During, true, true, false, &from_b),
                (Timing::Delay, true, false, false, &from_b),
                (Timing::Delay, true, true, false, &from_b),
                (Timing::During, true, true, true, &all),
                (Timing::Delay, true, false, true, &all),
                (Timing::Delay, true, true, true, &all),
                (Timing::During, false, true, false, &all),
                (Timing::Delay, false, true, false, &all),
                (Timing::Before, true, false, false, &all),
                (Timing::Before, true, true, false, &all),
                (Timing::After, true, true, false, &all),
            ] {
                for operands in [
                    ["a", "b", "z"],
                    ["a", "z", "b"],
                    ["b", "a", "z"],
                    ["b", "z", "a"],
                    ["z", "a", "b"],
                    ["z", "b", "a"],
                ] {
                    let temp = fixture();
                    dangle(&temp, "b");
                    let options = options(timing)
                        .relative_paths(relative)
                        .hard_links(hard_links)
                        .copy_links(true)
                        .inc_recurse(inc_recurse);
                    assert_eq!(
                        &left(&temp, &operands, options),
                        expected,
                        "{operands:?} {timing:?} {inc_recurse} {relative} {hard_links}"
                    );
                }
            }
        }

        /// The error is in `sub` below the last operand. The walk reaches it
        /// only after it has swept the directories named here, which come later
        /// in the one sorted list: `b/sub` and `b/z` are supplied by the first
        /// operand too, and `z` sorts behind `b` and behind `sub`.
        ///
        /// upstream: flist.c:2759-2777, generator.c:365-373.
        #[test]
        fn a_read_error_below_an_operand_ends_the_pass_at_its_directory() {
            for timing in [Timing::Before, Timing::During, Timing::Delay] {
                for inc_recurse in [false, true] {
                    for (relative, operands, failing, later) in [
                        (false, ["b", "q/b"], "q/b/sub", vec!["b/sub", "b/z"]),
                        (true, ["z", "b"], "b/sub", vec!["b/sub", "z"]),
                        (false, ["z", "b/"], "b/sub", vec!["sub", "z"]),
                    ] {
                        let temp = fixture();
                        for dir in ["s/b/sub", "s/b/z", "s/q/b/sub", "d/b/sub", "d/b/z", "d/sub"] {
                            fs::create_dir_all(temp.path().join(dir)).expect("directory");
                        }
                        for dir in &later {
                            fs::write(temp.path().join("d").join(dir).join("old"), b"old")
                                .expect("extra file");
                        }
                        dangle(&temp, failing);
                        let options = options(timing)
                            .relative_paths(relative)
                            .copy_links(true)
                            .inc_recurse(inc_recurse);
                        left(&temp, &operands, options);
                        for dir in &later {
                            assert!(
                                temp.path().join("d").join(dir).join("old").exists(),
                                "{dir}: {operands:?} {timing:?} {inc_recurse}"
                            );
                        }
                    }
                }
            }
        }

        /// An operand whose directory cannot be entered is a read error, with
        /// or without `--delete-missing-args`; `--ignore-errors` lets the pass
        /// go on.
        ///
        /// upstream: flist.c:703-711 and flist.c:3033-3037.
        #[test]
        fn an_unreachable_operand_stops_every_deletion() {
            for timing in TIMINGS {
                for inc_recurse in [false, true] {
                    for (relative, missing_args, operand) in [
                        (true, false, "loop/x"),
                        (false, false, "loop/x/"),
                        (false, true, "loop/x/"),
                        (false, true, "nowhere/x/"),
                    ] {
                        for (ignore_errors, expected) in [
                            (false, vec![".", "a", "b", "z"]),
                            (true, vec![".", "a", "z"]),
                        ] {
                            let temp = fixture();
                            symlink("loop", temp.path().join("s/loop")).expect("symlink");
                            let options = options(timing)
                                .relative_paths(relative)
                                .delete_missing_args(missing_args)
                                .ignore_errors(ignore_errors)
                                .inc_recurse(inc_recurse);
                            assert_eq!(
                                left(&temp, &["b", operand], options),
                                expected,
                                "{operand} {relative} {missing_args} {timing:?} {inc_recurse}"
                            );
                        }
                    }
                }
            }
        }

        /// With `--relative` the part before the first `/./` is entered first,
        /// so when it does not exist the operand is no missing argument.
        /// Without a `/./`, or with one behind an existing directory, it is.
        ///
        /// upstream: flist.c:2951-2958 and flist.c:3004-3015.
        #[test]
        fn a_missing_directory_before_the_relative_pivot_stops_every_deletion() {
            let missing_args: [fn(LocalCopyOptions) -> LocalCopyOptions; 3] = [
                |options| options,
                |options| options.ignore_missing_args(true),
                |options| options.delete_missing_args(true),
            ];
            for (mode, with_mode) in missing_args.into_iter().enumerate() {
                for timing in TIMINGS {
                    for operand in ["nowhere/./x", "nowhere/./", "b/nowhere/./x", "b/k/./x"] {
                        let options = with_mode(options(timing)).relative_paths(true);
                        assert_eq!(
                            left(&fixture(), &["b", operand], options),
                            [".", "a", "b", "z"],
                            "{operand} {mode} {timing:?}"
                        );
                    }
                }
            }
            for operand in ["nowhere/x", "b/./nowhere"] {
                let options = options(Timing::During).relative_paths(true);
                assert_eq!(
                    left(&fixture(), &["b", operand], options),
                    [".", "a", "z"],
                    "{operand}"
                );
            }
        }

        /// An entry the rules exclude is not examined, so it is no error.
        ///
        /// upstream: flist.c:1710-1760.
        #[test]
        fn an_excluded_entry_with_a_read_error_does_not_end_the_pass() {
            let temp = fixture();
            dangle(&temp, "q/b");
            let rules = FilterSet::from_rules([FilterRule::exclude("gone")]).expect("rules");
            let options = options(Timing::During)
                .copy_links(true)
                .filters(Some(rules));
            let source = temp.path().join("s");
            let args: Vec<OsString> = vec![
                source.join("b").into_os_string(),
                source.join("q/b").into_os_string(),
                temp.path().join("d").into_os_string(),
            ];
            LocalCopyPlan::from_operands(&args)
                .expect("plan")
                .execute_with_options(LocalCopyExecution::Apply, options)
                .expect("nothing fails");
            assert!(!temp.path().join("d/b/old").exists(), "b is swept");
        }
    }
}

/// `b/x` does not exist in the source and lies below the operand `b`. Under
/// `--delete-missing-args` it is still deleted, whichever comes first.
///
/// Measured with rsync 3.5.2: `-rR OPTION --delete-missing-args b b/x dst/`,
/// exit 0. upstream: flist.c:3044-3048 and generator.c:2157-2164.
#[test]
fn a_missing_relative_operand_below_another_operand_is_deleted() {
    let base = || {
        LocalCopyOptions::default()
            .relative_paths(true)
            .delete_missing_args(true)
    };
    for operands in [["b", "b/x"], ["b/x", "b"]] {
        for (name, options, old_stays) in [
            ("--force", base().force_replacements(true), true),
            ("--delete", base().delete_during(), false),
            ("--delete-before", base().delete_before(true), false),
            ("--delete-after", base().delete_after(true), false),
        ] {
            let temp = tempdir().expect("tempdir");
            let source = temp.path().join("s");
            let dest = temp.path().join("d");
            fs::create_dir_all(source.join("b/k")).expect("source");
            fs::write(source.join("b/f"), b"new").expect("source file");
            fs::create_dir_all(dest.join("b/x/y")).expect("destination");
            for old in ["b/old", "b/x/old", "b/x/y/old"] {
                fs::write(dest.join(old), b"old").expect("old file");
            }
            let mut args: Vec<OsString> = operands
                .iter()
                .map(|operand| {
                    let mut arg = source.clone().into_os_string();
                    arg.push("/./");
                    arg.push(operand);
                    arg
                })
                .collect();
            args.push(dest.clone().into_os_string());
            LocalCopyPlan::from_operands(&args)
                .expect("plan")
                .execute_with_options(LocalCopyExecution::Apply, options)
                .expect("copy succeeds");
            let cell = format!("{name} {operands:?}");
            assert!(!dest.join("b/x").exists(), "b/x must go: {cell}");
            assert_eq!(dest.join("b/old").exists(), old_stays, "b/old: {cell}");
            assert!(dest.join("b/f").is_file(), "b/f is copied: {cell}");
        }
    }
}
