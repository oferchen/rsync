//! `--list-only` never enters the destination, so a relative `--temp-dir` or
//! `--backup-dir` names an entry of the directory the receiver started in: the
//! client's own, or on a push the server's. Every other run enters the
//! destination first and looks there.
//!
//! upstream: main.c:725-726 - `get_local_name()` returns early; main.c:1036-1075
//! - `do_recv()` then checks both options.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

/// Each option value exists either in the working directory or in `dst`. The
/// module root is the client's working directory too. The daemon is started in
/// another directory, `empty`, which holds none of the values: a listing must
/// look in the module root, not where the daemon happens to run.
fn fixture() -> tempfile::TempDir {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let root = dir.path();
    for name in ["src", "empty", "dst/in_dst", "in_cwd"] {
        fs::create_dir_all(root.join(name)).expect("create directory");
    }
    fs::write(root.join("src/f"), b"data\n").expect("write source");
    fs::write(root.join("file_in_cwd"), b"").expect("write file");
    fs::write(root.join("dst/file_in_dst"), b"").expect("write file");
    script(&root.join("rsh"), "shift\nexec \"$@\"");
    fs::write(
        root.join("d.conf"),
        format!(
            "use chroot = no\n[m]\npath = {}\nread only = no\n",
            root.display()
        ),
    )
    .expect("write daemon config");
    // The client runs `<rsync-path> --server --daemon .`.
    script(
        &root.join("daemon"),
        &format!(
            "shift 2\ncd \"{0}/empty\" || exit 9\nexec \"{1}\" --server --daemon \"--config={0}/d.conf\" \"$@\"",
            root.display(),
            oc_rsync().display()
        ),
    );
    let recorded = run(root, &["-r", "--write-batch=B", "src/", "empty/"]);
    assert!(recorded.status.success(), "{recorded:?}");
    dir
}

fn run(cwd: &Path, args: &[&str]) -> Output {
    Command::new(oc_rsync())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("spawn")
}

/// Runs one route with `flags` and checks which of the four values it refuses.
fn check(route: &[&str], flags: &[&str], enters_destination: bool) {
    let dir = fixture();
    let root = dir.path();
    let here = root.display();
    let rsh = format!("--rsh={here}/rsh");
    let server = format!("--rsync-path={}", oc_rsync().display());
    let daemon = format!("--rsync-path={here}/daemon");
    let remote_src = format!("h:{here}/src/");
    let remote_dst = format!("h:{here}/dst/");
    let route: Vec<&str> = route
        .iter()
        .map(|arg| match *arg {
            "RSH" => rsh.as_str(),
            "SERVER" => server.as_str(),
            "DAEMON" => daemon.as_str(),
            "REMOTE_SRC" => remote_src.as_str(),
            "REMOTE_DST" => remote_dst.as_str(),
            other => other,
        })
        .collect();
    let missing = |name: &str| format!("The temp-dir does not exist: {name}");
    let no_dir = |name: &str| format!("The backup-dir is not a directory: {name}");
    for (option, refused, message) in [
        (
            &["--temp-dir=in_dst"][..],
            !enters_destination,
            missing("in_dst"),
        ),
        (
            &["--temp-dir=in_cwd"],
            enters_destination,
            "The temp-dir does not exist: ".into(),
        ),
        (
            &["-b", "--backup-dir=file_in_dst"],
            enters_destination,
            no_dir("file_in_dst"),
        ),
        (
            &["-b", "--backup-dir=file_in_cwd"],
            !enters_destination,
            no_dir("file_in_cwd"),
        ),
    ] {
        let args = [&["-r"], flags, option, &route].concat();
        let out = run(root, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let what = format!("{args:?}: {out:?}");
        assert_eq!(out.status.code(), Some(i32::from(refused)), "{what}");
        assert_eq!(stderr.contains(&message), refused, "{what}");
        assert!(!root.join("dst/f").exists(), "{what}");
    }
}

/// A listing with and without `-n`, and `-n` alone as the control that the
/// destination is still entered when nothing is listed.
fn check_modes(route: &[&str]) {
    check(route, &["--list-only"], false);
    check(route, &["-n", "--list-only"], false);
    check(route, &["-n"], true);
}

#[test]
fn a_local_listing_stays_in_the_working_directory() {
    check_modes(&["src/", "dst/"]);
}

#[test]
fn a_pull_listing_stays_in_the_working_directory() {
    check_modes(&["RSH", "SERVER", "REMOTE_SRC", "dst/"]);
}

#[test]
fn a_push_listing_stays_in_the_servers_working_directory() {
    check_modes(&["RSH", "SERVER", "src/", "REMOTE_DST"]);
}

#[test]
fn a_replay_listing_stays_in_the_working_directory() {
    check_modes(&["--read-batch=B", "dst/"]);
}

#[test]
fn a_daemon_pull_listing_stays_in_the_working_directory() {
    check_modes(&["RSH", "DAEMON", "h::m/src/", "dst/"]);
}

#[test]
fn a_daemon_push_listing_stays_in_the_module_root() {
    check_modes(&["RSH", "DAEMON", "src/", "h::m/dst/"]);
}

/// One operand is a source, never a destination (options.c:2376).
#[test]
fn a_listing_of_one_operand_stays_in_the_working_directory() {
    check(&["src/"], &[], false);
    check(&["RSH", "SERVER", "REMOTE_SRC"], &[], false);
    check(&["RSH", "DAEMON", "h::m/src/"], &[], false);
}
