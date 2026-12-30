//! An ordinary user's backup of files that belong to somebody else.
//!
//! WHY: only root can give a file to another owner, so the files of the last backup
//! never have the owner of the source. When that counts as a difference, no file is
//! linked with `--link-dest`, and each backup needs the full disk space again.
//!
//! The source is `/etc/passwd`, which belongs to root on every system. As root the
//! test gives a file of its own to somebody else, and `--no-super` makes the program
//! act as an ordinary user.
//!
//! upstream: rsync 3.5.3 generator.c `ownership_differs()` and `itemize()`

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

const ROUTES: [&str; 3] = ["local", "push", "pull"];

/// No user and no group of a test system.
const SOMEBODY: u32 = 1_234_567;

struct Setup {
    temp: TempDir,
    source: PathBuf,
    as_root: bool,
}

/// A source file that this user could not have made, and the empty `one` and `two`.
fn setup() -> Setup {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    for dir in ["one", "two"] {
        fs::create_dir(root.join(dir)).expect("mkdir");
    }
    let shell = root.join("rsh");
    fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write remote shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");

    let user = fs::metadata(root).expect("stat").uid();
    let as_root = user == 0;
    let mut source = PathBuf::from("/etc/passwd");
    if as_root {
        source = root.join("passwd");
        fs::write(&source, "text").expect("write source");
        chown(&source, Some(SOMEBODY), Some(SOMEBODY)).expect("chown source");
    }
    let owner = fs::metadata(&source).expect("stat source").uid();
    assert_ne!(owner, user, "{}: not another owner", source.display());
    Setup {
        temp,
        source,
        as_root,
    }
}

impl Setup {
    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Copies the source into the directory `to` and returns the output.
    fn copy(&self, route: &str, options: &[&str], to: &str) -> String {
        let program = env!("CARGO_BIN_EXE_oc-rsync");
        let mut from = self.source.display().to_string();
        let mut to = format!("{}/", self.root().join(to).display());
        let mut command = Command::new(program);
        command.arg("-a").args(options);
        if self.as_root {
            command.arg("--no-super");
        }
        if route != "local" {
            command
                .arg(format!("--rsh={}", self.root().join("rsh").display()))
                .arg(format!("--rsync-path={program}"));
        }
        if route == "push" {
            command.arg("-M--no-super");
            to.insert_str(0, "h:");
        }
        if route == "pull" {
            from.insert_str(0, "h:");
        }
        let output = command.args([from, to]).output().expect("run");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{route} {options:?}: {errors}");
        String::from_utf8(output.stdout).expect("text")
    }

    /// The inode of the copy in the directory `dir`, if there is one.
    fn inode(&self, dir: &str) -> Option<u64> {
        let copy = self.root().join(dir).join("passwd");
        fs::symlink_metadata(copy).ok().map(|found| found.ino())
    }
}

#[test]
fn an_unchanged_file_is_linked_to_the_last_backup() {
    for route in ROUTES {
        let setup = setup();
        setup.copy(route, &[], "one");
        setup.copy(route, &["--link-dest=../one"], "two");
        assert!(setup.inode("one").is_some(), "{route}");
        assert_eq!(setup.inode("two"), setup.inode("one"), "{route}");
    }
}

#[test]
fn an_unchanged_file_is_left_out_with_compare_dest() {
    for route in ROUTES {
        let setup = setup();
        setup.copy(route, &[], "one");
        setup.copy(route, &["--compare-dest=../one"], "two");
        assert_eq!(setup.inode("two"), None, "{route}");
    }
}

#[test]
fn a_second_copy_shows_no_row() {
    for route in ROUTES {
        let setup = setup();
        setup.copy(route, &[], "one");
        assert_eq!(setup.copy(route, &["-i"], "one"), "", "{route}");
    }
}

/// The control: a real difference still counts.
#[test]
fn a_file_with_another_mode_is_copied() {
    for route in ROUTES {
        let setup = setup();
        setup.copy(route, &[], "one");
        let copy = setup.root().join("one/passwd");
        fs::set_permissions(copy, fs::Permissions::from_mode(0o600)).expect("chmod");
        setup.copy(route, &["--link-dest=../one"], "two");
        assert!(setup.inode("two").is_some(), "{route}");
        assert_ne!(setup.inode("two"), setup.inode("one"), "{route}");
    }
}
