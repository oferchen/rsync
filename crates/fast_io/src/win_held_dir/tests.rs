use super::*;
use std::ffi::OsStr;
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
    crate::confinement::set_entered_destination(&root).expect("enter");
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

/// A folder where a volume is mounted leads out of the destination like a
/// junction, and any user can make one. `--insecure-links` enters it. The two
/// mounts lead to `outside`: one by a folder of the volume, one from its root.
#[test]
fn a_mounted_folder_is_entered_only_with_the_opt_out() {
    use crate::destination_at::enters_mounted_folder;
    let (temp, root) = entered();
    let outside = std::path::absolute(temp.path().join("outside")).expect("full path");
    let mut names = outside.components();
    let drive = names.next().expect("drive").as_os_str().to_owned();
    names.next();
    let shown = std::process::Command::new("mountvol")
        .arg(format!(r"{}\", drive.to_string_lossy()))
        .arg("/L")
        .output()
        .expect("run mountvol");
    let volume = String::from_utf8_lossy(&shown.stdout).trim().to_owned();
    let folder = format!("{volume}{}", names.as_path().display());
    for (name, volume) in [("volume", &volume), ("folder", &folder)] {
        fs::create_dir(root.join(name)).expect(name);
        crate::test_mounts::mount_by_hand(&root.join(name), volume).expect(name);
    }
    let through = [
        root.join("volume").join(names.as_path()).join("one"),
        root.join("folder").join("two"),
    ];

    for path in &through {
        let error = crate::entry_fs::create_new(path).expect_err("not entered");
        assert!(crate::is_symlink_refusal(&error), "{path:?}: {error}");
        let error = open_entry(path, 0, LastName::Followed, Outside::Refused).expect_err("stat");
        assert!(crate::is_symlink_refusal(&error), "{path:?}: {error}");
    }
    assert!(!enters_mounted_folder(&root.join("volume")));

    install_local_session(LocalInsecureLinks::from_local_flag(true), None);
    for (path, name) in through.iter().zip(["one", "two"]) {
        crate::entry_fs::create_new(path).expect(name);
        assert!(outside.join(name).exists(), "{name}");
    }
    for name in ["volume", "folder"] {
        assert!(enters_mounted_folder(&root.join(name)), "{name}");
    }
    assert!(!enters_mounted_folder(&root.join("a")));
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

/// Everything that leaves the root is refused, also for a directory further
/// down, and also when the target would come back into the root.
#[test]
fn a_link_that_leaves_the_root_is_refused() {
    let (temp, root) = entered();
    let outside = temp.path().join("outside");
    symlink_dir(r"..\root\a", root.join("back")).expect("link");
    let mut from_drive = outside.components();
    from_drive.next();
    symlink_dir(from_drive.as_path(), root.join("drive")).expect("link");
    let made = std::process::Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(root.join("junction"))
        .arg(&outside)
        .output()
        .expect("run mklink");
    assert!(made.status.success(), "{made:?}");
    for name in ["back", "drive", "junction"] {
        assert!(fs::read_dir(root.join(name)).is_ok(), "{name} is usable");
        for relative in [name.to_owned(), format!(r"{name}\b")] {
            let error = directory(Path::new(&relative)).expect_err(&relative);
            assert_eq!(error.raw_os_error(), Some(REFUSED), "{relative}: {error}");
        }
    }
}

#[test]
fn a_loop_of_links_is_refused() {
    let (_temp, root) = entered();
    symlink_dir("two", root.join("one")).expect("link");
    symlink_dir("one", root.join("two")).expect("link");
    let error = directory(Path::new("one")).expect_err("a loop");
    assert_eq!(error.raw_os_error(), Some(REFUSED), "{error}");
    let error = open_entry(&root.join("one"), 0, LastName::Followed, Outside::Refused);
    let error = error.expect_err("a loop");
    assert_eq!(error.raw_os_error(), Some(REFUSED), "{error}");
}

#[test]
fn a_missing_directory_is_reported_as_missing() {
    let (_temp, _root) = entered();
    let error = directory(Path::new(r"none\deep")).expect_err("missing");
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
}

/// The attributes of an entry are set in the directory that was opened, when a
/// link took the name of that directory, and those of the destination itself
/// when the destination was replaced.
#[test]
fn attributes_reach_the_entry_of_the_held_directory() {
    use crate::destination_at as at;
    use filetime::FileTime;
    let (temp, root) = entered();
    let outside = temp.path().join("outside");
    for directory in [&root.join("a"), &outside] {
        fs::write(directory.join("f"), b"x").expect("f");
    }
    let time = FileTime::from_unix_time(1_000_000_000, 0);
    let stamped = |path: &Path| {
        let found = fs::metadata(path).expect("metadata");
        crate::modified_filetime(&found) == time
    };
    open_dir("a");
    fs::rename(root.join("a"), root.join("moved")).expect("move a");
    junction(&root.join("a"), &outside);
    let named = root.join("a").join("f");
    at::set_mtime(&named, time).expect("time");
    at::set_readonly(&named, true).expect("read-only");
    let found = at::symlink_metadata(&named).expect("stat");
    assert_eq!(found.modified_filetime(), time);
    let moved = root.join("moved").join("f");
    assert!(stamped(&moved));
    assert!(
        fs::metadata(&moved)
            .expect("moved")
            .permissions()
            .readonly()
    );
    assert!(!stamped(&outside.join("f")));
    let left = fs::metadata(outside.join("f")).expect("outside");
    assert!(!left.permissions().readonly());
    at::set_readonly(&named, false).expect("writable, for the cleanup");

    open_dir("");
    let away = temp.path().join("away");
    fs::rename(&root, &away).expect("move the destination");
    junction(&root, &outside);
    at::set_mtime(&root, time).expect("the destination itself");
    assert!(stamped(&away));
    assert!(!stamped(&outside));
}

/// A link of the last name is followed below the destination only, and its own
/// time is set when it is not to be followed.
#[test]
fn the_last_name_is_followed_inside_only() {
    use filetime::FileTime;
    use std::os::windows::fs::symlink_file;
    let (temp, root) = entered();
    fs::write(root.join("a").join("f"), b"x").expect("f");
    fs::write(temp.path().join("outside").join("f"), b"x").expect("f outside");
    symlink_file(r"..\..\a\f", root.join("a").join("b").join("in")).expect("link");
    symlink_file(r"..\outside\f", root.join("out")).expect("link");
    let time = FileTime::from_unix_time(1_000_000_000, 0);
    let modified =
        |path: &Path| crate::modified_filetime(&fs::symlink_metadata(path).expect("metadata"));
    let link = root.join("a").join("b").join("in");
    crate::set_path_times(&link, None, Some(time), true).expect("through the link");
    assert_eq!(modified(&root.join("a").join("f")), time);
    assert_ne!(modified(&link), time);
    crate::set_path_times(&link, None, Some(time), false).expect("the link");
    assert_eq!(modified(&link), time);

    let link = root.join("out");
    let error = crate::set_path_times(&link, None, Some(time), true).expect_err("leaves");
    assert!(crate::is_symlink_refusal(&error), "{error}");
    crate::set_path_times(&link, None, Some(time), false).expect("the link");
    assert_eq!(modified(&link), time);
    assert_ne!(modified(&temp.path().join("outside").join("f")), time);
    for link in [root.join("a").join("b").join("in"), root.join("out")] {
        let error = crate::destination_at::open_read(&link).expect_err("a link");
        assert!(crate::is_symlink_refusal(&error), "{error}");
    }
}

/// Every spelling of the destination is recognised, or a link below it
/// would go unchecked. A path elsewhere is refused for an entry.
#[test]
fn each_spelling_of_the_destination_is_recognised() {
    use crate::destination_at::check_directory;
    let (temp, root) = entered();
    symlink_dir(r"..\outside", root.join("link")).expect("link");
    std::env::set_current_dir(temp.path()).expect("enter the fixture");
    let full = std::path::absolute("root").expect("full path");
    let drive = full.to_str().expect("text").get(..2).expect("drive");
    let spellings = [
        "root".to_owned(),
        r".\root".to_owned(),
        "./root/".to_owned(),
        r"root\.".to_owned(),
        r"none\..\root".to_owned(),
        r"root\a\..".to_owned(),
        format!("{drive}root"),
        full.display().to_string(),
        format!(r"\\?\{}", full.display()),
        "ROOT".to_owned(),
        full.display().to_string().to_uppercase(),
        full.display().to_string().to_lowercase(),
    ];
    for entered in &spellings {
        crate::confinement::set_entered_destination(Path::new(entered)).expect("enter");
        for spelling in &spellings {
            let entry = Path::new(spelling).join("link").join("f");
            for outside in [Outside::Allowed, Outside::Refused] {
                let error = super::entry(&entry, outside).expect_err(spelling);
                assert_eq!(error.raw_os_error(), Some(REFUSED), "{entered} {spelling}");
            }
            let entry = Path::new(spelling).join("a").join("f");
            let found = super::entry(&entry, Outside::Refused).expect(spelling);
            assert!(found.is_some(), "{entered} {spelling}");
            let link = Path::new(spelling).join("link");
            check_directory(&link).expect_err(spelling);
            check_directory(Path::new(spelling)).expect(spelling);
        }
        for elsewhere in [r"outside\old", r"root\..\outside\old", "rootless"] {
            let path = Path::new(elsewhere);
            assert!(super::entry(path, Outside::Refused).is_err(), "{elsewhere}");
            let found = super::entry(path, Outside::Allowed).expect(elsewhere);
            assert!(found.is_none(), "{elsewhere}");
        }
    }
    crate::confinement::clear_entered_destination();
    let path = Path::new(r"outside\old");
    let found = super::entry(path, Outside::Refused).expect("no destination");
    assert!(found.is_none());
    std::env::set_current_dir(std::env::temp_dir()).expect("leave the fixture");
}

/// Gives `dir`\`long` the short name `short`. A volume may not make short
/// names by itself; without one the caller would prove nothing, so it fails.
fn assert_short_name(dir: &Path, long: &str, short: &str) {
    if !dir.join(short).exists() {
        let set = std::process::Command::new("fsutil")
            .args(["file", "setshortname"])
            .arg(dir.join(long))
            .arg(short)
            .output()
            .expect("run fsutil");
        assert!(
            dir.join(short).exists(),
            "this test needs a volume with short names: {set:?}"
        );
    }
    assert!(
        crate::same_fs::same_directory(&dir.join(long), &dir.join(short)),
        "{short} is another directory than {long}"
    );
}

/// A short name is the same place as its long name, for the destination and
/// for a directory above it. A neighbour with a similar one is not.
#[test]
fn a_short_name_of_the_destination_is_recognised() {
    let temp = tempfile::tempdir().expect("tempdir");
    let above = temp.path().join("directory above the destination");
    let root = above.join("destination with a long name");
    fs::create_dir_all(root.join("real")).expect("real");
    fs::create_dir_all(above.join("outside")).expect("outside");
    symlink_dir(r"..\outside", root.join("link with a long name")).expect("link");
    assert_short_name(temp.path(), "directory above the destination", "DIRECT~1");
    assert_short_name(&above, "destination with a long name", "DESTIN~1");
    fs::create_dir_all(above.join("destination of another run")).expect("neighbour");
    assert_short_name(&above, "destination of another run", "DESTIN~2");
    let spellings = [
        root.clone(),
        fs::canonicalize(&root).expect("long names only"),
        above.join("DESTIN~1"),
        above.join("destin~1"),
        temp.path().join(r"DIRECT~1\destination with a long name"),
        temp.path().join(r"DIRECT~1\DESTIN~1"),
    ];
    for entered in &spellings {
        crate::confinement::set_entered_destination(entered).expect("enter");
        for spelling in &spellings {
            let row = format!("{} in {}", spelling.display(), entered.display());
            for outside in [Outside::Allowed, Outside::Refused] {
                let entry = spelling.join("link with a long name").join("f");
                let error = super::entry(&entry, outside).expect_err(&row);
                assert_eq!(error.raw_os_error(), Some(REFUSED), "{row}");
            }
            let entry = spelling.join("real").join("f");
            let found = super::entry(&entry, Outside::Refused).expect(&row);
            assert!(found.is_some(), "{row}");
        }
        for neighbour in ["DESTIN~2", "destination of another run", "outside"] {
            let path = above.join(neighbour).join("f");
            assert!(
                super::entry(&path, Outside::Refused).is_err(),
                "{neighbour}"
            );
            let found = super::entry(&path, Outside::Allowed).expect(neighbour);
            assert!(found.is_none(), "{neighbour}");
        }
    }
    crate::confinement::clear_entered_destination();
}

/// The calls for a destination path refuse one behind a link that leaves
/// the destination, and the two that set an attribute refuse the linked
/// directory itself.
#[test]
fn no_call_for_a_destination_path_reaches_behind_a_leaving_link() {
    use crate::destination_at as at;
    let (temp, root) = entered();
    let old = temp.path().join("outside").join("old");
    fs::write(&old, "o").expect("old");
    fs::write(root.join("a").join("old"), "o").expect("old inside");
    symlink_dir(r"..\outside", root.join("link")).expect("link");
    let epoch = filetime::FileTime::from_unix_time(1_000_000_000, 0);
    let state = |path: &Path| {
        let found = fs::metadata(path).expect("outside");
        (
            found.modified().expect("time"),
            found.permissions().readonly(),
        )
    };
    let before = (state(&old), state(&temp.path().join("outside")));
    type Call = Box<dyn Fn(&Path) -> io::Result<()>>;
    let calls: [(&str, Call); 9] = [
        (
            "entry_metadata",
            Box::new(|p| at::entry_metadata(p).map(drop)),
        ),
        (
            "symlink_metadata",
            Box::new(|p| at::symlink_metadata(p).map(drop)),
        ),
        ("metadata", Box::new(|p| at::metadata(p).map(drop))),
        ("open_read", Box::new(|p| at::open_read(p).map(drop))),
        (
            "set_path_times on the entry itself",
            Box::new(move |p| crate::set_path_times(p, Some(epoch), Some(epoch), false)),
        ),
        (
            "set_path_crtime",
            Box::new(|p| crate::file_times::set_path_crtime(p, 1_000_000_000)),
        ),
        ("set_mtime", Box::new(move |p| at::set_mtime(p, epoch))),
        (
            "set_permissions",
            Box::new(|p| at::set_permissions(p, 0o644)),
        ),
        ("remove_file_secure", Box::new(at::remove_file_secure)),
    ];
    for (name, call) in &calls {
        let refused = call(&root.join("link").join("old"));
        assert!(
            refused.as_ref().is_err_and(crate::is_symlink_refusal),
            "{name}: {refused:?}"
        );
        call(&root.join("a").join("old")).expect(name);
    }
    for refused in [
        at::set_mtime(&root.join("link"), epoch),
        at::set_permissions(&root.join("link"), 0o444),
    ] {
        assert!(
            refused.as_ref().is_err_and(crate::is_symlink_refusal),
            "{refused:?}"
        );
    }
    assert_eq!(
        (state(&old), state(&temp.path().join("outside"))),
        before,
        "changed outside"
    );
}
