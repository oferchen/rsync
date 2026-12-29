//! A receiver that cannot create the staging directory a completed file is
//! moved into under `--delay-updates` drops that one file, says so, goes on,
//! and exits 23, as rsync 3.5.3 does:
//!
//! ```c
//! /* receiver.c recv_files() */
//!         } else if (keep_partial && partialptr && (!one_inplace || delay_updates)) {
//!                 if (!handle_partial_dir(partialptr, PDIR_CREATE)) {
//!                         rprintf(FERROR_XFER,
//!                                 "Unable to create partial-dir for %s -- discarding %s.\n",
//!                                 local_name ? local_name : f_name(file, NULL),
//!                                 recv_ok ? "completed file" : "partial file");
//!                         do_unlink_at(fnametmp);
//!                         recv_ok = -1;
//! ```
//!
//! `FERROR_XFER` sets `got_xfer_error`. rsync 3.5.2 printed the line at
//! `FERROR` and exited 0 with nothing delivered.
//!
//! Every cell copies `a` then `b` where the temp create succeeds and only the
//! staging-dir create fails. It runs over each receiver: a local copy, a push
//! to a server, a pull received by the client, and both ways with a daemon.
//!
//! Skip conditions (the test passes with a printed reason): running as root,
//! which bypasses the 0555 mode the fixture relies on.

#![cfg(unix)]

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use test_support::inetd_server::{InetdCommand, InetdServer};

fn oc_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// An SSH-shaped remote-shell shim: drop the options and the host
/// placeholder, then exec the server command locally.
fn write_rsh_shim(dir: &Path) -> PathBuf {
    let script = dir.join("fake_rsh.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do case \"$1\" in -*) shift ;; *) break ;; esac; done\n\
         shift || true\n\
         exec \"$@\"\n",
    )
    .expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    script
}

/// Serves the directories `src` and `dst` as modules.
fn daemon(root: &Path) -> InetdServer {
    let at = root.display();
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "use chroot = no\nread only = no\npid file = {at}/pid\nlog file = {at}/log\n\
             [src]\npath = {at}/src\n[dst]\npath = {at}/dst\n"
        ),
    )
    .expect("write daemon config");
    let command = InetdCommand::discarding_stderr(oc_binary())
        .expect("open /dev/null")
        .arg(format!("--config={}", config.display()));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind daemon listener");
    InetdServer::start(listener, command).expect("start daemon")
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod fixture");
}

/// The last line of a run with a transfer error.
const SUMMARY: &str =
    "error: some files/attrs were not transferred (see previous errors) (code 23) at ";

/// Which receiver a cell drives.
#[derive(Clone, Copy, Debug)]
enum Transport {
    /// A push to a `--server` receiver through the rsh shim.
    Push,
    /// A pull, received by the client.
    Pull,
    /// A local copy, received by the engine in-process.
    Local,
    /// A push to a daemon module.
    DaemonPush,
    /// A pull from a daemon module, received by the client.
    DaemonPull,
}

/// Where the completed file is staged.
#[derive(Clone, Copy, Debug)]
enum Staging {
    /// `--delay-updates` alone: upstream's implicit `.~tmp~` beside the file.
    Implicit,
    /// `--partial-dir=.pd`, relative to the destination directory.
    Relative,
    /// `--partial-dir=<root>/apd/x`, an absolute directory to create.
    Absolute,
    /// `--partial-dir=ro/p`, below a read-only directory of the destination.
    /// The destination itself is writable, so no `--temp-dir` is needed.
    Nested,
}

/// Copies `a` and `b` into `<root>/dst` with `--delay-updates` staged per
/// `staging`, the staging parent sealed 0555 for the run, and asserts 3.5.3's
/// outcome.
fn check_cell(transport: Transport, staging: Staging) {
    let cell = format!("{staging:?} ({transport:?})");
    let dir = test_support::create_tempdir();
    let root = dir.path();
    if fs::metadata(root).expect("stat tempdir").uid() == 0 {
        eprintln!("SKIPPED {cell}: root bypasses the 0555 fixture");
        return;
    }
    for dir in ["src", "dst", "tmp", "apd"] {
        fs::create_dir_all(root.join(dir)).expect("create fixture dir");
    }
    fs::write(root.join("src/a"), b"payload-a\n").expect("seed a");
    fs::write(root.join("src/b"), b"payload-b\n").expect("seed b");

    let binary = oc_binary();
    let mut command = Command::new(&binary);
    command.arg("--delay-updates");
    if !matches!(staging, Staging::Nested) {
        command.arg(format!("--temp-dir={}", root.join("tmp").display()));
    }
    let sealed = match staging {
        Staging::Implicit => "dst",
        Staging::Relative => {
            command.arg("--partial-dir=.pd");
            "dst"
        }
        Staging::Absolute => {
            command.arg(format!("--partial-dir={}", root.join("apd/x").display()));
            "apd"
        }
        Staging::Nested => {
            command.arg("--partial-dir=ro/p");
            fs::create_dir(root.join("dst/ro")).expect("create read-only dir");
            "dst/ro"
        }
    };
    let server =
        matches!(transport, Transport::DaemonPush | Transport::DaemonPull).then(|| daemon(root));
    let module = |path: &str| {
        let port = server.as_ref().expect("a daemon cell").port();
        format!("rsync://127.0.0.1:{port}/{path}")
    };
    let src = |name: &str| root.join("src").join(name).display().to_string();
    let dst = format!("{}/", root.join("dst").display());
    let (sources, dst) = match transport {
        Transport::Local => ([src("a"), src("b")], dst),
        Transport::Push => ([src("a"), src("b")], format!("localhost:{dst}")),
        Transport::Pull => (
            [
                format!("localhost:{}", src("a")),
                format!("localhost:{}", src("b")),
            ],
            dst,
        ),
        Transport::DaemonPush => ([src("a"), src("b")], module("dst/")),
        Transport::DaemonPull => ([module("src/a"), module("src/b")], dst),
    };
    if matches!(transport, Transport::Push | Transport::Pull) {
        command
            .arg("--rsh")
            .arg(write_rsh_shim(root))
            .arg("--rsync-path")
            .arg(&binary);
    }
    set_mode(&root.join(sealed), 0o555);
    let output = command.args(sources).arg(dst).output().expect("run copy");
    set_mode(&root.join(sealed), 0o755);
    if let Some(server) = server {
        server.finish().expect("the daemon session ends");
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.contains(SUMMARY))
        .collect();
    assert_eq!(
        lines,
        [
            "Unable to create partial-dir for a -- discarding completed file.",
            "Unable to create partial-dir for b -- discarding completed file.",
        ],
        "{cell}: each file reports upstream's line, in file-list order, and nothing else"
    );
    assert_eq!(
        output.status.code(),
        Some(23),
        "{cell}: a file that was not delivered is a transfer error"
    );
    assert!(stderr.contains(SUMMARY), "{cell}: {stderr}");
    for gone in ["dst/a", "dst/b"] {
        assert!(!root.join(gone).exists(), "{cell}: {gone} is discarded");
    }
    let leftover: Vec<_> = fs::read_dir(root.join("tmp"))
        .expect("read temp dir")
        .map(|entry| entry.expect("temp entry").file_name())
        .collect();
    assert!(
        leftover.is_empty(),
        "{cell}: the temp files are unlinked, found {leftover:?}"
    );
    let left_in_dst: Vec<_> = fs::read_dir(root.join("dst"))
        .expect("read destination")
        .map(|entry| entry.expect("destination entry").file_name())
        .filter(|name| name != "ro")
        .collect();
    assert!(
        left_in_dst.is_empty(),
        "{cell}: nothing is left in the destination, found {left_in_dst:?}"
    );
}

#[test]
fn a_failed_delay_updates_staging_dir_discards_each_file() {
    for transport in [Transport::Push, Transport::Pull, Transport::Local] {
        check_cell(transport, Staging::Implicit);
    }
}

#[test]
fn a_failed_relative_partial_dir_discards_each_file() {
    for transport in [Transport::Push, Transport::Pull, Transport::Local] {
        check_cell(transport, Staging::Relative);
    }
}

#[test]
fn a_failed_absolute_partial_dir_discards_each_file() {
    for transport in [Transport::Push, Transport::Pull, Transport::Local] {
        check_cell(transport, Staging::Absolute);
    }
}

#[test]
fn a_failed_nested_partial_dir_discards_each_file_on_every_route() {
    for transport in [
        Transport::Local,
        Transport::Push,
        Transport::Pull,
        Transport::DaemonPush,
        Transport::DaemonPull,
    ] {
        check_cell(transport, Staging::Nested);
    }
}
