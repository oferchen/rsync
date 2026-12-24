use super::*;
use std::fs;
use std::os::windows::fs::symlink_dir;

use crate::confinement::{LocalInsecureLinks, install_local_session};
use crate::win_at::New;

/// The chain is one per process; nextest runs each test in its own.
fn entered() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("root");
    fs::create_dir_all(root.join("a").join("b")).expect("a/b");
    fs::create_dir_all(temp.path().join("outside").join("b")).expect("outside/b");
    enter(&root).expect("enter");
    (temp, root)
}

fn create_in(relative: &str) -> io::Result<()> {
    let (directory, name) = parent(Path::new(relative))?;
    win_at::create(&directory, &name, New::File).map(drop)
}

fn junction(link: &Path, target: &Path) {
    crate::win_symlink::create_directory_symlink_or_junction(target, link).expect("link");
}

/// After the directory was opened, a link in its place changes nothing.
#[test]
fn a_replaced_directory_does_not_lead_outside() {
    let (temp, root) = entered();
    create_in(r"a\one").expect("create");
    fs::rename(root.join("a"), root.join("moved")).expect("move a");
    junction(&root.join("a"), &temp.path().join("outside"));
    create_in(r"a\two").expect("create");
    assert!(root.join("moved").join("two").exists());
    assert_eq!(
        fs::read_dir(temp.path().join("outside"))
            .expect("list")
            .count(),
        1
    );
    release();
    let error = create_in(r"a\three").expect_err("the link is seen now");
    assert!(crate::is_symlink_refusal(&error), "{error}");
}

/// upstream: syscall.c:3103-3177 - in-tree relative links only.
#[test]
fn links_are_judged_as_before() {
    let (temp, root) = entered();
    symlink_dir("a", root.join("in")).expect("link");
    symlink_dir(r"..\outside", root.join("up")).expect("link");
    symlink_dir(temp.path().join("outside"), root.join("absolute")).expect("link");
    create_in(r"in\b\f").expect("inside");
    assert!(root.join("a").join("b").join("f").exists());
    for relative in [r"up\f", r"absolute\f", r"..\f", r"in\..\..\f"] {
        let error = create_in(relative).expect_err(relative);
        assert!(crate::is_symlink_refusal(&error), "{relative}: {error}");
    }
    create_in(r"in\..\g").expect("back to the root");
    assert!(root.join("g").exists());
}

/// Only the chain to the current directory is held, 64 deep at most.
#[test]
fn the_chain_holds_the_current_directory_only() {
    let (_temp, root) = entered();
    let held = || chain().as_ref().map_or(0, |chain| chain.held.len());
    let deep = |depth: usize| (0..depth).map(|_| "x").collect::<PathBuf>();
    fs::create_dir_all(root.join(deep(65))).expect("deep");
    for (relative, expected) in [
        (PathBuf::from(r"a\b"), 2),
        (PathBuf::from("a"), 1),
        (deep(63), 63),
        (deep(64), 64),
        (deep(65), 0),
        (PathBuf::from("."), 0),
    ] {
        directory(&relative).expect("open");
        assert_eq!(held(), expected, "{}", relative.display());
    }
}

/// Windows refuses to rename a directory above a held one; the release must
/// make it possible again.
#[test]
fn a_released_directory_can_be_renamed() {
    let (_temp, root) = entered();
    directory(Path::new(r"a\b")).expect("hold");
    fs::rename(root.join("a"), root.join("c")).expect_err("held below");
    release_below(Path::new("other"));
    fs::rename(root.join("a"), root.join("c")).expect_err("another name");
    release_below(Path::new("a"));
    fs::rename(root.join("a"), root.join("c")).expect("released");
}

/// The parent of a directory that was reached through a link is the parent of
/// the directory, not of the link's name.
#[test]
fn a_link_below_a_link_starts_from_its_real_parent() {
    let (temp, root) = entered();
    fs::create_dir(root.join("c")).expect("c");
    fs::create_dir(root.join("a").join("c")).expect("a/c");
    symlink_dir(r"a\b", root.join("in")).expect("link");
    let deep = root.join("a").join("b");
    symlink_dir(r"..\c", deep.join("l")).expect("link");
    symlink_dir(r"..\..\c", deep.join("m")).expect("link");
    symlink_dir(r"..\..\..\outside", deep.join("n")).expect("link");
    create_in(r"in\l\one").expect("one level up");
    create_in(r"in\m\two").expect("up to the destination");
    create_in(r"in\m\three").expect("the held result");
    let error = create_in(r"in\n\four").expect_err("above the destination");
    assert!(crate::is_symlink_refusal(&error), "{error}");
    let list = |path: PathBuf| {
        let mut names: Vec<_> = fs::read_dir(path)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        names
    };
    assert_eq!(list(root.join("a").join("c")), ["one"]);
    assert_eq!(list(root.join("c")), ["three", "two"]);
    assert_eq!(list(temp.path().join("outside")), ["b"]);
}

/// With `--insecure-links` paths are used as they are, and nobody is kept from
/// renaming a directory above the destination.
#[test]
fn the_opt_out_holds_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("above").join("root");
    fs::create_dir_all(&root).expect("root");
    enter(&root).expect("enter");
    fs::rename(temp.path().join("above"), temp.path().join("x")).expect_err("the root is held");
    install_local_session(LocalInsecureLinks::from_local_flag(true), None);
    enter(&root).expect("enter");
    fs::rename(temp.path().join("above"), temp.path().join("x")).expect("nothing is held");
}
