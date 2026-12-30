use super::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::confinement::set_entered_destination;

/// An entered `root` with the directory `a`, and `outside` beside it. The
/// entered destination is one per process; nextest runs each test in its own.
fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let [root, outside] = ["root", "outside"].map(|name| temp.path().join(name));
    fs::create_dir_all(root.join("a")).expect("a");
    fs::create_dir(&outside).expect("outside");
    fs::write(outside.join("f"), "outside").expect("f");
    set_entered_destination(&root).expect("enter");
    (temp, root, outside)
}

fn link(at: &Path, target: &Path) {
    crate::create_directory_symlink_or_junction(target, at).expect("link");
}

fn list(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .into_string()
                .expect("name")
        })
        .collect();
    names.sort();
    names
}

fn write(path: &Path, content: &str) {
    use std::io::Write;
    create_new(path)
        .expect("create")
        .write_all(content.as_bytes())
        .expect("write");
}

/// The directory of the current entry was moved and a link to `outside` took
/// its name. Every call must work in the directory that was opened.
#[test]
fn no_call_follows_a_link_that_replaced_the_directory() {
    let (_temp, root, outside) = fixture();
    let at = |name: &str| root.join("a").join(name);
    write(&at("one"), "one");
    let moved = root.join("moved");
    fs::rename(root.join("a"), &moved).expect("move a");
    link(&root.join("a"), &outside);

    write(&at("two"), "two");
    create_dir(&at("d")).expect("create_dir");
    remove_dir(&at("d")).expect("remove_dir");
    hard_link(&at("one"), &at("second")).expect("hard_link");
    rename(&at("two"), &at("backup")).expect("rename");
    write(&at("temp"), "new");
    commit(&at("temp"), &at("f")).expect("commit");
    write(&at("temp"), "newer");
    commit_by_copy(&at("temp"), &at("f")).expect("commit_by_copy");
    remove_file(&at("one")).expect("remove_file");
    symlink(Path::new("f"), &at("s"), true).expect("symlink");
    create_dir_all(&at("e").join("g")).expect("create_dir_all");
    remove_dir_all(&at("e")).expect("remove_dir_all");

    assert_eq!(list(&moved), ["backup", "f", "s", "second"]);
    assert_eq!(fs::read_to_string(moved.join("f")).expect("f"), "newer");
    assert_eq!(fs::read_to_string(moved.join("second")).expect("s"), "one");
    assert_eq!(list(&outside), ["f"]);
    assert_eq!(
        fs::read_to_string(outside.join("f")).expect("outside"),
        "outside"
    );
}

/// A link that leaves the destination is refused by every call, and the entry
/// inside that was to be moved or linked stays.
#[test]
fn a_link_that_leaves_the_destination_is_refused() {
    let (_temp, root, outside) = fixture();
    link(&root.join("l"), &outside);
    write(&root.join("in"), "in");
    let (inside, away) = (root.join("in"), root.join("l").join("new"));
    let there = root.join("l").join("f");
    let refusals = [
        ("create_new", create_new(&away).map(drop)),
        ("create_dir", create_dir(&away)),
        ("create_dir_all", create_dir_all(&away.join("deeper"))),
        ("create_dir_all on it", create_dir_all(&root.join("l"))),
        ("hard_link", hard_link(&inside, &away)),
        ("hard_link from", hard_link(&there, &root.join("x"))),
        ("rename", rename(&inside, &away)),
        ("rename from", rename(&there, &root.join("x"))),
        ("symlink", symlink(Path::new("in"), &away, true)),
        ("commit", commit(&inside, &there)),
        ("commit_by_copy", commit_by_copy(&inside, &there).map(drop)),
        ("remove_file", remove_file(&there)),
        ("remove_dir_all", remove_dir_all(&there)),
    ];
    for (call, result) in refusals {
        let error = result.expect_err(call);
        assert!(crate::is_symlink_refusal(&error), "{call}: {error}");
    }
    assert_eq!(list(&root), ["a", "in", "l"]);
    assert_eq!(list(&outside), ["f"]);
}

/// A `--backup-dir` or `--temp-dir` elsewhere is the user's: a link in its path
/// is followed, in both directions.
#[test]
fn a_path_elsewhere_is_used_as_it_is() {
    let (temp, root, outside) = fixture();
    let elsewhere = temp.path().join("elsewhere");
    link(&elsewhere, &outside);
    write(&root.join("a").join("old"), "old");
    rename(&root.join("a").join("old"), &elsewhere.join("old")).expect("backup");
    write(&elsewhere.join("temp"), "new");
    commit(&elsewhere.join("temp"), &root.join("a").join("f")).expect("commit");
    create_dir_all(&elsewhere.join("x").join("y")).expect("create_dir_all");
    assert_eq!(list(&outside), ["f", "old", "x"]);
    assert_eq!(list(&root.join("a")), ["f"]);
}

/// A link that stays below the destination is the directory it leads to.
#[test]
fn a_link_inside_counts_as_its_directory() {
    let (_temp, root, _) = fixture();
    std::os::windows::fs::symlink_dir("a", root.join("in")).expect("link");
    create_dir_all(&root.join("in")).expect("the link itself");
    create_dir_all(&root.join("in").join("x").join("y")).expect("below it");
    assert!(root.join("a").join("x").join("y").is_dir());
}

/// What the callers tell apart by the kind of the error.
#[test]
fn errors_have_the_kind_of_the_calls_by_path() {
    let (_temp, root, _) = fixture();
    let at = |name: &str| root.join("a").join(name);
    write(&at("f"), "f");
    write(&at("temp"), "temp");
    create_dir(&at("d")).expect("d");
    write(&at("d").join("g"), "g");
    let kind = |result: io::Result<()>| result.map_err(|error| error.kind());
    let taken = Err(io::ErrorKind::AlreadyExists);
    let missing = Err(io::ErrorKind::NotFound);
    assert_eq!(kind(create_new(&at("f")).map(drop)), taken);
    assert_eq!(kind(create_dir(&at("f"))), taken);
    assert_eq!(kind(create_dir_all(&at("f"))), taken);
    assert_eq!(kind(create_dir_all(&at("d"))), Ok(()));
    assert_eq!(kind(hard_link(&at("temp"), &at("f"))), taken);
    assert_eq!(kind(hard_link(&at("temp"), &at("d"))), taken);
    assert_eq!(kind(rename(&at("no"), &at("f"))), missing);
    assert_eq!(kind(create_dir(&at("no").join("x"))), missing);
    assert_eq!(
        kind(rename(&at("temp"), &at("d"))),
        kind(fs::rename(at("temp"), at("d")))
    );
    commit_by_copy(&at("temp"), &at("d")).expect_err("a directory is not replaced");
    assert_eq!(list(&root.join("a")), ["d", "f", "temp"]);
    assert_eq!(list(&at("d")), ["g"]);
}

/// The temporary file was replaced by a link: the link must not get the final
/// name.
#[test]
fn a_link_in_place_of_the_temporary_file_is_not_committed() {
    let (_temp, root, outside) = fixture();
    link(&root.join("temp"), &outside);
    let path = root.join("f");
    for result in [
        commit(&root.join("temp"), &path),
        commit_by_copy(&root.join("temp"), &path).map(drop),
    ] {
        let error = result.expect_err("a link");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }
    assert_eq!(list(&root), ["a", "temp"]);
}

/// Links to a file and to a directory lead to their targets, a taken name stays
/// as it is, and a link that cannot be made leaves nothing behind.
#[test]
fn symlinks_are_made_whole_or_not_at_all() {
    let (_temp, root, _) = fixture();
    let make = |target: &str, name: &str, directory| {
        platform::symlink_privilege::with_symlink_privilege(|| {
            symlink(Path::new(target), &root.join(name), directory)
        })
    };
    write(&root.join("a").join("f"), "content");
    make(r"a\f", "file", false).expect("a link to a file");
    make("a", "directory", true).expect("a link to a directory");
    assert_eq!(
        fs::read_to_string(root.join("file")).expect("read"),
        "content"
    );
    assert_eq!(list(&root.join("directory")), ["f"]);
    for name in ["file", "directory"] {
        let made = fs::symlink_metadata(root.join(name)).expect(name);
        assert!(made.is_symlink(), "{name}");
    }

    let error = make("a", "file", false).expect_err("taken");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        fs::read_to_string(root.join("file")).expect("read"),
        "content"
    );

    let too_long = "x".repeat(20_000);
    for directory in [false, true] {
        make(&too_long, "new", directory).expect_err("too long for a link");
    }
    assert_eq!(list(&root), ["a", "directory", "file"]);
}

/// A file that is updated where it is stays in the directory that was entered,
/// and a link in its place is refused, not written through.
#[test]
fn an_update_in_place_does_not_leave_the_destination() {
    use std::io::Write;
    use std::os::windows::fs::symlink_file;
    let (_temp, root, outside) = fixture();
    fs::write(root.join("a").join("f"), "old").expect("f");
    let write = |path: &Path| open_in_place(path, true).and_then(|mut file| file.write_all(b"N"));
    write(&root.join("a").join("f")).expect("update");
    fs::rename(root.join("a"), root.join("moved")).expect("move a");
    link(&root.join("a"), &outside);
    write(&root.join("a").join("new")).expect("create");
    for (path, content) in [("f", "Nld"), ("new", "N")] {
        let found = fs::read_to_string(root.join("moved").join(path)).expect(path);
        assert_eq!(found, content, "{path}");
    }
    symlink_file(r"..\outside\f", root.join("link")).expect("link");
    let error = write(&root.join("link")).expect_err("a link");
    assert!(crate::is_symlink_refusal(&error), "{error}");
    let error = open_in_place(&root.join("none"), false).expect_err("missing");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert_eq!(list(&outside), ["f"]);
    let left = fs::read_to_string(outside.join("f")).expect("outside");
    assert_eq!(left, "outside");
}

/// A new file is hidden, a system file or encrypted when its source is, through
/// a copy over the final name too. Nothing else is taken over, and a read-only
/// source gives a file that can still be written.
#[test]
fn a_new_file_takes_the_attributes_of_its_source() {
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{
        EncryptFileW, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_HIDDEN,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    };
    let (_temp, root, _) = fixture();
    let attributes = |path: &Path| fs::metadata(path).expect("metadata").file_attributes();
    let open = |path: &Path| {
        let entry = fs::File::options().read(true).write(true).open(path);
        entry.expect("open the source")
    };
    let both = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
    for (name, asked, kept) in [
        ("plain", 0, 0),
        ("hidden", FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_HIDDEN),
        ("system", FILE_ATTRIBUTE_SYSTEM, FILE_ATTRIBUTE_SYSTEM),
        ("both", both | FILE_ATTRIBUTE_READONLY, both),
        ("encrypted", 0, FILE_ATTRIBUTE_ENCRYPTED),
    ] {
        let source = root.join(name);
        write(&source, name);
        if name == "encrypted" {
            let wide: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: `wide` is a path that ends with a NUL and lives across the
            // call, which only reads it.
            #[allow(unsafe_code)]
            let done = unsafe { EncryptFileW(wide.as_ptr()) };
            assert_ne!(done, 0, "{}", io::Error::last_os_error());
        } else {
            let entry = open(&source);
            crate::win_at::set_attributes(&entry, asked).expect("set attributes");
        }
        let found = fs::metadata(&source).expect("metadata");
        let made = root.join(format!("{name}.new"));
        create_new_like(&made, &found)
            .and_then(|mut file| file.write_all(b"content"))
            .expect(name);
        let made_as = attributes(&made) & !FILE_ATTRIBUTE_ARCHIVE;
        assert_eq!(made_as, kept, "{name}");

        let committed = root.join(format!("{name}.over"));
        assert!(commit_by_copy(&made, &committed).expect(name), "{name}");
        assert_eq!(fs::read(&committed).expect(name), b"content", "{name}");
        assert_eq!(
            attributes(&committed) & !FILE_ATTRIBUTE_ARCHIVE,
            made_as,
            "{name}"
        );
    }
}

/// A backup moves what it replaces. A mounted folder stays where it is, and no
/// directory takes its place, also with `--insecure-links`.
#[test]
fn a_mounted_folder_is_neither_moved_nor_replaced() {
    use crate::confinement::{LocalInsecureLinks, install_local_session};
    use windows_sys::Win32::Foundation::ERROR_BUSY;
    let (_temp, root, _outside) = fixture();
    let mounted = root.join("a").join("m");
    fs::create_dir(&mounted).expect("m");
    fs::create_dir(root.join("a").join("n")).expect("n");
    let volume = r"\\?\Volume{1c428ef6-0000-0000-0000-010000000000}\";
    crate::test_mounts::mount_by_hand(&mounted, volume).expect("mount");
    for insecure in [false, true] {
        install_local_session(LocalInsecureLinks::from_local_flag(insecure), None);
        let at = |name: &str| root.join("a").join(name);
        for (what, result) in [
            ("moved", rename(&at("m"), &at("m~"))),
            ("replaced", rename(&at("n"), &at("m"))),
            ("removed as a file", remove_file(&at("m"))),
            ("removed", remove_dir(&at("m"))),
            ("removed with its contents", remove_dir_all(&at("m"))),
        ] {
            let error = result.expect_err(what);
            let busy = Some(ERROR_BUSY.cast_signed());
            assert_eq!(error.raw_os_error(), busy, "{what}, insecure {insecure}");
        }
        assert_eq!(list(&root.join("a")), ["m", "n"]);
    }
}
