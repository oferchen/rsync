//! `--keep-dirlinks` and a directory link that leaves the destination, on
//! Windows.
//!
//! upstream: syscall.c:3103-3177 `ds_descend()` follows a relative link that
//! stays below the destination and refuses an absolute target and a rise above
//! it. Nothing behind a refused link may be written, renamed or deleted. The
//! rows were measured with rsync 3.5.2 on Linux. A backup is refused as well. A
//! junction always has an absolute target. The error number is Cygwin's for
//! `ELOOP`.
#![cfg(windows)]

use std::fs;
use std::os::windows::fs::{symlink_dir, symlink_file};
use std::path::Path;
use std::process::{Command, Output, Stdio};

const REFUSED: &str = "Too many levels of symbolic links (92)";
const OUTSIDE: &[&str] = &["od/", "od/deep=p", "old=o"];

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, content).expect("write file");
}

/// Every entry below `dir`: `name=content`, `name/` or, not entered, `name@`.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, prefix: &str, rows: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            let leaf = path.file_name().expect("name").to_string_lossy();
            let name = format!("{prefix}{leaf}");
            let kind = fs::symlink_metadata(&path).expect("lstat").file_type();
            if kind.is_symlink() {
                rows.push(format!("{name}@"));
            } else if kind.is_dir() {
                rows.push(format!("{name}/"));
                walk(&path, &format!("{name}/"), rows);
            } else {
                let content = fs::read(&path).expect("read file");
                rows.push(format!("{name}={}", String::from_utf8_lossy(&content)));
            }
        }
    }
    let mut rows = Vec::new();
    walk(dir, "", &mut rows);
    rows.sort();
    rows
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("run oc-rsync")
}

/// The link `dest/sub` to `outside`, made in one of the ways Windows has.
#[derive(Clone, Copy, Debug)]
enum Link {
    Relative,
    Absolute,
    FromDriveRoot,
    Junction,
}

const LINKS: [Link; 4] = [
    Link::Relative,
    Link::Absolute,
    Link::FromDriveRoot,
    Link::Junction,
];

impl Link {
    fn make(self, root: &Path) {
        let link = root.join("dest").join("sub");
        let outside = root.join("outside");
        fs::create_dir_all(root.join("dest")).expect("dest");
        match self {
            Self::Relative => symlink_dir(r"..\outside", &link).expect("symlink"),
            Self::Absolute => symlink_dir(&outside, &link).expect("symlink"),
            Self::FromDriveRoot => {
                let mut parts = outside.components();
                parts.next();
                symlink_dir(parts.as_path(), &link).expect("symlink");
            }
            Self::Junction => {
                let made = Command::new("cmd")
                    .args(["/D", "/C", "mklink", "/J"])
                    .arg(&link)
                    .arg(&outside)
                    .output()
                    .expect("run mklink");
                assert!(made.status.success(), "{made:?}");
            }
        }
        assert_eq!(tree(&link), OUTSIDE, "{self:?} leads outside");
    }
}

/// `src/sub/n` to copy, and files behind the link that must survive.
fn fixture(link: Link) -> tempfile::TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(&root.join("src").join("sub").join("n"), "n");
    write(&root.join("outside").join("old"), "o");
    write(&root.join("outside").join("od").join("deep"), "p");
    link.make(root);
    temp
}

/// What a row adds to the source, or to the working directory.
#[derive(Clone, Copy, Debug)]
enum Extra {
    Nothing,
    File(&'static str),
    Symlink,
    HardLink,
}

impl Extra {
    fn add(self, root: &Path) {
        let sub = root.join("src").join("sub");
        match self {
            Self::Nothing => {}
            Self::File(name) => write(&root.join(name), "sub/n\nsub/old\n"),
            Self::Symlink => symlink_file("t", sub.join("l")).expect("symlink"),
            Self::HardLink => fs::hard_link(sub.join("n"), sub.join("n2")).expect("hard link"),
        }
    }
}

/// Runs one row and returns what is wrong with it, if anything.
fn refused(link: Link, extra: Extra, args: &[&str], message: &str) -> Option<String> {
    let temp = fixture(link);
    let root = temp.path();
    extra.add(root);
    let source = tree(&root.join("src"));
    let output = run(root, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut wrong = Vec::new();
    if output.status.code() != Some(23) {
        wrong.push(format!("exit {:?}", output.status.code()));
    }
    if !stderr
        .lines()
        .any(|line| line.contains(message) && line.ends_with(REFUSED))
    {
        wrong.push(format!("no line with {message:?}"));
    }
    if tree(&root.join("outside")) != OUTSIDE {
        wrong.push(format!("outside: {:?}", tree(&root.join("outside"))));
    }
    if tree(&root.join("dest")) != ["sub@"] {
        wrong.push(format!("dest: {:?}", tree(&root.join("dest"))));
    }
    if root.join("bak").exists() {
        wrong.push(format!("backups: {:?}", tree(&root.join("bak"))));
    }
    if tree(&root.join("src")) != source {
        wrong.push("the source changed".to_owned());
    }
    (!wrong.is_empty()).then(|| {
        format!(
            "{link:?} {extra:?} {args:?}: {}\n{stderr}",
            wrong.join(", ")
        )
    })
}

fn report(wrong: Vec<String>) {
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const STAT: &str = "recv_generator: failed to stat ";
const MKDIR: &str = "recv_generator: mkdir ";
const UNLINK: &str = "delete_file: unlink(sub/old) failed: ";

/// Every way to delete, for every kind of link.
#[test]
fn no_delete_reaches_behind_a_link_that_leaves_the_destination() {
    let options: [&[&str]; 12] = [
        &["--delete"],
        &["--delete-before"],
        &["--delete-during"],
        &["--delete-delay"],
        &["--delete-after"],
        &["--delete-excluded", "--exclude=old"],
        &["--delete", "--force"],
        &["--delete", "--max-delete=9"],
        &["--delete", "--one-file-system"],
        &["--delete", "--remove-source-files"],
        &["--delete", "--backup"],
        &["--delete", "--backup", "--backup-dir=../bak"],
    ];
    let mut wrong = Vec::new();
    for link in LINKS {
        for options in options {
            let args = [&["-rK"], options, &["src/", "dest/"]].concat();
            wrong.extend(refused(link, Extra::Nothing, &args, UNLINK));
        }
    }
    report(wrong);
}

/// A symlink behind the link is refused like a file.
#[test]
fn no_delete_removes_a_symlink_behind_the_link() {
    let mut wrong = Vec::new();
    for link in LINKS {
        for options in [&["--delete"][..], &["--delete", "--max-delete=9"]] {
            let temp = fixture(link);
            let root = temp.path();
            symlink_file("old", root.join("outside").join("ln")).expect("symlink");
            let args = [&["-rlK"], options, &["src/", "dest/"]].concat();

            let output = run(root, &args);

            let stderr = String::from_utf8_lossy(&output.stderr);
            let reported = stderr.lines().any(|line| {
                line.contains("delete_file: unlink(sub/ln) failed: ") && line.ends_with(REFUSED)
            });
            let outside = tree(&root.join("outside"));
            if output.status.code() != Some(23)
                || !reported
                || outside != ["ln@", "od/", "od/deep=p", "old=o"]
            {
                wrong.push(format!("{link:?} {args:?}: {outside:?}, {output:?}"));
            }
        }
    }
    report(wrong);
}

/// The destination of one run in a process does not judge the next one. A
/// single file whose destination has no directory part enters no directory, so
/// nothing but the start of the run replaces the earlier destination.
///
/// upstream: main.c:843-868 `get_local_name()`.
#[test]
fn a_second_copy_in_the_same_process_has_its_own_destination() {
    let copy = |source: &str, dest: &str| {
        let config = core::client::ClientConfig::builder()
            .transfer_args([source, dest])
            .recursive(true)
            .build();
        core::client::run_client(config).expect(dest);
    };
    let temp = tempfile::tempdir().expect("tempdir");
    write(&temp.path().join("src").join("f"), "new");
    std::env::set_current_dir(temp.path()).expect("enter the fixture");

    copy("src/", "first/");
    copy("src/f", "second");

    assert_eq!(tree(Path::new("first")), ["f=new"]);
    assert_eq!(fs::read_to_string("second").expect("second"), "new");
    std::env::set_current_dir(std::env::temp_dir()).expect("leave the fixture");
}

/// Every way to write or replace an entry.
#[test]
fn nothing_is_written_behind_a_link_that_leaves_the_destination() {
    let whole: &[&str] = &["src/", "dest/"];
    let update = Extra::File("src/sub/old");
    let rows: [(Extra, &[&str], &[&str], &str); 19] = [
        (Extra::Nothing, &["-rK"], whole, STAT),
        (Extra::Nothing, &["-rtK"], whole, STAT),
        (Extra::Nothing, &["-rKn"], whole, STAT),
        (Extra::Nothing, &["-rK", "--inplace"], whole, STAT),
        (Extra::Nothing, &["-rK", "--no-whole-file"], whole, STAT),
        (Extra::Nothing, &["-rmK"], whole, STAT),
        (Extra::Nothing, &["-rRK"], &["src/./sub", "dest/"], STAT),
        (
            Extra::File("list"),
            &["-rK", "--files-from=list"],
            whole,
            STAT,
        ),
        (
            Extra::File("list"),
            &["-rK", "--files-from=list", "--delete-missing-args"],
            whole,
            UNLINK,
        ),
        (update, &["-rK"], whole, STAT),
        // `-c` looks up the destination before the copy does. An outside file of
        // the same name must not pass there as the file to update.
        (update, &["-rcK"], whole, STAT),
        (update, &["-rK", "--backup"], whole, STAT),
        (update, &["-rK", "--delay-updates"], whole, STAT),
        (update, &["-rK", "--partial-dir=.p"], whole, STAT),
        (Extra::File("src/sub/od"), &["-rK", "--force"], whole, STAT),
        (Extra::File("src/sub/d/n"), &["-rK"], whole, MKDIR),
        (
            Extra::File("src/sub/old/n"),
            &["-rK", "--force"],
            whole,
            MKDIR,
        ),
        (Extra::HardLink, &["-rHK"], whole, STAT),
        (Extra::Symlink, &["-rlK"], whole, "sub/l"),
    ];
    let mut wrong = Vec::new();
    for link in LINKS {
        for (extra, options, operands, message) in rows {
            let args = [options, operands].concat();
            wrong.extend(refused(link, extra, &args, message));
        }
    }
    report(wrong);
}

/// A dry run lists what it would delete and prints no removal error, although
/// the real run is refused.
///
/// upstream: delete.c:221-242 `delete_item()` - in a dry run the removals
/// return success, so each entry gets its row.
#[test]
fn a_dry_run_lists_the_entries_behind_the_link() {
    let options: [&[&str]; 6] = [
        &["--delete"],
        &["--delete-delay"],
        &["--delete", "--max-delete=9"],
        &["--delete", "--one-file-system"],
        &["--delete", "--backup"],
        &["--delete", "--backup", "--backup-dir=../bak"],
    ];
    let mut wrong = Vec::new();
    for link in LINKS {
        for options in options {
            let args = [&["-rKni"], options, &["src/", "dest/"]].concat();
            wrong.extend(refused(link, Extra::Nothing, &args, STAT));

            let temp = fixture(link);
            let output = run(temp.path(), &args);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let rows: Vec<&str> = stdout
                .lines()
                .filter(|line| line.starts_with("*deleting"))
                .collect();
            let want = [
                "*deleting   sub/od/deep",
                "*deleting   sub/od/",
                "*deleting   sub/old",
            ];
            if rows != want || stderr.contains("delete_file: ") {
                wrong.push(format!("{link:?} {args:?}: {rows:?}\n{stderr}"));
            }
        }
    }
    report(wrong);
}

/// A directory whose contents were refused is reported as not empty and its
/// removal is not tried; the removal of an empty one is refused.
///
/// upstream: delete.c:157-180 `delete_dir_contents()` and delete.c:205-213
/// `delete_item()`.
#[test]
fn a_directory_behind_the_link_is_reported_by_its_contents() {
    const NOTICE: &str = "cannot delete non-empty directory: sub/od";
    const RMDIR: &str = "delete_file: rmdir(sub/od) failed: ";
    let options: [&[&str]; 5] = [
        &["--delete"],
        &["--delete-delay"],
        &["--delete", "--max-delete=9"],
        &["--delete", "--one-file-system"],
        &["--delete", "--backup"],
    ];
    let mut wrong = Vec::new();
    for link in LINKS {
        for options in options {
            for empty in [false, true] {
                let temp = fixture(link);
                let root = temp.path();
                let mut outside = OUTSIDE.to_vec();
                if empty {
                    fs::remove_file(root.join("outside").join("od").join("deep"))
                        .expect("remove deep");
                    outside.retain(|row| *row != "od/deep=p");
                }
                let args = [&["-rK"], options, &["src/", "dest/"]].concat();
                let output = run(root, &args);
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let has = |message: &str| {
                    stderr
                        .lines()
                        .any(|line| line.contains(message) && line.ends_with(REFUSED))
                };
                let notice = stdout.lines().any(|line| line == NOTICE);
                let child = has("delete_file: unlink(sub/od/deep) failed: ");
                if output.status.code() != Some(23)
                    || (notice, child, has(RMDIR)) != (!empty, !empty, empty)
                    || tree(&root.join("outside")) != outside
                {
                    wrong.push(format!("{link:?} {args:?} empty {empty}: {output:?}"));
                }
            }
        }
    }
    report(wrong);
}

/// With `--acls` the linked directory is reported only when its ACL would
/// change, and it keeps its ACL.
#[cfg(feature = "acl")]
#[test]
fn the_linked_directory_is_reported_when_its_acl_differs() {
    let icacls = |path: &Path, args: &[&str]| {
        let output = Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .expect("run icacls");
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let mut wrong = Vec::new();
    for link in LINKS {
        for (differs, code) in [(false, 0), (true, 23)] {
            let temp = fixture(link);
            let root = temp.path();
            let sub = root.join("src").join("sub");
            fs::remove_file(sub.join("n")).expect("remove n");
            if differs {
                // S-1-1-0 is Everyone in every language of Windows.
                icacls(&sub, &["/grant", "*S-1-1-0:(RX)"]);
            }
            let before = icacls(&root.join("outside"), &[]);

            let output = run(root, &["-rAK", "src/", "dest/"]);

            let stderr = String::from_utf8_lossy(&output.stderr);
            let reported = stderr.lines().any(|line| {
                line.contains("failed to set permissions on ") && line.ends_with(REFUSED)
            });
            if output.status.code() != Some(code)
                || reported != differs
                || (!differs && !stderr.is_empty())
                || icacls(&root.join("outside"), &[]) != before
            {
                wrong.push(format!("{link:?}, ACL differs {differs}: {output:?}"));
            }
        }
    }
    report(wrong);
}

/// The linked directory itself keeps its time and its mode. rsync 3.5.2 says
/// nothing about the refused time and exits 0; a refused mode is an error, but
/// not when the directory has it already: a backup that runs every night must
/// not fail for a directory that needs no change.
#[test]
fn the_linked_directory_keeps_its_time_and_mode() {
    let mut wrong = Vec::new();
    for link in LINKS {
        for (args, mode_differs, code) in [
            (["-rtK", "src/", "dest/"], true, 0),
            (["-rpK", "src/", "dest/"], true, 23),
            (["-rtpK", "src/", "dest/"], true, 23),
            (["-rtpK", "src/", "dest/"], false, 0),
        ] {
            let temp = fixture(link);
            let root = temp.path();
            let sub = root.join("src").join("sub");
            fs::remove_file(sub.join("n")).expect("remove n");
            let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            test_support::file_times::set_file_mtime(&sub, old).expect("set time");
            let writable = fs::metadata(&sub).expect("stat").permissions();
            let mut read_only = writable.clone();
            read_only.set_readonly(mode_differs);
            fs::set_permissions(&sub, read_only).expect("read-only");
            let state = || {
                let found = fs::metadata(root.join("outside")).expect("stat outside");
                (
                    found.modified().expect("time"),
                    found.permissions().readonly(),
                )
            };
            let before = state();

            let output = run(root, &args);

            let stderr = String::from_utf8_lossy(&output.stderr);
            let reported = stderr.lines().any(|line| {
                line.contains("failed to set permissions on ") && line.ends_with(REFUSED)
            });
            if state() != before || output.status.code() != Some(code) || reported != (code == 23) {
                wrong.push(format!(
                    "{link:?} {args:?}, mode differs {mode_differs}: {before:?}, {:?}, {output:?}",
                    state()
                ));
            }
            // A read-only directory cannot be removed with the fixture.
            fs::set_permissions(&sub, writable).expect("writable");
        }
    }
    report(wrong);
}

/// The destination is checked in whatever way it is spelled.
#[test]
fn each_spelling_of_the_destination_is_checked() {
    let mut wrong = Vec::new();
    let spellings = [
        "dest",
        "dest/",
        r"dest\",
        r"dest\.",
        r".\dest",
        "./dest/",
        r"src\..\dest",
        "DRIVEdest",
        "FULL",
        r"\\?\FULL",
        "DEST",
        "UPPER",
        ".",
    ];
    for spelling in spellings {
        for link in ["outside", "inside"] {
            let temp = fixture(Link::Relative);
            let root = temp.path();
            let dest = root.join("dest");
            if link == "inside" {
                fs::remove_dir(dest.join("sub")).expect("remove link");
                write(&dest.join("real").join("old"), "o");
                symlink_dir("real", dest.join("sub")).expect("symlink");
            }
            let full = dest.components().as_path().display().to_string();
            let operand = spelling
                .replace("DRIVE", full.get(..2).expect("drive"))
                .replace("FULL", &full)
                .replace("UPPER", &full.to_uppercase());
            let source = root.join("src").display().to_string() + "/";
            let directory = if spelling == "." { &dest } else { root };
            let options = if link == "inside" {
                "-rK"
            } else {
                "-rK --delete"
            };
            let args: Vec<&str> = options.split(' ').chain([&*source, &*operand]).collect();
            let output = run(directory, &args);
            let (code, dir, want): (i32, _, &[&str]) = if link == "inside" {
                (0, "dest", &["real/", "real/n=n", "real/old=o", "sub@"])
            } else {
                (23, "outside", OUTSIDE)
            };
            let found = tree(&root.join(dir));
            if output.status.code() != Some(code) || found != want {
                wrong.push(format!(
                    "{operand}, link {link}: {dir} {found:?}, {output:?}"
                ));
            }
        }
    }
    report(wrong);
}

/// The destination and a directory above it given by their short names. The
/// test needs a volume that has short names and fails on one that has none.
#[test]
fn a_short_name_of_the_destination_is_checked() {
    let long = "destination with a long name";
    let short = "DESTIN~1";
    let mut wrong = Vec::new();
    for link in ["outside", "inside"] {
        for spelling in ["LONG", "SHORT", r"FULL\LONG", r"FULL\SHORT", r"TRUE\SHORT"] {
            let temp = fixture(Link::Relative);
            let root = temp.path();
            let dest = root.join(long);
            fs::rename(root.join("dest"), &dest).expect("rename dest");
            if !root.join(short).exists() {
                let set = Command::new("fsutil")
                    .args(["file", "setshortname"])
                    .arg(&dest)
                    .arg(short)
                    .output()
                    .expect("run fsutil");
                assert!(
                    root.join(short).exists(),
                    "this test needs a volume with short names: {set:?}"
                );
            }
            let (options, code, dir, want): (&[&str], i32, _, &[&str]) = if link == "inside" {
                fs::remove_dir(dest.join("sub")).expect("remove link");
                write(&dest.join("real").join("old"), "o");
                symlink_dir("real", dest.join("sub")).expect("symlink");
                let want = &["real/", "real/n=n", "real/old=o", "sub@"];
                (&["-rK"], 0, long, want)
            } else {
                (&["-rK", "--delete"], 23, "outside", OUTSIDE)
            };
            // The long form of every name, such as `runneradmin` for `RUNNER~1`.
            let canonical = fs::canonicalize(root).expect("canonicalize");
            let operand = spelling
                .replace("LONG", long)
                .replace("SHORT", short)
                .replace("FULL", &root.display().to_string())
                .replace("TRUE", &canonical.display().to_string());
            let args = [options, &["src/", &operand]].concat();
            let output = run(root, &args);
            let found = tree(&root.join(dir));
            if output.status.code() != Some(code) || found != want {
                wrong.push(format!(
                    "{operand}, link {link}: {dir} {found:?}, {output:?}"
                ));
            }
        }
    }
    report(wrong);
}

/// The links that rsync follows still work: one that stays below the
/// destination, any link with `--insecure-links`, and links in the
/// destination argument itself.
#[test]
fn links_that_may_be_followed_are_followed() {
    let mut wrong = Vec::new();
    let mut expect = |row: &str, root: &Path, args: &[&str], dir: &str, want: &[&str]| {
        let output = run(root, args);
        let found = tree(&root.join(dir));
        if !output.status.success() || found != want {
            wrong.push(format!("{row}: {dir} is {found:?}, {output:?}"));
        }
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(&root.join("src").join("sub").join("n"), "n");
    write(&root.join("dest").join("real").join("old"), "o");
    symlink_dir("real", root.join("dest").join("sub")).expect("symlink");
    let inside = ["real/", "real/n=n", "real/old=o", "sub@"];
    let args = ["-rK", "src/", "dest/"];
    expect("link inside", root, &args, "dest", &inside);

    for link in LINKS {
        let temp = fixture(link);
        let args = ["-rK", "--delete", "--insecure-links", "src/", "dest/"];
        let row = format!("--insecure-links, {link:?}");
        expect(&row, temp.path(), &args, "outside", &["n=n"]);
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    write(&root.join("src").join("sub").join("n"), "n");
    write(&root.join("real").join("sub").join("old"), "o");
    symlink_dir(root.join("real"), root.join("dest")).expect("symlink");
    symlink_dir(root, root.join("up")).expect("symlink");
    for dest in ["dest/", "up/real/", "up/dest/"] {
        fs::remove_file(root.join("real").join("sub").join("n")).ok();
        write(&root.join("real").join("sub").join("old"), "o");
        let args = ["-rK", "--delete", "src/", dest];
        expect(dest, root, &args, "real", &["sub/", "sub/n=n"]);
    }
    report(wrong);
}

/// A parent directory of a source path that exists only behind the link is a
/// new directory: its row says so, `mkdir` is the one error, and no attribute
/// of the directory outside is touched or reported. A row that called it
/// existing would tell the user that the parent is in the destination.
///
/// upstream: generator.c:1873-1887.
#[test]
fn a_parent_directory_behind_the_link_is_not_an_existing_one() {
    let mut wrong = Vec::new();
    for link in LINKS {
        let temp = fixture(link);
        let root = temp.path();
        write(&root.join("src").join("sub").join("od").join("x"), "x");
        let parent = root.join("src").join("sub").join("od");
        let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        test_support::file_times::set_file_mtime(&parent, old).expect("set time");
        let time = || {
            let found = fs::metadata(root.join("outside").join("od")).expect("stat outside");
            found.modified().expect("time")
        };
        let before = time();

        let output = run(root, &["-rtRKi", "src/./sub/od/x", "dest/"]);

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let refusals = stderr.lines().filter(|line| line.ends_with(REFUSED));
        let refusals: Vec<&str> = refusals.collect();
        if output.status.code() != Some(23)
            || !stdout.lines().any(|row| row == "cd+++++++++ sub/od/")
            || refusals.len() != 1
            || !refusals[0].contains(MKDIR)
            || time() != before
            || tree(&root.join("outside")) != OUTSIDE
        {
            wrong.push(format!("{link:?}: {output:?}"));
        }
    }
    report(wrong);
}

/// Without `--keep-dirlinks` a directory of the source replaces a link of its
/// name, wherever the link leads. Nothing behind it is touched.
///
/// upstream: generator.c:2300-2303 - `delete_item(.., DEL_FOR_DIR)`.
#[test]
fn a_directory_replaces_a_link_to_a_directory() {
    let mut wrong = Vec::new();
    for link in LINKS {
        for options in [
            &["-r"][..],
            &["-rlt", "--delete"],
            &["-r", "--delay-updates"],
        ] {
            let temp = fixture(link);
            let output = run(temp.path(), &[options, &["src/", "dest/"]].concat());
            let dest = tree(&temp.path().join("dest"));
            let outside = tree(&temp.path().join("outside"));
            if dest != ["sub/", "sub/n=n"] || outside != OUTSIDE || output.status.code() != Some(0)
            {
                wrong.push(format!(
                    "{link:?} {options:?}: {dest:?} {outside:?} {output:?}"
                ));
            }
        }
    }
    report(wrong);
}

/// A link of the user in place of a file is replaced by the file, also when the
/// file would be updated where it is. What the link leads to stays as it is.
///
/// upstream: generator.c:2189-2194 - an entry that is no regular file is removed
/// and the file counts as new.
#[test]
fn a_file_replaces_a_link_and_is_delivered() {
    let targets = [
        ("a file in the destination", "kept"),
        ("a file outside", r"..\outside\old"),
        ("nothing", "none"),
    ];
    let mut wrong = Vec::new();
    for (what, target) in targets {
        for options in [
            &["-t"][..],
            &["--inplace"],
            &["--append"],
            &["--append-verify"],
            &["--no-whole-file"],
            &["--inplace", "--no-whole-file"],
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            write(&root.join("src").join("f"), "the new content");
            write(&root.join("dest").join("kept"), "k");
            write(&root.join("outside").join("old"), "o");
            symlink_file(target, root.join("dest").join("f")).expect("link");
            let output = run(root, &[&["-r"], options, &["src/", "dest/"]].concat());
            let dest = tree(&root.join("dest"));
            let outside = tree(&root.join("outside"));
            if dest != ["f=the new content", "kept=k"]
                || outside != ["old=o"]
                || output.status.code() != Some(0)
            {
                wrong.push(format!(
                    "{what} {options:?}: {dest:?} {outside:?} {output:?}"
                ));
            }
        }
    }
    report(wrong);
}

/// The copy holds the directory of the current entry open. That must not keep
/// the run itself from removing or replacing it, or one above it. The rows were
/// measured with rsync 3.5.2 on Linux.
#[test]
fn the_run_may_remove_and_replace_what_it_holds() {
    let replaced: &[&str] = &["d/", "d/f=new", "file=new"];
    let rows: [(&[&str], &[&str]); 5] = [
        (&["--delete"], replaced),
        (&["--delete", "--delay-updates"], replaced),
        (&["--delete-after"], replaced),
        (
            &["--force"],
            &[
                "d/",
                "d/extra/",
                "d/extra/deep/",
                "d/extra/deep/y=extra",
                "d/f=new",
                "file=new",
            ],
        ),
        (
            &["--delete", "--backup", "--backup-dir=bak"],
            &[
                "bak/",
                "bak/d/",
                "bak/d/extra/",
                "bak/d/extra/deep/",
                "bak/d/extra/deep/y=extra",
                "bak/d/f=older",
                "bak/file/",
                "bak/file/in/",
                "bak/file/in/x=old",
                "d/",
                "d/f=new",
                "file=new",
            ],
        ),
    ];
    let mut wrong = Vec::new();
    for (options, expected) in rows {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        for (path, content) in [
            (r"src\d\f", "new"),
            (r"src\file", "new"),
            (r"dest\d\f", "older"),
            (r"dest\d\extra\deep\y", "extra"),
            (r"dest\file\in\x", "old"),
        ] {
            write(&root.join(path), content);
        }
        let output = run(root, &[&["-r"], options, &["src/", "dest/"]].concat());
        let dest = tree(&root.join("dest"));
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        if dest != expected || output.status.code() != Some(0) {
            wrong.push(format!("{options:?}: {dest:?} {output:?}"));
        }
    }
    report(wrong);
}

/// What is mounted at `dest/sub`. Only `Folder` may be combined with
/// `--delete`: the other two lead to the root of the drive that holds the
/// temporary directory, and a fault would delete what is there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mount {
    /// By `mountvol`, which needs an administrator, as the CI user is.
    Real,
    /// The same by hand, as any user can do it.
    Volume,
    /// By hand, to the folder `outside` on the volume.
    Folder,
}

const MOUNTS: [Mount; 3] = [Mount::Real, Mount::Volume, Mount::Folder];

impl Mount {
    /// Makes `dest/sub` and returns the directory behind it.
    fn make(self, root: &Path) -> std::path::PathBuf {
        let sub = root.join("dest").join("sub");
        fs::create_dir_all(&sub).expect("sub");
        let outside = std::path::absolute(root.join("outside")).expect("full path");
        let mut names = outside.components();
        let drive = names.next().expect("drive").as_os_str().to_string_lossy();
        let drive = format!(r"{drive}\");
        names.next();
        let mountvol = |arguments: &[&std::ffi::OsStr]| {
            let output = Command::new("mountvol")
                .args(arguments)
                .output()
                .expect("run mountvol");
            assert!(output.status.success(), "{arguments:?}: {output:?}");
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        let volume = mountvol(&[drive.as_ref(), "/L".as_ref()]);
        let by_hand = |target: &str| {
            fast_io::test_mounts::mount_by_hand(&sub, target).expect("mount");
        };
        match self {
            Self::Real => {
                mountvol(&[sub.as_os_str(), volume.as_ref()]);
                drive.into()
            }
            Self::Volume => {
                by_hand(&volume);
                drive.into()
            }
            Self::Folder => {
                by_hand(&format!("{volume}{}", names.as_path().display()));
                outside
            }
        }
    }
}

/// Runs one row with a mounted `dest/sub`. `source` is the file to copy; `NAME`
/// in it becomes a name that is not used elsewhere on the drive. Returns what is
/// wrong with it, if anything: `code` is the exit code, and `arrives` tells
/// whether the file has to be behind the mount.
fn mounted_row(
    mount: Mount,
    source: &str,
    args: &[&str],
    code: i32,
    arrives: bool,
) -> Option<String> {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let name = root.file_name().expect("name").to_string_lossy();
    let name = format!("oc-rsync-{name}");
    write(&root.join(source.replace("NAME", &name)), "n");
    write(&root.join("outside").join("old"), "o");
    let behind = mount.make(root);

    let output = run(root, args);

    let arrived = behind.join(&name).exists();
    if arrived {
        fs::remove_file(behind.join(&name)).expect("clear the drive");
    }
    let kept = fs::symlink_metadata(root.join("dest").join("sub"));
    let kept = kept.is_ok_and(|found| found.is_symlink());
    let old = root.join("outside").join("old").exists();
    let deletes_inside = arrives && args.contains(&"--delete");
    let right = kept
        && arrived == arrives
        && old != deletes_inside
        && output.status.code() == Some(code);
    (!right).then(|| {
        format!(
            "{mount:?} {source} {args:?}: mounted {kept}, arrived {arrived}, old {old}, {output:?}"
        )
    })
}

/// A copy neither enters a mounted folder below the destination nor removes it,
/// for a directory or a file of that name and for none. Any user can make such a
/// folder, so entering it could lead an administrator's copy to another volume.
/// Without the mount the files would land on the wrong volume with exit 0.
///
/// That is stricter than rsync, which enters it. The rows of a junction are in
/// the tests above.
#[test]
fn a_mounted_folder_is_neither_entered_nor_removed() {
    let whole: [&str; 2] = ["src/", "dest/"];
    let rows: [(&str, &[&str]); 6] = [
        ("src/sub/NAME", &["-r"]),
        ("src/sub/NAME", &["-rK"]),
        ("src/sub/NAME", &["-rltK"]),
        ("src/sub/NAME", &["-rb"]),
        ("src/sub/NAME", &["-r", "--force"]),
        ("src/sub", &["-r"]),
    ];
    let mut wrong = Vec::new();
    for mount in MOUNTS {
        for (source, options) in rows {
            let args = [options, &whole].concat();
            wrong.extend(mounted_row(mount, source, &args, 23, false));
        }
        for options in ["-rR", "-rRK"] {
            let args = [options, "src/./sub", "dest/"];
            wrong.extend(mounted_row(mount, "src/sub/NAME", &args, 23, false));
        }
    }
    for source in ["src/sub/NAME", "src/sub", "src/other"] {
        for options in [
            &["-r", "--delete"][..],
            &["-rK", "--delete"],
            &["-r", "--delete-delay"],
            &["-r", "--delete", "--force"],
            &["-r", "--delete", "--backup"],
        ] {
            let args = [options, &whole].concat();
            wrong.extend(mounted_row(Mount::Folder, source, &args, 23, false));
        }
    }
    report(wrong);
}

/// `--insecure-links` enters it as rsync does, also without `--keep-dirlinks`,
/// and still does not remove it.
#[test]
fn a_mounted_folder_is_entered_with_insecure_links() {
    let mut wrong = Vec::new();
    for options in ["-r", "-rK"] {
        for mount in MOUNTS {
            let args = [options, "--insecure-links", "src/", "dest/"];
            wrong.extend(mounted_row(mount, "src/sub/NAME", &args, 0, true));
        }
        let args = [options, "--insecure-links", "--delete", "src/", "dest/"];
        wrong.extend(mounted_row(Mount::Folder, "src/sub/NAME", &args, 0, true));
        wrong.extend(mounted_row(Mount::Folder, "src/other", &args, 23, false));
    }
    report(wrong);
}
