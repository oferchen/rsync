//! Cross-implementation parity suite for `--read-batch` replay.
//!
//! Upstream's batch model (batch.c, main.c:674-686): `--write-batch` records
//! the stream-flags bitmap, the file list and every delta the receiver
//! requested; `--read-batch` replays the file as `f_in` through the ordinary
//! receiver with a local generator on a pipe. Equivalence therefore has two
//! directions, and one alone cannot catch an asymmetric encoding bug:
//!
//! - a batch recorded by upstream must replay identically under oc, and
//! - a batch recorded by oc must replay identically under upstream.
//!
//! Every cell here records the SAME fixture with BOTH implementations, then
//! replays each batch with BOTH implementations into identical seeded
//! destinations. The oracle is upstream's own replay of the same bytes -
//! never a hardcoded expectation.
//!
//! The oracle is rsync 3.5.2, resolved and banner-verified by
//! `test_support::require_upstream_rsync`. Without `OC_RSYNC_UPSTREAM_COMPAT=1`
//! a missing oracle prints a skip line; with it, as the CI oracle step sets,
//! the cell fails. Each cell also asserts the oracle's own recording ran
//! (exit 0), so a green run cannot be a silent self-skip.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use filetime::FileTime;
use test_support::UpstreamVersion;

const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// Fixed mtimes: seeds are backdated a year behind sources so the quick
/// check (size + mtime) can never silently skip a cell's transfer.
const SEED_MTIME: i64 = 1_500_000_000;
const SRC_MTIME: i64 = 1_600_000_000;

/// An xattr a cell sets with a value over 32 bytes: the file list holds only
/// its digest and the value follows the entry's record (xattrs.c:52, :654-706).
const LONG_XATTR: &str = "user.oc_long";
/// An xattr a cell sets with a value the file list holds whole.
const SHORT_XATTR: &str = "user.oc_short";

/// Locates the binary under test.
///
/// `CARGO_BIN_EXE_oc-rsync` is a COMPILE-time variable, so it must be read
/// with `env!`: at run time it is unset and a lookup would fall through to
/// whatever stale `target/debug/oc-rsync` happens to be on disk.
fn oc_rsync_binary() -> PathBuf {
    let built = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
    assert!(
        built.is_file(),
        "oc-rsync binary missing at {}; refusing to fall back to a stale build",
        built.display()
    );
    built
}

fn spawn_with_timeout(mut cmd: Command, timeout: Duration) -> Option<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    // Drain both pipes on their own threads; polling try_wait() while the
    // pipes fill would deadlock once the child blocks on a full OS buffer.
    let mut child_stdout = child.stdout.take()?;
    let mut child_stderr = child.stderr.take()?;
    let stdout_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stdout.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stderr.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().ok()? {
            Some(status) => {
                return Some(Output {
                    status,
                    stdout: stdout_reader.join().unwrap_or_default(),
                    stderr: stderr_reader.join().unwrap_or_default(),
                });
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// Stamps `mtime` on every entry under `root` (children first, so directory
/// mtimes survive their own content writes).
fn stamp_tree_mtime(root: &Path, mtime: i64) {
    let ft = FileTime::from_unix_time(mtime, 0);
    let meta = fs::symlink_metadata(root).expect("stat fixture entry");
    if meta.is_dir() {
        for entry in fs::read_dir(root).expect("read fixture dir") {
            stamp_tree_mtime(&entry.expect("dir entry").path(), mtime);
        }
    }
    test_support::file_times::set_symlink_file_times(root, ft, ft).expect("stamp fixture mtime");
}

/// Copies `from` into `to` preserving contents, modes and mtimes (dirs
/// stamped after their children). Seeds contain no symlinks or hardlinks,
/// so plain file copies are sufficient.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create tree copy root");
    for entry in fs::read_dir(from).expect("read tree") {
        let entry = entry.expect("tree entry");
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = fs::symlink_metadata(&src).expect("stat tree entry");
        if meta.is_dir() {
            copy_tree(&src, &dst);
        } else {
            fs::copy(&src, &dst).expect("copy tree file");
            let ft = test_support::file_times::mtime_of(&meta);
            test_support::file_times::set_file_times(&dst, ft, ft).expect("stamp copied mtime");
        }
    }
    let meta = fs::metadata(from).expect("stat tree root");
    let ft = test_support::file_times::mtime_of(&meta);
    test_support::file_times::set_file_times(to, ft, ft).expect("stamp copied dir mtime");
}

/// A [`snapshot_tree`] result: relative path to its comparable line.
type Tree = BTreeMap<String, String>;

/// One comparable line per filesystem entry: kind, mode, mtime, content,
/// and for regular files with nlink > 1 the hardlink group, expressed as
/// the lexicographically first path sharing the inode (inode numbers
/// themselves differ across replays and must not leak into the snapshot).
/// The xattrs a cell sets follow, for an entry that has any.
fn snapshot_tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
        for entry in fs::read_dir(dir).expect("read snapshot dir") {
            let path = entry.expect("snapshot entry").path();
            let rel = path
                .strip_prefix(root)
                .expect("snapshot rel path")
                .to_string_lossy()
                .into_owned();
            if fs::symlink_metadata(&path).expect("stat").is_dir() {
                walk(root, &path, out);
            }
            out.push((rel, path));
        }
    }
    let mut entries = Vec::new();
    walk(root, root, &mut entries);
    entries.sort();

    let mut inode_group: BTreeMap<(u64, u64), String> = BTreeMap::new();
    let mut snapshot = BTreeMap::new();
    for (rel, path) in entries {
        let meta = fs::symlink_metadata(&path).expect("stat snapshot entry");
        let mode = meta.mode() & 0o7777;
        let mtime = meta.mtime();
        let mut line = if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).expect("read snapshot symlink");
            format!("symlink -> {}", target.display())
        } else if meta.is_dir() {
            format!("dir mode={mode:o} mtime={mtime}")
        } else {
            let data = fs::read(&path).expect("read snapshot file");
            let group = if meta.nlink() > 1 {
                inode_group
                    .entry((meta.dev(), meta.ino()))
                    .or_insert_with(|| rel.clone())
                    .clone()
            } else {
                String::new()
            };
            format!(
                "file mode={mode:o} mtime={mtime} nlink={} group={group} bytes={data:?}",
                meta.nlink()
            )
        };
        for name in [LONG_XATTR, SHORT_XATTR] {
            if let Ok(Some(value)) = xattr::get(&path, name) {
                write!(line, " {name}={}", String::from_utf8_lossy(&value))
                    .expect("write to a String");
            }
        }
        snapshot.insert(rel, line);
    }
    snapshot
}

fn run_rsync(bin: &Path, args: &[&str], operands: &[String]) -> Output {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    cmd.args(operands);
    spawn_with_timeout(cmd, RUN_TIMEOUT)
        .unwrap_or_else(|| panic!("{} did not finish within the timeout", bin.display()))
}

/// One replay observation: which binary replayed, into which tree, saying
/// what.
struct Replay {
    label: String,
    output: Output,
    tree: BTreeMap<String, String>,
}

/// The full parity matrix for one cell: each recorded batch (upstream's and
/// oc's) replayed by both implementations onto identical seeded dests.
struct ParityMatrix {
    /// (batch label, oc replay, upstream replay) per recorded batch.
    cells: Vec<(String, Replay, Replay)>,
}

struct ParityHarness {
    temp: tempfile::TempDir,
    oc: PathBuf,
    upstream: PathBuf,
    src: PathBuf,
    seed: PathBuf,
}

impl ParityHarness {
    /// Builds the fixture and resolves both binaries. `None` means the
    /// oracle is unavailable; the reason has been printed.
    fn new(build_src: &dyn Fn(&Path), build_seed: &dyn Fn(&Path)) -> Option<Self> {
        let upstream = test_support::require_upstream_rsync(UpstreamVersion::V3_5_2)?
            .binary()
            .to_path_buf();

        let temp = tempfile::TempDir::new().expect("create parity temp dir");
        let src = temp.path().join("src");
        let seed = temp.path().join("seed");
        fs::create_dir_all(&src).expect("create src");
        fs::create_dir_all(&seed).expect("create seed");
        build_src(&src);
        build_seed(&seed);
        stamp_tree_mtime(&src, SRC_MTIME);
        stamp_tree_mtime(&seed, SEED_MTIME);

        Some(Self {
            temp,
            oc: oc_rsync_binary(),
            upstream,
            src,
            seed,
        })
    }

    /// Records the fixture with both implementations and replays each batch
    /// with both. Recording exits are asserted here: a failed upstream
    /// recording would otherwise turn every later comparison vacuous.
    fn run(&self, record_flags: &[&str], replay_flags: &[&str]) -> ParityMatrix {
        let mut cells = Vec::new();
        for (producer_label, producer) in
            [("upstream-batch", &self.upstream), ("oc-batch", &self.oc)]
        {
            let batch = self.record(producer_label, producer, record_flags);
            let oc_replay =
                self.replay(&self.oc, "oc-replay", producer_label, &batch, replay_flags);
            let up_replay = self.replay(
                &self.upstream,
                "upstream-replay",
                producer_label,
                &batch,
                replay_flags,
            );
            cells.push((producer_label.to_string(), oc_replay, up_replay));
        }
        ParityMatrix { cells }
    }

    /// Records the fixture with `producer` into a copy of the seed and
    /// returns the batch file. The exit is asserted: a failed recording would
    /// turn every later comparison vacuous.
    fn record(&self, producer_label: &str, producer: &Path, record_flags: &[&str]) -> PathBuf {
        self.record_with("--write-batch", producer_label, producer, record_flags)
    }

    /// [`Self::record`] with the batch option spelled `batch_option`.
    fn record_with(
        &self,
        batch_option: &str,
        producer_label: &str,
        producer: &Path,
        record_flags: &[&str],
    ) -> PathBuf {
        let batch = self.temp.path().join(format!("{producer_label}.batch"));
        let record_dest = self.temp.path().join(format!("{producer_label}-record"));
        copy_tree(&self.seed, &record_dest);
        let mut args = vec!["-a"];
        args.extend_from_slice(record_flags);
        let batch_flag = format!("{batch_option}={}", batch.display());
        args.push(&batch_flag);
        let out = run_rsync(
            producer,
            &args,
            &[
                format!("{}/", self.src.display()),
                format!("{}/", record_dest.display()),
            ],
        );
        assert!(
            out.status.success(),
            "{producer_label}: recording must exit 0, got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            fs::metadata(&batch).map_or(0, |m| m.len()) > 0,
            "{producer_label}: a non-empty batch file must be produced"
        );
        batch
    }

    fn replay(
        &self,
        bin: &Path,
        replayer: &str,
        producer: &str,
        batch: &Path,
        replay_flags: &[&str],
    ) -> Replay {
        let dest = self.temp.path().join(format!("{producer}-{replayer}"));
        copy_tree(&self.seed, &dest);
        let mut args = vec!["-a"];
        args.extend_from_slice(replay_flags);
        let batch_flag = format!("--read-batch={}", batch.display());
        args.push(&batch_flag);
        let output = run_rsync(bin, &args, &[format!("{}/", dest.display())]);
        Replay {
            label: format!("{producer}/{replayer}"),
            output,
            tree: snapshot_tree(&dest),
        }
    }

    /// Replays `batch` with both implementations onto trees that already
    /// hold the fully updated state (the up-to-date cell).
    fn replay_up_to_date(&self, replay_flags: &[&str]) -> (Replay, Replay) {
        let updated = self.temp.path().join("upstream-batch-record");
        assert!(
            updated.is_dir(),
            "run() must record the upstream batch before an up-to-date replay"
        );
        self.replay_upstream_batch("uptodate", &updated, &|_| {}, replay_flags)
    }

    /// Replays the upstream-recorded batch with both implementations onto
    /// copies of the seed that `prepare` then changes: a destination that
    /// moved on after the recording.
    fn replay_into_changed_seed(
        &self,
        prepare: &dyn Fn(&Path),
        replay_flags: &[&str],
    ) -> (Replay, Replay) {
        self.replay_upstream_batch("changed", &self.seed, prepare, replay_flags)
    }

    fn replay_upstream_batch(
        &self,
        cell: &str,
        base: &Path,
        prepare: &dyn Fn(&Path),
        replay_flags: &[&str],
    ) -> (Replay, Replay) {
        let batch = self.temp.path().join("upstream-batch.batch");
        assert!(
            batch.is_file(),
            "run() must record the upstream batch first"
        );
        let mut replays = Vec::new();
        for (replayer, bin) in [("oc-replay", &self.oc), ("upstream-replay", &self.upstream)] {
            let dest = self.temp.path().join(format!("{cell}-{replayer}"));
            copy_tree(base, &dest);
            prepare(&dest);
            let mut args = vec!["-a"];
            args.extend_from_slice(replay_flags);
            let batch_flag = format!("--read-batch={}", batch.display());
            args.push(&batch_flag);
            let output = run_rsync(bin, &args, &[format!("{}/", dest.display())]);
            replays.push(Replay {
                label: format!("{cell}/{replayer}"),
                output,
                tree: snapshot_tree(&dest),
            });
        }
        let upstream = replays.pop().expect("upstream replay");
        let oc = replays.pop().expect("oc replay");
        (oc, upstream)
    }
}

/// Asserts exit-code and destination-tree parity for every cell of the
/// matrix, plus cross-batch equality (identical fixture, so all four final
/// trees must coincide).
fn assert_tree_parity(matrix: &ParityMatrix) {
    let mut reference: Option<(&str, &BTreeMap<String, String>)> = None;
    for (batch_label, oc, upstream) in &matrix.cells {
        assert_eq!(
            oc.output.status.code(),
            upstream.output.status.code(),
            "{batch_label}: replay exit codes diverge (oc stderr: {} | upstream stderr: {})",
            String::from_utf8_lossy(&oc.output.stderr),
            String::from_utf8_lossy(&upstream.output.stderr)
        );
        assert_eq!(
            oc.tree, upstream.tree,
            "{batch_label}: oc and upstream replays produced different destination trees"
        );
        match &reference {
            None => reference = Some((batch_label, &upstream.tree)),
            Some((ref_label, ref_tree)) => assert_eq!(
                &&upstream.tree, ref_tree,
                "replays of {batch_label} and {ref_label} diverge on the same fixture"
            ),
        }
    }
}

fn stdout_lines(replay: &Replay) -> Vec<String> {
    String::from_utf8_lossy(&replay.output.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn build_basic_src(src: &Path) {
    fs::create_dir_all(src.join("sub")).expect("create src/sub");
    fs::write(src.join("alpha.txt"), b"alpha v2 payload\n").expect("write alpha");
    fs::write(src.join("sub/beta.txt"), vec![b'b'; 40_000]).expect("write beta");
    fs::write(src.join("fresh.txt"), b"fresh file\n").expect("write fresh");
}

fn build_basic_seed(seed: &Path) {
    // Same name, different content: forces a genuine delta transfer.
    fs::write(seed.join("alpha.txt"), b"alpha v1 stale contents\n").expect("write stale alpha");
}

// ---------------------------------------------------------------------------
// Tree-parity cells
// ---------------------------------------------------------------------------

/// Baseline: a mixed tree (fresh file, stale basis, subdirectory) recorded
/// and replayed in all four producer x replayer combinations must yield one
/// identical destination tree and identical exit codes.
#[test]
fn replay_tree_parity_matches_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &[]);
    assert_tree_parity(&matrix);
}

/// One replay's output and the tree it left (`None` when the destination is
/// missing).
type ReplayOutcome = (Output, Option<Tree>);

/// Compares the two replays of one cell.
type ReplayCheck<'a> = dyn Fn(&str, Option<&Tree>, &[ReplayOutcome; 2]) + 'a;

/// Replays an upstream-recorded and an oc-recorded batch with exactly
/// `replay_flags`, under both implementations, into a destination that exists
/// and into one that does not. `check` gets the cell name, the tree the
/// destination held before (`None` when it was missing) and the two replays,
/// oc first, each with the tree it left.
fn replay_into_present_and_missing(
    harness: &ParityHarness,
    batches: &[(&str, PathBuf)],
    replay_flags: &[&str],
    check: &ReplayCheck<'_>,
) {
    let before = snapshot_tree(&harness.seed);
    for (producer, batch) in batches {
        for present in [true, false] {
            let cell = format!("{replay_flags:?} {producer} present={present}");
            let work = tempfile::TempDir::new_in(harness.temp.path()).expect("cell dir");
            let replays =
                [("oc", &harness.oc), ("upstream", &harness.upstream)].map(|(name, bin)| {
                    let dest = work.path().join(name);
                    if present {
                        copy_tree(&harness.seed, &dest);
                    }
                    let batch_flag = format!("--read-batch={}", batch.display());
                    let mut args = replay_flags.to_vec();
                    args.push(&batch_flag);
                    let output = run_rsync(bin, &args, &[format!("{}/", dest.display())]);
                    let tree = dest.exists().then(|| snapshot_tree(&dest));
                    (output, tree)
                });
            check(&cell, present.then_some(&before), &replays);
        }
    }
}

/// An incremental batch replayed with options that rule incremental recursion
/// out is refused before the destination is touched. Accepting it would write
/// files where upstream exits 1. Plain `-r` still replays, so the refusal is
/// not simply always on.
///
/// upstream: compat.c:177-185, :805-811, main.c:674-676, options.c:665
#[test]
fn replay_refuses_an_incremental_batch_its_options_rule_out_like_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let batches = [
        ("upstream-batch", &harness.upstream),
        ("oc-batch", &harness.oc),
    ]
    .map(|(label, producer)| (label, harness.record(label, producer, &[])));

    for flags in [
        &["-r", "--no-inc-recursive"][..],
        &["-d"],
        &["-r", "--delete-after"],
        &["-r", "--delete-before"],
        &["-r", "--delay-updates"],
        &["-r", "--delay-symlinks"],
        &["-r", "--prune-empty-dirs"],
    ] {
        replay_into_present_and_missing(&harness, &batches, flags, &|cell, before, replays| {
            let causes = replays.each_ref().map(|(output, tree)| {
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                assert_eq!(output.status.code(), Some(1), "{cell}: {stderr}");
                assert_eq!(tree.as_ref(), before, "{cell}: destination touched");
                let (cause, trailer) = stderr.split_once('\n').expect("two lines");
                assert!(
                    trailer.contains("rsync error: syntax or usage error (code 1) at ")
                        && trailer.contains(" [Receiver=")
                        && trailer.lines().count() == 1,
                    "{cell}: {stderr}"
                );
                (cause.to_owned(), output.stdout.clone())
            });
            assert_eq!(causes[0], causes[1], "{cell}");
        });
    }

    // Without -t the new entries carry the time of the run.
    let without_mtime = |tree: &Option<Tree>| -> Tree {
        let tree = tree.as_ref().expect("a replayed destination");
        let strip = |line: &String| {
            line.split(' ')
                .filter(|field| !field.starts_with("mtime="))
                .collect::<Vec<_>>()
                .join(" ")
        };
        tree.iter().map(|(k, v)| (k.clone(), strip(v))).collect()
    };
    replay_into_present_and_missing(&harness, &batches, &["-r"], &|cell, _, replays| {
        for (output, tree) in replays {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(0), "{cell}: {stderr}");
            assert!(without_mtime(tree).contains_key("sub/beta.txt"), "{cell}");
        }
        assert_eq!(
            without_mtime(&replays[0].1),
            without_mtime(&replays[1].1),
            "{cell}"
        );
    });
}

/// `--delete` on replay must reproduce upstream's deletion set: extras in
/// the destination that are absent from the recorded file list disappear,
/// on both batch directions. Upstream runs the deletion from the LOCAL
/// generator at replay time, so `--delete` is passed to the replays too.
#[test]
fn replay_delete_parity_matches_upstream() {
    let build_seed = |seed: &Path| {
        build_basic_seed(seed);
        fs::write(seed.join("extra.txt"), b"delete me\n").expect("write extra");
        fs::create_dir_all(seed.join("extra_dir")).expect("create extra dir");
        fs::write(seed.join("extra_dir/inner.txt"), b"delete me too\n").expect("write inner");
    };
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_seed) else {
        return;
    };
    let matrix = harness.run(&["--delete"], &["--delete"]);
    for (_, oc, _) in &matrix.cells {
        assert!(
            !oc.tree.contains_key("extra.txt") && !oc.tree.contains_key("extra_dir"),
            "{}: the deletion pass must remove extraneous entries; tree: {:?}",
            oc.label,
            oc.tree.keys().collect::<Vec<_>>()
        );
    }
    assert_tree_parity(&matrix);
}

/// `--dirs` lists a subdirectory without its contents, so `--delete` leaves
/// what it holds alone, in the replay of a batch as in the copy itself
/// (flist.c:752-758, generator.c:443).
#[test]
fn replay_delete_keeps_the_contents_of_directories_listed_by_dirs() {
    let build_src = |src: &Path| {
        fs::create_dir(src.join("sub")).expect("create src/sub");
        fs::write(src.join("sub/unlisted"), b"not copied").expect("write unlisted");
        fs::write(src.join("file"), b"data").expect("write file");
    };
    let build_seed = |seed: &Path| {
        fs::create_dir(seed.join("sub")).expect("create seed/sub");
        fs::write(seed.join("sub/kept"), b"keep me").expect("write kept");
        fs::write(seed.join("extra"), b"delete me").expect("write extra");
    };
    for protocol in ["--protocol=29", "--protocol=30", "--protocol=32"] {
        let Some(harness) = ParityHarness::new(&build_src, &build_seed) else {
            return;
        };
        let flags = ["--no-recursive", "--dirs", "--delete"];
        let matrix = harness.run(&[&flags[..], &[protocol]].concat(), &flags);
        for replay in matrix.cells.iter().flat_map(|(_, oc, up)| [oc, up]) {
            let names: Vec<_> = replay.tree.keys().map(String::as_str).collect();
            let cell = format!("{} {protocol}", replay.label);
            assert!(names.contains(&"sub/kept"), "{cell}: {names:?}");
            assert!(!names.contains(&"extra"), "{cell}: {names:?}");
        }
        assert_tree_parity(&matrix);
    }
}

/// `--read-batch -aH` must materialize the hardlink group the same way the
/// producing implementation would over the wire: after replay the leader and
/// follower both exist and share one inode (nlink 2), while an unlinked file
/// stays independent.
///
/// This pins the batch replay's `-H` materialization for EACH implementation
/// against ITS OWN recording (the self cells), and cross-checks that oc's
/// replayed tree is identical to upstream's - inode grouping included. It does
/// NOT replay one implementation's batch under the other: oc's local
/// `--write-batch` re-encodes a synthetic flist (batch_setup.rs) whose hardlink
/// group index uses base 0, whereas upstream's local `-aH` batch reserves ndx 0
/// (`flist.c:3606`, incremental-recursion `ndx_start == 1`), so the group index
/// bases differ and cross-implementation replay of a hardlink batch is a
/// distinct, pre-existing gap tracked separately. Each self cell is fully
/// upstream-faithful and is what the reunified replay regressed.
#[test]
fn replay_hardlink_pair_parity() {
    let build_src = |src: &Path| {
        fs::write(src.join("leader.txt"), b"linked payload\n").expect("write leader");
        fs::hard_link(src.join("leader.txt"), src.join("follower.txt")).expect("link follower");
        fs::write(src.join("solo.txt"), b"unlinked payload\n").expect("write solo");
    };
    let Some(harness) = ParityHarness::new(&build_src, &|_seed| {}) else {
        return;
    };

    let mut trees: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    for (label, bin) in [("oc", &harness.oc), ("upstream", &harness.upstream)] {
        let batch = harness.temp.path().join(format!("{label}-hl.batch"));
        let record_dest = harness.temp.path().join(format!("{label}-hl-record"));
        copy_tree(&harness.seed, &record_dest);
        let write_flag = format!("--write-batch={}", batch.display());
        let record = run_rsync(
            bin,
            &["-a", "-H", &write_flag],
            &[
                format!("{}/", harness.src.display()),
                format!("{}/", record_dest.display()),
            ],
        );
        assert!(
            record.status.success(),
            "{label}: -aH --write-batch must exit 0, got {:?}\nstderr: {}",
            record.status.code(),
            String::from_utf8_lossy(&record.stderr)
        );

        let replay_dest = harness.temp.path().join(format!("{label}-hl-replay"));
        copy_tree(&harness.seed, &replay_dest);
        let read_flag = format!("--read-batch={}", batch.display());
        let replay = run_rsync(
            bin,
            &["-a", "-H", &read_flag],
            &[format!("{}/", replay_dest.display())],
        );
        assert!(
            replay.status.success(),
            "{label}: -aH --read-batch must exit 0 (silent data loss otherwise), got {:?}\nstderr: {}",
            replay.status.code(),
            String::from_utf8_lossy(&replay.stderr)
        );

        let tree = snapshot_tree(&replay_dest);
        let leader = tree
            .get("leader.txt")
            .unwrap_or_else(|| panic!("{label}: replay must produce leader.txt"));
        let follower = tree
            .get("follower.txt")
            .unwrap_or_else(|| panic!("{label}: replay must produce follower.txt"));
        // snapshot_tree records `nlink=` and a shared-inode `group=` token (the
        // relative path of the group's alphabetically-first member). The pair
        // sharing one inode is exactly the hardlink identity the reunified
        // replay dropped.
        assert!(
            leader.contains("nlink=2") && follower.contains("nlink=2"),
            "{label}: replay must hardlink the pair (nlink=2); got leader={leader} follower={follower}"
        );
        let group_token = |line: &str| -> String {
            line.split_once("group=")
                .and_then(|(_, rest)| rest.split_once(" bytes="))
                .map_or_default(|(g, _)| g.to_string())
        };
        let leader_group = group_token(leader);
        assert!(
            !leader_group.is_empty() && leader_group == group_token(follower),
            "{label}: leader and follower must share one inode; got leader={leader} follower={follower}"
        );
        let solo = tree
            .get("solo.txt")
            .unwrap_or_else(|| panic!("{label}: replay must produce solo.txt"));
        assert!(
            solo.contains("nlink=1"),
            "{label}: the unlinked file must stay independent; got {solo}"
        );
        trees.push((label.to_string(), tree));
    }

    let (oc_label, oc_tree) = &trees[0];
    let (up_label, up_tree) = &trees[1];
    assert_eq!(
        oc_tree, up_tree,
        "{oc_label} and {up_label} self-replays of an -aH hardlink batch must yield identical trees"
    );
}

// ---------------------------------------------------------------------------
// Output cells
// ---------------------------------------------------------------------------

/// Itemize rows for transferred FILES must match upstream byte for byte, in
/// order, on both batch directions.
#[test]
fn replay_itemize_file_rows_match_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &["-i"]);
    let file_rows = |replay: &Replay| -> Vec<String> {
        stdout_lines(replay)
            .into_iter()
            .filter(|line| matches!(line.as_bytes().get(1), Some(b'f' | b'L')))
            .collect()
    };
    for (batch_label, oc, upstream) in &matrix.cells {
        let oc_rows = file_rows(oc);
        assert_eq!(
            oc_rows,
            file_rows(upstream),
            "{batch_label}: itemized file rows diverge"
        );
        assert!(
            !oc_rows.is_empty(),
            "{batch_label}: the fixture must itemize at least one file row"
        );
    }
    assert_tree_parity(&matrix);
}

/// The FULL `-i` output must match, directory rows included. Upstream
/// itemizes `./` and created subdirectories on replay.
#[test]
fn replay_itemize_directory_rows_match_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &["-i"]);
    for (batch_label, oc, upstream) in &matrix.cells {
        assert_eq!(
            stdout_lines(oc),
            stdout_lines(upstream),
            "{batch_label}: full itemize output diverges"
        );
    }
}

/// The transfer-shaped `--stats` totals must match upstream: deleted
/// counts, transferred counts and the literal/matched byte split. Timing
/// lines and transfer rates are inherently host-dependent and are not
/// compared; the file-count, created-count and byte-accounting lines with
/// known divergences are pinned separately below.
#[test]
fn replay_stats_transfer_totals_match_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &["--stats"]);
    const STABLE_PREFIXES: &[&str] = &[
        "Number of deleted files:",
        "Number of regular files transferred:",
        "Total file size:",
        "Total transferred file size:",
        "Literal data:",
        "Matched data:",
    ];
    let stable_lines = |replay: &Replay| -> Vec<String> {
        stdout_lines(replay)
            .into_iter()
            .filter(|line| STABLE_PREFIXES.iter().any(|p| line.starts_with(p)))
            .collect()
    };
    for (batch_label, oc, upstream) in &matrix.cells {
        let oc_lines = stable_lines(oc);
        assert_eq!(
            oc_lines,
            stable_lines(upstream),
            "{batch_label}: --stats transfer totals diverge"
        );
        assert_eq!(
            oc_lines.len(),
            STABLE_PREFIXES.len(),
            "{batch_label}: every compared stats line must be present; got {oc_lines:?}"
        );
    }
    assert_tree_parity(&matrix);
}

/// The remaining `--stats` lines must match too: the flist entry counts,
/// the created-files count and the wire byte accounting.
///
/// The byte counters and file-list times come from the recorded trailer
/// (main.c:388-398), so both replays of one batch print the same values.
#[test]
fn replay_stats_file_counts_and_bytes_match_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &["--stats"]);
    const PINNED_PREFIXES: &[&str] = &[
        "Number of files:",
        "Number of created files:",
        "File list generation time:",
        "File list transfer time:",
        "Total bytes sent:",
        "Total bytes received:",
    ];
    let pinned_lines = |replay: &Replay| -> Vec<String> {
        stdout_lines(replay)
            .into_iter()
            .filter(|line| PINNED_PREFIXES.iter().any(|p| line.starts_with(p)))
            .collect()
    };
    for (batch_label, oc, upstream) in &matrix.cells {
        assert_eq!(
            pinned_lines(oc),
            pinned_lines(upstream),
            "{batch_label}: --stats file counts / byte accounting diverge"
        );
    }
}

/// Writer fidelity: upstream must see the SAME transfer stream whether the
/// batch was recorded by upstream or by oc, so upstream's replay of oc's
/// batch must itemize exactly like upstream's replay of its own batch.
/// This is the one comparison that can catch a recording defect the final
/// trees hide (both replays of a degraded batch degrade identically).
#[test]
fn recorded_batch_itemizes_identically_under_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &["-i"]);
    let upstream_outputs: Vec<(String, Vec<String>)> = matrix
        .cells
        .iter()
        .map(|(batch_label, _, upstream)| (batch_label.clone(), stdout_lines(upstream)))
        .collect();
    let [(up_label, up_lines), (oc_label, oc_lines)] = upstream_outputs.as_slice() else {
        panic!("expected exactly two recorded batches");
    };
    assert_eq!(
        oc_lines, up_lines,
        "upstream replay itemizes {oc_label} differently from {up_label}: \
         the recorded streams are not equivalent"
    );
}

// ---------------------------------------------------------------------------
// Up-to-date (no-op) replay
// ---------------------------------------------------------------------------

/// Re-applying a batch to an already-updated destination must be a no-op on
/// both implementations: exit 0, destination byte-identical before and
/// after, and both replays agreeing.
#[test]
fn replay_up_to_date_is_a_noop_on_both() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let matrix = harness.run(&[], &[]);
    assert_tree_parity(&matrix);
    let baseline = snapshot_tree(&harness.temp.path().join("upstream-batch-record"));

    let (oc, upstream) = harness.replay_up_to_date(&[]);
    for replay in [&oc, &upstream] {
        assert!(
            replay.output.status.success(),
            "{}: an up-to-date replay must exit 0, got {:?}\nstderr: {}",
            replay.label,
            replay.output.status.code(),
            String::from_utf8_lossy(&replay.output.stderr)
        );
        assert_eq!(
            replay.tree, baseline,
            "{}: an up-to-date replay must leave the destination untouched",
            replay.label
        );
    }
}

/// Upstream announces every batched update its local generator no longer
/// wants: `(Skipping batched update for "NAME")` per receiver.c:1054-1065,
/// printed at default verbosity with exit 0.
#[test]
fn replay_up_to_date_skipping_notices_match_upstream() {
    let Some(harness) = ParityHarness::new(&build_basic_src, &build_basic_seed) else {
        return;
    };
    let _ = harness.run(&[], &[]);
    let (oc, upstream) = harness.replay_up_to_date(&[]);
    let notices = |replay: &Replay| -> Vec<String> {
        stdout_lines(replay)
            .into_iter()
            .filter(|line| line.contains("Skipping batched update"))
            .collect()
    };
    let upstream_notices = notices(&upstream);
    assert!(
        !upstream_notices.is_empty(),
        "upstream must announce at least one skipped batched update"
    );
    assert_eq!(
        notices(&oc),
        upstream_notices,
        "up-to-date replay skip notices diverge"
    );
}

// ---------------------------------------------------------------------------
// Redo phase: failed verification, resends and missing updates
// ---------------------------------------------------------------------------

/// The one-block (700-byte) basis of the redo fixture's `f2`.
fn redo_basis() -> Vec<u8> {
    (0..700u32)
        .map(|k| 0x30 + ((k * 37 + 11) % 64) as u8)
        .collect()
}

/// `f2`'s source: the basis with four bytes moved so the rolling checksum is
/// unchanged and, under `--checksum-seed=1`, so are the first two bytes of
/// the seeded MD5 block sum - all of the strong sum a 700-byte file carries in
/// the first pass (generator.c:838-845). The recording sender matches the
/// stale block, the rebuilt file fails verification, and the file is redone
/// with full-length sums, so the batch holds a resend row for `f2`.
fn redo_source() -> Vec<u8> {
    let mut data = redo_basis();
    data[178] += 1;
    data[179] -= 1;
    data[409] -= 1;
    data[410] += 1;
    data
}

const REDO_RECORD_FLAGS: &[&str] = &[
    "--no-whole-file",
    "--checksum-choice=md5",
    "--checksum-seed=1",
];

fn build_redo_src(src: &Path) {
    let mut f1 = vec![b'x'; 4200];
    f1.extend_from_slice(b"tail\n");
    fs::write(src.join("f1"), f1).expect("write f1");
    fs::write(src.join("f2"), redo_source()).expect("write f2");
    fs::write(src.join("g"), b"g same\n").expect("write g");
}

fn build_redo_seed(seed: &Path) {
    fs::write(seed.join("f1"), vec![b'x'; 4200]).expect("write seed f1");
    fs::write(seed.join("f2"), redo_basis()).expect("write seed f2");
    fs::write(seed.join("g"), b"g same\n").expect("write seed g");
}

/// The redo fixture with its batch recorded by upstream. `g` is up to date
/// when the batch is recorded, so the batch carries no row for it.
///
/// Only upstream records here: an oc recording of this redo is a separate
/// defect (task 1102) - rsync 3.5.2 hangs replaying it.
fn redo_harness(record_flags: &[&str]) -> Option<ParityHarness> {
    let harness = ParityHarness::new(&build_redo_src, &build_redo_seed)?;
    test_support::file_times::set_file_mtime(
        harness.seed.join("g"),
        FileTime::from_unix_time(SRC_MTIME, 0),
    )
    .expect("stamp seed g");
    harness.record("upstream-batch", &harness.upstream, record_flags);
    Some(harness)
}

/// Rewrites `name` under `dest` with `data`, backdated like the seed.
fn rewrite_backdated(dest: &Path, name: &str, data: &[u8]) {
    let path = dest.join(name);
    fs::write(&path, data).expect("rewrite destination file");
    test_support::file_times::set_file_mtime(&path, FileTime::from_unix_time(SEED_MTIME, 0))
        .expect("backdate destination file");
}

/// Every `(Skipping|No) batched update ...` line, stdout then stderr.
fn batched_update_lines(replay: &Replay) -> Vec<String> {
    let mut text = String::from_utf8_lossy(&replay.output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&replay.output.stderr));
    text.lines()
        .filter(|line| line.contains("batched update"))
        .map(str::to_string)
        .collect()
}

/// Every `failed verification` line on stderr.
fn failed_verification_lines(replay: &Replay) -> Vec<String> {
    String::from_utf8_lossy(&replay.output.stderr)
        .lines()
        .filter(|line| line.contains("failed verification"))
        .map(str::to_string)
        .collect()
}

/// Asserts that oc's replay ends like upstream's: exit code, destination
/// tree and the lines `select` picks; and that upstream printed `expected`,
/// so the cell cannot pass on two silent runs.
fn assert_replays_agree(
    oc: &Replay,
    upstream: &Replay,
    select: &dyn Fn(&Replay) -> Vec<String>,
    expected: &str,
) {
    let upstream_lines = select(upstream);
    assert!(
        upstream_lines.iter().any(|line| line == expected),
        "{}: upstream must print {expected:?}; got {upstream_lines:?}\nstderr: {}",
        upstream.label,
        String::from_utf8_lossy(&upstream.output.stderr)
    );
    assert_eq!(select(oc), upstream_lines, "{}: lines diverge", oc.label);
    assert_eq!(
        oc.output.status.code(),
        upstream.output.status.code(),
        "{}: exit codes diverge (oc stderr: {})",
        oc.label,
        String::from_utf8_lossy(&oc.output.stderr)
    );
    assert_eq!(
        oc.tree, upstream.tree,
        "{}: destination trees diverge",
        oc.label
    );
}

/// A recorded update that fails verification on replay is discarded and the
/// recorded resend applies, as receiver.c:1502-1538 and we_want_redo()
/// (receiver.c:800-817) do: exit 0 with `f2` holding the source. Under `-i`
/// the failure prints upstream's "(may try again)" warning.
#[test]
fn replay_applies_the_recorded_resend_after_a_failed_verification() {
    let Some(harness) = redo_harness(REDO_RECORD_FLAGS) else {
        return;
    };
    let (oc, upstream) = harness.replay_into_changed_seed(&|_| {}, &["-i"]);
    assert_replays_agree(
        &oc,
        &upstream,
        &failed_verification_lines,
        "WARNING: f2 failed verification -- update discarded (may try again).",
    );
    assert_eq!(oc.output.status.code(), Some(0), "{}", oc.label);
}

/// In place, the first row overwrites the file and the resend finds what
/// failed the check, so the backup is made once, before the first row. The
/// seed's `f2` has an end the first row cuts off, so a backup of that result
/// is not taken for the original.
///
/// upstream: generator.c check_for_finished_files() - `make_backups =
/// -make_backups; /* avoid dup backup w/inplace */`
#[test]
fn replayed_resend_in_place_keeps_the_first_backup() {
    let mut record = REDO_RECORD_FLAGS.to_vec();
    record.push("--inplace");
    let Some(harness) = redo_harness(&record) else {
        return;
    };
    let old = [redo_basis().as_slice(), b"old end\n"].concat();
    let (oc, upstream) = harness.replay_into_changed_seed(
        &|dest| rewrite_backdated(dest, "f2", &old),
        &["-i", "--inplace", "--backup"],
    );
    assert_replays_agree(
        &oc,
        &upstream,
        &failed_verification_lines,
        "WARNING: f2 failed verification -- update retained (may try again).",
    );
    let backup = &upstream.tree["f2~"];
    assert!(
        backup.ends_with(&format!("bytes={old:?}")),
        "{}: the backup must have the old contents, got {backup}",
        upstream.label
    );
}

/// A resend row for a file the replaying generator did not want is skipped
/// with upstream's "resend of" notice (receiver.c:1054-1065).
#[test]
fn replay_skips_an_unwanted_resend_like_upstream() {
    let Some(harness) = redo_harness(REDO_RECORD_FLAGS) else {
        return;
    };
    let (oc, upstream) = harness.replay_up_to_date(&[]);
    assert_replays_agree(
        &oc,
        &upstream,
        &batched_update_lines,
        "(Skipping batched update for resend of \"f2\")",
    );
}

/// A file the replaying generator asks for that the batch never updated is
/// reported by no_batched_update() (receiver.c:785-798), exit 23. Recorded
/// without INC_RECURSE: there rsync 3.5.2 hangs after the report.
#[test]
fn replay_reports_a_requested_file_the_batch_lacks_like_upstream() {
    let mut record = REDO_RECORD_FLAGS.to_vec();
    record.push("--no-inc-recursive");
    let Some(harness) = redo_harness(&record) else {
        return;
    };
    let (oc, upstream) =
        harness.replay_into_changed_seed(&|dest| rewrite_backdated(dest, "g", b"g changed\n"), &[]);
    assert_replays_agree(
        &oc,
        &upstream,
        &batched_update_lines,
        "(No batched update for \"g\")",
    );
    assert_eq!(oc.output.status.code(), Some(23), "{}", oc.label);
}

/// A file that fails verification on replay, when the batch carries no
/// resend for it, is reported as the next resend row passes it (we_want_redo,
/// receiver.c:800-817), exit 23.
#[test]
fn replay_reports_a_failed_file_the_batch_never_resends_like_upstream() {
    let Some(harness) = redo_harness(REDO_RECORD_FLAGS) else {
        return;
    };
    let (oc, upstream) =
        harness.replay_into_changed_seed(&|dest| rewrite_backdated(dest, "f1", &[b'y'; 4200]), &[]);
    assert_replays_agree(
        &oc,
        &upstream,
        &batched_update_lines,
        "(No batched update for resend of \"f1\")",
    );
    assert_eq!(oc.output.status.code(), Some(23), "{}", oc.label);
}

// ---------------------------------------------------------------------------
// Cross-implementation hardlink batch replay (task #18)
// ---------------------------------------------------------------------------

/// Records `build_src`'s hardlink cluster with `producer`, replays the batch
/// with `consumer` into a fresh seeded destination, and asserts the cluster is
/// reconstructed the way upstream does: every named member present, all sharing
/// ONE inode with `cluster.len()` links, and the unlinked control independent.
///
/// `cluster` lists the hardlinked names (any order), `content` is their shared
/// payload, `solo` is an unlinked control file. Both cross directions are
/// exercised: upstream-writes/oc-reads and oc-writes/upstream-reads.
fn assert_cross_impl_hardlink_parity(
    build_src: &dyn Fn(&Path),
    cluster: &[&str],
    content: &[u8],
    solo: &str,
) {
    let Some(harness) = ParityHarness::new(build_src, &|_seed| {}) else {
        return;
    };

    for (producer_label, producer, consumer_label, consumer) in [
        ("upstream", &harness.upstream, "oc", &harness.oc),
        ("oc", &harness.oc, "upstream", &harness.upstream),
    ] {
        let label = format!("{producer_label}-writes/{consumer_label}-reads");
        let batch = harness
            .temp
            .path()
            .join(format!("{producer_label}-x.batch"));
        let record = harness
            .temp
            .path()
            .join(format!("{producer_label}-x-record"));
        copy_tree(&harness.seed, &record);

        let write_flag = format!("--write-batch={}", batch.display());
        let record_out = run_rsync(
            producer,
            &["-a", "-H", &write_flag],
            &[
                format!("{}/", harness.src.display()),
                format!("{}/", record.display()),
            ],
        );
        assert!(
            record_out.status.success(),
            "{label}: {producer_label} --write-batch -aH must exit 0, got {:?}\nstderr: {}",
            record_out.status.code(),
            String::from_utf8_lossy(&record_out.stderr)
        );

        let replay = harness
            .temp
            .path()
            .join(format!("{producer_label}-x-replay"));
        copy_tree(&harness.seed, &replay);
        let read_flag = format!("--read-batch={}", batch.display());
        let replay_out = run_rsync(
            consumer,
            &["-a", "-H", &read_flag],
            &[format!("{}/", replay.display())],
        );
        assert!(
            replay_out.status.success(),
            "{label}: {consumer_label} --read-batch -aH must exit 0 (silent data loss otherwise), \
             got {:?}\nstderr: {}",
            replay_out.status.code(),
            String::from_utf8_lossy(&replay_out.stderr)
        );

        // Every cluster member must exist, carry the payload, and share one inode.
        let mut inode = None;
        for name in cluster {
            let path = replay.join(name);
            assert!(
                path.exists(),
                "{label}: replay must produce cluster member '{name}'"
            );
            assert_eq!(
                fs::read(&path).unwrap_or_else(|e| panic!("{label}: read '{name}': {e}")),
                content,
                "{label}: cluster member '{name}' must carry the payload"
            );
            let meta = fs::metadata(&path).expect("stat cluster member");
            assert_eq!(
                meta.nlink() as usize,
                cluster.len(),
                "{label}: '{name}' must report nlink={}, got {}",
                cluster.len(),
                meta.nlink()
            );
            match inode {
                None => inode = Some(meta.ino()),
                Some(first) => assert_eq!(
                    meta.ino(),
                    first,
                    "{label}: all cluster members must share one inode"
                ),
            }
        }

        // The unlinked control must stay independent of the cluster.
        let solo_path = replay.join(solo);
        assert!(
            solo_path.exists(),
            "{label}: replay must produce the unlinked control '{solo}'"
        );
        let solo_meta = fs::metadata(&solo_path).expect("stat solo");
        assert_eq!(
            solo_meta.nlink(),
            1,
            "{label}: the unlinked control must stay independent, got nlink={}",
            solo_meta.nlink()
        );
        assert_ne!(
            Some(solo_meta.ino()),
            inode,
            "{label}: the unlinked control must not join the cluster"
        );
    }
}

/// A two-name hardlink cluster must survive cross-implementation batch replay in
/// BOTH directions.
///
/// Regression guard for the cross-impl hardlink batch fix (task #18): oc's
/// `--write-batch` ships the cluster's single payload under the sorted-LAST
/// member's NDX - the `FLAG_HLINK_LAST` data-holder upstream's generator
/// transfers (upstream `hlink.c:113-194 match_gnums()`, `hlink.c:510-599
/// finish_hard_link()`) - and the receiver's `create_hardlinks` links every
/// other group member (including an unmaterialized sorted-first leader) to
/// whichever member actually materialized on disk. Before the fix oc shipped
/// under the sorted-FIRST member, so oc reading an upstream batch silently
/// dropped the leader (exit 0) and upstream reading an oc batch failed (exit 23);
/// a plain network `-H` transfer was unaffected, which is why the divergence was
/// specific to the batch write + batch-replay paths.
#[test]
fn cross_impl_hardlink_batch_pair_parity() {
    let build_src = |src: &Path| {
        fs::write(src.join("aaa_leader.txt"), b"linked payload\n").expect("write leader");
        fs::hard_link(src.join("aaa_leader.txt"), src.join("zzz_holder.txt")).expect("link holder");
        fs::write(src.join("mmm_solo.txt"), b"solo payload\n").expect("write solo");
    };
    assert_cross_impl_hardlink_parity(
        &build_src,
        &["aaa_leader.txt", "zzz_holder.txt"],
        b"linked payload\n",
        "mmm_solo.txt",
    );
}

/// A three-name hardlink cluster must survive cross-implementation batch replay
/// in BOTH directions - the same divergence as the pair case, stressed with a
/// middle member so an off-by-one in the group index cannot pass by luck.
#[test]
fn cross_impl_hardlink_batch_triple_parity() {
    let build_src = |src: &Path| {
        fs::write(src.join("b_mid.txt"), b"triple payload\n").expect("write mid");
        fs::hard_link(src.join("b_mid.txt"), src.join("a_first.txt")).expect("link first");
        fs::hard_link(src.join("b_mid.txt"), src.join("z_last.txt")).expect("link last");
        fs::write(src.join("solo.txt"), b"solo payload\n").expect("write solo");
    };
    assert_cross_impl_hardlink_parity(
        &build_src,
        &["a_first.txt", "b_mid.txt", "z_last.txt"],
        b"triple payload\n",
        "solo.txt",
    );
}

/// Files for a `--checksum` recording: at the destination `empty`, `block`,
/// `kib` and `sub/same` hold the same bytes, `changed` other bytes of the same
/// size, and `new` is absent. Only the up-to-date files show a missing sum:
/// the replay asks for them, and the batch holds no update for them.
///
/// 0, 64 and 1024 bytes are exact MD4 block multiples (checksum.c:630).
const CHECKSUM_SAME: &[(&str, usize)] = &[
    ("block", 64),
    ("empty", 0),
    ("kib", 1024),
    ("sub/same", 300),
];

/// `sub` sorts before `sub-x` and `zz`, files of its own level: the order in
/// which a protocol 28 list differs from a later one (flist.c:3906).
fn build_checksum_src(src: &Path) {
    for name in ["sub-x", "zz"] {
        fs::write(src.join(name), b"after sub").expect("write after sub");
    }
    fs::create_dir(src.join("sub")).expect("create src/sub");
    for (name, len) in CHECKSUM_SAME {
        fs::write(src.join(name), vec![b's'; *len]).expect("write same");
    }
    fs::write(src.join("changed"), b"new bytes").expect("write changed");
    fs::write(src.join("new"), b"only in the source").expect("write new");
}

fn build_checksum_seed(seed: &Path) {
    for name in ["sub-x", "zz"] {
        fs::write(seed.join(name), b"after sub").expect("write after sub");
    }
    fs::create_dir(seed.join("sub")).expect("create seed/sub");
    for (name, len) in CHECKSUM_SAME {
        fs::write(seed.join(name), vec![b's'; *len]).expect("write same");
    }
    fs::write(seed.join("changed"), b"old bytes").expect("write stale");
}

/// Records `harness`'s tree with `-c` under both batch options and both
/// programs, and asserts that every replay finishes with exit 0, no
/// `batched update` line and the source's bytes.
fn assert_checksum_batches_replay(harness: &ParityHarness, record_flags: &[&str]) {
    let mut flags = vec!["-c"];
    flags.extend_from_slice(record_flags);
    for option in ["--write-batch", "--only-write-batch"] {
        let mut cells = Vec::new();
        for (program, bin) in [("upstream", &harness.upstream), ("oc", &harness.oc)] {
            let label = format!("{program}{option}");
            let batch = harness.record_with(option, &label, bin, &flags);
            let oc = harness.replay(&harness.oc, "oc-replay", &label, &batch, &[]);
            let upstream =
                harness.replay(&harness.upstream, "upstream-replay", &label, &batch, &[]);
            for replay in [&oc, &upstream] {
                assert_eq!(
                    batched_update_lines(replay),
                    Vec::<String>::new(),
                    "{}: {record_flags:?}",
                    replay.label
                );
                assert_eq!(
                    replay.output.status.code(),
                    Some(0),
                    "{}: {record_flags:?}: {}",
                    replay.label,
                    String::from_utf8_lossy(&replay.output.stderr)
                );
                let dest = harness.temp.path().join(replay.label.replace('/', "-"));
                assert_eq!(
                    fs::read(dest.join("changed")).expect("read changed"),
                    b"new bytes",
                    "{}",
                    replay.label
                );
            }
            cells.push((label, oc, upstream));
        }
        assert_tree_parity(&ParityMatrix { cells });
    }
}

/// The file list of a `-c` batch carries each file's sum, MD5 whatever the
/// seed (flist.c:1003-1011, compat.c:418-420, checksum.c:513-642).
#[test]
fn checksum_batch_replays_with_up_to_date_files() {
    for flags in [&[][..], &["--protocol=30"], &["--checksum-seed=7"]] {
        let Some(harness) = ParityHarness::new(&build_checksum_src, &build_checksum_seed) else {
            return;
        };
        assert_checksum_batches_replay(&harness, flags);
    }
}

/// Below protocol 30 the sums are MD4.
#[test]
fn checksum_batch_replays_with_up_to_date_files_below_protocol_30() {
    for flags in [
        &["--protocol=28"][..],
        &["--protocol=29"],
        &["--protocol=29", "--checksum-seed=7"],
    ] {
        let Some(harness) = ParityHarness::new(&build_checksum_src, &build_checksum_seed) else {
            return;
        };
        assert_checksum_batches_replay(&harness, flags);
    }
}

/// Files named on the command line are listed outside any directory walk.
#[test]
fn checksum_batch_of_file_operands_replays_when_up_to_date() {
    let Some(harness) = ParityHarness::new(&build_checksum_src, &build_checksum_seed) else {
        return;
    };
    let mut cells = Vec::new();
    for (label, bin) in [("upstream-ops", &harness.upstream), ("oc-ops", &harness.oc)] {
        let batch = harness.temp.path().join(format!("{label}.batch"));
        let dest = harness.temp.path().join(format!("{label}-record"));
        copy_tree(&harness.seed, &dest);
        let recorded = run_rsync(
            bin,
            &["-ac", &format!("--write-batch={}", batch.display())],
            &[
                harness.src.join("kib").display().to_string(),
                harness.src.join("new").display().to_string(),
                format!("{}/", dest.display()),
            ],
        );
        assert_eq!(recorded.status.code(), Some(0), "{label}: recording");
        let oc = harness.replay(&harness.oc, "oc-replay", label, &batch, &[]);
        let upstream = harness.replay(&harness.upstream, "upstream-replay", label, &batch, &[]);
        for replay in [&oc, &upstream] {
            assert_eq!(
                batched_update_lines(replay),
                Vec::<String>::new(),
                "{}",
                replay.label
            );
            assert_eq!(replay.output.status.code(), Some(0), "{}", replay.label);
        }
        cells.push((label.to_string(), oc, upstream));
    }
    assert_tree_parity(&ParityMatrix { cells });
}

/// Each record of a batch names its file by its place in the sorted list, and
/// below protocol 29 that list sorts a directory as a plain name
/// (flist.c:3888-3906). A record numbered by the later order names a directory.
#[test]
fn batch_file_numbers_follow_the_recorded_protocol() {
    let build = |src: &Path| {
        // `!x` and `+a` sort before the root's "." below protocol 29; `d-y`,
        // `d.x` and `d/` share a prefix.
        for name in [
            "!x", "+a", "d-y", "d.x", "new", "d/b", "d/c.x/e", "d/z", "two/c/q",
        ] {
            let path = src.join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            fs::write(path, format!("data of {name}")).expect("write source");
        }
        fs::hard_link(src.join("d/b"), src.join("zlink")).expect("link after");
        fs::hard_link(src.join("new"), src.join("d/a")).expect("link before");
    };
    for protocol in ["--protocol=28", "--protocol=29"] {
        for (flags, names) in [
            ("-a", &["/"][..]),
            ("-aH", &["/"]),
            ("-aR", &["/./new", "/./d", "/./two/c", "/./d.x"]),
        ] {
            assert_batches_replay_as_copied(&build, &[flags, protocol], names);
        }
    }
}

fn build_relative_src(src: &Path) {
    for name in ["a/b/c/s/f", "a/b/k/g", "a/m/h", "top"] {
        let path = src.join(name);
        fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        fs::write(path, format!("data of {name}")).expect("write source");
    }
    fs::set_permissions(src.join("a"), fs::Permissions::from_mode(0o700)).expect("chmod a");
    std::os::unix::fs::symlink("a", src.join("ln")).expect("link to a");
    std::os::unix::fs::symlink(".", src.join("self")).expect("link to the root");
}

/// A `-R` operand puts each of its parent directories in the file list, once
/// per operand prefix, and a leading `./` adds the root's "." (flist.c:2532-2590
/// send_implied_dirs(), flist.c:3017-3019). A reader refuses a name whose
/// parent the list does not hold (generator.c:2076-2107).
#[test]
fn batch_of_relative_operands_replays() {
    for operands in [
        &["/./a/b/c"][..],
        &["/./a/b/k/g"],
        // A slash at the end does not make it ".": the list names `a/b`.
        &["/./a/b/"],
        &["/./a/"],
        &["/./a/b/c", "/./a/b/k/g", "/./a/m"],
        &["/././a/m", "/./top"],
        // The second operand lists the directory the first one implied.
        &["/./a/b/k/g", "/./a"],
        // Operands that share parents, with another one between them.
        &["/./a/b/k/g", "/./top", "/./a/m"],
        // A parent, and the directory before `/././`, that is a symlink.
        &["/./ln/b/c"],
        &["/self/././a/m"],
    ] {
        for protocol in ["28", "29", "30", "31", "32"] {
            let protocol = format!("--protocol={protocol}");
            for flags in [
                &["-aR", &protocol][..],
                &["-aR", "--no-inc-recursive", &protocol],
            ] {
                assert_batches_replay_as_copied(&build_relative_src, flags, operands);
            }
        }
    }
}

/// One operand inside another lists the inner directory twice: once walked or
/// implied, once named. Every program must copy the same tree, modes and times
/// of the parents included, and a batch must replay with the same rows.
#[test]
fn batch_of_overlapping_relative_operands_replays() {
    const TIMES: [(&str, i64); 3] = [
        ("d/a/s", 1_580_000_000),
        ("d/a", 1_570_000_000),
        ("d", 1_560_000_000),
    ];
    let build = |src: &Path| {
        for name in ["d/top", "d/a/f", "d/a/s/g"] {
            let path = src.join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            fs::write(path, format!("data of {name}")).expect("write source");
        }
        for (name, mode) in [("d", 0o750), ("d/a", 0o700)] {
            fs::set_permissions(src.join(name), fs::Permissions::from_mode(mode)).expect("chmod");
        }
    };
    for operands in [
        ["/./d", "/./d/a"],
        ["/./d/a", "/./d"],
        ["/./d/a", "/./d/"],
        ["/./d/", "/./d/a"],
    ] {
        for protocol in ["28", "29", "30", "31", "32"] {
            let protocol = format!("--protocol={protocol}");
            for extra in [&[][..], &["--no-inc-recursive"], &["--no-implied-dirs"]] {
                let Some(harness) = ParityHarness::new(&build, &|_| {}) else {
                    return;
                };
                for (name, time) in TIMES {
                    test_support::file_times::set_file_mtime(
                        harness.src.join(name),
                        FileTime::from_unix_time(time, 0),
                    )
                    .expect("set directory time");
                }
                let flags = [&["-aiR", &protocol][..], extra].concat();
                let [upstream, oc] = assert_harness_batches_replay(&harness, &flags, &operands);
                let cell = format!("{flags:?} {operands:?}");
                assert_eq!(oc.copied, upstream.copied, "{cell}: the copies differ");
                // Without the parent's attributes the copy of `d/a` leaves work
                // for the later `d`: 3.5.2 sorts both operands into one list
                // first, a local copy takes them in turn and has more rows.
                if operands[0] == "/./d/a" && extra == ["--no-implied-dirs"] {
                    continue;
                }
                assert_eq!(oc.replay_rows, upstream.replay_rows, "{cell}: rows");
            }
        }
    }
}

/// No filter rule keeps an implied parent out of the list (flist.c:2545).
#[test]
fn batch_of_relative_operand_below_an_excluded_parent_replays() {
    for protocol in ["28", "29", "30", "32"] {
        let protocol = format!("--protocol={protocol}");
        for rule in ["--exclude=/a/b", "--exclude=b"] {
            assert_batches_replay_as_copied(
                &build_relative_src,
                &["-aR", rule, &protocol],
                &["/./a/b/c"],
            );
        }
    }
}

/// From protocol 30 on `--no-implied-dirs` still lists the parents, flagged so
/// that a reader leaves their attributes alone (flist.c:2857-2858,
/// generator.c:2238). Below 30 rsync 3.5.2 cannot make this copy at all.
#[test]
fn batch_without_implied_dir_attributes_replays() {
    for protocol in ["30", "31", "32"] {
        let protocol = format!("--protocol={protocol}");
        let Some(harness) = ParityHarness::new(&build_relative_src, &|_| {}) else {
            return;
        };
        let flags = ["-aR", "--no-implied-dirs", &protocol];
        for (program, bin) in [("upstream", &harness.upstream), ("oc", &harness.oc)] {
            let batch = record_relative(&harness, program, bin, &flags, "/./a/b/c");
            for (label, replayer) in [
                ("oc-replay", &harness.oc),
                ("upstream-replay", &harness.upstream),
            ] {
                let replay = harness.replay(replayer, label, program, &batch, &flags);
                let cell = format!("{} {flags:?}", replay.label);
                assert_eq!(
                    replay.output.status.code(),
                    Some(0),
                    "{cell}: {}",
                    String::from_utf8_lossy(&replay.output.stderr)
                );
                assert!(replay.tree.contains_key("a/b/c/s/f"), "{cell}");
                assert!(
                    !replay.tree["a"].contains("mode=700"),
                    "{cell}: the source's mode reached a: {}",
                    replay.tree["a"]
                );
            }
        }
    }
}

/// `--delete` on a replay sweeps the operand's directory and never a parent it
/// only implied: that parent goes out flagged as holding no content
/// (flist.c:755-756).
#[test]
fn delete_on_replay_leaves_implied_parents_alone() {
    let seed = |seed: &Path| {
        fs::create_dir_all(seed.join("a/b/c")).expect("create seed");
        for name in ["a/kept", "a/b/kept", "a/b/c/extra"] {
            fs::write(seed.join(name), "only at the destination").expect("write seed");
        }
    };
    for protocol in ["28", "29", "30", "32"] {
        let protocol = format!("--protocol={protocol}");
        let Some(harness) = ParityHarness::new(&build_relative_src, &seed) else {
            return;
        };
        let flags = ["-aR", &protocol];
        for (program, bin) in [("upstream", &harness.upstream), ("oc", &harness.oc)] {
            let batch = record_relative(&harness, program, bin, &flags, "/./a/b/c");
            for (label, replayer) in [
                ("oc-replay", &harness.oc),
                ("upstream-replay", &harness.upstream),
            ] {
                let replay = harness.replay(
                    replayer,
                    label,
                    program,
                    &batch,
                    &["-aR", "--delete", &protocol],
                );
                let cell = format!("{} {protocol}", replay.label);
                assert_eq!(
                    replay.output.status.code(),
                    Some(0),
                    "{cell}: {}",
                    String::from_utf8_lossy(&replay.output.stderr)
                );
                assert!(replay.tree.contains_key("a/kept"), "{cell}: a/kept");
                assert!(replay.tree.contains_key("a/b/kept"), "{cell}: a/b/kept");
                assert!(!replay.tree.contains_key("a/b/c/extra"), "{cell}: extra");
            }
        }
    }
}

/// Records a copy of one `-R` operand into a copy of the seed.
fn record_relative(
    harness: &ParityHarness,
    program: &str,
    bin: &Path,
    flags: &[&str],
    operand: &str,
) -> PathBuf {
    let batch = harness.temp.path().join(format!("{program}.batch"));
    let dest = harness.temp.path().join(format!("{program}-record"));
    copy_tree(&harness.seed, &dest);
    let write = format!("--write-batch={}", batch.display());
    let recorded = run_rsync(
        bin,
        &[flags, &[&write]].concat(),
        &[
            format!("{}{operand}", harness.src.display()),
            format!("{}/", dest.display()),
        ],
    );
    assert_eq!(
        recorded.status.code(),
        Some(0),
        "{program}: recording {flags:?}: {}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    batch
}

/// Copies `operands` (paths below the source) to a new directory with each
/// program while it records a batch, then replays both batches with both
/// programs: every replay must exit 0 and make the tree the copy made.
fn assert_batches_replay_as_copied(build: &dyn Fn(&Path), flags: &[&str], operands: &[&str]) {
    if let Some(harness) = ParityHarness::new(build, &|_| {}) {
        assert_harness_batches_replay(&harness, flags, operands);
    }
}

/// What one program copied, and what the replays of its batch printed.
struct RecordedCopy {
    copied: BTreeMap<String, String>,
    replay_rows: Vec<String>,
}

/// [`assert_batches_replay_as_copied`] on a prepared harness; returns the
/// results of rsync 3.5.2 and of oc-rsync.
fn assert_harness_batches_replay(
    harness: &ParityHarness,
    flags: &[&str],
    operands: &[&str],
) -> [RecordedCopy; 2] {
    [("upstream", &harness.upstream), ("oc", &harness.oc)].map(|(program, bin)| {
        let batch = harness.temp.path().join(format!("{program}.batch"));
        let copied = harness.temp.path().join(format!("{program}-copied"));
        fs::create_dir(&copied).expect("create destination");
        let mut args: Vec<String> = operands
            .iter()
            .map(|name| format!("{}{name}", harness.src.display()))
            .collect();
        args.push(format!("{}/", copied.display()));
        let write = format!("--write-batch={}", batch.display());
        let recorded = run_rsync(bin, &[flags, &[&write]].concat(), &args);
        assert_eq!(recorded.status.code(), Some(0), "{program}: recording");
        let expected = snapshot_tree(&copied);
        assert!(!expected.is_empty(), "{program}: the copy made files");
        let mut replay_rows = Vec::new();
        for (label, replayer) in [
            ("oc-replay", &harness.oc),
            ("upstream-replay", &harness.upstream),
        ] {
            let replay = harness.replay(replayer, label, program, &batch, flags);
            let cell = format!("{} {flags:?} {operands:?}", replay.label);
            assert_eq!(
                replay.output.status.code(),
                Some(0),
                "{cell}: {}",
                String::from_utf8_lossy(&replay.output.stderr)
            );
            assert_eq!(replay.tree, expected, "{cell}");
            replay_rows.push(String::from_utf8_lossy(&replay.output.stdout).into_owned());
        }
        RecordedCopy {
            copied: expected,
            replay_rows,
        }
    })
}

/// Operands that hold the same name put it in the file list twice. The reader
/// clears one of the two and refuses a record that names the cleared one
/// (flist.c:3701-3738, receiver.c:964-972); two `dir/` operands always share
/// the name ".". A shared directory sends one merged list, under the first of
/// the two (flist.c:2760-2774).
///
/// The operand directories are old: a second "." whose time matches the
/// destination's to the second changes nothing, so no record names it.
#[test]
fn batch_of_operands_with_a_common_name_replays() {
    let unshared: &[&str] = &["one/d/b", "one/z", "two/c/q", "two/y"];
    let shared: &[&str] = &[
        "one/c/p",
        "one/c/r/s",
        "one/both",
        "one/x",
        "one/w/in",
        "two/c/q",
        "two/c/r/t",
        "two/both",
        "two/x/in",
        "two/w",
    ];
    for names in [unshared, shared] {
        let build = |src: &Path| {
            for name in names {
                let path = src.join(name);
                fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
                fs::write(path, format!("data of {name}")).expect("write source");
            }
            let last = names[names.len() - 1];
            fs::hard_link(src.join(last), src.join("one/a-link")).expect("link");
            for operand in ["one", "two"] {
                test_support::file_times::set_file_mtime(
                    src.join(operand),
                    FileTime::from_unix_time(1_600_000_000, 0),
                )
                .expect("set operand time");
            }
        };
        for protocol in ["28", "29", "30", "31", "32"] {
            let protocol = format!("--protocol={protocol}");
            for flags in [
                &["-a", &protocol][..],
                &["-aH", &protocol],
                &["-a", "--no-inc-recursive", &protocol],
            ] {
                for operands in [["/one/", "/two/"], ["/two/", "/one/"]] {
                    assert_batches_replay_as_copied(&build, flags, &operands);
                }
            }
        }
    }
}

/// The entry the reader clears as a duplicate still brings its xattr list,
/// and its long value has no record to follow. Each kept entry must get its
/// own values, not those of a neighbour or of the cleared name
/// (flist.c:2122-2143, receiver.c:964-972).
#[cfg(feature = "xattr")]
#[test]
fn batch_of_operands_with_a_common_name_replays_each_files_xattrs() {
    let build = |src: &Path| {
        for name in [
            "one/a",
            "one/both",
            "one/c/both",
            "one/z",
            "two/b",
            "two/both",
            "two/c/both",
            "two/y",
        ] {
            let path = src.join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            fs::write(&path, format!("data of {name}")).expect("write source");
            xattr::set(&path, LONG_XATTR, format!("{name:_>40}").as_bytes())
                .expect("the temp filesystem must store user xattrs");
            xattr::set(&path, SHORT_XATTR, name.as_bytes()).expect("set the short xattr");
        }
    };
    for protocol in ["--protocol=29", "--protocol=30", "--protocol=32"] {
        for flags in [
            &["-aX", protocol][..],
            &["-aX", "--checksum", protocol],
            &["-aX", "--no-inc-recursive", protocol],
        ] {
            for operands in [["/one/", "/two/"], ["/two/", "/one/"]] {
                let Some(harness) = ParityHarness::new(&build, &|_| {}) else {
                    return;
                };
                let [upstream, oc] = assert_harness_batches_replay(&harness, flags, &operands);
                assert_eq!(oc.copied, upstream.copied, "{flags:?} {operands:?}");
                for name in ["a", "b", "both", "c/both", "y", "z"] {
                    assert!(
                        oc.copied[name].contains(LONG_XATTR),
                        "{flags:?} {operands:?}: {name} has its xattrs"
                    );
                }
            }
        }
    }
}
