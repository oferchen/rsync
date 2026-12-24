use super::*;
use std::fs;
use std::io::Write;

use crate::win_held_dir::open_place;

fn leaf(name: &str) -> Leaf {
    Leaf::new(OsStr::new(name), false).expect(name)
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

/// A name must reach the same entry as the path with that name does.
#[test]
fn a_name_is_what_a_path_makes_of_it() {
    let (temp, held) = fixture();
    for name in [
        "a",
        "b.",
        "c ",
        "d. .",
        "e.txt",
        " f",
        "nulls",
        "com",
        "contents.txt",
    ] {
        fs::write(temp.path().join("d").join(name), name).expect(name);
        let length = metadata(&held, &leaf(name)).expect(name).len();
        assert_eq!(length, name.len() as u64, "{name:?}");
    }
    let exact = Leaf::new(OsStr::new("g."), true).expect("exact");
    create(&held, &exact, New::File).expect("create");
    assert!(names(&held).expect("list").contains(&OsString::from("g.")));
    for name in ["NUL", "...", ". "] {
        let error = Leaf::new(OsStr::new(name), false).expect_err(name);
        assert_eq!(
            error.raw_os_error(),
            Some(ERROR_INVALID_NAME.cast_signed()),
            "{name:?}"
        );
    }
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
