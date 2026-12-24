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
