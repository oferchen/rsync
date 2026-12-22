//! `--delete` below protocol 30 sweeps only the directories the sender read.
//!
//! Protocols 28 and 29 do not say on the wire which directories were listed
//! without their contents: the implied parents of a `-R` operand, and the
//! subdirectories `-d` lists. The receiver derives it from `XMIT_TOP_DIR`
//! (flist.c:1486-1505). A receiver that sweeps such a directory deletes files
//! that were never part of the transfer.
//!
//! The replay cells use batches recorded by rsync 3.5.2, so they need no
//! oracle. The remote-shell cells run rsync 3.5.2 as the sender and compare
//! what a 3.5.2 receiver and an oc-rsync receiver leave in place.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `rsync --protocol=29 -rR --delete --checksum-seed=7 --only-write-batch=B a/b dst/`
/// over `a/b/f` and `a/b/sub/g`.
const RECURSIVE_BATCH: &str = "\
    810000001d000000070000001801615000000000f15365ed410000bb01022f6250000000b803\
    022f6602000000a4810000b804037375623c000000ed410000b807022f6702000000a4810000\
    00000000000000000000600100000000600200000000a0000000000000000000000000000000\
    0002000000660a00000000043129b496094f973fef1cc06bc2d0500300000000600400000000\
    a00000000000000000000000000000000002000000670a000000007a7a45cbe3657c986b871e\
    fd9b745396ffffffffffffffffffffffff560000006f000000040000000100000000000000";

/// `rsync --protocol=29 -dR --delete --checksum-seed=7 --only-write-batch=B a/b/ dst/`
/// over the same source; `a/b/sub` is listed but not read.
const DIRS_BATCH: &str = "\
    800000001d000000070000001801615000000000f15365ed410000bb01022f6250000000b803\
    022f6602000000a4810000b804037375623c000000ed41000000000000000000000000600100\
    000000600200000000a00000000000000000000000000000000002000000660a000000000431\
    29b496094f973fef1cc06bc2d050030000000060ffffffffffffffffffffffff400000005c00\
    0000020000000100000000000000";

/// Destination files the source does not have, one at every level.
const EXTRAS: [&str; 5] = [
    "extra0",
    "a/extra1",
    "a/b/extra2",
    "a/b/sub/extra3",
    "a/c/extra4",
];

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex digit"))
        .collect()
}

fn populate_dest(dest: &Path) {
    for extra in EXTRAS {
        let path = dest.join(extra);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir dest");
        fs::write(path, b"old").expect("write extra");
    }
}

fn kept(dest: &Path) -> Vec<&'static str> {
    EXTRAS
        .into_iter()
        .filter(|extra| dest.join(extra).exists())
        .collect()
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label}: {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Replays `batch` over a populated destination and returns the extra files
/// that survived.
fn replay(batch: &str, options: &[&str]) -> Vec<&'static str> {
    let temp = tempfile::tempdir().expect("tempdir");
    let dest = temp.path().join("dst");
    populate_dest(&dest);
    let batch_file = temp.path().join("B");
    fs::write(&batch_file, decode_hex(batch)).expect("write batch");
    let output = Command::new(oc_rsync())
        .args(options)
        .arg(format!("--read-batch={}", batch_file.display()))
        .arg(&dest)
        .output()
        .expect("spawn oc-rsync");
    assert_success("replay", &output);
    assert_eq!(
        fs::read(dest.join("a/b/f")).expect("replayed file"),
        b"f\n",
        "the batch was applied"
    );
    kept(&dest)
}

/// `a` was listed only as the parent of the operand `a/b`.
#[test]
fn protocol_29_replay_keeps_files_beside_the_operand() {
    assert_eq!(
        replay(RECURSIVE_BATCH, &["-rR", "--delete"]),
        ["extra0", "a/extra1", "a/c/extra4"],
        "only a/b and a/b/sub were read by the sender"
    );
}

/// `-d a/b/` read `a/b` but only listed `a/b/sub`.
#[test]
fn protocol_29_replay_keeps_files_in_a_directory_listed_by_dirs() {
    assert_eq!(
        replay(DIRS_BATCH, &["-dR", "--delete"]),
        ["extra0", "a/extra1", "a/b/sub/extra3", "a/c/extra4"],
        "only a/b was read by the sender"
    );
}

/// Runs one remote-shell transfer from a 3.5.2 sender at protocol 29 into
/// `receiver` and returns the extra files that survived.
fn remote_shell_cell(
    sender: &Path,
    receiver: &Path,
    push: bool,
    options: &[&str],
    operand: &str,
) -> Vec<&'static str> {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir_all(src.join("a/b/sub")).expect("mkdir src");
    fs::create_dir_all(src.join("a/c")).expect("mkdir src");
    fs::write(src.join("a/b/f"), b"f").expect("write src");
    fs::write(src.join("a/b/sub/g"), b"g").expect("write src");
    let dest = temp.path().join("dst");
    populate_dest(&dest);
    // The remote shell: drop the host name, run the command line here.
    let shell = temp.path().join("rsh.sh");
    fs::write(&shell, "shift\nexec sh -c \"$*\"\n").expect("write remote shell");

    let mut command = Command::new(if push { sender } else { receiver });
    command
        .current_dir(&src)
        .args(options)
        .arg("-e")
        .arg(format!("sh {}", shell.display()));
    if push {
        command
            .arg("--protocol=29")
            .arg(format!("--rsync-path={}", receiver.display()))
            .arg(operand)
            .arg(format!("h:{}/", dest.display()));
    } else {
        command
            .arg(format!("--rsync-path={} --protocol=29", sender.display()))
            .arg(format!("h:{operand}"))
            .arg(&dest);
    }
    let output = command.output().expect("spawn client");
    assert_success("remote-shell transfer", &output);
    kept(&dest)
}

#[test]
fn protocol_29_receiver_keeps_the_files_rsync_3_5_2_keeps() {
    let Some(oracle) = test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
    else {
        return;
    };
    let upstream = oracle.binary();
    for push in [true, false] {
        for (options, operand) in [
            (["-rR", "--delete"], "a/b"),
            (["-rR", "--delete"], "./a/b"),
            (["-dR", "--delete"], "a/b"),
            (["-dR", "--delete"], "a/b/"),
            (["-d", "--delete"], "a/b"),
            (["-r", "--delete"], "a/"),
        ] {
            assert_eq!(
                remote_shell_cell(upstream, &oc_rsync(), push, &options, operand),
                remote_shell_cell(upstream, upstream, push, &options, operand),
                "push={push} {options:?} {operand}: files kept by oc-rsync and by rsync 3.5.2"
            );
        }
    }
}
