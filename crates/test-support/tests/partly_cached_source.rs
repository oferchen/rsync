//! A source file on Windows arrives as it is, also when only parts of it are in
//! the cache.
//!
//! The sender once took the completion of an earlier read for its own when a
//! cached read was followed by one from the disk. It then sent a buffer that
//! was not filled yet and computed the file sum over the same bytes, so the
//! copy was wrong with exit 0. The bytes are therefore compared here.
#![cfg(windows)]

use std::fs;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use test_support::partly_cached::write_partly_cached;
use test_support::transcript::{TRANSCRIPT_C2S_ENV, TRANSCRIPT_S2C_ENV};
use test_support::{Deadlined, oc_rsync_bin, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);

fn slashed(text: &str) -> String {
    text.replace('\\', "/")
}

/// Copies one partly cached file and returns it with what arrived.
fn copy(remote_shell: bool, source: &str, dest: &str) -> (Vec<u8>, Vec<u8>) {
    let temp = TempDir::new().expect("tempdir");
    for dir in ["src", "dest"] {
        fs::create_dir(temp.path().join(dir)).expect("create directory");
    }
    let contents = write_partly_cached(&temp.path().join("src/big")).expect("write source");

    let mut command = Command::new(oc_rsync_bin());
    command.current_dir(temp.path()).args(["-r", "-W"]);
    if remote_shell {
        let server = oc_rsync_bin();
        command
            .arg("-e")
            .arg(slashed(env!("CARGO_BIN_EXE_capture-rsh")))
            .arg(format!(
                "--rsync-path={}",
                slashed(server.to_str().expect("UTF-8 binary path"))
            ))
            .env(TRANSCRIPT_C2S_ENV, temp.path().join("c2s"))
            .env(TRANSCRIPT_S2C_ENV, temp.path().join("s2c"));
    }
    command.args([source, dest]);
    let Deadlined::Finished { status, stderr, .. } =
        run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
    else {
        panic!("the transfer stalled: {command:?}");
    };
    assert!(
        status.success(),
        "{command:?}: {status}\n{}",
        String::from_utf8_lossy(&stderr)
    );
    let arrived = fs::read(temp.path().join("dest/big")).expect("read destination");
    (contents, arrived)
}

/// The position of the first difference says which read went wrong; the two
/// files themselves are too long to print.
fn assert_same((contents, arrived): (Vec<u8>, Vec<u8>)) {
    assert_eq!(arrived.len(), contents.len(), "length of the copy");
    let first = contents.iter().zip(&arrived).position(|(a, b)| a != b);
    assert_eq!(first, None, "first wrong byte of the copy");
}

#[test]
fn a_push_sends_a_partly_cached_file_as_it_is() {
    assert_same(copy(true, "src/", "host:dest/"));
}

#[test]
fn a_remote_shell_server_sends_a_partly_cached_file_as_it_is() {
    assert_same(copy(true, "host:src/", "dest/"));
}

#[test]
fn a_local_copy_of_a_partly_cached_file_is_the_same_file() {
    assert_same(copy(false, "src/", "dest/"));
}
