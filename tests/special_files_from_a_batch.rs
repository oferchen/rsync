//! A FIFO or a device in the file list on a system that cannot create it.
//!
//! rsync 3.5.3 wrote both batch files on macOS. A batch brings the file list of
//! a Unix sender to a machine without one, and its replay creates special files
//! with the same code as a push or a pull.
//!
//! upstream: rsync 3.5.3 generator.c recv_generator() enters the creation
//! branch for a special file with `--specials`, and for a device with
//! `--devices` only when `am_root` is set. atomic_create() reports a failed
//! mknod with FERROR_XFER, which makes the exit code 23. Every other entry gets
//! `skipping non-regular file` and leaves the exit code alone.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// `rsync -rltD --write-batch=FILE src/ dst/`: a FIFO `pipe` and a file `plain`
/// that holds `data`.
const FIFO_BATCH: &str = "\
    990000002100000081ff1a61376b19012e0080005ee0c40bed4100008098047069706500\
    0000a411000080b801046c61696e000500a48100000000ff010108000202600100a00000\
    000000000000000000000000000005000000646174610a000000006137cde4893c59f76f\
    005a8123d8e8e600000000290000780000050000010000000000";

/// `rsync -D --write-batch=FILE /dev/null dst/`: a character device `null`.
#[cfg(windows)]
const DEVICE_BATCH: &str = "\
    100000002100000081fe2dfc326ba018046e756c6c0000006badf234f010ae912db62100\
    0003020000000000003100002a0000000000010000000000";

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn replay(dir: &Path, batch: &str) -> Output {
    fs::write(dir.join("batch"), unhex(batch)).expect("write batch");
    fs::create_dir(dir.join("dst")).expect("create dst");
    Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .args(["-rltD", "--read-batch=batch", "dst/"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("run oc-rsync")
}

/// A FIFO that was asked for and is not there is an incomplete copy, so a
/// script must see it in the exit code. The other files still arrive.
#[cfg(windows)]
#[test]
fn a_fifo_that_cannot_be_created_makes_the_exit_code_23() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = replay(dir.path(), FIFO_BATCH);
    let plain = fs::read(dir.path().join("dst/plain")).expect("read plain");
    assert_eq!(plain, b"data\n", "{out:?}");
    assert!(fs::symlink_metadata(dir.path().join("dst/pipe")).is_err());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stderr.lines().find(|line| line.contains("mknod"));
    assert!(
        line.is_some_and(|line| line.contains("pipe") && line.contains(" failed: ")),
        "{out:?}"
    );
    assert_eq!(out.status.code(), Some(23), "{out:?}");
}

/// Without root rsync does not try to create a device: it is not an error.
#[cfg(windows)]
#[test]
fn a_device_is_skipped_with_the_line_of_rsync() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = replay(dir.path(), DEVICE_BATCH);
    assert!(fs::symlink_metadata(dir.path().join("dst/null")).is_err());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "skipping non-regular file \"null\""),
        "{out:?}"
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

/// The control for the batch file: where a FIFO can be created, it is.
#[cfg(unix)]
#[test]
fn the_same_batch_creates_the_fifo_on_unix() {
    use std::os::unix::fs::FileTypeExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let out = replay(dir.path(), FIFO_BATCH);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let pipe = fs::symlink_metadata(dir.path().join("dst/pipe")).expect("lstat pipe");
    assert!(pipe.file_type().is_fifo());
}
