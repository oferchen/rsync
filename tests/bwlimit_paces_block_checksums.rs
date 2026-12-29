//! `--bwlimit` also limits the block checksums that the receiving side sends for
//! files it already has.
//!
//! The file is the same on both sides and only its time differs, so the answer
//! is a few bytes and nothing but the checksums takes time.
//!
//! # Upstream Reference
//!
//! - `main.c` `do_recv()` - only the forked receiver clears `bwlimit_writemax`;
//!   the generator, which writes the checksums, keeps it
//! - `io.c` `sleep_for_bwlimit()`

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use test_support::inetd_server::{InetdCommand, InetdServer, reserve_port};

/// At `-B700` its checksums are about 18 KB.
const SIZE: usize = 2 * 1024 * 1024;

/// In KiB per second.
const LIMIT: &str = "--bwlimit=4";

/// Less than the 4.4 seconds that 18 KB take at [`LIMIT`]. A lower bound only: a
/// busy host makes a copy slower, never faster.
const AT_LEAST: Duration = Duration::from_secs(3);

struct Trees {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Trees {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let content: Vec<u8> = (0..SIZE as u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        for dir in ["src", "dst"] {
            fs::create_dir(root.join(dir)).expect("create dir");
            fs::write(root.join(dir).join("f"), &content).expect("write file");
        }
        let rsh = root.join("rsh");
        fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        Self { _temp: temp, root }
    }

    fn file(&self, dir: &str) -> String {
        self.root.join(dir).join("f").display().to_string()
    }

    /// Runs the copy, which must take at least [`AT_LEAST`].
    fn assert_paced(&self, options: &[&str], from: &str, to: &str) {
        let started = Instant::now();
        let output = Command::new(oc())
            .args(["-I", "--no-whole-file", "-B700"])
            .arg(format!("--rsh={}", self.root.join("rsh").display()))
            .arg(format!("--rsync-path={}", oc().display()))
            .args(options)
            .args([from, to])
            .output()
            .expect("run the client");
        let elapsed = started.elapsed();
        assert!(output.status.success(), "{output:?}");
        assert!(elapsed >= AT_LEAST, "the copy took only {elapsed:?}");
    }
}

fn oc() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// Here the client sends the checksums.
#[test]
fn a_pull_limits_the_clients_checksums() {
    let trees = Trees::new();
    let from = format!("host:{}", trees.file("src"));
    trees.assert_paced(&[LIMIT], &from, &trees.file("dst"));
}

/// Here the server sends them, with the limit that the client passed on.
#[test]
fn a_push_limits_the_servers_checksums() {
    let trees = Trees::new();
    let to = format!("host:{}", trees.file("dst"));
    trees.assert_paced(&[LIMIT], &trees.file("src"), &to);
}

/// The daemon's own limit covers its checksums when the client asks for none.
#[test]
fn a_push_to_a_limited_daemon_limits_the_daemons_checksums() {
    let trees = Trees::new();
    let port = reserve_port().expect("a loopback port");
    let config = trees.root.join("rsyncd.conf");
    let text = format!(
        "port = {port}\nuse chroot = no\n[m]\n\tpath = {}\n\tread only = no\n",
        trees.root.join("dst").display()
    );
    fs::write(&config, text).expect("write config");
    let command = InetdCommand::discarding_stderr(oc())
        .expect("open /dev/null")
        .arg(LIMIT)
        .arg(format!("--config={}", config.display()));
    let _daemon = InetdServer::start_reserved(port, command).expect("start daemon");
    let to = format!("rsync://127.0.0.1:{port}/m/f");
    trees.assert_paced(&[], &trees.file("src"), &to);
}
