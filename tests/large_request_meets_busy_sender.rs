//! A pull goes on when one request is larger than the connection holds, while the
//! sender is busy writing a file list.
//!
//! The first file has 40 MiB, and at `-B700` its checksums take about 350 KB. The
//! sender writes the list of the next directory, more than 1 MB, before it reads
//! the request. A client that only waits for room would then wait for ever: the
//! number of requests does not matter, as this is the first one.
//!
//! `--timeout` ends a run in which nothing moves, so a hang fails with exit code
//! 30. A run that works never waits for it.
//!
//! upstream: sender.c `send_files()` calls `send_extra_file_list()` before it
//! reads a request; io.c `perform_io()` reads while it waits to write.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

const OC: &str = env!("CARGO_BIN_EXE_oc-rsync");
const LARGE: usize = 40 * 1024 * 1024;
const NAMES: usize = 10_000;

/// Bytes in which no two blocks are alike.
fn content() -> Vec<u8> {
    (0..LARGE as u64 / 8)
        .flat_map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes())
        .collect()
}

/// A source whose large file differs from the destination's in one byte, and many
/// names behind it.
struct Trees {
    _temp: tempfile::TempDir,
    root: PathBuf,
    data: Vec<u8>,
}

impl Trees {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let mut data = content();
        for dir in ["src", "src/many", "dst"] {
            fs::create_dir(root.join(dir)).expect("create dir");
        }
        fs::write(root.join("dst/large"), &data).expect("old file");
        data[LARGE / 2] ^= 1;
        fs::write(root.join("src/large"), &data).expect("new file");
        // The names differ at the start, so the list holds each in full.
        let tail = "x".repeat(120);
        for n in 0..NAMES {
            fs::write(root.join(format!("src/many/{n:05}{tail}")), b"").expect("empty file");
        }
        Self {
            _temp: temp,
            root,
            data,
        }
    }

    /// The option for a remote shell that runs `script` here.
    fn remote_shell(&self, script: &str) -> String {
        let rsh = self.root.join("rsh");
        fs::write(&rsh, format!("#!/bin/sh\n{script}\n")).expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        format!("--rsh={}", rsh.display())
    }

    /// Pulls `from` and compares what arrived.
    fn pull(&self, options: &[String], from: &str) {
        let output = Command::new(OC)
            .env("OC_RSYNC_DAEMON_SECCOMP", "0")
            .args(["-rI", "-B700", "--timeout=60"])
            .args(options)
            .arg(from)
            .arg(self.root.join("dst"))
            .output()
            .expect("run oc-rsync");
        assert!(
            output.status.success(),
            "{:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(fs::read(self.root.join("dst/large")).expect("large") == self.data);
        let copied = fs::read_dir(self.root.join("dst/many")).expect("many");
        assert_eq!(copied.count(), NAMES);
    }
}

#[test]
fn a_pull_takes_the_file_list_while_a_large_request_waits() {
    let trees = Trees::new();
    let rsh = trees.remote_shell("shift\nexec \"$@\"");
    let from = format!("localhost:{}/", trees.root.join("src").display());
    trees.pull(&[rsh, format!("--rsync-path={OC}")], &from);
}

/// The daemon is behind a remote shell: its one thread writes the list and takes
/// nothing meanwhile, and pipes hold little. A daemon on a port has a thread of its
/// own that takes the request, which would hide a client that only waits for room.
#[test]
fn a_pull_from_a_daemon_takes_the_file_list_while_a_large_request_waits() {
    let trees = Trees::new();
    let config = trees.root.join("rsyncd.conf");
    let source = trees.root.join("src");
    let text = format!("use chroot = no\n[src]\npath = {}\n", source.display());
    fs::write(&config, text).expect("write config");
    let daemon = format!(
        "exec {OC} --server --daemon --config={} .",
        config.display()
    );
    trees.pull(&[trees.remote_shell(&daemon)], "localhost::src/");
}
