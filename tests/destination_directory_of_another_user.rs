//! An existing destination directory that belongs to another user, but that the
//! receiver may still write to through its group or other bits.
//!
//! The receiver wants `u+rwx` on a directory while it fills it. It cannot chmod
//! this one, so rsync 3.5.2 prints one line, goes on with the contents and
//! exits 23. A local copy that gives up at the refused chmod leaves out every
//! file below the directory; a push or pull that hides it exits 0 although the
//! directory does not have the mode the run wanted.
//!
//! Giving the directory to another uid needs root: the cells use `sudo -n` and
//! fail when it is not available, so a host without the privilege cannot report
//! a refusal it never exercised. As root nothing is refused and there is
//! nothing to test.
//!
//! upstream: `rsync-3.5.2/generator.c:1932-1949` (`set_file_attrs()`, then the
//! `mode | S_IRWXU` raise, `FERROR_XFER`), `rsync-3.5.2/rsync.c:806-818`.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// uid 65534 is `nobody` on every supported Unix.
const OTHER_UID: u32 = 65534;

#[derive(Clone, Copy, Debug)]
enum Route {
    Local,
    Push,
    Pull,
}

const ROUTES: [Route; 3] = [Route::Local, Route::Push, Route::Pull];

/// Root may chmod every directory, so these cells need another user.
fn nothing_is_refused() -> bool {
    let root = platform::privilege::effective_uid() == 0;
    if root {
        eprintln!("SKIPPED: running as root, no chmod is refused");
    }
    root
}

/// What one run left behind.
struct Outcome {
    code: Option<i32>,
    errors: Vec<String>,
    names: Vec<String>,
}

fn sudo_chown(path: &Path, uid: u32) {
    let status = Command::new("sudo")
        .args(["-n", "chown", &uid.to_string()])
        .arg(path)
        .stdin(Stdio::null())
        .status();
    assert!(
        status.is_ok_and(|status| status.success()),
        "giving {} to uid {uid} needs passwordless sudo",
        path.display()
    );
}

/// What `src/a` holds.
#[derive(Clone, Copy, Debug)]
enum Source {
    /// The files `k` and `sub/k`.
    Files,
    /// The file `k`, which cannot be read.
    Unreadable,
    /// Nothing.
    Empty,
}

/// Copies `src/` over `dst/a`, a directory of another user
/// with permission bits `mode` that holds the file `x`.
fn copy(route: Route, mode: u32, options: &[&str], source: Source) -> Outcome {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = fs::canonicalize(temp.path()).expect("canonicalize");
    let from = base.join("src/a");
    fs::create_dir_all(&from).expect("mkdir src");
    fs::set_permissions(&from, fs::Permissions::from_mode(0o755)).expect("chmod src/a");
    match source {
        Source::Files => {
            fs::create_dir(from.join("sub")).expect("mkdir sub");
            fs::write(from.join("k"), "new\n").expect("write k");
            fs::write(from.join("sub/k"), "new\n").expect("write sub/k");
        }
        Source::Unreadable => {
            fs::write(from.join("k"), "new\n").expect("write k");
            fs::set_permissions(from.join("k"), fs::Permissions::from_mode(0o000))
                .expect("chmod k");
        }
        Source::Empty => {}
    }
    let dir = base.join("dst/a");
    fs::create_dir_all(&dir).expect("mkdir dst");
    fs::write(dir.join("x"), "extra\n").expect("write x");
    fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).expect("chmod dst/a");
    let me = fs::metadata(&dir).expect("stat dst/a").uid();
    sudo_chown(&dir, OTHER_UID);

    let shim = base.join("rsh.sh");
    fs::write(&shim, "#!/bin/sh\nshift\nexec /bin/sh -c \"$*\"\n").expect("write shim");
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
    let remote = |name: &str| format!("host:{}/{name}/", base.display());
    let mut command = Command::new(&binary);
    command.current_dir(&base).args(options);
    if !matches!(route, Route::Local) {
        command
            .arg("-e")
            .arg(&shim)
            .arg(format!("--rsync-path={}", binary.display()));
    }
    match route {
        Route::Local => command.args(["src/", "dst/"]),
        Route::Push => command.args(["src/".to_owned(), remote("dst")]),
        Route::Pull => command.args([remote("src"), "dst/".to_owned()]),
    };
    let output = command.output().expect("run oc-rsync");

    // Taken back first, so that a failed assertion leaves a removable tree.
    sudo_chown(&dir, me);
    let names = ["k", "sub/k", "x"]
        .into_iter()
        .filter(|name| dir.join(name).exists())
        .map(str::to_owned)
        .collect();
    // `--chmod=D555` closes these too, and a closed one keeps the tree on disk.
    for closed in [base.join("dst"), dir.clone(), dir.join("sub")] {
        if closed.exists() {
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).expect("unlock");
        }
    }
    Outcome {
        code: output.status.code(),
        errors: String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter(|line| !line.contains("(code 23)"))
            .map(|line| line.replace(&base.display().to_string(), "BASE"))
            .collect(),
        names,
    }
}

fn refused(what: &str) -> String {
    format!(
        "rsync: [generator] failed to {what} permissions on \"BASE/dst/a\": Operation not permitted (1)"
    )
}

fn assert_copied(route: Route, mode: u32, options: &[&str], errors: &[String], names: &[&str]) {
    let case = format!("{route:?} {mode:o} {options:?}");
    let outcome = copy(route, mode, options, Source::Files);
    assert_eq!(outcome.names, names, "{case}: entries of dst/a");
    assert_eq!(outcome.errors, errors, "{case}: error lines");
    assert_eq!(outcome.code, Some(23), "{case}: exit code");
}

/// Without `-p` the directory keeps its own bits, which lack owner `rwx`: the
/// refused raise is the one error, and `--delete` still removes the extra file.
#[test]
fn contents_are_copied_when_the_raise_is_refused() {
    if nothing_is_refused() {
        return;
    }
    for route in ROUTES {
        let modify = [refused("modify")];
        assert_copied(route, 0o577, &["-r"], &modify, &["k", "sub/k", "x"]);
        assert_copied(route, 0o577, &["-r", "--delete"], &modify, &["k", "sub/k"]);
        assert_copied(route, 0o577, &["-rm"], &modify, &["k", "sub/k", "x"]);
    }
}

/// With `-p` the mode to set (755) has owner `rwx`, so only `set_file_attrs()`
/// complains. Testing the bits on disk instead adds a second line.
#[test]
fn a_refused_mode_is_reported_once_with_perms() {
    if nothing_is_refused() {
        return;
    }
    for route in ROUTES {
        assert_copied(
            route,
            0o577,
            &["-rp"],
            &[refused("set")],
            &["k", "sub/k", "x"],
        );
    }
}

/// With `-p` and a mode to set that lacks owner `rwx`, both chmods are refused
/// and both are reported, in upstream's order.
#[test]
fn a_restrictive_target_mode_reports_both_refusals() {
    if nothing_is_refused() {
        return;
    }
    assert_copied(
        Route::Local,
        0o577,
        &["-rp", "--chmod=D555"],
        &[refused("set"), refused("modify")],
        &["k", "sub/k", "x"],
    );
}

/// With `--prune-empty-dirs` a local copy settles the directory after its
/// contents. A file that cannot be read is still in the list, so rsync visits the
/// directory and reports the chmod. A directory without files is not in the list:
/// nothing is tried there and nothing is reported.
///
/// upstream: `rsync-3.5.2/flist.c:3677-3727`.
#[test]
fn a_pruned_directory_is_reported_only_if_it_is_listed() {
    if nothing_is_refused() {
        return;
    }
    let listed = copy(Route::Local, 0o577, &["-rm"], Source::Unreadable);
    let lines = |line: &String| *line == refused("modify");
    assert_eq!(listed.errors.iter().filter(|line| lines(line)).count(), 1);
    assert_eq!(listed.code, Some(23), "{:?}", listed.errors);
    assert_eq!(listed.names, ["x"]);

    let pruned = copy(Route::Local, 0o577, &["-rm"], Source::Empty);
    assert_eq!(pruned.errors, Vec::<String>::new());
    assert_eq!(pruned.code, Some(0));
    assert_eq!(pruned.names, ["x"]);
}

/// A dry run changes nothing, so nothing can be refused.
#[test]
fn a_dry_run_reports_no_refused_chmod() {
    if nothing_is_refused() {
        return;
    }
    for route in ROUTES {
        for options in [&["-rn"][..], &["-rpn"], &["-rmn"]] {
            let outcome = copy(route, 0o577, options, Source::Files);
            assert_eq!(
                outcome.errors,
                Vec::<String>::new(),
                "{route:?} {options:?}"
            );
            assert_eq!(outcome.code, Some(0), "{route:?} {options:?}");
            assert_eq!(outcome.names, ["x"], "{route:?} {options:?}");
        }
    }
}

/// `--super` makes rsync act as root, so it tries no raise that could be
/// refused: the contents are copied and the exit code is 0.
///
/// upstream: `rsync-3.5.2/generator.c:1941`.
#[test]
fn super_reports_no_refused_raise() {
    if nothing_is_refused() {
        return;
    }
    let options = ["-r", "--super", "--no-p", "--no-o", "--no-g"];
    for route in ROUTES {
        let outcome = copy(route, 0o577, &options, Source::Files);
        assert_eq!(outcome.errors, Vec::<String>::new(), "{route:?}");
        assert_eq!(outcome.code, Some(0), "{route:?}");
        assert_eq!(outcome.names, ["k", "sub/k", "x"], "{route:?}");
    }
}
