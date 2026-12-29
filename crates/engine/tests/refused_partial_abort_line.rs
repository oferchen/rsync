//! The abort sweep prints the failed rename of a refused partial dir once, and
//! only when that rename was reached.
//!
//! The line goes to stderr of the process, so the sweep runs in a child: this
//! test binary, started again.
//!
//! upstream: cleanup.c:187-202 - `finish_transfer()` runs only after
//! `handle_partial_dir(PDIR_CREATE)` made the dir; rsync.c:1000-1006 prints the
//! failed rename and unlinks the temp.

use std::path::Path;
use std::process::Command;
use std::{env, fs};

use engine::CleanupManager;

const ROOT: &str = "OC_RSYNC_TEST_ABORT_SWEEP_ROOT";
const LINE: &str = "rename \".f.TMP\" -> \"../out/f\": Invalid argument (22)";

/// Runs the sweep over `root/.f.TMP` in a child and returns its stderr.
fn sweep(root: &Path) -> String {
    let child = Command::new(env::current_exe().expect("test binary"))
        .args(["--exact", "sweep_child_entry", "--nocapture"])
        .env(ROOT, root)
        .output()
        .expect("start the child");
    assert!(child.status.success(), "{child:?}");
    String::from_utf8(child.stderr).expect("UTF-8")
}

/// The child's side of [`sweep`]; does nothing in an ordinary run.
#[test]
fn sweep_child_entry() {
    let Some(root) = env::var_os(ROOT) else {
        return;
    };
    let root = Path::new(&root);
    let manager = CleanupManager::global();
    manager.register_refused_partial(
        root.join(".f.TMP"),
        root.join("up").join("out").join("f"),
        Some(LINE.to_owned()),
    );
    manager.finalize_partials();
}

#[test]
fn a_refused_partial_is_reported_once_and_replaces_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let staged = temp.path().join(".f.TMP");
    let unrelated = temp.path().join("up").join("out").join("f");
    fs::create_dir_all(unrelated.parent().expect("parent")).expect("mkdir");
    fs::write(&unrelated, b"unrelated").expect("write");
    fs::write(&staged, b"partial").expect("write");

    let stderr = sweep(temp.path());

    assert_eq!(stderr.matches(LINE).count(), 1, "{stderr}");
    assert_eq!(fs::read(&unrelated).expect("read"), b"unrelated");
    assert!(!staged.exists(), "the temp is unlinked");
}

#[test]
fn no_rename_is_reported_when_the_partial_dir_cannot_be_made() {
    let temp = tempfile::tempdir().expect("tempdir");
    let staged = temp.path().join(".f.TMP");
    let blocker = temp.path().join("up");
    fs::write(&blocker, b"a file").expect("write");
    fs::write(&staged, b"partial").expect("write");

    let stderr = sweep(temp.path());

    assert!(!stderr.contains(LINE), "{stderr}");
    assert_eq!(fs::read(&blocker).expect("read"), b"a file");
    assert!(!staged.exists(), "the temp is unlinked");
}
