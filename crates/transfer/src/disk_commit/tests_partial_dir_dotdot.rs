//! A relative `--partial-dir` that climbs with `..` on the disk thread: the
//! post-commit removal and the `--delay-updates` staging rename.
//!
//! upstream: syscall.c:2965-2981 `path_has_dotdot_component()` and
//! :3377-3381 `secure_relative_open()` refuse such a path with `EINVAL`
//! before any syscall; receiver.c:1307-1316 removes the partial file only
//! when it was the basis (`fnamecmp == partialptr`).

use std::fs;
use std::path::{Path, PathBuf};

use crate::delta_apply::ChecksumVerifier;
use crate::pipeline::messages::{BeginMessage, ExpectedChecksum, FileMessage};
use crate::temp_guard::{CommitOp, commit_op_failure};

use super::config::{DiskCommitConfig, PartialMode};
use super::thread::spawn_disk_thread;

const DATA: &[u8] = b"the received file";

fn md5(data: &[u8]) -> ExpectedChecksum {
    let mut v = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
    v.update(data);
    let mut bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let len = v.finalize_into(&mut bytes);
    ExpectedChecksum { bytes, len }
}

fn config(partial_dir: &str, delay_updates: bool) -> DiskCommitConfig {
    DiskCommitConfig {
        delay_updates,
        partial_mode: PartialMode::PartialDir(PathBuf::from(partial_dir)),
        ..DiskCommitConfig::default()
    }
}

/// Writes `DATA` as a whole new file at `dest` and returns the commit result.
/// `basis` is the file the delta was built against (`fnamecmp`).
fn commit(config: DiskCommitConfig, dest: &Path, basis: Option<&Path>) -> std::io::Result<()> {
    let h = spawn_disk_thread(config).unwrap();
    let begin = BeginMessage {
        file_path: dest.to_path_buf(),
        target_size: DATA.len() as u64,
        file_entry_index: 0,
        checksum_verifier: Some(ChecksumVerifier::for_algorithm(
            protocol::ChecksumAlgorithm::MD5,
        )),
        is_device_target: false,
        is_inplace: false,
        one_inplace_target: None,
        append_offset: 0,
        xattr_list: None,
        xattr_basis: basis.map(Path::to_path_buf),
        dest_mode_basis: None,
        file_entry: None,
        log_name: None,
    };
    h.file_tx.send(FileMessage::Begin(Box::new(begin))).unwrap();
    h.file_tx.send(FileMessage::Chunk(DATA.to_vec())).unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: md5(DATA),
        })
        .unwrap();
    let result = h.result_rx.recv().unwrap().map(drop);
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
    result
}

/// `<root>/dst/` as the destination and `<root>/out/f` as the file
/// `--partial-dir=../out` names for `dst/f`.
fn layout(root: &Path) -> (PathBuf, PathBuf) {
    fs::create_dir(root.join("dst")).unwrap();
    fs::create_dir(root.join("out")).unwrap();
    let outside = root.join("out/f");
    fs::write(&outside, b"outside the destination").unwrap();
    (root.join("dst/f"), outside)
}

/// WHY: after a commit upstream unlinks the partial file only when it was
/// the basis (receiver.c:1307 `fnamecmp == partialptr`). A `../out` partial
/// dir is never the basis - the generator's lookup refuses it - so a removal
/// keyed on the partial-dir setting alone deletes `out/f`, a file outside the
/// destination the transfer never read.
#[test]
fn commit_keeps_a_partial_file_that_was_not_the_basis() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let root = test_support::create_tempdir();
    let (dest, outside) = layout(root.path());

    commit(config("../out", false), &dest, None).expect("commit");

    assert_eq!(fs::read(&dest).unwrap(), DATA);
    assert_eq!(
        fs::read(&outside).unwrap(),
        b"outside the destination",
        "the post-commit removal deleted a file outside the destination"
    );
}

/// Non-vacuity for the gate above: a partial file that was the basis is
/// consumed by the commit and its partial dir removed, as upstream's
/// `do_unlink_at(partialptr)` + `handle_partial_dir(PDIR_DELETE)` do.
#[test]
fn commit_removes_the_partial_file_it_used_as_the_basis() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let root = test_support::create_tempdir();
    fs::create_dir_all(root.path().join("dst/pd")).unwrap();
    let dest = root.path().join("dst/f");
    let partial = root.path().join("dst/pd/f");
    fs::write(&partial, b"interrupted").unwrap();

    commit(config("pd", false), &dest, Some(&partial)).expect("commit");

    assert_eq!(fs::read(&dest).unwrap(), DATA);
    assert!(
        !partial.exists(),
        "the consumed partial basis must be removed"
    );
    assert!(
        !root.path().join("dst/pd").exists(),
        "the emptied partial dir must be removed"
    );
}

/// WHY: `--delay-updates` stages the file at `partial_dir_fname(fname)`.
/// Upstream creates the partial dir (util1.c:1609-1628, the ownership walk
/// takes `..`) and then fails the rename into it with `EINVAL`, because the
/// rename resolves `../out/f` through the secure relative open. The file is
/// not staged outside the destination and the run goes on (exit 23).
#[test]
fn delay_updates_refuses_to_stage_through_a_climbing_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let root = test_support::create_tempdir();
    fs::create_dir(root.path().join("dst")).unwrap();
    let dest = root.path().join("dst/f");

    let error = commit(config("../out", true), &dest, None).expect_err("refused");

    let (op, _) = commit_op_failure(&error).expect("tagged commit failure");
    assert!(matches!(op, CommitOp::Rename), "{error}");
    // The tag wraps the refusal; its source carries the errno upstream prints.
    #[cfg(unix)]
    {
        let errno = error
            .get_ref()
            .and_then(std::error::Error::source)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .and_then(std::io::Error::raw_os_error);
        assert_eq!(errno, Some(fast_io::errno::EINVAL), "{error}");
    }
    assert!(
        root.path().join("out").is_dir(),
        "upstream creates the partial dir before the rename fails"
    );
    assert!(
        !root.path().join("out/f").exists(),
        "staged outside the destination"
    );
    assert!(!dest.exists());
    let leftovers: Vec<_> = fs::read_dir(root.path().join("dst")).unwrap().collect();
    assert!(leftovers.is_empty(), "temp left behind: {leftovers:?}");
}

/// Non-vacuity: the same `--delay-updates` commit with an in-tree partial
/// dir stages the file there.
#[test]
fn delay_updates_stages_into_an_in_tree_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let root = test_support::create_tempdir();
    fs::create_dir(root.path().join("dst")).unwrap();
    let dest = root.path().join("dst/f");

    commit(config("pd", true), &dest, None).expect("staged");

    assert_eq!(fs::read(root.path().join("dst/pd/f")).unwrap(), DATA);
}
