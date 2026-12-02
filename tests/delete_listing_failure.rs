//! A `--delete` sweep that cannot list a directory stops later sweeps the way
//! rsync 3.5.2 does, and never stops the transfer.
//!
//! upstream: flist.c:2373-2385 send_directory() - a failed opendir other than
//! ENOENT prints `opendir %s failed` (FERROR_XFER) and sets IOERR_GENERAL.
//! generator.c:339-346 delete_in_dir() - once io_error holds it, every later
//! sweep prints `IO error encountered -- skipping file deletion` once and
//! returns, unless --ignore-errors. The sweep that met the failure finishes its
//! own list; delete.c:178-180 names each directory the unlistable one keeps.
//! cleanup.c:214-218 - the run exits 23, even under --ignore-errors.
//!
//! Two shapes, kept apart because they fail in different places:
//!
//! - `DoomedSubdir`: the extraneous `a/x` holds an unlistable `a/x/locked`,
//!   met while sweeping `a`. `a`'s sweep still removes `a/x/sib`; the sweep of
//!   `b` is skipped, so `b/z` stays. The source file `a/keep` must still
//!   arrive: before this was fixed a local copy dropped it, losing data.
//! - `ListedDir`: the file-list directory `a` itself cannot be listed under
//!   --delete-before, so nothing in it is deleted and `b`'s sweep is skipped.
//!   upstream: generator.c:399-437 do_delete_pass() runs before the
//!   generator raises any directory to owner rwx (generator.c:1941-1948), so
//!   it meets the on-disk mode; every other timing sweeps after the raise.
//! - `Unwritable`: `a` lists but cannot be written, so the unlink of `a/old`
//!   fails under --delete-before and the other sweeps continue.
//!
//! Each cell runs oc and, when the oracle resolves, rsync 3.5.2 on the same
//! tree. It compares the exit code, the delete lines in order, the stderr lines
//! (whole lines, the temporary root masked) and the final tree. The fixture
//! denies the listing through the directory mode, so every cell first proves
//! the denial holds for the running user.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use test_support::{OcRsyncCliRunner, UpstreamVersion, require_upstream_rsync};

#[derive(Clone, Copy, Debug)]
enum Leg {
    Local,
    RemoteShellPush,
    RemoteShellPull,
    DaemonPush,
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    DoomedSubdir,
    ListedDir,
    /// The file-list directory `a` lists but cannot be written (0500), so
    /// removing `a/old` fails while the sweep itself succeeds.
    Unwritable,
    /// `WIDE` directories each holding an extraneous `z`, and a doomed
    /// unlistable subtree in `d100`: more directories than one parallel delete
    /// window (`ParallelOp::Deletion`, 64), failing inside the second one.
    Wide,
}

const WIDE: usize = 200;
const WIDE_FAILED: usize = 100;

fn wide_dir(index: usize) -> String {
    format!("d{index:03}")
}

/// The observable result of one run.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: Option<i32>,
    lines: Vec<String>,
    stderr: Vec<String>,
    tree: Vec<String>,
    /// Permission bits of the shape's denied directory after the run.
    denied_mode: u32,
}

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// The directory whose listing the shape makes fail.
fn denied(dst: &Path, shape: Shape) -> PathBuf {
    match shape {
        Shape::DoomedSubdir => dst.join("a/x/locked"),
        Shape::ListedDir | Shape::Unwritable => dst.join("a"),
        Shape::Wide => dst.join(wide_dir(WIDE_FAILED)).join("x/locked"),
    }
}

/// Source `s` holds `a/keep` and `b/keep`; destination `d` holds the
/// extraneous entries of the shape and the denied directory.
fn build(root: &Path, shape: Shape) -> String {
    let src = root.join("s");
    let dst = root.join("d");
    for dir in ["s/a", "s/b", "d/a", "d/b"] {
        fs::create_dir_all(root.join(dir)).expect("create dir");
    }
    fs::write(src.join("a/keep"), "s\n").expect("write a/keep");
    fs::write(src.join("b/keep"), "s\n").expect("write b/keep");
    fs::write(dst.join("b/z"), "z\n").expect("write b/z");
    match shape {
        Shape::DoomedSubdir => {
            fs::create_dir_all(dst.join("a/x/locked")).expect("create locked");
            fs::write(dst.join("a/x/locked/f"), "d\n").expect("write locked/f");
            fs::write(dst.join("a/x/sib"), "y\n").expect("write sib");
        }
        Shape::ListedDir | Shape::Unwritable => {
            fs::write(dst.join("a/old"), "o\n").expect("write old");
        }
        Shape::Wide => {
            for index in 0..WIDE {
                let name = wide_dir(index);
                fs::create_dir_all(src.join(&name)).expect("create src dir");
                fs::create_dir_all(dst.join(&name)).expect("create dst dir");
                fs::write(src.join(&name).join("keep"), "s\n").expect("write keep");
                fs::write(dst.join(&name).join("z"), "z\n").expect("write z");
            }
            let doomed = dst.join(wide_dir(WIDE_FAILED)).join("x/locked");
            fs::create_dir_all(&doomed).expect("create locked");
            fs::write(doomed.join("f"), "d\n").expect("write locked/f");
        }
    }
    let locked = denied(&dst, shape);
    // The cell is only meaningful while the mode denies the operation; root
    // ignores it, and a cell that cannot fail must not pass.
    let error = if matches!(shape, Shape::Unwritable) {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("chmod 0500");
        fs::write(locked.join("probe"), "").expect_err("a 0500 directory must not take a new name")
    } else {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o300)).expect("chmod 0300");
        fs::read_dir(&locked)
            .map(|_| ())
            .expect_err("a 0300 directory must not list for this user")
    };
    let code = error.raw_os_error().expect("an OS error");
    let text = error.to_string();
    let text = text
        .strip_suffix(&format!(" (os error {code})"))
        .unwrap_or(&text);
    format!("{text} ({code})")
}

/// A remote shell that runs the server command on this host.
fn write_rsh(root: &Path) -> PathBuf {
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").expect("write rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
    rsh
}

fn tree(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            let rel = path.strip_prefix(base).expect("under base");
            out.push(format!("./{}", rel.display()));
            if fs::symlink_metadata(&path).expect("lstat").is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = vec![".".to_owned()];
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Runs `shape` with `binary` as both ends over `leg`, adding `extra` options.
fn run(binary: &Path, leg: Leg, shape: Shape, extra: &[&str]) -> (Outcome, String) {
    let root = tempfile::TempDir::new().expect("temp dir");
    let root = root.path();
    let errno = build(root, shape);
    let src = format!("{}/", root.join("s").display());
    let dst = format!("{}/", root.join("d").display());
    let mut runner = OcRsyncCliRunner::new()
        .binary(binary)
        .env("OC_RSYNC_FALLBACK", "0")
        .args(["-rtv", "--delete"])
        .args(extra.iter().copied());
    let (from, to) = match leg {
        Leg::Local => (src, dst),
        Leg::RemoteShellPush | Leg::RemoteShellPull => {
            runner = runner
                .arg(format!("--rsh={}", write_rsh(root).display()))
                .arg(format!("--rsync-path={}", binary.display()));
            if matches!(leg, Leg::RemoteShellPush) {
                (src, format!("localhost:{dst}"))
            } else {
                (format!("localhost:{src}"), dst)
            }
        }
        Leg::DaemonPush => {
            let config = root.join("rsyncd.conf");
            fs::write(
                &config,
                format!(
                    "use chroot = no\n[m]\n    path = {}\n    read only = no\n",
                    root.join("d").display()
                ),
            )
            .expect("write rsyncd.conf");
            runner = runner.env(
                "RSYNC_CONNECT_PROG",
                format!(
                    "{} --config={} --daemon",
                    binary.display(),
                    config.display()
                ),
            );
            (src, "rsync://localhost/m/".to_owned())
        }
    };
    let out = runner.arg(from).arg(to).run().expect("child completes");
    let locked = denied(&root.join("d"), shape);
    let denied_mode = fs::metadata(&locked)
        .expect("stat denied dir")
        .permissions()
        .mode()
        & 0o7777;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("restore mode");

    let mask = |line: &str| {
        let canonical = fs::canonicalize(root).expect("canonical root");
        line.replace(&canonical.display().to_string(), "<root>")
            .replace(&root.display().to_string(), "<root>")
    };
    let lines = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| {
            line.starts_with("deleting ")
                || line.starts_with("cannot delete ")
                || line.starts_with("IO error encountered")
        })
        .map(str::to_owned)
        .collect();
    // The code-23 trailer names each implementation and its own source
    // location; the exit code carries what it reports.
    let stderr = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| !line.starts_with("rsync error: ") && !line.starts_with("oc-rsync error: "))
        .map(mask)
        .collect();
    let outcome = Outcome {
        status: out.status,
        lines,
        stderr,
        tree: tree(&root.join("d")),
        denied_mode,
    };
    (outcome, errno)
}

const STOPPED: [&str; 4] = [
    "cannot delete non-empty directory: a/x/locked",
    "deleting a/x/sib",
    "cannot delete non-empty directory: a/x",
    "IO error encountered -- skipping file deletion",
];

/// --delete-delay replays without the gate (generator.c:300-313), and
/// --ignore-errors opens it (generator.c:339).
const CONTINUED: [&str; 4] = [
    "cannot delete non-empty directory: a/x/locked",
    "deleting a/x/sib",
    "cannot delete non-empty directory: a/x",
    "deleting b/z",
];

const DOOMED_TREE: [&str; 8] = [
    ".",
    "./a",
    "./a/keep",
    "./a/x",
    "./a/x/locked",
    "./a/x/locked/f",
    "./b",
    "./b/keep",
];

fn expected_opendir(leg: Leg, rel: &str, errno: &str) -> String {
    match leg {
        Leg::DaemonPush => format!("rsync: [generator] opendir \"{rel}\" (in m) failed: {errno}"),
        _ => format!("rsync: [generator] opendir \"<root>/d/{rel}\" failed: {errno}"),
    }
}

/// What rsync 3.5.2 does with one shape, measured on every leg.
struct Expected<'a> {
    status: i32,
    lines: &'a [&'a str],
    /// Builds the stderr lines from the leg and the errno text.
    stderr: &'a dyn Fn(Leg, &str) -> Vec<String>,
    tree: &'a [&'a str],
    /// The denied directory's final mode, when the cell pins it.
    mode: Option<u32>,
}

/// Checks oc against the measured 3.5.2 outcome, then against 3.5.2 itself.
fn check_expected(leg: Leg, shape: Shape, extra: &[&str], want: &Expected<'_>) {
    let (ours, errno) = run(&oc_rsync(), leg, shape, extra);
    assert_eq!(
        ours.status,
        Some(want.status),
        "{leg:?} {extra:?}: {:?}",
        ours.stderr
    );
    assert_eq!(ours.lines, want.lines, "{leg:?} {extra:?}: delete lines");
    assert_eq!(
        ours.stderr,
        (want.stderr)(leg, &errno),
        "{leg:?} {extra:?}: stderr"
    );
    assert_eq!(ours.tree, want.tree, "{leg:?} {extra:?}: final tree");
    if let Some(mode) = want.mode {
        assert_eq!(ours.denied_mode, mode, "{leg:?} {extra:?}: final mode of a");
    }

    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let (theirs, _) = run(upstream.binary(), leg, shape, extra);
    assert_eq!(ours, theirs, "{leg:?} {extra:?}: oc and rsync 3.5.2 differ");
}

/// A run that stops at the failed listing of `rel` and exits 23.
fn check(leg: Leg, shape: Shape, extra: &[&str], lines: &[&str], tree: &[&str]) {
    let rel = match shape {
        Shape::DoomedSubdir => "a/x/locked",
        Shape::ListedDir => "a",
        Shape::Unwritable | Shape::Wide => unreachable!("these shapes have their own checks"),
    };
    let stderr = |leg: Leg, errno: &str| vec![expected_opendir(leg, rel, errno)];
    let mode = matches!(shape, Shape::ListedDir).then_some(0o700);
    check_expected(
        leg,
        shape,
        extra,
        &Expected {
            status: 23,
            lines,
            stderr: &stderr,
            tree,
            mode,
        },
    );
}

fn with_z(tree: &[&'static str]) -> Vec<&'static str> {
    let mut out = tree.to_vec();
    out.push("./b/z");
    out.sort_unstable();
    out
}

fn stops(leg: Leg, extra: &[&str]) {
    check(
        leg,
        Shape::DoomedSubdir,
        extra,
        &STOPPED,
        &with_z(&DOOMED_TREE),
    );
}

fn continues(leg: Leg, extra: &[&str]) {
    check(leg, Shape::DoomedSubdir, extra, &CONTINUED, &DOOMED_TREE);
}

/// The source file under the directory whose sweep failed still arrives.
fn copies_keep(extra: &[&str]) {
    let (ours, _) = run(&oc_rsync(), Leg::Local, Shape::DoomedSubdir, extra);
    assert!(
        ours.tree.iter().any(|entry| entry == "./a/keep"),
        "{extra:?}: a/keep was not copied: {:?}",
        ours.tree
    );
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let (theirs, _) = run(upstream.binary(), Leg::Local, Shape::DoomedSubdir, extra);
    assert_eq!(
        ours.tree, theirs.tree,
        "{extra:?}: final tree vs rsync 3.5.2"
    );
}

macro_rules! cells {
    ($($name:ident => $body:expr;)*) => {
        $(#[test] fn $name() { $body; })*
    };
}

cells! {
    local_copy_still_copies_a_keep_during => copies_keep(&[]);
    local_copy_still_copies_a_keep_before => copies_keep(&["--delete-before"]);
    local_copy_still_copies_a_keep_after => copies_keep(&["--delete-after"]);
    local_copy_still_copies_a_keep_delay => copies_keep(&["--delete-delay"]);
    local_copy_still_copies_a_keep_ignore_errors => copies_keep(&["--ignore-errors"]);

    local_during_stops_later_sweeps => stops(Leg::Local, &[]);
    local_before_stops_later_sweeps => stops(Leg::Local, &["--delete-before"]);
    local_after_stops_later_sweeps => stops(Leg::Local, &["--delete-after"]);
    local_delay_keeps_deleting => continues(Leg::Local, &["--delete-delay"]);
    local_ignore_errors_keeps_deleting => continues(Leg::Local, &["--ignore-errors"]);

    push_during_stops_later_sweeps => stops(Leg::RemoteShellPush, &[]);
    push_before_stops_later_sweeps => stops(Leg::RemoteShellPush, &["--delete-before"]);
    push_after_stops_later_sweeps => stops(Leg::RemoteShellPush, &["--delete-after"]);
    push_delay_keeps_deleting => continues(Leg::RemoteShellPush, &["--delete-delay"]);
    push_ignore_errors_keeps_deleting => continues(Leg::RemoteShellPush, &["--ignore-errors"]);

    pull_during_stops_later_sweeps => stops(Leg::RemoteShellPull, &[]);
    pull_before_stops_later_sweeps => stops(Leg::RemoteShellPull, &["--delete-before"]);
    pull_after_stops_later_sweeps => stops(Leg::RemoteShellPull, &["--delete-after"]);
    pull_delay_keeps_deleting => continues(Leg::RemoteShellPull, &["--delete-delay"]);
    pull_ignore_errors_keeps_deleting => continues(Leg::RemoteShellPull, &["--ignore-errors"]);

    daemon_during_stops_later_sweeps => stops(Leg::DaemonPush, &[]);
    daemon_before_stops_later_sweeps => stops(Leg::DaemonPush, &["--delete-before"]);
    daemon_after_stops_later_sweeps => stops(Leg::DaemonPush, &["--delete-after"]);
    daemon_delay_keeps_deleting => continues(Leg::DaemonPush, &["--delete-delay"]);
    daemon_ignore_errors_keeps_deleting => continues(Leg::DaemonPush, &["--ignore-errors"]);

    push_unlistable_listed_dir_deletes_nothing =>
        listed_dir_deletes_nothing(Leg::RemoteShellPush);
    pull_unlistable_listed_dir_deletes_nothing =>
        listed_dir_deletes_nothing(Leg::RemoteShellPull);
    daemon_unlistable_listed_dir_deletes_nothing =>
        listed_dir_deletes_nothing(Leg::DaemonPush);
    local_unlistable_listed_dir_deletes_nothing =>
        listed_dir_deletes_nothing(Leg::Local);

    local_unwritable_dir_keeps_its_victim_before =>
        unwritable_dir_keeps_its_victim(Leg::Local);
    push_unwritable_dir_keeps_its_victim_before =>
        unwritable_dir_keeps_its_victim(Leg::RemoteShellPush);
    pull_unwritable_dir_keeps_its_victim_before =>
        unwritable_dir_keeps_its_victim(Leg::RemoteShellPull);
    daemon_unwritable_dir_keeps_its_victim_before =>
        unwritable_dir_keeps_its_victim(Leg::DaemonPush);
}

macro_rules! control_cells {
    ($($name:ident => $leg:expr, $shape:expr, $timing:expr;)*) => {
        $(#[test] fn $name() { deletes_after_the_raise($leg, $shape, $timing); })*
    };
}

control_cells! {
    local_unlistable_during_deletes => Leg::Local, Shape::ListedDir, "--delete-during";
    local_unlistable_after_deletes => Leg::Local, Shape::ListedDir, "--delete-after";
    local_unlistable_delay_deletes => Leg::Local, Shape::ListedDir, "--delete-delay";
    local_unwritable_during_deletes => Leg::Local, Shape::Unwritable, "--delete-during";
    local_unwritable_after_deletes => Leg::Local, Shape::Unwritable, "--delete-after";
    local_unwritable_delay_deletes => Leg::Local, Shape::Unwritable, "--delete-delay";
    push_unlistable_during_deletes => Leg::RemoteShellPush, Shape::ListedDir, "--delete-during";
    push_unlistable_after_deletes => Leg::RemoteShellPush, Shape::ListedDir, "--delete-after";
    push_unlistable_delay_deletes => Leg::RemoteShellPush, Shape::ListedDir, "--delete-delay";
    push_unwritable_during_deletes => Leg::RemoteShellPush, Shape::Unwritable, "--delete-during";
    push_unwritable_after_deletes => Leg::RemoteShellPush, Shape::Unwritable, "--delete-after";
    push_unwritable_delay_deletes => Leg::RemoteShellPush, Shape::Unwritable, "--delete-delay";
    pull_unlistable_during_deletes => Leg::RemoteShellPull, Shape::ListedDir, "--delete-during";
    pull_unlistable_after_deletes => Leg::RemoteShellPull, Shape::ListedDir, "--delete-after";
    pull_unlistable_delay_deletes => Leg::RemoteShellPull, Shape::ListedDir, "--delete-delay";
    pull_unwritable_during_deletes => Leg::RemoteShellPull, Shape::Unwritable, "--delete-during";
    pull_unwritable_after_deletes => Leg::RemoteShellPull, Shape::Unwritable, "--delete-after";
    pull_unwritable_delay_deletes => Leg::RemoteShellPull, Shape::Unwritable, "--delete-delay";
    daemon_unlistable_during_deletes => Leg::DaemonPush, Shape::ListedDir, "--delete-during";
    daemon_unlistable_after_deletes => Leg::DaemonPush, Shape::ListedDir, "--delete-after";
    daemon_unlistable_delay_deletes => Leg::DaemonPush, Shape::ListedDir, "--delete-delay";
    daemon_unwritable_during_deletes => Leg::DaemonPush, Shape::Unwritable, "--delete-during";
    daemon_unwritable_after_deletes => Leg::DaemonPush, Shape::Unwritable, "--delete-after";
    daemon_unwritable_delay_deletes => Leg::DaemonPush, Shape::Unwritable, "--delete-delay";
}

/// Controls: every other timing sweeps `a` after the generator raised it to
/// owner rwx (generator.c:1941-1948), so `a/old` and `b/z` both go and the
/// run exits 0; the directory keeps its final mode.
fn deletes_after_the_raise(leg: Leg, shape: Shape, timing: &str) {
    let none = |_: Leg, _: &str| Vec::new();
    check_expected(
        leg,
        shape,
        &[timing],
        &Expected {
            status: 0,
            lines: &["deleting a/old", "deleting b/z"],
            stderr: &none,
            tree: &[".", "./a", "./a/keep", "./b", "./b/keep"],
            mode: Some(if matches!(shape, Shape::Unwritable) {
                0o500
            } else {
                0o700
            }),
        },
    );
}

/// `Unwritable` under --delete-before: the sweep lists `a` but cannot remove
/// `a/old` (delete.c:delete_item() reports the unlink failure), so it stays;
/// the error is not a listing failure, so `b`'s sweep still deletes `b/z`.
fn unwritable_dir_keeps_its_victim(leg: Leg) {
    let stderr = |_: Leg, errno: &str| {
        vec![format!(
            "rsync: [generator] delete_file: unlink(a/old) failed: {errno}"
        )]
    };
    check_expected(
        leg,
        Shape::Unwritable,
        &["--delete-before"],
        &Expected {
            status: 23,
            lines: &["deleting b/z"],
            stderr: &stderr,
            tree: &[".", "./a", "./a/keep", "./a/old", "./b", "./b/keep"],
            mode: Some(0o500),
        },
    );
}

/// `ListedDir` under --delete-before: the sweep of `a` lists nothing, so
/// `a/old` stays, and `b`'s sweep prints the notice instead of deleting `b/z`.
fn listed_dir_deletes_nothing(leg: Leg) {
    check(
        leg,
        Shape::ListedDir,
        &["--delete-before"],
        &["IO error encountered -- skipping file deletion"],
        &[
            ".", "./a", "./a/keep", "./a/old", "./b", "./b/keep", "./b/z",
        ],
    );
}

/// The parallel delete pass sweeps in windows: the directories before and
/// including the failed one are swept, every later one is left alone, and
/// the notice prints once.
#[test]
fn push_before_over_several_parallel_windows_stops_at_the_failed_directory() {
    let (ours, errno) = run(
        &oc_rsync(),
        Leg::RemoteShellPush,
        Shape::Wide,
        &["--delete-before"],
    );
    let failed = wide_dir(WIDE_FAILED);
    assert_eq!(ours.status, Some(23), "{:?}", ours.stderr);
    assert_eq!(
        ours.stderr,
        [expected_opendir(
            Leg::RemoteShellPush,
            &format!("{failed}/x/locked"),
            &errno
        )]
    );
    for index in 0..WIDE {
        let z = format!("./{}/z", wide_dir(index));
        assert_eq!(
            ours.tree.contains(&z),
            index > WIDE_FAILED,
            "{z}: swept iff at or before {failed}"
        );
    }
    let notices = ours
        .lines
        .iter()
        .filter(|line| line.starts_with("IO error encountered"))
        .count();
    assert_eq!(notices, 1, "{:?}", ours.lines);

    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let (theirs, _) = run(
        upstream.binary(),
        Leg::RemoteShellPush,
        Shape::Wide,
        &["--delete-before"],
    );
    assert_eq!(ours, theirs, "oc and rsync 3.5.2 differ");
}
