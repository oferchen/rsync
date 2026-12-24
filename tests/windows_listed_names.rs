//! `--delete` and names that a Windows path reads in another way.
//!
//! A path drops dots and spaces at the end of a name, NTFS keeps `g` and `g.`
//! apart. The delete pass takes its names from a listing, so an extra `g.` must
//! go and the `g` beside it, which the source has, must stay.
#![cfg(windows)]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

/// Every entry below `dir`, a path that begins with `\\?\`.
fn tree(dir: &Path) -> Vec<String> {
    let mut rows = Vec::new();
    for entry in fs::read_dir(dir).expect("read dir") {
        let entry = entry.expect("entry");
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().expect("type").is_dir() {
            rows.extend(
                tree(&entry.path())
                    .into_iter()
                    .map(|row| format!("{name}/{row}")),
            );
            rows.push(format!("{name}/"));
        } else {
            let content = fs::read_to_string(entry.path()).expect("read");
            rows.push(format!("{name}={content}"));
        }
    }
    rows.sort();
    rows
}

#[test]
fn delete_removes_the_listed_name_and_not_its_neighbour() {
    let rows: [&[&str]; 8] = [
        &["--delete"],
        &["--delete-before"],
        &["--delete-delay"],
        &["--delete-after"],
        &["--delete", "--max-delete=9"],
        &["--delete", "--one-file-system"],
        &["--delete", "--exclude=kept"],
        &["--delete", "--insecure-links"],
    ];
    let mut wrong = Vec::new();
    for options in rows {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("verbatim path");
        for side in ["src", "dest"] {
            fs::create_dir_all(root.join(side).join("s")).expect("s");
            for name in ["g", "h", r"s\f"] {
                fs::write(root.join(side).join(name), "both").expect(name);
            }
        }
        let dest = root.join("dest");
        fs::create_dir_all(dest.join("s.").join("d.")).expect("s.");
        for name in ["g.", "h ", r"s.\f", r"s.\d.\f."] {
            fs::write(dest.join(name), "extra").expect(name);
        }
        let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
            .arg("-rti")
            .args(options)
            .args(["src/", "dest/"])
            .current_dir(temp.path())
            .stdin(Stdio::null())
            .output()
            .expect("run oc-rsync");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut deleted: Vec<_> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("*deleting   "))
            .collect();
        deleted.sort_unstable();
        if tree(&dest) != ["g=both", "h=both", "s/", "s/f=both"]
            || deleted != ["g.", "h ", "s./", "s./d./", "s./d./f.", "s./f"]
            || output.status.code() != Some(0)
        {
            wrong.push(format!("{options:?}: {:?} {output:?}", tree(&dest)));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Both `g` and `g.` get a backup in one run, with their own old content, and
/// so do files of one name in `s`, `s.` and `s.\d.`.
#[test]
fn neighbours_have_their_own_backups() {
    let rows: [(&[&str], &[&str]); 2] = [
        (
            &["--backup", "--backup-dir=../bak"],
            &[
                "g.=old g.",
                "g=old g",
                "s./",
                "s./d./",
                "s./d./f=old s.d.",
                "s./f=old s.",
                "s/",
                "s/f=old s",
            ],
        ),
        (
            &["--backup"],
            &[
                "g.~=old g.",
                "g=new",
                "g~=old g",
                "s./",
                "s./d./",
                "s./d./f~=old s.d.",
                "s./f~=old s.",
                "s/",
                "s/f=new",
                "s/f~=old s",
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (options, expected) in rows {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("verbatim path");
        fs::create_dir_all(root.join("src").join("s")).expect("src");
        fs::create_dir_all(root.join("dest").join("s")).expect("dest");
        fs::create_dir_all(root.join("dest").join("s.").join("d.")).expect("s.");
        for (name, content) in [
            (r"src\g", "new"),
            (r"src\s\f", "new"),
            (r"dest\g", "old g"),
            (r"dest\s\f", "old s"),
            (r"dest\g.", "old g."),
            (r"dest\s.\f", "old s."),
            (r"dest\s.\d.\f", "old s.d."),
        ] {
            fs::write(root.join(name), content).expect(name);
        }
        let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
            .args(["-rt", "--delete"])
            .args(options)
            .args(["src/", "dest/"])
            .current_dir(temp.path())
            .stdin(Stdio::null())
            .output()
            .expect("run oc-rsync");
        let backups = root.join(if options.len() == 2 { "bak" } else { "dest" });
        let found = if backups.exists() {
            tree(&backups)
        } else {
            Vec::new()
        };
        if found != expected || output.status.code() != Some(0) {
            wrong.push(format!("{options:?}: {found:?} {output:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A file that another program holds open is named in an error, and the run
/// goes on: the other extra entries go and the source is copied.
///
/// upstream: delete.c:264-267 - `delete_file: %s(%s) failed`, no second try.
#[test]
fn a_file_in_use_is_named_and_the_rest_goes_on() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut wrong = Vec::new();
    for options in [
        &["--delete"][..],
        &["--delete-after"],
        &["--delete", "--max-delete=9"],
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("verbatim path");
        let dest = root.join("dest");
        fs::create_dir(root.join("src")).expect("src");
        fs::write(root.join("src").join("new"), "new").expect("new");
        fs::create_dir_all(dest.join("x")).expect("x");
        for name in ["aa", "zz", r"x\aa", r"x\zz"] {
            fs::write(dest.join(name), "extra").expect(name);
        }
        let in_use = ["used", r"x\used"].map(|name| {
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .share_mode(0)
                .open(dest.join(name))
                .expect(name)
        });
        let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
            .arg("-rt")
            .args(options)
            .args(["src/", "dest/"])
            .current_dir(temp.path())
            .stdin(Stdio::null())
            .output()
            .expect("run oc-rsync");
        drop(in_use);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let named = ["used", "x/used"].iter().all(|name| {
            let line = format!("delete_file: unlink({name}) failed: Device or resource busy (16)");
            stderr.matches(&line).count() == 1
        });
        if !named
            || tree(&dest) != ["new=new", "used=", "x/", "x/used="]
            || output.status.code() != Some(23)
        {
            wrong.push(format!("{options:?}: {:?} {output:?}", tree(&dest)));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A directory has the name of the backup of `f`, and a file in it is in use.
/// The backup is refused: `f` keeps its content, the file in use stays, and the
/// run goes on with `g`.
#[test]
fn a_backup_refused_by_a_file_in_use_keeps_the_original() {
    use std::os::windows::fs::OpenOptionsExt;
    let mut wrong = Vec::new();
    for (options, stale) in [
        (&["--backup"][..], r"dest\f~"),
        (&["--backup", "--backup-dir=bak"], r"dest\bak\f"),
        (&["--backup", "--backup-dir=../bak"], r"bak\f"),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("verbatim path");
        for (side, content) in [("src", "new"), ("dest", "older")] {
            fs::create_dir(root.join(side)).expect(side);
            for name in ["f", "g"] {
                fs::write(root.join(side).join(name), content).expect(name);
            }
        }
        let stale = root.join(stale);
        fs::create_dir_all(&stale).expect("directory at the backup name");
        let in_use = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(stale.join("used"))
            .expect("used");
        let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
            .arg("-rt")
            .args(options)
            .args(["src/", "dest/"])
            .current_dir(temp.path())
            .stdin(Stdio::null())
            .output()
            .expect("run oc-rsync");
        drop(in_use);
        let content = |name| fs::read_to_string(root.join("dest").join(name)).expect(name);
        if content("f") != "older"
            || content("g") != "new"
            || !stale.join("used").exists()
            || output.status.code() != Some(23)
        {
            wrong.push(format!("{options:?}: {:?} {output:?}", tree(&root)));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// NTFS can hold a file `NUL`, but a path that ends in it means the device,
/// which takes any data and keeps none. That must not count as a copy.
#[test]
fn a_device_name_is_an_error_and_not_a_silent_loss() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = fs::canonicalize(temp.path()).expect("verbatim path");
    for side in ["src", "dest"] {
        fs::create_dir(root.join(side)).expect(side);
    }
    for name in ["NUL", "f"] {
        fs::write(root.join("src").join(name), "data").expect(name);
    }
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .args(["-r", "src/", "dest/"])
        .current_dir(temp.path())
        .stdin(Stdio::null())
        .output()
        .expect("run oc-rsync");
    assert_eq!(output.status.code(), Some(23), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("NUL"),
        "{output:?}"
    );
    assert_eq!(tree(&root.join("dest")), ["f=data"], "{output:?}");
}
