//! `open_dir_beneath`, `create_dir_beneath` and `make_path_beneath` are how a
//! daemon serving an unchrooted module enters and makes the client's
//! destination beneath the module root, through the root's own descriptor.
//!
//! upstream: util1.c:1430-1446 change_dir() - `secure_relative_dirfd()` then
//! `fchdir()`: an in-tree relative symlink is followed and one that leaves the
//! module is refused with `ELOOP`, whoever owns it. A plain `do_mkdir()`
//! (main.c:817) follows such a link; `create_dir_beneath` refuses it first,
//! the deliberate deviation that keeps the directory from being made outside
//! the module.
//!
//! The anchor is a descriptor, never the process cwd, so no cell changes the
//! working directory.
#![cfg(unix)]

use std::fs;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::symlink;
use std::path::Path;

use fast_io::{create_dir_beneath, make_path_beneath, open_dir_beneath};

/// A module holding `inner/`, `rel -> inner` and `esc -> <outside>`, and the
/// module root's descriptor.
fn module() -> (tempfile::TempDir, tempfile::TempDir, OwnedFd) {
    let module = tempfile::tempdir().expect("module");
    let outside = tempfile::tempdir().expect("outside");
    fs::create_dir(module.path().join("inner")).expect("mkdir inner");
    symlink("inner", module.path().join("rel")).expect("relative link");
    symlink(outside.path(), module.path().join("esc")).expect("escaping link");
    let root = fs::File::open(module.path()).expect("open the module root");
    (module, outside, root.into())
}

/// Whether `fd` and `path` name the same directory. Both sides go through
/// std's `MetadataExt`, which widens each platform's `dev_t` and `ino_t` to
/// `u64` itself (`dev_t` is `i32` on Apple targets, `u64` on Linux).
fn same_directory(fd: &OwnedFd, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let opened = fs::File::from(fd.try_clone().expect("dup the descriptor"))
        .metadata()
        .expect("fstat");
    let named = fs::metadata(path).expect("stat");
    opened.ino() == named.ino() && opened.dev() == named.dev()
}

#[test]
fn opens_the_root_itself_and_follows_an_in_tree_link() {
    let (module, _outside, root) = module();

    let opened = open_dir_beneath(root.as_fd(), Path::new(".")).expect("open the root");
    assert!(same_directory(&opened, module.path()));

    let inner = open_dir_beneath(root.as_fd(), Path::new("./rel/")).expect("follow rel");
    assert!(same_directory(&inner, &module.path().join("inner")));
}

#[test]
fn refuses_a_link_that_leaves_the_tree_with_eloop() {
    let (_module, _outside, root) = module();

    let error =
        open_dir_beneath(root.as_fd(), Path::new("esc")).expect_err("esc leaves the module");
    assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{error}");
}

#[test]
fn refuses_an_absolute_path_and_a_dotdot_component_with_einval() {
    let (module, _outside, root) = module();

    for path in [
        module.path().join("inner"),
        Path::new("inner/..").to_path_buf(),
    ] {
        let error = open_dir_beneath(root.as_fd(), &path).expect_err("not a plain relative path");
        assert_eq!(
            error.raw_os_error(),
            Some(libc::EINVAL),
            "{}: {error}",
            path.display()
        );
    }
}

/// The anchor decides where a name resolves, not the process cwd: the same
/// relative name opens beneath whichever root it is given.
#[test]
fn resolves_beneath_the_anchor_and_not_the_working_directory() {
    let (module, _outside, root) = module();
    let elsewhere = tempfile::tempdir().expect("another tree");
    fs::create_dir(elsewhere.path().join("inner")).expect("mkdir inner elsewhere");
    let other: OwnedFd = fs::File::open(elsewhere.path()).expect("open").into();

    let here = open_dir_beneath(root.as_fd(), Path::new("inner")).expect("inner here");
    let there = open_dir_beneath(other.as_fd(), Path::new("inner")).expect("inner there");
    assert!(same_directory(&here, &module.path().join("inner")));
    assert!(same_directory(&there, &elsewhere.path().join("inner")));
}

#[test]
fn makes_a_directory_through_an_in_tree_link() {
    let (module, _outside, root) = module();

    create_dir_beneath(root.as_fd(), Path::new("rel/new"), 0o777).expect("mkdir through rel");
    assert!(module.path().join("inner/new").is_dir());
}

#[test]
fn refuses_a_parent_that_leaves_the_tree_before_making_anything() {
    let (_module, outside, root) = module();

    let error = create_dir_beneath(root.as_fd(), Path::new("esc/new"), 0o777)
        .expect_err("esc leaves the module");
    assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{error}");
    assert_eq!(fs::read_dir(outside.path()).expect("list").count(), 0);
}

/// One `do_mkdir()`: a missing parent is `mkdir()`'s own `ENOENT`, and an
/// existing name its `EEXIST` - nothing is made above it.
#[test]
fn keeps_mkdir_errors_for_a_missing_parent_and_an_existing_name() {
    let (module, _outside, root) = module();

    let missing = create_dir_beneath(root.as_fd(), Path::new("absent/new"), 0o777)
        .expect_err("the parent is missing");
    assert_eq!(missing.raw_os_error(), Some(libc::ENOENT), "{missing}");
    assert!(!module.path().join("absent").exists());

    let existing = create_dir_beneath(root.as_fd(), Path::new("inner"), 0o777)
        .expect_err("inner exists already");
    assert_eq!(existing.raw_os_error(), Some(libc::EEXIST), "{existing}");
}

/// `make_path()`: every missing level is made beneath the anchor through an
/// in-tree link, and an escaping level is `ELOOP` with nothing made outside.
#[test]
fn makes_a_whole_path_and_refuses_an_escaping_level() {
    let (module, outside, root) = module();

    make_path_beneath(root.as_fd(), Path::new("rel/a/b"), 0o777).expect("make rel/a/b");
    assert!(module.path().join("inner/a/b").is_dir());

    let error = make_path_beneath(root.as_fd(), Path::new("esc/a/b"), 0o777)
        .expect_err("esc leaves the module");
    assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{error}");
    assert_eq!(fs::read_dir(outside.path()).expect("list").count(), 0);
}
