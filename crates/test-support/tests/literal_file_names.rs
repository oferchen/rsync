//! A name that ends in a dot or a space is a name of its own.
//!
//! Win32 path functions drop dots and spaces at the end of a component, so
//! `victim.` can mean the file `victim`. Such a slip puts one file's data into
//! another, or deletes the wrong one. On NTFS both names can exist, and Cygwin
//! programs keep them apart: they use native paths, which are taken literally
//! (cygwin: path.cc get_nt_native_path()).
//!
//! Every test runs on all platforms and expects the same result. The fixture
//! is written and read through `\\?\` paths on Windows, which are literal too.
//!
//! To test the receiver alone, the source holds a harmless name and the
//! `rewrite-rsh` relay puts the special one into the file list. To test the
//! sender alone, the relay does the reverse. A local copy has both halves.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use filetime::FileTime;
use tempfile::TempDir;
use test_support::file_times::{mtime_of, set_file_mtime};
use test_support::{Deadlined, oc_rsync_bin, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);

/// The neighbour that must stay as it is.
const VICTIM: &str = "victim";
/// Stands in for `victim.` or `victim ` on the side that is not under test. It
/// has their length, sorts after `victim` as they do, and shares no prefix
/// with it (see rewrite-rsh).
const PLACEHOLDER: &str = "wwwwwww";
/// What the relay makes of a placeholder that only has to appear in the stream.
const CARRIED: &str = "wwwwwwx";

/// Same length, so that size alone never tells the two files apart.
const NEIGHBOUR: &str = "neighbour";
const DELIVERED: &str = "delivered";
const OLD: &str = "old";

/// The only entry of the tree of a directory that does not exist.
const MISSING: &str = "<no such directory>";

const NEIGHBOUR_TIME: i64 = 1_100_000_000;
const DELIVERED_TIME: i64 = 1_200_000_000;
const OLD_TIME: i64 = 1_050_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Push,
    Pull,
    Local,
}

const ROUTES: [Route; 3] = [Route::Push, Route::Pull, Route::Local];
const SPECIAL: [&str; 2] = ["victim.", "victim "];

/// File contents and modification time, or `None` for a directory.
type Tree = BTreeMap<String, Option<(String, i64)>>;

fn file(contents: &str, time: i64) -> Option<(String, i64)> {
    Some((contents.to_owned(), time))
}

fn tree<const N: usize>(entries: [(&str, Option<(String, i64)>); N]) -> Tree {
    entries
        .into_iter()
        .map(|(name, entry)| (name.to_owned(), entry))
        .collect()
}

/// A temporary directory with `src` and `dest`. Commands run inside it.
struct Fixture {
    _temp: TempDir,
    /// Literal: on Windows a `\\?\` path, which `canonicalize` returns.
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let fixture = Self { _temp: temp, root };
        fixture.dir("src");
        fixture.dir("dest");
        fixture
    }

    fn dir(&self, name: &str) {
        fs::create_dir_all(self.root.join(name)).expect("create fixture directory");
    }

    fn write(&self, name: &str, contents: &str, time: i64) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(&path, contents).expect("write fixture file");
        set_file_mtime(&path, FileTime::from_unix_time(time, 0)).expect("set fixture time");
    }

    /// A directory next to `src` and `dest` that no copy may touch.
    fn write_bystander(&self) {
        self.write("bystander/f", OLD, OLD_TIME);
        self.write("bystander/sub/x", OLD, OLD_TIME);
    }

    /// A missing directory is a result of its own, not the same as an empty one.
    fn tree(&self, name: &str) -> Tree {
        let base = self.root.join(name);
        let mut found = Tree::new();
        if fs::symlink_metadata(&base).is_err() {
            found.insert(MISSING.to_owned(), None);
            return found;
        }
        walk(&base, &base, &mut found);
        found
    }

    /// The root as a user writes it, without `\\?\`.
    fn plain_root(&self) -> &str {
        let text = self.root.to_str().expect("UTF-8 tempdir");
        text.strip_prefix(r"\\?\").unwrap_or(text)
    }

    /// `name` below the root as a command-line argument.
    fn arg(&self, name: &str) -> String {
        format!("{}/{name}", slashed(self.plain_root()))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(oc_rsync_bin());
        command.current_dir(self.plain_root()).args(args);
        command
    }

    /// Copies `src` to `dest`. On a push or pull the relay replaces `from` in
    /// the file list by `to`; a local copy has no stream to change.
    fn copy(&self, route: Route, args: &[&str], src: &str, dest: &str, relay: Relay) -> Outcome {
        run(self.copy_command(route, args, src, dest, relay))
    }

    fn copy_command(
        &self,
        route: Route,
        args: &[&str],
        src: &str,
        dest: &str,
        relay: Relay,
    ) -> Command {
        let mut command = self.command(&["-rt"]);
        command.args(args);
        if route == Route::Local {
            command.args([src, dest]);
        } else {
            let oc_rsync = oc_rsync_bin();
            command
                // The relay needs fixed bytes before the file list.
                .args([
                    "--no-inc-recursive",
                    "--protocol=31",
                    "--checksum-seed=1",
                    "-e",
                ])
                .arg(slashed(env!("CARGO_BIN_EXE_rewrite-rsh")))
                .arg(format!(
                    "--rsync-path={}",
                    slashed(oc_rsync.to_str().expect("UTF-8 binary path"))
                ))
                .env("OC_REWRITE_FROM", relay.from)
                .env("OC_REWRITE_TO", relay.to);
            if route == Route::Push {
                command
                    .env("OC_REWRITE_DIR", "c2s")
                    .args([src, &format!("host:{dest}")]);
            } else {
                command
                    .env("OC_REWRITE_DIR", "s2c")
                    .args([&format!("host:{src}"), dest]);
            }
        }
        command
    }
}

#[derive(Clone, Copy)]
struct Relay<'a> {
    from: &'a str,
    to: &'a str,
}

/// For a copy whose names need no change. The source holds a `PLACEHOLDER`
/// file, because the relay fails when it found nothing to replace.
const CARRIER: Relay<'static> = Relay {
    from: PLACEHOLDER,
    to: CARRIED,
};

struct Outcome {
    code: i32,
    stderr: String,
}

fn run(mut command: Command) -> Outcome {
    let Deadlined::Finished { status, stderr, .. } =
        run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
    else {
        panic!("the transfer stalled: {command:?}");
    };
    Outcome {
        code: status.code().unwrap_or(-1),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    }
}

fn slashed(text: &str) -> String {
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_owned()
    }
}

fn walk(base: &Path, dir: &Path, found: &mut Tree) {
    for entry in fs::read_dir(dir).expect("read directory") {
        let path = entry.expect("directory entry").path();
        let relative = path.strip_prefix(base).expect("path below base");
        let name = slashed(relative.to_str().expect("UTF-8 name"));
        let metadata = fs::symlink_metadata(&path).expect("stat entry");
        if metadata.is_dir() {
            found.insert(name, None);
            walk(base, &path, found);
        } else {
            let contents = fs::read(&path).expect("read file");
            found.insert(
                name,
                file(
                    &String::from_utf8_lossy(&contents),
                    mtime_of(&metadata).unix_seconds(),
                ),
            );
        }
    }
}

/// Collects one row per cell, so that a red run shows every cell.
#[derive(Default)]
struct Report {
    rows: Vec<String>,
    failed: usize,
}

impl Report {
    fn check(&mut self, cell: &str, out: &Outcome, wanted: &[(&str, &Tree, &Tree)]) {
        self.check_code(cell, out, out.code == 0, wanted);
    }

    /// `wanted` holds a label, the tree found and the tree expected.
    fn check_code(
        &mut self,
        cell: &str,
        out: &Outcome,
        code_is_right: bool,
        wanted: &[(&str, &Tree, &Tree)],
    ) {
        let mut row = format!("{cell} | exit {}", out.code);
        let mut good = code_is_right;
        for (label, found, expected) in wanted {
            if found == expected {
                write!(row, " | {label} as expected").expect("write to a string");
            } else {
                good = false;
                write!(row, " | {label} is {found:?}, expected {expected:?}")
                    .expect("write to a string");
            }
        }
        if !good {
            self.failed += 1;
            row = format!("FAILED {row} | stderr: {}", out.stderr.trim_end());
        }
        println!("{row}");
        self.rows.push(row);
    }

    fn finish(self) {
        assert!(!self.rows.is_empty(), "no cell ran");
        assert_eq!(
            self.failed,
            0,
            "{} of {} cells failed:\n{}",
            self.failed,
            self.rows.len(),
            self.rows.join("\n")
        );
    }
}

/// The name the source gets: a local copy has no relay to rename it.
fn sent_as(route: Route, special: &str) -> &str {
    if route == Route::Local {
        special
    } else {
        PLACEHOLDER
    }
}

fn into_special(special: &str) -> Relay<'_> {
    Relay {
        from: PLACEHOLDER,
        to: special,
    }
}

/// The destination holds `victim`; `victim.` arrives.
fn receive_file(shape: &str, args: &[&str], old: bool, neighbour_time: i64) {
    let mut report = Report::default();
    for route in ROUTES {
        for special in SPECIAL {
            let fx = Fixture::new();
            let source = format!("src/{}", sent_as(route, special));
            fx.write(&source, DELIVERED, DELIVERED_TIME);
            fx.write("dest/victim", NEIGHBOUR, neighbour_time);
            let mut expected = tree([
                (VICTIM, file(NEIGHBOUR, neighbour_time)),
                (special, file(DELIVERED, DELIVERED_TIME)),
            ]);
            if old {
                fx.write(&format!("dest/{special}"), OLD, OLD_TIME);
            }
            if args.contains(&"--backup") {
                expected.insert(format!("{special}~"), file(OLD, OLD_TIME));
            }
            let out = fx.copy(
                route,
                args,
                &fx.arg("src/"),
                &fx.arg("dest/"),
                into_special(special),
            );
            report.check(
                &format!("{route:?} | {shape} | {special:?}"),
                &out,
                &[("dest", &fx.tree("dest"), &expected)],
            );
        }
    }
    report.finish();
}

#[test]
fn a_new_file_does_not_touch_its_neighbour() {
    receive_file("new", &[], false, NEIGHBOUR_TIME);
}

/// The quick check must look at the file itself. If it looks at the neighbour,
/// which has the same size and time, the file is never copied.
#[test]
fn a_new_file_is_not_taken_for_its_neighbour() {
    receive_file("neighbour looks equal", &[], false, DELIVERED_TIME);
}

#[test]
fn an_updated_file_does_not_touch_its_neighbour() {
    receive_file("update", &[], true, NEIGHBOUR_TIME);
}

#[test]
fn an_inplace_copy_does_not_write_into_the_neighbour() {
    receive_file("inplace, new", &["--inplace"], false, NEIGHBOUR_TIME);
}

#[test]
fn an_inplace_update_does_not_write_into_the_neighbour() {
    receive_file("inplace, update", &["--inplace"], true, NEIGHBOUR_TIME);
}

#[test]
fn a_backup_saves_the_file_and_not_its_neighbour() {
    receive_file("backup", &["--backup"], true, NEIGHBOUR_TIME);
}

#[test]
fn a_directory_does_not_merge_into_its_neighbour() {
    let mut report = Report::default();
    for route in ROUTES {
        for special in SPECIAL {
            for old in [false, true] {
                let fx = Fixture::new();
                let source = format!("src/{}/x", sent_as(route, special));
                fx.write(&source, DELIVERED, DELIVERED_TIME);
                fx.write("dest/victim/x", NEIGHBOUR, NEIGHBOUR_TIME);
                let child = format!("{special}/x");
                if old {
                    fx.write(&format!("dest/{child}"), OLD, OLD_TIME);
                }
                let out = fx.copy(
                    route,
                    &[],
                    &fx.arg("src/"),
                    &fx.arg("dest/"),
                    into_special(special),
                );
                let expected = tree([
                    (VICTIM, None),
                    ("victim/x", file(NEIGHBOUR, NEIGHBOUR_TIME)),
                    (special, None),
                    (&child, file(DELIVERED, DELIVERED_TIME)),
                ]);
                report.check(
                    &format!("{route:?} | {special:?} | exists before: {old}"),
                    &out,
                    &[("dest", &fx.tree("dest"), &expected)],
                );
            }
        }
    }
    report.finish();
}

/// `--delete` removes the extra `victim.` and keeps `victim`, which the source
/// has. `--existing` creates nothing, so a `victim` that was deleted by mistake
/// is not quietly copied again.
#[test]
fn delete_removes_the_extra_entry_and_not_its_neighbour() {
    let mut report = Report::default();
    for route in ROUTES {
        for special in SPECIAL {
            for when in ["--delete-before", "--delete-during", "--delete-after"] {
                for below in ["", "/x"] {
                    let fx = Fixture::new();
                    let kept = format!("{VICTIM}{below}");
                    fx.write(&format!("src/{kept}"), NEIGHBOUR, NEIGHBOUR_TIME);
                    fx.write(&format!("src/{PLACEHOLDER}"), DELIVERED, DELIVERED_TIME);
                    fx.write(&format!("dest/{kept}"), NEIGHBOUR, NEIGHBOUR_TIME);
                    fx.write(&format!("dest/{special}{below}"), OLD, OLD_TIME);
                    let out = fx.copy(
                        route,
                        &[when, "--existing"],
                        &fx.arg("src/"),
                        &fx.arg("dest/"),
                        CARRIER,
                    );
                    let mut expected = tree([(&kept, file(NEIGHBOUR, NEIGHBOUR_TIME))]);
                    if !below.is_empty() {
                        expected.insert(VICTIM.to_owned(), None);
                    }
                    report.check(
                        &format!("{route:?} | {when} | extra {special:?}{below}"),
                        &out,
                        &[("dest", &fx.tree("dest"), &expected)],
                    );
                }
            }
        }
    }
    report.finish();
}

/// The source holds `victim` too, but the run excludes it: only `victim.` is
/// sent, and the relay gives it a harmless name.
fn send(args: &[&str], below: &str, expected_source: &dyn Fn(&str) -> Tree) {
    let mut report = Report::default();
    for route in ROUTES {
        for special in SPECIAL {
            let fx = Fixture::new();
            fx.write(&format!("src/{VICTIM}{below}"), NEIGHBOUR, NEIGHBOUR_TIME);
            fx.write(&format!("src/{special}{below}"), DELIVERED, DELIVERED_TIME);
            let mut all = vec!["--exclude=/victim"];
            all.extend(args);
            let relay = Relay {
                from: special,
                to: PLACEHOLDER,
            };
            let out = fx.copy(route, &all, &fx.arg("src/"), &fx.arg("dest/"), relay);
            let arrived = if route == Route::Local {
                special
            } else {
                PLACEHOLDER
            };
            let mut expected = Tree::new();
            if !below.is_empty() {
                expected.insert(arrived.to_owned(), None);
            }
            expected.insert(format!("{arrived}{below}"), file(DELIVERED, DELIVERED_TIME));
            report.check(
                &format!("{route:?} | {args:?} | {special:?}{below}"),
                &out,
                &[
                    ("dest", &fx.tree("dest"), &expected),
                    ("src", &fx.tree("src"), &expected_source(special)),
                ],
            );
        }
    }
    report.finish();
}

#[test]
fn the_sender_reads_the_file_and_not_its_neighbour() {
    send(&[], "", &|special| {
        tree([
            (VICTIM, file(NEIGHBOUR, NEIGHBOUR_TIME)),
            (special, file(DELIVERED, DELIVERED_TIME)),
        ])
    });
}

#[test]
fn the_sender_reads_the_directory_and_not_its_neighbour() {
    send(&[], "/x", &|special| {
        tree([
            (VICTIM, None),
            ("victim/x", file(NEIGHBOUR, NEIGHBOUR_TIME)),
            (special, None),
            (&format!("{special}/x"), file(DELIVERED, DELIVERED_TIME)),
        ])
    });
}

#[test]
fn remove_source_files_removes_the_file_and_not_its_neighbour() {
    send(&["--remove-source-files"], "", &|_| {
        tree([(VICTIM, file(NEIGHBOUR, NEIGHBOUR_TIME))])
    });
}

/// Receives one file called `name` into an empty directory. The whole root is
/// compared: only `dest` may change.
fn receive_alone(report: &mut Report, route: Route, name: &str) {
    let fx = Fixture::new();
    let placeholder = "Q".repeat(name.len());
    let source = if route == Route::Local {
        name
    } else {
        &placeholder
    };
    fx.write(&format!("src/{source}"), DELIVERED, DELIVERED_TIME);
    // The time of `src` precedes the name in the stream. Fixed, it cannot
    // contain a short placeholder by chance.
    set_file_mtime(
        fx.root.join("src"),
        FileTime::from_unix_time(1_000_000_000, 0),
    )
    .expect("set source time");
    fx.write_bystander();
    let relay = Relay {
        from: &placeholder,
        to: name,
    };
    let mut expected = fx.tree("");
    let out = fx.copy(route, &[], &fx.arg("src/"), &fx.arg("dest/"), relay);
    // On Windows `\` separates components. The parent is then not in the file
    // list, or the name holds a `..`, and the receiver refuses it.
    let refused = cfg!(windows) && name.contains('\\');
    if !refused {
        expected.insert(format!("dest/{name}"), file(DELIVERED, DELIVERED_TIME));
    }
    report.check_code(
        &format!("{route:?} | {name:?}"),
        &out,
        (out.code != 0) == refused,
        &[("root", &fx.tree(""), &expected)],
    );
}

/// The names of the escape test in `hostile_file_names.rs`: here, what becomes
/// of them.
#[test]
fn names_of_dots_and_spaces_are_kept_or_refused() {
    let mut report = Report::default();
    for route in [Route::Push, Route::Pull] {
        for name in [
            r".. \x",
            r"... \x",
            r"...\x",
            r". .\x",
            r"a\.. \.. \x",
            r"..\ ",
            ".. ",
            "..  ",
            "...",
            ". .",
            ".. .",
        ] {
            receive_alone(&mut report, route, name);
        }
    }
    report.finish();
}

/// Win32 path functions make `dest` of `dest\...`. A receiver that looks for
/// the file `...` then finds a directory in its way, the destination itself,
/// and with `--force` or `--delete` it empties what is in the way.
///
/// `keep` differs from the file the source has under that name only in its
/// contents, which the quick check does not see. So it also shows when `keep`
/// was deleted and copied again. The whole root is compared, so a change next to
/// the destination shows too.
#[test]
fn a_name_of_dots_and_spaces_does_not_empty_the_destination() {
    let mut report = Report::default();
    for route in ROUTES {
        for name in ["...", ". .", ".. "] {
            for option in ["--no-force", "--force", "--delete"] {
                let fx = Fixture::new();
                let placeholder = "Q".repeat(name.len());
                let source = if route == Route::Local {
                    name
                } else {
                    &placeholder
                };
                fx.write(&format!("src/{source}"), DELIVERED, DELIVERED_TIME);
                fx.write("src/keep", DELIVERED, DELIVERED_TIME);
                // As in `receive_alone`.
                set_file_mtime(
                    fx.root.join("src"),
                    FileTime::from_unix_time(1_000_000_000, 0),
                )
                .expect("set source time");
                fx.write("dest/keep", NEIGHBOUR, DELIVERED_TIME);
                fx.write("dest/extra/x", OLD, OLD_TIME);
                fx.write_bystander();
                let relay = Relay {
                    from: &placeholder,
                    to: name,
                };
                let mut expected = fx.tree("");
                expected.insert(format!("dest/{name}"), file(DELIVERED, DELIVERED_TIME));
                if option == "--delete" {
                    expected.remove("dest/extra");
                    expected.remove("dest/extra/x");
                }
                let out = fx.copy(route, &[option], &fx.arg("src/"), &fx.arg("dest/"), relay);
                report.check(
                    &format!("{route:?} | {option} | {name:?}"),
                    &out,
                    &[("root", &fx.tree(""), &expected)],
                );
            }
        }
    }
    report.finish();
}

/// Cygwin creates files with the names of DOS devices (cygwin: special names,
/// "Invalid filenames"). Opened as a device, the data would be lost.
#[test]
fn a_device_name_from_the_sender_becomes_a_file() {
    let mut report = Report::default();
    for route in ROUTES {
        for name in ["NUL", "CON", "LPT1", "aux.txt"] {
            receive_alone(&mut report, route, name);
        }
    }
    report.finish();
}

/// A path the user gives is not a transferred name: `NUL` is the device.
#[cfg(windows)]
#[test]
fn a_device_given_by_the_user_stays_a_device() {
    let fx = Fixture::new();
    fx.write("src/f", DELIVERED, DELIVERED_TIME);
    let out = run(fx.command(&["-rt", "--log-file=NUL", "src/", "dest/"]));
    let mut report = Report::default();
    let expected = tree([
        ("dest", None),
        ("dest/f", file(DELIVERED, DELIVERED_TIME)),
        ("src", None),
        ("src/f", file(DELIVERED, DELIVERED_TIME)),
    ]);
    report.check("--log-file=NUL", &out, &[("all", &fx.tree(""), &expected)]);
    report.finish();
}

/// The command that the user documentation gives for removing such a file.
#[cfg(windows)]
#[test]
fn the_documented_command_removes_the_file_and_not_its_neighbour() {
    use std::os::windows::process::CommandExt;

    let mut report = Report::default();
    let expected = tree([(VICTIM, file(NEIGHBOUR, NEIGHBOUR_TIME))]);
    for special in SPECIAL {
        let fx = Fixture::new();
        fx.write("dest/victim", NEIGHBOUR, NEIGHBOUR_TIME);
        fx.write(&format!("dest/{special}"), OLD, OLD_TIME);
        let mut command = Command::new("cmd.exe");
        // `raw_arg`, because cmd.exe does not read the quoting of `arg`.
        command.raw_arg(format!(
            r#"/d /c del "\\?\{}\dest\{special}""#,
            fx.plain_root()
        ));
        let out = run(command);
        report.check(
            &format!("del {special:?}"),
            &out,
            &[("dest", &fx.tree("dest"), &expected)],
        );
    }
    report.finish();
}

/// The two ways to write a directory argument.
fn spellings(fx: &Fixture, name: &str) -> [String; 2] {
    [name.to_owned(), fx.arg(name)]
}

/// The source of the tests below: `f`, and the file the relay needs.
fn write_source(fx: &Fixture, dir: &str) {
    fx.write(&format!("{dir}/f"), DELIVERED, DELIVERED_TIME);
    fx.write(&format!("{dir}/{PLACEHOLDER}"), DELIVERED, DELIVERED_TIME);
}

fn carried(route: Route) -> &'static str {
    if route == Route::Local {
        PLACEHOLDER
    } else {
        CARRIED
    }
}

/// `d.` as the destination, next to a directory `d`.
#[test]
fn a_destination_keeps_its_last_dot_or_space() {
    let mut report = Report::default();
    for route in ROUTES {
        // A remote shell joins its arguments, so a space at the end is lost.
        let names: &[&str] = if route == Route::Local {
            &["d.", "d "]
        } else {
            &["d."]
        };
        for name in names {
            for exists in [false, true] {
                for (spelling, slash) in [(0, ""), (0, "/"), (1, ""), (1, "/")] {
                    let fx = Fixture::new();
                    write_source(&fx, "src");
                    fx.write("d/f", NEIGHBOUR, NEIGHBOUR_TIME);
                    if exists {
                        fx.dir(name);
                    }
                    let dest = format!("{}{slash}", spellings(&fx, name)[spelling]);
                    let out = fx.copy(route, &[], "src/", &dest, CARRIER);
                    let found = if fs::symlink_metadata(fx.root.join(name)).is_ok() {
                        fx.tree(name)
                    } else {
                        Tree::new()
                    };
                    report.check(
                        &format!(
                            "{route:?} | absolute: {} | {name:?}{slash} | exists: {exists}",
                            spelling == 1
                        ),
                        &out,
                        &[
                            (
                                "d",
                                &fx.tree("d"),
                                &tree([("f", file(NEIGHBOUR, NEIGHBOUR_TIME))]),
                            ),
                            (
                                name,
                                &found,
                                &tree([
                                    ("f", file(DELIVERED, DELIVERED_TIME)),
                                    (carried(route), file(DELIVERED, DELIVERED_TIME)),
                                ]),
                            ),
                        ],
                    );
                }
            }
        }
    }
    report.finish();
}

/// `s.` as the source, next to a directory `s`.
#[test]
fn a_source_keeps_its_last_dot() {
    let mut report = Report::default();
    for route in ROUTES {
        for spelling in [0, 1] {
            for slash in ["", "/"] {
                let fx = Fixture::new();
                write_source(&fx, "s.");
                fx.write("s/f", NEIGHBOUR, NEIGHBOUR_TIME);
                let source = format!("{}{slash}", spellings(&fx, "s.")[spelling]);
                let out = fx.copy(route, &[], &source, "dest/", CARRIER);
                let top = if slash.is_empty() { "s./" } else { "" };
                let mut expected = tree([
                    (&format!("{top}f"), file(DELIVERED, DELIVERED_TIME)),
                    (
                        &format!("{top}{}", carried(route)),
                        file(DELIVERED, DELIVERED_TIME),
                    ),
                ]);
                if slash.is_empty() {
                    expected.insert("s.".to_owned(), None);
                }
                report.check(
                    &format!("{route:?} | absolute: {} | s.{slash}", spelling == 1),
                    &out,
                    &[("dest", &fx.tree("dest"), &expected)],
                );
            }
        }
    }
    report.finish();
}

/// The stream `note` of a file. `join("k:note")` would read `k:` as a drive.
fn stream_of(fx: &Fixture, file: &str) -> PathBuf {
    let mut path = fx.root.join(file).into_os_string();
    path.push(":note");
    path.into()
}

/// `..` in the source and in the destination of a local copy. After `\\?\` it
/// is an ordinary name that Windows refuses, so it has to be resolved first.
/// Listing the named streams of a file is the step that used to fail.
#[test]
fn a_local_copy_resolves_a_parent_dir() {
    let with_streams: &[&[&str]] = if cfg!(windows) {
        &[&[], &["-X"]]
    } else {
        &[&[]]
    };
    let mut report = Report::default();
    for options in with_streams {
        for spelling in [0, 1] {
            let fx = Fixture::new();
            fx.dir("s/q");
            fx.dir("dest/x");
            fx.write("s/b/k", DELIVERED, DELIVERED_TIME);
            if cfg!(windows) {
                fs::write(stream_of(&fx, "s/b/k"), "stream").expect("write a stream");
                set_file_mtime(
                    fx.root.join("s/b/k"),
                    FileTime::from_unix_time(DELIVERED_TIME, 0),
                )
                .expect("set fixture time");
            }
            let source = &spellings(&fx, "s/q/../b/k")[spelling];
            let dest = &spellings(&fx, "dest/x/../")[spelling];
            let out = fx.copy(Route::Local, options, source, dest, CARRIER);
            let cell = format!("{options:?} | absolute: {}", spelling == 1);
            let expected = tree([("x", None), ("k", file(DELIVERED, DELIVERED_TIME))]);
            report.check(&cell, &out, &[("dest", &fx.tree("dest"), &expected)]);
            if cfg!(windows) {
                let stream = fs::read_to_string(stream_of(&fx, "dest/k")).ok();
                let wanted = (!options.is_empty()).then(|| "stream".to_owned());
                assert_eq!(stream, wanted, "{cell}: the named stream");
            }
        }
    }
    report.finish();
}

/// Every option that names a directory gets `o.`, next to a directory `o` that
/// must be neither used nor changed. A relative value starts at the
/// destination, so both directories are in it then.
#[test]
fn an_option_directory_keeps_its_last_dot() {
    let mut report = Report::default();
    let delivered = || file(DELIVERED, DELIVERED_TIME);
    for route in ROUTES {
        for option in [
            "--backup-dir",
            "--temp-dir",
            "--partial-dir",
            "--compare-dest",
            "--copy-dest",
            "--link-dest",
        ] {
            for absolute in [false, true] {
                let fx = Fixture::new();
                write_source(&fx, "src");
                let (value, parent) = if absolute {
                    (fx.arg("o."), "")
                } else {
                    ("o.".to_owned(), "dest/")
                };
                let (o, o_dot) = (format!("{parent}o"), format!("{parent}o."));
                let flag = format!("{option}={value}");
                let mut args = vec![flag.as_str()];
                fx.write(&format!("{o}/f"), NEIGHBOUR, NEIGHBOUR_TIME);
                fx.dir(&o_dot);
                let mut dest = tree([("f", delivered()), (carried(route), delivered())]);
                let mut used = Tree::new();
                match option {
                    "--backup-dir" => {
                        args.push("--backup");
                        fx.write("dest/f", OLD, OLD_TIME);
                        used.insert("f".to_owned(), file(OLD, OLD_TIME));
                    }
                    // Without `o` the run can only work through `o.`.
                    "--temp-dir" => {
                        fs::remove_dir_all(fx.root.join(&o)).expect("remove o");
                    }
                    // A partial file that was used is removed.
                    "--partial-dir" => fx.write(&format!("{o_dot}/f"), "deliv", OLD_TIME),
                    "--compare-dest" => {
                        fx.write(&format!("{o_dot}/f"), DELIVERED, DELIVERED_TIME);
                        used.insert("f".to_owned(), delivered());
                        dest.remove("f");
                    }
                    // Same size and time as the source, but other contents,
                    // which show where the file came from.
                    _ => {
                        fx.write(&format!("{o_dot}/f"), "reference", DELIVERED_TIME);
                        let reference = file("reference", DELIVERED_TIME);
                        used.insert("f".to_owned(), reference.clone());
                        dest.insert("f".to_owned(), reference);
                    }
                }
                let out = fx.copy(route, &args, "src/", "dest/", CARRIER);
                let is_option_dir = |name: &str| matches!(name.split('/').next(), Some("o" | "o."));
                let mut arrived = fx.tree("dest");
                arrived.retain(|name, _| !is_option_dir(name));
                let mut around = fx.tree(parent);
                around.retain(|name, entry| entry.is_some() && is_option_dir(name));
                let mut expected: Tree = used
                    .into_iter()
                    .map(|(name, entry)| (format!("o./{name}"), entry))
                    .collect();
                if option != "--temp-dir" {
                    expected.insert("o/f".to_owned(), file(NEIGHBOUR, NEIGHBOUR_TIME));
                }
                report.check(
                    &format!("{route:?} | {flag}"),
                    &out,
                    &[("dest", &arrived, &dest), ("o and o.", &around, &expected)],
                );
            }
        }
    }
    report.finish();
}

/// The delete pass lists a doomed directory again when `--backup-dir` lies
/// inside the destination, because earlier victims were moved there. It knows
/// that from comparing the two paths, which must then have the same form.
///
/// A push and a pull compare the spelling, so they get both paths absolute. With
/// a relative destination they put `z/f` elsewhere on every platform (#9483).
#[test]
fn a_backup_directory_inside_the_destination_keeps_its_backups() {
    let mut report = Report::default();
    for route in ROUTES {
        let fx = Fixture::new();
        write_source(&fx, "src");
        fx.write("dest/a", OLD, OLD_TIME);
        fx.write("dest/z/f", OLD, OLD_TIME);
        fx.dir("dest/bak");
        let flag = format!("--backup-dir={}", fx.arg("dest/bak"));
        let dest = if route == Route::Local {
            "dest/".to_owned()
        } else {
            fx.arg("dest/")
        };
        let args = ["--delete", "--backup", &flag];
        let out = fx.copy(route, &args, "src/", &dest, CARRIER);
        // rsync 3.5.2 moves `z/f` to `bak` and then, with `bak` itself doomed,
        // on to `bak/bak`; `a` comes last.
        let mut files = fx.tree("dest");
        files.retain(|_, entry| entry.is_some());
        let expected = tree([
            ("f", file(DELIVERED, DELIVERED_TIME)),
            (carried(route), file(DELIVERED, DELIVERED_TIME)),
            ("bak/a", file(OLD, OLD_TIME)),
            ("bak/bak/z/f", file(OLD, OLD_TIME)),
        ]);
        report.check(&format!("{route:?}"), &out, &[("dest", &files, &expected)]);
    }
    report.finish();
}

/// `n.` as the name of a single file, and below directories made for it.
#[test]
fn a_new_name_for_one_file_keeps_its_last_dot() {
    let mut report = Report::default();
    for route in ROUTES {
        // A remote shell joins its arguments, so a space at the end is lost.
        let parents: &[&str] = if route == Route::Local {
            &["", "d./e.", "d /e "]
        } else {
            &["", "d./e."]
        };
        for below in parents {
            for spelling in [0, 1] {
                let fx = Fixture::new();
                // The relay replaces the name; the receiver uses its own.
                fx.write(&format!("src/{PLACEHOLDER}"), DELIVERED, DELIVERED_TIME);
                fx.write("n", NEIGHBOUR, NEIGHBOUR_TIME);
                fx.write("d/e/n", NEIGHBOUR, NEIGHBOUR_TIME);
                let mut expected = fx.tree("");
                let name = format!("{below}{}n.", if below.is_empty() { "" } else { "/" });
                let mut args = Vec::new();
                if !below.is_empty() {
                    expected.extend(tree([(&below[..2], None), (below, None)]));
                    args.push("--mkpath");
                }
                // The relay renames the only file the client asked for, which
                // a receiver refuses (upstream: flist.c:1371-1375).
                if route == Route::Pull {
                    args.push("--trust-sender");
                }
                expected.insert(name.clone(), file(DELIVERED, DELIVERED_TIME));
                let out = fx.copy(
                    route,
                    &args,
                    &format!("src/{PLACEHOLDER}"),
                    &spellings(&fx, &name)[spelling],
                    CARRIER,
                );
                report.check(
                    &format!("{route:?} | absolute: {} | {name}", spelling == 1),
                    &out,
                    &[("all", &fx.tree(""), &expected)],
                );
            }
        }
    }
    report.finish();
}

/// The target of a symlink is text of the user: it arrives as it is, and never
/// in the form that opens a path.
#[test]
fn a_symlink_target_is_copied_as_the_user_wrote_it() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;

    let mut report = Report::default();
    for route in ROUTES {
        for (label, absolute) in [("relative", false), ("absolute", true)] {
            let fx = Fixture::new();
            write_source(&fx, "src");
            fx.write("src/f.", DELIVERED, DELIVERED_TIME);
            let target = if absolute {
                Path::new(fx.plain_root()).join("src").join("f")
            } else {
                PathBuf::from("f.")
            };
            symlink(&target, fx.root.join("src/link")).expect("create symlink");
            let out = fx.copy(route, &["-l"], &fx.arg("src/"), &fx.arg("dest/"), CARRIER);
            let read = |name: &str| {
                fs::read_link(fx.root.join(name)).map_or_else(
                    |error| format!("<{error}>"),
                    |target| slashed(target.to_str().expect("UTF-8 target")),
                )
            };
            let targets = |text: String| Tree::from([(text, None)]);
            report.check(
                &format!("{route:?} | {label}"),
                &out,
                &[(
                    "target",
                    &targets(read("dest/link")),
                    &targets(slashed(target.to_str().expect("UTF-8 target"))),
                )],
            );
        }
    }
    report.finish();
}

/// The form of a path that opens it is no concern of the user or the peer:
/// not in a message, a row, a log, a trace or a batch file.
#[test]
fn no_output_shows_a_literal_path() {
    let mut failed = Vec::new();
    for route in ROUTES {
        let fx = Fixture::new();
        write_source(&fx, "src");
        fx.write("src/blocked", DELIVERED, DELIVERED_TIME);
        fx.write("src/reference", DELIVERED, DELIVERED_TIME);
        fx.write("src/fuzzy-2", DELIVERED, DELIVERED_TIME);
        fx.write("src/sub/f", DELIVERED, DELIVERED_TIME);
        // An update with a backup, a directory in the way that may not go, a
        // match in a reference directory, a basis of a similar name, and an
        // extra entry.
        fx.write("dest/f", OLD, OLD_TIME);
        fx.write("dest/blocked/x", OLD, OLD_TIME);
        fx.write("dest/fuzzy-1", OLD, OLD_TIME);
        fx.write("dest/extra/x", OLD, OLD_TIME);
        fx.write("ref/reference", DELIVERED, DELIVERED_TIME);
        for dir in ["bk", "tmp"] {
            fx.dir(dir);
        }
        let [log, batch, backup, temp, partial, reference] = [
            ("log-file", "log"),
            ("write-batch", "batch"),
            ("backup-dir", "bk"),
            ("temp-dir", "tmp"),
            ("partial-dir", "pd"),
            ("copy-dest", "ref"),
        ]
        .map(|(option, name)| format!("--{option}={}", fx.arg(name)));
        let mut command = fx.copy_command(
            route,
            &[
                "-vvvi",
                "--fuzzy",
                "--debug=ALL,HASH0",
                "--info=ALL",
                "--backup",
                "--filter=P /blocked/x",
                "--delete",
                &log,
                &batch,
                &backup,
                &temp,
                &partial,
                &reference,
            ],
            &fx.arg("src/"),
            &fx.arg("dest/"),
            CARRIER,
        );
        let Deadlined::Finished { stdout, stderr, .. } =
            run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
        else {
            panic!("the transfer stalled: {command:?}");
        };
        let read = |name: &str| fs::read(fx.root.join(name)).expect(name);
        assert_eq!(read("bk/f"), OLD.as_bytes(), "{route:?}: no backup made");
        let text = String::from_utf8_lossy(&stderr) + String::from_utf8_lossy(&stdout);
        assert!(text.contains("blocked"), "{route:?}: no refusal in {text}");
        for (place, bytes) in [
            ("stdout", stdout.clone()),
            ("stderr", stderr.clone()),
            ("log", read("log")),
            ("batch", read("batch")),
            ("batch.sh", read("batch.sh")),
        ] {
            // A push that ends with exit 23 writes no log yet (#9346).
            let may_be_empty = place == "stderr" || (place == "log" && route == Route::Push);
            assert!(
                !bytes.is_empty() || may_be_empty,
                "{route:?}: empty {place}"
            );
            let shown = String::from_utf8_lossy(&bytes);
            failed.extend(
                shown
                    .lines()
                    .filter(|line| line.contains(r"\\?\"))
                    .map(|line| format!("{route:?} | {place}: {line}")),
            );
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A rule with an absolute path hides a file, however the source is opened. A
/// rule compared with `//?/C:/src/f` would match nothing and `f` be copied.
///
/// upstream: exclude.c:1022-1027 rule_matches() - FILTRULE_ABS_PATH
#[test]
fn a_rule_with_an_absolute_path_hides_the_file() {
    let mut report = Report::default();
    for route in ROUTES {
        let fx = Fixture::new();
        write_source(&fx, "src");
        let rule = format!("--filter=-/ /{}", fx.arg("src/f").trim_start_matches('/'));
        let out = fx.copy(route, &[&rule], &fx.arg("src/"), &fx.arg("dest/"), CARRIER);
        report.check(
            &format!("{route:?}"),
            &out,
            &[(
                "dest",
                &fx.tree("dest"),
                &tree([(carried(route), file(DELIVERED, DELIVERED_TIME))]),
            )],
        );
    }
    report.finish();
}

/// A message names the path as the user wrote it. The file is locked, so the
/// sender can list it but not open it.
#[cfg(windows)]
#[test]
fn a_source_that_cannot_be_opened_is_named_as_the_user_wrote_it() {
    use std::os::windows::fs::OpenOptionsExt;

    for route in [Route::Push, Route::Pull] {
        let fx = Fixture::new();
        write_source(&fx, "src");
        fx.write("src/locked", DELIVERED, DELIVERED_TIME);
        let _lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(fx.root.join("src/locked"))
            .expect("lock the source file");
        let mut command = fx.copy_command(route, &[], &fx.arg("src/"), &fx.arg("dest/"), CARRIER);
        // A message rebuilds a path below the working directory from that
        // directory; one outside it is printed as given.
        command.current_dir(Path::new(fx.plain_root()).join("dest"));
        let out = run(command);
        assert_eq!(out.code, 23, "{route:?}: {}", out.stderr);
        let expected = format!("failed to open \"{}\"", fx.arg("src/locked"));
        assert!(out.stderr.contains(&expected), "{route:?}: {}", out.stderr);
    }
}

/// `Q:x` starts at the directory kept in the variable `=Q:`. Win32 would cut
/// its last dot and use the neighbour.
#[cfg(windows)]
#[test]
fn a_path_on_another_drive_starts_at_the_directory_of_that_drive() {
    struct Drive;
    impl Drop for Drive {
        fn drop(&mut self) {
            let _ = Command::new("subst").args(["Q:", "/D"]).status();
        }
    }

    let mut report = Report::default();
    for route in [Route::Push, Route::Pull] {
        let fx = Fixture::new();
        write_source(&fx, "src");
        fx.dir("cur");
        fx.dir("cur.");
        let status = Command::new("subst")
            .args(["Q:", fx.plain_root()])
            .status()
            .expect("run subst");
        assert!(status.success(), "subst: {status}");
        let _drive = Drive;
        let mut command = fx.copy_command(route, &[], &fx.arg("src/"), "Q:out", CARRIER);
        command.env("=Q:", r"Q:\cur.");
        let out = run(command);
        report.check(
            &format!("{route:?}"),
            &out,
            &[
                (
                    "cur.",
                    &fx.tree("cur."),
                    &tree([
                        ("out", None),
                        ("out/f", file(DELIVERED, DELIVERED_TIME)),
                        (&format!("out/{CARRIED}"), file(DELIVERED, DELIVERED_TIME)),
                    ]),
                ),
                ("cur", &fx.tree("cur"), &tree([])),
            ],
        );
    }
    report.finish();
}

/// The two names stay apart however the user writes the path to them.
#[cfg(windows)]
#[test]
fn every_form_of_a_windows_path_keeps_the_names_apart() {
    let mut report = Report::default();
    for form in [
        r"C:\x",
        "C:/x",
        "C:x",
        r"\x",
        "x",
        r".\x",
        r"x\..\x",
        r"\\?\C:\x",
        r"\\server\share\x",
        "//?/C:/x",
        r"\\.\C:\x",
    ] {
        let fx = Fixture::new();
        fx.write("src/victim", NEIGHBOUR, NEIGHBOUR_TIME);
        fx.write("src/victim.", DELIVERED, DELIVERED_TIME);
        let root = fx.plain_root();
        let (drive, below_drive) = root.split_at(2);
        let spell = |name: &str| match form {
            r"C:\x" => format!(r"{root}\{name}"),
            "C:/x" => fx.arg(name),
            // The working directory is the root.
            "C:x" => format!("{drive}{name}"),
            r"\x" => format!(r"{below_drive}\{name}"),
            "x" => name.to_owned(),
            r".\x" => format!(r".\{name}"),
            r"x\..\x" => format!(r"{name}\..\{name}"),
            r"\\?\C:\x" => format!(r"\\?\{root}\{name}"),
            "//?/C:/x" => format!("//?/{}", fx.arg(name)),
            r"\\.\C:\x" => format!(r"\\.\{root}\{name}"),
            // The administrative share of the drive.
            _ => format!(
                r"\\localhost\{}$\{}\{name}",
                &drive[..1],
                below_drive.trim_start_matches('\\')
            ),
        };
        let out = run(fx.command(&["-rt", &format!(r"{}\", spell("src")), &spell("dest")]));
        let expected = fx.tree("src");
        report.check(form, &out, &[("dest", &fx.tree("dest"), &expected)]);
    }
    report.finish();
}

/// The names stay apart on a share too, whichever side opens it.
#[cfg(windows)]
#[test]
fn a_share_as_destination_keeps_the_names_apart() {
    let mut report = Report::default();
    for route in ROUTES {
        for special in SPECIAL {
            let fx = Fixture::new();
            fx.write(&format!("src/{VICTIM}"), NEIGHBOUR, NEIGHBOUR_TIME);
            fx.write(
                &format!("src/{}", sent_as(route, special)),
                DELIVERED,
                DELIVERED_TIME,
            );
            fx.write(&format!("dest/{VICTIM}"), NEIGHBOUR, NEIGHBOUR_TIME);
            // The administrative share of the drive.
            let dest = format!("//localhost/{}", fx.arg("dest").replacen(':', "$", 1));
            // The relay starts the server without a shell, which would take the
            // `\` away that the client puts before the `$`.
            let args = ["--old-args"];
            let out = fx.copy(route, &args, &fx.arg("src/"), &dest, into_special(special));
            let expected = tree([
                (VICTIM, file(NEIGHBOUR, NEIGHBOUR_TIME)),
                (special, file(DELIVERED, DELIVERED_TIME)),
            ]);
            report.check(
                &format!("{route:?} | {special:?}"),
                &out,
                &[("dest", &fx.tree("dest"), &expected)],
            );
        }
    }
    report.finish();
}

/// A receiver on Windows stores `a:b` with U+F03A in place of the colon, as
/// Cygwin does. Cygwin turns it back when it reads the name (cygwin:
/// strfuncs.cc sys_wcstombs()), so a copy back gives `a:b` again.
#[cfg(windows)]
#[test]
fn the_sender_turns_a_stored_colon_back() {
    let mut report = Report::default();
    for route in [Route::Push, Route::Pull] {
        let fx = Fixture::new();
        fx.write("src/part\u{f03a}whole", DELIVERED, DELIVERED_TIME);
        let relay = Relay {
            from: "part:whole",
            to: "wwwwwwwwww",
        };
        let out = fx.copy(route, &[], &fx.arg("src/"), &fx.arg("dest/"), relay);
        report.check(
            &format!("{route:?}"),
            &out,
            &[(
                "dest",
                &fx.tree("dest"),
                &tree([("wwwwwwwwww", file(DELIVERED, DELIVERED_TIME))]),
            )],
        );
    }
    report.finish();
}

/// A small volume of its own, mounted at an empty directory of the fixture.
/// Needs administrator rights, which the CI runner has.
#[cfg(windows)]
struct Volume {
    image: String,
    script: PathBuf,
}

#[cfg(windows)]
impl Volume {
    fn mount(fx: &Fixture, filesystem: &str) -> Self {
        fx.dir("volume");
        let volume = Self {
            image: format!(r"{}\volume.vhd", fx.plain_root()),
            script: fx.root.join("diskpart.txt"),
        };
        volume.diskpart(&format!(
            "create vdisk file=\"{image}\" maximum=128 type=expandable\r\n\
             select vdisk file=\"{image}\"\r\n\
             attach vdisk\r\n\
             convert mbr\r\n\
             create partition primary\r\n\
             format fs={filesystem} quick\r\n\
             assign mount=\"{root}\\volume\"\r\n",
            image = volume.image,
            root = fx.plain_root(),
        ));
        volume
    }

    fn diskpart(&self, script: &str) {
        fs::write(&self.script, script).expect("write diskpart script");
        let mut command = Command::new("diskpart");
        command
            .arg("/s")
            .arg(fast_io::plain_path(&self.script).as_ref());
        let Deadlined::Finished { status, stdout, .. } =
            run_deadlined(&mut command, BUDGET).expect("spawn diskpart")
        else {
            panic!("diskpart stalled: {script}");
        };
        assert!(
            status.success(),
            "diskpart: {status}\n{script}\n{}",
            String::from_utf8_lossy(&stdout)
        );
    }
}

#[cfg(windows)]
impl Drop for Volume {
    fn drop(&mut self) {
        // A second panic would hide the first one.
        if !std::thread::panicking() {
            self.diskpart(&format!(
                "select vdisk file=\"{}\"\r\ndetach vdisk\r\n",
                self.image
            ));
        }
    }
}

/// FAT32 and exFAT may cut the last dot or space even from a literal path.
/// Such a name is then refused; it is never written to the neighbour. Cygwin
/// stores it with a private-use character there (cygwin: path.cc:502-521).
///
/// Ignored so that it never attaches a disk to a developer's machine. A step of
/// the Windows CI job runs it by name, and fails when diskpart has no rights.
#[cfg(windows)]
#[test]
#[ignore = "attaches disk images with diskpart; needs administrator rights"]
fn a_volume_without_such_names_keeps_the_neighbour() {
    let mut report = Report::default();
    for filesystem in ["fat32", "exfat"] {
        let fx = Fixture::new();
        let _volume = Volume::mount(&fx, filesystem);
        let contents = |dir: &str| -> BTreeMap<String, Option<String>> {
            fx.tree(dir)
                .into_iter()
                .map(|(name, entry)| (name, entry.map(|(contents, _)| contents)))
                .collect()
        };
        for (kind, special) in SPECIAL.into_iter().enumerate() {
            // What the volume itself does with a literal path.
            let probe = format!("volume/probe-{kind}");
            fx.write(&format!("{probe}/victim"), NEIGHBOUR, NEIGHBOUR_TIME);
            let made = fs::write(fx.root.join(&probe).join(special), DELIVERED);
            println!(
                "{filesystem} | {special:?} | {made:?} | {:?}",
                contents(&probe)
            );

            for route in ROUTES {
                let src = format!("src-{kind}-{route:?}");
                fx.write(&format!("{src}/{VICTIM}"), NEIGHBOUR, NEIGHBOUR_TIME);
                fx.write(
                    &format!("{src}/{}", sent_as(route, special)),
                    DELIVERED,
                    DELIVERED_TIME,
                );
                for args in [&[][..], &["--inplace"][..], &["--delete"][..]] {
                    let dest = format!("volume/{src}{}", args.concat());
                    fx.write(&format!("{dest}/{VICTIM}"), NEIGHBOUR, NEIGHBOUR_TIME);
                    let relay = into_special(special);
                    let out = fx.copy(
                        route,
                        args,
                        &fx.arg(&format!("{src}/")),
                        &fx.arg(&dest),
                        relay,
                    );
                    let found = contents(&dest);
                    let mut kept =
                        BTreeMap::from([(VICTIM.to_owned(), Some(NEIGHBOUR.to_owned()))]);
                    let good = if out.code == 0 {
                        kept.insert(special.to_owned(), Some(DELIVERED.to_owned()));
                        found == kept
                    } else {
                        out.code == 23 && found == kept
                    };
                    report.check_code(
                        &format!("{filesystem} | {route:?} | {args:?} | {special:?} | {found:?}"),
                        &out,
                        good,
                        &[],
                    );
                }
            }
        }
    }
    report.finish();
}
