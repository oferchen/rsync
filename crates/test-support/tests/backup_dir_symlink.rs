//! A symlink inside the `--backup-dir` tree, put there by the user to keep a
//! part of the backups elsewhere.
//!
//! rsync 3.5.3 (backup.c `copy_valid_path()`) writes the backup behind it. So
//! does a local copy and a pull. The server of a push may only write below the
//! directories it was given at its start, so it puts a directory in place of a
//! symlink that would lead out of them. The backup must be made in every case:
//! without it the run would stop, or the old file would be lost.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use test_support::oc_rsync_bin;

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("write");
}

/// Replaces `a/b/f` with `route`, where `bak/a` is a symlink to `elsewhere`.
fn check(route: &str) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write(&root.join("src/a/b/f"), "newer\n");
    write(&root.join("src/z"), "later\n");
    write(&root.join("dst/a/b/f"), "old\n");
    fs::create_dir_all(root.join("elsewhere/b")).expect("mkdir");
    fs::create_dir(root.join("bak")).expect("mkdir");
    symlink(root.join("elsewhere"), root.join("bak/a")).expect("symlink");
    // The client runs `<rsh> <host> <command...>`; drop the host.
    let rsh = root.join("rsh");
    write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod");

    let oc = oc_rsync_bin();
    let at = root.display();
    let (mut from, mut to) = (format!("{at}/src/"), format!("{at}/dst/"));
    match route {
        "push" => to.insert_str(0, "localhost:"),
        "pull" => from.insert_str(0, "localhost:"),
        _ => {}
    }
    let output = Command::new(&oc)
        .args(["-r", "-b"])
        .arg(format!("--backup-dir={at}/bak"))
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path={}", oc.display()))
        .args([from, to])
        .output()
        .expect("run oc-rsync");

    assert_eq!(output.status.code(), Some(0), "{route}: {output:?}");
    let read = |name: &str| fs::read_to_string(root.join(name)).expect(name);
    assert_eq!(read("dst/a/b/f"), "newer\n", "{route}");
    assert_eq!(read("dst/z"), "later\n", "{route}");
    assert_eq!(read("bak/a/b/f"), "old\n", "{route}");
    if route != "push" {
        assert_eq!(read("elsewhere/b/f"), "old\n", "{route}: behind the link");
    }
}

#[test]
fn a_local_copy_backs_up_behind_the_symlink() {
    check("local");
}

#[test]
fn a_pull_backs_up_behind_the_symlink() {
    check("pull");
}

#[test]
fn a_push_makes_its_backup_where_it_may_write() {
    check("push");
}
