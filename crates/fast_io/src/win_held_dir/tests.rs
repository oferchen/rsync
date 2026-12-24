use super::*;
use std::fs;
use std::os::windows::fs::symlink_dir;

use crate::confinement::{LocalInsecureLinks, install_local_session};
use crate::win_at::New;
use windows_sys::Win32::Storage::FileSystem::DELETE;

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
    let (directory, name) = parent(Path::new(relative), Leaf::named)?;
    win_at::create(&directory, &name, New::File).map(drop)
}

fn open_dir(relative: &str) {
    directory(Path::new(relative), Leaf::named).expect(relative);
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
    open_dir("");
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
        directory(&relative, Leaf::named).expect("open");
        assert_eq!(held(), expected, "{}", relative.display());
    }
}

/// Windows refuses to rename a directory above a held one. The lookup of its
/// parent must make it possible again, however the held one was spelled.
#[test]
fn looking_up_the_parent_frees_the_directory() {
    let (_temp, root) = entered();
    symlink_dir("a", root.join("in")).expect("link");
    for held in [r"a\b", r"A\B", r"in\b"] {
        open_dir(held);
        fs::rename(root.join("a"), root.join("c")).expect_err("held below");
        parent(Path::new("a"), Leaf::named).expect("look up");
        release_linked();
        fs::rename(root.join("a"), root.join("c")).expect(held);
        fs::rename(root.join("c"), root.join("a")).expect("back");
    }
}

/// A link on the way to the parent can lead below the entry itself.
#[test]
fn a_directory_held_through_a_link_below_the_entry_is_freed() {
    let (_temp, root) = entered();
    symlink_dir(r"a\b", root.join("in")).expect("link");
    symlink_dir(r"..\..", root.join("a").join("b").join("top")).expect("link");
    let (found, name) = parent(Path::new(r"in\top\a"), Leaf::named).expect("look up");
    let entry = win_at::open(&found, &name, FILE_READ_ATTRIBUTES | DELETE).expect("a");
    let new_name = Leaf::named(OsStr::new("c")).expect("c");
    win_at::rename(&entry, &found, &new_name).expect_err("held below");
    release_linked();
    win_at::rename(&entry, &found, &new_name).expect("released");
    assert!(root.join("c").join("b").exists());
}

/// After `\\?\` and in the target of a link a name is used as it is written.
#[test]
fn a_stored_name_reaches_its_own_directory() {
    let (_temp, root) = entered();
    let verbatim = fs::canonicalize(&root).expect("verbatim path");
    for name in ["g", "g."] {
        fs::create_dir(verbatim.join(name)).expect(name);
    }
    symlink_dir("g.", root.join("link")).expect("link");
    let create = |path: PathBuf| {
        let (directory, name) = entry(&path, Outside::Refused)
            .expect("look up")
            .expect("below the destination");
        win_at::create(&directory, &name, New::File).expect("create");
    };
    create(root.join("g.").join("one"));
    create(verbatim.join("g.").join("two"));
    create(root.join("link").join("three"));
    let count = |name| fs::read_dir(verbatim.join(name)).expect("list").count();
    assert!(verbatim.join("g").join("one").exists());
    assert_eq!((count("g"), count("g.")), (1, 2));
}

/// A mounted folder is entered by the name of its volume.
#[test]
fn a_mounted_folder_is_entered() {
    use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_WRITE;
    let (temp, root) = entered();
    let full = std::path::absolute(temp.path()).expect("full path");
    let mut names = full.components();
    let drive = names.next().expect("drive").as_os_str().to_owned();
    names.next();
    let shown = std::process::Command::new("mountvol")
        .arg(format!(r"{}\", drive.to_string_lossy()))
        .arg("/L")
        .output()
        .expect("run mountvol");
    let volume = String::from_utf8_lossy(&shown.stdout).trim().to_owned();
    assert!(volume.starts_with(r"\\?\Volume{"), "{shown:?}");
    fs::create_dir(root.join("mnt")).expect("mnt");
    let above = open_place(&root).expect("root");
    let name = Leaf::named(OsStr::new("mnt")).expect("mnt");
    let folder = win_at::open(&above, &name, FILE_GENERIC_WRITE).expect("open");
    crate::win_symlink::make_junction(&folder, Path::new(&volume)).expect("mount");
    let target = target_of(&folder).expect("target");
    assert!(matches!(target, LinkTarget::Volume(_)), "{target:?}");
    let inside = Path::new("mnt").join(names.as_path()).join("made");
    create_in(inside.to_str().expect("text")).expect("create on the volume");
    assert!(temp.path().join("made").exists());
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
