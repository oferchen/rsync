use super::*;
use std::cell::Cell;
use std::fs;
use std::io::Write;
use std::path::Path;

use crate::win_held_dir::open_place;

thread_local! {
    static BEFORE_LISTING: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

/// Runs what a test placed between the two link checks of [`names`].
pub(super) fn before_listing() {
    if let Some(change) = BEFORE_LISTING.take() {
        change();
    }
}

fn leaf(name: &str) -> Leaf {
    Leaf::new(OsStr::new(name)).expect(name)
}

/// `d` with the file `f`, and `other` beside it.
fn fixture() -> (tempfile::TempDir, File) {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::create_dir(temp.path().join("d")).expect("d");
    fs::create_dir(temp.path().join("other")).expect("other");
    fs::write(temp.path().join("d").join("f"), b"old").expect("f");
    let held = open_place(&temp.path().join("d")).expect("hold d");
    (temp, held)
}

/// The held directory was moved and another one took its name: each call must
/// change the directory that was opened, not the one that has the name now.
#[test]
fn every_call_works_in_the_directory_that_was_opened() {
    let (temp, held) = fixture();
    let (named, moved) = (temp.path().join("d"), temp.path().join("moved"));
    fs::rename(&named, &moved).expect("move the held directory");
    fs::create_dir(&named).expect("another directory of that name");
    fs::write(named.join("f"), b"not ours").expect("its file");

    let mut new = create(&held, &leaf("new"), New::File).expect("create");
    new.write_all(b"new").expect("write");
    hard_link(&new, &held, &leaf("second")).expect("link");
    rename(&new, &held, &leaf("f")).expect("replace");
    drop(new);
    create(&held, &leaf("sub"), New::Directory).expect("mkdir");
    assert_eq!(metadata(&held, &leaf("f")).expect("stat").len(), 3);
    let mut found = names(&held).expect("list");
    found.sort();
    assert_eq!(found, ["f", "second", "sub"]);
    remove(&held, &leaf("second"), Kind::NotDirectory).expect("unlink");
    remove(&held, &leaf("sub"), Kind::Directory).expect("rmdir");

    assert_eq!(fs::read(moved.join("f")).expect("read"), b"new");
    assert_eq!(fs::read_dir(&moved).expect("list").count(), 1);
    assert_eq!(fs::read(named.join("f")).expect("read"), b"not ours");
    assert_eq!(fs::read_dir(&named).expect("list").count(), 1);
}

/// `unlinkat()` leaves a directory alone and `rmdir` leaves a file alone.
#[test]
fn remove_checks_the_kind() {
    let (temp, held) = fixture();
    create(&held, &leaf("sub"), New::Directory).expect("mkdir");
    assert!(remove(&held, &leaf("sub"), Kind::NotDirectory).is_err());
    assert!(remove(&held, &leaf("f"), Kind::Directory).is_err());
    fs::write(temp.path().join("d").join("sub").join("x"), b"x").expect("x");
    let error = remove(&held, &leaf("sub"), Kind::Directory).expect_err("not empty");
    assert_eq!(error.kind(), io::ErrorKind::DirectoryNotEmpty);
    assert_eq!(names(&held).expect("list").len(), 2);
}

/// A listing longer than one buffer is complete.
#[test]
fn names_lists_a_large_directory() {
    let (temp, held) = fixture();
    let long = "n".repeat(150);
    for i in 0..600 {
        fs::write(temp.path().join("d").join(format!("{long}{i}")), b"").expect("file");
    }
    assert_eq!(names(&held).expect("list").len(), 601);
}

/// Only these may be read in another way; the others keep the plain path.
#[test]
fn the_names_a_path_changes_are_recognised() {
    for name in [
        "a.", "a ", "a. .", "...", "nul", "NUL.txt", "con .x", "Com1", "lpt9.a", "CONIN$",
    ] {
        assert!(path_changes(OsStr::new(name)), "{name:?}");
    }
    for name in [
        "a",
        " f",
        "e.txt",
        "nulls",
        "com",
        "company",
        "COM12",
        "contents.txt",
    ] {
        assert!(!path_changes(OsStr::new(name)), "{name:?}");
    }
    for name in ["", r"d\x", "d/x", "d:x", "d::$DATA"] {
        let error = Leaf::new(OsStr::new(name)).expect_err(name);
        assert_eq!(error.raw_os_error(), Some(ERROR_INVALID_NAME.cast_signed()));
    }
}

/// A listed name means that entry and not the neighbour a path would make of
/// it, or `--delete` would remove a file that is in the source.
#[test]
fn a_listed_name_is_not_its_neighbour() {
    let (temp, held) = fixture();
    let directory = fs::canonicalize(temp.path().join("d")).expect("verbatim path");
    for (odd, plain) in [("g.", "g"), ("h ", "h"), ("i. .", "i"), ("NUL.txt", "NUL")] {
        for name in [odd, plain] {
            fs::write(directory.join(name), name).expect(name);
        }
        let listed = names(&held).expect("list");
        let listed = listed.iter().find(|name| *name == odd).expect(odd);
        remove(&held, &Leaf::new(listed).expect(odd), Kind::NotDirectory).expect(odd);
        assert_eq!(fs::read_to_string(directory.join(plain)).expect(odd), plain);
        assert!(!names(&held).expect("list").iter().any(|name| name == odd));
        remove(&held, &leaf(plain), Kind::NotDirectory).expect(plain);
    }
}

/// The directory becomes a link after the first check: the listing is then
/// empty, which must not be taken for an empty directory.
#[test]
fn a_directory_that_becomes_a_link_while_it_is_listed_is_refused() {
    let (temp, _) = fixture();
    let other = temp.path().join("other");
    fs::create_dir(temp.path().join("empty")).expect("empty");
    let above = open_place(temp.path()).expect("parent");
    let held = open_place(&temp.path().join("empty")).expect("hold");
    assert!(names(&held).expect("list").is_empty());
    let writable = open(&above, &leaf("empty"), FILE_GENERIC_WRITE).expect("open for writing");
    BEFORE_LISTING.set(Some(Box::new(move || {
        crate::win_symlink::make_junction(&writable, &other).expect("junction in place");
    })));
    let error = names(&held).expect_err("a link by now");
    assert!(crate::is_symlink_refusal(&error), "{error}");
}

/// Everything below goes, a link inside only as a link, and a deep tree does
/// not exhaust the stack.
#[test]
fn a_tree_is_removed_without_entering_a_link() {
    use std::os::windows::fs::symlink_dir;
    let (temp, held) = fixture();
    let directory = fs::canonicalize(temp.path().join("d")).expect("verbatim path");
    fs::write(temp.path().join("other").join("kept"), b"k").expect("kept");
    let deep: std::path::PathBuf = std::iter::repeat_n("x", 2000).collect();
    fs::create_dir_all(directory.join("t").join(deep)).expect("deep");
    fs::create_dir_all(directory.join("t").join("s.").join("b")).expect("s.");
    fs::write(directory.join("t").join("s.").join("f."), b"f").expect("f.");
    symlink_dir(r"..\..\other", directory.join("t").join("l")).expect("link");
    symlink_dir(r"..\other", directory.join("l")).expect("link");
    remove_tree(&held, leaf("t")).expect("tree");
    remove_tree(&held, leaf("l")).expect("link");
    assert_eq!(names(&held).expect("list"), ["f"]);
    assert!(temp.path().join("other").join("kept").exists());
}

/// Another program removes a file of the tree meanwhile, and a directory in it
/// is read-only: `std::fs::remove_dir_all` removes the rest as well.
#[test]
fn a_tree_with_a_vanished_file_and_a_read_only_directory_is_removed() {
    let (temp, held) = fixture();
    let tree = temp.path().join("d").join("t");
    fs::create_dir_all(tree.join("z")).expect("z");
    for file in ["a", "b", r"z\c"] {
        fs::write(tree.join(file), b"x").expect(file);
    }
    for path in [tree.join("z"), tree.join("b")] {
        let mut permissions = fs::metadata(&path).expect("stat").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).expect("read-only");
    }
    // `z` is entered first, after `t` was listed.
    BEFORE_LISTING.set(Some(Box::new(move || {
        BEFORE_LISTING.set(Some(Box::new(move || {
            fs::remove_file(tree.join("a")).expect("a goes");
        })));
    })));
    remove_tree(&held, leaf("t")).expect("tree");
    assert_eq!(names(&held).expect("list"), ["f"]);
    let error = remove_tree(&held, leaf("t")).expect_err("no such tree");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

/// A file that another program holds open is refused at the first try, and the
/// directory stays.
#[test]
fn a_file_that_nobody_may_remove_ends_the_removal() {
    use std::os::windows::fs::OpenOptionsExt;
    let (temp, held) = fixture();
    let tree = temp.path().join("d").join("t");
    fs::create_dir(&tree).expect("t");
    let used = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .share_mode(0)
        .open(tree.join("used"))
        .expect("used");
    let error = remove_tree(&held, leaf("t")).expect_err("in use");
    assert_eq!(
        error.raw_os_error(),
        Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION.cast_signed())
    );
    assert!(tree.join("used").exists());
    drop(used);
    remove_tree(&held, leaf("t")).expect("free");
}

/// The form for shares and older file systems.
#[test]
fn the_older_form_removes_too() {
    let (_temp, held) = fixture();
    let entry = open(&held, &leaf("f"), DELETE).expect("open");
    remove_open_older(&entry).expect("remove");
    drop(entry);
    assert!(names(&held).expect("list").is_empty());
}

/// A directory can tell `Foo` from `foo`.
#[test]
fn a_case_sensitive_directory_keeps_the_other_name() {
    let (temp, _) = fixture();
    let directory = temp.path().join("case");
    fs::create_dir(&directory).expect("case");
    let set = std::process::Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&directory)
        .arg("enable")
        .output()
        .expect("run fsutil");
    assert!(set.status.success(), "{set:?}");
    let held = open_place(&directory).expect("hold");
    for name in ["Foo", "foo"] {
        create(&held, &leaf(name), New::File).expect(name);
    }
    remove(&held, &leaf("foo"), Kind::NotDirectory).expect("foo");
    assert_eq!(names(&held).expect("list"), ["Foo"]);
}

/// An existing name is not opened, and a removed directory is "not found".
#[test]
fn create_reports_a_taken_name_and_a_removed_directory() {
    let (temp, held) = fixture();
    let error = create(&held, &leaf("f"), New::File).expect_err("taken");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    fs::remove_dir_all(temp.path().join("d")).expect("remove d");
    let error = create(&held, &leaf("f"), New::File).expect_err("removed");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

/// The held directory was turned into a junction in place: nothing may happen
/// where it leads to, and the caller must see a refused link.
#[test]
fn a_directory_that_became_a_link_refuses_every_call() {
    let (temp, _) = fixture();
    let other = temp.path().join("other");
    fs::write(other.join("f"), b"outside").expect("f");
    fs::create_dir(other.join("sub")).expect("sub");
    let tmp = temp.path().join("tmp");
    let path = temp.path().join("held");
    fs::create_dir(&path).expect("held");
    let held = open_place(&path).expect("hold");
    let outside = open_place(temp.path()).expect("parent");
    let entry = create(&outside, &leaf("tmp"), New::File).expect("tmp");
    let writable = open(&outside, &leaf("held"), FILE_GENERIC_WRITE).expect("open for writing");
    crate::win_symlink::make_junction(&writable, &other).expect("junction in place");
    assert_eq!(
        fs::read(path.join("f")).expect("the junction works"),
        b"outside"
    );

    let refusals = [
        ("create", create(&held, &leaf("new"), New::File).map(drop)),
        (
            "mkdir",
            create(&held, &leaf("new"), New::Directory).map(drop),
        ),
        (
            "open",
            open(&held, &leaf("f"), FILE_GENERIC_WRITE).map(drop),
        ),
        ("stat", metadata(&held, &leaf("f")).map(drop)),
        ("rename", rename(&entry, &held, &leaf("f"))),
        ("link", hard_link(&entry, &held, &leaf("new"))),
        ("unlink", remove(&held, &leaf("f"), Kind::NotDirectory)),
        ("rmdir", remove(&held, &leaf("sub"), Kind::Directory)),
        ("list", names(&held).map(drop)),
    ];
    for (call, result) in refusals {
        let error = result.expect_err(call);
        assert!(crate::is_symlink_refusal(&error), "{call}: {error}");
    }
    assert_eq!(fs::read(other.join("f")).expect("read"), b"outside");
    assert_eq!(fs::read_dir(&other).expect("list").count(), 2);
    assert!(tmp.exists());
}

/// A link made through a handle must hold the same data as one that Windows
/// makes by path, or other programs read it in another way.
#[test]
fn a_symlink_has_the_data_that_windows_gives_it() {
    use crate::reparse_point::{open as open_link, read_data};
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let (temp, held) = fixture();
    let directory = temp.path().join("d");
    let targets = [
        r"f",
        r"..\other",
        "a/b",
        r"\rooted",
        r"C:\none\x",
        r"\\server\share\x",
        r"\\?\C:\none",
        r".\f",
        "f.",
    ];
    for (i, target) in targets.into_iter().enumerate() {
        type ByPath = fn(&str, &Path) -> io::Result<()>;
        let file: ByPath = |target, link| symlink_file(target, link);
        let folder: ByPath = |target, link| symlink_dir(target, link);
        for (what, by_path) in [(New::File, file), (New::Directory, folder)] {
            let (one, two) = (format!("path{i}{what:?}"), format!("handle{i}{what:?}"));
            by_path(target, &directory.join(&one)).expect(target);
            let entry = create(&held, &leaf(&two), what).expect(target);
            platform::symlink_privilege::with_symlink_privilege(|| {
                crate::win_symlink::make_symlink(&entry, Path::new(target))
            })
            .expect(target);
            drop(entry);
            let data = |name| read_data(&open_link(&directory.join(name)).expect("open"));
            assert_eq!(
                data(&two).expect("data"),
                data(&one).expect("data"),
                "{target} {what:?}"
            );
        }
    }
}

/// A read-only file is removed and a read-only directory is not, as by `std`.
#[test]
fn a_read_only_entry_is_removed_as_by_path() {
    let (temp, held) = fixture();
    let directory = temp.path().join("d");
    fs::write(directory.join("one"), b"old").expect("one");
    fs::write(directory.join("two"), b"old").expect("two");
    for name in ["sub", "sub2"] {
        fs::create_dir(directory.join(name)).expect(name);
    }
    for name in ["one", "two", "sub", "sub2"] {
        make_read_only(&directory.join(name));
    }
    fs::remove_file(directory.join("one")).expect("std removes a read-only file");
    remove(&held, &leaf("two"), Kind::NotDirectory).expect("so do we");
    assert_eq!(
        remove(&held, &leaf("sub"), Kind::Directory).is_ok(),
        fs::remove_dir(directory.join("sub2")).is_ok(),
        "rmdir"
    );
}

/// The attribute protects the content of a file, not its name: an update
/// replaces a read-only file, as `rename()` does under Unix and Cygwin. So does
/// the older form of the call, and a target that stays keeps the attribute.
#[test]
fn a_read_only_file_is_replaced_by_a_rename() {
    let (temp, held) = fixture();
    let directory = temp.path().join("d");
    let new_file = |name: &str| {
        let new = create(&held, &leaf(name), New::File).expect(name);
        (&new).write_all(b"new").expect("write");
        new
    };
    for name in ["newer", "older", "in use"] {
        fs::write(directory.join(name), b"old").expect(name);
        make_read_only(&directory.join(name));
    }
    rename(&new_file("t1"), &held, &leaf("newer")).expect("the newer form");
    let status = rename_older(&new_file("t2"), &held, &leaf("older")).expect("the older form");
    assert!(status >= 0, "{status:#x}");
    for name in ["newer", "older"] {
        let path = directory.join(name);
        assert_eq!(fs::read(&path).expect(name), b"new", "{name}");
        let read_only = fs::metadata(&path).expect(name).permissions().readonly();
        assert!(!read_only, "{name}: the attribute of the old file");
    }

    let path = directory.join("in use");
    let in_use = File::open(&path).expect("open");
    let status = rename_older(&new_file("t3"), &held, &leaf("in use")).expect("a status");
    assert!(status < 0, "an open file is not replaced by the older form");
    drop(in_use);
    assert_eq!(fs::read(&path).expect("in use"), b"old");
    assert!(
        fs::metadata(&path)
            .expect("in use")
            .permissions()
            .readonly()
    );
}

fn make_read_only(path: &Path) {
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).expect("read-only");
}

/// Taking away the only attribute works, and the state of the entry and the
/// other attributes stay.
#[test]
fn the_read_only_attribute_changes_alone() {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES;
    let temp = tempfile::tempdir().expect("tempdir");
    let shown = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_ARCHIVE;
    for before in [FILE_ATTRIBUTE_NORMAL, shown] {
        let path = temp.path().join(format!("{before:x}"));
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(before)
            .open(&path)
            .expect("create");
        crate::win_sparse::mark_file_sparse(&made).expect("sparse");
        drop(made);
        let attributes = || {
            let found = std::fs::symlink_metadata(&path).expect("metadata");
            found.file_attributes()
        };
        let entry = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .open(&path)
            .expect("open");
        set_attributes(&entry, FILE_ATTRIBUTE_READONLY).expect("only read-only");
        let start = attributes();
        assert_ne!(start & FILE_ATTRIBUTE_READONLY, 0, "{start:#x}");
        set_attributes(&entry, 0).expect("none");
        let none = attributes();
        assert_eq!(none & SETTABLE, 0, "{none:#x}");
        assert_eq!(
            none & !FILE_ATTRIBUTE_NORMAL,
            start & !SETTABLE,
            "{none:#x}"
        );
        set_attributes(&entry, before | FILE_ATTRIBUTE_READONLY).expect("both");
        let both = attributes();
        let expected = (before & SETTABLE) | FILE_ATTRIBUTE_READONLY;
        assert_eq!(both & SETTABLE, expected, "{both:#x}");
        set_attributes(&entry, 0).expect("writable, for the cleanup");
    }
}

/// Marks `file` as a reparse point that is no link, as Data Deduplication and
/// cloud folders do. No driver knows this tag, so only the stored data can be
/// had, and an open that asks for the content fails.
#[allow(unsafe_code)]
fn store_elsewhere(file: &Path) {
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    const TAG: u32 = 0x1234;
    let mut data = TAG.to_le_bytes().to_vec();
    data.extend(4u32.to_le_bytes());
    data.extend([7; 16]);
    data.extend([0; 4]);
    let entry = fs::File::options().write(true).open(file).expect("open");
    let mut returned = 0;
    // SAFETY: `entry` is open, `data` is one complete REPARSE_GUID_DATA_BUFFER
    // whose length is passed, and the call is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            entry.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            data.len() as u32,
            ptr::null_mut(),
            0,
            &raw mut returned,
            ptr::null_mut(),
        )
    };
    assert_ne!(ok, 0, "{}", io::Error::last_os_error());
}

/// What such a file stores is not its content: a backup or a basis made of it
/// would be wrong, and a write into it would destroy the file.
#[test]
fn stored_data_of_a_reparse_point_is_never_taken_for_the_content() {
    use windows_sys::Win32::Foundation::ERROR_CANT_ACCESS_FILE;
    let (temp, held) = fixture();
    let path = temp.path().join("d").join("f");
    store_elsewhere(&path);
    let found = metadata(&held, &leaf("f")).expect("stat");
    assert!(found.is_file() && !found.is_symlink(), "{found:?}");
    let opened = [
        open_in_place(&held, &leaf("f"), false),
        open_in_place(&held, &leaf("f"), true),
        crate::destination_at::open_read(&path),
    ];
    for result in opened {
        let error = result.expect_err("no driver gives the content");
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_CANT_ACCESS_FILE.cast_signed())
        );
    }
}

/// The second open finds the file by its name, which can lead to another file
/// by then.
#[test]
fn the_content_must_come_from_the_file_that_was_opened() {
    let (temp, held) = fixture();
    store_elsewhere(&temp.path().join("d").join("f"));
    fs::write(temp.path().join("other").join("f"), b"outside").expect("outside");
    let file = || open(&held, &leaf("f"), FILE_GENERIC_READ).expect("f");
    content(file(), || Ok(file())).expect("the same file");
    let outside = || fs::File::open(temp.path().join("other").join("f"));
    let error = content(file(), outside).expect_err("another file");
    assert!(crate::is_symlink_refusal(&error), "{error}");
}

/// The mount would be gone, and the next file would land on the volume that
/// holds the folder. A junction is a link and may go.
///
/// upstream: a mount point is a directory there, and `rmdir(2)` fails with
/// `EBUSY`.
#[test]
fn a_mounted_folder_is_not_removed() {
    use crate::test_mounts::mount_by_hand;
    const VOLUME: &str = r"\\?\Volume{1c428ef6-0000-0000-0000-010000000000}\";
    let (temp, held) = fixture();
    let directory = temp.path().join("d");
    let folder = format!("{VOLUME}folder");
    fs::create_dir(directory.join("t")).expect("t");
    for (name, volume) in [("root", VOLUME), ("folder", folder.as_str())] {
        for path in [directory.join(name), directory.join("t").join(name)] {
            fs::create_dir(&path).expect(name);
            mount_by_hand(&path, volume).expect(name);
        }
        for result in [
            remove(&held, &leaf(name), Kind::NotDirectory),
            remove(&held, &leaf(name), Kind::Directory),
            remove_tree(&held, leaf(name)),
            remove_tree(&held, leaf("t")),
        ] {
            let error = result.expect_err(name);
            assert_eq!(error.raw_os_error(), Some(ERROR_BUSY.cast_signed()));
        }
        for path in [directory.join(name), directory.join("t").join(name)] {
            let found = fs::symlink_metadata(&path).expect(name);
            assert!(found.is_symlink(), "{path:?} is still mounted");
        }
    }
    let junction = create(&held, &leaf("j"), New::Directory).expect("j");
    crate::win_symlink::make_junction(&junction, &temp.path().join("other")).expect("junction");
    drop(junction);
    remove(&held, &leaf("j"), Kind::Directory).expect("a junction is removed");
}
