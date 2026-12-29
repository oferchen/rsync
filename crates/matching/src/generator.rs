//! Delta token generation pipeline.
//!
//! # DEBUG_DELTASUM Tracing Levels
//!
//! This module implements rsync-compatible DEBUG_DELTASUM tracing at 4 levels:
//!
//! - **Level 1**: Basic delta operations summary (match_report equivalent)
//! - **Level 2**: Workflow milestones (hash search start/end, statistics)
//! - **Level 3**: Detailed checksum information (potential matches, search params)
//! - **Level 4**: Per-iteration offset tracking (very verbose)

use std::borrow::Cow;
use std::io::{self, Cursor, Read};

use checksums::{RollingChecksum, RollingDigest};
use rayon::prelude::*;

#[cfg(feature = "tracing")]
use tracing::instrument;

use crate::index::{DeltaSignatureIndex, InplaceAlignment, UpstreamHashTable};
use crate::ring_buffer::RingBuffer;
use crate::scan_buffers::ScanBuffers;
use crate::script::{DeltaScript, DeltaToken};
use crate::trace_deltasum;

/// Default buffer size used by [`DeltaGenerator::generate`].
const DEFAULT_BUFFER_LEN: usize = 128 * 1024;

/// Literal flush threshold matching upstream rsync's `CHUNK_SIZE` (32 KiB).
///
/// The sequential scan flushes its literal backlog where upstream's early flush
/// does ([`flush_literal_backlog`]); the consecutive-match scan flushes whole
/// chunks ([`flush_whole_chunks`]). Both bound memory.
///
/// upstream: rsync.h:161, match.c:427 `hash_search()`
const CHUNK_SIZE: usize = 32 * 1024;

/// Minimum bytes per parallel stripe in [`DeltaGenerator::generate_chunked_counted`].
///
/// Stripes below this size are not worth a rayon task: the per-stripe task
/// overhead and the `block_len` scan overlap would outweigh the scan
/// parallelism. The effective floor is the larger of this and 64 basis blocks.
/// See `docs/design/intra-file-parallelism.md`.
const MIN_PARALLEL_CHUNK_BYTES: usize = 1024 * 1024;

/// Per-scan counters backing the `--debug=deltasum` per-file line and the
/// sender's run totals.
///
/// upstream: match.c:452-456 zeroes `false_alarms`/`hash_hits`/`matches` at the
/// top of `match_sums()`; match.c:533-535 folds them into the run totals that
/// `match_report()` prints. `hash_hits`/`false_alarms` are replayed from
/// upstream's own hash table (see [`UpstreamHashTable`]) while they are
/// reported, and zero otherwise.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScanCounters {
    /// Confirmed block matches emitted as `Copy` tokens.
    pub matches: u64,
    /// upstream: match.c:255 - offsets whose `hash_table` bucket was non-empty.
    pub hash_hits: u64,
    /// upstream: match.c:303 - chain candidates the strong compare rejected.
    pub false_alarms: u64,
}

impl ScanCounters {
    /// Pairs the scan's confirmed `matches` with the replayed upstream
    /// counters, which stay zero when they were not replayed.
    fn from_replay(matches: u64, replay: Option<&UpstreamHashTable>) -> Self {
        let probes = replay.map_or_default(UpstreamHashTable::counters);
        Self {
            matches,
            hash_hits: probes.hash_hits,
            false_alarms: probes.false_alarms,
        }
    }
}

/// Replays the offsets past the scan's last probe, where upstream keeps
/// probing a window that shrinks toward the short final block.
///
/// A full `window` was already probed at `offset`; a partial one was not.
fn replay_unprobed_tail(
    replay: &mut UpstreamHashTable,
    index: &DeltaSignatureIndex,
    window: &RingBuffer,
    offset: u64,
) {
    let tail = <[&[u8]; 2]>::from(window.as_slices()).concat();
    let probed = usize::from(window.is_full());
    replay.probe_shrinking_tail(index, &tail[probed..], offset + probed as u64);
}

/// Emits a coalesced `DeltaToken::Copy` covering an open seq-match run.
///
/// The seq-match optimization tracks `(start_basis_idx, run_len)` while the
/// chain loop confirms adjacent matches. When the run breaks - either at a
/// non-adjacent match, a literal break, or chain end - this helper flushes
/// the accumulated run as a single fat Copy token (`len = run_len *
/// block_len`) and resets the tracking state. The wire layer expands fat
/// Copy tokens into one wire op per basis block, preserving wire-format
/// byte-equality with the no-coalesce baseline.
fn flush_seq_match_run(
    tokens: &mut Vec<DeltaToken>,
    start: &mut Option<u64>,
    run_len: &mut usize,
    block_len: usize,
) {
    if let Some(start_idx) = start.take()
        && *run_len > 0
    {
        tokens.push(DeltaToken::Copy {
            index: start_idx,
            len: *run_len * block_len,
        });
    }
    *run_len = 0;
}

/// Length of the basis's final block when it is shorter than a full block.
///
/// The signature layout only ever leaves the *last* block short (every earlier
/// block spans a full `block_len`), which is why upstream derives its scan
/// bound from that one block: `end = len + 1 - s->sums[s->count-1].len`
/// (`match.c:218`). Returns `None` when the basis divides evenly into full
/// blocks, in which case there is no short tail to match.
/// Moves the scan window `skip` bytes forward onto a block boundary when the
/// source there still matches `block`.
///
/// upstream: match.c:328-348 - the zero-run realignment re-reads the source at
/// the boundary and matches there, sending the bytes before it as literals.
/// Returns `None` when the source ends before a full block at the boundary
/// (upstream's `aligned_offset + l <= len` fails, so it never looks), and
/// `Some(false)` with the window untouched when the bytes there differ.
#[allow(clippy::too_many_arguments)]
fn realign_window<R: Read>(
    index: &DeltaSignatureIndex,
    block: usize,
    skip: usize,
    reader: &mut R,
    buffer: &mut [u8],
    buffer_pos: &mut usize,
    buffer_len: &mut usize,
    window: &mut RingBuffer,
    rolling: &mut RollingChecksum,
    pending_literals: &mut Vec<u8>,
    emit_literals: bool,
) -> io::Result<Option<bool>> {
    if *buffer_len - *buffer_pos < skip {
        buffer.copy_within(*buffer_pos..*buffer_len, 0);
        *buffer_len -= *buffer_pos;
        *buffer_pos = 0;
        while *buffer_len < skip {
            let read = reader.read(&mut buffer[*buffer_len..])?;
            if read == 0 {
                return Ok(None);
            }
            *buffer_len += read;
        }
    }
    let (front, back) = window.as_slices();
    let mut shifted = Vec::with_capacity(front.len() + back.len());
    shifted.extend_from_slice(front);
    shifted.extend_from_slice(back);
    let ahead = &buffer[*buffer_pos..*buffer_pos + skip];
    let realigned_digest = {
        let mut probe = RollingChecksum::new();
        probe.update(&shifted[skip..]);
        probe.update(ahead);
        probe.digest()
    };
    if !index.check_block_match_slices(block, realigned_digest, &shifted[skip..], ahead) {
        return Ok(Some(false));
    }
    if emit_literals {
        pending_literals.extend_from_slice(&shifted[..skip]);
    }
    window.clear();
    window.extend_from_slice(&shifted[skip..]);
    window.extend_from_slice(ahead);
    *buffer_pos += skip;
    rolling.reset();
    let (front, back) = window.as_slices();
    rolling.update(front);
    if !back.is_empty() {
        rolling.update(back);
    }
    Ok(Some(true))
}

fn short_final_block_len(index: &DeltaSignatureIndex, block_len: usize) -> Option<usize> {
    let count = index.block_count();
    if count == 0 {
        return None;
    }
    let len = index.block(count - 1).len();
    (len > 0 && len < block_len).then_some(len)
}

/// The offset at which a scan of `source_len` bytes ends, for
/// [`early_literal_flush`]. `None` for a basis without blocks.
///
/// upstream: match.c `hash_search()` - `end = len + 1 -
/// s->sums[s->count-1].len`.
#[must_use]
pub fn literal_scan_end(index: &DeltaSignatureIndex, source_len: u64) -> Option<u64> {
    let last = index.block_count().checked_sub(1)?;
    Some((source_len + 1).saturating_sub(index.block(last).len() as u64))
}

/// How many bytes of the literal backlog to send before the scan goes on; 0
/// while the backlog may still grow.
///
/// The one decision that bounds the memory of an unmatched run, for the
/// sender's token stream and for a local copy alike. `backlog` counts the
/// bytes from the end of the previous match (upstream's `last_match`) up to
/// `window_start`, the offset the scan is leaving. Once it reaches `blength +
/// CHUNK_SIZE` and more than `CHUNK_SIZE` offsets remain before `scan_end`,
/// everything except the last `blength` bytes goes out as one literal run. On
/// a plain literal run each flush is exactly one chunk; after a collision skip
/// the backlog jumps by `blength - 1` bytes, so a flush can carry a chunk plus
/// a short piece, as upstream's does.
///
/// `scan_end` is [`literal_scan_end`]; `None` (no source length known) flushes
/// whenever the backlog is large enough.
///
/// upstream: match.c `hash_search()` - `if (backup >= s->blength+CHUNK_SIZE &&
/// end-offset > CHUNK_SIZE) matched(f, s, buf, offset - s->blength, -2);`
#[inline]
#[must_use]
pub const fn early_literal_flush(
    backlog: usize,
    block_len: usize,
    window_start: u64,
    scan_end: Option<u64>,
) -> usize {
    if backlog < block_len + CHUNK_SIZE {
        return 0;
    }
    match scan_end {
        Some(end) if end.saturating_sub(window_start) <= CHUNK_SIZE as u64 => 0,
        _ => backlog - block_len,
    }
}

/// Moves what [`early_literal_flush`] releases into a new `Literal` token,
/// returning the number of bytes moved. The wire writer cuts the token at
/// `CHUNK_SIZE` from its own start, as `simple_send_token()` does
/// (token.c:316-330).
fn flush_literal_backlog(
    pending: &mut Vec<u8>,
    tokens: &mut Vec<DeltaToken<'static>>,
    block_len: usize,
    window_start: u64,
    scan_end: Option<u64>,
) -> u64 {
    let sent = early_literal_flush(pending.len(), block_len, window_start, scan_end);
    if sent == 0 {
        return 0;
    }
    let mut rest = Vec::with_capacity(block_len + CHUNK_SIZE);
    rest.extend_from_slice(&pending[sent..]);
    pending.truncate(sent);
    tokens.push(DeltaToken::Literal(std::mem::replace(pending, rest).into()));
    sent as u64
}

/// Moves the whole `CHUNK_SIZE` chunks of `pending` into one `Literal` token,
/// keeping the remainder pending, and returns the number of bytes moved.
///
/// Used only by the opt-in consecutive-match scan, which has no upstream
/// counterpart; it bounds that scan's memory. The upstream-mirroring scan
/// uses [`flush_literal_backlog`].
fn flush_whole_chunks(pending: &mut Vec<u8>, tokens: &mut Vec<DeltaToken<'static>>) -> u64 {
    let whole = pending.len() - pending.len() % CHUNK_SIZE;
    if whole == 0 {
        return 0;
    }
    let mut rest = Vec::with_capacity(CHUNK_SIZE);
    rest.extend_from_slice(&pending[whole..]);
    pending.truncate(whole);
    tokens.push(DeltaToken::Literal(std::mem::replace(pending, rest).into()));
    whole as u64
}

/// Appends `slice` into `out` as one or more borrowed `DeltaToken::Literal` tokens split
/// at exact `cadence` boundaries from the start of `slice`, mirroring the
/// sequential scan's threshold flush in a single pass with zero heap allocations or copies.
fn push_split_literal_slice<'a>(out: &mut Vec<DeltaToken<'a>>, slice: &'a [u8], cadence: usize) {
    if slice.is_empty() {
        return;
    }
    let mut start = 0usize;
    while slice.len() - start > cadence {
        out.push(DeltaToken::Literal(Cow::Borrowed(
            &slice[start..start + cadence],
        )));
        start += cadence;
    }
    out.push(DeltaToken::Literal(Cow::Borrowed(&slice[start..])));
}

/// A `Copy` token lifted to an absolute source offset for the parallel merge.
///
/// [`DeltaGenerator::generate_chunked_counted`] scans overlapping stripes on separate
/// workers; each worker's tokens carry only a basis index, so the merge tags
/// every `Copy` with the source offset it reconstructs to reason about them in
/// one global order.
struct CopyRun {
    /// Source offset of the first byte this copy reconstructs.
    source_start: u64,
    /// Basis block index the copy references.
    basis_index: u64,
    /// Number of source bytes the copy reconstructs.
    len: usize,
}

/// Reassembles the single-pass token stream from the union of every worker's
/// `Copy` runs.
///
/// Sorting by source offset and walking a cursor that accepts the earliest run
/// at or after the cursor - then jumps past it - reproduces the sequential
/// scan's "first match wins, then skip its bytes" selection exactly on a
/// duplicate-free basis: every match the sequential scan would find was scanned
/// with a full window by the owning worker (so it is present here), and a run
/// starting before the cursor is one the sequential scan also skips. Gaps are
/// literal bytes sliced directly from `source` at `CHUNK_SIZE`
/// boundaries in a single pass without intermediate staging buffers. The result
/// covers `[0, source.len())` contiguously, so reconstruction is byte-exact
/// regardless of the basis.
fn merge_copy_runs<'a>(
    source: &'a [u8],
    mut runs: Vec<CopyRun>,
    block_len: usize,
) -> DeltaScript<'a> {
    let n = source.len() as u64;

    // Earliest start first; on a tie prefer the longer run so a seam-truncated
    // duplicate never shadows the owning worker's full run.
    runs.sort_unstable_by(|a, b| {
        a.source_start
            .cmp(&b.source_start)
            .then_with(|| b.len.cmp(&a.len))
    });

    let mut tokens: Vec<DeltaToken<'a>> = Vec::new();
    let mut literal_bytes = 0u64;
    let mut cursor = 0u64;
    let mut next = 0usize;
    while cursor < n {
        // Skip runs the cursor has already passed (covered or overlapped - the
        // sequential scan skips these too).
        while next < runs.len() && runs[next].source_start < cursor {
            next += 1;
        }
        match runs.get(next) {
            Some(run) if run.source_start == cursor => {
                push_merged_copy(&mut tokens, run, block_len);
                cursor += run.len as u64;
                next += 1;
            }
            other => {
                // Literal gap from the cursor up to the next accepted match (or
                // EOF), sliced directly from `source` at `CHUNK_SIZE` boundaries.
                let gap_end = other.map_or(n, |run| run.source_start);
                let gap_slice = &source[cursor as usize..gap_end as usize];
                literal_bytes += gap_slice.len() as u64;
                push_split_literal_slice(&mut tokens, gap_slice, CHUNK_SIZE);
                cursor = gap_end;
            }
        }
    }

    DeltaScript::new(tokens, n, literal_bytes)
}

/// Appends a merged `Copy`, re-forming the seq-match runs the sequential scan
/// emits.
///
/// The merge works at block granularity, but the sequential scan coalesces a
/// chain of adjacent matches on consecutive basis blocks into one fat `Copy`
/// ([`flush_seq_match_run`]). Two `Copy` tokens can only sit next to each other
/// in the sequential stream when they came from one such chain, so extending
/// the previous full-block `Copy` whenever the next block continues it
/// reproduces the sequential token stream exactly. A short final block is
/// always its own token, as in the sequential scan.
fn push_merged_copy(tokens: &mut Vec<DeltaToken<'_>>, run: &CopyRun, block_len: usize) {
    if run.len == block_len
        && let Some(DeltaToken::Copy { index, len }) = tokens.last_mut()
        && *len % block_len == 0
        && *index + (*len / block_len) as u64 == run.basis_index
    {
        *len += block_len;
        return;
    }
    tokens.push(DeltaToken::Copy {
        index: run.basis_index,
        len: run.len,
    });
}

/// Builds the overlapping spatial-stripe ranges for the parallel scan.
///
/// Worker `k` owns stripe `[k*stripe, (k+1)*stripe)` and *scans* `block_len`
/// bytes past its stripe end so a match starting inside its stripe that crosses
/// the boundary is completed here, not degraded to literals
/// (`docs/design/intra-file-parallelism.md`, "Approach A"). The final stripe
/// runs to `n`, and empty trailing stripes (when `chunks` exceeds `n`) are
/// dropped so no worker scans an empty slice. `chunks` is clamped to `>= 1`, so
/// a single stripe is the whole source `[0, n)`.
fn stripe_ranges(n: usize, chunks: usize, block_len: usize) -> Vec<(usize, usize)> {
    let chunks = chunks.max(1);
    let stripe = (n / chunks).max(1);
    (0..chunks)
        .map(|k| {
            let start = k * stripe;
            let end = if k + 1 == chunks {
                n
            } else {
                (start + stripe + block_len).min(n)
            };
            (start, end)
        })
        .take_while(|&(start, _)| start < n)
        .collect()
}

/// Produces rsync-style delta tokens by comparing an input stream against a signature index.
#[derive(Clone, Debug)]
pub struct DeltaGenerator {
    buffer_len: usize,
    /// Consecutive-match gating threshold (zsync `seq_matches`).
    ///
    /// `1` (default) reproduces upstream's accept-on-first-match behaviour and
    /// leaves the scan byte-for-byte unchanged. `2` engages the oc-only
    /// consecutive-match extension: a block match is only trusted (emitted as a
    /// Copy) when it belongs to a run of at least two consecutive matching
    /// blocks; a lone match is demoted to a Literal of its own source bytes.
    /// The threshold is set to `2` only when the mutually negotiated
    /// `CAP_CONSECUTIVE_MATCH` bit is present, which is also the sole condition
    /// under which the receiver halves the per-block strong-sum length.
    consecutive_match_needed: u8,
    /// Enforces upstream's in-place ("updating basis file") monotonicity guard.
    ///
    /// When `true` the scan mirrors `match.c:262` (`updating_basis_file`): a
    /// candidate whose basis offset precedes the current source cursor is
    /// suppressed and its bytes are emitted as a literal instead of a `Copy`.
    /// This is required under `--inplace`, where the receiver reads the basis
    /// (the destination itself) while overwriting it: a back-referencing `Copy`
    /// would read a region already clobbered by an earlier write. The data is
    /// still transferred (as a literal), so the reconstructed file is
    /// byte-identical - only the unsafe seek-backwards read is avoided. `false`
    /// (default) leaves the scan byte-for-byte unchanged.
    updating_basis_file: bool,
    /// Source length, when the caller knows it, for the `--debug=deltasum`
    /// scan-start lines.
    ///
    /// Upstream scans a `map_file()`d source whose length it always has, and
    /// prints it as `len=` in both `hash search` lines (match.c:201-203,
    /// :220-223). oc scans a `Read` stream, so the length has to arrive from
    /// the caller. `None` suppresses those two lines rather than inventing a
    /// number; every production caller sets it.
    source_len: Option<u64>,
}

impl DeltaGenerator {
    /// Creates a new generator with default buffering.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            buffer_len: DEFAULT_BUFFER_LEN,
            consecutive_match_needed: 1,
            updating_basis_file: false,
            source_len: None,
        }
    }

    /// Records the source length for the `--debug=deltasum` scan-start lines
    /// and for the scan's `end` bound.
    ///
    /// The sequential scan stops flushing its literal backlog early once fewer
    /// than `CHUNK_SIZE` offsets remain before `end`, which changes where a
    /// literal run is cut after a collision skip. Without a length it flushes
    /// whenever the backlog is large enough.
    ///
    /// upstream: match.c:201-203, :220-223 print `len` from `map_file()`'s
    /// known source length; match.c:218 derives `end` from it.
    #[must_use]
    pub const fn with_source_len(mut self, len: u64) -> Self {
        self.source_len = Some(len);
        self
    }

    /// Overrides the buffer length used when reading from the input stream.
    #[must_use]
    pub fn with_buffer_len(mut self, buffer_len: usize) -> Self {
        self.buffer_len = buffer_len.max(1);
        self
    }

    /// Sets the consecutive-match gating threshold (zsync `seq_matches`).
    ///
    /// Values are clamped to `>= 1`. Only `1` (default, upstream-identical) and
    /// `2` (oc consecutive-match extension) are meaningful; any value `>= 2`
    /// engages the gated scan.
    #[must_use]
    pub fn with_consecutive_match_needed(mut self, needed: u8) -> Self {
        self.consecutive_match_needed = needed.max(1);
        self
    }

    /// Enables upstream's in-place ("updating basis file") monotonicity guard.
    ///
    /// Set this when the receiver is updating the basis file in place
    /// (`--inplace`, where `fnamecmp` is the destination itself). With the guard
    /// on, a block match whose basis offset precedes the current source cursor
    /// is suppressed and its bytes are emitted as a literal, so the receiver
    /// never seeks backwards to read a basis region it has already overwritten.
    /// Reconstruction stays byte-identical; only the unsafe read is avoided.
    ///
    /// Deviation from upstream: only the `offset >= cursor` guard is mirrored.
    /// Upstream also unlinks bypassed chain entries, prefers the block at the
    /// aligned offset (`SUMFLG_SAME_OFFSET`) and re-aligns zero runs
    /// (match.c:309-353).
    ///
    /// upstream: match.c:262 (`if (updating_basis_file && s->sums[i].offset <
    /// offset ...)`), sender.c:688-689 (`updating_basis_file = ... inplace ...`).
    #[must_use]
    pub fn with_updating_basis_file(mut self, updating: bool) -> Self {
        self.updating_basis_file = updating;
        self
    }

    /// Generates a [`DeltaScript`] describing how to reconstruct the input from basis blocks.
    ///
    /// This implements rsync's delta generation algorithm:
    ///
    /// 1. Slide a window of `block_length` bytes over the input
    /// 2. At each position, compute the rolling checksum
    /// 3. If the checksum matches a known block, verify with the strong checksum
    /// 4. On match: emit a `Copy` token referencing the basis block
    /// 5. On no match: accumulate the byte as a literal and advance by 1
    ///
    /// # Arguments
    ///
    /// * `reader` - Source data to generate delta for
    /// * `index` - Pre-built signature index from the basis file
    ///
    /// # Returns
    ///
    /// A [`DeltaScript`] containing `Copy` and `Literal` tokens that, when applied
    /// to the basis file, reconstruct the input.
    ///
    /// # Upstream Reference
    ///
    /// See `match.c:hash_search()` for the matching algorithm.
    pub fn generate<R: Read>(
        &self,
        reader: R,
        index: &DeltaSignatureIndex,
    ) -> io::Result<DeltaScript<'static>> {
        self.generate_counted(reader, index)
            .map(|(script, _)| script)
    }

    /// Like [`Self::generate`], additionally returning the per-scan
    /// [`ScanCounters`] the caller needs for the `--debug=deltasum` per-file
    /// counter line and the sender's run totals.
    ///
    /// upstream: match.c:452-456 (per-file counters), match.c:533-535 (run
    /// total accumulation).
    pub fn generate_counted<R: Read>(
        &self,
        reader: R,
        index: &DeltaSignatureIndex,
    ) -> io::Result<(DeltaScript<'static>, ScanCounters)> {
        self.generate_counted_with(reader, index, &mut ScanBuffers::default())
    }

    /// Like [`Self::generate_counted`], scanning with caller-owned `buffers` so
    /// a session that scans many files allocates them once.
    ///
    /// The output is identical to [`Self::generate_counted`]: the scan resets
    /// `buffers` before reading its first byte.
    pub fn generate_counted_with<R: Read>(
        &self,
        reader: R,
        index: &DeltaSignatureIndex,
        buffers: &mut ScanBuffers,
    ) -> io::Result<(DeltaScript<'static>, ScanCounters)> {
        // The gated scan only matches full-length blocks, so it can form a run
        // of `needed` only when the basis holds at least `needed` full blocks.
        // With fewer (e.g. one full block plus a short tail) every match is
        // "lone" and gets demoted to a literal, re-sending the whole file. Fall
        // back to the ungated scan, mirroring zsync's rule of dropping to
        // sequential_matches=1 when there are too few blocks.
        if self.consecutive_match_needed >= 2
            && index.full_block_count() >= self.consecutive_match_needed as usize
        {
            return self.generate_gated(reader, index, buffers);
        }
        // `reader` is the whole source, so its EOF is the file's EOF and the
        // short-final-block probe is in scope.
        self.scan_inner(reader, index, true, None, buffers)
    }

    /// Reports whether emitting a `Copy` for basis block `idx` is safe at the
    /// current source `cursor` under the in-place guard.
    ///
    /// With the guard off this is always `true` (no restriction). With it on it
    /// mirrors `match.c:262`: the block's basis offset (`idx * block_len`) must
    /// be at or ahead of the write cursor, otherwise the receiver would read a
    /// destination region it has already overwritten. A block matched at its
    /// identical offset (`basis_offset == cursor`, upstream's
    /// `SUMFLG_SAME_OFFSET` case) passes because `>=` is not strict.
    #[inline]
    /// Applies upstream's `--inplace` preference to a confirmed match.
    ///
    /// upstream: match.c:309-327. Rewrites `matched` to the block at the
    /// match's own offset when that block also matches, and returns the
    /// boundary block and distance when an all-zero window may be realigned
    /// onto the next boundary (match.c:328-348), which needs the source bytes
    /// past the window.
    fn inplace_choice(
        &self,
        index: &DeltaSignatureIndex,
        offset: u64,
        digest: RollingDigest,
        first: &[u8],
        second: &[u8],
        matched: &mut Option<usize>,
    ) -> Option<(usize, usize)> {
        if !self.updating_basis_file || matched.is_none() {
            return None;
        }
        match index.inplace_alignment(offset, digest, first, second) {
            InplaceAlignment::Keep => None,
            InplaceAlignment::Aligned(block) => {
                *matched = Some(block);
                None
            }
            InplaceAlignment::Realign { block, skip } => Some((block, skip)),
        }
    }

    fn basis_offset_ok(
        &self,
        index: &DeltaSignatureIndex,
        block_len: usize,
        idx: usize,
        cursor: u64,
    ) -> bool {
        if !self.updating_basis_file {
            return true;
        }
        let basis_offset = index.block(idx).index() * block_len as u64;
        basis_offset >= cursor
    }

    fn scan_stripe_runs(
        &self,
        stripe: &[u8],
        scan_start: u64,
        index: &DeltaSignatureIndex,
        tail_match: bool,
    ) -> io::Result<(Vec<CopyRun>, ScanCounters)> {
        let mut runs = Vec::new();
        let (_, counters) = self.scan_inner(
            Cursor::new(stripe),
            index,
            tail_match,
            Some((&mut runs, scan_start)),
            &mut ScanBuffers::default(),
        )?;
        Ok((runs, counters))
    }

    /// Core single-stream delta scan.
    ///
    /// Performs only read-only lookups on `index`, so a shared `&index` is
    /// safe to scan from multiple rayon workers concurrently
    /// ([`Self::generate_chunked_counted`]). A basis block stays matchable for the
    /// whole scan, however many source windows it matches, exactly as
    /// upstream's `hash_search()` leaves its hash chains intact outside
    /// `--inplace` (`match.c:256-381`).
    ///
    /// `tail_match` states whether `reader`'s EOF is the source file's EOF. Only
    /// then may the short-final-block probe run: upstream reaches that block
    /// solely at offset `len - s->sums[s->count-1].len` (`match.c:218`), so a
    /// stripe that merely stops early must not claim it mid-file.
    fn scan_inner<R: Read>(
        &self,
        mut reader: R,
        index: &DeltaSignatureIndex,
        tail_match: bool,
        mut copy_runs: Option<(&mut Vec<CopyRun>, u64)>,
        buffers: &mut ScanBuffers,
    ) -> io::Result<(DeltaScript<'static>, ScanCounters)> {
        let emit_literals = copy_runs.is_none();
        let block_len = index.block_length();
        let (buffer, window) = buffers.prepare(self.buffer_len.max(block_len), block_len);
        let mut pending_literals = if emit_literals {
            Vec::with_capacity(block_len)
        } else {
            Vec::new()
        };
        let mut rolling = RollingChecksum::new();
        let mut tokens = Vec::new();
        let mut total_bytes = 0u64;
        let mut literal_bytes = 0u64;

        // Upstream's own hash_hits/false_alarms, replayed only while they are
        // reported. A stripe of the parallel scan cannot replay them: its
        // offsets are not upstream's, so that scan is not chosen while they are.
        let mut replay = (copy_runs.is_none() && trace_deltasum::counters_reported())
            .then(|| UpstreamHashTable::new(index, self.updating_basis_file));
        let mut matches = 0u64;
        let mut offset = 0u64;
        // upstream: match.c:130 `(offset - last_match)` - the literal-byte
        // count the `match at` line reports, so the trace needs the end of the
        // previous match, not just the current cursor.
        let mut last_match = 0u64;
        // upstream prints `sum=%.8x k=%ld` and the level-3 `hash search`
        // parameter line once, right after the first window's checksum is
        // computed (match.c:210-223). oc computes that checksum inside the
        // scan loop, so the emission rides the first full window.
        let mut first_window = true;

        // upstream: match.c - `want_i` tracks the expected next block index
        // for adjacent-match hinting. After a confirmed match at block `i`,
        // the next match is most often at `index.next_match(i)`: zsync's
        // librcksum/rsum.c:262 maintains the same lookahead slot. Seeding
        // with `Some(0)` covers the start-of-file case where block 0 is the
        // most likely first match (upstream starts `want_i` at 0).
        let mut want_i: Option<usize> = Some(0);
        let mut same_offset = if self.updating_basis_file {
            vec![false; index.block_count()]
        } else {
            Vec::new()
        };
        let mut consecutive_false_offsets = 0u32;
        // Window-start offset the last collision skip landed on. Upstream never
        // tests the window at a landing: it rolls one byte and increments
        // (match.c:386-400, :431), so a landing on the short final block's
        // offset leaves that block literal.
        let mut skip_landing: Option<u64> = None;
        let scan_end = self
            .source_len
            .and_then(|len| literal_scan_end(index, len));
        // Chain entries upstream unlinked for the rest of this file under
        // `--inplace`; see `DeltaSignatureIndex::find_match_inplace`.
        let mut unlinked = vec![
            false;
            if self.updating_basis_file {
                index.block_count()
            } else {
                0
            }
        ];

        let mut buffer_pos = 0usize;
        let mut buffer_len = 0usize;

        // upstream: match.c:201-203 - the scan-start line, before the first
        // window checksum. The level-3 companion (`s->blength`/`count`) waits
        // for that checksum, exactly as upstream orders them.
        if let Some(source_len) = self.source_len {
            trace_deltasum::trace_hash_search_start(block_len, source_len);
        }

        loop {
            if buffer_pos == buffer_len {
                buffer_len = reader.read(buffer)?;
                buffer_pos = 0;
                if buffer_len == 0 {
                    break;
                }
            }

            let byte = buffer[buffer_pos];
            buffer_pos += 1;

            let evicted = window.push_back(byte);

            if let Some(outgoing_byte) = evicted {
                // roll() is faster than roll_many() for single-byte updates.
                rolling
                    .roll(outgoing_byte, byte)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if emit_literals {
                    // upstream: match.c:427-428 - the early flush runs once per
                    // offset, after a collision skip too, before `++offset`.
                    let flushed = flush_literal_backlog(
                        &mut pending_literals,
                        &mut tokens,
                        block_len,
                        offset,
                        scan_end,
                    );
                    literal_bytes += flushed;
                    total_bytes += flushed;
                    pending_literals.push(outgoing_byte);
                }
                offset += 1;
            } else {
                rolling.update_byte(byte);
            }

            if !window.is_full() {
                continue;
            }

            let digest = rolling.digest();

            if first_window {
                first_window = false;
                // upstream: match.c:213-214 then :220-223 - the initial window
                // checksum, then the scan parameters, in that order.
                trace_deltasum::trace_initial_sum(digest.value(), window.len());
                if let Some(source_len) = self.source_len {
                    trace_deltasum::trace_hash_search_params(
                        block_len,
                        source_len,
                        index.block_count() as u64,
                    );
                }
            }

            // upstream: match.c:233-236
            trace_deltasum::trace_scan_offset(offset, digest.sum2(), digest.sum1());

            // upstream: match.c:355-368 - `check_want_i` runs only after the
            // capped chain walk confirmed a match.
            let (first, second) = window.as_slices();
            if let Some(replay) = replay.as_mut() {
                replay.probe_window(index, digest, offset, first, second);
            }
            let inplace_ok = |idx: usize| -> bool {
                !self.updating_basis_file
                    || (index.block(idx).index() * block_len as u64) >= offset
                    || same_offset.get(idx).copied().unwrap_or(false)
            };
            let (mut matched, had_weak_candidate, hint) = if self.updating_basis_file {
                let (chain, weak) = index.find_match_inplace(
                    digest,
                    first,
                    second,
                    offset,
                    &same_offset,
                    &mut unlinked,
                );
                // upstream: match.c:357-364 - `want_i` only overrides a match
                // the chain found.
                let hint = chain.and(want_i).filter(|&hint| {
                    inplace_ok(hint) && index.check_block_match_slices(hint, digest, first, second)
                });
                (hint.or(chain), weak, hint)
            } else {
                let (matched, weak) =
                    index.find_match_slices_hinted(digest, first, second, want_i, inplace_ok);
                (matched, weak, None)
            };
            let realign = self.inplace_choice(index, offset, digest, first, second, &mut matched);
            if let Some((block, skip)) = realign {
                match realign_window(
                    index,
                    block,
                    skip,
                    &mut reader,
                    buffer,
                    &mut buffer_pos,
                    &mut buffer_len,
                    window,
                    &mut rolling,
                    &mut pending_literals,
                    emit_literals,
                )? {
                    None => {}
                    Some(true) => {
                        offset += skip as u64;
                        matched = Some(block);
                    }
                    // upstream: match.c:321-326 already moved `i` to the
                    // boundary block; `check_want_i` may still prefer the hint.
                    Some(false) => matched = Some(hint.unwrap_or(block)),
                }
            }
            if matched.is_some() || !had_weak_candidate {
                consecutive_false_offsets = 0;
            } else {
                consecutive_false_offsets += 1;
                if consecutive_false_offsets >= 4 && block_len > 1 {
                    // upstream 3.5.2 CVE-2026-119741: bound strong-checksum work
                    // on consecutive weak-checksum collisions by skipping
                    // `block_len - 1` bytes as literals. Upstream clamps the
                    // skip to `end-1-offset` (match.c:388); where that clamp
                    // bites, fewer than a tail's worth of bytes remain after
                    // this refill, so the EOF tail probe cannot run either.
                    let (w1, w2) = window.as_slices();
                    let last_byte = if w2.is_empty() {
                        w1[w1.len() - 1]
                    } else {
                        w2[w2.len() - 1]
                    };
                    if emit_literals {
                        let skip1 = if w2.is_empty() {
                            w1.len() - 1
                        } else {
                            w1.len()
                        };
                        pending_literals.extend_from_slice(&w1[..skip1]);
                        if !w2.is_empty() {
                            pending_literals.extend_from_slice(&w2[..w2.len() - 1]);
                        }
                    }
                    window.clear();
                    window.push_back(last_byte);
                    let need = block_len - 1;
                    let mut filled = 0usize;
                    while filled < need {
                        if buffer_pos == buffer_len {
                            buffer_len = reader.read(buffer)?;
                            buffer_pos = 0;
                            if buffer_len == 0 {
                                break;
                            }
                        }
                        let take = (buffer_len - buffer_pos).min(need - filled);
                        window.extend_from_slice(&buffer[buffer_pos..buffer_pos + take]);
                        filled += take;
                        buffer_pos += take;
                    }
                    rolling.reset();
                    let (s1, s2) = window.as_slices();
                    rolling.update(s1);
                    if !s2.is_empty() {
                        rolling.update(s2);
                    }
                    offset += (block_len - 1) as u64;
                    skip_landing = Some(offset);
                    consecutive_false_offsets = 3;
                }
            }
            if let Some(mut match_idx) = matched {
                consecutive_false_offsets = 0;
                // upstream: match.c:370-380 - emit the match and advance one block.
                // After each match, refill the window in bulk and compute the
                // rolling checksum via SIMD-accelerated update() instead of
                // block_len individual push_back()+update_byte() calls. Chained
                // adjacent matches stay in this inner loop.
                //
                // zsync seq-match (`docs/design/zsync-seq-match.md`): when the
                // chain finds blocks N, N+1, N+2 ... in the basis matched at
                // consecutive target offsets, coalesce them into a single fat
                // COPY token of `len = run * block_len`. The wire layer expands
                // this back into one wire token per block, preserving wire
                // byte-equality with the no-coalesce baseline.
                let mut run_start_idx: Option<u64> = None;
                let mut run_len: usize = 0;
                loop {
                    matches += 1;
                    if !same_offset.is_empty()
                        && index.block(match_idx).index() * block_len as u64 == offset
                    {
                        same_offset[match_idx] = true;
                    }
                    if let Some(replay) = replay.as_mut() {
                        replay.mark_same_offset(match_idx, offset);
                    }

                    // upstream: match.c:290-294
                    trace_deltasum::trace_potential_match(
                        offset,
                        match_idx as u64,
                        rolling.digest().value(),
                    );
                    // upstream: match.c:140-145 `matched()` - `n` is the
                    // literal run this match terminates, which is exactly the
                    // gap since the previous match ended.
                    trace_deltasum::trace_match(
                        offset,
                        last_match,
                        index.block(match_idx).index(),
                        index.block(match_idx).len(),
                        offset.saturating_sub(last_match),
                    );
                    last_match = offset + index.block(match_idx).len() as u64;

                    if !pending_literals.is_empty() {
                        // Adjacency invariant: literals between runs always
                        // break the seq-match streak, so flush any pending run
                        // before emitting the literal.
                        flush_seq_match_run(
                            &mut tokens,
                            &mut run_start_idx,
                            &mut run_len,
                            block_len,
                        );
                        literal_bytes += pending_literals.len() as u64;
                        total_bytes += pending_literals.len() as u64;
                        let filled =
                            std::mem::replace(&mut pending_literals, Vec::with_capacity(block_len));
                        tokens.push(DeltaToken::Literal(filled.into()));
                    }

                    let block = index.block(match_idx);
                    let block_basis_idx = block.index();

                    if let Some((ref mut runs, scan_start)) = copy_runs {
                        runs.push(CopyRun {
                            source_start: scan_start + offset,
                            basis_index: block_basis_idx,
                            len: block_len.min(block.len()),
                        });
                    } else {
                        match run_start_idx {
                            Some(start_idx) if start_idx + run_len as u64 == block_basis_idx => {
                                run_len += 1;
                            }
                            _ => {
                                flush_seq_match_run(
                                    &mut tokens,
                                    &mut run_start_idx,
                                    &mut run_len,
                                    block_len,
                                );
                                run_start_idx = Some(block_basis_idx);
                                run_len = 1;
                            }
                        }
                    }
                    total_bytes += block.len() as u64;

                    let last_matched = match_idx;
                    // upstream/zsync: `librcksum/rsum.c:262` advances the
                    // lookahead slot to the indexed successor. The basis can
                    // re-order or skip partial blocks, so consult the index
                    // rather than assuming `match_idx + 1`.
                    want_i = index.next_match(last_matched);

                    window.clear();
                    rolling.reset();
                    offset += block_len as u64;

                    // upstream: match.c:372-376 - recomputes checksum from scratch
                    // over the next window via get_checksum1() (SIMD-accelerated).
                    let mut filled = 0usize;
                    while filled < block_len {
                        if buffer_pos == buffer_len {
                            buffer_len = reader.read(buffer)?;
                            buffer_pos = 0;
                            if buffer_len == 0 {
                                break;
                            }
                        }
                        let take = (buffer_len - buffer_pos).min(block_len - filled);
                        window.extend_from_slice(&buffer[buffer_pos..buffer_pos + take]);
                        filled += take;
                        buffer_pos += take;
                    }

                    if filled < block_len {
                        // Near EOF: let the byte-by-byte loop drain the remaining bytes.
                        break;
                    }

                    let (s1, s2) = window.as_slices();
                    rolling.update(s1);
                    if !s2.is_empty() {
                        rolling.update(s2);
                    }

                    // upstream: match.c:355-368 - the next block boundary runs the
                    // same capped walk, hinted with the recorded
                    // [`DeltaSignatureIndex::next_match`] link so a stored
                    // successor that diverges from `last_matched + 1` is
                    // still followed.
                    let adj_digest = rolling.digest();
                    let (f, s) = window.as_slices();
                    if let Some(replay) = replay.as_mut() {
                        replay.probe_window(index, adj_digest, offset, f, s);
                    }
                    let adj_inplace_ok = |idx: usize| -> bool {
                        !self.updating_basis_file
                            || (index.block(idx).index() * block_len as u64) >= offset
                            || same_offset.get(idx).copied().unwrap_or(false)
                    };
                    let (mut adj_match, adj_had_weak, adj_hint) = if self.updating_basis_file {
                        let (chain, weak) = index.find_match_inplace(
                            adj_digest,
                            f,
                            s,
                            offset,
                            &same_offset,
                            &mut unlinked,
                        );
                        let hint = chain
                            .and_then(|_| {
                                index.try_next_match_slices(last_matched, adj_digest, f, s)
                            })
                            .filter(|&idx| adj_inplace_ok(idx));
                        (hint.or(chain), weak, hint)
                    } else {
                        let (matched, weak) = index.find_successor_match(
                            last_matched,
                            adj_digest,
                            f,
                            s,
                            adj_inplace_ok,
                        );
                        (matched, weak, None)
                    };
                    let adj_realign =
                        self.inplace_choice(index, offset, adj_digest, f, s, &mut adj_match);
                    if let Some((block, skip)) = adj_realign {
                        match realign_window(
                            index,
                            block,
                            skip,
                            &mut reader,
                            buffer,
                            &mut buffer_pos,
                            &mut buffer_len,
                            window,
                            &mut rolling,
                            &mut pending_literals,
                            emit_literals,
                        )? {
                            None => {}
                            Some(true) => {
                                offset += skip as u64;
                                adj_match = Some(block);
                            }
                            Some(false) => adj_match = Some(adj_hint.unwrap_or(block)),
                        }
                    }
                    if let Some(next_idx) = adj_match {
                        match_idx = next_idx;
                    } else {
                        if adj_had_weak {
                            consecutive_false_offsets = 1;
                        }
                        break;
                    }
                }
                if copy_runs.is_none() {
                    flush_seq_match_run(&mut tokens, &mut run_start_idx, &mut run_len, block_len);
                }
            }
        }

        if let Some(replay) = replay.as_mut() {
            replay_unprobed_tail(replay, index, window, offset);
        }

        // EOF tail match, mirroring the three cooperating pieces of upstream's
        // `hash_search()`:
        //
        // - `end = len + 1 - s->sums[s->count-1].len` (`match.c:218`) derives the
        //   scan bound from the LAST block's length, not from `blength`, so the
        //   scan keeps going past `len - blength`.
        // - the rolling window shrinks byte by byte once there is nothing left to
        //   feed it (`--k` when `!more`, `match.c:409-419`).
        // - a candidate is accepted only when `l = MIN(blength, len-offset)`
        //   equals `s->sums[i].len` (`match.c:267-278`).
        //
        // Together those admit exactly one short match, at offset
        // `len - tail_len` with a `tail_len`-byte window: every other shrunk
        // window has a length no basis block carries. So probe just that one
        // position - the source's trailing `tail_len` bytes - and let everything
        // ahead of it drain as literals, which is what upstream's scan does over
        // those offsets anyway.
        //
        // That derivation is also what keeps the cost honest. `find_tail_match`
        // is O(block_count): a short block cannot live in the BitHash or the
        // compact lookup, which are keyed on full-block rolling sums, so it has
        // to be found by scan. This block sits OUTSIDE the scan loop and so runs
        // at most once per call; probing per window would be quadratic.
        //
        // upstream: match.c:388 clamps a collision skip to `end-1-offset`, so a
        // skip that reaches the tail offset lands on it and leaves it untested.
        // A skip that would pass it leaves fewer than `tail_len` bytes here.
        if tail_match
            && let Some(tail_len) = short_final_block_len(index, block_len)
            && window.len() >= tail_len
            && skip_landing != Some(offset + (window.len() - tail_len) as u64)
        {
            while window.len() > tail_len {
                if let Some(byte) = window.pop_front() {
                    if emit_literals {
                        pending_literals.push(byte);
                    }
                    offset += 1;
                }
            }
            let tail_hit = {
                let tail = window.as_slice();
                let digest = RollingDigest::from_bytes(tail);
                index
                    .find_tail_match(digest, tail, &[])
                    // upstream: match.c:262 - the in-place guard applies
                    // to the tail candidate like any other.
                    .filter(|&idx| self.basis_offset_ok(index, block_len, idx, offset))
            };
            if let Some(tail_idx) = tail_hit {
                matches += 1;
                // upstream: match.c:290-294 then :140-145 - the short
                // final block is matched and emitted like any other,
                // just with its own shorter length.
                trace_deltasum::trace_potential_match(
                    offset,
                    tail_idx as u64,
                    RollingDigest::from_bytes(window.as_slice()).value(),
                );
                trace_deltasum::trace_match(
                    offset,
                    last_match,
                    index.block(tail_idx).index(),
                    tail_len,
                    offset.saturating_sub(last_match),
                );
                // The tail block is the last thing the scan can match,
                // so nothing reads `last_match` again; kept assigned so
                // the invariant "last_match is the end of the most
                // recent match" holds at every exit.
                let _ = last_match;
                if !pending_literals.is_empty() {
                    literal_bytes += pending_literals.len() as u64;
                    total_bytes += pending_literals.len() as u64;
                    let filled =
                        std::mem::replace(&mut pending_literals, Vec::with_capacity(block_len));
                    tokens.push(DeltaToken::Literal(filled.into()));
                }
                let block = index.block(tail_idx);
                // The short block is emitted as its OWN Copy carrying its
                // TRUE length, never folded into a seq-match run:
                // `flush_seq_match_run` models a run as
                // `run_len * block_len`, so absorbing a shorter block
                // would over-state the run and desync the receiver's
                // compressed-token dictionary (`token.c:see_deflate_token`).
                if let Some((ref mut runs, scan_start)) = copy_runs {
                    runs.push(CopyRun {
                        source_start: scan_start + offset,
                        basis_index: block.index(),
                        len: block.len(),
                    });
                } else {
                    tokens.push(DeltaToken::Copy {
                        index: block.index(),
                        len: block.len(),
                    });
                }
                total_bytes += block.len() as u64;
                window.clear();
            }
        }

        // Drain whatever the tail probe left behind as literals.
        if emit_literals {
            while let Some(byte) = window.pop_front() {
                pending_literals.push(byte);
            }

            if !pending_literals.is_empty() {
                literal_bytes += pending_literals.len() as u64;
                total_bytes += pending_literals.len() as u64;
                tokens.push(DeltaToken::Literal(pending_literals.into()));
            }
        }

        // upstream: match.c:497-498. The per-file counter line is NOT emitted
        // here: upstream prints it at match.c:528-531, AFTER `sending file_sum`
        // and the checksum trailer (match.c:524-525). The counters therefore
        // travel out through `ScanCounters` and the caller that writes that
        // trailer emits the line, which is what keeps the three lines in
        // upstream's order.
        trace_deltasum::trace_done_hash_search();

        // Nothing is printed at DELTASUM level 1 here. upstream's only level-1
        // delta diagnostic is match_report()'s `total:` line (match.c:539-548),
        // which the sender emits ONCE for the whole run - not once per file -
        // from a single place (sender.c:916). The run totals travel out through
        // `ScanCounters` so the driver can print that line once.

        Ok((
            DeltaScript::new(tokens, total_bytes, literal_bytes),
            ScanCounters::from_replay(matches, replay.as_ref()),
        ))
    }

    /// Consecutive-match (zsync `seq_matches=2`) gated delta scan.
    ///
    /// This path is engaged only when the mutually negotiated
    /// `CAP_CONSECUTIVE_MATCH` capability is present (both peers are oc and both
    /// opted in), which is the same condition under which the receiver halves
    /// the per-block strong-sum length from `s2` to `h = s2 / 2` bytes, which
    /// raises the per-window false-alarm probability from `2^-(32+8*s2)` to
    /// `p = 2^-(32+8*h)`.
    ///
    /// A block matched at source offset `o` against basis block `j` is trusted
    /// only when the window at `o + block_len` matches basis block `j + 1` -
    /// its rolling and strong sums, with no hash-table lookup - as zsync's
    /// `seq_matches` does (zsync 0.8.0 `internal/rcksum/seed_sink.go:183`,
    /// `:195-213` `checkChecksumsOnHashChain`). Extending a run to
    /// ANY matching block would give `len * nb^2 * p^2` expected false runs,
    /// up to `2^27` times upstream's `len * nb * 2^-(32+8*s2)`. Requiring the
    /// successor gives `len * nb * p^2 + 2 * nb * p`, which never exceeds
    /// upstream's bound (`tests/consecutive_match_bound.rs` checks every file
    /// length and block length). When the successor check fails, the window
    /// at `o + block_len` is searched again as a possible run start.
    ///
    /// A run of consecutive matching source blocks is buffered together with
    /// each block's source bytes. When the run ends:
    /// - length >= 2: every block is emitted as a `Copy` (trusted).
    /// - length == 1: the lone block is demoted to a `Literal` of its own
    ///   source bytes.
    ///
    /// Demoting a lone match to a literal is byte-exact regardless of whether
    /// the match was a genuine block or a halved-checksum false alarm, so
    /// reconstruction is always correct. As with upstream's short phase-1
    /// checksums, the receiver's whole-file checksum and phase-2 full-checksum
    /// redo remain the ultimate backstop against any residual collision.
    fn generate_gated<R: Read>(
        &self,
        mut reader: R,
        index: &DeltaSignatureIndex,
        buffers: &mut ScanBuffers,
    ) -> io::Result<(DeltaScript<'static>, ScanCounters)> {
        let block_len = index.block_length();
        let (buffer, window) = buffers.prepare(self.buffer_len.max(block_len), block_len);
        let mut pending_literals = Vec::with_capacity(block_len);
        let mut rolling = RollingChecksum::new();
        let mut tokens: Vec<DeltaToken> = Vec::new();
        let mut total_bytes = 0u64;
        let mut literal_bytes = 0u64;

        let mut buffer_pos = 0usize;
        let mut buffer_len = 0usize;

        // Source cursor (window-start offset), tracked so the in-place guard can
        // compare each candidate's basis offset against the write position.
        let mut offset = 0u64;
        // Counters for the per-file `--debug=deltasum` line. `matches` counts
        // blocks the scan CONFIRMED, including one later demoted to a literal
        // by the consecutive-match rule - the confirmation is what upstream's
        // counter records (match.c:377 `matches++` sits at the accepted-block
        // site, before any emission decision).
        let mut replay = trace_deltasum::counters_reported()
            .then(|| UpstreamHashTable::new(index, self.updating_basis_file));
        let mut matches = 0u64;
        let mut last_match = 0u64;
        let mut consecutive_false_offsets = 0u32;
        let mut same_offset = if self.updating_basis_file {
            vec![false; index.block_count()]
        } else {
            Vec::new()
        };

        // upstream: match.c:201-203
        if let Some(source_len) = self.source_len {
            trace_deltasum::trace_hash_search_start(block_len, source_len);
            trace_deltasum::trace_hash_search_params(
                block_len,
                source_len,
                index.block_count() as u64,
            );
        }

        // Flushes accumulated literal bytes as a single token, keeping the
        // total/literal accounting in step. Returns nothing; mutates in place.
        macro_rules! flush_pending {
            () => {
                if !pending_literals.is_empty() {
                    literal_bytes += pending_literals.len() as u64;
                    total_bytes += pending_literals.len() as u64;
                    let filled =
                        std::mem::replace(&mut pending_literals, Vec::with_capacity(block_len));
                    tokens.push(DeltaToken::Literal(filled.into()));
                }
            };
        }

        // Set when a run ends because the full window after it did not match
        // the successor block: that window is searched as a run start before
        // the scan rolls on. The run extension already probed it for the
        // replay counters, so the replay probe is not repeated.
        let mut recheck_window = false;

        loop {
            let rechecking = std::mem::take(&mut recheck_window);
            if !rechecking {
                if buffer_pos == buffer_len {
                    buffer_len = reader.read(buffer)?;
                    buffer_pos = 0;
                    if buffer_len == 0 {
                        break;
                    }
                }

                let byte = buffer[buffer_pos];
                buffer_pos += 1;

                let evicted = window.push_back(byte);
                if let Some(outgoing_byte) = evicted {
                    rolling
                        .roll(outgoing_byte, byte)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                    pending_literals.push(outgoing_byte);
                    offset += 1;
                } else {
                    rolling.update_byte(byte);
                }

                if !window.is_full() {
                    continue;
                }
            }

            let digest = rolling.digest();
            // upstream: match.c:233-236
            trace_deltasum::trace_scan_offset(offset, digest.sum2(), digest.sum1());
            let (first, second) = window.as_slices();
            // upstream: match.c:262 - under --inplace, suppress a candidate whose
            // basis offset precedes the write cursor so it demotes to a literal.
            if !rechecking && let Some(replay) = replay.as_mut() {
                replay.probe_window(index, digest, offset, first, second);
            }
            let inplace_ok = |idx: usize| -> bool {
                !self.updating_basis_file
                    || (index.block(idx).index() * block_len as u64) >= offset
                    || same_offset.get(idx).copied().unwrap_or(false)
            };
            let (matched, had_weak_candidate) =
                index.find_match_slices_with(digest, first, second, inplace_ok);

            let Some(mut match_idx) = matched else {
                if had_weak_candidate {
                    consecutive_false_offsets += 1;
                    if consecutive_false_offsets >= 4 && block_len > 1 {
                        let (w1, w2) = window.as_slices();
                        let last_byte = if w2.is_empty() {
                            w1[w1.len() - 1]
                        } else {
                            w2[w2.len() - 1]
                        };
                        let skip1 = if w2.is_empty() {
                            w1.len() - 1
                        } else {
                            w1.len()
                        };
                        pending_literals.extend_from_slice(&w1[..skip1]);
                        if !w2.is_empty() {
                            pending_literals.extend_from_slice(&w2[..w2.len() - 1]);
                        }
                        if pending_literals.len() >= CHUNK_SIZE {
                            let flushed = flush_whole_chunks(&mut pending_literals, &mut tokens);
                            literal_bytes += flushed;
                            total_bytes += flushed;
                        }
                        window.clear();
                        window.push_back(last_byte);
                        let need = block_len - 1;
                        let mut filled = 0usize;
                        while filled < need {
                            if buffer_pos == buffer_len {
                                buffer_len = reader.read(buffer)?;
                                buffer_pos = 0;
                                if buffer_len == 0 {
                                    break;
                                }
                            }
                            let take = (buffer_len - buffer_pos).min(need - filled);
                            window.extend_from_slice(&buffer[buffer_pos..buffer_pos + take]);
                            filled += take;
                            buffer_pos += take;
                        }
                        rolling.reset();
                        let (s1, s2) = window.as_slices();
                        rolling.update(s1);
                        if !s2.is_empty() {
                            rolling.update(s2);
                        }
                        offset += (block_len - 1) as u64;
                        consecutive_false_offsets = 3;
                    }
                } else {
                    consecutive_false_offsets = 0;
                }
                continue;
            };
            consecutive_false_offsets = 0;

            // A run begins: flush any literals accumulated before it.
            flush_pending!();

            // Buffer the run of consecutive matching blocks by basis index.
            // Every block the loop extends spans exactly `block_len` source
            // bytes (the run only grows on a full next block), so a trusted run
            // (>= 2) reconstructs from the index alone and never needs a
            // per-block byte copy. Only a lone match is demoted to a Literal,
            // and that needs the source bytes - but the window is cleared before
            // the next block, so the first block's bytes are captured once,
            // up front. This drops the discarded per-block `Vec` allocation the
            // trusted path used to make (one copy per matched block).
            let mut run: Vec<u64> = Vec::new();
            let mut lone_src: Vec<u8> = Vec::new();

            loop {
                let basis_idx = index.block(match_idx).index();
                if run.is_empty() {
                    let (s1, s2) = window.as_slices();
                    lone_src.reserve_exact(block_len);
                    lone_src.extend_from_slice(s1);
                    lone_src.extend_from_slice(s2);
                }
                matches += 1;
                if !same_offset.is_empty()
                    && index.block(match_idx).index() * block_len as u64 == offset
                {
                    same_offset[match_idx] = true;
                }
                if let Some(replay) = replay.as_mut() {
                    replay.mark_same_offset(match_idx, offset);
                }
                // upstream: match.c:290-294 then :140-145
                trace_deltasum::trace_potential_match(
                    offset,
                    match_idx as u64,
                    rolling.digest().value(),
                );
                trace_deltasum::trace_match(
                    offset,
                    last_match,
                    basis_idx,
                    block_len,
                    offset.saturating_sub(last_match),
                );
                last_match = offset + block_len as u64;
                run.push(basis_idx);

                window.clear();
                rolling.reset();
                // The matched block consumed `block_len` source bytes; advance
                // the cursor to the next window start for the guard below.
                offset += block_len as u64;

                let mut filled = 0usize;
                while filled < block_len {
                    if buffer_pos == buffer_len {
                        buffer_len = reader.read(buffer)?;
                        buffer_pos = 0;
                        if buffer_len == 0 {
                            break;
                        }
                    }
                    let take = (buffer_len - buffer_pos).min(block_len - filled);
                    window.extend_from_slice(&buffer[buffer_pos..buffer_pos + take]);
                    filled += take;
                    buffer_pos += take;
                }

                if filled < block_len {
                    // EOF before a full next block: the remaining window bytes
                    // (if any) drain as literals after the run flush.
                    break;
                }

                let (f, s) = window.as_slices();
                rolling.update(f);
                if !s.is_empty() {
                    rolling.update(s);
                }
                let adj_digest = rolling.digest();
                if let Some(replay) = replay.as_mut() {
                    replay.probe_window(index, adj_digest, offset, f, s);
                }
                // zsync 0.8.0 `internal/rcksum/seed_sink.go:183`, `:195-213`: the
                // run extends only to
                // the successor of the block just matched. Any other block that
                // matches here starts a new run instead.
                let adj = index
                    .try_next_match_slices(match_idx, adj_digest, f, s)
                    .filter(|&idx| self.basis_offset_ok(index, block_len, idx, offset));
                if let Some(next_idx) = adj {
                    match_idx = next_idx;
                } else {
                    recheck_window = true;
                    break;
                }
            }

            // Flush the run: trusted runs (>= 2) become Copy tokens; a lone
            // match is demoted to a Literal of its own source bytes.
            if run.len() >= 2 {
                for idx in run {
                    total_bytes += block_len as u64;
                    tokens.push(DeltaToken::Copy {
                        index: idx,
                        len: block_len,
                    });
                }
            } else if !run.is_empty() {
                literal_bytes += lone_src.len() as u64;
                total_bytes += lone_src.len() as u64;
                tokens.push(DeltaToken::Literal(lone_src.into()));
            }
        }

        // Drain any residual window bytes as literals.
        //
        // The ungated scan probes the basis's short final block here
        // (`match.c:267-278`); this path deliberately does not. Its whole premise
        // is that a halved strong sum is only trustworthy when a neighbouring
        // block corroborates the match, and the final short block has no
        // successor to corroborate it. Admitting it would mean a second, weaker
        // acceptance rule on the one path whose checksums are half-length.
        // Sending the tail as a literal stays byte-exact, only larger, and this
        // path is opt-in on both peers (`OC_CONSECUTIVE_MATCH`) so the default
        // wire is unaffected.
        if let Some(replay) = replay.as_mut() {
            replay_unprobed_tail(replay, index, window, offset);
        }
        while let Some(byte) = window.pop_front() {
            pending_literals.push(byte);
        }
        flush_pending!();

        // upstream: match.c:497-498. As in `scan`, the counter
        // line belongs to the caller that writes the checksum trailer.
        trace_deltasum::trace_done_hash_search();

        Ok((
            DeltaScript::new(tokens, total_bytes, literal_bytes),
            ScanCounters::from_replay(matches, replay.as_ref()),
        ))
    }

    /// Generates a [`DeltaScript`] by scanning `source` in parallel across up
    /// to `max_chunks` overlapping stripes, reassembled into the single-pass
    /// token stream.
    ///
    /// The sender-side rolling scan is inherently sequential per byte, so the
    /// only way to engage multiple cores is a spatial split
    /// (`docs/design/intra-file-parallelism.md`, "Approach A"): partition the
    /// source into contiguous stripes, scan each on its own rayon worker against
    /// the shared read-only signature `index`, then merge in source order. The
    /// scan never writes `index`, so the shared `&index` is read concurrently
    /// with no locking and no shared mutable state on the hot path.
    ///
    /// # Boundary correctness (overlap + greedy merge)
    ///
    /// Worker `k` owns stripe `[k*S, (k+1)*S)` but *scans* `block_len` bytes
    /// past its stripe end, so a match starting inside its stripe that crosses
    /// the boundary is completed here rather than degrading to literals. Every
    /// match-start offset is therefore scanned with a full window by exactly the
    /// worker that owns it. `merge_copy_runs` takes the union of all workers'
    /// `Copy` tokens tagged with their absolute source offset and walks a cursor
    /// that emits the earliest match at or after the cursor, then jumps past it -
    /// the identical "first match wins, then skip its bytes" rule the sequential
    /// [`Self::generate`] applies. Gaps are literal bytes taken straight from
    /// `source`, so a boundary can never drop or duplicate a byte, and
    /// `push_split_literal_slice` frames those gaps at the shared
    /// `CHUNK_SIZE`.
    ///
    /// # Wire transparency
    ///
    /// Reconstruction is byte-exact on **every** input (the merged stream covers
    /// `[0, n)` contiguously from `Copy` tokens and `source` literals). For a
    /// duplicate-free basis the emitted token stream - and therefore the wire
    /// bytes - equals the sequential scan, **including shifted content** whose
    /// matches fall off the block grid: the overlap completes every straddling
    /// match and the greedy merge reproduces the sequential `Copy` selection.
    /// (A pathological input with two distinct basis blocks matching overlapping
    /// source windows can still reframe a seam; the result stays a valid delta
    /// that reconstructs exactly, only the token boundaries may differ.)
    ///
    /// On a basis with duplicate-content blocks the choice between siblings
    /// depends on the `want_i` adjacency hint (`match.c:355-368`), and each
    /// stripe starts that hint fresh instead of inheriting the sequential
    /// scan's state at the stripe boundary. A stripe can therefore pick a
    /// different sibling, so the token stream can diverge; callers gate the
    /// parallel path on [`DeltaSignatureIndex::has_duplicate_blocks`] being
    /// `false` for that reason. Reconstruction stays byte-exact regardless.
    ///
    /// # Arguments
    ///
    /// * `source` - The full source buffer to delta-encode.
    /// * `index` - Pre-built signature index from the basis file.
    /// * `max_chunks` - Upper bound on parallel stripes (clamped to `>= 1`).
    ///
    /// # Counters
    ///
    /// The returned [`ScanCounters`] are summed across stripes, so they
    /// describe the same work the sequential scan would have done. The
    /// per-match `--debug=deltasum` trace lines, however, are emitted on the
    /// rayon workers, whose thread-local diagnostic buffers are never drained -
    /// see this module's note on the parallel path in `trace_deltasum`.
    pub fn generate_chunked_counted<'a>(
        &self,
        source: &'a [u8],
        index: &DeltaSignatureIndex,
        max_chunks: usize,
    ) -> io::Result<(DeltaScript<'a>, ScanCounters)> {
        // The consecutive-match extension needs a single sequential pass to
        // reason about cross-range block adjacency, so route it through the
        // gated scan rather than the parallel range split. This path is only
        // ever taken on the wire sender (never local copy), which already uses
        // the sequential `generate`, so no parallelism is lost in practice.
        // Mirror `generate`'s fallback: the gated scan matches only full-length
        // blocks, so it needs at least `needed` of them to form a run. zsync
        // 0.7.2 indexes a run-start only when it has `seqMatches-1` followers
        // (`hash.go`), dropping to sequential_matches=1 otherwise; with too few
        // full blocks every match is lone and gating re-sends the whole file.
        if self.consecutive_match_needed >= 2
            && index.full_block_count() >= self.consecutive_match_needed as usize
        {
            return self.generate_gated(Cursor::new(source), index, &mut ScanBuffers::default());
        }

        // The in-place monotonicity guard (`match.c:262`) compares each match's
        // basis offset against the global source cursor. Parallel stripes only
        // know a stripe-local cursor, so route the guarded scan through the
        // sequential path, which tracks the true global offset.
        if self.updating_basis_file {
            return self.generate_counted(Cursor::new(source), index);
        }

        let block_len = index.block_length();
        let n = source.len();

        // Each stripe must be much larger than one block so per-stripe task
        // overhead and the `block_len` scan overlap stay in the noise. Require
        // the larger of 1 MiB and 64 blocks per stripe.
        let min_chunk = MIN_PARALLEL_CHUNK_BYTES
            .max(block_len.saturating_mul(64))
            .max(1);
        let feasible = (n / min_chunk).max(1);
        let chunks = feasible.min(max_chunks.max(1));

        if chunks <= 1 || block_len == 0 {
            // Too small to split usefully - keep the sequential path.
            return self.generate_counted(Cursor::new(source), index);
        }

        let ranges = stripe_ranges(n, chunks, block_len);
        self.scan_ranges_and_merge(source, index, &ranges)
    }

    /// Scans every stripe in `ranges` concurrently against the shared read-only
    /// `index`, then merges the union of `Copy` runs back into the single-pass
    /// token stream.
    ///
    /// No worker writes `index`, so the `&index` is read concurrently with no
    /// locking. Only a stripe that runs to `source.len()` sees the file's real
    /// EOF, so only it may claim the basis's short final block; a stripe that
    /// stops at a boundary would otherwise place that block mid-file, where
    /// upstream's `MIN((OFF_T)s->blength, len-offset)` test (`match.c:267`) never
    /// admits it.
    fn scan_ranges_and_merge<'a>(
        &self,
        source: &'a [u8],
        index: &DeltaSignatureIndex,
        ranges: &[(usize, usize)],
    ) -> io::Result<(DeltaScript<'a>, ScanCounters)> {
        let block_len = index.block_length();
        let n = source.len();

        let session = logging::Session::capture();
        let stripe_results: Vec<io::Result<(Vec<CopyRun>, ScanCounters)>> = ranges
            .par_iter()
            .map(|&(s, e)| {
                let _log = session.enter();
                self.scan_stripe_runs(&source[s..e], s as u64, index, e == n)
            })
            .collect();

        let mut counters = ScanCounters::default();
        let mut runs: Vec<CopyRun> = Vec::new();
        for res in stripe_results {
            let (mut stripe_runs, stripe_counters) = res?;
            counters.matches += stripe_counters.matches;
            counters.hash_hits += stripe_counters.hash_hits;
            counters.false_alarms += stripe_counters.false_alarms;
            runs.append(&mut stripe_runs);
        }

        Ok((merge_copy_runs(source, runs, block_len), counters))
    }

    /// Test-only parallel scan that forces an exact stripe count, bypassing the
    /// production feasibility floor (`MIN_PARALLEL_CHUNK_BYTES` / 64 blocks per
    /// stripe).
    ///
    /// [`Self::generate_chunked_counted`] derives its stripe count from the
    /// source size and a per-stripe minimum, so a small fixture always collapses
    /// to a single sequential pass and the stripe count depends on the file size.
    /// The stripe-invariance suite needs to drive the overlap + greedy-merge
    /// machinery at a chosen stripe count `{1, 2, 4, 8, ...}` on modest fixtures,
    /// independent of host CPU count and file size, so it can prove the merged
    /// output is invariant to how the source was striped. This entry point does
    /// exactly that: it runs `Self::scan_ranges_and_merge` over exactly `stripes` overlapping ranges
    /// (or fewer only when `source` is shorter than `stripes` bytes).
    ///
    /// It honours the same two bail-outs as the production path - the
    /// consecutive-match extension (`seq_matches >= 2`) and the in-place guard
    /// (`updating_basis_file`) both route to their sequential scans - so those
    /// contracts stay observable through this entry too. Not compiled into
    /// release builds; gated behind `bench-internal`.
    #[cfg(any(test, feature = "bench-internal"))]
    pub fn generate_chunked_forced<'a>(
        &self,
        source: &'a [u8],
        index: &DeltaSignatureIndex,
        stripes: usize,
    ) -> io::Result<(DeltaScript<'a>, ScanCounters)> {
        if self.consecutive_match_needed >= 2
            && index.full_block_count() >= self.consecutive_match_needed as usize
        {
            return self.generate_gated(Cursor::new(source), index, &mut ScanBuffers::default());
        }
        if self.updating_basis_file {
            return self.generate_counted(Cursor::new(source), index);
        }
        let block_len = index.block_length();
        if block_len == 0 || source.is_empty() {
            return self.generate_counted(Cursor::new(source), index);
        }
        let ranges = stripe_ranges(source.len(), stripes.max(1), block_len);
        self.scan_ranges_and_merge(source, index, &ranges)
    }

    /// Test-only: the number of overlapping stripes
    /// [`Self::generate_chunked_forced`] scans for a `source_len`-byte source at
    /// `stripes` requested. Lets a test assert the fixture genuinely splits into
    /// the requested stripe count (non-vacuity) rather than collapsing to one
    /// range. Gated behind `bench-internal` like the forced scan itself.
    #[cfg(any(test, feature = "bench-internal"))]
    #[must_use]
    pub fn forced_stripe_count(
        &self,
        source_len: usize,
        index: &DeltaSignatureIndex,
        stripes: usize,
    ) -> usize {
        if index.block_length() == 0 || source_len == 0 {
            return 1;
        }
        stripe_ranges(source_len, stripes.max(1), index.block_length()).len()
    }
}

impl Default for DeltaGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Convenience helper that generates a delta using the default [`DeltaGenerator`] configuration.
#[cfg_attr(
    feature = "tracing",
    instrument(skip(reader, index), name = "generate_delta")
)]
pub fn generate_delta<R: Read>(
    reader: R,
    index: &DeltaSignatureIndex,
) -> io::Result<DeltaScript<'static>> {
    DeltaGenerator::new().generate(reader, index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::script::apply_delta;
    use proptest::prelude::*;
    use protocol::ProtocolVersion;
    use signature::{
        SignatureAlgorithm, SignatureLayoutParams, calculate_signature_layout,
        generate_file_signature,
    };
    use std::io::Cursor;
    use std::num::NonZeroU8;

    /// Deterministic pseudo-random byte stream (xorshift64) for parity tests.
    /// Avoids `rand` and keeps inputs reproducible across runs.
    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state & 0xff) as u8
            })
            .collect()
    }

    /// Reconstructs the source from `basis` by applying `script`.
    fn reconstruct(basis: &[u8], index: &DeltaSignatureIndex, script: &DeltaScript) -> Vec<u8> {
        let mut basis_cursor = Cursor::new(basis.to_vec());
        let mut output = Vec::new();
        apply_delta(&mut basis_cursor, &mut output, index, script).expect("apply");
        output
    }

    fn build_index(data: &[u8]) -> DeltaSignatureIndex {
        let params = SignatureLayoutParams::new(
            data.len() as u64,
            None,
            ProtocolVersion::NEWEST,
            NonZeroU8::new(16).unwrap(),
        );
        let layout = calculate_signature_layout(params).expect("layout");
        let signature =
            generate_file_signature(data, layout, SignatureAlgorithm::Md4).expect("signature");
        DeltaSignatureIndex::from_signature(&signature, SignatureAlgorithm::Md4).expect("index")
    }

    /// Builds an index with a caller-chosen fixed block length so a
    /// byte-aligned source yields an exact, predictable block count.
    fn build_index_fixed(data: &[u8], block_len: u32) -> DeltaSignatureIndex {
        use std::num::NonZeroU32;
        let params = SignatureLayoutParams::new(
            data.len() as u64,
            Some(NonZeroU32::new(block_len).unwrap()),
            ProtocolVersion::NEWEST,
            NonZeroU8::new(16).unwrap(),
        );
        let layout = calculate_signature_layout(params).expect("layout");
        let signature =
            generate_file_signature(data, layout, SignatureAlgorithm::Md4).expect("signature");
        DeltaSignatureIndex::from_signature(&signature, SignatureAlgorithm::Md4).expect("index")
    }

    #[test]
    fn generate_delta_produces_literals_when_no_matches() {
        let basis = vec![0u8; 2048];
        let index = build_index(&basis);
        let input = b"new data";

        let script = generate_delta(&input[..], &index).expect("script");
        assert_eq!(script.tokens().len(), 1);
        assert!(
            matches!(script.tokens()[0], DeltaToken::Literal(ref bytes) if bytes.as_ref() == b"new data")
        );
        assert_eq!(script.literal_bytes(), input.len() as u64);
    }

    #[test]
    fn generate_delta_finds_matching_blocks() {
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let block_len = index.block_length();
        let mut input = Vec::new();
        input.extend_from_slice(&basis[..block_len]);
        input.extend_from_slice(b"extra");

        let script = generate_delta(&input[..], &index).expect("script");
        assert!(matches!(script.tokens()[0], DeltaToken::Copy { .. }));
        assert!(
            matches!(script.tokens()[1], DeltaToken::Literal(ref bytes) if bytes.as_ref() == b"extra")
        );

        let mut basis_cursor = Cursor::new(basis);
        let mut output = Vec::new();
        apply_delta(&mut basis_cursor, &mut output, &index, &script).expect("apply");
        assert_eq!(output, input);
    }

    #[test]
    fn delta_generator_new_uses_default_buffer_len() {
        let generator = DeltaGenerator::new();
        assert_eq!(generator.buffer_len, DEFAULT_BUFFER_LEN);
    }

    #[test]
    fn delta_generator_default_matches_new() {
        let new = DeltaGenerator::new();
        let default = DeltaGenerator::default();
        assert_eq!(new.buffer_len, default.buffer_len);
    }

    #[test]
    fn delta_generator_with_buffer_len_sets_custom_length() {
        let generator = DeltaGenerator::new().with_buffer_len(4096);
        assert_eq!(generator.buffer_len, 4096);
    }

    #[test]
    fn delta_generator_with_buffer_len_zero_becomes_one() {
        let generator = DeltaGenerator::new().with_buffer_len(0);
        assert_eq!(generator.buffer_len, 1);
    }

    #[test]
    fn delta_generator_with_buffer_len_chain() {
        let generator = DeltaGenerator::new()
            .with_buffer_len(1024)
            .with_buffer_len(2048);
        assert_eq!(generator.buffer_len, 2048);
    }

    #[test]
    fn delta_generator_clone() {
        let generator = DeltaGenerator::new().with_buffer_len(512);
        let cloned = generator.clone();
        assert_eq!(generator.buffer_len, cloned.buffer_len);
    }

    #[test]
    fn delta_generator_debug() {
        let generator = DeltaGenerator::new();
        let debug = format!("{generator:?}");
        assert!(debug.contains("DeltaGenerator"));
        assert!(debug.contains("buffer_len"));
    }

    #[test]
    fn generate_delta_empty_input_produces_empty_script() {
        let basis = vec![0u8; 2048];
        let index = build_index(&basis);
        let input: &[u8] = &[];

        let script = generate_delta(input, &index).expect("script");
        assert!(script.tokens().is_empty());
        assert_eq!(script.total_bytes(), 0);
        assert_eq!(script.literal_bytes(), 0);
    }

    #[test]
    fn generate_delta_single_byte_produces_literal() {
        let basis = vec![0u8; 2048];
        let index = build_index(&basis);
        let input = [42u8];

        let script = generate_delta(&input[..], &index).expect("script");
        assert_eq!(script.tokens().len(), 1);
        assert!(
            matches!(script.tokens()[0], DeltaToken::Literal(ref bytes) if bytes.as_ref() == [42])
        );
        assert_eq!(script.literal_bytes(), 1);
    }

    #[test]
    fn generate_delta_all_literal_counts_correctly() {
        let basis = vec![0u8; 2048];
        let index = build_index(&basis);
        let input = b"unique data that won't match any blocks";

        let script = generate_delta(&input[..], &index).expect("script");
        assert_eq!(script.literal_bytes(), input.len() as u64);
        assert_eq!(script.total_bytes(), input.len() as u64);
    }

    #[test]
    fn generate_delta_with_small_buffer_produces_same_result() {
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let input = b"test input data";

        let default_gen = DeltaGenerator::new();
        let small_gen = DeltaGenerator::new().with_buffer_len(64);

        let script1 = default_gen.generate(&input[..], &index).expect("script1");
        let script2 = small_gen.generate(&input[..], &index).expect("script2");

        assert_eq!(script1.literal_bytes(), script2.literal_bytes());
        assert_eq!(script1.total_bytes(), script2.total_bytes());
    }

    #[test]
    fn generate_delta_with_large_buffer_produces_same_result() {
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let input = b"test input data";

        let default_gen = DeltaGenerator::new();
        let large_gen = DeltaGenerator::new().with_buffer_len(1024 * 1024);

        let script1 = default_gen.generate(&input[..], &index).expect("script1");
        let script2 = large_gen.generate(&input[..], &index).expect("script2");

        assert_eq!(script1.literal_bytes(), script2.literal_bytes());
        assert_eq!(script1.total_bytes(), script2.total_bytes());
    }

    #[test]
    fn generate_delta_copy_only_has_zero_literal_bytes() {
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let block_len = index.block_length();
        let input = basis[..block_len].to_vec();

        let script = generate_delta(&input[..], &index).expect("script");
        assert_eq!(script.literal_bytes(), 0);
    }

    #[test]
    fn generate_delta_mixed_literal_and_copy() {
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let block_len = index.block_length();

        let mut input = vec![1u8, 2u8, 3u8];
        input.extend_from_slice(&basis[..block_len]);
        input.extend_from_slice(b"end");

        let script = generate_delta(&input[..], &index).expect("script");
        assert!(script.tokens().len() >= 2);
        assert_eq!(script.literal_bytes(), 6);
    }

    #[test]
    fn generate_delta_convenience_function_works() {
        let basis = vec![0u8; 2048];
        let index = build_index(&basis);
        let input = b"hello";

        let script = generate_delta(&input[..], &index).expect("script");
        assert!(script.total_bytes() > 0);
    }

    #[test]
    fn delta_script_round_trip_identical_data() {
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let input = basis.clone();

        let script = generate_delta(&input[..], &index).expect("script");
        assert!(script.literal_bytes() < script.total_bytes());

        let mut basis_cursor = Cursor::new(basis);
        let mut output = Vec::new();
        apply_delta(&mut basis_cursor, &mut output, &index, &script).expect("apply");
        assert_eq!(output, input);
    }

    #[test]
    fn generate_chunked_reconstructs_identical_source() {
        let data = pseudo_random(4 * 1024 * 1024, 0x1234_5678);
        let index = build_index(&data);
        let generator = DeltaGenerator::new();

        let sequential = generator
            .generate(Cursor::new(&data[..]), &index)
            .expect("sequential");
        let chunked = generator
            .generate_chunked_counted(&data, &index, 8)
            .expect("chunked")
            .0;

        // Both must reconstruct the source byte-for-byte even though the
        // chunked token stream differs at range boundaries.
        assert_eq!(reconstruct(&data, &index, &sequential), data);
        assert_eq!(reconstruct(&data, &index, &chunked), data);
        assert_eq!(chunked.total_bytes(), data.len() as u64);
        assert_eq!(sequential.total_bytes(), data.len() as u64);
    }

    #[test]
    fn generate_chunked_reconstructs_modified_source() {
        let basis = pseudo_random(4 * 1024 * 1024, 0x0000_abcd);
        let index = build_index(&basis);

        let mut source = basis.clone();
        // Scatter single-byte edits through chunk interiors and across a
        // range boundary so each chunk holds a mix of copies and literals.
        for off in [10_usize, 1_000_000, 2_500_000, source.len() - 50] {
            source[off] ^= 0xff;
        }
        // Bracket with pure-literal regions the basis cannot match.
        let mut full = b"PREFIX-LITERAL-REGION".to_vec();
        full.extend_from_slice(&source);
        full.extend_from_slice(b"SUFFIX-LITERAL-REGION");

        let generator = DeltaGenerator::new();
        let sequential = generator
            .generate(Cursor::new(&full[..]), &index)
            .expect("sequential");
        let chunked = generator
            .generate_chunked_counted(&full, &index, 6)
            .expect("chunked")
            .0;

        assert_eq!(reconstruct(&basis, &index, &sequential), full);
        assert_eq!(reconstruct(&basis, &index, &chunked), full);
        assert_eq!(chunked.total_bytes(), full.len() as u64);
    }

    #[test]
    fn generate_chunked_handles_duplicate_basis_blocks() {
        // 4 MiB of a repeated 64 KiB block: many basis indices share content,
        // exercising the concurrent path where chunks independently match the
        // same basis blocks without coordination.
        let block = pseudo_random(64 * 1024, 0x0000_0099);
        let mut basis = Vec::with_capacity(4 * 1024 * 1024);
        for _ in 0..64 {
            basis.extend_from_slice(&block);
        }
        let index = build_index(&basis);
        let source = basis.clone();

        let chunked = DeltaGenerator::new()
            .generate_chunked_counted(&source, &index, 8)
            .expect("chunked")
            .0;

        assert_eq!(reconstruct(&basis, &index, &chunked), source);
        assert_eq!(chunked.total_bytes(), source.len() as u64);
    }

    #[test]
    fn generate_chunked_small_input_matches_sequential() {
        let basis = pseudo_random(8192, 0x0000_0042);
        let index = build_index(&basis);
        let source = basis.clone();

        let generator = DeltaGenerator::new();
        let sequential = generator
            .generate(Cursor::new(&source[..]), &index)
            .expect("sequential");
        let chunked = generator
            .generate_chunked_counted(&source, &index, 8)
            .expect("chunked")
            .0;

        // Below the split threshold the chunked path delegates to the
        // sequential scan, so the scripts must be byte-identical.
        assert_eq!(sequential.tokens().len(), chunked.tokens().len());
        assert_eq!(sequential.total_bytes(), chunked.total_bytes());
        assert_eq!(sequential.literal_bytes(), chunked.literal_bytes());
        assert_eq!(reconstruct(&basis, &index, &chunked), source);
    }

    #[test]
    fn generate_chunked_max_chunks_one_is_sequential() {
        let data = pseudo_random(4 * 1024 * 1024, 0x0000_5a5a);
        let index = build_index(&data);
        let generator = DeltaGenerator::new();

        let sequential = generator
            .generate(Cursor::new(&data[..]), &index)
            .expect("sequential");
        // max_chunks == 1 must force the sequential path verbatim.
        let single = generator
            .generate_chunked_counted(&data, &index, 1)
            .expect("single")
            .0;

        assert_eq!(sequential.tokens().len(), single.tokens().len());
        assert_eq!(sequential.total_bytes(), single.total_bytes());
        assert_eq!(sequential.literal_bytes(), single.literal_bytes());
    }

    #[test]
    fn gated_two_consecutive_blocks_are_both_copied() {
        // seq_matches=2: a run of two consecutive matching blocks is trusted,
        // so both are emitted as Copy tokens.
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let block_len = index.block_length();
        let input = basis[..2 * block_len].to_vec();

        let generator = DeltaGenerator::new().with_consecutive_match_needed(2);
        let script = generator.generate(&input[..], &index).expect("script");

        let copies = script
            .tokens()
            .iter()
            .filter(|t| matches!(t, DeltaToken::Copy { .. }))
            .count();
        assert_eq!(copies, 2, "both consecutive blocks must be copied");
        assert_eq!(reconstruct(&basis, &index, &script), input);
    }

    #[test]
    fn gated_single_block_basis_still_matches() {
        // zsync uses sequential_matches=1 when the basis has only one block: a
        // lone block can never form a >= 2 run, so gating would demote an
        // otherwise-perfect single-block match to a literal and re-send the
        // whole file (zsync NEWS: the sequential_matches==1 false-negative that
        // wasted local source data). A single-block basis must therefore fall
        // back to the ungated scan and still Copy an identical block.
        const BLOCK_LEN: u32 = 512;
        let basis = pseudo_random(BLOCK_LEN as usize, 0x51ec_0001);
        let index = build_index_fixed(&basis, BLOCK_LEN);
        assert_eq!(index.block_count(), 1, "basis must be exactly one block");

        let script = DeltaGenerator::new()
            .with_consecutive_match_needed(2)
            .generate(&basis[..], &index)
            .expect("script");

        let copies = script
            .tokens()
            .iter()
            .filter(|t| matches!(t, DeltaToken::Copy { .. }))
            .count();
        assert_eq!(
            copies, 1,
            "a single identical block must be copied, not demoted to a literal"
        );
        assert_eq!(script.literal_bytes(), 0);
        assert_eq!(reconstruct(&basis, &index, &script), basis);
    }

    #[test]
    fn gated_one_full_block_plus_short_tail_still_matches_the_full_block() {
        // The real network case: a file of one full block plus a short trailing
        // block has block_count() == 2 but only ONE full-length block, so no
        // >= 2 run can form. Gating on block_count would demote the lone full
        // match to a literal and re-send the whole file; gating on
        // full_block_count() (mirroring zsync 0.7.2 hash.go, which only indexes
        // run-starts that have a follower) falls back to the ungated scan and
        // still Copies the full block.
        const BLOCK_LEN: u32 = 512;
        let basis = pseudo_random(BLOCK_LEN as usize + 200, 0x51ec_0002);
        let index = build_index_fixed(&basis, BLOCK_LEN);
        assert_eq!(index.block_count(), 2, "one full block plus a short tail");
        assert_eq!(index.full_block_count(), 1, "only one full-length block");

        let script = DeltaGenerator::new()
            .with_consecutive_match_needed(2)
            .generate(&basis[..], &index)
            .expect("script");

        let copied: usize = script
            .tokens()
            .iter()
            .filter_map(|t| match t {
                DeltaToken::Copy { len, .. } => Some(*len),
                DeltaToken::Literal(_) => None,
            })
            .sum();
        // The fallback is the ungated scan, which also takes the short final
        // block through its EOF tail probe (`match.c:267-278`), so the whole
        // basis is Copied: the full block plus the 200-byte tail.
        assert_eq!(
            copied,
            basis.len(),
            "the full block must be Copied, not demoted to a literal"
        );
        assert_eq!(reconstruct(&basis, &index, &script), basis);
    }

    #[test]
    fn gated_trusted_run_emits_exact_block_len_copy_tokens() {
        // Pins the exact Copy token stream for a trusted (>= 2) consecutive run.
        // The gated flush tracks basis indices and reconstructs each Copy length
        // from `block_len` instead of materializing (then discarding) every
        // block's source bytes; this golden locks that the emitted tokens - one
        // `block_len` Copy per basis block, in order - stay byte-identical to the
        // materialized baseline, so the wire output cannot silently drift.
        const BLOCK_LEN: u32 = 512;
        let basis = pseudo_random(4 * BLOCK_LEN as usize, 0x7eed_1234);
        let index = build_index_fixed(&basis, BLOCK_LEN);
        assert!(
            !index.has_duplicate_blocks(),
            "run indices are only deterministic on a duplicate-free basis"
        );
        let bl = index.block_length();
        let input = basis[..3 * bl].to_vec();

        let script = DeltaGenerator::new()
            .with_consecutive_match_needed(2)
            .generate(&input[..], &index)
            .expect("script");

        let expected = [
            DeltaToken::Copy { index: 0, len: bl },
            DeltaToken::Copy { index: 1, len: bl },
            DeltaToken::Copy { index: 2, len: bl },
        ];
        assert_eq!(
            script.tokens(),
            expected.as_slice(),
            "trusted run must emit one block_len Copy per basis block, in order"
        );
        assert_eq!(script.literal_bytes(), 0);
        assert_eq!(script.total_bytes(), input.len() as u64);
        assert_eq!(reconstruct(&basis, &index, &script), input);
    }

    #[test]
    fn gated_lone_match_is_demoted_to_literal() {
        // seq_matches=2: a single matching block flanked by non-matching data
        // has no matching neighbour, so it must NOT be emitted as a Copy - it is
        // demoted to a Literal and reconstruction stays byte-exact.
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let block_len = index.block_length();

        // The basis holds only 0..=250, so 0xFF never appears in it.
        let filler = vec![0xFFu8; block_len];
        let mut input = Vec::new();
        input.extend_from_slice(&filler);
        input.extend_from_slice(&basis[..block_len]); // exactly one basis block
        input.extend_from_slice(&filler);

        let generator = DeltaGenerator::new().with_consecutive_match_needed(2);
        let script = generator.generate(&input[..], &index).expect("script");

        let copies = script
            .tokens()
            .iter()
            .filter(|t| matches!(t, DeltaToken::Copy { .. }))
            .count();
        assert_eq!(copies, 0, "a lone match must be demoted to a literal");
        assert_eq!(reconstruct(&basis, &index, &script), input);
    }

    #[test]
    fn gated_default_needed_one_matches_ungated_output() {
        // Threshold 1 (default) must be byte-for-byte identical to the ungated
        // generate: the gated path is never entered.
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let block_len = index.block_length();
        let mut input = basis[..3 * block_len].to_vec();
        input.extend_from_slice(b"tail");

        let ungated = DeltaGenerator::new().generate(&input[..], &index).unwrap();
        let needed_one = DeltaGenerator::new()
            .with_consecutive_match_needed(1)
            .generate(&input[..], &index)
            .unwrap();

        assert_eq!(ungated.tokens().len(), needed_one.tokens().len());
        assert_eq!(ungated.total_bytes(), needed_one.total_bytes());
        assert_eq!(ungated.literal_bytes(), needed_one.literal_bytes());
    }

    #[test]
    fn gated_reconstructs_modified_source_byte_exact() {
        // Broad byte-exactness check for the gated scan over a mix of copies,
        // lone matches and literal regions.
        let basis = pseudo_random(512 * 1024, 0x00c0_ffee);
        let index = build_index(&basis);
        let block_len = index.block_length();

        let mut source = basis.clone();
        for off in [37usize, 5000, 100_000, source.len() - 40] {
            source[off] ^= 0xff;
        }
        // Splice a lone unmatched region and an isolated single basis block.
        let mut full = vec![0xFFu8; block_len + 13];
        full.extend_from_slice(&source);
        full.extend_from_slice(&basis[block_len..2 * block_len]);
        full.extend_from_slice(&vec![0xFEu8; block_len + 7]);

        let generator = DeltaGenerator::new().with_consecutive_match_needed(2);
        let script = generator.generate(&full[..], &index).expect("script");
        assert_eq!(reconstruct(&basis, &index, &script), full);
        assert_eq!(script.total_bytes(), full.len() as u64);
    }

    #[test]
    fn gated_empty_and_short_inputs() {
        let basis = vec![0u8; 4096];
        let index = build_index(&basis);
        let generator = DeltaGenerator::new().with_consecutive_match_needed(2);

        let empty = generator.generate(&[][..], &index).expect("empty");
        assert!(empty.tokens().is_empty());
        assert_eq!(empty.total_bytes(), 0);

        let short = generator.generate(&b"hi"[..], &index).expect("short");
        assert_eq!(reconstruct(&basis, &index, &short), b"hi");
    }

    #[test]
    fn block_skip_matched_path_is_o_blocks_not_o_bytes() {
        // ZSO-2 regression: after a confirmed block match the generator
        // advances the scan by a whole block (`offset += block_len` on the
        // matched path, generator.rs ~:391) instead of sliding one byte at a
        // time (`offset += 1` on the miss path, ~:253). A byte-for-byte copy
        // of a duplicate-free, block-aligned basis is therefore resolved with
        // O(file_len / block_len) block probes, never O(file_len) per-byte
        // probes.
        const BLOCK_LEN: u32 = 1024;
        const N_BLOCKS: usize = 64;

        let data = pseudo_random(N_BLOCKS * BLOCK_LEN as usize, 0x51ce_b100);
        let index = build_index_fixed(&data, BLOCK_LEN);
        // A deterministic per-block count requires a duplicate-free basis so
        // every source window resolves to exactly one basis block.
        assert!(
            !index.has_duplicate_blocks(),
            "random basis must be duplicate-free for a deterministic skip count",
        );
        let block_len = index.block_length();
        assert_eq!(
            block_len, BLOCK_LEN as usize,
            "layout must honor the block length"
        );
        let n_blocks = data.len() / block_len;
        assert_eq!(n_blocks, N_BLOCKS);
        assert_eq!(index.block_count(), N_BLOCKS);

        // The index owns the shared seq-match probe counters. Reset them, then
        // scan an exact copy of the basis.
        let counters = index.seq_match_counters();
        counters.reset();

        let generator = DeltaGenerator::new();
        let script = generator
            .generate(Cursor::new(&data[..]), &index)
            .expect("script");

        // A 100%-match, duplicate-free, block-aligned source coalesces into a
        // single fat Copy token spanning every basis block, with zero literals.
        // A matched path that slid by one byte would fall out of block
        // alignment and spill literals instead.
        assert_eq!(
            script.literal_bytes(),
            0,
            "a full copy must emit no literals"
        );
        assert_eq!(script.total_bytes(), data.len() as u64);
        assert_eq!(
            script.tokens().len(),
            1,
            "seq-match must coalesce the full run into a single Copy token",
        );
        match &script.tokens()[0] {
            DeltaToken::Copy { index: idx, len } => {
                assert_eq!(*idx, 0, "the coalesced run must start at basis block 0");
                assert_eq!(*len, data.len(), "the run must cover every basis block");
            }
            other @ DeltaToken::Literal(_) => {
                panic!("expected a single Copy token, got {other:?}")
            }
        }

        // Block-skip proof: the matched path takes the adjacency fast-path
        // exactly once per block transition - N-1 probes for N blocks, every
        // one a hit. This is the iteration count the spec pins: O(blocks), i.e.
        // `file_len / block_len - 1`, not O(bytes) = `file_len`. A broken skip
        // that slid by 1 on the matched path would never enter the bulk-refill
        // inner loop, recording ZERO seq-match probes (and spilling literals,
        // asserted above).
        let probes = counters.probes();
        let hits = counters.hits();
        assert_eq!(
            probes,
            (n_blocks - 1) as u64,
            "expected {} block probes (file_len/block_len - 1), got {probes}; \
             O(file_len)={} probes would mean a per-byte matched path",
            n_blocks - 1,
            data.len(),
        );
        assert_eq!(
            hits,
            (n_blocks - 1) as u64,
            "every adjacency probe must confirm through the seq-match fast path",
        );

        // The skipped-ahead script must still rebuild the source byte-for-byte.
        assert_eq!(reconstruct(&data, &index, &script), data);
    }

    #[test]
    fn has_duplicate_blocks_false_for_unique_content() {
        // A pseudo-random basis has (with overwhelming probability) no two
        // blocks with identical content, so the duplicate-free gate must open.
        let basis = pseudo_random(64 * 1024, 0x00d1_5715);
        let index = build_index(&basis);
        assert!(
            !index.has_duplicate_blocks(),
            "distinct random blocks must not be flagged as duplicates"
        );
    }

    #[test]
    fn has_duplicate_blocks_true_for_repeated_content() {
        // A constant-fill basis makes every full block content-identical
        // regardless of the layout's chosen block length, so the gate must
        // detect duplicates and force the parallel scan to fall back to the
        // sequential path.
        let basis = vec![0x42u8; 64 * 1024];
        let index = build_index(&basis);
        assert!(
            index.has_duplicate_blocks(),
            "repeated block content must be flagged as duplicate"
        );
    }

    /// Walks a script and reports whether every `Copy` reads a basis offset at
    /// or ahead of the running output cursor.
    ///
    /// This is exactly the invariant `--inplace` demands: the receiver reads the
    /// basis (the destination itself) while overwriting it, so a `Copy` that
    /// references a basis offset behind the write cursor would read a region it
    /// has already clobbered. A `false` here means the script would corrupt an
    /// in-place transfer.
    fn copies_are_monotonic(script: &DeltaScript, block_len: usize) -> bool {
        let mut cursor = 0u64;
        for token in script.tokens() {
            match token {
                DeltaToken::Copy { index, len } => {
                    if *index * (block_len as u64) < cursor {
                        return false;
                    }
                    cursor += *len as u64;
                }
                DeltaToken::Literal(bytes) => cursor += bytes.len() as u64,
            }
        }
        true
    }

    #[test]
    fn updating_basis_file_suppresses_backward_copy() {
        // Two distinct full blocks (sliced from one random stream so their
        // contents differ) so each matches its basis block uniquely.
        let block_len = 64u32;
        let bl = block_len as usize;
        let basis = pseudo_random(2 * bl, 0x5741_5000);
        let index = build_index_fixed(&basis, block_len);

        // Swap the two blocks: the second source half matches basis block 0,
        // whose offset (0) precedes the write cursor once block 1 is written.
        let mut source = basis[bl..].to_vec();
        source.extend_from_slice(&basis[..bl]);

        // Default (temp-file) transfer: the backward match is still a Copy, so
        // the guard leaves the ordinary scan byte-for-byte unchanged.
        let plain = DeltaGenerator::new()
            .generate(Cursor::new(&source[..]), &index)
            .expect("plain");
        assert!(
            !copies_are_monotonic(&plain, block_len as usize),
            "non-inplace scan must still emit the backward Copy"
        );
        assert_eq!(reconstruct(&basis, &index, &plain), source);

        // In-place transfer: the backward Copy is suppressed to a literal so the
        // receiver never seeks back into an already-overwritten basis region.
        let inplace = DeltaGenerator::new()
            .with_updating_basis_file(true)
            .generate(Cursor::new(&source[..]), &index)
            .expect("inplace");
        assert!(
            copies_are_monotonic(&inplace, block_len as usize),
            "inplace scan must never read behind the write cursor"
        );
        // The forward-safe block is still copied; only the backward one demotes.
        assert!(
            inplace
                .tokens()
                .iter()
                .any(|t| matches!(t, DeltaToken::Copy { index, .. } if *index == 1)),
            "the forward (same-or-ahead) block must still match as a Copy"
        );
        assert!(
            inplace
                .tokens()
                .iter()
                .any(|t| matches!(t, DeltaToken::Literal(_))),
            "the backward block must be demoted to a literal"
        );
        // Data is still transferred: reconstruction is byte-identical.
        assert_eq!(reconstruct(&basis, &index, &inplace), source);
    }

    #[test]
    fn updating_basis_file_guard_holds_in_gated_scan() {
        // Four distinct full blocks (sliced from one random stream); source runs
        // [B2,B3] then [B0,B1] so the second run references basis offsets behind
        // the write cursor.
        let block_len = 64u32;
        let bl = block_len as usize;
        let basis = pseudo_random(4 * bl, 0x4741_5444);
        let index = build_index_fixed(&basis, block_len);

        let mut source = basis[2 * bl..4 * bl].to_vec();
        source.extend_from_slice(&basis[0..2 * bl]);

        // Gated scan without the guard trusts the full consecutive run and emits
        // the backward blocks as Copies - unsafe for an in-place receiver.
        let unguarded = DeltaGenerator::new()
            .with_consecutive_match_needed(2)
            .generate(Cursor::new(&source[..]), &index)
            .expect("unguarded");
        assert!(
            !copies_are_monotonic(&unguarded, bl),
            "gated scan without the guard must emit the backward Copies"
        );
        assert_eq!(reconstruct(&basis, &index, &unguarded), source);

        // With the guard the backward run is suppressed to literals.
        let guarded = DeltaGenerator::new()
            .with_consecutive_match_needed(2)
            .with_updating_basis_file(true)
            .generate(Cursor::new(&source[..]), &index)
            .expect("guarded");
        assert!(
            copies_are_monotonic(&guarded, bl),
            "gated inplace scan must never read behind the write cursor"
        );
        assert_eq!(reconstruct(&basis, &index, &guarded), source);
    }

    #[test]
    fn updating_basis_file_forward_copies_unaffected() {
        // A source identical to the basis matches every block at its own offset
        // (all forward / same-offset), so the guard must suppress nothing and
        // leave the script identical to the unguarded scan.
        let basis: Vec<u8> = (0..10_000).map(|b| (b % 251) as u8).collect();
        let index = build_index(&basis);
        let source = basis.clone();

        let plain = DeltaGenerator::new()
            .generate(Cursor::new(&source[..]), &index)
            .expect("plain");
        let inplace = DeltaGenerator::new()
            .with_updating_basis_file(true)
            .generate(Cursor::new(&source[..]), &index)
            .expect("inplace");

        assert_eq!(plain.tokens(), inplace.tokens());
        assert!(copies_are_monotonic(&inplace, index.block_length()));
        assert_eq!(reconstruct(&basis, &index, &inplace), source);
    }

    /// The literal pieces the wire writer sends for `script`: each `Literal`
    /// token is cut at `CHUNK_SIZE` from its own start (token.c:316-330), and a
    /// `Copy` ends the run.
    fn wire_literal_runs(script: &DeltaScript<'_>) -> Vec<Vec<usize>> {
        let mut runs = vec![Vec::new()];
        for token in script.tokens() {
            match token {
                DeltaToken::Literal(bytes) => {
                    let pieces = runs.last_mut().expect("run");
                    pieces.extend(bytes.chunks(CHUNK_SIZE).map(<[u8]>::len));
                }
                DeltaToken::Copy { .. } => runs.push(Vec::new()),
            }
        }
        runs.retain(|run| !run.is_empty());
        runs
    }

    /// 7 matched blocks, a 100,500-byte literal run, then one more matched
    /// block: the shape of issue 8816 with a match after the run.
    fn literal_run_fixture() -> (Vec<u8>, Vec<u8>, DeltaSignatureIndex) {
        let basis = pseudo_random(200_000, 0x8816);
        let index = build_index_fixed(&basis, 700);
        let mut source = basis[..7 * 700].to_vec();
        source.extend_from_slice(&pseudo_random(100_500, 0x5eed));
        source.extend_from_slice(&basis[7 * 700..8 * 700]);
        (basis, source, index)
    }

    /// rsync 3.5.2 sends a long literal run as whole `CHUNK_SIZE` pieces from
    /// the previous match: its early flush sends exactly one chunk
    /// (match.c:427-428) and the run's tail goes out when the next match is
    /// found. Flushing the whole `blength + CHUNK_SIZE` backlog instead put a
    /// 700-byte piece after every chunk, 4 bytes of extra framing each.
    #[test]
    fn sequential_scan_sends_a_long_literal_run_in_whole_chunks() {
        let (basis, source, index) = literal_run_fixture();
        let script = DeltaGenerator::new()
            .generate(Cursor::new(&source[..]), &index)
            .expect("script");

        assert_eq!(
            wire_literal_runs(&script),
            vec![vec![CHUNK_SIZE, CHUNK_SIZE, CHUNK_SIZE, 2196]]
        );
        assert_eq!(script.literal_bytes(), 100_500);
        assert_eq!(reconstruct(&basis, &index, &script), source);
    }

    /// The parallel merge frames gap literals at the same boundaries as the
    /// sequential scan, so a striped send is byte-identical on the wire.
    #[test]
    fn striped_scan_frames_a_long_literal_run_like_the_sequential_scan() {
        let (basis, source, index) = literal_run_fixture();
        let generator = DeltaGenerator::new();
        assert!(generator.forced_stripe_count(source.len(), &index, 4) > 1);

        let sequential = generator
            .generate(Cursor::new(&source[..]), &index)
            .expect("sequential");
        let striped = generator
            .generate_chunked_forced(&source, &index, 4)
            .expect("striped")
            .0;

        assert_eq!(wire_literal_runs(&striped), wire_literal_runs(&sequential));
        assert_eq!(
            wire_literal_runs(&striped),
            vec![vec![CHUNK_SIZE, CHUNK_SIZE, CHUNK_SIZE, 2196]]
        );
        assert_eq!(reconstruct(&basis, &index, &striped), source);
    }

    /// A source whose every window weak-matches a basis block but fails the
    /// strong compare: each basis block is the all-`x` block with +1/-1 and
    /// -1/+1 byte pairs, which keeps both rolling sums.
    fn collision_fixture(len: usize, block_len: usize) -> (Vec<u8>, DeltaSignatureIndex) {
        let mut block = vec![b'x'; block_len];
        block[10] += 1;
        block[11] -= 1;
        block[20] -= 1;
        block[21] += 1;
        let basis: Vec<u8> = block.iter().copied().cycle().take(len).collect();
        let index = build_index_fixed(&basis, block_len as u32);
        (vec![b'x'; len], index)
    }

    /// After a collision skip the backlog jumps by `blength - 1` bytes, so
    /// match.c:427-428's early flush sends a chunk plus a short piece. These
    /// are the pieces rsync 3.5.2 wrote to a `--write-batch` file for this
    /// exact source and basis (420,000 bytes, 700-byte blocks). Flushing whole
    /// chunks instead sent 12 full chunks and one 26,784-byte piece.
    #[test]
    fn collision_skip_literals_follow_upstream_early_flush() {
        const LEN: usize = 420_000;
        let (source, index) = collision_fixture(LEN, 700);
        let script = DeltaGenerator::new()
            .with_source_len(LEN as u64)
            .generate(Cursor::new(&source[..]), &index)
            .expect("script");

        let mut expected = vec![CHUNK_SIZE, 134];
        for _ in 0..10 {
            expected.extend([CHUNK_SIZE, 132]);
        }
        expected.extend([CHUNK_SIZE, 25_330]);
        assert_eq!(wire_literal_runs(&script), vec![expected]);
        assert_eq!(script.literal_bytes(), LEN as u64);
    }

    /// match.c:427-428 stops flushing early once `end - offset <= CHUNK_SIZE`
    /// (`end = len + 1 - last block length`), so the final run carries the
    /// rest. Without a source length the scan cannot see `end` and keeps
    /// flushing, which moves the last cut.
    #[test]
    fn early_flush_stops_within_a_chunk_of_the_scan_end() {
        const LEN: usize = 70_000;
        let (source, index) = collision_fixture(LEN, 700);
        let with_len = DeltaGenerator::new()
            .with_source_len(LEN as u64)
            .generate(Cursor::new(&source[..]), &index)
            .expect("script");
        let without_len = DeltaGenerator::new()
            .generate(Cursor::new(&source[..]), &index)
            .expect("script");

        let pieces = wire_literal_runs(&with_len);
        assert_eq!(pieces.concat().iter().sum::<usize>(), LEN);
        assert_ne!(pieces, wire_literal_runs(&without_len));
    }

    #[test]
    fn flush_literal_backlog_keeps_one_block() {
        let block_len = 700;
        let mut tokens = Vec::new();
        let mut short = vec![1u8; block_len + CHUNK_SIZE - 1];
        assert_eq!(
            flush_literal_backlog(&mut short, &mut tokens, block_len, 0, None),
            0
        );
        assert!(tokens.is_empty());

        let mut pending = pseudo_random(block_len + CHUNK_SIZE + 132, 9);
        let original = pending.clone();
        let near_end = Some(CHUNK_SIZE as u64);
        assert_eq!(
            flush_literal_backlog(&mut pending, &mut tokens, block_len, 0, near_end),
            0
        );
        let far_end = Some(CHUNK_SIZE as u64 + 1);
        assert_eq!(
            flush_literal_backlog(&mut pending, &mut tokens, block_len, 0, far_end),
            (CHUNK_SIZE + 132) as u64
        );
        assert_eq!(pending, original[CHUNK_SIZE + 132..]);
        assert!(
            matches!(&tokens[..], [DeltaToken::Literal(bytes)] if bytes.as_ref() == &original[..CHUNK_SIZE + 132])
        );
    }

    #[test]
    fn flush_whole_chunks_keeps_the_partial_chunk_pending() {
        let mut pending = pseudo_random(2 * CHUNK_SIZE + 5, 7);
        let original = pending.clone();
        let mut tokens = Vec::new();

        assert_eq!(
            flush_whole_chunks(&mut pending, &mut tokens),
            2 * CHUNK_SIZE as u64
        );
        assert_eq!(pending, original[2 * CHUNK_SIZE..]);
        assert!(
            matches!(&tokens[..], [DeltaToken::Literal(bytes)] if bytes.as_ref() == &original[..2 * CHUNK_SIZE])
        );

        let mut short = vec![1u8; CHUNK_SIZE - 1];
        assert_eq!(flush_whole_chunks(&mut short, &mut tokens), 0);
        assert_eq!(short.len(), CHUNK_SIZE - 1);
        assert_eq!(tokens.len(), 1);
    }

    /// What the wire writer sends for one script element.
    #[derive(Debug, PartialEq, Eq)]
    enum WirePiece {
        /// One literal length word and its data (token.c:316-330).
        Literal(usize),
        /// One block-match token.
        Block(u64),
    }

    /// The pieces the wire writer sends for `script`: each `Literal` token is
    /// cut at `CHUNK_SIZE` from its own start, each `Copy` covers whole blocks.
    fn wire_pieces(script: &DeltaScript<'_>, block_len: usize) -> Vec<WirePiece> {
        let mut pieces = Vec::new();
        for token in script.tokens() {
            match token {
                DeltaToken::Literal(bytes) => pieces.extend(
                    bytes
                        .chunks(CHUNK_SIZE)
                        .map(|chunk| WirePiece::Literal(chunk.len())),
                ),
                DeltaToken::Copy { index, len } => {
                    let blocks = (*len / block_len) as u64;
                    pieces.extend((*index..*index + blocks).map(WirePiece::Block));
                }
            }
        }
        pieces
    }

    /// One stretch of a generated source file.
    #[derive(Clone, Debug)]
    enum Segment {
        /// A copy of basis block `n`.
        Block(usize),
        /// `n` bytes the basis does not contain.
        Literal(usize),
    }

    /// rsync 3.5.2's framing as a direct model: every literal piece is
    /// `min(CHUNK_SIZE, remaining)` bytes counted from the end of the previous
    /// match (match.c:427-428 sends exactly one chunk early, token.c:316-330
    /// cuts the rest), and every matched block is one token.
    fn model_pieces(segments: &[Segment]) -> Vec<WirePiece> {
        let mut pieces = Vec::new();
        let mut run = 0usize;
        let close_run = |run: &mut usize, pieces: &mut Vec<WirePiece>| {
            while *run > 0 {
                let piece = (*run).min(CHUNK_SIZE);
                pieces.push(WirePiece::Literal(piece));
                *run -= piece;
            }
        };
        for segment in segments {
            match *segment {
                Segment::Literal(len) => run += len,
                Segment::Block(index) => {
                    close_run(&mut run, &mut pieces);
                    pieces.push(WirePiece::Block(index as u64));
                }
            }
        }
        close_run(&mut run, &mut pieces);
        pieces
    }

    fn segment_strategy(blocks: usize) -> impl Strategy<Value = Segment> {
        prop_oneof![
            (0..blocks).prop_map(Segment::Block),
            (1usize..=3 * CHUNK_SIZE + 1_000).prop_map(Segment::Literal),
        ]
    }

    fn literal_framing_case() -> impl Strategy<Value = (usize, usize, Vec<Segment>, u64, usize)> {
        (300usize..=2_000, 4usize..=12).prop_flat_map(|(block_len, blocks)| {
            (
                Just(block_len),
                Just(blocks),
                prop::collection::vec(segment_strategy(blocks), 1..=10),
                any::<u64>(),
                2usize..=4,
            )
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Without collision skips, match.c:427-428 flushes exactly one chunk
        /// at a time, so every piece is cut at `CHUNK_SIZE` from the previous
        /// match. For any block length, file shape and stripe count, the
        /// sequential and striped scans send exactly those pieces and rebuild
        /// the file.
        #[test]
        fn literal_pieces_follow_upstream_chunk_grid(
            (block_len, blocks, segments, seed, stripes) in literal_framing_case()
        ) {
            let basis = pseudo_random(block_len * blocks, seed);
            let index = build_index_fixed(&basis, block_len as u32);
            let mut source = Vec::new();
            for (n, segment) in segments.iter().enumerate() {
                match *segment {
                    Segment::Block(b) => {
                        source.extend_from_slice(&basis[b * block_len..(b + 1) * block_len]);
                    }
                    Segment::Literal(len) => {
                        source.extend(pseudo_random(len, seed ^ (n as u64 + 1).wrapping_mul(0x9e37)));
                    }
                }
            }
            let generator = DeltaGenerator::new();
            let sequential = generator
                .generate(Cursor::new(&source[..]), &index)
                .expect("sequential");
            let striped = generator
                .generate_chunked_forced(&source, &index, stripes)
                .expect("striped")
                .0;

            let expected = model_pieces(&segments);
            prop_assert_eq!(&wire_pieces(&sequential, block_len), &expected);
            prop_assert_eq!(&wire_pieces(&striped, block_len), &expected);
            prop_assert_eq!(reconstruct(&basis, &index, &sequential), source.clone());
            prop_assert_eq!(reconstruct(&basis, &index, &striped), source);
        }
    }
}
