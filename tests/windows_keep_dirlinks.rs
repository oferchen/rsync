//! `--keep-dirlinks` and a directory link that leaves the destination, on
//! Windows.
//!
//! upstream: syscall.c:3103-3177 `ds_descend()` follows a relative link that
//! stays below the destination and refuses an absolute target and a rise above
//! it. Nothing behind a refused link may be written, renamed or deleted. The
//! rows were measured with rsync 3.5.2 on Linux, except that a backup is
//! refused here: 3.5.2 renames the outside file. A junction always has an
//! absolute target. The error number is Cygwin's for `ELOOP`.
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

/// Every way to write or replace an entry.
#[test]
fn nothing_is_written_behind_a_link_that_leaves_the_destination() {
    let whole: &[&str] = &["src/", "dest/"];
    let update = Extra::File("src/sub/old");
    let rows: [(Extra, &[&str], &[&str], &str); 18] = [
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

/// The linked directory itself keeps its time and its mode. rsync 3.5.2 says
/// nothing about the refused time and exits 0; the refused mode is an error.
#[test]
fn the_linked_directory_keeps_its_time_and_mode() {
    let mut wrong = Vec::new();
    for link in LINKS {
        for (args, code) in [
            (["-rtK", "src/", "dest/"], 0),
            (["-rpK", "src/", "dest/"], 23),
            (["-rtpK", "src/", "dest/"], 23),
        ] {
            let temp = fixture(link);
            let root = temp.path();
            let sub = root.join("src").join("sub");
            fs::remove_file(sub.join("n")).expect("remove n");
            let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            test_support::file_times::set_file_mtime(&sub, old).expect("set time");
            let mut permissions = fs::metadata(&sub).expect("stat").permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&sub, permissions.clone()).expect("read-only");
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
                    "{link:?} {args:?}: {before:?}, {:?}, {output:?}",
                    state()
                ));
            }
            // A read-only directory cannot be removed with the fixture.
            permissions.set_readonly(false);
            fs::set_permissions(&sub, permissions).expect("writable");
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
