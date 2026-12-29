//! A directory that `--relative` lists above a source is opened to its owner
//! while the copy works below it.
//!
//! It is a directory of the transfer like any other. If its owner may not search
//! or write it, at the destination or because the source has such a mode, nothing
//! could be written below it otherwise.
//!
//! upstream: `rsync-3.5.2/generator.c:1932-1949` sets the mode and adds `S_IRWXU`,
//! `generator.c:2638-2643` gives back a mode without `S_IWUSR`.
#![cfg(unix)]

use engine::local_copy::{LocalCopyExecution, LocalCopyOptions, LocalCopyPlan};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

struct Trees {
    temp: tempfile::TempDir,
}

impl Trees {
    /// `src/a` with a file and two directories; `dst` is empty.
    fn new() -> Self {
        let trees = Self {
            temp: test_support::create_tempdir(),
        };
        for name in ["src/a/f", "src/a/sub/k", "src/a/two/k"] {
            trees.write(name);
        }
        fs::create_dir(trees.path("dst")).expect("dst");
        trees
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn write(&self, name: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        fs::write(path, name).expect("file");
    }

    fn chmod(&self, name: &str, mode: u32) {
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(mode)).expect("chmod");
    }

    /// Copies `sources`, names below `src`, with `--relative`.
    fn copy(&self, sources: &[&str], execution: LocalCopyExecution, options: LocalCopyOptions) {
        let mut operands: Vec<OsString> = sources
            .iter()
            .map(|name| format!("{}/./{name}", self.path("src").display()).into())
            .collect();
        operands.push(self.path("dst").into());
        LocalCopyPlan::from_operands_with_relative(&operands, true)
            .expect("plan")
            .execute_with_report(execution, options.recursive(true).relative_paths(true))
            .expect("copy");
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path)
        .expect("stat")
        .permissions()
        .mode()
        & 0o7777
}

fn is_root() -> bool {
    let root = platform::privilege::effective_uid() == 0;
    if root {
        eprintln!("skipped: no mode closes a directory to root");
    }
    root
}

/// WHY: the user owns `dst/a` and asked for `a/sub`. Leaving it out because `a`
/// is closed loses the file, and with `--delete` keeps the old ones. A mode
/// without the owner's write bit was chosen on purpose and has to come back.
#[test]
fn a_closed_parent_is_opened_for_the_copy() {
    if is_root() {
        return;
    }
    for (before, permissions, after) in [
        (0o600, false, 0o700),
        (0o200, false, 0o700),
        (0o400, false, 0o400),
        (0o000, false, 0o000),
        (0o600, true, 0o755),
        (0o000, true, 0o755),
    ] {
        let case = format!("{before:o}, permissions: {permissions}");
        let trees = Trees::new();
        trees.write("dst/a/sub/old");
        trees.chmod("src/a", 0o755);
        trees.chmod("dst/a", before);
        let options = LocalCopyOptions::default()
            .permissions(permissions)
            .delete(true);
        trees.copy(&["a/sub", "a/f"], LocalCopyExecution::Apply, options);
        assert_eq!(mode(&trees.path("dst/a")), after, "{case}");
        trees.chmod("dst/a", 0o755);
        assert!(trees.path("dst/a/sub/k").exists(), "{case}");
        assert!(trees.path("dst/a/f").exists(), "{case}");
        assert!(!trees.path("dst/a/sub/old").exists(), "{case}");
    }
}

/// WHY: `src/a` is read-only, and the first source gives that mode to `dst/a`.
/// The later sources below `a` must still arrive.
#[test]
fn a_read_only_parent_stays_open_for_the_next_source() {
    for exists in [false, true] {
        let trees = Trees::new();
        if exists {
            trees.write("dst/a/other");
        }
        trees.chmod("src/a", 0o555);
        let options = LocalCopyOptions::default().permissions(true);
        trees.copy(
            &["a/f", "a/sub", "a/two"],
            LocalCopyExecution::Apply,
            options,
        );
        assert_eq!(mode(&trees.path("dst/a")), 0o555, "exists: {exists}");
        for name in ["f", "sub/k", "two/k"] {
            assert!(trees.path("dst/a").join(name).exists(), "{name}, {exists}");
        }
        trees.chmod("src/a", 0o755);
        trees.chmod("dst/a", 0o755);
    }
}

/// WHY: a dry run changes nothing, and what a symlink in the place of the parent
/// leads to is not part of the destination. The real run would give `dst/a` the
/// mode of `src/a`. Mode 500 lets every system look into the directory, which the
/// dry run needs.
#[test]
fn nothing_else_is_opened() {
    let trees = Trees::new();
    fs::create_dir(trees.path("dst/a")).expect("dst/a");
    trees.chmod("dst/a", 0o500);
    let options = LocalCopyOptions::default();
    trees.copy(
        &["a/sub"],
        LocalCopyExecution::DryRun,
        options.clone().permissions(true),
    );
    assert_eq!(mode(&trees.path("dst/a")), 0o500);

    fs::remove_dir(trees.path("dst/a")).expect("remove");
    fs::create_dir(trees.path("outside")).expect("outside");
    trees.chmod("outside", 0o500);
    symlink(trees.path("outside"), trees.path("dst/a")).expect("symlink");
    trees.copy(&["a/sub"], LocalCopyExecution::Apply, options);
    assert_eq!(mode(&trees.path("outside")), 0o500);
    assert!(trees.path("dst/a/sub/k").exists());
}
