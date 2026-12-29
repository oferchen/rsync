//! With `--delete-delay` a destination directory that cannot be listed stops the
//! choice of files to delete in every later directory. The files chosen before it
//! are still deleted at the end of the run.
//!
//! upstream: `generator.c:339-346` `delete_in_dir()` makes the choice for
//! `--delete-delay` too and returns once `io_error` holds `IOERR_GENERAL`, which
//! `flist.c:2384` sets for the failed `opendir()`.
//!
//! Each cell checks oc and, when it is available, rsync 3.5.2 on the same tree.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use test_support::{OcRsyncCliRunner, UpstreamVersion, capability_missing, require_upstream_rsync};

const NOTICE: &str = "IO error encountered -- skipping file deletion";

#[derive(Clone, Copy, Debug)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonPush,
}

const ROUTES: [Route; 4] = [Route::Local, Route::Push, Route::Pull, Route::DaemonPush];

/// A directory of root that this user may not list. Its owner has all rights, so
/// a transfer does not try to change its mode.
fn unlistable() -> Option<PathBuf> {
    let candidates = [
        "/root",
        "/lost+found",
        "/var/cache/ldconfig",
        "/var/lib/private",
        "/var/root",
    ];
    candidates.iter().map(PathBuf::from).find(|path| {
        fs::metadata(path)
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o700 == 0o700)
            && fs::read_dir(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

/// The directories of one tree. Each but `link` holds a new file in the source
/// and an extra file in the destination.
struct Tree {
    dirs: &'static [&'static str],
    /// Stands in the destination as a symlink to the directory that cannot be
    /// listed, and is an empty directory in the source.
    link: &'static str,
    /// The directories that come after `link`.
    later: &'static [&'static str],
    /// The directory whose filter file `.rules` is a FIFO in the destination,
    /// which ends the run.
    fifo: Option<&'static str>,
}

const FLAT: Tree = Tree {
    dirs: &["a", "y", "z"],
    link: "m",
    later: &["y", "z"],
    fifo: None,
};

const NESTED: Tree = Tree {
    dirs: &["a", "b", "c", "c/d"],
    link: "b/m",
    later: &["c", "c/d"],
    fifo: None,
};

/// What one run left behind.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: Option<i32>,
    /// The directories whose extra file is still there.
    extra: Vec<&'static str>,
    copied: usize,
    opendir_lines: usize,
    notices: usize,
}

/// Copies the source of `tree` with `-rK` onto its destination.
fn run(
    binary: &Path,
    locked: &Path,
    tree: &Tree,
    route: Route,
    options: &[&str],
) -> (Outcome, String) {
    let scratch = tempfile::tempdir().expect("temp dir");
    let root = scratch.path().canonicalize().expect("canonical temp dir");
    for dir in tree.dirs {
        for (side, file) in [("src", "f"), ("dst", "extra")] {
            let dir = root.join(side).join(dir);
            fs::create_dir_all(&dir).expect("create directory");
            fs::write(dir.join(file), b"data").expect("write file");
        }
    }
    fs::create_dir(root.join("src").join(tree.link)).expect("create directory");
    symlink(locked, root.join("dst").join(tree.link)).expect("create symlink");
    if let Some(dir) = tree.fifo {
        let rules = root.join("dst").join(dir).join(".rules");
        nix::unistd::mkfifo(&rules, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
    }
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").expect("write rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");

    let src = format!("{}/", root.join("src").display());
    let dst = format!("{}/", root.join("dst").display());
    let mut runner = OcRsyncCliRunner::new()
        .binary(binary)
        .env("OC_RSYNC_FALLBACK", "0")
        .arg("-rK")
        .args(options.iter().copied());
    if matches!(route, Route::Push | Route::Pull) {
        runner = runner
            .arg(format!("--rsh={}", rsh.display()))
            .arg(format!("--rsync-path={}", binary.display()));
    }
    let (from, to) = match route {
        Route::Local => (src, dst),
        Route::Push => (src, format!("localhost:{dst}")),
        Route::Pull => (format!("localhost:{src}"), dst),
        Route::DaemonPush => {
            let config = root.join("rsyncd.conf");
            let module = format!("use chroot = no\n[m]\npath = {dst}\nread only = no\n");
            fs::write(&config, module).expect("write rsyncd.conf");
            let daemon = format!(
                "{} --config={} --daemon",
                binary.display(),
                config.display()
            );
            runner = runner.env("RSYNC_CONNECT_PROG", daemon);
            (src, "rsync://localhost/m/".to_owned())
        }
    };
    let output = runner.arg(from).arg(to).run().expect("child completes");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let with = |name: &str| {
        let holds = |dir: &&&str| root.join("dst").join(dir).join(name).exists();
        tree.dirs.iter().filter(holds).copied().collect::<Vec<_>>()
    };
    let outcome = Outcome {
        status: output.status,
        extra: with("extra"),
        copied: with("f").len(),
        opendir_lines: text.matches("[generator] opendir ").count(),
        notices: text.matches(NOTICE).count(),
    };
    (outcome, text)
}

/// [`unlistable`], or `None` and a note where the cells cannot run.
fn locked_directory() -> Option<PathBuf> {
    let locked = unlistable();
    if locked.is_none() {
        assert!(
            fs::read_dir("/root").is_ok(),
            "no directory of root to test with, and this user is not root"
        );
        capability_missing("root can list every directory");
    }
    locked
}

fn check(tree: &Tree, options: &[&str], stops: bool) {
    let Some(locked) = locked_directory() else {
        return;
    };
    let want = Outcome {
        status: Some(23),
        extra: if stops {
            tree.later.to_vec()
        } else {
            Vec::new()
        },
        copied: tree.dirs.len(),
        opendir_lines: 1,
        // Once for the run, however many directories are left alone.
        notices: usize::from(stops),
    };
    let oc_rsync = Path::new(env!("CARGO_BIN_EXE_oc-rsync"));
    let upstream = require_upstream_rsync(UpstreamVersion::V3_5_2);
    for route in ROUTES {
        let (got, text) = run(oc_rsync, &locked, tree, route, options);
        assert_eq!(got, want, "{route:?} {options:?}: {text}");
        if let Some(upstream) = &upstream {
            let (got, text) = run(upstream.binary(), &locked, tree, route, options);
            assert_eq!(got, want, "rsync 3.5.2, {route:?} {options:?}: {text}");
        }
    }
}

#[test]
fn later_directories_keep_their_files() {
    check(&FLAT, &["--delete-delay"], true);
}

#[test]
fn later_directories_keep_their_files_after_a_nested_one() {
    check(&NESTED, &["--delete-delay"], true);
}

#[test]
fn later_directories_keep_their_files_with_a_whole_file_list() {
    for tree in [&FLAT, &NESTED] {
        check(tree, &["--delete-delay", "--no-inc-recursive"], true);
    }
}

#[test]
fn later_directories_keep_their_files_with_a_delete_limit() {
    for tree in [&FLAT, &NESTED] {
        check(tree, &["--delete-delay", "--max-delete=100"], true);
    }
}

#[test]
fn ignore_errors_deletes_in_every_directory() {
    check(&FLAT, &["--delete-delay", "--ignore-errors"], false);
}

/// WHY: a filter file that ends the run must not hide that an earlier directory
/// was left alone for another reason. rsync 3.5.2 waits for the FIFO's writer,
/// so only oc-rsync runs these cells.
#[test]
fn a_later_filter_file_that_ends_the_run_does_not_hide_the_failed_listing() {
    const STOPPED: Tree = Tree {
        fifo: Some("z"),
        ..FLAT
    };
    let Some(locked) = locked_directory() else {
        return;
    };
    let oc_rsync = Path::new(env!("CARGO_BIN_EXE_oc-rsync"));
    for route in [Route::Push, Route::Pull, Route::DaemonPush] {
        for when in ["--delete-before", "--delete-delay"] {
            // Without --ignore-errors the failed listing ends the deletion
            // before the FIFO is reached.
            let options = [
                when,
                "--ignore-errors",
                "--no-inc-recursive",
                "--filter=: .rules",
            ];
            let (got, text) = run(oc_rsync, &locked, &STOPPED, route, &options);
            assert_eq!(got.status, Some(11), "{route:?} {when}: {text}");
            assert_eq!(got.opendir_lines, 1, "{route:?} {when}: {text}");
            assert!(text.contains("it is a FIFO"), "{route:?} {when}: {text}");
            assert_eq!(got.extra, STOPPED.dirs, "{route:?} {when}: {text}");
        }
    }
}
