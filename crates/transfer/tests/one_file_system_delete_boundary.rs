//! `--delete -x` leaves a destination directory on a foreign filesystem
//! unscanned, on a local copy and on a pull.
//!
//! upstream: generator.c:351-361 delete_in_dir() records each top directory's
//! device and returns before get_dirlist() for any other directory whose
//! device is not one of them. A destination subdirectory that is a mount point
//! therefore keeps its extraneous files, even though its source counterpart is
//! an ordinary directory. rsync 3.5.1 keeps `sub/extra` and `sub/deep/extra`
//! in exactly this fixture.
//!
//! Mounting needs a mount namespace: the scenario runs under `unshare -rm`,
//! and the tests skip, saying so, where unprivileged user namespaces are off.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::process::Command;

use test_support::{LSH_STUB_BIN, LshRunnerStub, create_tempdir, require_binaries};

/// Whether this host lets an unprivileged process create a mount namespace.
fn mount_namespaces_available() -> bool {
    Command::new("unshare")
        .args(["-rm", "true"])
        .status()
        .is_ok_and(|status| status.success())
}

/// Runs `transfer` (the oc-rsync argv after `-r --delete -x`) inside a fresh
/// mount namespace in which `dest/sub` is a tmpfs, and returns which of the
/// destination-only files survived.
fn run_with_mounted_subdir(root: &Path, transfer: &[String]) -> String {
    let src = root.join("src");
    for dir in ["sub", "plain"] {
        fs::create_dir_all(src.join(dir)).expect("mkdir src");
        fs::write(src.join(dir).join("keep"), dir).expect("write src file");
        fs::create_dir_all(root.join("dest").join(dir)).expect("mkdir dest");
    }
    fs::write(root.join("dest/plain/extra"), b"x").expect("write extra");
    let script = r#"
        set -e
        dest="$1"; shift
        mount -t tmpfs boundary "$dest/sub"
        echo x > "$dest/sub/extra"
        mkdir "$dest/sub/deep" && echo x > "$dest/sub/deep/extra"
        "$@"
        for f in plain/extra sub/extra sub/deep/extra sub/keep plain/keep; do
            [ -e "$dest/$f" ] && echo "kept $f"
        done
        true
    "#;
    let output = Command::new("unshare")
        .args(["-rm", "sh", "-c", script, "sh"])
        .arg(root.join("dest"))
        .args(transfer)
        .output()
        .expect("unshare runs");
    assert!(
        output.status.success(),
        "scenario failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 report")
}

fn assert_mount_left_unscanned(report: &str) {
    for kept in ["sub/extra", "sub/deep/extra", "sub/keep", "plain/keep"] {
        assert!(
            report.contains(&format!("kept {kept}\n")),
            "{kept} must survive: {report}"
        );
    }
    assert!(
        !report.contains("kept plain/extra"),
        "the same-filesystem extraneous file is still deleted: {report}"
    );
}

#[test]
fn local_delete_leaves_a_foreign_filesystem_unscanned() {
    require_binaries!("oc-rsync");
    if !mount_namespaces_available() {
        eprintln!("SKIP: unprivileged mount namespaces are unavailable");
        return;
    }
    let tmp = create_tempdir();
    let root = tmp.path();
    let oc = test_support::oc_rsync_bin();
    let report = run_with_mounted_subdir(
        root,
        &[
            oc.display().to_string(),
            "-r".into(),
            "--delete".into(),
            "-x".into(),
            format!("{}/", root.join("src").display()),
            format!("{}/", root.join("dest").display()),
        ],
    );
    assert_mount_left_unscanned(&report);
}

#[test]
fn pull_delete_leaves_a_foreign_filesystem_unscanned() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    if !mount_namespaces_available() {
        eprintln!("SKIP: unprivileged mount namespaces are unavailable");
        return;
    }
    let tmp = create_tempdir();
    let root = tmp.path();
    let oc = test_support::oc_rsync_bin();
    let stub = LshRunnerStub::locate().expect("lsh-stub located");
    let report = run_with_mounted_subdir(
        root,
        &[
            oc.display().to_string(),
            "-r".into(),
            "--delete".into(),
            "-x".into(),
            format!("--rsh={}", stub.path().display()),
            format!("--rsync-path={}", oc.display()),
            format!("localhost:{}/", root.join("src").display()),
            format!("{}/", root.join("dest").display()),
        ],
    );
    assert_mount_left_unscanned(&report);
}

/// Runs `script` in a fresh mount namespace, in the empty directory `root`,
/// with oc-rsync as `$1`, and returns what it printed.
fn run_mount_script(root: &Path, script: &str) -> String {
    let output = Command::new("unshare")
        .args(["-rm", "sh", "-c", script, "sh"])
        .arg(test_support::oc_rsync_bin())
        .current_dir(root)
        .output()
        .expect("unshare runs");
    assert!(
        output.status.success(),
        "scenario failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 report")
}

/// `a` and `a/c` are on two filesystems, and `a/y/m`, which only the
/// destination has, is a mount of the filesystem of `a/c`. The delayed
/// deletions must leave the files inside that mount alone.
///
/// rsync 3.5.2 deletes them: do_delayed_deletions() (generator.c:300-313) runs
/// with the device of the last directory that delete_in_dir() entered
/// (generator.c:351-362), here that of `a/c`.
#[test]
fn delayed_deletions_leave_a_mount_of_a_later_source_filesystem_alone() {
    require_binaries!("oc-rsync");
    if !mount_namespaces_available() {
        eprintln!("SKIP: unprivileged mount namespaces are unavailable");
        return;
    }
    let tmp = create_tempdir();
    let report = run_mount_script(
        tmp.path(),
        r#"
        set -e
        mkdir -p src/a/c dst/a disk
        echo 1 > src/a/g; echo 1 > src/a/c/f
        mount -t tmpfs disk disk
        mount -t tmpfs a dst/a
        mkdir -p disk/c disk/m dst/a/c dst/a/y/m
        echo x > disk/m/keep; echo x > dst/a/old
        mount --bind disk/c dst/a/c
        mount --bind disk/m dst/a/y/m
        [ "$(stat -c %d dst/a/c)" = "$(stat -c %d dst/a/y/m)" ]
        cd src
        "$1" -rxR --delete-delay a a/c ../dst > /dev/null 2>&1 || true
        cd ..
        for f in disk/m/keep dst/a/old disk/c/f; do
            [ -e "$f" ] && echo "kept $f"
        done
        true
        "#,
    );
    assert_eq!(report, "kept disk/m/keep\nkept disk/c/f\n");
}

/// `b` is a mount point, and `b/x/m`, below the missing source `b/x`, is a
/// mount of the filesystem that holds the destination root. Clearing `b/x` must
/// leave the files inside that mount alone.
///
/// rsync 3.5.2 deletes them: with --delete-after no delete pass has yet replaced
/// the destination root's device (main.c:783) when the missing source is
/// deleted (generator.c:1786-1793).
#[test]
fn a_missing_source_leaves_a_mount_of_the_root_filesystem_alone() {
    require_binaries!("oc-rsync");
    if !mount_namespaces_available() {
        eprintln!("SKIP: unprivileged mount namespaces are unavailable");
        return;
    }
    let tmp = create_tempdir();
    let report = run_mount_script(
        tmp.path(),
        r#"
        set -e
        mkdir -p src/b dst/b other
        echo 1 > src/b/g; echo x > other/keep
        mount -t tmpfs b dst/b
        mkdir -p dst/b/x/m; echo x > dst/b/old
        mount --bind other dst/b/x/m
        [ "$(stat -c %d dst)" = "$(stat -c %d dst/b/x/m)" ]
        cd src
        "$1" -rxR --delete-after --delete-missing-args b/ b/x ../dst > /dev/null 2>&1 || true
        cd ..
        for f in other/keep dst/b/old dst/b/g; do
            [ -e "$f" ] && echo "kept $f"
        done
        true
        "#,
    );
    assert_eq!(report, "kept other/keep\nkept dst/b/g\n");
}
