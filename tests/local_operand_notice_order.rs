//! A local copy reports its source operands in upstream's order and number.
//!
//! upstream's sender walks the operands in the order given
//! (`flist.c:2816-2977`, `send_file_list()`). In that one loop an operand
//! `link_stat()` cannot read is reported on stderr and skipped:
//!
//! ```c
//! rsyserr(FERROR_XFER, errno, "link_stat %s failed", full_fname(fbuf));
//! continue;                                              /* flist.c:2956 */
//! ```
//!
//! and a directory that is not sent without `-r` or `-d` is reported on
//! stdout and skipped:
//!
//! ```c
//! if (S_ISDIR(st.st_mode) && !xfer_dirs) {
//!         rprintf(FINFO, "skipping directory %s\n", fbuf);
//!         continue;                                      /* flist.c:2975 */
//! }
//! ```
//!
//! Every line is flushed as it is written (`log.c:499-501`), the loop runs
//! before the list is sorted and its duplicates removed (`flist.c:3070`), and
//! nothing is transferred until it has finished. Captured from rsync 3.5.2 with
//! stdout and stderr merged into one pipe:
//!
//! ```text
//! $ rsync e missing d a dst/ 2>&1 | cat
//! skipping directory e
//! rsync: [sender] link_stat "/tmp/x/missing" failed: No such file or directory (2)
//! skipping directory d
//! rsync error: some files/attrs were not transferred (see previous errors) (code 23) ...
//! $ rsync -r a missing missing dst/ 2>&1 | cat
//! rsync: [sender] link_stat "/tmp/x/missing" failed: No such file or directory (2)
//! rsync: [sender] link_stat "/tmp/x/missing" failed: No such file or directory (2)
//! rsync error: some files/attrs were not transferred (see previous errors) (code 23) ...
//! ```
//!
//! oc planned a repeated operand once, visited the operands in sorted order
//! and printed `skipping directory` after the run, so the first command gave
//! `link_stat`, `d`, `e` and the second a single `link_stat` line.
//!
//! WHY this lives at the binary level: the `link_stat` line goes to the
//! process's stderr and the order under test is the one between two streams.
//! Only a real run with both merged into one pipe observes what a user sees.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

/// Upstream `RERR_PARTIAL`: some files were not transferred (`errcode.h`).
const RERR_PARTIAL: i32 = 23;

/// Reads `CARGO_BIN_EXE_oc-rsync` at compile time so the test always runs the
/// binary this build produced, never a stale one left on disk.
fn oc_rsync_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// The rsync 3.5.2 oracle, resolved and banner-checked by
/// `test_support::require_upstream_rsync`: `None` after a skip line when it is
/// not installed, and a test failure instead under `OC_RSYNC_UPSTREAM_COMPAT=1`.
fn upstream_rsync() -> Option<PathBuf> {
    test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
        .map(|oracle| oracle.binary().to_path_buf())
}

/// A scratch tree holding the file `a`, the directories `d` and `e` (one file
/// each) and an empty `dst`, plus the canonical spelling of its root: the
/// child reports `getcwd()`, which resolves a symlinked ancestor of the
/// temporary directory (`/var` -> `/private/var` on macOS).
struct Scratch {
    _root: TempDir,
    working_dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let root = TempDir::new().expect("tempdir");
        let working_dir = fs::canonicalize(root.path()).expect("canonicalize tempdir");
        fs::write(working_dir.join("a"), b"a\n").expect("write a");
        for dir in ["d", "e", "dst"] {
            fs::create_dir(working_dir.join(dir)).expect("create dir");
        }
        fs::write(working_dir.join("d/x"), b"x\n").expect("write d/x");
        fs::write(working_dir.join("e/y"), b"y\n").expect("write e/y");
        Self {
            _root: root,
            working_dir,
        }
    }
}

/// One finished run: its exit code and stdout with stderr merged into it.
struct Run {
    code: Option<i32>,
    merged: String,
}

/// Runs `<binary> <args> dst/` in a fresh scratch tree with stderr merged into
/// stdout, as `2>&1 | cat` does, and returns the run with the tree.
fn run_merged(binary: &Path, args: &[&str]) -> (Run, Scratch) {
    let scratch = Scratch::new();
    let output = Command::new("sh")
        .arg("-c")
        .arg("exec \"$0\" \"$@\" 2>&1")
        .arg(binary)
        .args(args)
        .arg("dst/")
        .current_dir(&scratch.working_dir)
        .stdin(Stdio::null())
        .output()
        .expect("run transfer");
    let run = Run {
        code: output.status.code(),
        merged: String::from_utf8_lossy(&output.stdout).into_owned(),
    };
    (run, scratch)
}

/// Reduces a merged stream to the lines under test, in order: each
/// `skipping directory` notice, each operand's `link_stat` failure as
/// `link_stat <name relative to the working directory>`, and the name line of
/// the file `a`. The exit trailer, which may quote the first failure again,
/// and the statistics are dropped.
fn operand_lines(run: &Run, working_dir: &Path) -> Vec<String> {
    let root = format!("{}/", working_dir.display());
    run.merged
        .lines()
        .filter_map(|line| {
            if line.starts_with("skipping directory ") || line == "a" {
                return Some(line.to_owned());
            }
            if line.contains(" error: ") {
                return None;
            }
            let (_, rest) = line.split_once("link_stat \"")?;
            let (name, _) = rest.split_once('"')?;
            Some(format!(
                "link_stat {}",
                name.strip_prefix(&root).unwrap_or(name)
            ))
        })
        .collect()
}

/// Runs oc with `args` and returns the lines under test, after checking that
/// the run exited `expected_code`.
fn oc_operand_lines(args: &[&str], expected_code: i32) -> Vec<String> {
    let (run, scratch) = run_merged(&oc_rsync_binary(), args);
    assert_eq!(
        run.code,
        Some(expected_code),
        "{args:?}: unexpected exit status; output was:\n{}",
        run.merged
    );
    operand_lines(&run, &scratch.working_dir)
}

#[test]
fn a_missing_operand_given_twice_is_reported_twice_as_upstream_stats_each_operand() {
    assert_eq!(
        oc_operand_lines(&["-r", "a", "missing", "missing"], RERR_PARTIAL),
        ["link_stat missing", "link_stat missing"],
        "rsync 3.5.2 prints one `link_stat ... failed` line per operand (flist.c:2956)"
    );
}

#[test]
fn missing_operands_are_reported_in_command_line_order_not_sorted_or_grouped() {
    // `zz` sorts after `aa` and is repeated around it, so neither the file
    // list's sort nor a per-name count reproduces this order.
    assert_eq!(
        oc_operand_lines(
            &["zz_missing", "a", "aa_missing", "zz_missing"],
            RERR_PARTIAL
        ),
        [
            "link_stat zz_missing",
            "link_stat aa_missing",
            "link_stat zz_missing"
        ],
        "the report is made while the operands are walked, before the sort (flist.c:3070)"
    );
}

#[test]
fn skipping_directory_and_link_stat_keep_operand_order_across_stdout_and_stderr() {
    assert_eq!(
        oc_operand_lines(&["e", "missing", "d", "a"], RERR_PARTIAL),
        [
            "skipping directory e",
            "link_stat missing",
            "skipping directory d"
        ],
        "flist.c:2975 and flist.c:2956 report from one loop and rwrite() flushes each \
         line (log.c:499-501), so a reader of both streams sees operand order"
    );
}

#[test]
fn a_skipped_directory_given_twice_is_noticed_twice() {
    assert_eq!(
        oc_operand_lines(&["d", "d", "a"], 0),
        ["skipping directory d", "skipping directory d"],
        "the skip is decided per operand, before duplicates are removed (flist.c:2975)"
    );
}

#[test]
fn operand_notices_precede_the_name_of_a_file_that_sorts_ahead_of_them() {
    // `a` sorts before `d` in the file list, so a walk in sorted order names
    // the file first; upstream has finished the operand loop by then.
    assert_eq!(
        oc_operand_lines(&["-v", "d", "missing", "a"], RERR_PARTIAL),
        ["skipping directory d", "link_stat missing", "a"],
        "the sender reports every operand before anything is transferred"
    );
}

#[test]
fn the_listed_operand_is_still_copied_next_to_the_reported_ones() {
    let (run, scratch) = run_merged(&oc_rsync_binary(), &["e", "missing", "missing", "a"]);
    assert_eq!(run.code, Some(RERR_PARTIAL), "{}", run.merged);
    assert_eq!(
        fs::read(scratch.working_dir.join("dst/a")).expect("a is copied"),
        b"a\n"
    );
    assert!(
        !scratch.working_dir.join("dst/e").exists(),
        "a skipped directory is not created"
    );
}

/// Cross-implementation leg: the same commands against a real rsync 3.5.2.
/// Skipped when no upstream binary is installed; the literal assertions above
/// hold the behaviour in that case.
#[test]
fn the_reports_match_a_real_rsync() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };

    let commands: [&[&str]; 6] = [
        &["-r", "a", "missing", "missing"],
        &["zz_missing", "a", "aa_missing", "zz_missing"],
        &["e", "missing", "d", "a"],
        &["d", "d", "a"],
        &["-v", "d", "missing", "a"],
        &["d/", "missing", "a"],
    ];
    for args in commands {
        let (ours, our_scratch) = run_merged(&oc_rsync_binary(), args);
        let (theirs, their_scratch) = run_merged(&upstream, args);
        assert_eq!(ours.code, theirs.code, "{args:?}: exit status");
        assert_eq!(
            operand_lines(&ours, &our_scratch.working_dir),
            operand_lines(&theirs, &their_scratch.working_dir),
            "{args:?}: oc printed\n{}\nrsync 3.5.2 printed\n{}",
            ours.merged,
            theirs.merged
        );
    }
}
