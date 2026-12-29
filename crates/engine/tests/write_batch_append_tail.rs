//! `--write-batch` under `--append` / `--append-verify` records what rsync
//! 3.5.2 records: a sum head describing the kept destination prefix and only
//! the source tail after it as literal data.
//!
//! The fixture is a 300,000-byte source over a destination that already holds
//! its first 100,000 bytes. 3.5.2 writes a 200,122-byte batch for it. Before
//! this fix oc wrote a count-0 head and the whole file (300,134 bytes), which
//! every replayer reconstructs, but which is not the batch 3.5.2 writes.
//!
//! The first test runs everywhere and checks the head, the tokens and the file
//! sum from the batch bytes alone. The second needs the rsync 3.5.2 oracle
//! (`test_support::require_upstream_rsync`; a missing oracle prints a skip
//! line, or fails under `OC_RSYNC_UPSTREAM_COMPAT=1`): it compares the oc
//! batch with 3.5.2's byte for byte and replays the oc batch with 3.5.2.
//!
//! # Upstream Reference
//!
//! - `generator.c:2904-2915 generate_and_send_sums()` - the append head, no sums.
//! - `sender.c:367-371 receive_sums()` - `flength` from the head.
//! - `match.c:460-488 match_sums()` - `--append-verify` sums `[0, flength)`,
//!   then the literal data starts at `flength`.
//! - `main.c:403-408` - the stats block at the end of the batch.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use checksums::strong::Md5;
use tempfile::tempdir;
use test_support::UpstreamVersion;

const SOURCE_LEN: usize = 300_000;
const PREFIX_LEN: usize = 100_000;

/// The head 3.5.2 writes for a 100,000-byte prefix: count 143, blength 700,
/// s2length 2, remainder 600 (generator.c:794-831 sum_sizes_sqroot()), as the
/// four little-endian `int32`s of io.c:2430-2441 write_sum_head().
const APPEND_HEAD: [u8; 16] = [
    0x8f, 0, 0, 0, 0xbc, 0x02, 0, 0, 0x02, 0, 0, 0, 0x58, 0x02, 0, 0,
];

/// Bytes at the end of the batch that carry run statistics rather than the
/// transfer: main.c:403-408 writes total_read, total_written, total_size,
/// flist_buildtime and flist_xfertime as `write_varlong30(.., 3)`, three bytes
/// each at this fixture's magnitudes, and one byte follows them.
const STATS_TAIL_LEN: usize = 16;

/// Deterministic, incompressible-looking source bytes.
fn source_bytes() -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..SOURCE_LEN)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

struct Fixture {
    source_file: PathBuf,
    dest_dir: PathBuf,
    batch: PathBuf,
}

/// A source `src/f` and a destination `dst/f` holding its first
/// `PREFIX_LEN` bytes, under `root`.
fn fixture(root: &Path, data: &[u8]) -> Fixture {
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir_all(&src).expect("create src");
    fs::create_dir_all(&dst).expect("create dst");
    let source_file = src.join("f");
    fs::write(&source_file, data).expect("write source");
    fs::write(dst.join("f"), &data[..PREFIX_LEN]).expect("write prefix");
    fs::File::options()
        .write(true)
        .open(&source_file)
        .and_then(|f| f.set_modified(SystemTime::UNIX_EPOCH + Duration::from_hours(482_136)))
        .expect("set source mtime");
    Fixture {
        source_file,
        dest_dir: dst,
        batch: root.join("batch"),
    }
}

/// Runs `binary --<mode> --no-whole-file --write-batch` with a fixed checksum
/// seed over the fixture and returns the batch bytes, asserting the
/// destination equals the source.
fn write_batch(binary: &Path, mode: &str, fx: &Fixture, data: &[u8]) -> Vec<u8> {
    let output = Command::new(binary)
        .arg(format!("--{mode}"))
        .arg("--no-whole-file")
        // The batch header records the checksum seed (batch.c); pin it so two
        // writers produce comparable bytes.
        .arg("--checksum-seed=7")
        .arg(format!("--write-batch={}", fx.batch.display()))
        .arg(&fx.source_file)
        .arg(format!("{}/", fx.dest_dir.display()))
        .output()
        .expect("spawn --write-batch");
    assert!(
        output.status.success(),
        "{} --{mode} --write-batch failed: {}",
        binary.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(fx.dest_dir.join("f")).expect("read destination"),
        data,
        "--{mode} must leave the destination equal to the source"
    );
    fs::read(&fx.batch).expect("read batch")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Each mode records the prefix head and only the tail; the file sum covers
/// the tail under `--append` and the whole file under `--append-verify`.
#[test]
fn append_batch_records_the_prefix_head_and_only_the_tail() {
    let data = source_bytes();
    let tail_sum = Md5::digest(&data[PREFIX_LEN..]);
    let whole_sum = Md5::digest(&data);
    for (mode, sum, other) in [
        ("append", tail_sum, whole_sum),
        ("append-verify", whole_sum, tail_sum),
    ] {
        let temp = tempdir().expect("tempdir");
        let fx = fixture(temp.path(), &data);
        let batch = write_batch(&test_support::oc_rsync_bin(), mode, &fx, &data);

        assert!(
            contains(&batch, &APPEND_HEAD),
            "--{mode}: the batch must carry the 143 x 700 / remainder 600 head that \
             describes the 100,000-byte prefix, not a count-0 whole-file head"
        );
        assert!(
            !contains(&batch, &data[..4096]),
            "--{mode}: the kept prefix must not be recorded as literal data"
        );
        assert!(
            contains(&batch, &data[PREFIX_LEN..PREFIX_LEN + 4096]),
            "--{mode}: the literal data must start at the end of the kept prefix"
        );
        assert!(
            batch.len() < SOURCE_LEN - PREFIX_LEN + 1024,
            "--{mode}: batch is {} bytes; only the {}-byte tail belongs in it",
            batch.len(),
            SOURCE_LEN - PREFIX_LEN
        );
        assert!(
            contains(&batch, sum.as_ref()) && !contains(&batch, other.as_ref()),
            "--{mode}: wrong file sum (match.c:469-485 sums the prefix only for \
             --append-verify)"
        );
    }
}

/// Reads the `--stats` value on the line starting with `label`.
fn stat_value(stats: &str, label: &str) -> u64 {
    let line = stats
        .lines()
        .find(|l| l.starts_with(label))
        .unwrap_or_else(|| panic!("no `{label}` line in --stats output:\n{stats}"));
    line[label.len()..]
        .split_whitespace()
        .next()
        .and_then(|n| n.replace(',', "").parse().ok())
        .unwrap_or_else(|| panic!("unparsable `{line}`"))
}

/// `--stats` counts what an append moves: the tail as literal data one way and
/// a head with no block sums the other (generator.c:2904-2915).
/// The count is the same with and without a batch.
#[test]
fn append_stats_count_only_the_tail() {
    let data = source_bytes();
    let tail = (SOURCE_LEN - PREFIX_LEN) as u64;
    for batch in [false, true] {
        let temp = tempdir().expect("tempdir");
        let fx = fixture(temp.path(), &data);
        let mut cmd = Command::new(test_support::oc_rsync_bin());
        cmd.args(["--stats", "--append", "--no-whole-file"]);
        if batch {
            cmd.arg(format!("--write-batch={}", fx.batch.display()));
        }
        let output = cmd
            .arg(&fx.source_file)
            .arg(format!("{}/", fx.dest_dir.display()))
            .output()
            .expect("spawn --append --stats");
        assert!(output.status.success(), "batch={batch}: {output:?}");
        let stats = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stat_value(&stats, "Literal data:"),
            tail,
            "batch={batch}: only the tail is literal data"
        );
        let sent = stat_value(&stats, "Total bytes sent:");
        assert!(
            (tail..tail + 200).contains(&sent),
            "batch={batch}: sent {sent} bytes for a {tail}-byte tail"
        );
        // The generator's side is the bare head: 143 block sums of 4 + 2
        // bytes would add 858 bytes to what the sender receives.
        let received = stat_value(&stats, "Total bytes received:");
        assert!(
            received < 200,
            "batch={batch}: received {received} bytes; an append head carries no sums"
        );
    }
}

/// The oc batch equals the one rsync 3.5.2 writes for the same fixture, apart
/// from the run statistics, and 3.5.2 replays it to the source.
#[test]
fn append_batch_matches_upstream_and_upstream_replays_it() {
    let Some(oracle) = test_support::require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let upstream = oracle.binary();
    let data = source_bytes();
    for mode in ["append", "append-verify"] {
        let temp = tempdir().expect("tempdir");
        let ours = fixture(&temp.path().join("oc"), &data);
        let theirs = fixture(&temp.path().join("up"), &data);
        let oc_batch = write_batch(&test_support::oc_rsync_bin(), mode, &ours, &data);
        let up_batch = write_batch(upstream, mode, &theirs, &data);

        assert_eq!(
            oc_batch.len(),
            up_batch.len(),
            "--{mode}: oc batch is {} bytes, rsync 3.5.2's is {}",
            oc_batch.len(),
            up_batch.len()
        );
        let body = oc_batch.len() - STATS_TAIL_LEN;
        if let Some(at) = (0..body).find(|&i| oc_batch[i] != up_batch[i]) {
            panic!(
                "--{mode}: oc batch differs from rsync 3.5.2's at byte {at} of {body} \
                 (oc {:#04x}, 3.5.2 {:#04x})",
                oc_batch[at], up_batch[at]
            );
        }

        let replay = temp.path().join("replay");
        fs::create_dir_all(&replay).expect("create replay dir");
        fs::write(replay.join("f"), &data[..PREFIX_LEN]).expect("write replay prefix");
        let output = Command::new(upstream)
            .arg(format!("--read-batch={}", ours.batch.display()))
            .arg(format!("{}/", replay.display()))
            .output()
            .expect("spawn upstream --read-batch");
        assert!(
            output.status.success(),
            "--{mode}: rsync 3.5.2 --read-batch of the oc batch failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read(replay.join("f")).expect("read replay"),
            data,
            "--{mode}: rsync 3.5.2 must replay the oc batch to the source"
        );
    }
}
