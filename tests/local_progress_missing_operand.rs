//! A local copy with `--progress` still transfers when the run owes an exit
//! code.
//!
//! upstream's sender reports a source operand it cannot `link_stat()` and
//! goes on to the next one (`flist.c:2950-2957`):
//!
//! ```c
//! rsyserr(FERROR_XFER, errno, "link_stat %s failed", full_fname(fbuf));
//! continue;
//! ```
//!
//! The remaining operands are listed and transferred, each with its progress
//! block (`progress.c:80`), and only the exit path turns the reported error
//! into `RERR_PARTIAL` (`cleanup.c:218-219`). Captured from rsync 3.5.2 with
//! stdout and stderr merged, the size, rate and time of each progress line
//! left out:
//!
//! ```text
//! $ rsync --progress a missing dst/
//! rsync: [sender] link_stat "/tmp/x/missing" failed: No such file or directory (2)
//! a
//!     ... (xfr#1, to-chk=0/1)
//! rsync error: some files/attrs were not transferred (see previous errors) (code 23) ...
//! $ rsync -r --delete --max-delete=1 --progress src/ dst/
//! sending incremental file list
//! deleting x2
//! keep
//!     ... (xfr#1, to-chk=0/2)
//! Deletions stopped due to --max-delete limit (1 skipped)
//! rsync error: the --max-delete limit stopped deletions (code 25) ...
//! ```
//!
//! oc sizes `--progress` with a dry-run preview of the copy. The preview
//! finished with the same exit status the real run would return, and that
//! status was taken for a failure of the whole copy: nothing was transferred.
//!
//! WHY this lives at the binary level: the failure is in how the client
//! strings the preview and the real run together, and the lines under test
//! are written to the process's stdout and stderr.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;

/// Upstream `RERR_PARTIAL`: some files were not transferred (`errcode.h`).
const RERR_PARTIAL: i32 = 23;

/// Upstream `RERR_DEL_LIMIT`: `--max-delete` stopped deletions (`errcode.h`).
const RERR_DEL_LIMIT: i32 = 25;

/// Upstream `generator.c:2998`, for one skipped deletion.
const DELETIONS_STOPPED: &str = "Deletions stopped due to --max-delete limit (1 skipped)";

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

/// A scratch tree holding the files `a` and `b`, the directory `src` with the
/// file `keep`, and a destination `dst` holding the extraneous `x1` and `x2`.
/// No operand is named `missing`.
struct Scratch {
    _root: TempDir,
    working_dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let root = TempDir::new().expect("tempdir");
        let working_dir = fs::canonicalize(root.path()).expect("canonicalize tempdir");
        fs::write(working_dir.join("a"), b"hello\n").expect("write a");
        fs::write(working_dir.join("b"), b"bb\n").expect("write b");
        for dir in ["src", "dst"] {
            fs::create_dir(working_dir.join(dir)).expect("create dir");
        }
        fs::write(working_dir.join("src/keep"), b"k\n").expect("write src/keep");
        for extraneous in ["dst/x1", "dst/x2"] {
            fs::write(working_dir.join(extraneous), b"").expect("write extraneous file");
        }
        Self {
            _root: root,
            working_dir,
        }
    }

    /// The names in `dst`, sorted.
    fn destination_names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.working_dir.join("dst"))
            .expect("read dst")
            .map(|entry| {
                entry
                    .expect("dst entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }
}

/// One finished run: its exit code and both streams.
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The stdout lines under test, in order: each name line and the
    /// `(xfr#N, to-chk=M/T)` suffix of each finished progress block. The
    /// carriage-return updates, whose rate and time vary, are dropped.
    fn progress_lines(&self) -> Vec<String> {
        self.stdout
            .split(['\r', '\n'])
            .filter_map(|line| match line.split_once("(xfr#") {
                Some((_, counters)) => Some(format!("(xfr#{}", counters.trim_end())),
                None if line.is_empty() || line.starts_with(' ') => None,
                None => Some(line.to_owned()),
            })
            .collect()
    }

    /// The number of `link_stat ... failed` diagnostics on stderr. The exit
    /// trailer, which may quote the first failure again, is not one.
    fn link_stat_reports(&self) -> usize {
        self.stderr
            .lines()
            .filter(|line| line.contains("link_stat \"") && !line.contains(" error: "))
            .count()
    }

    /// The number of `--max-delete` notices on stderr.
    fn deletions_stopped_reports(&self) -> usize {
        self.stderr
            .lines()
            .filter(|line| *line == DELETIONS_STOPPED)
            .count()
    }
}

/// Runs `<binary> <args>` in a fresh scratch tree and returns the run with
/// the tree.
fn run(binary: &Path, args: &[&str]) -> (Run, Scratch) {
    let scratch = Scratch::new();
    let finished = run_in(&scratch, binary, args);
    (finished, scratch)
}

/// Runs `<binary> <args>` in `scratch`.
fn run_in(scratch: &Scratch, binary: &Path, args: &[&str]) -> Run {
    let output = Command::new(binary)
        .args(args)
        .current_dir(&scratch.working_dir)
        .stdin(Stdio::null())
        .output()
        .expect("run transfer");
    Run {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// Root ignores the directory mode the unreadable-directory case relies on.
fn is_root() -> bool {
    match Command::new("id").arg("-u").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "0",
        _ => false,
    }
}

/// Runs oc with `args` after checking that it exited `expected_code`.
fn run_oc(args: &[&str], expected_code: i32) -> (Run, Scratch) {
    let (run, scratch) = run(&oc_rsync_binary(), args);
    assert_eq!(
        run.code,
        Some(expected_code),
        "{args:?}: unexpected exit status; stdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    (run, scratch)
}

#[test]
fn progress_copies_the_readable_operand_next_to_a_missing_one() {
    let (run, scratch) = run_oc(&["--progress", "a", "missing", "dst/"], RERR_PARTIAL);
    assert_eq!(
        fs::read(scratch.working_dir.join("dst/a")).expect("a is copied"),
        b"hello\n",
        "rsync 3.5.2 skips the operand it cannot stat and transfers the rest (flist.c:2957)"
    );
    assert_eq!(run.progress_lines(), ["a", "(xfr#1, to-chk=0/1)"]);
    assert_eq!(
        run.link_stat_reports(),
        1,
        "the operand is reported once, not once per pass; stderr:\n{}",
        run.stderr
    );
}

#[test]
fn progress_counts_only_the_listed_operands_around_a_missing_one() {
    let (run, scratch) = run_oc(&["--progress", "a", "missing", "b", "dst/"], RERR_PARTIAL);
    assert_eq!(scratch.destination_names(), ["a", "b", "x1", "x2"]);
    assert_eq!(
        run.progress_lines(),
        ["a", "(xfr#1, to-chk=1/2)", "b", "(xfr#2, to-chk=0/2)"],
        "a missing operand reaches no file list, so it is not in the to-chk total"
    );
    assert_eq!(run.link_stat_reports(), 1, "stderr:\n{}", run.stderr);
}

#[test]
fn overall_progress_copies_the_readable_operand_next_to_a_missing_one() {
    let (run, scratch) = run_oc(&["--info=progress2", "a", "missing", "dst/"], RERR_PARTIAL);
    assert_eq!(
        fs::read(scratch.working_dir.join("dst/a")).expect("a is copied"),
        b"hello\n"
    );
    assert_eq!(
        run.progress_lines().last().map(String::as_str),
        Some("(xfr#1, to-chk=0/1)")
    );
    assert_eq!(run.link_stat_reports(), 1, "stderr:\n{}", run.stderr);
}

#[test]
fn a_dry_run_with_progress_names_the_readable_operand_and_copies_nothing() {
    let (run, scratch) = run_oc(&["-n", "--progress", "a", "missing", "dst/"], RERR_PARTIAL);
    assert_eq!(scratch.destination_names(), ["x1", "x2"]);
    assert_eq!(run.progress_lines(), ["a"]);
    assert_eq!(run.link_stat_reports(), 1, "stderr:\n{}", run.stderr);
}

#[test]
fn progress_with_only_a_missing_operand_reports_it_once() {
    let (run, scratch) = run_oc(&["--progress", "missing", "dst/"], RERR_PARTIAL);
    assert_eq!(scratch.destination_names(), ["x1", "x2"]);
    assert_eq!(run.link_stat_reports(), 1, "stderr:\n{}", run.stderr);
}

#[test]
fn progress_transfers_and_deletes_up_to_the_max_delete_limit() {
    let args = [
        "-r",
        "--delete",
        "--max-delete=1",
        "--progress",
        "src/",
        "dst/",
    ];
    let (run, scratch) = run_oc(&args, RERR_DEL_LIMIT);
    let names = scratch.destination_names();
    assert!(
        names.iter().any(|name| name == "keep"),
        "the limit stops deletions, not the transfer; dst holds {names:?}"
    );
    assert_eq!(
        names.len(),
        2,
        "one of the two extraneous files is deleted before the limit; dst holds {names:?}"
    );
    assert_eq!(
        run.deletions_stopped_reports(),
        1,
        "generator.c:2998 prints the notice once; stderr:\n{}",
        run.stderr
    );
}

/// rsync 3.5.2 printed, for `rsync -r --progress tree dst/` with `tree/sub`
/// at mode 000: the names `tree/`, `tree/ok/`, `tree/ok/f` and `tree/sub/`,
/// one progress block, exit 23 and on stderr once
/// `rsync: [sender] opendir "<cwd>/tree/sub" failed: Permission denied (13)`
/// (flist.c send_directory()).
#[test]
fn progress_copies_the_rest_of_a_tree_with_an_unreadable_directory() {
    if is_root() {
        eprintln!("skip: running as root, directory modes are not enforced");
        return;
    }
    let scratch = Scratch::new();
    let tree = scratch.working_dir.join("tree");
    let locked = tree.join("sub");
    fs::create_dir_all(tree.join("ok")).expect("create tree/ok");
    fs::create_dir(&locked).expect("create tree/sub");
    fs::write(tree.join("ok/f"), b"x\n").expect("write tree/ok/f");
    fs::write(locked.join("g"), b"y\n").expect("write tree/sub/g");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("lock tree/sub");

    let args = ["-r", "--progress", "tree", "dst/"];
    let finished = run_in(&scratch, &oc_rsync_binary(), &args);
    // Restored before any assertion so the scratch tree can be removed.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("unlock tree/sub");

    assert_eq!(
        finished.code,
        Some(RERR_PARTIAL),
        "stdout:\n{}\nstderr:\n{}",
        finished.stdout,
        finished.stderr
    );
    assert_eq!(
        fs::read(scratch.working_dir.join("dst/tree/ok/f")).expect("tree/ok/f is copied"),
        b"x\n",
        "the unreadable directory is reported and the rest of the tree is sent"
    );
    assert!(
        !scratch.working_dir.join("dst/tree/sub/g").exists(),
        "nothing below the unreadable directory is listed"
    );
    let expected = format!(
        "rsync: [sender] opendir \"{}/tree/sub\" failed: Permission denied (13)",
        scratch.working_dir.display()
    );
    assert_eq!(
        finished
            .stderr
            .lines()
            .filter(|line| *line == expected)
            .count(),
        1,
        "the directory is reported once, not once per pass; stderr:\n{}",
        finished.stderr
    );
    let lines = finished.progress_lines();
    assert!(
        lines.iter().any(|line| line == "tree/ok/f")
            && lines.iter().any(|line| line.starts_with("(xfr#1, ")),
        "the copied file has its progress block; stdout:\n{}",
        finished.stdout
    );
}

/// Cross-implementation leg: the same commands against a real rsync 3.5.2.
/// Skipped when no upstream binary is installed; the literal assertions above
/// hold the behaviour in that case.
#[test]
fn the_runs_match_a_real_rsync() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };

    let commands: [&[&str]; 6] = [
        &["--progress", "a", "missing", "dst/"],
        &["--progress", "a", "missing", "b", "dst/"],
        &["--progress", "missing", "a", "b", "dst/"],
        &["-n", "--progress", "a", "missing", "dst/"],
        &["--progress", "missing", "dst/"],
        &[
            "-r",
            "--delete",
            "--max-delete=1",
            "--progress",
            "src/",
            "dst/",
        ],
    ];
    for args in commands {
        let (ours, our_scratch) = run(&oc_rsync_binary(), args);
        let (theirs, their_scratch) = run(&upstream, args);
        assert_eq!(ours.code, theirs.code, "{args:?}: exit status");
        assert_eq!(
            our_scratch.destination_names(),
            their_scratch.destination_names(),
            "{args:?}: destination contents"
        );
        assert_eq!(
            ours.link_stat_reports(),
            theirs.link_stat_reports(),
            "{args:?}: oc stderr\n{}\nrsync 3.5.2 stderr\n{}",
            ours.stderr,
            theirs.stderr
        );
        assert_eq!(
            ours.deletions_stopped_reports(),
            theirs.deletions_stopped_reports(),
            "{args:?}: oc stderr\n{}\nrsync 3.5.2 stderr\n{}",
            ours.stderr,
            theirs.stderr
        );
    }
}
