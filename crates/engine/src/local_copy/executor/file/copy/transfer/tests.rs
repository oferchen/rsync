//! Transfer-layer tests that need `TransferFlags`, which is `pub(super)` and
//! so cannot be named from the crate-level test modules.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Instant;

use tempfile::TempDir;

use ::metadata::MetadataOptions;
use ::test_support::file_times::set_file_mtime;

use super::TransferFlags;
use super::execute::{cut_to_written_length, execute_transfer_once};
use crate::local_copy::{
    CopyContext, DeltaBasis, LocalCopyExecution, LocalCopyOptions, LocalCopyProgress,
    LocalCopyRecord, LocalCopyRecordHandler, TimeChange,
};

/// Length the file list recorded, and the length the copy must NOT stop at.
const RECORDED_LEN: usize = 4096;
/// Bytes appended after the length was recorded.
const APPENDED_LEN: usize = 256 * 1024;

fn plain_flags() -> TransferFlags {
    TransferFlags {
        append_allowed: false,
        append_verify: false,
        whole_file_enabled: true,
        inplace_enabled: false,
        partial_enabled: false,
        use_sparse_writes: false,
        compress_enabled: false,
        size_only_enabled: false,
        ignore_times_enabled: false,
        checksum_enabled: false,
        #[cfg(all(any(unix, windows), feature = "xattr"))]
        preserve_xattrs: false,
        xattrs_changed: false,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        preserve_acls: false,
        redoing: false,
    }
}

fn write_bytes(path: &Path, len: usize) {
    let mut file = File::create(path).expect("create source");
    let block: Vec<u8> = (0..len).map(|i| (i.wrapping_mul(31) % 251) as u8).collect();
    file.write_all(&block).expect("write source");
}

fn append_bytes(path: &Path, len: usize) {
    let mut file = OpenOptions::new().append(true).open(path).expect("reopen");
    let block: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
    file.write_all(&block).expect("append");
}

/// A copy must move exactly the length it was sized from, even when the file
/// on disk is longer.
///
/// The per-iteration loop guard (`total_bytes >= expected_remaining`) only
/// stops the loop *between* chunks, so the final read has to be clamped too -
/// otherwise a source that grew after it was sized contributes up to a whole
/// buffer beyond the bound and the destination outruns what the transfer
/// accounted for.
///
/// upstream: sender.c sizes `map_file` / `match_sums` from the `do_fstat`
/// length and walks exactly that many bytes, so data appended after the stat is
/// never sent. This drives the copy loop directly with a `total_size` smaller
/// than the file, which is the same disagreement without a race.
///
/// The dense loop and `copy_file_contents_sparse` each own a separate copy of
/// this loop, so each is asserted by its own `#[test]`. A single test looping
/// over both would stop at the first panic and report nothing about the
/// second - which silently halves the mutation kill set.
fn assert_copy_stops_at_the_declared_length(sparse: bool) {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");

    write_bytes(&source, RECORDED_LEN + APPENDED_LEN);

    let mut reader = File::open(&source).expect("open source");
    let mut writer = File::create(&destination).expect("create destination");
    // Larger than the bound, so an unclamped read overshoots it.
    let mut buffer = vec![0u8; 128 * 1024];

    // A limiter keeps the dense case off the `copy_file_range` fast path (which
    // takes `expected_remaining` as an explicit length and is already bounded);
    // the sparse case skips that path by construction.
    const NO_PACING: u64 = 1 << 30;
    let options =
        LocalCopyOptions::default().bandwidth_limit(Some(NonZeroU64::new(NO_PACING).unwrap()));
    let mut context = CopyContext::new(
        LocalCopyExecution::Apply,
        options,
        None,
        temp.path().to_path_buf(),
    );

    context
        .copy_file_contents(
            &mut reader,
            &mut writer,
            &mut buffer,
            sparse,
            false,
            true,
            &source,
            &destination,
            Path::new("src.bin"),
            None,
            RECORDED_LEN as u64,
            0,
            0,
            Instant::now(),
            DeltaBasis::Separate,
            || false,
        )
        .expect("copy");
    drop(writer);

    assert_eq!(
        fs::metadata(&destination).expect("stat destination").len(),
        RECORDED_LEN as u64,
        "sparse={sparse}: copy overshot the length it was sized from"
    );
}

#[test]
fn dense_copy_moves_exactly_the_length_it_was_sized_from() {
    assert_copy_stops_at_the_declared_length(false);
}

#[test]
fn sparse_copy_moves_exactly_the_length_it_was_sized_from() {
    assert_copy_stops_at_the_declared_length(true);
}

/// The copy must be bounded by the size of the file it actually opened, not by
/// the length the file-list scan recorded.
///
/// upstream: sender.c re-stats the OPENED handle (`do_fstat`) and sizes
/// `map_file` / `match_sums` from `st.st_size`. The recorded length drives the
/// skip / delta / sparse decisions and is never a ceiling on the bytes moved,
/// so a file appended to after it was scanned is still sent whole.
///
/// This drives the executor directly with a deliberately stale `metadata`
/// rather than racing a real transfer: the production defect is exactly "the
/// recorded length disagrees with the opened file", and passing a stale
/// `Metadata` reproduces that with no threads and no timing window. A
/// growth-during-transfer scenario at the CLI layer cannot pin this - its
/// window has two edges and neither is guaranteed across platforms.
#[test]
fn copy_is_bounded_by_the_opened_file_not_the_recorded_length() {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");

    write_bytes(&source, RECORDED_LEN);
    let recorded = fs::metadata(&source).expect("stat source");
    append_bytes(&source, APPENDED_LEN);

    // Non-vacuity: the fixture is only meaningful while the recorded length
    // still disagrees with the file on disk. If this ever reads the grown
    // size, the test below would pass without exercising anything.
    assert_eq!(
        recorded.len(),
        RECORDED_LEN as u64,
        "fixture is not stale: the recorded length already reflects the append"
    );
    let grown = fs::metadata(&source).expect("re-stat source").len();
    assert_eq!(grown, (RECORDED_LEN + APPENDED_LEN) as u64);

    // Select the buffered copy, which is the path that carries the bound. The
    // whole-file reflink tiers (macOS `clonefile`, Linux `FICLONE`) and the
    // `copy_file_range` fast path each clone or splice the entire file and so
    // cannot express this defect; all three are vetoed by the presence of a
    // bandwidth limiter (`clonefile::eligible` checks
    // `!context.has_bandwidth_limiter()`, and the `copy_file_range` arm checks
    // `self.limiter.is_none()`). The limit is set far above the fixture size so
    // it selects the path without pacing it - without this the test runs the
    // reflink tier, copies the file wholesale, and passes no matter what the
    // bound says.
    const NO_PACING: u64 = 1 << 30;
    let options =
        LocalCopyOptions::default().bandwidth_limit(Some(NonZeroU64::new(NO_PACING).unwrap()));

    let mode = LocalCopyExecution::Apply;
    let mut context = CopyContext::new(mode, options, None, temp.path().to_path_buf());

    execute_transfer_once(
        &mut context,
        &source,
        &destination,
        &recorded,
        MetadataOptions::default(),
        Path::new("src.bin"),
        None,
        false,
        recorded.file_type(),
        None,
        plain_flags(),
        mode,
        None,
        None,
        None,
    )
    .expect("transfer");

    assert_eq!(
        fs::metadata(&destination).expect("stat destination").len(),
        grown,
        "destination was bounded by the recorded length instead of the opened file's size"
    );
}

/// Length the file list recorded for a source that then shrank.
const SHRUNK_LEN: usize = 1024;

/// A source that ends before the length the transfer was sized from must be
/// diagnosed, not silently reported as a complete copy.
///
/// upstream: `map_ptr()` (fileio.c:525-537) records `ENODATA` when a read
/// returns 0 before the mapped window is filled, `unmap_file()` (fileio.c:551)
/// returns that status, and the sender turns it into
/// `io_error |= IOERR_GENERAL` plus one `read errors mapping %s` line
/// (sender.c:886-894) - which main.c reports as `RERR_PARTIAL` (23). Without
/// this the destination is silently short and the run exits 0, so data loss is
/// indistinguishable from success.
///
/// Driving the loop with a `total_size` larger than the file reproduces
/// "the source shrank after it was sized" without racing a real truncation.
/// Each copy path owns its own loop, so each gets its own `#[test]`: a single
/// test looping over them would stop at the first panic and report nothing
/// about the rest, silently halving the mutation kill set.
fn assert_short_source_is_recorded(sparse: bool, paced: bool) {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");

    write_bytes(&source, SHRUNK_LEN);

    let mut reader = File::open(&source).expect("open source");
    let mut writer = File::create(&destination).expect("create destination");
    let mut buffer = vec![0u8; 128 * 1024];

    // A limiter keeps the dense case off the `copy_file_range` fast path, so
    // the two are exercised separately rather than one masking the other.
    const NO_PACING: u64 = 1 << 30;
    let options = if paced {
        LocalCopyOptions::default().bandwidth_limit(Some(NonZeroU64::new(NO_PACING).unwrap()))
    } else {
        LocalCopyOptions::default()
    };
    let mut context = CopyContext::new(
        LocalCopyExecution::Apply,
        options,
        None,
        temp.path().to_path_buf(),
    );

    context
        .copy_file_contents(
            &mut reader,
            &mut writer,
            &mut buffer,
            sparse,
            false,
            true,
            &source,
            &destination,
            Path::new("src.bin"),
            None,
            // Declared longer than the file: the source shrank after sizing.
            (SHRUNK_LEN + APPENDED_LEN) as u64,
            0,
            0,
            Instant::now(),
            DeltaBasis::Separate,
            || false,
        )
        .expect("a short source must not abort the copy");
    drop(writer);

    assert!(
        context.source_read_error_occurred(),
        "sparse={sparse} paced={paced}: a source that ended early was not recorded, \
         so the run would exit 0 on a short destination"
    );
}

#[test]
fn dense_copy_records_a_source_that_ended_early() {
    assert_short_source_is_recorded(false, true);
}

#[test]
fn sparse_copy_records_a_source_that_ended_early() {
    assert_short_source_is_recorded(true, false);
}

#[test]
fn copy_file_range_records_a_source_that_ended_early() {
    assert_short_source_is_recorded(false, false);
}

/// Non-vacuity companion: the same fixture with an honest length must leave
/// the flag clear. Without this, a predicate that fired unconditionally would
/// satisfy every assertion above.
#[test]
fn a_complete_source_records_no_read_error() {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");

    write_bytes(&source, SHRUNK_LEN);

    let mut reader = File::open(&source).expect("open source");
    let mut writer = File::create(&destination).expect("create destination");
    let mut buffer = vec![0u8; 128 * 1024];

    let mut context = CopyContext::new(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default(),
        None,
        temp.path().to_path_buf(),
    );

    context
        .copy_file_contents(
            &mut reader,
            &mut writer,
            &mut buffer,
            false,
            false,
            true,
            &source,
            &destination,
            Path::new("src.bin"),
            None,
            SHRUNK_LEN as u64,
            0,
            0,
            Instant::now(),
            DeltaBasis::Separate,
            || false,
        )
        .expect("copy");
    drop(writer);

    assert!(
        !context.source_read_error_occurred(),
        "a source that matched its recorded length was reported as short"
    );
}

/// Buffer the mover-selection fixture drives the copy with.
const MOVER_BUFFER_LEN: usize = 64 * 1024;

/// Source length for that fixture: several buffers, so a chunked userspace
/// read loop reports one progress update per chunk while a single handoff to
/// the kernel reports exactly one for the whole file.
const MOVER_SOURCE_LEN: usize = 3 * MOVER_BUFFER_LEN;

/// Counts the in-flight progress updates a copy produces, which is how this
/// module tells the two movers apart from outside the executor.
#[derive(Default)]
struct ProgressCounter {
    updates: usize,
    transferred: u64,
}

impl LocalCopyRecordHandler for ProgressCounter {
    fn handle(&mut self, _record: LocalCopyRecord) {}

    fn handle_progress(&mut self, progress: LocalCopyProgress<'_>) {
        self.updates += 1;
        self.transferred = progress.bytes_transferred();
    }
}

/// Runs one whole-file copy and reports how many progress updates it produced
/// and how many bytes the last update accounted for.
fn mover_progress_updates(whole_file_enabled: bool) -> (usize, u64) {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");

    write_bytes(&source, MOVER_SOURCE_LEN);

    let mut reader = File::open(&source).expect("open source");
    let mut writer = File::create(&destination).expect("create destination");
    let mut buffer = vec![0u8; MOVER_BUFFER_LEN];

    let mut counter = ProgressCounter::default();
    {
        let mut context = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default(),
            Some(&mut counter),
            temp.path().to_path_buf(),
        );

        context
            .copy_file_contents(
                &mut reader,
                &mut writer,
                &mut buffer,
                false,
                false,
                whole_file_enabled,
                &source,
                &destination,
                Path::new("src.bin"),
                None,
                MOVER_SOURCE_LEN as u64,
                0,
                0,
                Instant::now(),
                DeltaBasis::Separate,
                || false,
            )
            .expect("copy");
    }
    drop(writer);

    assert_eq!(
        fs::metadata(&destination).expect("stat destination").len(),
        MOVER_SOURCE_LEN as u64,
        "whole_file_enabled={whole_file_enabled}: the destination is incomplete, so the \
         update count describes a copy that did not happen"
    );

    (counter.updates, counter.transferred)
}

/// `--no-whole-file` must reach the userspace read loop, not a kernel handoff.
///
/// The kernel content tier (io_uring, then `copy_file_range`) moves the file
/// without the process ever reading it. That is the same "send the whole file
/// as-is" that `--whole-file` names, and the executor's three other tiers -
/// `clonefile::eligible`, `ficlone::eligible`, `wincopy::eligible` - already
/// decline it when the operator asked for the delta algorithm. This tier did
/// not, so a reflink of a file was refused while an identical io_uring handoff
/// of the same file was not, and nothing that observes the source being read
/// could see the transfer at all.
///
/// upstream keeps the default local copy on the fast tier: `main.c:688-691`
/// forces `whole_file = 1` for a local transfer that did not ask otherwise
/// (`if (whole_file < 0 && !write_batch) whole_file = 1;`), so only an explicit
/// `--no-whole-file`, `--append` or `--write-batch` gets here.
///
/// Both legs are asserted together because either alone is satisfiable by a
/// blanket answer: pinning only the `false` leg passes for a build that always
/// reads in userspace, and pinning only the `true` leg passes for a build that
/// always hands off.
#[test]
fn no_whole_file_reads_the_source_in_userspace() {
    let (chunked_updates, chunked_bytes) = mover_progress_updates(false);
    let (handoff_updates, handoff_bytes) = mover_progress_updates(true);

    assert!(
        chunked_updates > 1,
        "--no-whole-file produced {chunked_updates} progress update(s) for a \
         {MOVER_SOURCE_LEN}-byte source read through a {MOVER_BUFFER_LEN}-byte buffer: \
         the copy was handed to the kernel instead of being read in userspace"
    );
    assert_eq!(
        handoff_updates, 1,
        "the default whole-file copy produced {handoff_updates} progress updates, so it \
         no longer takes the kernel content tier and this test can no longer tell the \
         two movers apart"
    );
    assert_eq!(
        chunked_bytes, MOVER_SOURCE_LEN as u64,
        "the --no-whole-file copy accounted for {chunked_bytes} of {MOVER_SOURCE_LEN} bytes"
    );
    assert_eq!(
        handoff_bytes, MOVER_SOURCE_LEN as u64,
        "the whole-file copy accounted for {handoff_bytes} of {MOVER_SOURCE_LEN} bytes"
    );
}

/// Non-vacuity companion for the cell above: a `--no-whole-file` copy of a
/// source that matches its recorded length must still reproduce it byte for
/// byte and must leave the short-read flag clear. Without this, routing every
/// copy through a loop that reported an error unconditionally would satisfy
/// the mover assertion.
#[test]
fn no_whole_file_copy_of_a_complete_source_records_no_read_error() {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");

    write_bytes(&source, MOVER_SOURCE_LEN);

    let mut reader = File::open(&source).expect("open source");
    let mut writer = File::create(&destination).expect("create destination");
    let mut buffer = vec![0u8; MOVER_BUFFER_LEN];

    let mut context = CopyContext::new(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default(),
        None,
        temp.path().to_path_buf(),
    );

    context
        .copy_file_contents(
            &mut reader,
            &mut writer,
            &mut buffer,
            false,
            false,
            false,
            &source,
            &destination,
            Path::new("src.bin"),
            None,
            MOVER_SOURCE_LEN as u64,
            0,
            0,
            Instant::now(),
            DeltaBasis::Separate,
            || false,
        )
        .expect("copy");
    drop(writer);

    assert!(
        !context.source_read_error_occurred(),
        "a --no-whole-file copy of a source that matched its recorded length was \
         reported as short"
    );
    assert_eq!(
        fs::read(&destination).expect("read destination"),
        fs::read(&source).expect("read source"),
        "the --no-whole-file copy did not reproduce the source"
    );
}

/// Length of the basis a `--no-whole-file` copy matches against, and the length
/// the file list recorded for the source that then shrank.
const DELTA_BASIS_LEN: usize = 64 * 1024;

/// Bytes the shrunken source still holds by the time the copy reads it.
const DELTA_SHRUNK_LEN: usize = 4096;

/// Bytes the source grew by after it was sized - larger than the read buffer,
/// so an unclamped loop overshoots by more than one chunk.
const DELTA_APPENDED_LEN: usize = 256 * 1024;

/// Offset at which the source stops reproducing the basis. Bytes before it
/// match the basis block for block, bytes after it can only be emitted as
/// literals, so one delta copy of this source drives both branches of the loop,
/// and a destination that merely reproduced the basis fails the content
/// assertion instead of passing by coincidence.
const DELTA_DIVERGE_AT: usize = DELTA_BASIS_LEN / 2;

/// Writes a source that reproduces the basis up to `DELTA_DIVERGE_AT` and
/// diverges from it after that.
fn write_partly_divergent_bytes(path: &Path, len: usize) {
    let mut file = File::create(path).expect("create source");
    let block: Vec<u8> = (0..len)
        .map(|i| {
            if i < DELTA_DIVERGE_AT {
                (i.wrapping_mul(31) % 251) as u8
            } else {
                (i.wrapping_mul(17) % 241) as u8
            }
        })
        .collect();
    file.write_all(&block).expect("write source");
}

/// What one delta copy produced: whether the run recorded a short source, what
/// the writer ended up holding, and what the source actually contained.
struct DeltaCopyOutcome {
    recorded_short_read: bool,
    written: Vec<u8>,
    source: Vec<u8>,
}

/// Drives one delta copy - the mover a `--no-whole-file` transfer reaches
/// whenever the destination already exists - against a basis of
/// `DELTA_BASIS_LEN` bytes.
///
/// The source is written at `source_len` while the copy is told it was sized
/// from `declared_len`. That is "the source shrank after the file list recorded
/// it" without racing a real truncation, the same technique the three sibling
/// movers are pinned with.
fn delta_copy_outcome(source_len: usize, declared_len: u64) -> DeltaCopyOutcome {
    delta_copy_outcome_with(source_len, declared_len, write_bytes)
}

/// `delta_copy_outcome` with control over how the source is laid out, so a cell
/// that asserts on destination CONTENT can seed a source the basis does not
/// already supply.
///
/// A `declared_len` above `source_len` is "the source shrank after it was
/// sized"; one below it is "the source grew". Neither races a real change to
/// the file.
fn delta_copy_outcome_with(
    source_len: usize,
    declared_len: u64,
    write_source: fn(&Path, usize),
) -> DeltaCopyOutcome {
    let temp = TempDir::new().expect("tempdir");
    let source = temp.path().join("src.bin");
    let basis = temp.path().join("dst.bin");
    let staging = temp.path().join(".dst.bin.tmp");

    // A non-empty destination is the only input that routes a copy through the
    // delta mover: `build_delta_signature` returns `None` for an empty one and
    // the executor then falls back to a straight copy.
    write_bytes(&basis, DELTA_BASIS_LEN);
    write_source(&source, source_len);

    let basis_metadata = fs::metadata(&basis).expect("stat basis");
    let index = super::super::super::comparison::build_delta_signature(
        &basis,
        &fast_io::EntryMetadata::from(basis_metadata),
        None,
        crate::signature::SignatureAlgorithm::Xxh3_128 { seed: 0 },
        super::super::super::comparison::block_sum_length(false),
    )
    .expect("build the basis signature")
    .expect("a non-empty basis always yields an index");

    let mut reader = File::open(&source).expect("open source");
    let mut writer = File::create(&staging).expect("create staging file");
    let mut buffer = vec![0u8; 128 * 1024];

    let mut context = CopyContext::new(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default(),
        None,
        temp.path().to_path_buf(),
    );

    context
        .copy_file_contents(
            &mut reader,
            &mut writer,
            &mut buffer,
            false,
            false,
            false,
            &source,
            &basis,
            Path::new("src.bin"),
            Some(&index),
            declared_len,
            0,
            0,
            Instant::now(),
            DeltaBasis::Separate,
            || false,
        )
        .expect("a short source must not abort the copy");
    drop(writer);

    DeltaCopyOutcome {
        recorded_short_read: context.source_read_error_occurred(),
        written: fs::read(&staging).expect("read staging file"),
        source: fs::read(&source).expect("read source"),
    }
}

/// A source that ends before the length it was sized from must be diagnosed on
/// the delta mover too, not reported as a complete copy.
///
/// This is the fourth content path and the last one that skipped the call. The
/// kernel tier, the dense loop and the sparse loop each record a short source;
/// the delta loop stopped at whatever EOF the source presented, wrote a short
/// destination, printed nothing and let the run exit 0 - data loss reported as
/// success. It is reached by exactly the transfer the other three are not: a
/// `--no-whole-file` copy over a destination that already exists, which is why
/// upstream's `source-change-size-continues` cell - which copies into an empty
/// destination - never saw it.
///
/// upstream has one mover. `map_ptr()` records `ENODATA` when a read returns 0
/// before the mapped window is filled (fileio.c:525-531), `unmap_file()` hands
/// that status back (fileio.c:551), and the sender logs one
/// `read errors mapping %s` at `FERROR_XFER` with `io_error |= IOERR_GENERAL`
/// before moving to the next entry (sender.c:886-894), which main.c reports as
/// `RERR_PARTIAL` (23). Measured against rsync 3.5.0 on that shape - a
/// pre-seeded destination, `-a --no-whole-file`, the source truncated at the
/// first read of its own fd - upstream exits 23 with that line while oc exited
/// 0 and printed nothing.
#[test]
fn delta_copy_records_a_source_that_ended_early() {
    let outcome = delta_copy_outcome(DELTA_SHRUNK_LEN, DELTA_BASIS_LEN as u64);

    assert!(
        outcome.recorded_short_read,
        "a delta copy of a source that ended {} bytes early was not recorded, so the run \
         would exit 0 on a short destination",
        DELTA_BASIS_LEN - DELTA_SHRUNK_LEN
    );
    assert_eq!(
        outcome.written,
        outcome.source,
        "the delta copy wrote {} bytes for a source that held {}",
        outcome.written.len(),
        outcome.source.len()
    );
}

/// Non-vacuity companion: the same delta mover, a source that matches the
/// length it was sized from. The flag must stay clear and the writer must hold
/// the source byte for byte. Without this, a delta loop that reported a short
/// read unconditionally would satisfy the cell above.
#[test]
fn delta_copy_of_a_complete_source_records_no_read_error() {
    let outcome = delta_copy_outcome(DELTA_BASIS_LEN, DELTA_BASIS_LEN as u64);

    assert!(
        !outcome.recorded_short_read,
        "a delta copy of a source that matched its recorded length was reported as short"
    );
    assert_eq!(
        outcome.written, outcome.source,
        "the delta copy did not reproduce a complete {DELTA_BASIS_LEN}-byte source"
    );
}

/// A delta copy must move exactly the length the transfer was sized from, even
/// when the file on disk has grown past it.
///
/// This is the fourth content mover and the only one that read to EOF. The
/// kernel tier takes `total_size - initial_bytes` as an explicit length, and
/// the dense and sparse loops each carry a per-read
/// `chunk_len.min(expected_remaining - total_bytes)` clamp -
/// `dense_copy_moves_exactly_the_length_it_was_sized_from` and its sparse twin
/// pin both. The delta loop read `reader.read(&mut read_buffer)` unbounded and
/// stopped only at EOF, so a source appended to after it was sized had the
/// appended tail copied on this path and dropped on the other three.
///
/// upstream has one mover and sizes it from the OPENED handle:
/// `do_fstat(fd, &st)` (sender.c:790) then
/// `mbuf = map_file(fd, st.st_size, read_size, s->blength)` (sender.c:852), so
/// a tail appended after that fstat is never mapped and never sent. Nothing
/// diagnoses it - `map_ptr()` records a status only when a read returns 0 with
/// the mapped window still unfilled
/// (`map->status = nread ? errno : ENODATA`, fileio.c:525-529), which is the
/// SHRINK case. Measured on rsync 3.5.0 with `-a --no-whole-file` over a
/// pre-seeded destination and a source appended to between the fstat and the
/// read: upstream exits 0, prints nothing, and leaves the destination at the
/// fstat length. So the rule is stop silently, not report.
///
/// A `--no-whole-file` copy over a destination that already exists is the one
/// input that routes here: `build_delta_signature` returns `None` for an empty
/// destination and the executor then falls back to a straight copy, which is
/// why the sibling grow cells above - which copy into a fresh destination -
/// could not see this.
#[test]
fn delta_copy_moves_exactly_the_length_it_was_sized_from() {
    let outcome = delta_copy_outcome_with(
        DELTA_BASIS_LEN + DELTA_APPENDED_LEN,
        DELTA_BASIS_LEN as u64,
        write_partly_divergent_bytes,
    );

    assert_eq!(
        outcome.written.len(),
        DELTA_BASIS_LEN,
        "the delta copy overshot the length it was sized from by {} bytes",
        outcome.written.len().saturating_sub(DELTA_BASIS_LEN),
    );
    assert_eq!(
        outcome.written,
        outcome.source[..DELTA_BASIS_LEN],
        "the delta copy did not reproduce the declared prefix of the source"
    );
    assert!(
        !outcome.recorded_short_read,
        "a source that grew was reported as a short read; upstream sizes the map from the \
         fstat and drops the appended tail silently, exit 0"
    );
}

/// Negative control for the cell above: the same divergent source through the
/// same mover, at exactly the length it was sized from. It differs in one
/// variable - whether any bytes sit past the declared length - so a clamp that
/// fired when it should not, or one that truncated what it was given, shows up
/// here rather than being absorbed.
#[test]
fn delta_copy_of_a_source_at_its_declared_length_moves_all_of_it() {
    let outcome = delta_copy_outcome_with(
        DELTA_BASIS_LEN,
        DELTA_BASIS_LEN as u64,
        write_partly_divergent_bytes,
    );

    assert_eq!(
        outcome.written.len(),
        DELTA_BASIS_LEN,
        "the delta copy of an unchanged source wrote {} bytes for a {DELTA_BASIS_LEN}-byte source",
        outcome.written.len(),
    );
    assert_eq!(
        outcome.written, outcome.source,
        "the delta copy did not reproduce an unchanged source byte for byte"
    );
    assert!(
        !outcome.recorded_short_read,
        "a delta copy of a source that matched its declared length was reported as short"
    );
}

/// Observer that rewrites the source file mid-copy, from inside the copy
/// loop's own progress callback.
///
/// The loop notifies progress between chunk reads, so a rewrite fired from
/// the callback lands exactly where a concurrent writer's truncation would:
/// after some pre-change bytes have already been staged, before the reader
/// reaches the (now missing) rest. This pins the shrink-mid-read race with no
/// threads, no sleeps, and no timing window.
///
/// Each schedule step is `(threshold, replacement)`: when a pass's progress
/// reaches the threshold, the source is atomically replaced (truncate +
/// rewrite) and the schedule advances, so consecutive transfer passes can be
/// made to shrink the source once each. The step count consumed is therefore
/// a direct count of how many passes read far enough to trigger a shrink.
struct ShrinkingSourceObserver {
    source: std::path::PathBuf,
    steps: Vec<(u64, Vec<u8>)>,
    fired: usize,
    records: Vec<LocalCopyRecord>,
}

impl LocalCopyRecordHandler for ShrinkingSourceObserver {
    fn handle(&mut self, record: LocalCopyRecord) {
        self.records.push(record);
    }

    fn handle_progress(&mut self, progress: LocalCopyProgress<'_>) {
        if let Some((threshold, replacement)) = self.steps.get(self.fired)
            && progress.bytes_transferred() >= *threshold
        {
            fs::write(&self.source, replacement).expect("shrink source mid-copy");
            self.fired += 1;
        }
    }
}

/// Deterministic content for the shrink fixtures: `tag` keeps the pre- and
/// post-shrink generations byte-distinguishable at every offset.
fn patterned(len: usize, tag: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(31) % 251) as u8 ^ tag)
        .collect()
}

/// Drives `execute_transfer` (the redo-owning wrapper) over a fresh
/// destination with the given shrink schedule and returns
/// `(result, fired, records, read_error_flag)`.
fn run_shrinking_transfer(
    temp: &TempDir,
    initial: &[u8],
    steps: Vec<(u64, Vec<u8>)>,
) -> (
    Result<(), crate::local_copy::LocalCopyError>,
    usize,
    Vec<LocalCopyRecord>,
    bool,
) {
    let source = temp.path().join("src.bin");
    let destination = temp.path().join("dst.bin");
    fs::write(&source, initial).expect("write source");
    let recorded = fs::metadata(&source).expect("stat source");

    let mut observer = ShrinkingSourceObserver {
        source: source.clone(),
        steps,
        fired: 0,
        records: Vec::new(),
    };

    let mode = LocalCopyExecution::Apply;
    let mut context = CopyContext::new(
        mode,
        LocalCopyOptions::default(),
        Some(&mut observer),
        temp.path().to_path_buf(),
    );

    // `--no-whole-file`, the measured arm: the userspace read loop is the
    // mover, exactly as in the live harness (the kernel `copy_file_range`
    // tier is gated on `whole_file_enabled`).
    let flags = TransferFlags {
        whole_file_enabled: false,
        ..plain_flags()
    };

    let result = super::execute_transfer(
        &mut context,
        &source,
        &destination,
        &recorded,
        MetadataOptions::default(),
        Path::new("src.bin"),
        None,
        false,
        recorded.file_type(),
        None,
        flags,
        mode,
        None,
        None,
        None,
    );

    let read_error = context.source_read_error_occurred();
    drop(context);
    (result, observer.fired, observer.records, read_error)
}

/// Sizes for the shrink-redo fixtures. The copy buffer is 128 KiB
/// (`COPY_BUFFER_SIZE`), so a 4 MiB source crosses the 1 MiB shrink threshold
/// mid-loop with plenty of chunks on either side.
const SHRINK_INITIAL_LEN: usize = 4 * 1024 * 1024;
const SHRINK_TRIGGER: u64 = 1024 * 1024;
const SHRINK_NEW_LEN: usize = 512 * 1024;

/// A source that shrinks mid-read must land a destination consistent with the
/// post-shrink source, not the staged prefix of the pre-shrink content.
///
/// upstream: a source read error corrupts the whole-file checksum
/// (match.c:509-522), the receiver discards the temp file and queues a
/// phase-2 resend (receiver.c:1495,1534-1537 MSG_REDO), and the resend
/// re-opens and re-fstats the shrunken file (sender.c:790-859), landing a
/// consistent copy. Measured on rsync 3.5.0: dest == post-shrink source,
/// exit 23, one `read errors mapping` line. Without the redo the local
/// executor published the staged partial: a consistent prefix plus a stale
/// tail of pre-shrink bytes past the new EOF.
#[test]
fn shrink_mid_read_redo_lands_a_consistent_destination() {
    let temp = TempDir::new().expect("tempdir");
    let initial = patterned(SHRINK_INITIAL_LEN, 0);
    let replacement = patterned(SHRINK_NEW_LEN, 0x5a);

    let (result, fired, records, read_error) =
        run_shrinking_transfer(&temp, &initial, vec![(SHRINK_TRIGGER, replacement.clone())]);

    result.expect("a shrinking source must not abort the transfer");
    assert_eq!(fired, 1, "the shrink schedule fired more than once");

    let dest_bytes = fs::read(temp.path().join("dst.bin")).expect("read destination");
    assert_eq!(
        dest_bytes.len(),
        replacement.len(),
        "destination length disagrees with the post-shrink source: a stale tail of \
         pre-shrink bytes was published instead of being discarded and redone"
    );
    assert_eq!(
        dest_bytes, replacement,
        "destination bytes disagree with the post-shrink source"
    );
    assert!(
        read_error,
        "the short source read must still force RERR_PARTIAL (23) even though the redo landed"
    );
    // Only the redo pass commits, so exactly one record is emitted; the
    // discarded pass records nothing.
    assert_eq!(
        records.len(),
        1,
        "expected exactly one committed record: {records:?}"
    );
}

/// The redo is bounded to ONE retry, like upstream's `redoing` flag: a source
/// that shrinks again during the retry is reported and discarded, never
/// re-queued.
///
/// upstream: the resend arrives with `FLAG_FILE_SENT` set so the receiver
/// runs it with `redoing = 1` (receiver.c:1023-1032); a second verification
/// failure logs `FERROR_XFER` and the `MSG_REDO` request is guarded by
/// `if (!redoing)` (receiver.c:1512,1534-1537), so nothing retries a third
/// time and the unlinked temp file leaves the destination untouched.
///
/// The schedule holds exactly two shrink steps. A third pass would find no
/// step, complete cleanly, and CREATE the destination - so the
/// destination-absence assertion fails if the bound is ever removed, and the
/// step count fails if fewer than two passes ran.
#[test]
fn shrink_redo_is_bounded_to_one_retry() {
    let temp = TempDir::new().expect("tempdir");
    let initial = patterned(SHRINK_INITIAL_LEN, 0);
    let second = patterned(SHRINK_NEW_LEN, 0x5a);
    let third = patterned(64 * 1024, 0xc3);

    let (result, fired, records, read_error) = run_shrinking_transfer(
        &temp,
        &initial,
        vec![(SHRINK_TRIGGER, second), (128 * 1024, third)],
    );

    result.expect("a doubly-shrinking source must not abort the transfer");
    assert_eq!(fired, 2, "expected exactly two passes to read the source");
    assert!(
        !temp.path().join("dst.bin").exists(),
        "the second failed pass must discard its staged result, not publish it \
         (and a third pass must never run)"
    );
    assert!(read_error, "the short reads must force RERR_PARTIAL (23)");
    assert!(
        records.is_empty(),
        "no pass committed, so no record may be emitted: {records:?}"
    );
}

/// Non-vacuity companion: the identical fixture with a schedule that never
/// fires must run a single clean pass - no redo, no read-error flag, one
/// committed record, destination byte-identical to the source. The grow arm's
/// companion is `copy_is_bounded_by_the_opened_file_not_the_recorded_length`
/// above: growth never trips the short-read counter, so it never redoes.
#[test]
fn a_stable_source_copies_in_one_pass_with_no_redo() {
    let temp = TempDir::new().expect("tempdir");
    let initial = patterned(SHRINK_INITIAL_LEN, 0);

    let (result, fired, records, read_error) = run_shrinking_transfer(&temp, &initial, Vec::new());

    result.expect("clean transfer");
    assert_eq!(fired, 0);
    assert!(!read_error, "a stable source recorded a read error");
    let dest_bytes = fs::read(temp.path().join("dst.bin")).expect("read destination");
    assert_eq!(dest_bytes, initial, "clean copy is not byte-identical");
    assert_eq!(
        records.len(),
        1,
        "clean copy must commit exactly one record"
    );
}

/// Modification time of every [`RedoFixture`] source.
const REDO_SOURCE_MTIME: filetime::FileTime = filetime::FileTime::from_unix_time(1_000_000_000, 0);

/// An existing destination and a source whose first pass fails its check.
struct RedoFixture {
    /// The source as the file list recorded it.
    initial: Vec<u8>,
    /// The destination's old data.
    old: Vec<u8>,
    /// See [`ShrinkingSourceObserver`].
    steps: Vec<(u64, Vec<u8>)>,
}

/// What a [`RedoFixture`] transfer reported.
struct RedoRun {
    fired: usize,
    records: Vec<LocalCopyRecord>,
}

impl RedoFixture {
    /// Transfers `src.bin` onto the existing `dst.bin` with `options`.
    fn run(self, temp: &TempDir, options: LocalCopyOptions) -> RedoRun {
        let source = temp.path().join("src.bin");
        let destination = temp.path().join("dst.bin");
        fs::write(&source, &self.initial).expect("write source");
        fs::write(&destination, &self.old).expect("write old destination");
        set_file_mtime(&source, REDO_SOURCE_MTIME).expect("set source mtime");
        let recorded = fs::metadata(&source).expect("stat source");
        let existing =
            fast_io::EntryMetadata::from(fs::metadata(&destination).expect("stat destination"));
        let flags = TransferFlags {
            append_allowed: options.append_enabled(),
            append_verify: options.append_verify_enabled(),
            inplace_enabled: options.inplace_enabled(),
            partial_enabled: options.partial_enabled(),
            use_sparse_writes: options.sparse_enabled(),
            // The userspace read loop reports progress between its reads.
            whole_file_enabled: false,
            ..plain_flags()
        };

        let mut observer = ShrinkingSourceObserver {
            source: source.clone(),
            steps: self.steps,
            fired: 0,
            records: Vec::new(),
        };
        let mode = LocalCopyExecution::Apply;
        let mut context = CopyContext::new(
            mode,
            options,
            Some(&mut observer),
            temp.path().to_path_buf(),
        );
        super::execute_transfer(
            &mut context,
            &source,
            &destination,
            &recorded,
            MetadataOptions::new()
                .preserve_permissions(false)
                .preserve_times(true),
            Path::new("src.bin"),
            Some(&existing),
            true,
            recorded.file_type(),
            Some(Path::new("src.bin")),
            flags,
            mode,
            None,
            None,
            None,
        )
        .expect("a failed check must not end the transfer");
        drop(context);
        RedoRun {
            fired: observer.fired,
            records: observer.records,
        }
    }
}

/// Only the pass that passed its check sets the file's times, so the row of
/// the second pass still reports the time as changed.
///
/// upstream: rsync.c:941-942 finish_transfer() skips the times without
/// `ok_to_set_time`. rsync 3.5.2 prints `>f.st......`, then `>f..t......`.
#[test]
fn a_failed_check_sets_no_time_on_the_retained_update() {
    let temp = TempDir::new().expect("tempdir");
    let initial = patterned(8192, 0);
    let run = RedoFixture {
        initial: initial.clone(),
        old: patterned(4096, 0x5a),
        steps: Vec::new(),
    }
    .run(&temp, LocalCopyOptions::default().append_verify(true));

    let time_changes: Vec<_> = run
        .records
        .iter()
        .map(|record| record.change_set().time_change())
        .collect();
    assert_eq!(
        time_changes,
        [Some(TimeChange::Modified), Some(TimeChange::Modified)],
        "one row per pass, each with the time still to be set"
    );
    let destination = temp.path().join("dst.bin");
    assert_eq!(fs::read(&destination).expect("read destination"), initial);
    let landed = fs::metadata(&destination).expect("stat destination");
    assert_eq!(
        filetime::FileTime::from_last_modification_time(&landed),
        REDO_SOURCE_MTIME,
        "the pass that passed sets the time"
    );
}

/// When the second pass fails too, the source stays.
///
/// upstream: receiver.c:1504-1510 sends the success message only for
/// `recv_ok == 1`.
#[test]
fn two_failed_checks_keep_the_source() {
    let temp = TempDir::new().expect("tempdir");
    let initial = patterned(SHRINK_INITIAL_LEN, 0);
    let run = RedoFixture {
        // The first pass appends one short tail, which is one progress report:
        // it consumes the first step, and the second pass the other.
        old: patterned(SHRINK_INITIAL_LEN - 4096, 0x5a),
        steps: vec![
            (0, initial.clone()),
            (SHRINK_TRIGGER, patterned(SHRINK_NEW_LEN, 0xc3)),
        ],
        initial,
    }
    .run(
        &temp,
        LocalCopyOptions::default()
            .append_verify(true)
            .remove_source_files(true),
    );

    assert_eq!(run.fired, 2, "both passes must read the source");
    assert!(
        temp.path().join("src.bin").exists(),
        "no pass passed its check, so the source must stay"
    );
}

/// The second pass must not replace the backup of the old data with the failed
/// first pass, and a mode that keeps the old file in place still has its backup.
///
/// upstream: generator.c:3149 and receiver.c:1025-1026 negate `make_backups` for
/// the redo. rsync 3.5.2 leaves the old data in `f~` in each of these modes.
#[test]
fn the_second_pass_keeps_the_backup_of_the_old_data() {
    let old = patterned(2 * 1024 * 1024, 0x5a);
    let new = patterned(3 * 1024 * 1024, 0xc3);
    let backup = LocalCopyOptions::default().backup(true);
    let modes = [
        ("plain", backup.clone()),
        ("inplace", backup.clone().inplace(true)),
        ("partial", backup.clone().partial(true)),
        ("partial-dir", backup.with_partial_directory(Some(".pd"))),
    ];
    for (mode, options) in modes {
        let temp = TempDir::new().expect("tempdir");
        let run = RedoFixture {
            initial: patterned(SHRINK_INITIAL_LEN, 0),
            old: old.clone(),
            steps: vec![(SHRINK_TRIGGER, new.clone())],
        }
        .run(&temp, options);

        assert_eq!(run.fired, 1, "{mode}: the source must shrink once");
        assert!(
            fs::read(temp.path().join("dst.bin")).expect("read destination") == new,
            "{mode}: the second pass must rebuild the file"
        );
        assert!(
            fs::read(temp.path().join("dst.bin~")).expect("read backup") == old,
            "{mode}: the backup must hold the old data"
        );
    }
}

/// The second pass reads the destination the first pass left, which is shorter
/// than the old one when the source shrank below that length.
///
/// upstream: generator.c:3163 - the redo stats the destination again.
#[test]
fn the_second_pass_accepts_a_shortened_destination() {
    let new = patterned(SHRINK_NEW_LEN, 0xc3);
    let options = LocalCopyOptions::default();
    let modes = [
        ("inplace", options.clone().inplace(true)),
        ("partial", options.clone().partial(true)),
        ("inplace backup", options.clone().inplace(true).backup(true)),
        ("partial backup", options.partial(true).backup(true)),
    ];
    for (mode, options) in modes {
        let temp = TempDir::new().expect("tempdir");
        let run = RedoFixture {
            initial: patterned(SHRINK_INITIAL_LEN, 0),
            old: patterned(3 * 1024 * 1024, 0x5a),
            steps: vec![(SHRINK_TRIGGER, new.clone())],
        }
        .run(&temp, options);

        assert_eq!(run.fired, 1, "{mode}: the source must shrink once");
        assert!(
            fs::read(temp.path().join("dst.bin")).expect("read destination") == new,
            "{mode}: the second pass must rebuild the file"
        );
    }
}

/// With `--inplace --sparse` the second pass must punch every zero run inside
/// the file the first pass left. When that file is longer than the old one, the
/// old length would let it seek over the first pass's data instead.
///
/// upstream: generator.c:3163 stats the destination again for the redo, and
/// receiver.c:527-533 takes `preallocated_len` from the open file.
#[test]
fn the_second_pass_leaves_no_first_pass_data_in_zero_runs() {
    let temp = TempDir::new().expect("tempdir");
    let new = vec![0; 2 * 1024 * 1024];
    let run = RedoFixture {
        initial: patterned(SHRINK_INITIAL_LEN, 0),
        old: patterned(4096, 0x5a),
        steps: vec![(SHRINK_TRIGGER, new.clone())],
    }
    .run(
        &temp,
        LocalCopyOptions::default().inplace(true).sparse(true),
    );

    assert_eq!(run.fired, 1, "the source must shrink once");
    let landed = fs::read(temp.path().join("dst.bin")).expect("read destination");
    assert_eq!(landed.len(), new.len());
    assert_eq!(
        landed.iter().position(|byte| *byte != 0),
        None,
        "first byte left from the first pass"
    );
}

/// `--append-verify` writes its tail into the destination, so the failed first
/// pass holds the old data with the new tail.
#[test]
fn append_verify_keeps_the_backup_of_the_old_data() {
    let temp = TempDir::new().expect("tempdir");
    let initial = patterned(8192, 0);
    let old = patterned(4096, 0x5a);
    let run = RedoFixture {
        initial: initial.clone(),
        old: old.clone(),
        steps: Vec::new(),
    }
    .run(
        &temp,
        // The client configuration turns --inplace on for every append mode
        // (options.c:3031-3037).
        LocalCopyOptions::default()
            .backup(true)
            .inplace(true)
            .append_verify(true),
    );

    assert_eq!(run.records.len(), 2, "one append pass plus one redo pass");
    assert_eq!(
        fs::read(temp.path().join("dst.bin")).expect("read destination"),
        initial
    );
    assert_eq!(
        fs::read(temp.path().join("dst.bin~")).expect("read backup"),
        old
    );
}

/// The `--append` head must describe exactly the destination's kept prefix:
/// a batch replay derives `flength = count * blength - (blength - remainder)`
/// from it (sender.c:367-371) and writes the recorded tail there, so any
/// geometry that does not round-trip puts the tail at the wrong offset.
#[test]
fn append_sum_head_round_trips_the_kept_prefix_length() {
    use super::super::super::comparison::append_sum_head;
    use ::signature::SHORT_SUM_LENGTH;
    use std::num::NonZeroU8;

    let short = NonZeroU8::new(SHORT_SUM_LENGTH).expect("short sum length is non-zero");
    let md4 = crate::signature::SignatureAlgorithm::Md4;
    // The 100,000-byte prefix 3.5.2 records as 143 x 700 with a 600-byte tail
    // block (generator.c:794-831 sum_sizes_sqroot(), BLOCK_SIZE below 490,000).
    let head = append_sum_head(100_000, None, md4, short).expect("head for 100,000 bytes");
    assert_eq!(
        (
            head.count(),
            head.blength(),
            head.s2length(),
            head.remainder()
        ),
        (143, 700, 2, 600)
    );
    for length in [
        1,
        699,
        700,
        701,
        489_999,
        490_000,
        490_001,
        1 << 32,
        5_000_000_123,
    ] {
        let head = append_sum_head(length, None, md4, short).expect("head");
        assert_eq!(
            head.flength(),
            length,
            "head {head:?} for a {length}-byte prefix"
        );
    }
}

/// A refused final cut marks the run as incomplete and does not stop it.
/// A descriptor that is not open for writing makes the system refuse it.
// upstream: receiver.c:700-704 `rsyserr(FERROR_XFER, ...)`, then the file goes on.
#[test]
fn a_refused_final_cut_is_reported_and_the_run_goes_on() {
    let temp = TempDir::new().expect("tempdir");
    let path = temp.path().join("f");
    fs::write(&path, b"0123456789").expect("write");
    let mut context = CopyContext::new(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default(),
        None,
        temp.path().to_path_buf(),
    );

    let writable = OpenOptions::new().write(true).open(&path).expect("open");
    assert!(cut_to_written_length(&mut context, &writable, &path, 4));
    assert_eq!(fs::read(&path).expect("read"), b"0123");
    assert!(
        !context.create_error_occurred(),
        "a cut that worked is no error"
    );

    let read_only = File::open(&path).expect("open");
    assert!(!cut_to_written_length(&mut context, &read_only, &path, 2));
    assert_eq!(fs::read(&path).expect("read"), b"0123");
    assert!(
        context.create_error_occurred(),
        "the refusal must give exit 23"
    );
}
