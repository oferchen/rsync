//! A source given as a bare name (`c`) is confined like the same directory
//! spelled `./c`: a directory below it that is replaced by a symlink during the
//! copy is refused, not followed out of the source.
//!
//! The replacement happens in the record handler, right after a chosen file was
//! copied, so no timing decides the result.
//!
//! upstream: flist.c:2261-2331 `secure_opendir()` and flist.c:346-388
//! `open_sender_source_path()` - every listing and every open is resolved
//! beneath the operand, whatever its spelling.

#![cfg(unix)]

use std::ffi::OsString;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::{env, fs};

use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan, LocalCopyRecord};
use tempfile::{TempDir, tempdir};

/// `s/c/{a, sub/{f, g}}` and `s/z/n` to copy, and `out/{f, g}` outside `s`.
fn fixture() -> TempDir {
    let temp = tempdir().expect("tempdir");
    let root = temp.path();
    for dir in ["s/c/sub", "s/z", "out", "d"] {
        fs::create_dir_all(root.join(dir)).expect("create directory");
    }
    for name in ["s/c/a", "s/c/sub/f", "s/c/sub/g", "s/z/n"] {
        fs::write(root.join(name), "inside").expect("write source");
    }
    for name in ["out/f", "out/g"] {
        fs::write(root.join(name), "OUTSIDE").expect("write outside");
    }
    temp
}

/// The files below `dir` that hold the outside content.
fn outside_copies(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).expect("list destination") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(outside_copies(&path));
        } else if fs::read(&path).expect("read copy") == b"OUTSIDE" {
            found.push(path);
        }
    }
    found
}

/// Copies `sources` from the working directory `cwd` and replaces `c/sub` by a
/// symlink to `out` once a file named `after` was copied.
fn copy_with_replaced_subdirectory(cwd: &str, sources: &[&str], relative: bool, after: &str) {
    let cell = format!("{sources:?} in {cwd}, relative {relative}, replaced after {after}");
    let temp = fixture();
    let root = temp.path().canonicalize().expect("canonical root");
    env::set_current_dir(root.join(cwd)).expect("enter the source");
    let operands: Vec<OsString> = sources
        .iter()
        .map(|source| source.replace("ABS", root.join("s").to_str().expect("UTF-8")))
        .map(OsString::from)
        .chain([root.join("d/").into_os_string()])
        .collect();
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let mut replaced = false;
    let mut handler = |record: LocalCopyRecord| {
        if !replaced && record.relative_path().ends_with(after) {
            replaced = true;
            fs::rename(root.join("s/c/sub"), root.join("moved")).expect("move sub");
            symlink("../../out", root.join("s/c/sub")).expect("link sub");
        }
    };
    let result = plan.execute_with_options_and_handler(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .recursive(true)
            .relative_paths(relative),
        Some(&mut handler),
    );
    env::set_current_dir("/").expect("leave the fixture");

    assert!(replaced, "{cell}: the source never changed");
    assert_eq!(
        outside_copies(&root.join("d")),
        Vec::<PathBuf>::new(),
        "{cell}"
    );
    let error = result.expect_err(&cell);
    assert_eq!(error.exit_code(), 23, "{cell}: {error}");
}

/// One test for all cells: the working directory belongs to the process.
#[test]
fn a_replaced_directory_below_a_bare_name_is_not_followed() {
    // `a` is copied before `c/sub` is listed, `sub/f` before `sub/g` is opened.
    for after in ["c/a", "sub/f"] {
        for sources in [
            &["c"][..],
            &["./c"],
            &["ABS/c"],
            &["../s/c"],
            &["c", "z"],
            &["z", "c"],
            &["c/.."],
            &["."],
        ] {
            copy_with_replaced_subdirectory("s", sources, false, after);
        }
        copy_with_replaced_subdirectory("s", &["c"], true, after);
        for parent in ["..", "../", "../.", "./.."] {
            copy_with_replaced_subdirectory("s/z", &[parent], false, after);
        }
    }
    copy_with_replaced_subdirectory("s", &["c/"], false, "a");
}
