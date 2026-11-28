//! The build script's workspace-root lookup must not need git.
//!
//! Release tarballs, vendored sources and containers that do not mount the
//! repository's git directory have no `.git`; the branding build script used
//! to ask `git rev-parse --show-toplevel`, fall back to the crate directory
//! and panic on its `Cargo.toml`. Every tree here is built without `.git`.

use std::{
    fs,
    path::{Path, PathBuf},
};

#[path = "../build_support/workspace_root.rs"]
mod workspace_root;

use workspace_root::find_workspace_root;

const WORKSPACE_MANIFEST: &str = "[workspace]\nmembers = [\"crates/*\"]\n";
const MEMBER_MANIFEST: &str = "[package]\nname = \"member\"\nversion = \"0.1.0\"\n";

fn write(root: &Path, relative: &str, text: &str) -> PathBuf {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("manifest has a parent")).expect("create dirs");
    fs::write(&path, text).expect("write manifest");
    path.parent().expect("manifest has a parent").to_path_buf()
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(!dir.path().join(".git").exists());
    dir
}

#[test]
fn a_nested_member_finds_the_workspace_two_levels_up() {
    let dir = tree();
    write(dir.path(), "Cargo.toml", WORKSPACE_MANIFEST);
    let member = write(dir.path(), "crates/member/Cargo.toml", MEMBER_MANIFEST);

    assert_eq!(find_workspace_root(&member).as_deref(), Some(dir.path()));
}

#[test]
fn a_package_that_is_its_own_workspace_root_returns_itself() {
    let dir = tree();
    write(dir.path(), "Cargo.toml", WORKSPACE_MANIFEST);
    let own = write(
        dir.path(),
        "crates/own/Cargo.toml",
        "[package]\nname = \"own\"\nversion = \"0.1.0\"\n\n[workspace]\n",
    );

    assert_eq!(find_workspace_root(&own).as_deref(), Some(own.as_path()));
}

#[test]
fn a_tree_without_a_workspace_table_has_no_root_inside_it() {
    let dir = tree();
    write(dir.path(), "Cargo.toml", MEMBER_MANIFEST);
    let member = write(dir.path(), "crates/member/Cargo.toml", MEMBER_MANIFEST);

    // Anything found lies above the tempdir, outside the tree under test.
    let found = find_workspace_root(&member);
    assert!(
        found
            .as_deref()
            .is_none_or(|root| !root.starts_with(dir.path())),
        "{found:?}"
    );
}

#[test]
fn workspace_text_in_a_comment_or_string_is_not_a_workspace_table() {
    let dir = tree();
    write(dir.path(), "Cargo.toml", WORKSPACE_MANIFEST);
    let decoy = write(
        dir.path(),
        "crates/decoy/Cargo.toml",
        "# [workspace]\n[package]\nname = \"decoy\"\nversion = \"0.1.0\"\ndescription = \"[workspace]\"\n",
    );

    assert_eq!(find_workspace_root(&decoy).as_deref(), Some(dir.path()));
}

#[test]
fn an_unparsable_manifest_on_the_way_up_is_skipped() {
    let dir = tree();
    write(dir.path(), "Cargo.toml", WORKSPACE_MANIFEST);
    write(dir.path(), "crates/Cargo.toml", "[workspace\nnot toml");
    let member = write(dir.path(), "crates/member/Cargo.toml", MEMBER_MANIFEST);

    assert_eq!(find_workspace_root(&member).as_deref(), Some(dir.path()));
}
