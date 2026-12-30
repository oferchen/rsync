//! A pull over a remote shell goes on when one request is larger than the
//! connection holds, while the sender is busy writing a file list.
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
use std::process::Command;

const LARGE: usize = 40 * 1024 * 1024;
const NAMES: usize = 10_000;

/// Bytes in which no two blocks are alike.
fn content() -> Vec<u8> {
    (0..LARGE as u64 / 8)
        .flat_map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes())
        .collect()
}

#[test]
fn a_pull_takes_the_file_list_while_a_large_request_waits() {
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
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");

    let oc = env!("CARGO_BIN_EXE_oc-rsync");
    let output = Command::new(oc)
        .args(["-rI", "-B700", "--timeout=60"])
        .arg(format!("--rsh={}", rsh.display()))
        .arg(format!("--rsync-path={oc}"))
        .arg(format!("localhost:{}/", root.join("src").display()))
        .arg(root.join("dst"))
        .output()
        .expect("run oc-rsync");
    assert!(
        output.status.success(),
        "{:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fs::read(root.join("dst/large")).expect("large") == data);
    let copied = fs::read_dir(root.join("dst/many")).expect("many").count();
    assert_eq!(copied, NAMES);
}
