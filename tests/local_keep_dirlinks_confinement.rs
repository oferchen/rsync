//! A destination symlink that `--keep-dirlinks` follows out of the destination
//! never lets a local copy create, replace or remove anything behind it.
//!
//! upstream: generator.c:1782-1783 recv_generator() stats the destination with
//! `gen_entry_stat()`, which resolves the parent through `ds_descend()`
//! (syscall.c:3103-3177). A symlink that leaves the tree refuses with `ELOOP`.
//! The entry then counts as missing and the step that creates it fails through
//! the same walk: `symlink %s -> "%s" failed`, `mknod %s failed`,
//! `recv_generator: failed to stat %s` or `recv_generator: mkdir %s failed`.
//! The run goes on and exits 23. Every expected line and exit code here was
//! measured with rsync 3.5.2.

#![cfg(unix)]

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use filetime::FileTime;
use tempfile::TempDir;
use test_support::file_times::set_file_mtime;

const SKIPPING: &str = "*** Skipping any contents from this failed directory ***";

/// 2001-09-09T01:46:40Z, so that a changed time cannot be missed.
const OLD: i64 = 1_000_000_000;

/// The C library's text for `errno`, which differs between glibc and musl.
fn errno_text(errno: i32) -> String {
    logging::upstream_errno_text(&io::Error::from_raw_os_error(errno))
}

/// `src/`, `out/` and `dst/` with `dst/sub -> ../out`, a link that leaves the
/// destination. `src/z` sorts after everything below `src/sub`.
struct Fixture {
    dir: TempDir,
}

struct Outcome {
    code: Option<i32>,
    stderr: Vec<String>,
    stdout: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["src/sub", "out", "dst"] {
            fs::create_dir_all(dir.path().join(name)).expect("mkdir");
        }
        fs::write(dir.path().join("src/z"), "z").expect("write z");
        symlink("../out", dir.path().join("dst/sub")).expect("symlink sub");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    fn run(&self, args: &[&str]) -> Outcome {
        let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .expect("run oc-rsync");
        Outcome {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr)
                .lines()
                .map(str::to_owned)
                .collect(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        }
    }

    /// Everything below `out/`: name, type and mode, time, content or target.
    fn outside(&self) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
            for entry in fs::read_dir(dir).expect("read outside") {
                let path = entry.expect("entry").path();
                let meta = fs::symlink_metadata(&path).expect("lstat");
                let text = if meta.is_symlink() {
                    format!("-> {}", fs::read_link(&path).expect("readlink").display())
                } else if meta.is_file() {
                    fs::read_to_string(&path).expect("read")
                } else {
                    String::new()
                };
                found.push(format!(
                    "{} {:o} {} {text}",
                    path.strip_prefix(root).expect("below out").display(),
                    meta.mode(),
                    meta.mtime(),
                ));
                if meta.is_dir() {
                    walk(root, &path, found);
                }
            }
        }
        let root = self.path("out");
        let mut found = Vec::new();
        walk(&root, &root, &mut found);
        found.sort();
        found
    }
}

impl Outcome {
    /// The lines before the exit trailer.
    fn messages(&self) -> Vec<&str> {
        self.stderr
            .iter()
            .map(String::as_str)
            .filter(|line| !line.contains("error: some files/attrs were not transferred"))
            .collect()
    }

    /// Asserts the exit code and the message lines. An expected line is
    /// `HEAD|TAIL`, because the full path of the fixture stands between the two.
    fn expect(&self, code: i32, lines: &[&str], case: &str) {
        let messages = self.messages();
        let matches = messages.len() == lines.len()
            && messages.iter().zip(lines).all(|(message, line)| {
                let (head, tail) = line.split_once('|').unwrap_or((line, ""));
                message.starts_with(head) && message.ends_with(tail)
            });
        assert!(
            matches,
            "{case}: expected {lines:#?}, got {:#?}",
            self.stderr
        );
        assert_eq!(self.code, Some(code), "{case}: {:#?}", self.stderr);
    }
}

fn refused(what: &str, name: &str) -> String {
    let refused = errno_text(libc::ELOOP);
    format!("rsync: [generator] {what} \"|{name} failed: {refused}")
}

fn unexamined(name: &str) -> String {
    let refused = errno_text(libc::ELOOP);
    format!("rsync: [generator] recv_generator: failed to stat \"|{name}\": {refused}")
}

fn as_strs(lines: &[String]) -> Vec<&str> {
    lines.iter().map(String::as_str).collect()
}

/// The entry kinds a normal user can create, with 3.5.2's message for `sub/e`.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Symlink,
    Fifo,
    Socket,
}

const KINDS: [Kind; 3] = [Kind::Symlink, Kind::Fifo, Kind::Socket];

impl Kind {
    fn make(self, path: &Path) {
        match self {
            Self::Symlink => symlink("t", path).expect("symlink"),
            Self::Fifo => {
                let status = Command::new("mkfifo").arg(path).status().expect("mkfifo");
                assert!(status.success(), "mkfifo failed");
            }
            Self::Socket => drop(UnixListener::bind(path).expect("bind socket")),
        }
    }

    fn refusal(self, name: &str) -> String {
        match self {
            Self::Symlink => refused("symlink", &format!("{name}\" -> \"t\"")),
            Self::Fifo | Self::Socket => refused("mknod", &format!("{name}\"")),
        }
    }
}

/// What stands outside at the entry's name before the run.
#[derive(Clone, Copy, Debug)]
enum Outside {
    Nothing,
    File,
    Directory,
    SameKind,
}

const OUTSIDES: [Outside; 4] = [
    Outside::Nothing,
    Outside::File,
    Outside::Directory,
    Outside::SameKind,
];

fn special_fixture(kind: Kind, outside: Outside) -> Fixture {
    let fixture = Fixture::new();
    kind.make(&fixture.path("src/sub/e"));
    match outside {
        Outside::Nothing => {}
        Outside::File => fixture.write("out/e", "keep"),
        Outside::Directory => fixture.write("out/e/in", "keep"),
        Outside::SameKind => kind.make(&fixture.path("out/e")),
    }
    fixture
}

#[test]
fn an_entry_behind_a_leaving_link_is_refused_and_the_run_goes_on() {
    for kind in KINDS {
        for outside in OUTSIDES {
            let case = format!("{kind:?} over {outside:?}");
            let fixture = special_fixture(kind, outside);
            let before = fixture.outside();

            let outcome = fixture.run(&["-aK", "src/", "dst/"]);

            assert_eq!(fixture.outside(), before, "{case}: changed outside");
            outcome.expect(23, &[&kind.refusal("/dst/sub/e")], &case);
            assert!(fixture.path("dst/z").is_file(), "{case}: z not copied");
        }
    }
}

/// None of these turns the refusal into a skip, a removal or a backup. The
/// source stays with `--remove-source-files`, as nothing was delivered.
#[test]
fn no_option_acts_on_the_entry_outside() {
    let options: [&[&str]; 11] = [
        &["--existing"],
        &["--ignore-existing"],
        &["--update"],
        &["--delete"],
        &["--force"],
        &["--backup"],
        &["--backup", "--backup-dir=../bak"],
        &["--delay-updates"],
        &["--remove-source-files"],
        &["--copy-dest=../alt"],
        &["--link-dest=../alt"],
    ];
    for kind in KINDS {
        for option in options {
            let case = format!("{kind:?} {option:?}");
            let fixture = special_fixture(kind, Outside::File);
            fs::create_dir_all(fixture.path("alt/sub")).expect("mkdir alt");
            kind.make(&fixture.path("alt/sub/e"));
            let before = fixture.outside();

            let args = [&["-aK"], option, &["src/", "dst/"]].concat();
            let outcome = fixture.run(&args);

            assert_eq!(fixture.outside(), before, "{case}: changed outside");
            outcome.expect(23, &[&kind.refusal("/dst/sub/e")], &case);
            assert!(
                fs::symlink_metadata(fixture.path("src/sub/e")).is_ok(),
                "{case}: source removed"
            );
        }
    }
}

/// Nothing is created in these runs, so nothing fails.
#[test]
fn a_run_that_creates_nothing_reports_nothing() {
    for kind in KINDS {
        let fixture = special_fixture(kind, Outside::File);
        let outcome = fixture.run(&["-aKn", "src/", "dst/"]);
        outcome.expect(0, &[], &format!("{kind:?} -n"));
    }

    let fixture = special_fixture(Kind::Symlink, Outside::Nothing);
    fs::create_dir_all(fixture.path("alt/sub")).expect("mkdir alt");
    symlink("t", fixture.path("alt/sub/e")).expect("symlink alt");
    let outcome = fixture.run(&["-aK", "--compare-dest=../alt", "src/", "dst/"]);
    outcome.expect(0, &[], "--compare-dest with the same symlink");
    assert!(fixture.outside().is_empty(), "created outside");
}

/// upstream: hlink.c:486-487 - a later name of a group fails to link first,
/// then fails to be created.
#[test]
fn a_later_name_of_a_group_reports_the_link_and_the_creation() {
    for kind in [Kind::Symlink, Kind::Fifo] {
        let fixture = Fixture::new();
        kind.make(&fixture.path("src/a"));
        let linked = Command::new("ln")
            .arg("-P")
            .args([fixture.path("src/a"), fixture.path("src/sub/e")])
            .status()
            .expect("ln");
        assert!(linked.success(), "ln -P failed");

        let outcome = fixture.run(&["-aHK", "src/", "dst/"]);

        assert!(fixture.outside().is_empty(), "{kind:?}: created outside");
        let link = refused("link", "/dst/sub/e\" => a");
        outcome.expect(
            23,
            &[&link, &kind.refusal("/dst/sub/e")],
            &format!("{kind:?} -H"),
        );
    }
}

#[test]
fn insecure_links_and_a_link_inside_are_followed() {
    for kind in KINDS {
        let fixture = special_fixture(kind, Outside::File);
        let outcome = fixture.run(&["-aK", "--insecure-links", "src/", "dst/"]);
        outcome.expect(0, &[], &format!("{kind:?} --insecure-links"));
        let created = fs::symlink_metadata(fixture.path("out/e")).expect("out/e");
        assert!(!created.is_file(), "{kind:?}: out/e was not replaced");

        let fixture = special_fixture(kind, Outside::Nothing);
        fs::remove_file(fixture.path("dst/sub")).expect("unlink sub");
        fs::create_dir(fixture.path("dst/real")).expect("mkdir real");
        symlink("real", fixture.path("dst/sub")).expect("symlink inside");
        let outcome = fixture.run(&["-aK", "src/", "dst/"]);
        outcome.expect(0, &[], &format!("{kind:?} inside"));
        assert!(
            fs::symlink_metadata(fixture.path("dst/real/e")).is_ok(),
            "{kind:?}: not created behind the inner link"
        );
    }
}

/// `--checksum` looks a directory's files up in advance and copies from that
/// result, so the lookup in advance has to refuse too.
#[test]
fn checksum_mode_does_not_write_or_back_up_a_file_outside() {
    let options: [&[&str]; 5] = [
        &["-aK"],
        &["-acK"],
        &["-acK", "--inplace"],
        &["-acK", "--no-whole-file"],
        &["-acK", "--backup"],
    ];
    for option in options {
        let case = format!("{option:?}");
        let fixture = Fixture::new();
        fixture.write("src/sub/f", "new");
        fixture.write("out/f", "old");
        let before = fixture.outside();

        let outcome = fixture.run(&[option, &["src/", "dst/"]].concat());

        assert_eq!(fixture.outside(), before, "{case}: changed outside");
        outcome.expect(23, &[&unexamined("/dst/sub/f")], &case);
        assert!(fixture.path("dst/z").is_file(), "{case}: z not copied");
    }
}

/// What stands outside at `new`, the parent directory of the listed entries.
#[derive(Clone, Copy, Debug)]
enum Parent {
    Missing,
    File,
    Directory,
}

const PARENTS: [Parent; 3] = [Parent::Missing, Parent::File, Parent::Directory];

fn parent_fixture(parent: Parent) -> Fixture {
    let fixture = Fixture::new();
    fixture.write("src/sub/new/f", "new");
    fixture.write("src/sub/new/g", "new");
    symlink("t", fixture.path("src/sub/new/l")).expect("symlink l");
    Kind::Fifo.make(&fixture.path("src/sub/new/p"));
    fixture.write("src/sub/new/d/h", "new");
    fixture.write("list", "sub/new/f\nsub/new/g\nsub/new/l\nsub/new/p\nz\n");
    let new = fixture.path("out/new");
    match parent {
        Parent::Missing => {}
        Parent::File => fixture.write("out/new", "keep"),
        Parent::Directory => {
            fs::create_dir(&new).expect("mkdir new");
            fs::set_permissions(&new, fs::Permissions::from_mode(0o700)).expect("chmod new");
            set_file_mtime(&new, FileTime::from_unix_time(OLD, 0)).expect("utimes new");
        }
    }
    fixture
}

const OPERANDS: [&str; 7] = [
    "src/./sub/new/f",
    "src/./sub/new/g",
    "src/./sub/new/l",
    "src/./sub/new/p",
    "src/./sub/new/d",
    "src/./z",
    "dst/",
];

/// upstream: generator.c:1873-1887 - the implied directory `sub/new` is one
/// entry; its failed `mkdir` is reported once and drops what lies below it.
#[test]
fn a_parent_directory_is_not_created_or_replaced_outside() {
    let mkdir = refused("recv_generator: mkdir", "/dst/sub/new\"");
    let options: [&[&str]; 6] = [
        &["-aRK"],
        &["-acRK"],
        &["-aRK", "--delete"],
        &["-aRK", "--force"],
        &["-aRK", "--mkpath"],
        &["-aRK", "--existing"],
    ];
    for parent in PARENTS {
        for option in options {
            let case = format!("{parent:?} {option:?}");
            let fixture = parent_fixture(parent);
            let before = fixture.outside();

            let outcome = fixture.run(&[option, &OPERANDS].concat());

            assert_eq!(fixture.outside(), before, "{case}: changed outside");
            outcome.expect(23, &[&mkdir, SKIPPING], &case);
            assert_eq!(
                fixture.path("dst/z").is_file(),
                !option.contains(&"--existing"),
                "{case}: z"
            );
        }

        let case = format!("{parent:?} --files-from");
        let fixture = parent_fixture(parent);
        let before = fixture.outside();
        let outcome = fixture.run(&["-aK", "--files-from=list", "src/", "dst/"]);
        assert_eq!(fixture.outside(), before, "{case}: changed outside");
        outcome.expect(23, &[&mkdir, SKIPPING], &case);
        assert!(fixture.path("dst/z").is_file(), "{case}: z not copied");

        let case = format!("{parent:?} -n");
        let fixture = parent_fixture(parent);
        let outcome = fixture.run(&[&["-aRKni"][..], &OPERANDS].concat());
        outcome.expect(0, &[], &case);
        assert!(
            outcome.stdout.contains("cL+++++++++ sub/new/l -> t"),
            "{case}: {}",
            outcome.stdout
        );
        assert!(
            outcome
                .stdout
                .lines()
                .any(|line| line == "cd+++++++++ sub/new/"),
            "{case}: no row for the new directory `sub/new/`: {}",
            outcome.stdout
        );
    }
}

/// upstream: generator.c:1757-1763 - without implied directories the parent is
/// made on demand for the first entry in it, and every entry fails by itself.
#[test]
fn without_implied_directories_every_entry_is_reported() {
    let expected = [
        refused("recv_generator: mkdir", "/dst/sub/new\""),
        unexamined("/dst/sub/new/f"),
        unexamined("/dst/sub/new/g"),
        Kind::Symlink.refusal("/dst/sub/new/l"),
        Kind::Fifo.refusal("/dst/sub/new/p"),
        refused("recv_generator: mkdir", "/dst/sub/new/d\""),
        SKIPPING.to_owned(),
    ];
    for parent in PARENTS {
        for options in [&["-aRK"][..], &["-aR"], &["-aRK", "--existing"]] {
            let case = format!("{parent:?} {options:?}");
            let fixture = parent_fixture(parent);
            let before = fixture.outside();

            let args = [options, &["--no-implied-dirs"], &OPERANDS].concat();
            let outcome = fixture.run(&args);

            assert_eq!(fixture.outside(), before, "{case}: changed outside");
            outcome.expect(23, &as_strs(&expected), &case);
            assert_eq!(
                fixture.path("dst/z").is_file(),
                !options.contains(&"--existing"),
                "{case}: z"
            );
        }
    }
}

/// upstream: flist.c:519-524 link_stat() - a link that leads nowhere is not a
/// directory, so `--keep-dirlinks` replaces it like any other obstruction.
#[test]
fn a_dangling_link_in_a_parents_place_is_replaced() {
    let fixture = parent_fixture(Parent::Missing);
    fs::remove_file(fixture.path("dst/sub")).expect("unlink sub");
    symlink("nowhere", fixture.path("dst/sub")).expect("symlink nowhere");

    let outcome = fixture.run(&[&["-aRK"][..], &OPERANDS].concat());

    outcome.expect(0, &[], "dangling");
    let copied = fs::read_to_string(fixture.path("dst/sub/new/f")).expect("dst/sub/new/f");
    assert_eq!(copied, "new");
}

/// Without implied directories a dangling link stays. upstream: util1.c:241-251
/// make_path() takes the link for an existing directory and reports nothing, so
/// the first failure is the one of the entry itself.
#[test]
fn without_implied_directories_a_dangling_link_stays() {
    let missing = errno_text(libc::ENOENT);
    let mkstemp = "mkstemp \"|/dst/sub/.f.XXXXXX\" failed: ";
    let open = "open \"|/dst/sub/f\" failed: ";
    let rename = "rename \"|/tmp/f.XXXXXX\" -> \"sub/f\": ";
    let cases: [(&[&str], &str); 6] = [
        (&[], mkstemp),
        (&["--partial"], mkstemp),
        (&["--delay-updates"], mkstemp),
        (&["--inplace"], open),
        (&["--append"], open),
        (&["--temp-dir=../tmp"], rename),
    ];
    for (options, failure) in cases {
        let fixture = Fixture::new();
        fixture.write("src/sub/f", "new");
        fs::create_dir(fixture.path("tmp")).expect("create tmp");
        symlink("t", fixture.path("src/sub/l")).expect("symlink l");
        fs::remove_file(fixture.path("dst/sub")).expect("unlink sub");
        symlink("nowhere", fixture.path("dst/sub")).expect("symlink nowhere");

        let operands = ["src/./sub/f", "src/./sub/l", "dst/"];
        let outcome =
            fixture.run(&[&["-rlRK", "--no-implied-dirs"][..], options, &operands].concat());

        let file = format!("rsync: [receiver] {failure}{missing}");
        let link = format!("rsync: [generator] symlink \"|/dst/sub/l\" -> \"t\" failed: {missing}");
        let mut messages = outcome.messages();
        messages.sort_unstable();
        assert_eq!(outcome.code, Some(23), "{options:?}: {:#?}", outcome.stderr);
        assert_eq!(messages.len(), 2, "{options:?}: {messages:#?}");
        for (message, line) in messages.iter().zip([&link, &file]) {
            let (head, tail) = line.split_once('|').expect("line");
            assert!(
                message.starts_with(head) && message.ends_with(tail),
                "{options:?}: {messages:#?}"
            );
        }
        let target = fs::read_link(fixture.path("dst/sub")).expect("dst/sub is still a link");
        assert_eq!(target, Path::new("nowhere"), "{options:?}");
        assert!(!fixture.path("dst/nowhere").exists(), "{options:?}");
        let left = fs::read_dir(fixture.path("tmp")).expect("read tmp").count();
        assert_eq!(left, 0, "{options:?}: left in the temp directory");
    }
}
