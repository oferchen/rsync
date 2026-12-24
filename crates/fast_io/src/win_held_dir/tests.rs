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
    let (directory, name) = parent(Path::new(relative))?;
    win_at::create(&directory, &name, New::File).map(drop)
}

fn open_dir(relative: &str) {
    directory(Path::new(relative)).expect(relative);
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
        directory(&relative).expect("open");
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
        parent(Path::new("a")).expect("look up");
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
    let (found, name) = parent(Path::new(r"in\top\a")).expect("look up");
    let entry = win_at::open(&found, &name, FILE_READ_ATTRIBUTES | DELETE).expect("a");
    let new_name = Leaf::new(OsStr::new("c")).expect("c");
    win_at::rename(&entry, &found, &new_name).expect_err("held below");
    release_linked();
    win_at::rename(&entry, &found, &new_name).expect("released");
    assert!(root.join("c").join("b").exists());
}

/// In a path a name inside is read in another way than the last one, after
/// `\\?\` and in the target of a link it is used as it is written. Each path
/// must reach the entry that Windows reaches with it.
#[test]
fn a_path_reaches_what_windows_reaches_with_it() {
    let (temp, root) = entered();
    let verbatim = fs::canonicalize(&root).expect("verbatim path");
    for name in ["g", "g.", "g ", "g.."] {
        fs::create_dir(verbatim.join(name)).expect(name);
        for file in ["f", "f.", "NUL.txt"] {
            let content = format!("{name}/{file}");
            fs::write(verbatim.join(name).join(file), content).expect(file);
        }
    }
    symlink_dir("g.", root.join("link")).expect("link");
    let names = ["g", "g.", "g ", "g..", "link"];
    for base in [&root, &verbatim, &root.join(".")] {
        for name in names {
            for file in ["f", "f.", "NUL.txt"] {
                let path = base.join(name).join(file);
                let by_path = fs::read_to_string(&path);
                let by_handle = entry(&path, Outside::Refused).and_then(|found| {
                    let (directory, name) = found.expect("below the destination");
                    let access = windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
                    std::io::read_to_string(win_at::open(&directory, &name, access)?)
                });
                let row = path.display();
                match (by_path, by_handle) {
                    (Ok(by_path), Ok(by_handle)) => assert_eq!(by_handle, by_path, "{row}"),
                    (Err(_), Err(_)) => {}
                    (by_path, by_handle) => panic!("{row}: {by_path:?} {by_handle:?}"),
                }
            }
        }
    }
    drop(temp);
}

/// What a listing shows is what [`listed_entry`] names, whatever Windows makes
/// of the listed directory's own name. Removing one entry leaves the others.
///
/// [`listed_entry`]: crate::destination_at::listed_entry
#[test]
fn a_listed_entry_is_the_one_that_was_listed() {
    use crate::destination_at::{Removal, below, listed_entry, remove_entry};
    let (_temp, root) = entered();
    let verbatim = fs::canonicalize(&root).expect("verbatim path");
    let directories = ["s", "s ", "s.", "s..", "s. ", "aux"];
    for name in directories {
        fs::create_dir(verbatim.join(name)).expect(name);
        for file in ["x", "x.", "x ", "con"] {
            let content = format!("{name}/{file}");
            fs::write(verbatim.join(name).join(file), content).expect(file);
        }
    }
    let count = || {
        let count = |name| fs::read_dir(verbatim.join(name)).expect("list").count();
        directories.map(count)
    };
    for name in directories {
        let directory = root.join(name);
        // Windows may read the name as a device, and then nothing is listed.
        let Ok(listing) = fs::read_dir(&directory) else {
            continue;
        };
        for listed in listing {
            let listed = listed.expect("entry").file_name();
            let row = format!("{} {listed:?}", directory.display());
            let path = listed_entry(&directory, &listed).expect(&row);
            assert_eq!(below(&directory, &path), Some(Path::new(&listed)), "{row}");
            let content = fs::read_to_string(&path).expect(&row);
            let before = count();
            remove_entry(&path, Removal::File).expect(&row);
            let after = count();
            let (owner, file) = content.split_once('/').expect("two names");
            assert_eq!(OsStr::new(file), listed, "{row}");
            for (at, name) in directories.into_iter().enumerate() {
                let gone = usize::from(name == owner);
                assert_eq!(after[at] + gone, before[at], "{row}: {name}");
            }
        }
        assert_eq!(fs::read_dir(&directory).expect("list").count(), 0, "{name}");
    }
}

/// A destination in the device form has a `\\?\` form too.
#[test]
fn a_listed_entry_below_a_device_path_is_exact() {
    use crate::destination_at::listed_entry;
    for (directory, expected) in [
        (r"\\.\C:\d", r"\\?\C:\d\g."),
        (r"\\server\share\d", r"\\?\UNC\server\share\d\g."),
        (r"C:\d", r"\\?\C:\d\g."),
        (r"\\?\C:\d.", r"\\?\C:\d.\g."),
    ] {
        let path = listed_entry(Path::new(directory), OsStr::new("g.")).expect(directory);
        assert_eq!(path, Path::new(expected), "{directory}");
    }
}

/// The directory of a file was moved and a link took its name while it was
/// held: the next removal works in the directory that was opened.
#[test]
fn a_swap_between_two_removals_leads_nowhere() {
    use crate::destination_at::{Removal, remove_entry};
    let (temp, root) = entered();
    for directory in [root.join("a"), temp.path().join("outside")] {
        for file in ["one", "two"] {
            fs::write(directory.join(file), b"x").expect(file);
        }
    }
    remove_entry(&root.join("a").join("one"), Removal::File).expect("one");
    fs::rename(root.join("a"), root.join("moved")).expect("move a");
    junction(&root.join("a"), &temp.path().join("outside"));
    remove_entry(&root.join("a").join("two"), Removal::File).expect("two");
    assert!(temp.path().join("outside").join("two").exists());
    assert!(!root.join("moved").join("two").exists());
}

/// The removal of a directory lets go of one below it that it reached through
/// a link; else nobody could rename the directory afterwards.
#[test]
fn removing_a_directory_lets_go_below_it() {
    use crate::destination_at::{Removal, remove_entry};
    let (_temp, root) = entered();
    symlink_dir(r"a\b", root.join("in")).expect("link");
    symlink_dir(r"..\..", root.join("a").join("b").join("top")).expect("link");
    let path = root.join("in").join("top").join("a");
    let error = remove_entry(&path, Removal::Directory).expect_err("not empty");
    assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty);
    fs::rename(root.join("a"), root.join("c")).expect("nothing below is held");
}

/// The present state, not a decision: a folder that holds the name of a volume
/// is entered, whoever made it. Whether a junction that a user forged can be
/// told from a mounted folder is still open.
#[test]
fn a_folder_with_the_name_of_a_volume_is_entered_today() {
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
    let name = Leaf::new(OsStr::new("mnt")).expect("mnt");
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

/// With `--insecure-links` rsync still stays in the directory it entered, so
/// the destination is held and nothing below it. Deeper paths are used as they
/// are.
#[test]
fn the_opt_out_holds_the_destination_only() {
    let (temp, root) = entered();
    install_local_session(LocalInsecureLinks::from_local_flag(true), None);
    crate::confinement::set_entered_destination(&root).expect("enter");
    let direct = root.join("f");
    let deeper = root.join("a").join("b").join("f");
    let elsewhere = temp.path().join("outside").join("f");
    for outside in [Outside::Allowed, Outside::Refused] {
        assert!(entry(&direct, outside).expect("direct").is_some());
        assert!(entry(&deeper, outside).expect("deeper").is_none());
        assert!(entry(&elsewhere, outside).expect("elsewhere").is_none());
    }
    fs::rename(root.join("a"), root.join("c")).expect("nothing below is held");
}
