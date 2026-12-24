//! `-K` alone must not widen a receiving server's Landlock sandbox.
//!
//! rsync 3.5.2 opens the parent of a nested entry with
//! `secure_relative_open()` (`syscall.c:3314`), which refuses a directory
//! symlink that leaves the destination, `-K` or not. Only `--insecure-links`
//! turns that off (`syscall.c:139-144` `symlink_optout_allowed()`), so only then
//! does the sandbox need a write rule for the directory behind such a symlink.
//! `--delete` lists that directory in both cases, which needs a read rule.
//!
//! The path checks refuse the write in both cases, so the tree cannot show a
//! rule that is too wide. The tests read the rules the server traces with
//! `--debug=landlock2`.
//!
//! Skip condition (the test passes with a printed reason): the kernel has no
//! Landlock.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

const ALLOWLIST: &str = "landlock: allowlist: ";
const READ_ONLY: &str = "landlock: read-only: ";

const EXTRAS: [&str; 3] = ["dst/x", "dst/a/x", "dst/z/x"];

struct Push {
    _scratch: tempfile::TempDir,
    root: PathBuf,
    output: Output,
}

impl Push {
    /// Pushes `l/f` with `-aK` and `options` through a shim shell into a
    /// destination where `l` is a symlink to `target`.
    fn run(target: &str, options: &[&str]) -> Self {
        let scratch = tempfile::tempdir().expect("temp dir");
        let root = scratch.path().canonicalize().expect("canonical temp dir");
        for dir in ["src/l", "dst/real", "out"] {
            fs::create_dir_all(root.join(dir)).expect("create directory");
        }
        fs::write(root.join("src/l/f"), b"new\n").expect("write source");
        symlink(target, root.join("dst/l")).expect("create destination symlink");
        // Extras on both sides of `l` in the order of the delete pass, and
        // behind it.
        for dir in ["src/a", "src/z", "dst/a", "dst/z", "out/sub"] {
            fs::create_dir(root.join(dir)).expect("create directory");
        }
        for extra in EXTRAS.into_iter().chain(["out/x"]) {
            fs::write(root.join(extra), b"extra").expect("write extra file");
        }
        let shell = root.join("lsh");
        fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod shell");

        let program = env!("CARGO_BIN_EXE_oc-rsync");
        let output = Command::new(program)
            .args(["-aK", "-M--debug=landlock2"])
            .args(options)
            .arg("-e")
            .arg(&shell)
            .arg(format!("--rsync-path={program}"))
            .arg(format!("{}/", root.join("src").display()))
            .arg(format!("lh:{}/", root.join("dst").display()))
            .output()
            .expect("run the push");
        Self {
            _scratch: scratch,
            root,
            output,
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
            + &String::from_utf8_lossy(&self.output.stderr)
    }

    /// The paths the server's sandbox admits for writing, and those for reading
    /// only, relative to the fixture, or `None` on a kernel without Landlock.
    fn rules(&self) -> Option<(Vec<String>, Vec<String>)> {
        let text = self.text();
        if text.contains("landlock: unavailable") {
            eprintln!("skipped: this kernel has no Landlock");
            return None;
        }
        let prefix = format!("{}/", self.root.display());
        let paths = |label: &str| -> Option<Vec<String>> {
            let line = text.lines().find_map(|line| line.strip_prefix(label))?;
            let relative = |path: &str| path.strip_prefix(&prefix).unwrap_or(path).to_owned();
            Some(line.split(", ").map(relative).collect())
        };
        let writable =
            paths(ALLOWLIST).unwrap_or_else(|| panic!("the server traced no allowlist: {text}"));
        Some((writable, paths(READ_ONLY).unwrap_or_default()))
    }
}

#[test]
fn keep_dirlinks_alone_grants_only_reading_behind_a_leaving_symlink() {
    // Without `-M` the opt-out stays on the client, as in rsync 3.5.2.
    for options in [&[][..], &["--insecure-links"]] {
        let push = Push::run("../out", options);
        let Some((writable, readable)) = push.rules() else {
            return;
        };
        assert_eq!(writable, ["dst"], "{options:?}");
        assert_eq!(readable, ["out"], "{options:?}");
        assert_eq!(push.output.status.code(), Some(23), "{:?}", push.output);
        assert!(!push.root.join("out/f").exists(), "{options:?}");
    }
}

/// upstream: `delete.c` lists the directory behind the symlink and only the
/// removals in it are refused. A refused listing would be an I/O error, and the
/// extras after `l` would stay.
#[test]
fn delete_goes_on_after_a_leaving_symlink() {
    for option in ["--delete", "--delete-before", "--delete-after"] {
        let push = Push::run("../out", &[option]);
        if push.rules().is_none() {
            return;
        }
        let text = push.text();
        for extra in EXTRAS {
            assert!(!push.root.join(extra).exists(), "{option} {extra}: {text}");
        }
        assert_eq!(
            fs::read(push.root.join("out/x")).expect("read the outside file"),
            b"extra"
        );
        assert!(push.root.join("out/sub").is_dir(), "{option}");
        assert!(!push.root.join("out/f").exists(), "{option}");
        assert!(!text.contains("opendir"), "{option}: {text}");
        assert_eq!(push.output.status.code(), Some(23), "{option}: {text}");
    }
}

#[test]
fn insecure_links_grants_the_directory_behind_a_leaving_symlink() {
    let push = Push::run("../out", &["-M--insecure-links"]);
    let Some((writable, readable)) = push.rules() else {
        return;
    };
    assert_eq!(writable, ["dst", "out"]);
    assert!(readable.is_empty(), "{readable:?}");
    assert_eq!(
        fs::read(push.root.join("out/f")).expect("read the pushed file"),
        b"new\n"
    );
}

/// The rule for the destination covers a target inside it, so `-K` still
/// writes through such a symlink.
#[test]
fn keep_dirlinks_writes_through_a_symlink_that_stays_inside() {
    let push = Push::run("real", &[]);
    assert_eq!(
        fs::read(push.root.join("dst/real/f")).expect("read the pushed file"),
        b"new\n"
    );
    assert!(push.root.join("dst/l").is_symlink());
    if let Some((writable, readable)) = push.rules() {
        assert_eq!(writable, ["dst"]);
        assert!(readable.is_empty(), "{readable:?}");
    }
}
