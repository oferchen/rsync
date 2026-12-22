//! A receiver skips the files its sender cannot open and takes in all others,
//! wherever the unreadable ones sit and however large their neighbours are.
//!
//! The sender reports a file it cannot open as a message (`MSG_NO_SEND`,
//! sender.c:733), and messages leave ahead of file data that is still buffered
//! (io.c:628-636). Behind a file of 64 KiB or more, the message therefore
//! arrives in the middle of that file's data. rsync 3.5.2 handles it and reads
//! on (io.c:1854-1863); an oc receiver took it for the end of the read, exited
//! with code 11 and left the destination without that file and all after it.
//!
//! Every cell puts oc on the receiving side, with an oc sender and, when a
//! 3.5.2 binary is available, with that as the sender. MEASURED with rsync
//! 3.5.2 on both ends: each cell exits 23 and copies every readable file.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use test_support::deadline::{Deadlined, run_deadlined};
use test_support::{UpstreamVersion, require_upstream_rsync};

/// Generous for a debug build; only a hang can reach it.
const BUDGET: Duration = Duration::from_secs(120);

/// upstream: errcode.h `RERR_PARTIAL`.
const RERR_PARTIAL: i32 = 23;

/// Larger than any buffer between the sender's file read and the socket, so
/// that part of the file is still on its way when the next open fails.
const LARGE: usize = 200_000;
const SMALL: usize = 5;

/// Name, size, and whether the sender can open it.
type Source = (&'static str, usize, bool);

const MIDDLE: &[Source] = &[("a", LARGE, true), ("b", SMALL, false), ("c", SMALL, true)];

/// Where the unreadable files sit.
const LAYOUTS: &[&[Source]] = &[
    &[("a", SMALL, false), ("b", LARGE, true), ("c", SMALL, true)],
    MIDDLE,
    &[("a", LARGE, true), ("b", LARGE, true), ("c", SMALL, false)],
    &[
        ("a", LARGE, true),
        ("b", SMALL, false),
        ("c", SMALL, false),
        ("d", SMALL, false),
        ("e", SMALL, true),
    ],
    &[
        ("a", LARGE, true),
        ("b", SMALL, false),
        ("c", LARGE, true),
        ("d", SMALL, false),
        ("e", LARGE, true),
        ("f", SMALL, false),
    ],
];

/// Options that change how replies are read. `-vv` adds rows that are answered
/// without file data, `-z` reads the data through a decompressor.
const OPTIONS: &[&[&str]] = &[
    &["-z"],
    &["-vv"],
    &["--no-inc-recursive"],
    &["--protocol=30"],
    &["--remove-source-files"],
];

#[derive(Clone, Copy, Debug)]
enum Leg {
    ShellPush,
    ShellPull,
    DaemonPush,
    DaemonPull,
}

fn oc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn content(name: &str, size: usize) -> Vec<u8> {
    name.bytes().cycle().take(size).collect()
}

/// The regular files of `dir`, by name.
fn files(dir: &Path) -> BTreeMap<String, usize> {
    fs::read_dir(dir)
        .expect("read directory")
        .map(|entry| {
            let entry = entry.expect("directory entry");
            let size = entry.metadata().expect("stat").len() as usize;
            (entry.file_name().into_string().expect("UTF-8 name"), size)
        })
        .collect()
}

/// Writes `sources` below `root/src` and creates `root/dst`.
///
/// Returns `None` when this user can read a mode-000 file (root, or
/// `CAP_DAC_OVERRIDE`): the sender would then send every file.
fn fixture(sources: &[Source]) -> Option<TempDir> {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir(&src).expect("create src");
    fs::create_dir(temp.path().join("dst")).expect("create dst");
    for &(name, size, readable) in sources {
        let path = src.join(name);
        fs::write(&path, content(name, size)).expect("write source");
        if !readable {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
            if fs::File::open(&path).is_ok() {
                eprintln!("skipping: this user can read a mode-000 file");
                return None;
            }
        }
    }
    Some(temp)
}

/// Runs one transfer from `src/` to `dst/` with oc receiving, and returns the
/// exit code and the client's stderr.
fn transfer(root: &Path, sender: &Path, leg: Leg, options: &[&str]) -> (i32, String) {
    let receiver = oc();
    let (client, server) = match leg {
        Leg::ShellPush | Leg::DaemonPush => (sender, receiver.as_path()),
        Leg::ShellPull | Leg::DaemonPull => (receiver.as_path(), sender),
    };
    let mut command = Command::new(client);
    command.arg("-a").args(options).current_dir(root);
    let remote = match leg {
        Leg::ShellPush | Leg::ShellPull => {
            let rsh = root.join("rsh");
            fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
            fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
            command
                .arg("-e")
                .arg(&rsh)
                .arg(format!("--rsync-path={}", server.display()));
            format!("localhost:{}", root.display())
        }
        Leg::DaemonPush | Leg::DaemonPull => {
            let conf = root.join("rsyncd.conf");
            fs::write(
                &conf,
                format!(
                    "use chroot = no\n[m]\npath = {}\nread only = no\n",
                    root.display()
                ),
            )
            .expect("write config");
            command.env(
                "RSYNC_CONNECT_PROG",
                format!("{} --daemon --config={}", server.display(), conf.display()),
            );
            "rsync://localhost/m".to_owned()
        }
    };
    match leg {
        Leg::ShellPush | Leg::DaemonPush => {
            command.arg("src/").arg(format!("{remote}/dst/"));
        }
        Leg::ShellPull | Leg::DaemonPull => {
            command.arg(format!("{remote}/src/")).arg("dst/");
        }
    }
    match run_deadlined(&mut command, BUDGET).expect("spawn client") {
        Deadlined::Finished { status, stderr, .. } => (
            status.code().expect("exit code"),
            String::from_utf8_lossy(&stderr).into_owned(),
        ),
        Deadlined::Expired { budget, stderr, .. } => panic!(
            "{leg:?} {options:?} did not finish within {budget:?}: {}",
            String::from_utf8_lossy(&stderr)
        ),
    }
}

/// Runs one cell on every leg: exit 23, every readable file complete, no
/// unreadable one created, and no source removed that was not copied.
fn check(sender: &Path, sources: &[Source], options: &[&str]) {
    for leg in [
        Leg::ShellPush,
        Leg::ShellPull,
        Leg::DaemonPush,
        Leg::DaemonPull,
    ] {
        let Some(temp) = fixture(sources) else {
            return;
        };
        let root = temp.path();
        let (code, stderr) = transfer(root, sender, leg, options);
        let label = format!("{leg:?} {options:?} {sources:?} from {}", sender.display());
        assert_eq!(code, RERR_PARTIAL, "{label}: {stderr}");

        let sized = |keep: fn(bool) -> bool| -> BTreeMap<String, usize> {
            sources
                .iter()
                .filter(|&&(_, _, readable)| keep(readable))
                .map(|&(name, size, _)| (name.to_owned(), size))
                .collect()
        };
        let dst = root.join("dst");
        assert_eq!(files(&dst), sized(|readable| readable), "{label}: {stderr}");
        for (name, size) in files(&dst) {
            assert!(
                fs::read(dst.join(&name)).expect("read copy") == content(&name, size),
                "{label}: {name} differs"
            );
        }
        let left = if options.contains(&"--remove-source-files") {
            sized(|readable| !readable)
        } else {
            sized(|_| true)
        };
        assert_eq!(files(&root.join("src")), left, "{label}: {stderr}");
    }
}

#[test]
fn an_oc_receiver_skips_only_the_files_an_oc_sender_declines() {
    for layout in LAYOUTS {
        check(&oc(), layout, &[]);
    }
}

#[test]
fn an_oc_receiver_skips_only_the_files_a_3_5_2_sender_declines() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    for layout in LAYOUTS {
        check(upstream.binary(), layout, &[]);
    }
}

#[test]
fn options_do_not_change_what_an_oc_receiver_skips() {
    for options in OPTIONS {
        check(&oc(), MIDDLE, options);
    }
}

#[test]
fn options_do_not_change_what_is_skipped_from_a_3_5_2_sender() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    for options in OPTIONS {
        check(upstream.binary(), MIDDLE, options);
    }
}
