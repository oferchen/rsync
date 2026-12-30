//! A push or pull goes on when the receiving side has more requests to write than
//! the connection holds, while the sender is busy writing file data.
//!
//! Small blocks make large requests: the checksums of one 512 KiB file at `-B700`
//! are about 4.5 KB, and up to 64 files are asked for at a time. The sender does
//! not read them while it writes the content of the first one, and it can only
//! write when that is read. A receiving side that waits for room for its
//! requests then waits for ever, and so does the sender.
//!
//! `--timeout` ends a run in which nothing moves, so a hang fails with exit code 30
//! and the name of the process that waited.
//!
//! upstream: io.c `perform_io()` reads while it waits to write; main.c do_recv()
//! has a process of its own for each direction.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use test_support::oc_daemon::OcDaemon;

const FILES: u32 = 100;
const SIZE: usize = 512 * 1024;
const SMALL_BUFFERS: &str = "SO_SNDBUF=4096,SO_RCVBUF=4096";

/// Bytes that depend on `seed` alone and that no other seed repeats.
fn content(seed: u32) -> Vec<u8> {
    let mut state = u64::from(seed) + 1;
    let mut data = Vec::with_capacity(SIZE);
    while data.len() < SIZE {
        // splitmix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut word = state;
        word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        data.extend_from_slice(&(word ^ (word >> 31)).to_le_bytes());
    }
    data
}

/// A source of [`FILES`] files and a destination with an old, different version of
/// each.
struct Trees {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Trees {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        for (dir, seeds) in [("src", 0), ("dst", FILES)] {
            fs::create_dir(root.join(dir)).expect("create dir");
            for n in 0..FILES {
                fs::write(root.join(dir).join(format!("f{n}")), content(seeds + n))
                    .expect("write file");
            }
        }
        Self { _temp: temp, root }
    }

    /// Options for a remote shell that runs the server here.
    fn remote_shell(&self) -> [String; 2] {
        let rsh = self.root.join("rsh");
        fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        [
            format!("--rsh={}", rsh.display()),
            format!("--rsync-path={}", oc().display()),
        ]
    }

    fn dir(&self, name: &str) -> String {
        format!("{}/", self.root.join(name).display())
    }

    /// A daemon with small socket buffers that serves both directories.
    fn daemon(&self) -> OcDaemon {
        let config = self.root.join("rsyncd.conf");
        let module = |name: &str, read_only: &str| {
            format!(
                "[{name}]\npath = {}\nread only = {read_only}\n",
                self.root.join(name).display()
            )
        };
        let text = format!(
            "use chroot = no\nsocket options = {SMALL_BUFFERS}\n{}{}",
            module("src", "yes"),
            module("dst", "no")
        );
        fs::write(&config, text).expect("write config");
        OcDaemon::builder(&config)
            .env("OC_RSYNC_DAEMON_SECCOMP", "0")
            .spawn()
            .expect("start daemon")
    }

    /// Runs the copy and compares every file.
    fn copy(&self, options: &[&str], from: &str, to: &str) {
        let output = Command::new(oc())
            .current_dir(&self.root)
            .args(["-rI", "-B700", "--timeout=60"])
            .args(options)
            .args([from, to])
            .output()
            .expect("run oc-rsync");
        assert!(
            output.status.success(),
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        for n in 0..FILES {
            let copied = fs::read(self.root.join(format!("dst/f{n}"))).expect("read copy");
            assert!(copied == content(n), "f{n} differs from its source");
        }
    }
}

fn oc() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// WHY: the daemon writes the requests and reads the client's file data.
#[test]
fn a_push_to_a_daemon_ends() {
    let trees = Trees::new();
    let daemon = trees.daemon();
    let to = format!("rsync://127.0.0.1:{}/dst/", daemon.port());
    let sockopts = format!("--sockopts={SMALL_BUFFERS}");
    trees.copy(&[&sockopts], &trees.dir("src"), &to);
}

/// WHY: here the client writes the requests and reads the daemon's file data.
#[test]
fn a_pull_from_a_daemon_ends() {
    let trees = Trees::new();
    let daemon = trees.daemon();
    let from = format!("rsync://127.0.0.1:{}/src/", daemon.port());
    let sockopts = format!("--sockopts={SMALL_BUFFERS}");
    trees.copy(&[&sockopts], &from, &trees.dir("dst"));
}

/// WHY: a server started by a remote shell receives over two pipes or sockets
/// instead of one, and has the same single thread for both.
#[test]
fn a_push_over_a_remote_shell_ends() {
    let trees = Trees::new();
    let [rsh, path] = trees.remote_shell();
    let to = format!("localhost:{}", trees.dir("dst"));
    trees.copy(&[&rsh, &path], &trees.dir("src"), &to);
}

/// WHY: here the client receives, over the two descriptors of the remote shell.
#[test]
fn a_pull_over_a_remote_shell_ends() {
    let trees = Trees::new();
    let [rsh, path] = trees.remote_shell();
    let from = format!("localhost:{}", trees.dir("src"));
    trees.copy(&[&rsh, &path], &from, &trees.dir("dst"));
}
