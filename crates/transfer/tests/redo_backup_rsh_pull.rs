//! A file that fails whole-file verification and is resent by the phase-2
//! redo must still leave its `--backup` copy of the original destination.
//!
//! upstream: receiver.c:1023-1026 negates `make_backups` for the redo pass only
//! under `--partial` without a partial-dir; there the failed first pass has
//! already backed up the original (rsync.c:956-959 `finish_transfer()` with
//! `overwriting_basis`) before keeping the partial over it. In every other mode
//! the redo commit is the one that replaces the original, so it backs it up.
//!
//! Measured with rsync 3.5.2 as both ends of a remote-shell pull on the fixture
//! below: plain `--backup`, `--backup --partial` and `--backup --partial-dir`
//! all exit 0, rebuild the source and leave `f~` holding the original bytes.
//! The oc receiver used to drop `--backup` for the whole redo pass and left no
//! backup at all.
//!
//! The verification failure is forced by a block whose rolling sum and the
//! first two bytes of its seeded MD5 match a different basis block, the same
//! construction as `crates/cli/tests/local_delta_short_sum_redo.rs`.

#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use filetime::FileTime;
use test_support::file_times::set_file_mtime;
use test_support::{Deadlined, LSH_STUB_BIN, LshRunnerStub, require_binaries};

/// Bounds one client run so a hung redo fails the test instead of the job.
const CLIENT_DEADLINE: Duration = Duration::from_secs(60);

/// Byte positions adjusted in the colliding block (see the module docs).
const COLLISION: (usize, usize) = (171, 258);

/// Returns `(basis, source)`: the source's first block differs from the
/// basis's but collides on the rolling sum and the 2-byte seeded MD5 prefix.
/// The source is longer, so the result of the failed first pass is neither of
/// the two, and a backup made from it is not taken for the original.
fn fixture() -> (Vec<u8>, Vec<u8>) {
    let block: Vec<u8> = (0..700u32).map(|i| (i * 89 % 241 + 5) as u8).collect();
    let mut window = block.clone();
    let (i, j) = COLLISION;
    window[i] += 1;
    window[i + 1] -= 1;
    window[j] -= 1;
    window[j + 1] += 1;
    let tail: Vec<u8> = (0..1400u32).map(|i| (i * 7 % 253) as u8).collect();
    (
        [block.as_slice(), tail.as_slice()].concat(),
        [window.as_slice(), tail.as_slice(), b"added at the end"].concat(),
    )
}

/// Pulls `f` over the remote-shell stub with `extra` options and asserts the
/// redo rebuilt the source and `f~` holds the original destination bytes.
fn pull_leaves_backup_of_original(extra: &[&str]) {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let oc_bin = test_support::oc_rsync_bin();
    let stub = LshRunnerStub::locate().expect("lsh-stub located");
    let tmp = test_support::create_tempdir();
    let source_dir = tmp.path().join("src");
    let dest_dir = tmp.path().join("dst");
    fs::create_dir_all(&source_dir).unwrap();
    fs::create_dir_all(&dest_dir).unwrap();

    let (basis, source) = fixture();
    fs::write(source_dir.join("f"), &source).unwrap();
    let dest_file = dest_dir.join("f");
    fs::write(&dest_file, &basis).unwrap();
    set_file_mtime(&dest_file, FileTime::from_unix_time(1_600_000_000, 0)).unwrap();

    let mut command = Command::new(&oc_bin);
    command
        .args([
            "-I",
            "--no-whole-file",
            "--checksum-seed=1",
            "--checksum-choice=md5",
            "-v",
            "--backup",
        ])
        .args(extra)
        .arg(OsString::from(format!("--rsh={}", stub.path().display())))
        .arg(OsString::from(format!("--rsync-path={}", oc_bin.display())))
        .arg(OsString::from(format!(
            "localhost:{}",
            source_dir.join("f").display()
        )))
        .arg(dest_dir.as_os_str());
    let Deadlined::Finished { status, stderr, .. } =
        test_support::run_deadlined(&mut command, CLIENT_DEADLINE).expect("spawn client")
    else {
        panic!("client {extra:?} did not finish within {CLIENT_DEADLINE:?}");
    };
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(status.success(), "{extra:?}: {status:?}\n{stderr}");
    assert!(
        stderr.contains("f failed verification"),
        "{extra:?}: the fixture must force a phase-1 verification failure\n{stderr}"
    );
    assert_eq!(
        fs::read(&dest_file).unwrap(),
        source,
        "{extra:?}: redo rebuilds the source"
    );
    assert_eq!(
        fs::read(dest_dir.join("f~")).ok().as_deref(),
        Some(basis.as_slice()),
        "{extra:?}: the backup must hold the original destination, as rsync 3.5.2 leaves it"
    );
    assert_backup_tree_is_only(&dest_dir, extra);
}

/// No stray temp or second backup is left beside the destination.
fn assert_backup_tree_is_only(dest_dir: &Path, extra: &[&str]) {
    let mut names: Vec<String> = fs::read_dir(dest_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with(".pd"))
        .collect();
    names.sort();
    assert_eq!(names, ["f", "f~"], "{extra:?}");
}

/// No partial mode: the failed first pass discards its temp file, so the redo
/// commit is the first to replace the original and must back it up.
#[test]
fn redo_commit_backs_up_the_original() {
    pull_leaves_backup_of_original(&[]);
}

/// `--partial`: the failed first pass keeps the partial over the original and
/// backs the original up first; the redo then skips the backup so the partial
/// does not overwrite it (receiver.c:1023-1026).
#[test]
fn partial_keep_backs_up_the_original_before_the_redo() {
    pull_leaves_backup_of_original(&["--partial"]);
}

/// `--inplace`, which `--append-verify` implies: the first pass copies the
/// original to its backup and then overwrites it. A second backup before the
/// redo would replace that copy with the contents that failed verification.
///
/// upstream: generator.c check_for_finished_files() - `make_backups =
/// -make_backups; /* avoid dup backup w/inplace */`
#[test]
fn inplace_redo_keeps_the_backup_of_the_first_pass() {
    pull_leaves_backup_of_original(&["--inplace"]);
    pull_leaves_backup_of_original(&["--append-verify"]);
}

/// `--partial-dir`: the partial goes aside, the original stays in place until
/// the redo commit replaces it and backs it up.
#[test]
fn partial_dir_redo_commit_backs_up_the_original() {
    pull_leaves_backup_of_original(&["--partial-dir=.pd"]);
}
