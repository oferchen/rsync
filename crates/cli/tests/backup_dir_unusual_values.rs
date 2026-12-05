//! `--backup-dir` values that leave the destination or cannot be created.
//!
//! upstream: options.c:2514-2530 strips leading `./` pairs and appends one
//! slash, so `.//` is `/` and `..` is `../`. The first file that needs backing
//! up runs backup.c:195-210 get_backup_name(), whose make_path() creates the
//! directory:
//!
//! - `..`, `../` and `../..`: `mkdirat(dfd, "..")` reports EEXIST, which
//!   make_path() accepts for a directory (util1.c:244-246). The backup is made
//!   above the destination and the run exits 0.
//! - `/`: syscall.c:779 owner_walk_parent() is left with an empty leaf, so
//!   `mkdirat()` fails, get_backup_name() returns NULL without a message and
//!   rsync.c:898-900 finish_transfer() calls `exit_cleanup(RERR_FILEIO)` (11).
//! - a missing directory followed by `..`, or a directory below one that is
//!   not writable: make_path() fails the same silent way (util1.c:280-281).
//!
//! Each cell runs as a local copy, a push and a pull, the remote side reached
//! through a shell shim with the same binary as `--rsync-path`. The receiver
//! decides the outcome, so all three legs end alike.
//!
//! Every cell asserts the rsync 3.5.2 result measured on glibc. When the 3.5.2
//! oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), each cell also runs 3.5.2 and both results
//! must be equal.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// A source holding a newer `f` and a destination two levels below the
/// fixture directory, so a backup made above the destination stays inside it.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let base = dir.path();
        fs::create_dir(base.join("src")).expect("mkdir src");
        fs::write(base.join("src/f"), b"new content\n").expect("write source");
        fs::create_dir_all(base.join("out/dst/ro")).expect("mkdir destination");
        fs::write(base.join("out/dst/f"), b"old\n").expect("write destination");
        fs::set_permissions(base.join("out/dst/ro"), fs::Permissions::from_mode(0o555))
            .expect("chmod 555");
        let rsh = base.join("rsh");
        fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        Self { dir }
    }

    fn base(&self) -> &Path {
        self.dir.path()
    }

    fn dst(&self) -> PathBuf {
        self.base().join("out/dst")
    }

    /// Runs `client -a --backup-dir=<value> src/ out/dst/` over `leg` and
    /// returns the exit code with stderr.
    fn run(&self, client: &Path, leg: Leg, backup_dir: &str) -> (Option<i32>, String) {
        let src = format!("{}/src/", self.base().display());
        let dst = format!("{}/", self.dst().display());
        let mut command = Command::new(client);
        command.arg("-a").arg(format!("--backup-dir={backup_dir}"));
        if leg != Leg::Local {
            command
                .arg("-e")
                .arg(self.base().join("rsh"))
                .arg(format!("--rsync-path={}", client.display()));
        }
        let (src, dst) = match leg {
            Leg::Local => (src, dst),
            Leg::Push => (src, format!("lh:{dst}")),
            Leg::Pull => (format!("lh:{src}"), dst),
        };
        let output = command.arg(src).arg(dst).output().expect("run rsync");
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn is_root(&self) -> bool {
        fs::metadata(self.base()).expect("stat tempdir").uid() == 0
    }
}

/// Where the receiver runs relative to the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leg {
    Local,
    Push,
    Pull,
}

const LEGS: [Leg; 3] = [Leg::Local, Leg::Push, Leg::Pull];

/// What rsync 3.5.2 does with one `--backup-dir` value.
enum Outcome {
    /// Exit 0, with the old `f` at this path below the fixture directory.
    BackedUp(&'static str),
    /// Exit 11 on the exit line alone, with the destination untouched.
    FileIo,
}

struct Cell {
    name: &'static str,
    backup_dir: &'static str,
    outcome: Outcome,
    /// The cell depends on a directory the user may not write to, which root
    /// may.
    unprivileged_only: bool,
}

const CELLS: [Cell; 7] = [
    Cell {
        name: "the directory above the destination",
        backup_dir: "..",
        outcome: Outcome::BackedUp("out/f"),
        unprivileged_only: false,
    },
    Cell {
        name: "the directory above the destination with a trailing slash",
        backup_dir: "../",
        outcome: Outcome::BackedUp("out/f"),
        unprivileged_only: false,
    },
    Cell {
        name: "two directories above the destination",
        backup_dir: "../..",
        outcome: Outcome::BackedUp("f"),
        unprivileged_only: false,
    },
    Cell {
        name: "a value that strips down to the root directory",
        backup_dir: ".//",
        outcome: Outcome::FileIo,
        unprivileged_only: true,
    },
    Cell {
        name: "the root directory",
        backup_dir: "/",
        outcome: Outcome::FileIo,
        unprivileged_only: true,
    },
    Cell {
        name: "a missing directory followed by ..",
        backup_dir: "nope/..",
        outcome: Outcome::FileIo,
        unprivileged_only: false,
    },
    Cell {
        name: "a directory below one that is not writable",
        backup_dir: "ro/bak",
        outcome: Outcome::FileIo,
        unprivileged_only: true,
    },
];

/// oc, then rsync 3.5.2 when its binary resolves.
fn clients() -> Vec<(&'static str, PathBuf)> {
    let mut clients = vec![("oc", oc_rsync_bin())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        clients.push(("rsync 3.5.2", upstream.binary().to_path_buf()));
    }
    clients
}

fn check(cell: &Cell) {
    for (who, client) in clients() {
        for leg in LEGS {
            check_leg(cell, who, &client, leg);
        }
    }
}

fn check_leg(cell: &Cell, who: &str, client: &Path, leg: Leg) {
    let fixture = Fixture::new();
    let case = format!(
        "--backup-dir={} ({}) / {who} / {leg:?}",
        cell.backup_dir, cell.name
    );
    if cell.unprivileged_only && fixture.is_root() {
        eprintln!("SKIPPED {case}: root may write where the cell expects a refusal");
        return;
    }
    let (code, stderr) = fixture.run(client, leg, cell.backup_dir);
    let destination = fs::read(fixture.dst().join("f")).expect("read destination");
    match cell.outcome {
        Outcome::BackedUp(backup) => {
            assert_eq!(code, Some(0), "{case}: {stderr}");
            assert_eq!(stderr, "", "{case}");
            assert_eq!(destination, b"new content\n", "{case}");
            assert_eq!(
                fs::read(fixture.base().join(backup)).expect("read backup"),
                b"old\n",
                "{case}: the old file is not at {backup}"
            );
        }
        Outcome::FileIo => {
            assert_eq!(code, Some(11), "{case}: {stderr}");
            // upstream: backup.c:206-208 - get_backup_name() fails without
            // a message, so log_exit()'s line is all the receiver prints;
            // its source location is the binary's own. On a pull 3.5.2's
            // sender adds its own exit line, so every line must be an exit
            // line and one of them the receiver's.
            assert!(
                stderr.lines().all(|line| line.contains(" error: ")),
                "{case}: a line other than an exit line in {stderr}"
            );
            assert_eq!(
                stderr
                    .lines()
                    .filter(
                        |line| line.contains("error: error in file IO (code 11) at ")
                            && line.contains("[receiver=")
                    )
                    .count(),
                1,
                "{case}: expected one receiver code-11 exit line in {stderr}"
            );
            assert_eq!(
                destination, b"old\n",
                "{case}: the file was replaced without a backup"
            );
        }
    }
}

#[test]
fn a_backup_dir_above_the_destination_receives_the_backup() {
    for cell in CELLS
        .iter()
        .filter(|cell| matches!(cell.outcome, Outcome::BackedUp(_)))
    {
        check(cell);
    }
}

#[test]
fn a_backup_dir_that_cannot_be_created_ends_the_run_with_file_io() {
    for cell in CELLS
        .iter()
        .filter(|cell| matches!(cell.outcome, Outcome::FileIo))
    {
        check(cell);
    }
}
