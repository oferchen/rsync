//! A local copy that runs as sender and `--server` child takes its files from
//! the `--files-from` list, like the in-process engine.
//!
//! The role traces of `-vvv` and a `--nice` for the receiver select that split. Its sender needs
//! the source argument and the unread list: with the listed names as operands
//! it took the first name for the directory of the list and copied, and with
//! `--remove-source-files` removed, files that nobody listed.
//!
//! Every cell asserts the rsync 3.5.2 result, and runs 3.5.2 against the same
//! expectation when the oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`).
//!
//! upstream: main.c:672 `local_child()` gets the plain operands;
//! flist.c:2798-2821 `send_file_list()` enters `argv[0]`, then reads the list.
#![cfg(unix)]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

/// What selects the split, and the one that does not, as the control.
const ROUTES: [&str; 4] = ["-v", "-vvv", "--debug=genr", "--nice=1"];

/// How the list reaches the client.
#[derive(Clone, Copy, Debug)]
enum List {
    File,
    From0,
    Stdin,
    /// A list that can be read only once.
    Pipe,
}

fn programs() -> Vec<PathBuf> {
    let mut programs = vec![oc_rsync_bin()];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        programs.push(upstream.binary().to_path_buf());
    }
    programs
}

/// The files below `root`, sorted.
fn files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let name = path.strip_prefix(root).expect("below root");
                out.push(name.display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out.sort();
    out
}

/// Copies `source` to `dst/` with the names `lines`, and returns the exit code,
/// the files left in `src` and the files in `dst`.
fn copy(
    program: &Path,
    options: &[&str],
    list: List,
    lines: &[&str],
    source: &str,
) -> (Option<i32>, Vec<String>, Vec<String>) {
    let guard = create_tempdir();
    let root = guard.path();
    fs::create_dir_all(root.join("src/d")).expect("mkdir src");
    for name in ["a", "f", "d/f", "d/g"] {
        fs::write(root.join("src").join(name), name).expect("write source");
    }
    let end = if matches!(list, List::From0) {
        "\0"
    } else {
        "\n"
    };
    let text = lines
        .iter()
        .fold(String::new(), |text, line| text + line + end);
    fs::write(root.join("list"), text).expect("write list");

    let mut command = Command::new(program);
    command.current_dir(root).arg("-r").args(options);
    let mut writer = None;
    match list {
        List::File => command.arg("--files-from=list"),
        List::From0 => command.args(["--from0", "--files-from=list"]),
        List::Stdin => command
            .arg("--files-from=-")
            .stdin(File::open(root.join("list")).expect("open list")),
        List::Pipe => {
            let mut cat = Command::new("cat")
                .arg(root.join("list"))
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn cat");
            let pipe = cat.stdout.take().expect("cat stdout");
            writer = Some(cat);
            command.arg("--files-from=/dev/stdin").stdin(pipe)
        }
    };
    let output = command
        .args([source, "dst/"])
        .output()
        .expect("spawn client");
    if let Some(mut cat) = writer {
        cat.wait().expect("reap cat");
    }
    eprintln!(
        "{} {options:?} {list:?} {lines:?}: {}",
        program.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    (
        output.status.code(),
        files(&root.join("src")),
        files(&root.join("dst")),
    )
}

#[test]
fn every_route_copies_the_listed_files_only() {
    for program in programs() {
        for route in ROUTES {
            for list in [List::File, List::From0, List::Stdin, List::Pipe] {
                for lines in [&["a"][..], &["d/f"], &["d/f", "a"], &[]] {
                    let (code, source, mut copied) = copy(&program, &[route], list, lines, "src/");
                    copied.sort();
                    let mut expected = lines.to_vec();
                    expected.sort_unstable();
                    assert_eq!(
                        (code, copied),
                        (Some(0), expected.iter().map(ToString::to_string).collect()),
                        "{} {route} {list:?} {lines:?}",
                        program.display()
                    );
                    assert_eq!(source, ["a", "d/f", "d/g", "f"]);
                }
            }
        }
    }
}

/// `src/f` has the name the wrong directory gave `d/f`.
#[test]
fn every_route_removes_the_listed_source_file_only() {
    for program in programs() {
        for route in ROUTES {
            let (code, source, copied) = copy(
                &program,
                &[route, "--remove-source-files"],
                List::File,
                &["d/f"],
                "src/",
            );
            let run = format!("{} {route}", program.display());
            assert_eq!(code, Some(0), "{run}");
            assert_eq!(source, ["a", "d/g", "f"], "{run}");
            assert_eq!(copied, ["d/f"], "{run}");
        }
    }
}

/// rsync 3.5.2 exits 2 for the list file and copies nothing: its receiver parses the client's
/// options again for `-M`, opens the list too, and sends it to the sender
/// (pipe.c:143-148). oc-rsync does not copy that failure.
#[test]
fn a_receiver_option_leaves_the_list_to_the_sender() {
    for list in [List::File, List::From0, List::Stdin, List::Pipe] {
        for lines in [&["d/f"][..], &[]] {
            let options = ["-M--nice=1", "--remove-source-files"];
            let (code, source, copied) = copy(&oc_rsync_bin(), &options, list, lines, "src/");
            assert_eq!(
                (
                    code,
                    copied
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .as_slice()
                ),
                (Some(0), lines),
                "{list:?} {lines:?}"
            );
            assert_eq!(
                source.len() + copied.len(),
                4,
                "{list:?} {lines:?}: {source:?}"
            );
        }
    }
}

/// The exit code of a run that must not create the destination.
fn refused(program: &Path, options: &[&str], operands: [&str; 2]) -> Option<i32> {
    let guard = create_tempdir();
    let root = guard.path();
    fs::create_dir_all(root.join("src/d")).expect("mkdir src");
    fs::write(root.join("src/d/f"), "f").expect("write source");
    fs::write(root.join("list"), "d\n").expect("write list");
    let output = Command::new(program)
        .current_dir(root)
        .args(options)
        .args(operands)
        .output()
        .expect("spawn client");
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("{} {options:?}: {stderr}", program.display());
    assert!(!root.join("dst").exists(), "{options:?} created dst");
    output.status.code()
}

/// upstream: options.c:2719 opens the list before the child starts,
/// main.c:1529-1533 refuses a remote one, flist.c:2799 enters the source.
#[test]
fn every_route_refuses_before_it_creates_the_destination() {
    for program in programs() {
        for route in ROUTES {
            let run = |options: &[&str], source| {
                let mut all = vec!["-r", route];
                all.extend(options);
                refused(&program, &all, [source, "dst/"])
            };
            let name = format!("{} {route}", program.display());
            assert_eq!(run(&["--files-from=missing"], "src/"), Some(1), "{name}");
            assert_eq!(run(&["--files-from=:list"], "src/"), Some(1), "{name}");
            let unsummed = ["-c", "--checksum-choice=none", "--files-from=list"];
            assert_eq!(run(&unsummed, "src/"), Some(4), "{name}");
            // `-v` keeps the in-process engine, which exits 24 for a missing
            // source and creates the destination (#9283).
            if route != "-v" {
                assert_eq!(run(&["--files-from=list"], "gone/"), Some(3), "{name}");
            }
        }
    }
}

/// `src/d` is listed without its contents, so no file is summed and the `none`
/// checksum is not refused (flist.c:1819-1820).
#[test]
fn a_listed_directory_without_its_contents_is_not_refused() {
    for program in programs() {
        for route in ROUTES {
            let guard = create_tempdir();
            let root = guard.path();
            fs::create_dir_all(root.join("src/d")).expect("mkdir src");
            fs::write(root.join("src/d/f"), "f").expect("write source");
            fs::write(root.join("list"), "d\n").expect("write list");
            let status = Command::new(&program)
                .current_dir(root)
                .args(["-t", route, "-c", "--checksum-choice=none"])
                .args(["--files-from=list", "src/", "dst/"])
                .status()
                .expect("spawn client");
            let run = format!("{} {route}", program.display());
            assert_eq!(status.code(), Some(0), "{run}");
            assert!(root.join("dst/d").is_dir(), "{run}");
            assert!(!root.join("dst/d/f").exists(), "{run}");
        }
    }
}
