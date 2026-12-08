//! Cross-implementation oracle for replaying an rsync 3.5.2 `--append` or
//! `--append-verify` batch with `oc-rsync --read-batch`.
//!
//! Upstream's append sender records only the tail after the destination's
//! kept prefix; the recorded sum head's `flength` names that prefix. The
//! replay must write the tail after the prefix and keep the whole file. Before
//! the fix oc wrote the tail at offset 0 (`--append`) or rebuilt only the tail
//! (`--append-verify`), so the replayed file differed from the source while
//! the run exited 0.
//!
//! Needs the rsync 3.5.2 oracle, resolved by
//! `test_support::require_upstream_rsync` (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, or
//! the install `tools/ci/run_interop.sh build-only` makes). Without it the
//! test prints a skip line and returns; under `OC_RSYNC_UPSTREAM_COMPAT=1`,
//! as the interop job's oracle step runs it, a missing oracle fails.
//!
//! # Upstream Reference
//!
//! - `receiver.c:524-545 receive_data()` - under `append_mode > 0` the
//!   output starts at `sum.flength`; mode 2 first feeds the kept prefix into
//!   the whole-file sum.
//! - `receiver.c:668-671` - an in-place write is truncated to the end offset.
//! - `batch.c:101-102`, `:158-161` - one stream-flag bit per append mode.

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::tempdir;
use test_support::UpstreamVersion;

/// Source length; the destination keeps the first `PREFIX_LEN` bytes.
const SOURCE_LEN: usize = 100_000;
/// Longer than one 32 KiB `CHUNK_SIZE`, so `--append-verify` feeds the
/// prefix to the whole-file sum in more than one step.
const PREFIX_LEN: usize = 40_000;

/// Deterministic, non-repeating bytes, so no tail block matches the prefix.
fn source_bytes() -> Vec<u8> {
    let mut state: u32 = 0x2545_f491;
    (0..SOURCE_LEN)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state.to_le_bytes()[0]
        })
        .collect()
}

fn run(cmd: &mut Command, what: &str) {
    let out = cmd.output().unwrap_or_else(|e| panic!("spawn {what}: {e}"));
    assert!(
        out.status.success(),
        "{what} exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Records a 3.5.2 batch under `mode` and replays it with oc-rsync onto a
/// fresh copy of the kept prefix.
fn replay_upstream_append_batch(upstream: &Path, mode: &str) {
    let temp = tempdir().expect("tempdir");
    let src = temp.path().join("src");
    let dst_write = temp.path().join("dst_write");
    let dst_read = temp.path().join("dst_read");
    for dir in [&src, &dst_write, &dst_read] {
        fs::create_dir(dir).expect("mkdir");
    }
    let source = source_bytes();
    fs::write(src.join("f"), &source).expect("write source");
    fs::write(dst_write.join("f"), &source[..PREFIX_LEN]).expect("write prefix");
    fs::write(dst_read.join("f"), &source[..PREFIX_LEN]).expect("write prefix");
    let batch = temp.path().join("up.batch");

    run(
        Command::new(upstream)
            .arg(format!("--{mode}"))
            .arg("--no-whole-file")
            .arg(format!("--write-batch={}", batch.display()))
            .arg(src.join("f"))
            .arg(format!("{}/", dst_write.display())),
        "rsync 3.5.2 --write-batch",
    );
    let recorded = fs::metadata(&batch).expect("batch").len();
    assert!(
        recorded < (SOURCE_LEN - PREFIX_LEN) as u64 + 1024,
        "3.5.2 must record only the tail ({recorded} bytes); the cell would not test the offset"
    );

    run(
        Command::new(test_support::oc_rsync_bin())
            .arg(format!("--read-batch={}", batch.display()))
            .arg(format!("{}/", dst_read.display())),
        "oc-rsync --read-batch",
    );
    let replayed = fs::read(dst_read.join("f")).expect("read replayed file");
    assert_eq!(replayed.len(), SOURCE_LEN, "{mode}: replayed length");
    assert!(
        replayed == source,
        "{mode}: replayed file differs from the source"
    );
}

#[test]
fn read_batch_replays_an_upstream_append_batch_after_the_kept_prefix() {
    let Some(oracle) = test_support::require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    replay_upstream_append_batch(oracle.binary(), "append");
}

#[test]
fn read_batch_replays_an_upstream_append_verify_batch_after_the_kept_prefix() {
    let Some(oracle) = test_support::require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    replay_upstream_append_batch(oracle.binary(), "append-verify");
}
