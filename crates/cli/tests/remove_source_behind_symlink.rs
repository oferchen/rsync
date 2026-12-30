//! `--remove-source-files` names a file from the directory its operand was
//! entered at, and keeps one that was copied through a symlink out of the
//! directory the symlink is in.
//!
//! rsync 3.5.2 resolves the parent of a sent name from the directory it entered
//! for the operand, one component at a time, and no symlink may leave the
//! directory it is in. The file is copied, reported and kept, exit 23.
//!
//! Each cell also runs rsync 3.5.2 against the same expectation when the oracle
//! resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`).
//!
//! upstream: sender.c:109-159 `secure_sender_parent_fd()`, syscall.c:4239-4325
//! `dpc_dir_fd()`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::process::{Command, Stdio};

use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

const ELOOP: i32 = if cfg!(target_os = "linux") { 40 } else { 62 };

/// The message of the C library for `errno`; musl words it unlike glibc.
fn errno_text(errno: i32) -> String {
    format!("{} ({errno})", logging::strerror(errno))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    Local,
    Push,
    Pull,
}

/// Whether the file arrived, whether it is still at its own place, the exit
/// code and the error lines.
#[derive(Debug, PartialEq)]
struct Outcome {
    copied: bool,
    kept: bool,
    code: Option<i32>,
    errors: Vec<String>,
}

/// Adds the row `cell` to `bad` when it is not as expected, so that one bad row
/// does not hide those after it.
fn compare<T: std::fmt::Debug + PartialEq>(
    bad: &mut Vec<String>,
    cell: String,
    found: T,
    expected: T,
) {
    if found != expected {
        bad.push(format!(
            "{cell}\n     found: {found:?}\n  expected: {expected:?}"
        ));
    }
}

/// Copies `operand` with `options`. `file` is where the file really is. A leading `ROOT` in `operand` and in the error
/// lines stands for the test directory, `REST` for its path without the slash.
///
/// `src/out` leads to `other`, `src/in` to `src/real` beside it, and
/// `src/deep/up` to `src/real`, which is inside `src` but not inside `src/deep`.
fn send(program: &Path, route: Route, options: &[&str], operand: &str, file: &str) -> Outcome {
    let guard = create_tempdir();
    let root = guard.path();
    for dir in ["other", "src/real", "src/deep"] {
        fs::create_dir_all(root.join(dir)).expect("mkdir");
    }
    for name in ["other/f", "src/real/f"] {
        fs::write(root.join(name), name).expect("write");
    }
    symlink("../other", root.join("src/out")).expect("leaving link");
    symlink("real", root.join("src/in")).expect("link beside");
    symlink("../real", root.join("src/deep/up")).expect("link up");
    symlink(root.join("other"), root.join("src/abs")).expect("absolute link");
    fs::write(root.join("list"), format!("{operand}\n")).expect("write list");
    let shell = root.join("rsh");
    fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");

    let mut command = Command::new(program);
    command
        .args(["-rt", "--remove-source-files"])
        .args(options)
        .current_dir(root)
        .stdin(Stdio::null());
    if route != Route::Local {
        command.args(["-e", "./rsh", "--rsync-path"]).arg(program);
    }
    let operand = &operand.replace("ROOT", &root.display().to_string());
    let source = if options.contains(&"--files-from=list") {
        "src/"
    } else {
        operand
    };
    let absolute = |name: &str| {
        if name.starts_with('/') {
            format!("h:{name}")
        } else {
            format!("h:{}/{name}", root.display())
        }
    };
    let prefix = root.display().to_string();
    match route {
        Route::Local => command.args([source, "dst/"]),
        Route::Push => command.arg(source).arg(absolute("dst/")),
        Route::Pull => command.arg(absolute(source)).arg("dst/"),
    };
    let output = command.output().expect("run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    Outcome {
        copied: walk(&root.join("dst"))
            .iter()
            .any(|content| content == file),
        kept: root.join(file).exists(),
        code: output.status.code(),
        errors: stderr
            .lines()
            .filter_map(|line| line.split_once("rsync: "))
            .map(|(_, text)| text.replace(&prefix, "ROOT").replace(&prefix[1..], "REST"))
            .collect(),
    }
}

/// The contents of every file below `dir`.
fn walk(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else if let Ok(content) = fs::read_to_string(&path) {
            found.push(content);
        }
    }
    found
}

fn programs() -> Vec<std::path::PathBuf> {
    let upstream = require_upstream_rsync(UpstreamVersion::V3_5_2);
    std::iter::once(oc_rsync_bin())
        .chain(upstream.map(|upstream| upstream.binary().to_path_buf()))
        .collect()
}

/// WHY: the file behind the link belongs to another directory, which nobody
/// asked to empty. It was deleted with exit 0.
#[test]
fn a_file_behind_a_leaving_link_is_kept() {
    let cells: &[(Route, &[&str], &str, &str, &str)] = &[
        (Route::Local, &["-R"], "src/out/f", "src/out/f", "other/f"),
        (Route::Local, &["-R"], "src/./out/f", "out/f", "other/f"),
        (Route::Local, &["-R"], "src/out/", "src/out/f", "other/f"),
        (Route::Local, &["-LR"], "src/./out/f", "out/f", "other/f"),
        (
            Route::Local,
            &["-R", "--delay-updates"],
            "src/./out/f",
            "out/f",
            "other/f",
        ),
        (
            Route::Local,
            &["-R"],
            "src/./deep/up/f",
            "deep/up/f",
            "src/real/f",
        ),
        (
            Route::Local,
            &["-L", "--files-from=list"],
            "out/f",
            "out/f",
            "other/f",
        ),
        (
            Route::Local,
            &["-k", "--files-from=list"],
            "out/f",
            "out/f",
            "other/f",
        ),
        (
            Route::Local,
            &["--copy-unsafe-links", "--files-from=list"],
            "out/f",
            "out/f",
            "other/f",
        ),
        (Route::Push, &["-R"], "src/out/f", "src/out/f", "other/f"),
        (Route::Push, &["-R"], "src/./out/f", "out/f", "other/f"),
        (
            Route::Push,
            &["-R"],
            "src/./deep/up/f",
            "deep/up/f",
            "src/real/f",
        ),
        (
            Route::Push,
            &["-L", "--files-from=list"],
            "out/f",
            "out/f",
            "other/f",
        ),
        (Route::Pull, &["-R"], "src/./out/f", "out/f", "other/f"),
        (Route::Local, &["-R"], "src/./abs/f", "abs/f", "other/f"),
        (
            Route::Local,
            &["-R"],
            "ROOT/src/abs/f",
            "ROOT/src/abs/f",
            "other/f",
        ),
        (
            Route::Push,
            &["-R"],
            "ROOT/src/abs/f",
            "ROOT/src/abs/f",
            "other/f",
        ),
        (
            Route::Pull,
            &["-R"],
            "ROOT/src/abs/f",
            "ROOT/src/abs/f",
            "other/f",
        ),
        // Unlike an absolute name, one behind a leading `/./` may not leave the
        // directory a link is in, although `src/out` stays below `/`.
        (
            Route::Local,
            &["-R"],
            "/.ROOT/src/out/f",
            "REST/src/out/f",
            "other/f",
        ),
        (
            Route::Push,
            &["-R"],
            "/.ROOT/src/out/f",
            "REST/src/out/f",
            "other/f",
        ),
        (
            Route::Pull,
            &["-R"],
            "/.ROOT/src/out/f",
            "REST/src/out/f",
            "other/f",
        ),
        (
            Route::Pull,
            &["-R"],
            "src/./deep/up/f",
            "deep/up/f",
            "src/real/f",
        ),
    ];
    let mut bad = Vec::new();
    for program in programs() {
        for &(route, options, operand, name, file) in cells {
            compare(
                &mut bad,
                format!("{}: {route:?} {options:?} {operand}", program.display()),
                send(&program, route, options, operand, file),
                Outcome {
                    copied: true,
                    kept: true,
                    code: Some(23),
                    errors: vec![format!(
                        "[sender] sender failed to secure-open-parent {name}: {}",
                        errno_text(ELOOP)
                    )],
                },
            );
        }
    }
    assert!(
        bad.is_empty(),
        "{} bad rows:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// WHY: a link to a directory beside it stays in its directory, so its files
/// are removed as asked, and `--insecure-links` lifts the rule.
#[test]
fn a_file_behind_an_allowed_link_is_removed() {
    let cells: &[(&[&str], &str, &str)] = &[
        (&["-R"], "src/in/f", "src/real/f"),
        (&["-R"], "src/./in/f", "src/real/f"),
        (&["-R"], "src/./real/f", "src/real/f"),
        (&["-R"], "ROOT/src/real/f", "src/real/f"),
        (&["-R"], "ROOT/src/in/f", "src/real/f"),
        // An absolute name is resolved in one walk from `/`, which `src/out`
        // does not leave.
        (&["-R"], "ROOT/src/out/f", "other/f"),
        (&["-L", "--files-from=list"], "in/f", "src/real/f"),
        (&["-R", "--insecure-links"], "src/./out/f", "other/f"),
    ];
    let mut bad = Vec::new();
    for program in programs() {
        for route in [Route::Local, Route::Push] {
            for &(options, operand, file) in cells {
                compare(
                    &mut bad,
                    format!("{}: {route:?} {options:?} {operand}", program.display()),
                    send(&program, route, options, operand, file),
                    Outcome {
                        copied: true,
                        kept: false,
                        code: Some(0),
                        errors: Vec::new(),
                    },
                );
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} bad rows:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// WHY: with `--delay-updates` the sources are removed after the last operand,
/// and each file is still named from its own `/./` directory. One was left
/// behind with exit 0. `b/x` was not asked for and has the name of a file that
/// was.
#[test]
fn a_late_removal_starts_at_the_directory_of_its_own_operand() {
    let list: &[&str] = &["--files-from=list", "src/"];
    let operands: &[&str] = &["-R", "src/a/./x", "src/b/./y", "src/b/./z"];
    let absolute: &[&str] = &["-R", "ROOT/src/a/x", "src/b/./y", "src/b/./z"];
    let mut bad = Vec::new();
    for program in programs() {
        for names in [list, operands, absolute] {
            for options in [
                &["--delay-updates"][..],
                &["--delay-updates", "-H"],
                &["--delay-updates", "--copy-unsafe-links"],
                &["--delay-updates", "--insecure-links"],
            ] {
                let guard = create_tempdir();
                let root = guard.path();
                for dir in ["src/a", "src/b"] {
                    fs::create_dir_all(root.join(dir)).expect("mkdir");
                }
                fs::write(root.join("src/a/x"), "linked").expect("write");
                fs::hard_link(root.join("src/a/x"), root.join("src/b/y")).expect("link");
                fs::write(root.join("src/b/z"), "last").expect("write");
                fs::write(root.join("src/b/x"), "unlisted").expect("write");
                fs::write(root.join("list"), "a/./x\nb/./y\nb/./z\n").expect("write list");

                let sources = names
                    .iter()
                    .map(|name| name.replace("ROOT", &root.display().to_string()));
                let output = Command::new(&program)
                    .args(["-t", "--remove-source-files"])
                    .args(options)
                    .args(sources)
                    .arg("dst/")
                    .current_dir(root)
                    .stdin(Stdio::null())
                    .output()
                    .expect("run");
                let mut copied = walk(&root.join("dst"));
                copied.sort();
                let cell = format!(
                    "{}: {options:?} {names:?}: {}",
                    program.display(),
                    String::from_utf8_lossy(&output.stderr)
                );
                let words = |text: &[&str]| -> Vec<String> {
                    text.iter().map(ToString::to_string).collect()
                };
                compare(
                    &mut bad,
                    cell,
                    (output.status.code(), copied, walk(&root.join("src"))),
                    (
                        Some(0),
                        words(&["last", "linked", "linked"]),
                        words(&["unlisted"]),
                    ),
                );
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} bad rows:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// WHY: without `--relative` there is no `/./` directory to go back to; each
/// file is removed from the operand directory that is still held.
#[test]
fn a_late_removal_without_relative_uses_the_held_operand() {
    for program in programs() {
        let guard = create_tempdir();
        let root = guard.path();
        for (dir, name) in [("src/a", "x"), ("src/b", "y")] {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
            fs::write(root.join(dir).join(name), name).expect("write");
        }
        let output = Command::new(&program)
            .args(["-rt", "--delay-updates", "--remove-source-files"])
            .args(["src/a/", "src/b/", "dst/"])
            .current_dir(root)
            .stdin(Stdio::null())
            .output()
            .expect("run");
        let mut copied = walk(&root.join("dst"));
        copied.sort();
        let cell = format!(
            "{}: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(0), "{cell}");
        assert_eq!(copied, ["x", "y"], "{cell}");
        assert!(walk(&root.join("src")).is_empty(), "{cell}");
    }
}
