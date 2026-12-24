//! Local copies of a source given as a bare name (`c`) and in other spellings,
//! from the working directory, with the results of rsync 3.5.2.
//!
//! A directory that can be read but not searched is an I/O error, so `--delete`
//! keeps the old files. That holds only when the directory is opened beneath
//! its anchor: listing it by path succeeds and finds it empty.
//!
//! upstream: flist.c:2261-2331 `secure_opendir()`, used by flist.c:2368-2372
//! unless `--copy-links`, `--copy-dirlinks`, `--copy-unsafe-links` or
//! `--insecure-links` is given; generator.c:339-346 stops the deletion.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::{UpstreamVersion, require_upstream_rsync};

struct Cell {
    /// Options and sources, separated by spaces; run in `s`, copied to `../d/`.
    args: &'static str,
    /// A path below the fixture and the mode it has during the run.
    mode: Option<(&'static str, u32)>,
    exit: i32,
    /// Every file below `d` afterwards.
    files: &'static [&'static str],
}

const fn cell(args: &'static str, files: &'static [&'static str]) -> Cell {
    Cell {
        args,
        mode: None,
        exit: 0,
        files,
    }
}

const fn sealed(
    args: &'static str,
    path: &'static str,
    mode: u32,
    exit: i32,
    files: &'static [&'static str],
) -> Cell {
    Cell {
        args,
        mode: Some((path, mode)),
        exit,
        files,
    }
}

const C: &[&str] = &["c/f", "c/sub/g", "e/old"];
const CONTENTS: &[&str] = &["e/old", "f", "sub/g"];

/// Cells that every user can run.
const SPELLINGS: &[Cell] = &[
    cell("-r c", C),
    cell("-r ./c", C),
    cell("-rR c", C),
    cell("-rR c/sub", &["c/sub/g", "e/old"]),
    cell("-r c/", CONTENTS),
    cell("-r c/.", CONTENTS),
    cell("-r c/sub/..", CONTENTS),
    cell("-r c z", &["c/f", "c/sub/g", "e/old", "z/n"]),
    cell("-r c/f", &["e/old", "f"]),
    cell("top", &["e/old", "top"]),
    cell("top c/f", &["e/old", "f", "top"]),
    cell("-rL c", C),
    cell("-rk c", C),
    cell("-r --copy-unsafe-links c", C),
    cell("-r --insecure-links c", C),
    cell("-r --delete e", &[]),
    cell("-r --exclude=/* /", &["e/old"]),
];

/// Cells that depend on refused permissions, which root does not get.
const PERMISSIONS: &[Cell] = &[
    sealed("-r --delete e", "s/e", 0o000, 23, &["e/old"]),
    sealed("-r --delete e", "s/e", 0o100, 23, &["e/old"]),
    sealed("-r --delete e", "s/e", 0o400, 23, &["e/old"]),
    sealed("-r --delete e", "s/e", 0o600, 23, &["e/old"]),
    sealed("-r --delete ./e", "s/e", 0o600, 23, &["e/old"]),
    sealed("-rR --delete e", "s/e", 0o600, 23, &["e/old"]),
    sealed("-r --delete e z", "s/e", 0o600, 23, &["e/old", "z/n"]),
    sealed("-r c", "s/c/sub", 0o600, 23, &["c/f", "e/old"]),
    // These options list the directory by path, in rsync 3.5.2 too.
    sealed("-rL --delete e", "s/e", 0o600, 0, &[]),
    sealed("-rk --delete e", "s/e", 0o600, 0, &[]),
    sealed("-r --copy-unsafe-links --delete e", "s/e", 0o600, 0, &[]),
    sealed("-r --insecure-links --delete e", "s/e", 0o600, 0, &[]),
];

/// A working directory that may be entered but not read. Its descriptor is held
/// by location, which needs `O_PATH`.
#[cfg(target_os = "linux")]
const UNREADABLE_WORKING_DIRECTORY: &[Cell] = &[
    sealed("-r c", "s", 0o311, 0, C),
    sealed("-r ./c", "s", 0o311, 0, C),
    sealed("top", "s", 0o311, 0, &["e/old", "top"]),
];
#[cfg(not(target_os = "linux"))]
const UNREADABLE_WORKING_DIRECTORY: &[Cell] = &[];

fn fixture() -> TempDir {
    let temp = test_support::create_tempdir();
    for dir in ["s/c/sub", "s/e", "s/z", "d/e"] {
        fs::create_dir_all(temp.path().join(dir)).expect("create directory");
    }
    for file in ["s/top", "s/c/f", "s/c/sub/g", "s/z/n", "d/e/old"] {
        fs::write(temp.path().join(file), file).expect("write file");
    }
    temp
}

fn files_below(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("list destination") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                let name = path.strip_prefix(root).expect("below the destination");
                found.push(name.to_str().expect("UTF-8").to_owned());
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

/// Runs every cell with `program` and returns the ones that differ.
fn differences(program: &Path, cells: &[Cell]) -> Vec<String> {
    let mut wrong = Vec::new();
    for cell in cells {
        let temp = fixture();
        let set_mode = |mode: Option<u32>| {
            if let Some((path, sealed)) = cell.mode {
                let mode = fs::Permissions::from_mode(mode.unwrap_or(sealed));
                fs::set_permissions(temp.path().join(path), mode).expect("set mode");
            }
        };
        let mut command = Command::new(program);
        command
            .current_dir(temp.path().join("s"))
            .args(cell.args.split(' '))
            .arg("../d/");
        set_mode(None);
        let output = command.output().expect("run the copy");
        set_mode(Some(0o755));
        let files = files_below(&temp.path().join("d"));
        if output.status.code() != Some(cell.exit) || files != cell.files {
            let mode = cell
                .mode
                .map_or_default(|(path, mode)| format!(" with {path} at mode {mode:03o}"));
            wrong.push(format!(
                "`{}`{mode}: {}, {files:?}, expected exit {} and {:?}\n{}",
                cell.args,
                output.status,
                cell.exit,
                cell.files,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    wrong
}

fn all_differences(program: &Path) -> Vec<String> {
    let mut wrong = differences(program, SPELLINGS);
    let temp = test_support::create_tempdir();
    if fs::metadata(temp.path()).expect("stat").uid() == 0 {
        eprintln!("skip the permission cells: root may search every directory");
    } else {
        wrong.extend(differences(program, PERMISSIONS));
        wrong.extend(differences(program, UNREADABLE_WORKING_DIRECTORY));
    }
    wrong
}

#[test]
fn sources_named_from_the_working_directory_give_the_upstream_result() {
    let oc = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
    let wrong = all_differences(&oc);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The table above is what rsync 3.5.2 does.
#[test]
fn upstream_gives_the_expected_result() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let wrong = all_differences(upstream.binary());
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
