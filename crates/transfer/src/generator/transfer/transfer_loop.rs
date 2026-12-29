//! Main NDX-driven file transfer loop for the generator role.
//!
//! Contains `run_transfer_loop` which processes per-file NDX requests from the
//! receiver, generates deltas, and streams data over the wire across phases.
//!
//! # Upstream Reference
//!
//! - `sender.c:send_files()` - Main transfer loop (lines 210-462)

use std::io::{self, Read, Write};
use std::path::Path;

use logging::{debug_log, info_log};
use protocol::codec::{MonotonicNdxWriter, NDX_DEL_STATS, NDX_DONE, NdxCodec, create_ndx_codec};
use protocol::stats::DeleteStats;

use super::super::context::{OpenedSource, note_opened_source};
use super::super::delta::{
    ScanSource, create_token_encoder, poison_file_checksum, script_to_wire_delta,
    stream_append_transfer, stream_whole_file_transfer, whole_stream_compression_level,
    write_delta_with_inline_checksum,
};
use super::super::item_flags::ItemFlags;
use super::super::protocol_io::NdxAttrs;
use super::super::segments::{MAX_FILECNT_LOOKAHEAD, MIN_FILECNT_LOOKAHEAD};
use super::super::source_prefetch::{RequestShape, SourcePrefetcher, prefetched_reader};
use super::super::{
    GeneratorContext, SegmentScheduler, SenderFstatError, TransferLoopResult, is_early_close_error,
};
use crate::adaptive_buffer::adaptive_buffer_size;
use crate::delta_config::DeltaGeneratorConfig;
use crate::iobuf::IoBuf;
use crate::reader::BufferedInputHint;
use crate::receiver::SumHead;
use crate::writer::{BatchRoute, MsgInfoSender};

/// Scoped view of the sender's transfer stream, upstream's `f_xfer`.
///
/// upstream `sender.c:560` picks the destination of a file's sum head, tokens
/// and trailing file checksum once per `send_files()` run:
///
/// ```c
/// int f_xfer = write_batch < 0 ? batch_fd : f_out;
/// ```
///
/// Under `--only-write-batch` that stream goes into the batch file *instead of*
/// the wire, which is what lets the remote receiver run with `dry_run = 1`
/// (`main.c:2083`) and never read a byte of delta. The NDX+attrs header
/// (`sender.c:865`) always stays on the wire, so the divert is scoped to the
/// payload and reverted on drop. Under `--write-batch` (or with no batch at
/// all) the route is unchanged and the recorder keeps teeing (`io.c:2455`).
struct XferSink<'w, W: Write + MsgInfoSender + ?Sized> {
    writer: &'w mut W,
    diverted: bool,
}

impl<'w, W: Write + MsgInfoSender + ?Sized> XferSink<'w, W> {
    /// Borrows `writer`, diverting it into the batch when `divert` is set.
    fn new(writer: &'w mut W, divert: bool) -> Self {
        if divert {
            writer.set_batch_route(BatchRoute::Divert);
        }
        Self {
            writer,
            diverted: divert,
        }
    }
}

impl<W: Write + MsgInfoSender + ?Sized> Write for XferSink<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        self.writer.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl<W: Write + MsgInfoSender + ?Sized> Drop for XferSink<'_, W> {
    fn drop(&mut self) {
        if self.diverted {
            self.writer.set_batch_route(BatchRoute::Tee);
        }
    }
}

/// Narrows a payload byte count to the part that actually reached the wire.
///
/// upstream: `io.c:2651-2654` - a `write_buf()` aimed at `batch_fd` takes the
/// `safe_write()` shortcut and returns before `total_data_written += len`, so
/// bytes diverted into the batch never count towards "sent N bytes".
const fn sent_bytes(counted: u64, diverted: bool) -> u64 {
    if diverted { 0 } else { counted }
}

/// Whether `error` is a tagged [`protocol::ProtocolViolation`] - an abort that
/// upstream maps to `exit_cleanup(RERR_PROTOCOL)` - rather than an ordinary
/// per-file open failure that the sender records with `MSG_NO_SEND` and skips.
///
/// Used to route the device-guard abort (`sender.c:422-424`) surfaced by
/// [`GeneratorContext::open_source_unbuffered`] to a fatal return instead of
/// [`GeneratorContext::record_open_failure`].
fn is_protocol_violation(error: &io::Error) -> bool {
    error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::ProtocolViolation,
        >,
    )
}

/// Whether `error` is a tagged [`SenderFstatError`] - a failed `fstat(2)` on the
/// just-opened source fd that upstream aborts with `exit_cleanup(RERR_FILEIO)` -
/// rather than an ordinary per-file open failure the sender records with
/// `MSG_NO_SEND` and skips.
///
/// Used to route the fstat abort surfaced by
/// [`GeneratorContext::open_source_unbuffered`] to a fatal return (mapping to
/// `RERR_FILEIO`, exit 11) instead of [`GeneratorContext::record_open_failure`].
///
/// upstream: `sender.c` `do_fstat` - `if (do_fstat(fd, &st) != 0) { ...
/// exit_cleanup(RERR_FILEIO); }`.
fn is_sender_fstat_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            SenderFstatError,
        >,
    )
}

/// Minimum source size before the opt-in parallel delta scan is considered.
///
/// Below this a single core already scans the file faster than the rayon
/// task-spawn and result-concat overhead would allow, so the gate keeps the
/// sequential streaming path. Matches the "large single file" motivation
/// (e.g. a 50 GB file with a large block size pinning one core).
const PARALLEL_DELTA_MIN_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Minimum bytes per parallel range, mirroring the matching crate's internal
/// `MIN_PARALLEL_CHUNK_BYTES` floor. The effective floor is the larger of this
/// and 64 basis blocks; a source must hold at least two such ranges to split.
const PARALLEL_DELTA_MIN_CHUNK_BYTES: u64 = 1024 * 1024;

/// Upper bound on parallel ranges, matching
/// `rayon::current_num_threads().min(8)` from the design.
const PARALLEL_DELTA_MAX_CHUNKS: usize = 8;

/// Decides whether the opt-in parallel delta scan should engage for a file.
///
/// Requires more than one worker, a source at least
/// [`PARALLEL_DELTA_MIN_FILE_BYTES`] large, and room for at least two ranges of
/// the effective minimum chunk size (the larger of
/// [`PARALLEL_DELTA_MIN_CHUNK_BYTES`] and 64 basis blocks). The duplicate-free
/// eligibility check is applied later, once the signature index is built, so
/// this gate is purely about size and available parallelism.
fn should_parallel_delta(file_size: u64, block_length: u32, cores: usize) -> bool {
    if cores <= 1 || file_size < PARALLEL_DELTA_MIN_FILE_BYTES {
        return false;
    }
    let effective_min_chunk = PARALLEL_DELTA_MIN_CHUNK_BYTES
        .max(u64::from(block_length).saturating_mul(64))
        .max(1);
    file_size / effective_min_chunk >= 2
}

/// Formats the sender-side re-lstat/remove failure diagnostic.
///
/// Mirrors upstream `sender.c:474`
/// `rsyserr(FERROR_XFER, errno, "sender failed to %s %s", failed_op, fname)`:
/// the path is emitted with a bare `%s`, never `full_fname()`, so it carries no
/// surrounding quotes.
fn sender_op_failure(op: &str, path: &Path, error: &io::Error) -> String {
    format!(
        "rsync: [sender] sender failed to {} {}: {}",
        op,
        path.display(),
        engine::local_copy::upstream_io_error(error),
    )
}

/// What a `--remove-source-files` removal attempt owes its caller: the
/// `io_error` bits to accumulate, and the `FERROR_XFER` diagnostic to report.
///
/// The two travel together because upstream produces them together: every
/// failing arm of `successful_send()` ends at `rsyserr(FERROR_XFER, ...)` /
/// `rprintf(FERROR_XFER, ...)`, and it is that log code - not an `io_error`
/// bit - that upstream turns into the exit status. `rwrite()` sets
/// `got_xfer_error = 1` on `FERROR_XFER`, and on a server it *also* forwards
/// the text to the client as `MSG_ERROR_XFER`, which sets `got_xfer_error` over
/// there too; `exit_cleanup()` then lifts a zero exit to `RERR_PARTIAL` (23).
/// `successful_send()` sets no `io_error` bit at all, so a sender that only
/// records bits leaves a pulling client at exit 0.
///
/// The `io_error` bit is kept as well because oc's client-side sender drains it
/// into its own exit code; it is redundant with the diagnostic, never a
/// substitute for it.
///
/// # Upstream Reference
///
/// - `sender.c:470-477` - the shared `failed:` label
/// - `log.c:606-607` - `case FERROR_XFER: got_xfer_error = 1;`
/// - `log.c:626-636` - `am_server` forwards it as `MSG_ERROR_XFER`
/// - `cleanup.c:236-237` - `got_xfer_error` -> `RERR_PARTIAL`
#[must_use]
pub(crate) struct SourceRemovalOutcome {
    /// `io_error` bits to OR into the transfer's accumulated state.
    pub(crate) io_error: i32,
    /// Upstream's `FERROR_XFER` text, newline-terminated, when the removal
    /// failed or a guard refused it.
    pub(crate) error_xfer: Option<String>,
}

impl SourceRemovalOutcome {
    /// The removal succeeded, was not requested, or hit upstream's benign
    /// `ENOENT` "already removed" arm.
    const fn clean() -> Self {
        Self {
            io_error: 0,
            error_xfer: None,
        }
    }

    /// The removal failed or a guard refused it: upstream reports `text` at
    /// `FERROR_XFER` and finishes `RERR_PARTIAL` (23).
    fn error_xfer(text: String) -> Self {
        Self {
            io_error: super::super::io_error_flags::IOERR_GENERAL,
            error_xfer: Some(text),
        }
    }
}

/// What [`GeneratorContext::write_ndx_attrs_and_sum_head`] needs to answer
/// a generator xattr request inside `write_ndx_and_attrs()`.
struct XattrAnswer<'a> {
    lists: &'a mut protocol::flist::FileListWriter,
    request: Option<super::super::protocol_io::XattrRequest>,
    ndx: usize,
}

impl GeneratorContext {
    /// Writes one file's NDX + iflags (+ optional xattr response) header and the
    /// sum head that follows it.
    ///
    /// The two go to different destinations under `--only-write-batch`: the
    /// header is what the receiver still reads (`receiver.c:874-884` logs the
    /// item and moves on), while the sum head opens the payload stream and
    /// therefore belongs to the batch. `divert` selects that split; when it is
    /// `false` both land on the wire exactly as before.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:483-500` - `write_ndx_and_attrs()` body (calls
    ///   `send_xattr_request(fname, file, f_out)` when ITEM_REPORT_XATTR set)
    /// - `sender.c:865-866` - `write_ndx_and_attrs(f_out, ...)` followed by
    ///   `write_sum_head(f_xfer, s)`
    fn write_ndx_attrs_and_sum_head<W: Write>(
        &mut self,
        writer: &mut crate::writer::ServerWriter<W>,
        ndx_codec: &mut impl NdxCodec,
        attrs: &NdxAttrs<'_>,
        sum_head: &SumHead,
        xattr: XattrAnswer<'_>,
        divert: bool,
    ) -> io::Result<()> {
        self.write_ndx_and_iflags(writer, ndx_codec, attrs)?;
        self.send_xattr_response(writer, xattr.lists, xattr.request, xattr.ndx)?;
        sum_head.write(&mut XferSink::new(writer, divert))
    }

    /// Dispatches queued INC_RECURSE sub-lists until the receiver has at least
    /// `MIN_FILECNT_LOOKAHEAD` entries queued ahead of the list it is working
    /// through.
    ///
    /// Upstream calls `send_extra_file_list(f_out, MIN_FILECNT_LOOKAHEAD)` from
    /// two points in the send loop (`sender.c:573` and `sender.c:607`); this is
    /// that one function, so both call sites share a single expression of the
    /// rule. The loop condition lives in [`SegmentScheduler::next_to_send`],
    /// which folds each dispatch into the backlog before returning - so, like
    /// upstream's `while (file_total - file_old_total < at_least)`, the test is
    /// re-evaluated on every iteration and stops the burst as soon as enough
    /// entries are queued.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:2739-2752` - `send_extra_file_list()` loop head
    /// - `sender.c:573,607` - the two call sites this method serves
    fn send_extra_file_lists<W: Write>(
        &mut self,
        writer: &mut super::super::super::writer::ServerWriter<W>,
        scheduler: &mut SegmentScheduler,
        flist_writer: &mut protocol::flist::FileListWriter,
        ndx_codec: &mut MonotonicNdxWriter,
        flist_done_remaining: &mut usize,
    ) -> io::Result<()> {
        // upstream: flist.c:2729 - each send_extra_file_list() call takes a
        // fresh io_error baseline for its sub-list trailers.
        self.incremental.sublist_io_error_base = self.io_error;
        loop {
            // Under the lazy producer segments are not pre-built. Scan
            // the next directory just before the scheduler would dispatch, so
            // the same `next_to_send` throttle sees a queued segment. One
            // directory per dispatched sub-list, never ahead of the floor.
            self.refill_lazy_scheduler(&mut *writer, scheduler, MIN_FILECNT_LOOKAHEAD)?;
            let Some(seg) = scheduler.next_to_send() else {
                break;
            };
            self.encode_and_send_segment(&mut *writer, seg, flist_writer, ndx_codec.inner_mut())?;
            *flist_done_remaining += 1;
        }
        Ok(())
    }

    /// Scans one directory into a queued sub-list when the lazy producer
    /// is active and the scheduler is about to run dry under `ceiling`.
    ///
    /// A no-op on the eager path (segments are pre-built) and whenever a queued
    /// segment already awaits dispatch or the backlog has reached `ceiling`, so
    /// exactly one directory is scanned per sub-list the throttle admits -
    /// upstream's `send1extra()` producing one directory per loop turn
    /// (`flist.c:2755`).
    ///
    /// A refusal the scan queued (an `opendir` failure, a vanished
    /// directory) goes out before the sub-list it belongs to: upstream's
    /// `send_directory()` reports it through `rsyserr()` as it scans
    /// (`flist.c:2462`), ahead of the sub-list `send1extra()` then writes.
    fn refill_lazy_scheduler<W: Write>(
        &mut self,
        writer: &mut super::super::super::writer::ServerWriter<W>,
        scheduler: &mut SegmentScheduler,
        ceiling: usize,
    ) -> io::Result<()> {
        if !self.lazy_producer_active
            || scheduler.has_pending_dispatch()
            || scheduler.lookahead_total() >= ceiling
        {
            return Ok(());
        }
        if let Some(seg) = self.produce_next_lazy_segment()? {
            scheduler.push_segment(seg);
        }
        self.flush_flist_diagnostics(writer)
    }

    /// Emits `NDX_FLIST_EOF` once the scheduler has handed out every sub-list.
    ///
    /// Must run at every point inside the send loop that can exhaust the
    /// scheduler, not just after the floor top-up: the receiver will not send
    /// its final `NDX_DONE` until it has seen `NDX_FLIST_EOF`, so a dispatch
    /// that empties the queue and then parks on a read would deadlock.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:3194-3195` - `write_ndx(f, NDX_FLIST_EOF); flist_eof = 1`
    fn send_flist_eof_if_exhausted<W: Write>(
        &mut self,
        writer: &mut W,
        scheduler: &SegmentScheduler,
        ndx_codec: &mut protocol::codec::NdxCodecEnum,
    ) -> io::Result<()> {
        // The scheduler being drained is necessary but not sufficient
        // under the lazy producer - unscanned directories still remain in the
        // tree. `lazy_scan_exhausted` is always true on the eager path, so this
        // keeps upstream's single condition there and adds only the tree check
        // when producing on demand.
        if !self.incremental.flist_eof_sent
            && scheduler.is_exhausted()
            && self.lazy_scan_exhausted()
        {
            self.send_flist_eof(writer, ndx_codec)?;
        }
        Ok(())
    }

    /// Queues one further sub-list at the moment the sender is about to block
    /// for receiver input, growing the lookahead window past
    /// `MIN_FILECNT_LOOKAHEAD` towards `MAX_FILECNT_LOOKAHEAD`.
    ///
    /// [`Self::send_extra_file_lists`] only tops the backlog *up to* the floor,
    /// which leaves the window pinned there for the whole transfer. Upstream
    /// does not stop at the floor: while the backlog is under the ceiling it
    /// polls with a zero timeout (`io.c:903-910`), and on a poll that finds no
    /// input ready it sends exactly one more sub-list (`io.c:931`,
    /// `at_least = -1` resolving to `backlog + 1` at `flist.c:2735`). oc has no
    /// poll loop, but `has_buffered_input()` marks the same instant - the read
    /// that is genuinely about to block - so the top-up hangs off that instead.
    ///
    /// One segment per idle turn, matching upstream's `backlog + 1`: this is a
    /// use of time the sender was going to spend waiting, not a spin. The
    /// caller is already committed to blocking on the receiver immediately
    /// afterwards, so nothing here polls, retries, or busy-waits.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:903-910` - the `MAX_FILECNT_LOOKAHEAD` ceiling on this path
    /// - `io.c:927-933` - the idle poll result that triggers the top-up
    fn grow_lookahead_while_idle<W: Write>(
        &mut self,
        writer: &mut super::super::super::writer::ServerWriter<W>,
        scheduler: &mut SegmentScheduler,
        flist_writer: &mut protocol::flist::FileListWriter,
        ndx_codec: &mut MonotonicNdxWriter,
        flist_done_remaining: &mut usize,
    ) -> io::Result<()> {
        // upstream: flist.c:2729 - the idle call is its own round.
        self.incremental.sublist_io_error_base = self.io_error;
        // Scan one directory ahead of the ceiling before growing, so the
        // idle-time top-up has a queued segment to dispatch. Bounded by
        // `MAX_FILECNT_LOOKAHEAD` exactly as `next_when_idle`.
        self.refill_lazy_scheduler(&mut *writer, scheduler, MAX_FILECNT_LOOKAHEAD)?;
        if let Some(seg) = scheduler.next_when_idle() {
            self.encode_and_send_segment(&mut *writer, seg, flist_writer, ndx_codec.inner_mut())?;
            *flist_done_remaining += 1;
        }
        Ok(())
    }

    /// Reports the cumulative `total:` match counters once per sender run,
    /// gated on `DEBUG_GTE(DELTASUM, 1)` (first active at `-vv`).
    ///
    /// A client-side sender (push) prints the line locally; a server-side
    /// sender frames it as `MSG_INFO` so the far-end client renders it and
    /// counts its bytes - the same split as the generator's
    /// delta-transmission notice.
    ///
    /// # Upstream Reference
    ///
    /// - `match.c:539-547` - `match_report()`: the `DEBUG_GTE(DELTASUM, 1)`
    ///   gate and the format text
    /// - `sender.c:916` - called once after `send_files()` finishes
    /// - `log.c:599-615` - `rwrite()` under `am_server` frames FINFO as
    ///   `MSG_INFO` instead of writing it locally
    pub(in crate::generator) fn emit_match_totals_report<
        W: crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        writer: &mut W,
        counters: &matching::ScanCounters,
        literal_data: u64,
    ) {
        if self.config.connection.client_mode {
            matching::trace_deltasum::trace_match_totals(
                counters.matches,
                counters.hash_hits,
                counters.false_alarms,
                literal_data,
            );
        } else if logging::debug_gte(logging::DebugFlag::Deltasum, 1) {
            let line = matching::trace_deltasum::match_totals_line(
                counters.matches,
                counters.hash_hits,
                counters.false_alarms,
                literal_data,
            );
            let _ = writer.send_msg_info(format!("{line}\n").as_bytes());
        }
    }

    /// Runs the main file transfer loop, reading NDX requests from receiver.
    ///
    /// This method processes file transfer requests in phases until all phases complete.
    /// For each file index received, it reads signatures, generates deltas, and sends data.
    ///
    /// # Upstream Reference
    ///
    /// - `sender.c:send_files()` - Main send loop (lines 210-462)
    /// - `io.c:read_ndx/write_ndx` - NDX protocol encoding
    pub(super) fn run_transfer_loop<R: Read + BufferedInputHint, W: Write>(
        &mut self,
        io: &mut IoBuf<R, W>,
        progress: &mut Option<&mut dyn super::super::super::TransferProgressCallback>,
        itemize: &mut Option<&mut dyn super::super::super::ItemizeCallback>,
    ) -> io::Result<TransferLoopResult> {
        use super::super::super::shared::TransferDeadline;
        use super::super::delta::updating_basis_file;
        use super::super::delta_context::SenderDeltaContext;
        use super::super::protocol_io::{refuse_sum_allocation, signature_read_lull_mod};

        // upstream: sender.c:562-563 - rprintf(FINFO, "send_files starting\n")
        debug_log!(Send, 1, "send_files starting");

        // upstream: sender.c:561 - int save_io_error = io_error;
        // Baseline io_error already conveyed with the file list. Any bits set
        // beyond this during the send loop (vanished/unreadable source files)
        // must be reported to the receiver so its exit code reflects them.
        let save_io_error = self.io_error;

        // Phase handling: upstream sender.c line 224: max_phase = protocol_version >= 29 ? 2 : 1
        let mut phase: i32 = 0;
        let max_phase: i32 = if self.protocol.supports_iflags() {
            2
        } else {
            1
        };

        let deadline = self.config.stop_at.map(TransferDeadline::from_system_time);

        let mut files_transferred = 0;
        // upstream: sender.c:695 - stats.total_transferred_size += F_LENGTH(file),
        // accumulated at the same point as xferred_files (dry-run included, since
        // the increment precedes the `if (!do_xfers)` continue at sender.c:698).
        let mut transferred_file_size = 0u64;
        // upstream: sender.c:671-687,495 - FLAG_FILE_SENT per file. A resend of
        // an already-sent entry (the redo pass) is a full-content transfer, not
        // another append delta, so track which entries have been sent once.
        let mut sent_files = SentFileTracker::default();
        let mut bytes_sent = 0u64;
        // upstream: match.c:531-534 - total_matches / total_hash_hits /
        // total_false_alarms accumulate across every file, and match_report()
        // (match.c:538-546) prints them once after send_files() returns
        // (sender.c:916).
        let mut run_scan_counters = matching::ScanCounters::default();
        // upstream: match.c stats.matched_data / stats.literal_data accumulated
        // per token as the sender emits the delta stream.
        let mut matched_data = 0u64;
        let mut literal_data = 0u64;
        // upstream: sender.c:646-659,684-685 - the sender reconstructs
        // stats.created_* from the ITEM_IS_NEW iflags the receiver's generator
        // sends per file, keyed by the entry's mode. Never crosses the wire.
        let mut created_stats = protocol::stats::CreatedStats::new();
        // upstream: io.c IO_BUFFER_SIZE (32KB)
        let mut stream_buf = Vec::with_capacity(32 * 1024);
        // upstream: match.c:78-96 - the delta scan's buffers and hash index
        // persist across files; each file resets and refills them.
        let mut delta_ctx = SenderDeltaContext::default();

        // upstream: token.c creates a single compression context for the entire
        // transfer session. For zstd, the CCtx must persist across file boundaries
        // (one continuous stream). Create once here, reuse across all files.
        let negotiated_compression = self.negotiated_algorithms.map(|n| n.compression);
        let compression_threads = self.config.connection.compression_threads;
        // upstream: token.c inits the compressor with do_compression_level (the
        // negotiated --compress-level). Absent an explicit level, each codec
        // substitutes its own default via CompressionLevel::Default.
        let configured_level = self
            .config
            .connection
            .compression_level
            .unwrap_or(compress::zlib::CompressionLevel::Default);
        // upstream: token.c:213-218 - a daemon module's `dont compress = *`
        // stores the whole zlib stream (level 0); zstd/lz4 are unaffected.
        let dont_compress_match_all = self.config.connection.dont_compress_match_all;
        let mut token_encoder = negotiated_compression
            .map(|algo| {
                let level =
                    whole_stream_compression_level(dont_compress_match_all, algo, configured_level);
                create_token_encoder(
                    algo,
                    level,
                    compression_threads,
                    u32::from(self.protocol.as_u8()),
                )
            })
            .transpose()?
            .flatten();

        // upstream: token.c:1067 send_token() / token.c:1099 recv_token() dispatch
        // purely on the global `do_compression` codec, and token.c:232
        // set_compression()'s per-file suffix lookup is compiled out under `#if 0`
        // ("No compression algorithms currently allow mid-stream changing of the
        // level."). So once a codec is negotiated (`-z`), EVERY file is framed with
        // that codec on the wire; `--skip-compress`/`dont compress` suffix lists
        // never switch framing per file. A bare `*` is the only live effect and is
        // handled session-wide above via `dont_compress_match_all` (whole zlib
        // stream stored at level 0, still deflated framing). The framing decision is
        // therefore one session-level constant, not a per-file boolean.
        let use_compression = token_encoder.is_some();

        // upstream: sender.c:560 - `int f_xfer = write_batch < 0 ? batch_fd :
        // f_out`. Under `--only-write-batch` the sum head, tokens and file
        // checksum are recorded into the batch INSTEAD of being sent, so the
        // remote receiver - which server_options() put into `dry_run` via the
        // `--only-write-batch=X` placeholder (options.c:3414, main.c:2083) and
        // which therefore reads no payload (receiver.c:874-884) - never has an
        // unread stream backing up behind it. Constant for the whole run,
        // exactly like upstream's single `f_xfer` binding.
        let divert_xfer = self.config.flags.only_write_batch;

        // upstream: io.c:2417-2418 - separate read/write NDX state
        let mut ndx_read_codec = create_ndx_codec(self.protocol.as_u8());
        let mut ndx_write_codec = MonotonicNdxWriter::new(self.protocol.as_u8());

        // INC_RECURSE: create scheduler and wire encoding state for lazy sub-list sending.
        // upstream: sender.c:573,607 - interleaves sub-list sending with file transfers.
        let inc_recurse = self.inc_recurse();
        let mut scheduler =
            SegmentScheduler::new(std::mem::take(&mut self.incremental.pending_segments));
        let mut flist_writer = self
            .incremental
            .flist_writer_cache
            .take()
            .unwrap_or_else(|| self.build_flist_writer());
        // INC_RECURSE sub-list NDX writes (NDX_FLIST_OFFSET headers,
        // NDX_FLIST_EOF) MUST share the same wire diff-state as the
        // file-transfer / goodbye writes. Upstream io.c::write_ndx keeps a
        // single connection-wide prev_positive/prev_negative; a separate codec
        // instance for sub-lists would diff-encode negative offsets against an
        // independent prev_negative, desyncing the receiver's unified read
        // state. Route sub-list writes through ndx_write_codec.inner_mut().
        // upstream: sender.c:587-595 - tracks remaining flist-free NDX_DONEs.
        // With INC_RECURSE, the client sends one NDX_DONE per completed flist
        // (initial + sub-lists). The sender echoes these without phase change
        // until all flists are freed, then falls through to the normal phase
        // transition. This counter tracks how many flist-free echoes remain.
        let mut flist_done_remaining: usize = 0;

        // upstream: sender.c - dry-run skips data transfer; daemon may close early
        let tolerant = self.config.flags.dry_run;

        // Read-ahead of whole-file requests already buffered on the wire: their
        // sources are opened and read in io_uring batches (see
        // `source_prefetch`). Off wherever this loop would not read a whole
        // source per request (dry run, append) and below protocol 30, whose
        // keep-alive frame the look-ahead does not decode.
        let mut prefetcher = SourcePrefetcher::new(
            self.protocol.as_u8() >= 30
                && !self.config.flags.dry_run
                && !self.config.flags.append
                && self.config.write.io_uring_policy != fast_io::IoUringPolicy::Disabled
                && fast_io::is_io_uring_available(),
        );
        let request_shape = RequestShape {
            protocol: self.protocol.as_u8(),
            xfer_sum_len: self.get_checksum_algorithm().digest_len() as u32,
            xattrs: self.config.flags.xattrs,
        };

        loop {
            // upstream: io.c:807 - the sender's I/O loop acts on
            // got_kill_signal only at a frame boundary. Checking before the
            // next NDX read means a shutdown never truncates a delta already
            // being written to the wire.
            crate::shared::check_shutdown()?;
            self.remove_confirmed_sources(io)?;
            // upstream: sender.c:573 - send extra file lists at top of loop
            if inc_recurse {
                self.send_extra_file_lists(
                    io.output(),
                    &mut scheduler,
                    &mut flist_writer,
                    &mut ndx_write_codec,
                    &mut flist_done_remaining,
                )?;

                self.send_flist_eof_if_exhausted(
                    io.output(),
                    &scheduler,
                    ndx_write_codec.inner_mut(),
                )?;
            }

            // upstream: io.c:697-781 perform_io() flushes buffered output only
            // while genuinely waiting for input via select(); when the next
            // request is already buffered (iobuf.in.len >= needed, io.c:700) it
            // returns immediately without draining output. Our Read/Write traits
            // are independent, so we mirror that: flush before a read that would
            // actually block (no demuxed request buffered), but skip it while
            // more requests remain in the reader's frame buffer. Skipping is
            // deadlock-safe precisely because a buffered read cannot block, and
            // it lets the writer coalesce per-file deltas up to its buffer bound
            // - ~24 files per socket write, matching upstream's iobuf.out
            // batching instead of one write() per file.
            if !io.input_buffered() {
                // upstream: io.c:927-933 - a poll that finds nothing to read is
                // the sender's cue to queue one more sub-list before it parks,
                // which is what grows the lookahead past the floor. Emitting it
                // here rather than after the flush keeps it in the same socket
                // write as the deltas already buffered.
                if inc_recurse {
                    self.grow_lookahead_while_idle(
                        io.output(),
                        &mut scheduler,
                        &mut flist_writer,
                        &mut ndx_write_codec,
                        &mut flist_done_remaining,
                    )?;
                    self.send_flist_eof_if_exhausted(
                        io.output(),
                        &scheduler,
                        ndx_write_codec.inner_mut(),
                    )?;
                }
                io.output().drain_outbox()?;
            }

            // upstream: generator.c:3100-3106 - during the send loop, emit a
            // keepalive once the I/O lull has elapsed so the receiver's timeout
            // does not fire while the sender is sifting files without writing.
            // A no-op unless --timeout is set (maybe_send_keepalive gates on the
            // configured allowed_lull), keeping the default path wire-identical.
            io.output().maybe_send_keepalive()?;

            // upstream: sender.c:578 - read_ndx_and_attrs() has no EOF
            // tolerance; a receiver that vanishes in any phase ends the run
            // through io.c:whine_about_eof() with RERR_STREAMIO.
            let ndx = ndx_read_codec.read_ndx(io.input())?;
            self.remove_confirmed_sources(io)?;

            // upstream: io.c:1886-1900, sender.c:581-603 - handle control NDX values
            if ndx < 0 {
                match ndx {
                    NDX_DONE => {
                        // upstream: sender.c:591-606 - INC_RECURSE flist-free path.
                        // With INC_RECURSE, the client sends one NDX_DONE per
                        // completed sub-file-list before the actual phase transitions.
                        // Echo these without incrementing phase, matching upstream's
                        // flist_free(first_flist) loop.
                        if inc_recurse && flist_done_remaining > 0 {
                            flist_done_remaining -= 1;
                            // upstream: sender.c:592-593 -
                            // file_old_total -= first_flist->used; flist_free(first_flist).
                            // Reclaim heap data from the oldest completed segment to
                            // reduce RSS. Entries stay in place for NDX indexing but
                            // their PathBuf/extras allocations are freed.
                            self.reclaim_oldest_segment();
                            // upstream: sender.c:596 - `file_old_total =
                            // cur_flist->used`. The freed list drops out of the
                            // lookahead backlog and the next sub-list becomes
                            // the one the receiver is working through, so the
                            // backlog shrinks by that list's entry count and
                            // the throttle admits another segment.
                            scheduler.retire_current_flist();

                            // upstream: sender.c:594-598 - after freeing the oldest
                            // flist, `if (first_flist)` is still true (another flist
                            // remains in the list), so it writes NDX_DONE and continues
                            // WITHOUT advancing phase. Reaching this branch at all means
                            // `flist_done_remaining > 0`, i.e. at least one more flist is
                            // still pending, so the echo is unconditional - exactly
                            // upstream's `first_flist != NULL` test. The receiver sends
                            // one NDX_DONE per flist completion (initial + each sub); the
                            // FINAL flist's NDX_DONE arrives when `flist_done_remaining`
                            // has already reached 0, skips this branch, and falls through
                            // to the phase transition below (upstream's last
                            // `flist_free` leaving `first_flist == NULL`).
                            //
                            // The previous `|| !flist_eof_sent` guard suppressed this
                            // echo once NDX_FLIST_EOF had been sent, folding the
                            // initial-flist completion into the phase path. That left
                            // the daemon-sender one flist-free echo short of upstream on
                            // any multi-flist (subdirectory) pull: the lock-step phase
                            // counter ran one step ahead of the receiver, the goodbye
                            // desynced, and the receiver reported "connection
                            // unexpectedly closed (io.c 232)".
                            if let Err(e) = ndx_write_codec.write_ndx_done(io.output()) {
                                if tolerant && is_early_close_error(&e) {
                                    break;
                                }
                                return Err(e);
                            }
                            continue;
                        }

                        // upstream: sender.c:601-606 - phase transition.
                        // Increment phase first, break without echo if past max_phase.
                        phase += 1;
                        prefetcher.clear();
                        if phase > max_phase {
                            break;
                        }
                        // upstream: sender.c:603-604
                        // rprintf(FINFO, "send_files phase=%d\n", phase)
                        debug_log!(Send, 1, "send_files phase={}", phase);
                        if let Err(e) = ndx_write_codec.write_ndx_done(io.output()) {
                            if tolerant && is_early_close_error(&e) {
                                break;
                            }
                            return Err(e);
                        }
                        continue;
                    }
                    NDX_DEL_STATS => {
                        // Deletion statistics (upstream main.c:264-273).
                        let stats = DeleteStats::read_from(io.input())?;
                        self.accumulate_delete_stats(&stats);
                        debug_log!(
                            Flist,
                            2,
                            "received NDX_DEL_STATS: {} deletions",
                            stats.total()
                        );
                        // upstream: rsync.c:344-346 - a server sender echoes the
                        // counters so the client's receiver can report them.
                        if !self.config.connection.client_mode
                            && let Err(e) = ndx_write_codec
                                .write_ndx(io.output(), NDX_DEL_STATS)
                                .and_then(|()| stats.write_to(io.output()))
                        {
                            if tolerant && is_early_close_error(&e) {
                                break;
                            }
                            return Err(e);
                        }
                        continue;
                    }
                    // upstream: rsync.c:349-359 - `if (!inc_recurse || am_sender)`
                    // rejects EVERY remaining negative index with
                    // "Invalid file index: %d (%d - %d) [%s]" and
                    // exit_cleanup(RERR_PROTOCOL). The gate sits ABOVE the
                    // NDX_FLIST_EOF branch (:359) and the sub-list branch
                    // (:365), so for a sender those are protocol violations
                    // too, not markers to skip: only a receiver inside the
                    // INC_RECURSE window may grow its list from the stream.
                    // Continuing here instead would let a peer desync this
                    // loop silently.
                    _ => {
                        return Err(crate::receiver::ndx_stream::invalid_file_index(
                            ndx,
                            // Mirrors GoodbyeNdxSink::last_file_ndx (goodbye.rs),
                            // upstream rsync.c:350-353.
                            self.file_list().len() as i32 - 1,
                            crate::receiver::ndx_stream::StreamRole::Sender,
                        ));
                    }
                }
            }

            // upstream: sender.c:609-615 - preserve the original wire NDX for
            // echo-back. When INC_RECURSE is active, the receiver sends "gap
            // NDX" values (ndx_start - 1 per sub-list) that fall below
            // cur_flist->ndx_start. Upstream echoes the original NDX unchanged;
            // converting through wire_to_flat_ndx and back via flat_to_wire_ndx
            // corrupts these gap values (the subtraction wraps to usize::MAX).
            let wire_ndx = ndx;

            // upstream: rsync.c:233 - read_ndx_and_attrs() reads iflags
            let iflags = ItemFlags::read(io.input(), self.protocol.as_u8())?;
            if self.protocol.supports_iflags() {
                self.timing.total_bytes_read += 2;
            }

            // upstream: rsync.c:392-396 - the protocol-29 keep-alive frame. A
            // <=3.0.x generator running --timeout writes `NDX ==
            // cur_flist->used` followed by `iflags == ITEM_IS_NEW` as its
            // keep-alive (3.0.9 io.c:971-986); rsync >= 3.1.0 sends an empty
            // MSG_DATA instead, so only old peers emit this frame. It names no
            // entry: consume it, answer with our own keepalive (`if (am_sender)
            // maybe_send_keepalive(time(NULL), MSK_ALLOW_FLUSH)`, rsync.c:394-395)
            // and re-enter the read loop. Its index is one past the list, so
            // the check precedes the index validation below, as upstream's
            // does. Protocol < 30 has no INC_RECURSE, so the wire NDX compares
            // directly against the full list length.
            if self.protocol.as_u8() < 30
                && wire_ndx as usize == self.file_list.len()
                && iflags.raw() == ItemFlags::ITEM_IS_NEW
            {
                io.output().answer_keepalive()?;
                continue;
            }

            // upstream: rsync.c:399 - flist_for_ndx(ndx, "read_ndx_and_attrs")
            // refuses an index no live list owns before any attribute past the
            // iflags is read; the INC_RECURSE gap NDX resolves to its owning
            // directory (sender.c:609-615).
            let ndx = self.flist_for_ndx(wire_ndx)?;
            let (fnamecmp_type, xname, trailing_bytes) = iflags.read_trailing(io.input())?;
            // upstream: rsync.c:409-438 - the basis-type byte plus the xname
            // vstring (1- or 2-byte prefix + payload). read_trailing reports the
            // exact wire bytes consumed so this count never drifts from the wire.
            self.timing.total_bytes_read += trailing_bytes;
            // upstream: sender.c:696 remember_initial_stats() - `%b`/`%c`
            // count from here, so the echoed attributes are included.
            let initial_written = io.output().data_written();
            let initial_read = self.timing.total_bytes_read;
            self.daemon_log_byte_counts.set((0, 0));

            // upstream: rsync.c:441-449 - read_ndx_and_attrs() refuses an
            // ITEM_TRANSFER frame whose index does not name a regular file
            // ("received request to transfer non-regular file") with
            // exit_cleanup(RERR_PROTOCOL), on the sender as much as on the
            // receiver, before send_files() ever sees the request. The `i < 0`
            // half of upstream's test is a gap NDX, which flist_for_ndx maps to
            // the owning *directory* entry, so the S_ISREG half below refuses
            // it identically.
            if iflags.needs_transfer() && !self.file_list[ndx].is_file() {
                return Err(crate::receiver::ndx_stream::non_regular_transfer_request(
                    wire_ndx,
                    crate::receiver::ndx_stream::StreamRole::Sender,
                ));
            }

            // upstream: sender.c:628 - ahead of the request.
            #[cfg(unix)]
            let operand_entered = self.enter_entry_operand(io.output(), ndx)?;
            #[cfg(not(unix))]
            let operand_entered = true;

            // upstream: sender.c:634-637 - drain the generator's xattr request
            // when preserve_xattrs && ITEM_REPORT_XATTR is set. The generator
            // always emits at least a 0 terminator (varint) under this gate, so
            // skipping it desyncs the subsequent sum_head read and aborts the
            // transfer with errors like "block length must be non-zero" or
            // "Invalid remainder length" - the failure mode reported under
            // `-X --fake-super` where xattr counts differ between sides.
            //
            // Returns the per-file xattr list with XSTATE_TODO entries set on
            // the indices the generator requested, ready for write_ndx_and_attrs
            // to echo the full values back via send_sender_xattr_response.
            let pending_xattr = self.read_generator_xattr_request_if_any(
                io.input(),
                ndx,
                &iflags,
                &mut flist_writer,
            )?;
            #[cfg(all(unix, feature = "xattr"))]
            let (operand_entered, pending_xattr) = {
                let mut request = pending_xattr;
                let readable = operand_entered
                    && self.confine_xattr_request(io.output(), ndx, request.as_mut())?;
                (readable, request)
            };

            // The requested values cannot be read, so the item is answered as
            // one without an xattr change. An oc-rsync receiver waits for an
            // answer to every item, so staying silent would end its run. The
            // request stays marked in the shared list and is answered with
            // the next entry that has the same xattrs (xattrs.c:712-801).
            let (iflags, pending_xattr) =
                if !operand_entered && !iflags.needs_transfer() && pending_xattr.is_some() {
                    (iflags.without_xattr_report(), None)
                } else {
                    (iflags, pending_xattr)
                };

            // upstream: sender.c:631-632
            debug_log!(
                Send,
                1,
                "send_files({}, {})",
                wire_ndx,
                self.send_trace_name(ndx)
            );

            if !iflags.needs_transfer() {
                // upstream: sender.c:646-659 - a non-transfer item that is new
                // (ITEM_IS_NEW) bumps stats.created_files plus the per-type
                // counter for its mode. This is how a pushed new directory,
                // symlink, device, or FIFO reaches the "Number of created files"
                // breakdown even though it carries no file data.
                if iflags.raw() & ItemFlags::ITEM_IS_NEW != 0 {
                    created_stats.record(self.file_list[ndx].mode());
                }
                // upstream: sender.c:643-645 - non-transfer items still echo
                // NDX + iflags + (optional xattr response) via write_ndx_and_attrs
                // so the receiver can pair the response with its outstanding
                // request and apply xattr-only updates. Without this echo the
                // wire stream stalls when ITEM_REPORT_XATTR is the only delta.
                self.emit_client_item(io.output(), &iflags, ndx, xname.as_deref(), itemize, false)?;
                // upstream: sender.c:645 - write_ndx_and_attrs() re-reads each
                // requested value with nothing open (xattrs.c:689-700).
                self.write_ndx_and_iflags(
                    io.output(),
                    &mut ndx_write_codec,
                    &NdxAttrs {
                        ndx: wire_ndx,
                        iflags: &iflags,
                        fnamecmp_type,
                        xname: xname.as_deref(),
                    },
                )?;
                self.send_xattr_response(io.output(), &mut flist_writer, pending_xattr, ndx)?;
                continue;
            }

            // upstream: sender.c:664-669 - a valid in-range transfer request must
            // never arrive once the sender has advanced into phase 2, the terminal
            // phase where the sender has already emitted its own "phase done" and
            // is only draining the receiver's end-of-phase NDX_DONE acknowledgements.
            // Upstream prints `got transfer request in phase 2 [who_am_i]` to FERROR
            // and aborts with exit_cleanup(RERR_PROTOCOL) (exit 2). oc mirrors that
            // abort by returning a `ProtocolViolation`-tagged `InvalidData` error so
            // the loop fails loud with the same exit code instead of hanging or
            // silently servicing the request. The wire text is unchanged.
            if phase == 2 {
                return Err(protocol::protocol_violation(
                    "got transfer request in phase 2 [sender]",
                ));
            }

            // upstream: sender.c:361-364 - dry_run (!do_xfers) logs the item and
            // echoes write_ndx_and_attrs() without calling receive_sums(). No
            // xattr request was read, so the echo carries no response
            // (sender.c:496, `do_xfers` gates send_xattr_request()).
            if self.config.flags.dry_run {
                if self.config.connection.dry_run_is_one_sided {
                    return Err(crate::OptionsRejected::OneSidedDryRun.into());
                }
                self.write_ndx_and_iflags(
                    io.output(),
                    &mut ndx_write_codec,
                    &NdxAttrs {
                        ndx: wire_ndx,
                        iflags: &iflags,
                        fnamecmp_type,
                        xname: xname.as_deref(),
                    },
                )?;
                let file_entry = &self.file_list[ndx];
                // upstream: sender.c:684-686 - the created_files++ for a new
                // transfer item sits in the else (first-send) branch BEFORE the
                // `if (!do_xfers)` dry-run continue, so a dry run counts created
                // files too. A dry run never redoes a file, so every entry here
                // is a first send.
                if iflags.raw() & ItemFlags::ITEM_IS_NEW != 0 {
                    created_stats.record(file_entry.mode());
                }
                // upstream: sender.c:699-702 - a dry run logs the transfer item
                // via log_item(FCLIENT) without sending data: the `-i` itemize
                // row or, under plain `-v`, the bare `%n%L` name line.
                self.emit_client_item(io.output(), &iflags, ndx, xname.as_deref(), itemize, true)?;
                files_transferred += 1;
                transferred_file_size += file_entry.size();
                continue;
            }

            // upstream: sender.c:403 - receive_sums(), which calls
            // io.c:read_sum_head(). That reader bounds blength by the
            // protocol's ceiling (io.c:2370) and rejects an s2length wider than
            // the negotiated transfer digest (`xfer_sum_len`): the block loop
            // below consumes `4 + s2length` bytes per block, so a strong sum
            // wider than the checksum the generator wrote would desync the
            // stream. get_checksum_algorithm() yields the negotiated (or
            // protocol-default) transfer checksum, whose digest_len is upstream's
            // xfer_sum_len (checksum.c:250 csum_len_for_type()).
            let xfer_sum_len = self.get_checksum_algorithm().digest_len() as u32;
            let sum_head =
                SumHead::read_negotiated(io.input(), self.protocol.as_u8(), xfer_sum_len)?;
            self.timing.total_bytes_read += 16;

            let file_entry = &self.file_list[ndx];
            debug_assert_eq!(
                self.file_list.len(),
                self.source_bases.len(),
                "file_list and source_bases must be kept in sync"
            );
            let source_path = self.reconstruct_source_path(ndx);

            // upstream: sender.c:677-693 - when a file arrives again on the redo
            // pass (`file->flags & FLAG_FILE_SENT`), the sender negates
            // append_mode and make_backups so the resend is a full-content
            // transfer. The receiver's generator has already restored
            // `csum_length = SUM_LENGTH` and negated append_mode for that redo
            // (generator.c:3137-3152), so it now sends a full block signature.
            // Honouring append here would skip reading those block sums and
            // desync the wire.
            let is_resend = sent_files.is_resend(ndx);

            // upstream: sender.c:679-686 - the created_files++ lives in the
            // `else` (first-send, not FLAG_FILE_SENT) branch, so a redo-pass
            // resend never double-counts. A transferred file is always a
            // regular file, so `record` classifies it as the derived reg count.
            if !is_resend && iflags.raw() & ItemFlags::ITEM_IS_NEW != 0 {
                created_stats.record(file_entry.mode());
            }

            // upstream: sender.c:368-377 receive_sums() - in append mode the
            // receiver's generator writes only the sum_head, not the block
            // checksums (generator.c:881 `if (append_mode > 0 && f_copy < 0)
            // return 0`). Reading blocks here would block forever, so derive
            // flength from the header and take the append literal path. A resend
            // (redo pass) clears append_mode (sender.c:676), so the signature
            // blocks are present and must be read like any full transfer.
            let is_append = self.config.flags.append && !is_resend;
            if !is_append {
                // upstream: sender.c:354 receive_sums() - on protocols below 31 the
                // sender pokes a keepalive every `allowed_lull * 5` blocks so a
                // large/slow checksum read does not trip the peer's --timeout.
                // Newer protocols multiplex the stream and set lull_mod = 0.
                let lull_mod = signature_read_lull_mod(self.protocol, io.output().allowed_lull());
                refuse_sum_allocation(&sum_head, xfer_sum_len)?;
                let (input, output) = io.halves();
                delta_ctx.receive_sums(input, &sum_head, lull_mod, || {
                    output.maybe_send_keepalive().map(|_| ())
                })?;
                let bytes_per_block = 4 + u64::from(sum_head.s2length);
                self.timing.total_bytes_read += u64::from(sum_head.count) * bytes_per_block;
            }

            if !operand_entered {
                self.decline_file(io.output(), wire_ndx)?;
                continue;
            }

            let block_length = sum_head.blength;
            let strong_sum_length = sum_head.s2length as u8;
            let has_basis = !sum_head.is_empty();

            if !file_entry.is_file() {
                continue;
            }

            let file_size = file_entry.size();

            // upstream: sender.c:841-849 - in append mode, refuse to send a
            // source that has shrunk below the length recorded when the file
            // list was built (`st.st_size < F_LENGTH(file)`). Appending only
            // ever extends a file, so a now-shorter source would corrupt the
            // destination's preserved prefix. Skip it with the "skipped
            // diminished file" warning and MSG_NO_SEND (no io_error bit). A
            // stat failure (e.g. the source vanished) is left to the per-branch
            // open, which routes it through record_open_failure.
            if is_append && source_diminished_below_flist(&source_path, file_size) {
                self.record_diminished_skip(
                    io.output(),
                    wire_ndx,
                    &self.source_display(ndx, &source_path),
                )?;
                continue;
            }

            // upstream: sender.c:886-895 - a source read error during
            // match_sums() is not fatal. map_ptr() zeroed the unreadable window
            // and the token stream ran to completion; the file checksum is
            // poisoned (match.c:510-523) so the receiver redoes the file, and
            // unmap_file()'s saved status is reported here, after log_item().
            let mut read_error: Option<io::Error>;

            if is_append && has_basis {
                // upstream: match.c:426-445 - append mode streams only the tail
                // past the existing prefix; the sum_head's count/blength encode
                // that flength. No block matching, no signature blocks.
                let (source, _src_fd, opened): (Box<dyn Read>, Option<_>, _) =
                    match self.open_source_unbuffered(&source_path, file_size) {
                        Ok(triple) => triple,
                        // upstream: sender.c:422-424 - a device source without
                        // --copy-devices aborts with exit_cleanup(RERR_PROTOCOL).
                        Err(e) if is_protocol_violation(&e) => return Err(e),
                        // upstream: sender.c do_fstat - a failed fstat on the opened
                        // fd aborts fatally with exit_cleanup(RERR_FILEIO), never a
                        // MSG_NO_SEND skip.
                        Err(e) if is_sender_fstat_error(&e) => return Err(e),
                        Err(e) => {
                            self.record_open_failure(
                                io.output(),
                                wire_ndx,
                                &e,
                                &self.source_display(ndx, &source_path),
                            )?;
                            continue;
                        }
                    };
                note_opened_source(&mut self.source_inodes, ndx, opened.inode);
                let file_size = opened.size;

                // upstream: sender.c:865 - write_ndx_and_attrs() re-reads each
                // requested value after the transfer's open (xattrs.c:689-700).
                self.write_ndx_attrs_and_sum_head(
                    io.output(),
                    &mut ndx_write_codec,
                    &NdxAttrs {
                        ndx: wire_ndx,
                        iflags: &iflags,
                        fnamecmp_type,
                        xname: xname.as_deref(),
                    },
                    &sum_head,
                    XattrAnswer {
                        lists: &mut flist_writer,
                        request: pending_xattr,
                        ndx,
                    },
                    divert_xfer,
                )?;

                if self.logs_before_transfer() {
                    self.emit_client_item(
                        io.output(),
                        &iflags,
                        ndx,
                        xname.as_deref(),
                        itemize,
                        true,
                    )?;
                }

                let checksum_algorithm = self.get_checksum_algorithm();
                let flength = sum_head.flength().min(file_size);
                let append_verify = self.config.flags.append_verify;
                let wire_bytes = {
                    let mut cw =
                        crate::writer::CountingWriter::new(XferSink::new(io.output(), divert_xfer));
                    let result = stream_append_transfer(
                        &mut cw,
                        source,
                        file_size,
                        flength,
                        append_verify,
                        checksum_algorithm,
                        self.checksum_seed,
                        self.protocol,
                        if use_compression {
                            token_encoder.as_mut()
                        } else {
                            None
                        },
                        &mut stream_buf,
                    )?;
                    read_error = result.read_error;
                    let mut checksum_buf = result.checksum_buf;
                    if read_error.is_some() {
                        poison_file_checksum(&mut checksum_buf, result.checksum_len);
                    }
                    // upstream: match.c:524-530 - a whole-file send still runs
                    // match_sums() over zero blocks, so the trailer is announced
                    // and the (all-zero) counters follow it.
                    matching::trace_deltasum::trace_sending_file_sum();
                    cw.write_all(&checksum_buf[..result.checksum_len])?;
                    self.note_sender_file_sum(&checksum_buf[..result.checksum_len]);
                    matching::trace_deltasum::trace_match_counters(0, 0, 0);
                    sent_bytes(cw.bytes_written(), divert_xfer)
                };
                bytes_sent += wire_bytes;
                literal_data += file_size.saturating_sub(flength);
            } else if has_basis {
                // upstream: sender.c:733-838 - one open per file, fstat'd for the
                // device guard and the send length; map_file() over that fd
                // (sender.c:852) then serves the scan, the matched-block reads
                // and the file checksum alike.
                let (source, opened) = match self.open_delta_source(&source_path) {
                    Ok(opened) => opened,
                    // upstream: sender.c:831-835 - a device source without
                    // --copy-devices aborts with exit_cleanup(RERR_PROTOCOL).
                    Err(e) if is_protocol_violation(&e) => return Err(e),
                    // upstream: sender.c:790-829 - a failed fstat on the opened
                    // fd aborts with exit_cleanup(RERR_FILEIO).
                    Err(e) if is_sender_fstat_error(&e) => return Err(e),
                    Err(e) => {
                        self.record_open_failure(
                            io.output(),
                            wire_ndx,
                            &e,
                            &self.source_display(ndx, &source_path),
                        )?;
                        continue;
                    }
                };
                note_opened_source(&mut self.source_inodes, ndx, opened.inode);
                let file_size = opened.size;

                // Opt-in parallel sender-side delta scan: only when the flag is
                // set and the file is large enough to split usefully across
                // cores. The source is memory-mapped rather than read into a
                // Vec, but the mapping spans the whole file and every page is
                // touched during the scan, so peak RSS is proportional to the
                // file size (lazily paged in), not bounded - the gain is CPU
                // parallelism, not memory. On any mmap failure (NFS, FUSE,
                // procfs) fall back to the streaming sequential reader so the
                // wire output is unchanged. The
                // duplicate-free eligibility check lives inside
                // generate_delta_from_signature_chunked, which reverts to the
                // pruned sequential scan for a duplicate-content basis.
                let cores = rayon::current_num_threads();
                let want_parallel = self.config.flags.parallel_delta_scan
                    && should_parallel_delta(file_size, block_length, cores);
                let source_mmap = if want_parallel {
                    fast_io::MmapReader::from_file(&source).ok()
                } else {
                    None
                };

                // upstream: sender.c:688-689 - the per-file updating_basis_file flag
                // gates match.c:262's backward-Copy suppression. On a redo-pass
                // resend upstream negates make_backups (sender.c:675,343) so the
                // inplace send skips the duplicate backup; mirror that by
                // clearing the backup flag for a resend (proto < 29 path).
                let updating_basis_file = updating_basis_file(
                    self.config.write.inplace,
                    self.config.write.inplace_partial,
                    self.config.flags.backup && !is_resend,
                    self.protocol,
                    fnamecmp_type,
                );

                let config = DeltaGeneratorConfig {
                    block_length,
                    strong_sum_length,
                    protocol: self.protocol,
                    negotiated_algorithms: self.negotiated_algorithms.as_ref(),
                    compat_flags: self.compat_flags.as_ref(),
                    checksum_seed: self.checksum_seed,
                    updating_basis_file,
                    // upstream: sender.c:388-389 - receive_sums() gives the
                    // LAST basis block this length instead of blength, and only
                    // when it is non-zero. The field is read and range-checked
                    // at io.c:2419-2423, so it is always available here.
                    remainder: sum_head.remainder,
                };
                // Upstream scans and emits tokens over the same map_ptr()
                // window, so a read error is absorbed by the scan too. oc scans
                // in a separate pass, so ScanSource gives that pass the same
                // zero-fill-and-continue behaviour (fileio.c:527-534). The mmap
                // path has no io::Error to catch - a bad page raises SIGBUS -
                // so it is left alone.
                let mut scan_source = source_mmap.is_none().then(|| {
                    ScanSource::new(
                        io::BufReader::with_capacity(adaptive_buffer_size(file_size), &source),
                        file_size,
                    )
                });
                // upstream: sender.c:859-862 then :867-868 - the source map and
                // the match_sums() entry are announced per file, before the
                // scan runs.
                self.trace_send_files_mapped(ndx, file_size);
                if self.logs_before_transfer() {
                    self.emit_client_item(
                        io.output(),
                        &iflags,
                        ndx,
                        xname.as_deref(),
                        itemize,
                        true,
                    )?;
                }
                let (delta_script, scan_counters) = match source_mmap {
                    // The map is dropped at the end of this arm: literals are
                    // detached first so the write phase re-reads matched blocks
                    // through read(2), where a concurrent truncation is a read
                    // error, never SIGBUS. upstream: fileio.c map_ptr() reads.
                    Some(mmap) => {
                        let (script, counters) = delta_ctx.generate_chunked(
                            mmap.as_slice(),
                            config,
                            cores.min(PARALLEL_DELTA_MAX_CHUNKS),
                        )?;
                        (script.into_owned(), counters)
                    }
                    None => delta_ctx.generate(
                        scan_source
                            .as_mut()
                            .expect("sequential reader opened when mmap is absent"),
                        config,
                        file_size,
                    )?,
                };
                // upstream: match.c:531-534 - the per-file counters fold into
                // the run totals that match_report() prints once at the end.
                run_scan_counters.matches += scan_counters.matches;
                run_scan_counters.hash_hits += scan_counters.hash_hits;
                run_scan_counters.false_alarms += scan_counters.false_alarms;
                read_error = scan_source.and_then(ScanSource::into_read_error);

                // upstream: sender.c:865 - write_ndx_and_attrs() re-reads each
                // requested value after the transfer's open (xattrs.c:689-700).
                self.write_ndx_attrs_and_sum_head(
                    io.output(),
                    &mut ndx_write_codec,
                    &NdxAttrs {
                        ndx: wire_ndx,
                        iflags: &iflags,
                        fnamecmp_type,
                        xname: xname.as_deref(),
                    },
                    &sum_head,
                    XattrAnswer {
                        lists: &mut flist_writer,
                        request: pending_xattr,
                        ndx,
                    },
                    divert_xfer,
                )?;

                let checksum_algorithm = self.get_checksum_algorithm();
                let wire_ops = script_to_wire_delta(&delta_script, block_length);
                let is_zlib = matches!(
                    negotiated_compression,
                    Some(protocol::CompressionAlgorithm::Zlib)
                );
                // upstream: match.c:matched() - compute file checksum inline
                // during the wire-write pass, eliminating the separate
                // compute_file_checksum() call that re-opened and re-read the
                // source file.
                //
                // upstream: io.c:1047 - stats.total_written counts actual wire
                // bytes after each write() syscall, not the reconstructed file
                // size. Wrap the delta+checksum write call in a CountingWriter
                // so summary "sent N bytes" reflects the wire stream the
                // receiver actually saw. Using delta_script.total_bytes()
                // (reconstructed size) trips the testsuite's "delta did not
                // engage" assertion on delta pushes.
                let wire_bytes = {
                    let mut cw =
                        crate::writer::CountingWriter::new(XferSink::new(io.output(), divert_xfer));
                    let result = write_delta_with_inline_checksum(
                        &mut cw,
                        wire_ops,
                        delta_ctx.copy_buf(),
                        if use_compression {
                            token_encoder.as_mut()
                        } else {
                            None
                        },
                        is_zlib,
                        &source,
                        checksum_algorithm,
                        self.checksum_seed,
                        self.protocol,
                    )?;
                    if read_error.is_none() {
                        read_error = result.read_error;
                    }
                    let mut checksum_buf = result.checksum_buf;
                    if read_error.is_some() {
                        poison_file_checksum(&mut checksum_buf, result.checksum_len);
                    }
                    // upstream: match.c:524-525 - announced immediately before
                    // the whole-file checksum trailer goes on the wire, and
                    // match.c:527-530 - the per-file counters follow it. This
                    // ordering is why the scan hands its counters back instead
                    // of printing them itself.
                    matching::trace_deltasum::trace_sending_file_sum();
                    cw.write_all(&checksum_buf[..result.checksum_len])?;
                    self.note_sender_file_sum(&checksum_buf[..result.checksum_len]);
                    matching::trace_deltasum::trace_match_counters(
                        scan_counters.false_alarms,
                        scan_counters.hash_hits,
                        scan_counters.matches,
                    );
                    matched_data += result.matched_data;
                    literal_data += result.literal_data;
                    sent_bytes(cw.bytes_written(), divert_xfer)
                };
                bytes_sent += wire_bytes;
            } else {
                // upstream: sender.c:803-818 - whole-file path; MSG_NO_SEND on open failure
                // Use unbuffered reader: stream_whole_file_transfer manages its
                // own 256 KB staging buffer with read_exact, so a BufReader would
                // only add an extra memcpy per byte through its internal buffer.
                let prefetched = if phase == 0 {
                    prefetcher.take_or_batch(
                        self,
                        ndx,
                        file_size,
                        io.buffered_input(),
                        &ndx_read_codec,
                        request_shape,
                        if inc_recurse { flist_done_remaining } else { 0 },
                    )
                } else {
                    None
                };
                let opened = match prefetched {
                    // Read ahead as a regular file of exactly the flist length,
                    // which is what the fstat below would have reported.
                    Some(read) => Ok((
                        prefetched_reader(read.data),
                        None,
                        OpenedSource {
                            size: file_size,
                            inode: Some(read.inode),
                        },
                    )),
                    None => self.open_source_unbuffered(&source_path, file_size),
                };
                let (source, src_fd, opened): (Box<dyn Read>, Option<_>, _) = match opened {
                    Ok(triple) => triple,
                    // upstream: sender.c:422-424 - a device source without
                    // --copy-devices aborts with exit_cleanup(RERR_PROTOCOL).
                    Err(e) if is_protocol_violation(&e) => return Err(e),
                    // upstream: sender.c do_fstat - a failed fstat on the opened
                    // fd aborts fatally with exit_cleanup(RERR_FILEIO), never a
                    // MSG_NO_SEND skip.
                    Err(e) if is_sender_fstat_error(&e) => return Err(e),
                    Err(e) => {
                        self.record_open_failure(
                            io.output(),
                            wire_ndx,
                            &e,
                            &self.source_display(ndx, &source_path),
                        )?;
                        continue;
                    }
                };
                note_opened_source(&mut self.source_inodes, ndx, opened.inode);
                let file_size = opened.size;

                // upstream: sender.c:865 - write_ndx_and_attrs() re-reads each
                // requested value after the transfer's open (xattrs.c:689-700).
                self.write_ndx_attrs_and_sum_head(
                    io.output(),
                    &mut ndx_write_codec,
                    &NdxAttrs {
                        ndx: wire_ndx,
                        iflags: &iflags,
                        fnamecmp_type,
                        xname: xname.as_deref(),
                    },
                    &sum_head,
                    XattrAnswer {
                        lists: &mut flist_writer,
                        request: pending_xattr,
                        ndx,
                    },
                    divert_xfer,
                )?;

                self.trace_send_files_mapped(ndx, file_size);
                if self.logs_before_transfer() {
                    self.emit_client_item(
                        io.output(),
                        &iflags,
                        ndx,
                        xname.as_deref(),
                        itemize,
                        true,
                    )?;
                }
                let checksum_algorithm = self.get_checksum_algorithm();
                // upstream: io.c:1047 - stats.total_written counts actual wire
                // bytes after each write() syscall, not the source file size.
                // Wrap the whole-file stream in a CountingWriter so the summary
                // "sent N bytes" reflects the post-compression wire stream the
                // receiver saw, matching the delta path above. The raw source
                // size would over-report by the compression ratio under -z/-zz
                // and trip the daemon-gzip "did -zz engage?" assertion on
                // whole-file pushes.
                // NSV-1: build the SERVE fd pair. The concrete source `File` fd
                // is surfaced by `open_source_unbuffered`; the destination socket
                // fd is not yet reachable because the daemon erases its
                // `TcpStream` to `dyn Write` before it reaches this crate, so
                // `dst_fd` is `None` for now (wired by a later rung). The pair is
                // plumbed but unused, so the transfer stays byte-for-byte
                // identical.
                #[cfg(unix)]
                let serve_fds = src_fd.map(|fd| super::super::delta::ServeFds {
                    src_fd: fd,
                    dst_fd: None,
                });
                #[cfg(not(unix))]
                let serve_fds = {
                    let _ = src_fd;
                    None::<super::super::delta::ServeFds>
                };
                let wire_bytes = {
                    let mut cw =
                        crate::writer::CountingWriter::new(XferSink::new(io.output(), divert_xfer));
                    let result = stream_whole_file_transfer(
                        &mut cw,
                        source,
                        file_size,
                        checksum_algorithm,
                        self.checksum_seed,
                        self.protocol,
                        if use_compression {
                            token_encoder.as_mut()
                        } else {
                            None
                        },
                        &mut stream_buf,
                        serve_fds,
                    )?;
                    read_error = result.read_error;
                    let mut checksum_buf = result.checksum_buf;
                    if read_error.is_some() {
                        poison_file_checksum(&mut checksum_buf, result.checksum_len);
                    }
                    // upstream: match.c:524-530 - a whole-file send still runs
                    // match_sums() over zero blocks, so the trailer is announced
                    // and the (all-zero) counters follow it.
                    matching::trace_deltasum::trace_sending_file_sum();
                    cw.write_all(&checksum_buf[..result.checksum_len])?;
                    self.note_sender_file_sum(&checksum_buf[..result.checksum_len]);
                    matching::trace_deltasum::trace_match_counters(0, 0, 0);
                    sent_bytes(cw.bytes_written(), divert_xfer)
                };
                bytes_sent += wire_bytes;
                // Whole-file transfer: the entire body is sent as literal data
                // (no block matches). upstream: match.c accounts the full file
                // as literal_data when whole_file is in effect.
                literal_data += file_size;
            }
            files_transferred += 1;
            transferred_file_size += file_size;
            // upstream: sender.c:903 - `file->flags |= FLAG_FILE_SENT` once the
            // entry has actually been transferred, so a later redo request for
            // it clears append_mode/make_backups above. Skipped items
            // (diminished, open failure, non-regular) `continue` before here,
            // matching upstream which sets the flag only after a real send.
            sent_files.mark_sent(ndx);

            // upstream: sender.c:898-899
            // rprintf(FINFO, "sender finished %s%s%s\n", path,slash,fname)
            debug_log!(Send, 1, "sender finished {}", self.send_trace_name(ndx));

            // upstream: sender.c:884 - log_item(log_code, file, iflags, xname)
            self.daemon_log_byte_counts.set((
                io.output().data_written() - initial_written,
                self.timing.total_bytes_read - initial_read,
            ));
            if !self.logs_before_transfer() {
                self.emit_client_item(io.output(), &iflags, ndx, xname.as_deref(), itemize, true)?;
            }

            if let Some(cb) = progress.as_mut() {
                // upstream: progress.c:88 - "to" once the final sub-list has been
                // sent, "ir" while more sub-lists are still pending.
                let flist_eof = !inc_recurse || self.incremental.flist_eof_sent;
                // upstream: sender.c:880 `end_progress(st.st_size)` - the final
                // line reports the file's size, not the bytes that crossed
                // the wire for it (and never the run's running wire total).
                let file_entry = &self.file_list[ndx];
                let event = super::super::super::TransferProgressEvent {
                    path: file_entry.path(),
                    file_bytes: file_entry.size(),
                    total_file_bytes: Some(file_entry.size()),
                    files_done: files_transferred,
                    total_files: self.file_list.len(),
                    files_remaining: self.file_list.len().saturating_sub(files_transferred),
                    flist_eof,
                };
                cb.on_file_transferred(&event);
            }

            // upstream: sender.c:886-895 - once the file has been sent, logged
            // and its progress ended, unmap_file() surfaces the saved read
            // errno: set IOERR_GENERAL (exit 23), report it, and move on to the
            // next file rather than aborting the run.
            if let Some(err) = read_error.take() {
                self.record_read_errors(
                    io.output(),
                    &err,
                    &self.source_display(ndx, &source_path),
                )?;
            }

            // upstream: sender.c:607 - send extra file lists at bottom of loop
            if inc_recurse {
                self.send_extra_file_lists(
                    io.output(),
                    &mut scheduler,
                    &mut flist_writer,
                    &mut ndx_write_codec,
                    &mut flist_done_remaining,
                )?;
            }

            // Check deadline at file boundary after sending each file.
            // Upstream rsync (io.c:892) hard-exits via exit_cleanup(RERR_TIMEOUT).
            // We return an error to match: the sender cannot gracefully stop because
            // the receiver has already sent pending file requests that expect responses.
            // The error propagates up, causing the connection to close and the remote
            // side to detect the closed pipe and clean up.
            if let Some(ref dl) = deadline
                && dl.is_reached()
            {
                return Err(TransferDeadline::as_io_error());
            }
        }

        // Flush any remaining INC_RECURSE segments and send NDX_FLIST_EOF.
        // The lookahead throttle is deliberately bypassed here: the receiver
        // will not send its final NDX_DONE until it has seen NDX_FLIST_EOF, so
        // there is no longer anyone to drain the backlog.
        //
        // No need to track flist_done_remaining here: the EOF flush is the
        // final write loop in this function, so the counter is never read
        // again. Mid-transfer increments in the NDX_DONE arm are still needed
        // for the in-loop accounting.
        if inc_recurse && !self.incremental.flist_eof_sent {
            self.incremental.sublist_io_error_base = self.io_error;
            loop {
                // Drain every remaining directory. `usize::MAX` disables
                // the lookahead ceiling so the flush scans and sends the whole
                // rest of the tree before NDX_FLIST_EOF, mirroring
                // `next_forced` bypassing the throttle on the eager path.
                self.refill_lazy_scheduler(io.output(), &mut scheduler, usize::MAX)?;
                let Some(seg) = scheduler.next_forced() else {
                    break;
                };
                self.encode_and_send_segment(
                    io.output(),
                    seg,
                    &mut flist_writer,
                    ndx_write_codec.inner_mut(),
                )?;
            }
            self.send_flist_eof(io.output(), ndx_write_codec.inner_mut())?;
        }

        // Cache flist_writer back for potential reuse (e.g., phase 2).
        self.incremental.flist_writer_cache = Some(flist_writer);

        // upstream: sender.c:909-910 - if (io_error != save_io_error &&
        // protocol_version >= 30) send_msg_int(MSG_IO_ERROR, io_error); - the
        // first frame of the closing sequence, so a remote receiver learns of
        // vanished/unreadable source files and reports exit 24/23. MSG_NO_SEND
        // only skips the file; it does not carry the exit-code bits.
        if self.io_error != save_io_error && self.protocol.supports_generator_messages() {
            let io_error = self.io_error;
            if let Err(e) = io.output().send_io_error(io_error)
                && !(tolerant && is_early_close_error(&e))
            {
                return Err(e);
            }
        }
        // upstream: sender.c:912-913
        // rprintf(FINFO, "send files finished\n")
        debug_log!(Send, 1, "send files finished");
        // upstream: sender.c:916 match_report() - the once-per-run delta totals,
        // printed after the send loop has finished every file. `data` is
        // `stats.literal_data` (match.c:545), the cumulative literal-byte count.
        // Upstream prints it whether or not any delta ran, leaving the counters
        // at zero for a whole-file transfer.
        self.emit_match_totals_report(io.output(), &run_scan_counters, literal_data);
        // upstream: sender.c:918 - the final NDX_DONE is the "goodbye" that
        // tells the client's generator to proceed with its own goodbye
        // handshake. Without it, the client hangs waiting for this marker.
        if let Err(e) = ndx_write_codec.write_ndx_done(io.output())
            && !(tolerant && is_early_close_error(&e))
        {
            return Err(e);
        }

        debug_log!(
            Io,
            1,
            "io_uring read-ahead served {} whole-file sources from {} batches",
            prefetcher.served(),
            prefetcher.batches()
        );
        Ok(TransferLoopResult {
            #[cfg(test)]
            prefetched_files: prefetcher.served(),
            files_transferred,
            transferred_file_size,
            bytes_sent,
            matched_data,
            literal_data,
            created_stats,
            ndx_read_codec,
            ndx_write_codec,
        })
    }

    /// Runs the deferred `--remove-source-files` unlink for a file the peer has
    /// confirmed committed via `MSG_SUCCESS(wire_ndx)`.
    ///
    /// This is the sender-side reaction to a received `MSG_SUCCESS`, mirroring
    /// upstream's `successful_send()` being invoked from the message handler
    /// (`io.c:1775`). The wire index is mapped back to its flat file-list entry
    /// and that source is unlinked whether or not this sender transmitted it:
    /// the peer's generator also confirms the entries it settled without a
    /// transfer (generator.c:2737-2740 `return_with_success`), and upstream
    /// keeps no record of what it sent. The re-stat and changed-file guards in
    /// [`remove_confirmed_source`] still gate the unlink, so a source that
    /// vanished or changed since it entered the file list is never removed.
    /// Returns the `io_error` bits and the `FERROR_XFER` diagnostic the caller
    /// must drain.
    ///
    /// Diagnostics name the file-list entry, not the reconstructed absolute
    /// path: upstream reports `f_name(file, fname)` after `change_pathname()`
    /// has moved it to the file's own directory root, so the text a daemon
    /// module forwards to its client never carries the server's real prefix.
    ///
    /// On Unix the entry is named relative to its operand's entered directory.
    /// An operand that cannot be entered removes nothing; its `change_dir`
    /// line is queued for `flush_flist_diagnostics`.
    ///
    /// The dev/ino "destination file" guard (sender.c:449-454) needs
    /// `local_server`, which this sender never is; the local copy has it.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:1943-1958` - `MSG_SUCCESS` receipt drives `successful_send(val)`.
    /// - `sender.c:410` - `successful_send()` unlink + guards.
    /// - `sender.c:427-429` - `change_pathname(file, NULL, 0)` then
    ///   `f_name(file, fname)` is the name every diagnostic below prints.
    ///
    /// # Errors
    ///
    /// A `RERR_PROTOCOL`-tagged error when the index names no live entry
    /// (out of range, freed, or a gap slot), as `sender.c:423-425` refuses it.
    pub(crate) fn confirm_source_removal(
        &mut self,
        wire_ndx: i32,
    ) -> io::Result<SourceRemovalOutcome> {
        // upstream: sender.c:420-421 - without --remove-source-files the index
        // is never examined. A dry run changes nothing.
        if !self.config.flags.remove_source_files || self.config.flags.dry_run {
            return Ok(SourceRemovalOutcome::clean());
        }
        let flat_ndx = self.successful_send_ndx(wire_ndx)?;
        #[cfg(unix)]
        let Some(source) = self.source_removal_parent(flat_ndx) else {
            return Ok(SourceRemovalOutcome::clean());
        };
        #[cfg(unix)]
        let copied = self.source_inodes.get(flat_ndx).copied();
        #[cfg(not(unix))]
        let source = self.reconstruct_source_path(flat_ndx);
        let entry = &self.file_list[flat_ndx];
        // upstream: sender.c:429 - `f_name()` keeps the slash of an absolute name.
        let display_name = if entry.is_rooted() {
            Path::new("/").join(entry.path())
        } else {
            entry.path().clone()
        };
        let recorded = RecordedSourceIdentity {
            size: entry.size(),
            mtime: entry.mtime(),
            mtime_nsec: entry.mtime_nsec(),
        };
        Ok(remove_confirmed_source(
            source,
            &display_name,
            recorded,
            #[cfg(unix)]
            copied,
            self.config.flags.copy_links,
            #[cfg(unix)]
            fast_io::is_fuse,
        ))
    }

    /// Removes the sources confirmed so far, while the operand directory they
    /// were read from is still the one entered and before their list is freed.
    ///
    /// upstream: `io.c:1943-1957` - `successful_send()` runs as each
    /// `MSG_SUCCESS` is read.
    fn remove_confirmed_sources<R: Read + BufferedInputHint, W: Write>(
        &mut self,
        io: &mut IoBuf<R, W>,
    ) -> io::Result<()> {
        if self.config.flags.remove_source_files {
            let confirmed = io.input().take_success_indices();
            self.drain_confirmed_source_removals(io.output(), confirmed)?;
        }
        Ok(())
    }

    /// Runs the deferred `--remove-source-files` unlink for every confirmation
    /// in `confirmed`, routing each failure through `emit_sender_diagnostic`.
    ///
    /// Returns how many confirmations were drained, which is what lets a test
    /// assert that a given drain phase had real work to do rather than passing
    /// on an empty set.
    ///
    /// Upstream has no batched drain to mirror: `read_a_msg()` calls
    /// `successful_send(val)` the instant a `MSG_SUCCESS` frame is demultiplexed
    /// (`io.c:1943-1957`), so the unlink and its `FERROR_XFER` happen wherever
    /// the sender happened to be doing I/O - during `send_files()` and again
    /// inside `read_final_goodbye()`. Our reader accumulates the indices instead
    /// of dispatching them, so the eagerness upstream gets for free has to be
    /// reproduced by calling this at each point upstream could have reacted.
    ///
    /// # Upstream Reference
    ///
    /// - `io.c:1943-1957` - `MSG_SUCCESS` dispatches `successful_send(val)` inline
    /// - `sender.c:410` - `successful_send()` performs the guarded unlink
    /// - `log.c:606-607`, `log.c:626-636` - `FERROR_XFER` sets `got_xfer_error`
    ///   and, on a server, forwards the text as `MSG_ERROR_XFER`
    pub(crate) fn drain_confirmed_source_removals<W: Write>(
        &mut self,
        writer: &mut crate::writer::ServerWriter<W>,
        confirmed: Vec<i32>,
    ) -> io::Result<usize> {
        let drained = confirmed.len();
        for wire_ndx in confirmed {
            let outcome = self.confirm_source_removal(wire_ndx)?;
            self.flush_flist_diagnostics(writer)?;
            self.io_error |= outcome.io_error;
            if let Some(text) = outcome.error_xfer {
                self.emit_sender_diagnostic(
                    writer,
                    super::super::protocol_io::SenderDiagnostic::ErrorXfer,
                    &text,
                )?;
            }
        }
        Ok(drained)
    }
}

/// Per-index record of which file-list entries the sender has already
/// transferred, mirroring upstream's per-file `FLAG_FILE_SENT` bit.
///
/// On a redo pass the receiver's generator re-requests a file it already
/// consumed, this time sending a full-length block signature instead of the
/// append short-circuit: `check_for_finished_files()` restores
/// `csum_length = SUM_LENGTH` and negates `append_mode`/`make_backups` around
/// the redo `recv_generator` call (generator.c:3137-3152). The sender mirrors
/// this from its side by keying off `FLAG_FILE_SENT`: a resend is a
/// full-content transfer, not another append delta (sender.c:671-687,497-498).
/// Without it the sender would take the no-signature append path and leave the
/// block sums the receiver just sent unread on the wire, desyncing the stream
/// against a real upstream peer.
#[derive(Default)]
struct SentFileTracker {
    /// `sent[ndx]` becomes true once entry `ndx` has been transferred at least
    /// once. Indexed by the flat file-list index, so a redo request for the
    /// same entry reads back its prior send.
    sent: Vec<bool>,
}

impl SentFileTracker {
    /// Returns true when `ndx` was already transferred, i.e. this request is a
    /// redo-pass resend (upstream `file->flags & FLAG_FILE_SENT`, sender.c:670).
    fn is_resend(&self, ndx: usize) -> bool {
        self.sent.get(ndx).copied().unwrap_or(false)
    }

    /// Records that `ndx` has now been transferred, so any later request for it
    /// is a resend (upstream `file->flags |= FLAG_FILE_SENT`, sender.c:903).
    fn mark_sent(&mut self, ndx: usize) {
        if ndx >= self.sent.len() {
            self.sent.resize(ndx + 1, false);
        }
        self.sent[ndx] = true;
    }
}

/// Source-file identity recorded in the file list, compared against a fresh
/// re-stat before `--remove-source-files` unlinks the source.
///
/// upstream: `sender.c:457` compares `st.st_size` / `st.st_mtime` /
/// `ST_MTIME_NSEC` against the file-list `F_LENGTH` / `modtime` / `F_MOD_NSEC`.
#[derive(Clone, Copy)]
struct RecordedSourceIdentity {
    size: u64,
    mtime: i64,
    mtime_nsec: u32,
}

/// Returns true when a freshly re-stat'd source no longer matches its recorded
/// file-list identity, mirroring the changed-file guard in upstream
/// `successful_send`: size, whole-second mtime, and sub-second mtime compared
/// only when the recorded timestamp carried nanoseconds (upstream gates the
/// nsec compare on `NSEC_BUMP`, i.e. a transmitted `FLAG_MOD_NSEC`).
///
/// upstream: sender.c:457-466
const fn source_changed_since_flist(
    recorded: RecordedSourceIdentity,
    current_size: u64,
    current_mtime: i64,
    current_mtime_nsec: u32,
) -> bool {
    recorded.size != current_size
        || recorded.mtime != current_mtime
        || (recorded.mtime_nsec != 0 && recorded.mtime_nsec != current_mtime_nsec)
}

/// Returns true when an append-mode source has shrunk below the length recorded
/// when the file list was built, so the sender must skip it instead of
/// appending. Appending only ever extends a file: a source now shorter than its
/// recorded `F_LENGTH` would leave the destination's preserved prefix
/// referencing bytes the source can no longer supply, corrupting the result.
///
/// The current on-disk length is read with a fresh `stat` (following symlinks,
/// matching the sender's `do_open_checklinks`). A `stat` failure - most
/// commonly a source that vanished since enumeration - returns false so the
/// per-branch open reports it through `record_open_failure` with the correct
/// vanished/general distinction, exactly as upstream reaches `map_file` only
/// after a successful `fstat`.
///
/// upstream: sender.c:840 - `if (append_mode > 0 && st.st_size < F_LENGTH(file))`
fn source_diminished_below_flist(source_path: &Path, flist_len: u64) -> bool {
    std::fs::metadata(source_path).is_ok_and(|meta| meta.len() < flist_len)
}

/// Re-stats a confirmed source relative to its parent directory and unlinks it
/// through that same descriptor, so the entry checked is the entry removed.
///
/// `parent` is the directory [`GeneratorContext::source_removal_parent`]
/// resolved; its error is `failed_op = "secure-open-parent"`, reported like any
/// other failure and never downgraded to a removal by path.
///
/// The re-stat compares what upstream compares: size, whole-second mtime, and
/// the sub-second part when the file list carried one. Then, unlike upstream,
/// it must also be `copied`, the file that was opened or, if none was, listed:
/// a file of another directory with the same size and time was never copied.
/// Only a swap between this stat and the unlink goes unnoticed. Where the
/// numbers differ and `on_fuse` says that `parent` is on a FUSE file system,
/// which may renumber a file, upstream's comparison alone decides.
///
/// # Upstream Reference
///
/// - `sender.c:436-440` - the `secure-open-parent` failure arm
/// - `sender.c:441-443` - `do_stat_atfd` / `do_lstat_atfd` on `dfd`
/// - `sender.c:457-466` - the size/mtime changed-file guard
/// - `sender.c:468` - `secure_remove_source_file(dfd, bname)`
/// - `sender.c:470-474` - the shared `failed:` label, where `ENOENT`
///   from ANY of the three operations is the benign "already removed" notice
#[cfg(unix)]
fn remove_confirmed_source(
    parent: io::Result<(std::os::fd::OwnedFd, std::ffi::OsString)>,
    display_name: &Path,
    recorded: RecordedSourceIdentity,
    copied: Option<fast_io::InodeId>,
    copy_links: bool,
    on_fuse: fn(std::os::fd::BorrowedFd<'_>) -> bool,
) -> SourceRemovalOutcome {
    use std::os::fd::AsFd as _;

    let (dirfd, leaf) = match parent {
        Ok(parent) => parent,
        Err(error) => return report_removal_failure("secure-open-parent", display_name, &error),
    };
    let restat = if copy_links {
        fast_io::fstatat_follow(dirfd.as_fd(), &leaf)
    } else {
        fast_io::fstatat_nofollow(dirfd.as_fd(), &leaf)
    };
    let current = match restat {
        Ok(meta) => meta,
        Err(error) => return report_removal_failure("re-lstat", display_name, &error),
    };
    if source_changed_since_flist(
        recorded,
        current.size(),
        current.mtime(),
        current.mtime_nsec() as u32,
    ) {
        return SourceRemovalOutcome::error_xfer(format!(
            "ERROR: Skipping sender remove for changed file: {}\n",
            display_name.display()
        ));
    }
    let present = fast_io::InodeId {
        dev: current.dev(),
        ino: current.ino(),
    };
    if !copied.is_some_and(|copied| copied.is_still(present, || on_fuse(dirfd.as_fd()))) {
        return SourceRemovalOutcome::error_xfer(format!(
            "ERROR: Skipping sender remove for changed file: {}\n",
            display_name.display()
        ));
    }
    match fast_io::unlinkat(dirfd.as_fd(), &leaf, fast_io::UnlinkFlags::File) {
        Ok(()) => {
            // upstream: sender.c:476-477 - INFO_GTE(REMOVE,1) success notice.
            info_log!(Remove, 1, "removing source {}", display_name.display());
            SourceRemovalOutcome::clean()
        }
        Err(error) => report_removal_failure("remove", display_name, &error),
    }
}

/// Windows has neither the `*at` family nor the ownership walk, so the re-stat
/// and the removal name the source by path.
#[cfg(not(unix))]
fn remove_confirmed_source(
    source_path: std::path::PathBuf,
    display_name: &Path,
    recorded: RecordedSourceIdentity,
    copy_links: bool,
) -> SourceRemovalOutcome {
    let restat = if copy_links {
        std::fs::metadata(&source_path)
    } else {
        std::fs::symlink_metadata(&source_path)
    };
    let current = match restat {
        Ok(meta) => meta,
        Err(error) => return report_removal_failure("re-lstat", display_name, &error),
    };

    let (size, mtime, mtime_nsec) = stat_identity(&current);
    if source_changed_since_flist(recorded, size, mtime, mtime_nsec) {
        return SourceRemovalOutcome::error_xfer(format!(
            "ERROR: Skipping sender remove for changed file: {}\n",
            display_name.display()
        ));
    }

    match std::fs::remove_file(source_path) {
        Ok(()) => {
            info_log!(Remove, 1, "removing source {}", display_name.display());
            SourceRemovalOutcome::clean()
        }
        Err(error) => report_removal_failure("remove", display_name, &error),
    }
}

/// Upstream's shared `failed:` label: `ENOENT` from the parent resolve, the
/// re-stat or the unlink alike is the benign "already removed" notice and no
/// error bit; anything else is `rsyserr(FERROR_XFER, ...)`, which upstream
/// turns into `got_xfer_error` -> exit 23.
///
/// upstream: `sender.c:470-474`
fn report_removal_failure(
    op: &str,
    display_name: &Path,
    error: &io::Error,
) -> SourceRemovalOutcome {
    if error.kind() == io::ErrorKind::NotFound {
        info_log!(
            Remove,
            1,
            "sender file already removed: {}",
            display_name.display()
        );
        return SourceRemovalOutcome::clean();
    }
    SourceRemovalOutcome::error_xfer(format!("{}\n", sender_op_failure(op, display_name, error)))
}

/// Extracts `(size, mtime_seconds, mtime_nanoseconds)` from a re-stat result in
/// the same representation the file list records, so the changed-file guard can
/// compare like-for-like across platforms.
#[cfg(any(test, not(unix)))]
fn stat_identity(metadata: &std::fs::Metadata) -> (u64, i64, u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec() as u32,
        )
    }
    #[cfg(not(unix))]
    {
        let (secs, nsec) = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()));
        (metadata.len(), secs, nsec)
    }
}

/// Test seam: drives [`GeneratorContext::run_transfer_loop`] over a reader and
/// writer held apart, as the loop's unit tests build them.
#[cfg(test)]
impl GeneratorContext {
    pub(super) fn run_transfer_loop_split<R: Read + BufferedInputHint, W: Write>(
        &mut self,
        reader: &mut R,
        writer: &mut crate::writer::ServerWriter<W>,
        progress: &mut Option<&mut dyn crate::TransferProgressCallback>,
        itemize: &mut Option<&mut dyn crate::ItemizeCallback>,
    ) -> io::Result<TransferLoopResult> {
        let mut io = IoBuf::new(reader, writer.take());
        let result = self.run_transfer_loop(&mut io, progress, itemize);
        *writer = io.into_parts().1;
        result
    }
}

#[cfg(test)]
mod parallel_delta_gate_tests {
    use super::{
        PARALLEL_DELTA_MIN_CHUNK_BYTES, PARALLEL_DELTA_MIN_FILE_BYTES, should_parallel_delta,
    };

    #[test]
    fn single_core_never_engages() {
        assert!(!should_parallel_delta(1 << 30, 4096, 1));
    }

    #[test]
    fn small_file_never_engages() {
        // One byte below the minimum file size stays sequential even with cores.
        assert!(!should_parallel_delta(
            PARALLEL_DELTA_MIN_FILE_BYTES - 1,
            4096,
            8
        ));
    }

    #[test]
    fn large_file_with_room_for_two_ranges_engages() {
        // 64 MiB with a 4 KiB block leaves the 1 MiB floor, so 64 ranges fit.
        assert!(should_parallel_delta(
            PARALLEL_DELTA_MIN_FILE_BYTES,
            4096,
            4
        ));
    }

    #[test]
    fn huge_block_length_raises_the_floor_and_blocks_the_split() {
        // A block so large that 64 blocks exceed half the file leaves room for
        // fewer than two ranges, so the gate stays closed even past the size
        // minimum. effective_min_chunk = block_length * 64.
        let block_length = (PARALLEL_DELTA_MIN_FILE_BYTES / 64) as u32; // 1 MiB
        // effective_min_chunk = 64 MiB == file_size, so file_size / chunk == 1.
        assert!(!should_parallel_delta(
            PARALLEL_DELTA_MIN_FILE_BYTES,
            block_length,
            8
        ));
    }

    #[test]
    fn min_chunk_floor_is_one_mib() {
        assert_eq!(PARALLEL_DELTA_MIN_CHUNK_BYTES, 1024 * 1024);
    }
}

#[cfg(test)]
mod sender_fstat_error_routing_tests {
    //! The sender fstats the just-opened source fd; upstream `sender.c`
    //! `do_fstat` exits `exit_cleanup(RERR_FILEIO)` (exit 11) when that fstat
    //! fails - a fatal abort, NOT the per-file `MSG_NO_SEND` skip used for an
    //! *open* failure. These tests pin the classification the transfer loop
    //! relies on to route the abort fatally with the correct exit code.
    use super::{is_protocol_violation, is_sender_fstat_error};
    use crate::generator::sender_fstat_error;
    use std::io;

    #[test]
    fn fstat_failure_is_routed_to_a_fatal_return() {
        // WHY: a regression that dropped the tag would send this error down the
        // `record_open_failure` skip arm (MSG_NO_SEND, at most exit 23) instead
        // of aborting - diverging from upstream's fatal RERR_FILEIO exit.
        let tagged = sender_fstat_error(&io::Error::from_raw_os_error(9)); // EBADF
        assert!(
            is_sender_fstat_error(&tagged),
            "an fstat failure must be recognised so the loop aborts, not skips"
        );
    }

    #[test]
    fn fstat_failure_pins_the_fileio_exit_code() {
        // WHY: observable exit-code fidelity. The tagged error carries
        // ErrorKind::Other and no ProtocolViolation tag, which is exactly what
        // the core exit-code mapper needs to yield RERR_FILEIO (11): the raw
        // errno alone (e.g. EACCES) would otherwise map to RERR_FILESELECT (3),
        // and a ProtocolViolation tag would map to RERR_PROTOCOL (2).
        let tagged = sender_fstat_error(&io::Error::from_raw_os_error(13)); // EACCES
        assert_eq!(tagged.kind(), io::ErrorKind::Other);
        assert!(
            !is_protocol_violation(&tagged),
            "the fstat abort maps to RERR_FILEIO, never RERR_PROTOCOL"
        );
    }

    #[test]
    fn ordinary_open_failure_is_not_treated_as_an_fstat_abort() {
        // WHY: an open() failure (vanished/permission) must keep the
        // MSG_NO_SEND skip semantics; only a genuine fstat failure aborts.
        let open_err = io::Error::from_raw_os_error(2); // ENOENT
        assert!(!is_sender_fstat_error(&open_err));
    }

    #[test]
    fn device_guard_abort_is_not_treated_as_an_fstat_abort() {
        // WHY: the device-guard abort (RERR_PROTOCOL) and the fstat abort
        // (RERR_FILEIO) both return fatally but must stay distinct so each keeps
        // its own exit code; the classifiers must not cross-detect.
        let protocol_err = protocol::protocol_violation("attempt to copy device contents");
        assert!(!is_sender_fstat_error(&protocol_err));
        assert!(is_protocol_violation(&protocol_err));
    }

    #[test]
    fn diagnostic_carries_the_sender_role_trailer() {
        // WHY: the fatal error surfaces to the client; it must mirror upstream's
        // "fstat failed" wording and carry oc's [sender] role trailer.
        let tagged = sender_fstat_error(&io::Error::from_raw_os_error(9));
        let text = tagged.to_string();
        assert!(text.contains("fstat failed"), "unexpected message: {text}");
        assert!(text.contains("[sender"), "missing role trailer: {text}");
    }
}

#[cfg(test)]
mod sender_remove_guard_tests {
    use super::{
        RecordedSourceIdentity, sender_op_failure, source_changed_since_flist, stat_identity,
    };
    use std::io;
    use std::path::Path;

    #[test]
    fn re_lstat_failure_leaves_the_path_unquoted() {
        // Output fidelity: upstream sender.c:474 emits the path with a bare
        // %s, never full_fname(), so the diagnostic carries no surrounding
        // quotes. This fails on the pre-fix code that wrapped the path in `"`.
        let error = io::Error::from_raw_os_error(13);
        let msg = sender_op_failure("re-lstat", Path::new("src/data.bin"), &error);
        assert!(
            msg.starts_with("rsync: [sender] sender failed to re-lstat src/data.bin: "),
            "unexpected diagnostic: {msg}"
        );
        assert!(!msg.contains('"'), "path must not be quoted: {msg}");
    }

    #[test]
    fn remove_failure_leaves_the_path_unquoted() {
        // Same bare-%s contract as re-lstat: the "remove" op word is the only
        // difference upstream, and the path is still emitted unquoted.
        let error = io::Error::from_raw_os_error(13);
        let msg = sender_op_failure("remove", Path::new("src/data.bin"), &error);
        assert!(
            msg.starts_with("rsync: [sender] sender failed to remove src/data.bin: "),
            "unexpected diagnostic: {msg}"
        );
        assert!(!msg.contains('"'), "path must not be quoted: {msg}");
    }

    fn recorded(size: u64, mtime: i64, mtime_nsec: u32) -> RecordedSourceIdentity {
        RecordedSourceIdentity {
            size,
            mtime,
            mtime_nsec,
        }
    }

    #[test]
    fn unchanged_source_is_removable() {
        // Data safety: a source that still matches its file-list identity is the
        // one we transferred, so upstream successful_send unlinks it.
        let r = recorded(1024, 1_700_000_000, 500);
        assert!(!source_changed_since_flist(r, 1024, 1_700_000_000, 500));
    }

    #[test]
    fn grown_source_is_not_removed() {
        // Data safety: the user appended to the file after it entered the flist;
        // removing it now would destroy data we never sent (sender.c:457).
        let r = recorded(1024, 1_700_000_000, 0);
        assert!(source_changed_since_flist(r, 2048, 1_700_000_000, 0));
    }

    #[test]
    fn retouched_source_is_not_removed() {
        // Data safety: same size but a newer mtime means the file was rewritten
        // in place; upstream refuses the remove (sender.c:457 st_mtime compare).
        let r = recorded(1024, 1_700_000_000, 0);
        assert!(source_changed_since_flist(r, 1024, 1_700_000_500, 0));
    }

    #[test]
    fn subsecond_change_is_detected_when_flist_carried_nsec() {
        // Upstream compares nanoseconds only when the flist entry carried them
        // (NSEC_BUMP); a nonzero recorded nsec makes the compare active.
        let r = recorded(1024, 1_700_000_000, 500);
        assert!(source_changed_since_flist(r, 1024, 1_700_000_000, 999));
    }

    #[test]
    fn subsecond_change_is_ignored_when_flist_lacked_nsec() {
        // With no recorded sub-second component the nsec compare must not fire,
        // or every second-granularity source would be spuriously kept.
        let r = recorded(1024, 1_700_000_000, 0);
        assert!(!source_changed_since_flist(r, 1024, 1_700_000_000, 999));
    }

    #[test]
    fn stat_identity_reads_size_and_mtime() {
        // The guard must read back the very identity it wrote, so a freshly
        // created file compares equal to its own recorded attributes.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        std::fs::write(&path, b"hello world").expect("write");
        let meta = std::fs::symlink_metadata(&path).expect("stat");
        let (size, mtime, mtime_nsec) = stat_identity(&meta);
        assert_eq!(size, 11);
        let r = recorded(size, mtime, mtime_nsec);
        assert!(!source_changed_since_flist(r, size, mtime, mtime_nsec));
    }
}

/// The `--remove-source-files` unlink must land on the entry the re-stat
/// confirmed, and must not be steerable out of the confinement root by a
/// directory symlink planted above the leaf.
///
/// These cells install a process-global confinement session
/// (`fast_io::confinement::install_session`), which is sound only because
/// nextest runs one process per test.
///
/// # Why the fixture uses a symlink the test itself owns
///
/// The ownership walk deliberately FOLLOWS a symlink owned by root or by our
/// own euid - that is the operator's own layout, and refusing it would break
/// every ordinary deployment. So a non-root fixture cannot make the walk refuse
/// on ownership grounds, and a cell built that way would be inert. What it can
/// exercise is the other half of the same walk: the confinement-root judgement,
/// which asks where the leaf LANDS and does not care who owns the link. That is
/// exactly upstream's daemon arm, where `secure_sender_parent_fd()` anchors at
/// `module_dir` so a parent flipped to point outside the module cannot be
/// walked through.
///
/// upstream: `sender.c:410` `successful_send()`
#[cfg(all(test, unix))]
mod sender_remove_confinement_tests {
    use super::{RecordedSourceIdentity, remove_confirmed_source, stat_identity};
    use fast_io::confinement::{
        Activation, DaemonState, LocalInsecureLinks, Role, install_session,
    };
    use std::path::Path;

    /// Publish `root` as the session's confinement root, the way a daemon
    /// publishes its module root before serving a request.
    fn confine_to(root: &Path) {
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(root.to_path_buf()),
        });
    }

    /// The parent a daemon resolves for `path`.
    fn parent_of(path: &Path) -> std::io::Result<(std::os::fd::OwnedFd, std::ffi::OsString)> {
        fast_io::owner_trusted_parent_kind(path, fast_io::confinement::PathKind::Confined)
    }

    /// The file at `path`, as the listing or the open would have recorded it.
    fn inode_of(path: &Path) -> Option<fast_io::InodeId> {
        fast_io::InodeId::of(&std::fs::symlink_metadata(path).expect("stat the source"))
    }

    /// The identity the file list would have recorded for `path`.
    fn recorded_for(path: &Path) -> RecordedSourceIdentity {
        let meta = std::fs::symlink_metadata(path).expect("stat the source");
        let (size, mtime, mtime_nsec) = stat_identity(&meta);
        RecordedSourceIdentity {
            size,
            mtime,
            mtime_nsec,
        }
    }

    /// A parent component flipped to point outside the confinement root must
    /// not be walked through, so the file it leads to is NOT the file removed.
    ///
    /// WHY this matters and not merely "an unlink failed": the sender decided
    /// to delete an entry inside the module. Resolving that decision through
    /// `AT_FDCWD` on the path string re-walks every component at unlink time,
    /// so whoever controls a parent directory name controls which inode the
    /// deletion lands on - here, a file the transfer never touched and that
    /// lives outside the served module entirely. The pre-fix code removes it.
    #[test]
    fn a_parent_symlink_out_of_the_root_cannot_steer_the_removal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("module");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).expect("mkdir module");
        std::fs::create_dir(&outside).expect("mkdir outside");
        let victim = outside.join("data.bin");
        std::fs::write(&victim, b"not ours to delete").expect("write the victim");
        // The parent the sender's path names, pointing out of the module.
        std::os::unix::fs::symlink("../outside", root.join("sub")).expect("plant the symlink");
        let spelled = root.join("sub").join("data.bin");
        // Recorded identity MATCHES, so the changed-file guard cannot be what
        // saves the victim - only the confined resolve can.
        let recorded = recorded_for(&spelled);

        confine_to(&root);
        let copied = inode_of(&victim);
        let outcome = remove_confirmed_source(
            parent_of(&spelled),
            &spelled,
            recorded,
            copied,
            false,
            |_| false,
        );

        assert!(
            victim.exists(),
            "the out-of-root file was removed: the unlink followed the planted parent symlink"
        );
        assert_ne!(
            outcome.io_error, 0,
            "a refused parent is upstream's secure-open-parent failure (FERROR_XFER -> exit 23)"
        );
        assert!(
            outcome
                .error_xfer
                .as_deref()
                .is_some_and(|text| text.contains("secure-open-parent")),
            "the refusal must carry upstream's failed_op text so the caller can \
             emit it at FERROR_XFER (sender.c:436-440,470-474)"
        );
    }

    /// The companion that keeps the cell above honest: an ordinary source
    /// inside the root is still removed, and reports no error.
    ///
    /// Without this, "confine everything" and "refuse everything" would look
    /// identical - and refusing every removal would silently turn
    /// `--remove-source-files` into a no-op.
    #[test]
    fn an_ordinary_in_root_source_is_still_removed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("module");
        std::fs::create_dir_all(root.join("sub")).expect("mkdir module/sub");
        let source = root.join("sub").join("data.bin");
        std::fs::write(&source, b"sent and confirmed").expect("write the source");
        let recorded = recorded_for(&source);
        let copied = inode_of(&source);

        confine_to(&root);
        let outcome =
            remove_confirmed_source(parent_of(&source), &source, recorded, copied, false, |_| {
                false
            });

        assert_eq!(
            outcome.io_error, 0,
            "an in-root removal must report no error"
        );
        assert!(
            outcome.error_xfer.is_none(),
            "a clean removal must not queue an FERROR_XFER diagnostic"
        );
        assert!(!source.exists(), "the confirmed source was not removed");
    }

    /// The fd-relative re-stat must still be a re-stat: a source rewritten
    /// since it entered the file list is kept, exactly as on the path-based
    /// arm (sender.c:457-466). A stat that compared nothing would delete it.
    #[test]
    fn a_source_that_changed_since_the_flist_is_kept() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("module");
        std::fs::create_dir_all(root.join("sub")).expect("mkdir module/sub");
        let source = root.join("sub").join("data.bin");
        std::fs::write(&source, b"short").expect("write the source");
        let mut recorded = recorded_for(&source);
        let copied = inode_of(&source);
        // The file list saw a longer file than the one on disk now.
        recorded.size += 4096;

        confine_to(&root);
        let outcome =
            remove_confirmed_source(parent_of(&source), &source, recorded, copied, false, |_| {
                false
            });

        assert_ne!(
            outcome.io_error, 0,
            "a changed source is FERROR_XFER -> exit 23"
        );
        assert!(
            outcome
                .error_xfer
                .as_deref()
                .is_some_and(|text| text.contains("Skipping sender remove for changed file")),
            "upstream reports the changed-file refusal at FERROR_XFER, not on \
             local stderr (sender.c:457-466)"
        );
        assert!(source.exists(), "a changed source must not be removed");
    }

    /// A FUSE file system may renumber a file while it exists. Refusing there
    /// would keep every source, so size and time decide, as in 3.5.2. On any
    /// other file system, or on another device, other numbers are another file.
    #[test]
    fn a_renumbered_source_is_removed_only_on_fuse() {
        const RENUMBERED: (u64, u64) = (0, 1);
        const OTHER_DEVICE: (u64, u64) = (1, 0);
        for (change, on_fuse, grown, removed) in [
            (RENUMBERED, true, false, true),
            (RENUMBERED, false, false, false),
            (OTHER_DEVICE, true, false, false),
            (RENUMBERED, true, true, false),
        ] {
            let cell = format!("{change:?} fuse={on_fuse} grown={grown}");
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path().join("module");
            std::fs::create_dir(&root).expect("mkdir module");
            let source = root.join("data.bin");
            std::fs::write(&source, b"sent").expect("write the source");
            let mut recorded = recorded_for(&source);
            recorded.size += u64::from(grown);
            let copied = inode_of(&source).map(|now| fast_io::InodeId {
                dev: now.dev ^ change.0,
                ino: now.ino ^ change.1,
            });

            confine_to(&root);
            let outcome = remove_confirmed_source(
                parent_of(&source),
                &source,
                recorded,
                copied,
                false,
                if on_fuse { |_| true } else { |_| false },
            );

            assert_eq!(source.exists(), !removed, "{cell}");
            assert_eq!(outcome.io_error == 0, removed, "{cell}");
            assert_eq!(
                outcome
                    .error_xfer
                    .is_some_and(|text| text.contains("Skipping sender remove for changed file")),
                !removed,
                "{cell}"
            );
        }
    }

    /// A source that vanished before the confirmation arrived is upstream's
    /// benign "already removed" notice, not an error bit - the shared `failed:`
    /// label folds `ENOENT` from the parent resolve and the re-stat alike into
    /// the same `FINFO` (sender.c:470-473).
    #[test]
    fn a_vanished_source_is_not_an_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("module");
        std::fs::create_dir_all(root.join("sub")).expect("mkdir module/sub");
        let source = root.join("sub").join("data.bin");
        std::fs::write(&source, b"transient").expect("write the source");
        let recorded = recorded_for(&source);
        let copied = inode_of(&source);
        std::fs::remove_file(&source).expect("the source vanishes");

        confine_to(&root);

        let outcome =
            remove_confirmed_source(parent_of(&source), &source, recorded, copied, false, |_| {
                false
            });
        assert_eq!(
            outcome.io_error, 0,
            "ENOENT is the benign FINFO notice, never an error bit"
        );
        assert!(
            outcome.error_xfer.is_none(),
            "the benign already-removed notice is FINFO, never FERROR_XFER"
        );
    }
}

#[cfg(test)]
mod sender_diminished_guard_tests {
    use super::source_diminished_below_flist;

    /// A source that shrank below the length recorded in the file list must be
    /// skipped: appending only extends a file, so re-sending a now-shorter
    /// source would corrupt the destination's preserved prefix
    /// (sender.c:841 `st.st_size < F_LENGTH(file)`).
    #[test]
    fn shrunk_source_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        // File list recorded 1024 bytes; the source is now only 512 on disk.
        std::fs::write(&path, vec![0u8; 512]).expect("write");
        assert!(source_diminished_below_flist(&path, 1024));
    }

    /// An unchanged source (on-disk length equals its recorded length) is a
    /// normal append and must proceed - the guard fires strictly below, so
    /// equality never skips (upstream uses `<`, not `<=`).
    #[test]
    fn equal_length_source_proceeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        std::fs::write(&path, vec![0u8; 1024]).expect("write");
        assert!(!source_diminished_below_flist(&path, 1024));
    }

    /// A source that grew after enumeration still appends normally: it can
    /// supply every recorded byte plus more, so there is nothing to skip.
    #[test]
    fn grown_source_proceeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src.bin");
        std::fs::write(&path, vec![0u8; 4096]).expect("write");
        assert!(!source_diminished_below_flist(&path, 1024));
    }

    /// A stat failure (here, a vanished source) must NOT skip via the diminished
    /// path: returning false defers to the per-branch open, which reports the
    /// vanished/general distinction through `record_open_failure`, mirroring
    /// upstream reaching the diminished check only after a successful `fstat`.
    #[test]
    fn missing_source_defers_to_open_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("does-not-exist.bin");
        assert!(!source_diminished_below_flist(&path, 1024));
    }
}

#[cfg(test)]
mod phase2_guard_tests {
    //! Terminal-phase abort guard for the sender loop.
    //!
    //! upstream: sender.c:664-669 - once `send_files()` has advanced into phase
    //! 2 (the final phase, where the sender has already emitted its own phase
    //! done and only drains the receiver's end-of-phase `NDX_DONE`
    //! acknowledgements), a valid in-range transfer request is a protocol
    //! violation. Upstream prints `got transfer request in phase 2 [who_am_i]`
    //! and `exit_cleanup(RERR_PROTOCOL)`. These tests pin that the loop aborts
    //! loud (a typed error, not a hang or silent service) while the normal
    //! phase-completion `NDX_DONE` sequence still returns `Ok`.

    use std::ffi::OsString;
    use std::io::{self, Cursor};
    use std::path::PathBuf;

    use protocol::ProtocolVersion;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};

    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    // The crafted-wire tests feed a plain in-memory cursor, which has no
    // peekable frame buffer: it keeps the conservative pre-read flush (the
    // trait default), so these tests exercise the unchanged flush cadence.
    impl crate::reader::BufferedInputHint for Cursor<Vec<u8>> {}

    /// `ITEM_TRANSFER` (0x8000) as its 2-byte little-endian wire encoding, the
    /// shortint iflags the receiver sends for a real file transfer request
    /// (proto >= 29, `item_flags.rs::read`).
    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];

    fn test_handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// Builds a generator over a single source file so wire NDX 0 is a valid,
    /// in-range transfer request.
    fn generator_with_one_file() -> (tempfile::TempDir, GeneratorContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("only.txt");
        std::fs::write(&file, b"payload").expect("write source");

        let handshake = test_handshake();
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(&file)],
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[PathBuf::from(&file)])
            .expect("build file list");
        (dir, ctx)
    }

    /// Drives the sender loop to completion over a crafted receiver wire stream,
    /// returning the loop result and the bytes the sender wrote back.
    fn drive(ctx: &mut GeneratorContext, incoming: Vec<u8>) -> io::Result<()> {
        let mut reader = Cursor::new(incoming);
        let mut writer = ServerWriter::new_plain(Vec::new());
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
        ctx.run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)
            .map(|_| ())
    }

    /// Every negative NDX the sender does not itself define is a protocol
    /// violation, not a marker to skip.
    ///
    /// upstream: rsync.c:349-359 - the `if (!inc_recurse || am_sender)` gate
    /// runs BEFORE the NDX_FLIST_EOF branch (:359) and the sub-list branch
    /// (:365), so a sender rejects all three with
    /// `exit_cleanup(RERR_PROTOCOL)`. Only a receiver inside the INC_RECURSE
    /// window may grow its file list from the stream.
    ///
    /// Each case previously logged at debug level and `continue`d, so a peer
    /// could desync this loop with no diagnostic and no exit code. The whole
    /// suite passed either way, which is why the divergence survived.
    fn assert_sender_rejects_negative_ndx(marker: i32, case: &str) {
        let (_dir, mut ctx) = generator_with_one_file();

        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, marker).expect("write marker");

        let err = drive(&mut ctx, wire).expect_err(case);
        let rendered = err.to_string();
        assert!(
            rendered.contains(&format!("Invalid file index: {marker}")),
            "{case}: expected upstream's rejection text, got {rendered}"
        );
    }

    #[test]
    fn sender_rejects_flist_eof_as_protocol_violation() {
        assert_sender_rejects_negative_ndx(
            protocol::codec::NDX_FLIST_EOF,
            "NDX_FLIST_EOF reaches a sender only from a broken peer",
        );
    }

    #[test]
    fn sender_rejects_sublist_index_as_protocol_violation() {
        // A directory sub-list request: upstream's dir_ndx encoding, which only
        // an INC_RECURSE receiver may consume.
        assert_sender_rejects_negative_ndx(
            protocol::codec::NDX_FLIST_OFFSET - 3,
            "a sub-list index reaches a sender only from a broken peer",
        );
    }

    #[test]
    fn sender_rejects_unknown_negative_ndx_as_protocol_violation() {
        assert_sender_rejects_negative_ndx(-42, "unknown negative NDX");
    }

    /// Non-vacuity companion: the rejection must not swallow the one negative
    /// marker upstream DOES handle above the gate (rsync.c:342-347), or the
    /// fix would turn a legitimate frame into a fatal.
    #[test]
    fn sender_still_accepts_del_stats_then_done() {
        let (_dir, mut ctx) = generator_with_one_file();

        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, protocol::codec::NDX_DEL_STATS)
            .expect("write del stats marker");
        protocol::DeleteStats {
            files: 2,
            dirs: 1,
            symlinks: 0,
            devices: 0,
            specials: 0,
        }
        .write_to(&mut wire)
        .expect("write del stats");
        ndx.write_ndx_done(&mut wire).expect("write done");
        ndx.write_ndx_done(&mut wire).expect("write done");
        ndx.write_ndx_done(&mut wire).expect("write done");

        drive(&mut ctx, wire).expect("NDX_DEL_STATS is handled above the gate");
    }

    /// Feeds one item frame (`ndx` + 2-byte iflags) and asserts the sender
    /// ends on upstream's `flist_for_ndx()` refusal:
    /// `File-list index %d not in %d - %d (read_ndx_and_attrs)`, tagged for
    /// RERR_PROTOCOL (rsync.c:399, rsync.c:1064-1068).
    fn assert_sender_refuses_index(ndx: i32, iflags: [u8; 2]) {
        let (_dir, mut ctx) = generator_with_one_file();
        let last = ctx.file_list().len() as i32 - 1;
        let mut codec = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        codec.write_ndx(&mut wire, ndx).expect("write ndx");
        wire.extend_from_slice(&iflags);
        let err = drive(&mut ctx, wire).expect_err("an index no list owns");
        let text = err.to_string();
        assert!(
            text.starts_with(&format!(
                "File-list index {ndx} not in -1 - {last} (read_ndx_and_attrs) "
            )),
            "{text}"
        );
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "must map to RERR_PROTOCOL (2), not a stream error"
        );
    }

    /// A non-transfer item (iflags without ITEM_TRANSFER) names an entry as
    /// much as a transfer request does: upstream validates every index
    /// read_ndx_and_attrs() returns. The sender used to echo such an index
    /// back without checking it.
    #[test]
    fn sender_refuses_a_non_transfer_index_one_past_the_list() {
        assert_sender_refuses_index(1, [0, 0]);
    }

    #[test]
    fn sender_refuses_a_transfer_request_one_past_the_list() {
        assert_sender_refuses_index(1, ITEM_TRANSFER_LE);
    }

    #[test]
    fn sender_refuses_the_largest_index() {
        assert_sender_refuses_index(i32::MAX, [0, 0]);
    }

    /// Non-vacuity companion: the last in-range index still itemizes and the
    /// session runs to completion.
    #[test]
    fn sender_accepts_a_non_transfer_item_for_the_last_entry() {
        let (_dir, mut ctx) = generator_with_one_file();
        let last = ctx.file_list().len() as i32 - 1;
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, last).expect("write ndx");
        wire.extend_from_slice(&[0, 0]);
        ndx.write_ndx_done(&mut wire).expect("write done");
        ndx.write_ndx_done(&mut wire).expect("write done");
        ndx.write_ndx_done(&mut wire).expect("write done");
        drive(&mut ctx, wire).expect("an in-range itemize frame is served");
    }

    /// Runs the sender loop over one NDX_DEL_STATS frame and the three phase
    /// NDX_DONEs, returning the frame bytes and everything the sender wrote.
    fn del_stats_round_trip(client_mode: bool) -> (Vec<u8>, Vec<u8>) {
        let (_dir, mut ctx) = generator_with_one_file();
        ctx.config.connection.client_mode = client_mode;
        let mut frame = Vec::new();
        MonotonicNdxWriter::new(32)
            .write_ndx(&mut frame, protocol::codec::NDX_DEL_STATS)
            .expect("write del stats marker");
        protocol::DeleteStats {
            files: 2,
            dirs: 1,
            symlinks: 0,
            devices: 0,
            specials: 0,
        }
        .write_to(&mut frame)
        .expect("write del stats");
        let mut wire = frame.clone();
        let mut ndx = MonotonicNdxWriter::new(32);
        ndx.write_ndx_done(&mut wire).expect("write done");
        ndx.write_ndx_done(&mut wire).expect("write done");
        ndx.write_ndx_done(&mut wire).expect("write done");
        let mut out = Vec::new();
        let mut writer = ServerWriter::new_plain(&mut out);
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
        ctx.run_transfer_loop_split(
            &mut Cursor::new(wire),
            &mut writer,
            &mut progress,
            &mut itemize,
        )
        .expect("NDX_DEL_STATS is handled above the gate");
        drop(writer);
        (frame, out)
    }

    /// upstream: rsync.c:344-346 - `if (am_sender && am_server)
    /// write_del_stats(f_out)`. In a pull the client's generator does the
    /// deleting and its counters reach the client's receiver only through
    /// this echo, so without it the client reports "Number of deleted files:
    /// 0" however many it removed.
    #[test]
    fn server_sender_echoes_del_stats_back_to_the_client() {
        let (frame, out) = del_stats_round_trip(false);
        assert!(
            out.starts_with(&frame),
            "the echo must be the first thing written: {out:?}"
        );
    }

    /// The echo is the server's alone: a client sender (push) is talking to
    /// a receiver that already owns the counters.
    #[test]
    fn client_sender_does_not_echo_del_stats() {
        let (frame, out) = del_stats_round_trip(true);
        assert!(!out.starts_with(&frame), "unexpected echo: {out:?}");
    }

    #[test]
    fn transfer_request_in_phase_2_aborts_with_protocol_error() {
        let (_dir, mut ctx) = generator_with_one_file();

        // Two NDX_DONEs advance the sender 0 -> 1 -> 2; the following in-range
        // request (NDX 0 + ITEM_TRANSFER iflags) must never arrive in phase 2.
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx_done(&mut wire).unwrap();
        ndx.write_ndx_done(&mut wire).unwrap();
        ndx.write_ndx(&mut wire, 0).unwrap();
        wire.extend_from_slice(&ITEM_TRANSFER_LE);

        let err = drive(&mut ctx, wire).expect_err("phase-2 request must abort");
        // upstream sender.c:668 exit_cleanup(RERR_PROTOCOL) (exit 2). oc tags the
        // InvalidData error as a ProtocolViolation so the core exit-code mapper
        // yields RERR_PROTOCOL(2), not RERR_STREAMIO(12). The wire kind and text
        // stay identical to the receiver's goodbye NDX_DONE guard.
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "phase-2 abort must be tagged RERR_PROTOCOL"
        );
        assert!(
            err.to_string().contains("got transfer request in phase 2"),
            "unexpected message: {err}"
        );
    }

    /// upstream: sender.c:578 - read_ndx_and_attrs() has no EOF tolerance in
    /// any phase or under --dry-run; io.c:whine_about_eof() ends the run.
    #[test]
    fn receiver_eof_after_phase_0_is_an_error() {
        for dry_run in [false, true] {
            let (_dir, mut ctx) = generator_with_one_file();
            ctx.config.flags.dry_run = dry_run;
            let mut wire = Vec::new();
            MonotonicNdxWriter::new(32)
                .write_ndx_done(&mut wire)
                .expect("write done");
            let err = drive(&mut ctx, wire).expect_err("EOF in phase 1 must fail");
            assert_eq!(
                err.kind(),
                io::ErrorKind::UnexpectedEof,
                "dry_run={dry_run}"
            );
        }
    }
    /// upstream: rsync.c:344 calls main.c:266 read_del_stats(), whose varint
    /// reads make a frame cut short by the peer fatal under --dry-run too.
    #[test]
    fn receiver_eof_inside_del_stats_is_an_error_under_dry_run() {
        let (_dir, mut ctx) = generator_with_one_file();
        ctx.config.flags.dry_run = true;
        let mut wire = Vec::new();
        MonotonicNdxWriter::new(32)
            .write_ndx(&mut wire, protocol::codec::NDX_DEL_STATS)
            .expect("write del stats marker");
        let err = drive(&mut ctx, wire).expect_err("truncated NDX_DEL_STATS must fail");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
    #[test]
    fn phase_completion_ndx_done_sequence_succeeds() {
        let (_dir, mut ctx) = generator_with_one_file();

        // The normal end-of-transfer sequence: one NDX_DONE per phase boundary
        // (0 -> 1, 1 -> 2, 2 -> break past max_phase). No transfer request ever
        // arrives, so the loop completes without tripping the phase-2 guard.
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx_done(&mut wire).unwrap();
        ndx.write_ndx_done(&mut wire).unwrap();
        ndx.write_ndx_done(&mut wire).unwrap();

        drive(&mut ctx, wire).expect("clean phase completion");
    }
}

#[cfg(test)]
mod non_regular_request_guard_tests {
    //! The sender's half of upstream's `ITEM_TRANSFER` non-regular guard.
    //!
    //! upstream: rsync.c:441-449 - inside `read_ndx_and_attrs()`, once the
    //! attribute tail has decoded `ITEM_TRANSFER`, an index that does not name
    //! a regular file (`i < 0 || !S_ISREG(cur_flist->files[i]->mode)`) prints
    //! `received request to transfer non-regular file: %d [%s]` and aborts with
    //! `exit_cleanup(RERR_PROTOCOL)`. The guard runs on BOTH ends that read a
    //! request/echo; these tests pin the sender's request-read site, whose
    //! pre-fix behaviour would have serviced the frame up to the silent
    //! `!file_entry.is_file()` skip - no diagnostic, no exit code.

    use std::ffi::OsString;
    use std::io::{self, Cursor};
    use std::path::PathBuf;

    use protocol::ProtocolVersion;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};

    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::receiver::SumHead;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// `ITEM_TRANSFER` (0x8000) as its 2-byte little-endian wire encoding.
    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];

    fn test_handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// Builds a sender over a single source file so wire NDX 0 is a valid,
    /// in-range request.
    fn generator_with_one_file() -> (tempfile::TempDir, GeneratorContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("only.txt");
        std::fs::write(&file, b"payload").expect("write source");

        let handshake = test_handshake();
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(&file)],
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[PathBuf::from(&file)])
            .expect("build file list");
        (dir, ctx)
    }

    /// Drives the sender loop over a crafted receiver stream.
    fn drive(ctx: &mut GeneratorContext, incoming: Vec<u8>) -> io::Result<usize> {
        let mut reader = Cursor::new(incoming);
        let mut writer = ServerWriter::new_plain(Vec::new());
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
        ctx.run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)
            .map(|result| result.files_transferred)
    }

    /// An `ITEM_TRANSFER` request naming an entry whose mode is `S_IFLNK` (or
    /// any other non-`S_IFREG` type) must abort with upstream's diagnostic and
    /// `RERR_PROTOCOL` - never fall through to the silent skip.
    fn assert_sender_refuses_mode(mode: u32, case: &str) {
        let (_dir, mut ctx) = generator_with_one_file();
        ctx.file_list[0].set_mode(mode);

        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("write request ndx");
        wire.extend_from_slice(&ITEM_TRANSFER_LE);

        let err = drive(&mut ctx, wire).expect_err(case);
        assert_eq!(
            err.to_string(),
            "received request to transfer non-regular file: 0 [sender]",
            "{case}: upstream's rejection line with who_am_i() naming the sender"
        );
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "{case}: the abort must map to RERR_PROTOCOL"
        );
    }

    #[test]
    fn sender_refuses_transfer_request_for_a_symlink_entry() {
        assert_sender_refuses_mode(0o120777, "a symlink is not transferable");
    }

    #[test]
    fn sender_refuses_transfer_request_for_a_directory_entry() {
        assert_sender_refuses_mode(0o040755, "a directory is not transferable");
    }

    /// NON-VACUITY COMPANION: the same request against the entry's real
    /// regular-file mode passes the guard and completes a whole-file transfer.
    ///
    /// Without this, the guard could be written to refuse every ITEM_TRANSFER
    /// frame and the refusal tests above would still pass.
    #[test]
    fn regular_entry_request_passes_the_guard_and_transfers() {
        let (_dir, mut ctx) = generator_with_one_file();

        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("write request ndx");
        wire.extend_from_slice(&ITEM_TRANSFER_LE);
        // An empty sum_head: no basis, whole-file send.
        SumHead::new(0, 0, 0, 0).write(&mut wire).expect("sum_head");
        // Three NDX_DONEs drain phases 0 -> 1 -> 2 -> break past max_phase.
        ndx.write_ndx_done(&mut wire).expect("done");
        ndx.write_ndx_done(&mut wire).expect("done");
        ndx.write_ndx_done(&mut wire).expect("done");

        let files = drive(&mut ctx, wire).expect("a regular file must still transfer");
        assert_eq!(files, 1, "the guard must not swallow a legitimate request");
    }
}

#[cfg(test)]
mod proto29_keepalive_tests {
    //! The sender's protocol-29 keep-alive branch (rsync.c:392-396).
    //!
    //! A <=3.0.x generator running `--timeout` writes `NDX == cur_flist->used`
    //! followed by `iflags == ITEM_IS_NEW` as its keep-alive (3.0.9
    //! io.c:1041-1056). The sender consumes the frame, answers with its own
    //! keepalive (`if (am_sender) maybe_send_keepalive(time(NULL),
    //! MSK_ALLOW_FLUSH)`, rsync.c:394-395) and re-enters the read loop.

    use std::ffi::OsString;
    use std::io::{self, Cursor, Write};
    use std::path::PathBuf;

    use protocol::ProtocolVersion;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};

    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// `ITEM_IS_NEW` (0x2000) as its 2-byte little-endian wire encoding.
    const ITEM_IS_NEW_LE: [u8; 2] = [0x00, 0x20];

    /// The empty `MSG_DATA` keepalive on the wire: a 4-byte multiplex header
    /// with payload length 0 and tag `MPLEX_BASE + MSG_DATA` (7). This is the
    /// exact frame upstream's `maybe_send_keepalive` emits (io.c:1771).
    const EMPTY_MSG_DATA_FRAME: [u8; 4] = [0x00, 0x00, 0x00, 0x07];

    /// Builds a sender at `protocol` over a single source file, so the
    /// keep-alive NDX (`cur_flist->used`) is 1.
    pub(super) fn generator_at(protocol: u8) -> (tempfile::TempDir, GeneratorContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("only.txt");
        std::fs::write(&file, b"payload").expect("write source");

        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(protocol).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(protocol).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(&file)],
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[PathBuf::from(&file)])
            .expect("build file list");
        (dir, ctx)
    }

    /// Drives the sender loop over a MULTIPLEXED writer (the production shape:
    /// the server-to-client stream is multiplexed at every supported protocol)
    /// and returns the exact bytes it wrote.
    pub(super) fn drive_multiplexed(
        ctx: &mut GeneratorContext,
        incoming: Vec<u8>,
    ) -> io::Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        {
            let mut reader = Cursor::new(incoming);
            let mut writer = ServerWriter::new_plain(&mut out).activate_multiplex()?;
            let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
            let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
            ctx.run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)?;
            writer.flush()?;
        }
        Ok(out)
    }

    /// Three `NDX_DONE`s: enough to drain every phase and end the loop.
    fn push_phase_dones(ndx: &mut MonotonicNdxWriter, wire: &mut Vec<u8>) {
        ndx.write_ndx_done(wire).expect("done");
        ndx.write_ndx_done(wire).expect("done");
        ndx.write_ndx_done(wire).expect("done");
    }

    /// At protocol 29 the keep-alive frame is consumed and answered with
    /// exactly one empty `MSG_DATA` keepalive; the rest of the session is
    /// byte-identical to one without the frame.
    ///
    /// The A/B against the frame-less control pins "nothing else changed": the
    /// reply may not displace, reorder or duplicate any other output, and the
    /// control arm doubles as the no-trigger non-vacuity check (no keep-alive
    /// frame in, no reply bytes out).
    #[test]
    fn proto29_sender_answers_the_keepalive_and_stream_is_otherwise_unchanged() {
        let mut control_ndx = MonotonicNdxWriter::new(29);
        let mut control = Vec::new();
        push_phase_dones(&mut control_ndx, &mut control);
        let (_dir_a, mut ctx_a) = generator_at(29);
        let without = drive_multiplexed(&mut ctx_a, control).expect("control session completes");

        let mut ndx = MonotonicNdxWriter::new(29);
        let mut wire = Vec::new();
        // The keep-alive frame: NDX == cur_flist->used (1) + ITEM_IS_NEW.
        ndx.write_ndx(&mut wire, 1).expect("keep-alive ndx");
        wire.extend_from_slice(&ITEM_IS_NEW_LE);
        push_phase_dones(&mut ndx, &mut wire);
        let (_dir_b, mut ctx_b) = generator_at(29);
        let with = drive_multiplexed(&mut ctx_b, wire).expect("keep-alive session completes");

        assert_eq!(
            &with[..4],
            &EMPTY_MSG_DATA_FRAME,
            "the reply must be the empty MSG_DATA keepalive, sent before anything else"
        );
        assert_eq!(
            with[4..],
            without[..],
            "apart from the reply, the session must be byte-identical"
        );
    }

    /// PROTOCOL CONTROL: at protocol 30 the identically shaped frame is NOT a
    /// keep-alive. Its index is one past the list, so it reaches
    /// flist_for_ndx() and is refused there (rsync.c:392 gates the keep-alive
    /// on protocol < 30; rsync.c:399 then validates the index).
    #[test]
    fn proto30_sender_does_not_treat_the_frame_as_a_keepalive() {
        let mut ndx = MonotonicNdxWriter::new(30);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 1).expect("frame ndx");
        wire.extend_from_slice(&ITEM_IS_NEW_LE);
        push_phase_dones(&mut ndx, &mut wire);

        let (_dir, mut ctx) = generator_at(30);
        let err = drive_multiplexed(&mut ctx, wire).expect_err("not a keep-alive at protocol 30");

        assert!(
            err.to_string()
                .starts_with("File-list index 1 not in -1 - 0 (read_ndx_and_attrs) "),
            "{err}"
        );
    }
}

#[cfg(test)]
mod end_of_send_order_tests {
    //! The closing frames of `send_files()`, in upstream's order.
    //!
    //! upstream: sender.c:909-918 - `MSG_IO_ERROR` (when the run's io_error
    //! changed), then the `send files finished` debug line, then
    //! `match_report()`'s `total:` line, then the final `NDX_DONE`.
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};
    use protocol::{MessageCode, MessageHeader};

    use super::proto29_keepalive_tests::{drive_multiplexed, generator_at};

    /// The multiplexed frames a sender wrote, in order.
    fn frames(mut out: &[u8]) -> Vec<(MessageCode, Vec<u8>)> {
        let mut frames = Vec::new();
        while !out.is_empty() {
            let header = MessageHeader::decode(&out[..4]).expect("frame header");
            let end = 4 + header.payload_len_usize();
            frames.push((header.code(), out[4..end].to_vec()));
            out = &out[end..];
        }
        frames
    }

    /// Position of the first frame matching `code` whose payload starts with
    /// `prefix`.
    fn position(frames: &[(MessageCode, Vec<u8>)], code: MessageCode, prefix: &str) -> usize {
        frames
            .iter()
            .position(|(c, body)| *c == code && body.starts_with(prefix.as_bytes()))
            .unwrap_or_else(|| panic!("no {code:?} frame starting {prefix:?} in {frames:?}"))
    }

    /// A server sender whose only source vanished before it was opened, at
    /// `-vv`-equivalent SEND and DELTASUM debug levels so both closing lines
    /// are emitted.
    #[test]
    fn io_error_precedes_the_send_files_finished_and_total_lines() {
        let mut cfg = logging::VerbosityConfig::default();
        cfg.debug.send = 1;
        cfg.debug.deltasum = 1;
        logging::init(cfg);
        let _ = logging::drain_events();

        // The server session's live sink, as lib.rs installs it.
        let _peer = crate::writer::peer_sink::PeerDiagnostics::install(None);
        let (dir, mut ctx) = generator_at(32);
        std::fs::remove_file(dir.path().join("only.txt")).expect("vanish the source");
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("request ndx");
        wire.extend_from_slice(&[0x00, 0x80]); // ITEM_TRANSFER
        wire.extend_from_slice(&[0u8; 16]); // whole-file sum_head
        for _ in 0..3 {
            ndx.write_ndx_done(&mut wire).expect("done");
        }

        let out = drive_multiplexed(&mut ctx, wire).expect("a vanished file is not fatal");
        let frames = frames(&out);
        let io_error = position(&frames, MessageCode::IoError, "");
        let finished = position(&frames, MessageCode::Info, "send files finished");
        let total = position(&frames, MessageCode::Info, "total: matches=");
        assert!(
            io_error < finished && finished < total,
            "upstream order is MSG_IO_ERROR, send files finished, total: - got \
             {io_error}, {finished}, {total} in {frames:?}"
        );
    }
}

#[cfg(test)]
mod append_redo_tests {
    //! Redo-pass append desync guard for the sender loop.
    //!
    //! upstream: sender.c:671-690,497-498 - the sender tracks `FLAG_FILE_SENT`
    //! per file. The first request for an entry is sent as an append delta
    //! (`append_mode > 0`, no block signature - receive_sums returns early at
    //! generator.c:881). On a redo request the receiver's generator has already
    //! restored `csum_length = SUM_LENGTH` and negated `append_mode`
    //! (check_for_finished_files, generator.c:3137-3152) and now transmits a
    //! full block signature. The sender must negate `append_mode` too
    //! (sender.c:676) so it reads those block sums and does a full-content
    //! transfer. A static append branch would skip the block-sum read and leave
    //! them on the wire, desyncing every subsequent NDX against a real upstream
    //! peer.

    use std::ffi::OsString;
    use std::io::{self, Cursor};
    use std::path::PathBuf;

    use protocol::ProtocolVersion;
    use protocol::codec::{NdxCodec, create_ndx_codec};

    use crate::config::ServerConfig;
    use crate::flags::ParsedServerFlags;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::receiver::SumHead;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// `ITEM_TRANSFER` (0x8000) as its 2-byte little-endian wire encoding.
    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];

    fn test_handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// Builds an `--append` generator over a single 100-byte source file, so
    /// wire NDX 0 is a valid in-range transfer request.
    fn append_generator() -> (tempfile::TempDir, GeneratorContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("data.bin");
        std::fs::write(&file, vec![0xA5u8; 100]).expect("write source");

        let handshake = test_handshake();
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(&file)],
            flags: ParsedServerFlags {
                append: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[PathBuf::from(&file)])
            .expect("build file list");
        (dir, ctx)
    }

    /// Drives the sender loop over a crafted receiver stream, returning
    /// `(files_transferred, transferred_file_size, bytes_consumed_from_reader)`.
    fn drive(ctx: &mut GeneratorContext, incoming: Vec<u8>) -> io::Result<(usize, u64, u64)> {
        let mut reader = Cursor::new(incoming);
        let mut writer = ServerWriter::new_plain(Vec::new());
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
        let result =
            ctx.run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)?;
        Ok((
            result.files_transferred,
            result.transferred_file_size,
            reader.position(),
        ))
    }

    /// A file first sent as an append delta and then re-requested on the redo
    /// pass must, on the resend, read the receiver's full block signature and
    /// perform a full-content transfer - never a second append that skips the
    /// block sums (sender.c:333-349,497-498).
    ///
    /// The redo request carries 5 block sums (100 wire bytes) the receiver's
    /// generator produced after negating `append_mode` for the redo
    /// (generator.c:3137-3152). With the static append branch the sender skips
    /// those 100 bytes; they then remain on the wire and are misread as the
    /// following NDX values, so the reader is left with 100 bytes unconsumed -
    /// the block-sum desync. Honouring `FLAG_FILE_SENT` clears append for the
    /// resend, so the whole crafted stream is consumed and both transfers land.
    #[test]
    fn append_redo_reads_full_signature_without_desync() {
        let (_dir, mut ctx) = append_generator();

        let mut rx = create_ndx_codec(32);
        let mut wire = Vec::new();

        // Phase 1 append request for NDX 0. In append mode the receiver's
        // generator writes only the sum_head (generator.c:881), here describing
        // a 40-byte existing prefix, and NO block sums.
        rx.write_ndx(&mut wire, 0).unwrap();
        wire.extend_from_slice(&ITEM_TRANSFER_LE);
        SumHead::new(2, 20, 0, 0).write(&mut wire).unwrap(); // flength = 40
        // NDX_DONE advances the sender phase 0 -> 1.
        rx.write_ndx_done(&mut wire).unwrap();

        // Redo pass: the SAME NDX 0 is re-requested, this time with a full block
        // signature (generator.c:3137-3152 restored csum_length = SUM_LENGTH and
        // negated append_mode for the redo). 5 blocks of a 16-byte strong sum
        // describe the whole 100-byte file: 5 * (4 rolling + 16 strong) = 100
        // wire bytes the sender MUST consume to stay in sync.
        rx.write_ndx(&mut wire, 0).unwrap();
        wire.extend_from_slice(&ITEM_TRANSFER_LE);
        SumHead::new(5, 20, 16, 0).write(&mut wire).unwrap();
        let block_sum_bytes = 5 * (4 + 16);
        wire.extend(std::iter::repeat_n(0x00u8, block_sum_bytes));

        // Two more NDX_DONEs drain phases 1 -> 2 -> break past max_phase.
        rx.write_ndx_done(&mut wire).unwrap();
        rx.write_ndx_done(&mut wire).unwrap();
        let total = wire.len() as u64;

        let (files, transferred_file_size, consumed) =
            drive(&mut ctx, wire).expect("append redo must not desync");

        // Both the append send and the full-content redo completed.
        assert_eq!(
            files, 2,
            "append send + redo resend both count as transfers"
        );
        // total_transferred_size accumulates F_LENGTH at each transfer
        // point (sender.c:695), in lockstep with files_transferred. Both sends
        // of the 100-byte file count, so the sender-side total is 2 * 100 = 200.
        // A generator that never summed the length reports 0 here, which is what
        // made every remote push print `Total transferred file size: 0`.
        assert_eq!(
            transferred_file_size, 200,
            "sender must sum F_LENGTH for every transfer (append send + redo)"
        );
        // Every crafted byte was consumed: the resend read the full block
        // signature instead of leaving it on the wire. The static-append bug
        // leaves exactly the block-sum bytes unread, so `consumed` falls short.
        assert_eq!(
            consumed, total,
            "resend left the redo block signature unread -> wire desync"
        );
    }
}

#[cfg(test)]
mod delta_single_open_tests {
    //! The sender's single source open, on the delta and whole-file paths.
    //!
    //! upstream: sender.c:733-897 - `send_files()` opens each source once,
    //! fstats that fd, refuses a device without `--copy-devices`, then
    //! `map_file()`s the same fd, so the token scan and the whole-file checksum
    //! read one inode. Each test swaps the source between the file-list stat
    //! and the sender's open through the `before_source_open` seam (a rename,
    //! never a race) and pins the outcome 3.5.1 produces for that swap.

    use std::ffi::OsString;
    use std::io::{self, Cursor, Write};
    use std::num::{NonZeroU8, NonZeroU32};
    use std::path::Path;

    use protocol::ProtocolVersion;
    use protocol::codec::{NdxCodec, create_ndx_codec};
    use signature::{SignatureLayoutParams, calculate_signature_layout, generate_file_signature};

    use crate::config::ServerConfig;
    use crate::delta_apply::ChecksumVerifier;
    use crate::flags::ParsedServerFlags;
    use crate::generator::GeneratorContext;
    use crate::generator::io_error_flags::IOERR_VANISHED;
    use crate::handshake::HandshakeResult;
    use crate::receiver::SumHead;
    use crate::role::ServerRole;
    use crate::shared::ChecksumFactory;
    use crate::writer::ServerWriter;

    const PROTOCOL: u8 = 32;
    /// `ITEM_TRANSFER` (0x8000) as its 2-byte little-endian wire encoding.
    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];
    /// Multiplex tag of a `MSG_DATA` frame (`MPLEX_BASE + MSG_DATA`).
    const MSG_DATA_TAG: u32 = 7;
    /// Files the swap hook renames over the source, one per open, in order.
    const REPLACEMENTS: [&str; 2] = ["first-open", "second-open"];

    fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u8
            })
            .collect()
    }

    /// Renames the next pending replacement over `path`, so every open of the
    /// source lands on a different inode and a second open is observable.
    fn swap_on_each_open(path: &Path) {
        if let Some(next) = REPLACEMENTS
            .iter()
            .map(|name| path.with_extension(name))
            .find(|candidate| candidate.exists())
        {
            std::fs::rename(next, path).expect("swap the source");
        }
    }

    fn remove_the_source(path: &Path) {
        std::fs::remove_file(path).expect("remove the source");
    }

    #[cfg(unix)]
    fn swap_for_a_device_link(path: &Path) {
        std::fs::remove_file(path).expect("remove the source");
        std::os::unix::fs::symlink("/dev/null", path).expect("link the source to a device");
    }

    fn generator(source: &Path, flags: ParsedServerFlags, hook: fn(&Path)) -> GeneratorContext {
        let protocol = ProtocolVersion::try_from(PROTOCOL).unwrap();
        let handshake = HandshakeResult {
            protocol,
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol,
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(source)],
            flags,
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[source.to_path_buf()])
            .expect("build file list");
        ctx.before_source_open = Some(hook);
        ctx
    }

    /// A delta request for entry 0 carrying the block sums of `basis`, then
    /// the `NDX_DONE`s that drain every phase.
    fn delta_request(basis: &[u8]) -> Vec<u8> {
        let protocol = ProtocolVersion::try_from(PROTOCOL).unwrap();
        let algorithm =
            ChecksumFactory::from_negotiation(None, protocol, 0, None).signature_algorithm();
        let layout = calculate_signature_layout(SignatureLayoutParams::new(
            basis.len() as u64,
            NonZeroU32::new(1024),
            protocol,
            NonZeroU8::new(16).expect("strong length"),
        ))
        .expect("layout");
        let signature =
            generate_file_signature(Cursor::new(basis), layout, algorithm).expect("signature");
        let block_length = layout.block_length().get();
        let mut ndx = create_ndx_codec(PROTOCOL);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("request ndx");
        wire.extend_from_slice(&ITEM_TRANSFER_LE);
        SumHead::new(
            signature.blocks().len() as u32,
            block_length,
            u32::from(layout.strong_sum_length().get()),
            (basis.len() % block_length as usize) as u32,
        )
        .write(&mut wire)
        .expect("sum head");
        for block in signature.blocks() {
            wire.extend_from_slice(&block.rolling().value().to_le_bytes());
            wire.extend_from_slice(block.strong());
        }
        for _ in 0..3 {
            ndx.write_ndx_done(&mut wire).expect("done");
        }
        wire
    }

    /// What one sender run reports, plus the `MSG_DATA` stream it wrote.
    struct Sent {
        files: usize,
        matched: u64,
        literal: u64,
        data: Vec<u8>,
    }

    /// Drives the sender over the production multiplexed writer and returns
    /// the demultiplexed `MSG_DATA` payload.
    fn send(ctx: &mut GeneratorContext, incoming: Vec<u8>) -> io::Result<Sent> {
        let mut out: Vec<u8> = Vec::new();
        let result = {
            let mut reader = Cursor::new(incoming);
            let mut writer = ServerWriter::new_plain(&mut out).activate_multiplex()?;
            let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
            let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
            let result =
                ctx.run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)?;
            writer.flush()?;
            result
        };
        let mut data = Vec::new();
        let mut rest = out.as_slice();
        while let Some((header, tail)) = rest.split_first_chunk::<4>() {
            let header = u32::from_le_bytes(*header);
            let (payload, next) = tail.split_at((header & 0x00ff_ffff) as usize);
            if header >> 24 == MSG_DATA_TAG {
                data.extend_from_slice(payload);
            }
            rest = next;
        }
        Ok(Sent {
            files: result.files_transferred,
            matched: result.matched_data,
            literal: result.literal_data,
            data,
        })
    }

    fn file_sum(ctx: &GeneratorContext, content: &[u8]) -> Vec<u8> {
        let mut verifier = ChecksumVerifier::for_algorithm_seeded(
            ctx.get_checksum_algorithm(),
            ctx.checksum_seed,
            ctx.protocol,
        );
        verifier.update(content);
        let mut buf = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        let len = verifier.finalize_into(&mut buf);
        buf[..len].to_vec()
    }

    // WHY: upstream maps the one fd it opened (sender.c:852), so a source
    // renamed over between the file-list stat and the open is sent whole as
    // the inode that was opened, with its fstat length - no refusal, exit 0.
    // A second open (the matched-block re-read) would land on the NEXT
    // replacement: the file sum would then cover bytes the scan never read,
    // the receiver's verify would fail, and the hook's second replacement
    // would be consumed. Both are asserted.
    #[test]
    fn a_source_replaced_before_the_open_is_sent_from_the_one_descriptor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("data.bin");
        std::fs::write(&source, lcg_bytes(1, 10 * 1024)).expect("file-list source");
        let opened = lcg_bytes(2, 16 * 1024);
        std::fs::write(source.with_extension(REPLACEMENTS[0]), &opened).expect("replacement");
        let later: Vec<u8> = opened.iter().map(|byte| !byte).collect();
        std::fs::write(source.with_extension(REPLACEMENTS[1]), &later).expect("later");

        let mut ctx = generator(&source, ParsedServerFlags::default(), swap_on_each_open);
        let sent = send(&mut ctx, delta_request(&opened))
            .expect("a replaced regular file is sent, as 3.5.1 sends it");

        assert!(
            source.with_extension(REPLACEMENTS[1]).exists(),
            "the sender opened the source a second time"
        );
        assert_eq!(
            (sent.files, sent.matched, sent.literal),
            (1, opened.len() as u64, 0),
            "the opened inode is matched block for block at its fstat length"
        );
        let sum = file_sum(&ctx, &opened);
        assert!(
            sent.data.windows(sum.len()).any(|window| window == sum),
            "the file checksum must cover the inode the scan read"
        );
    }

    // WHY: upstream fstats the opened fd and aborts with RERR_PROTOCOL on a
    // device without --copy-devices (sender.c:831-835). -L follows a leaf
    // symlink, so a source swapped for a link to /dev/null opens a char
    // device; without the guard the sender streams it as an empty file.
    #[cfg(unix)]
    #[test]
    fn a_source_swapped_for_a_device_is_refused_without_copy_devices() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("data.bin");
        let basis = lcg_bytes(3, 8 * 1024);
        std::fs::write(&source, &basis).expect("file-list source");
        let flags = ParsedServerFlags {
            copy_links: true,
            ..Default::default()
        };

        let mut ctx = generator(&source, flags, swap_for_a_device_link);
        let err = send(&mut ctx, delta_request(&basis))
            .err()
            .expect("a device source must abort the transfer");

        assert!(
            super::is_protocol_violation(&err),
            "not RERR_PROTOCOL: {err}"
        );
        assert!(
            err.to_string()
                .contains("attempt to copy device contents without --copy-devices"),
            "upstream's refusal text: {err}"
        );
    }

    // WHY: a source gone before the open is upstream's "file has vanished"
    // (sender.c:802-817): IOERR_VANISHED, MSG_NO_SEND, and the run goes on.
    // The single open must keep that per-file skip, not turn it into an abort.
    #[test]
    fn a_source_removed_before_the_open_is_skipped_as_vanished() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("data.bin");
        let basis = lcg_bytes(4, 8 * 1024);
        std::fs::write(&source, &basis).expect("file-list source");

        let mut ctx = generator(&source, ParsedServerFlags::default(), remove_the_source);
        let sent = send(&mut ctx, delta_request(&basis))
            .expect("a vanished source is a per-file skip, not an abort");

        assert_eq!(sent.files, 0, "nothing was sent for the vanished file");
        assert_ne!(
            ctx.io_error & IOERR_VANISHED,
            0,
            "IOERR_VANISHED was not raised"
        );
    }

    /// A whole-file request for entry 0 (an empty `sum_head`), then the
    /// `NDX_DONE`s that drain every phase.
    #[cfg(unix)]
    fn whole_file_request() -> Vec<u8> {
        let mut ndx = create_ndx_codec(PROTOCOL);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("request ndx");
        wire.extend_from_slice(&ITEM_TRANSFER_LE);
        SumHead::empty().write(&mut wire).expect("sum head");
        for _ in 0..3 {
            ndx.write_ndx_done(&mut wire).expect("done");
        }
        wire
    }

    // WHY: the whole-file path read sources of 1 MiB or more under -L through
    // a reader that reopened the path itself, outside the sender's open and
    // its fstat, so a source swapped for a device streamed as nothing and the
    // transfer exited 0; 3.5.1 refuses it with RERR_PROTOCOL (sender.c:831-835).
    // The file is above the io_uring threshold and the read-ahead limit, and
    // io_uring is left on, so the request reaches that path.
    #[cfg(unix)]
    #[test]
    fn a_large_whole_file_source_swapped_for_a_device_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("data.bin");
        std::fs::write(&source, lcg_bytes(5, 2 * 1024 * 1024)).expect("file-list source");
        let flags = ParsedServerFlags {
            copy_links: true,
            ..Default::default()
        };

        let mut ctx = generator(&source, flags, swap_for_a_device_link);
        ctx.config.write.io_uring_policy = fast_io::IoUringPolicy::Auto;
        let err = send(&mut ctx, whole_file_request())
            .err()
            .expect("a device source must abort the whole-file transfer");

        assert!(
            super::is_protocol_violation(&err),
            "not RERR_PROTOCOL: {err}"
        );
        assert!(
            err.to_string()
                .contains("attempt to copy device contents without --copy-devices"),
            "upstream's refusal text: {err}"
        );
    }
}

#[cfg(test)]
mod inc_recurse_lookahead_tests {
    //! Sub-list pacing guard for the INC_RECURSE sender.
    //!
    //! upstream: `sender.c:573,607` call `send_extra_file_list(f_out,
    //! MIN_FILECNT_LOOKAHEAD)`, whose loop head
    //! (`flist.c:2463 while (file_total - file_old_total < at_least)`) is
    //! re-tested on every iteration. The sender therefore keeps roughly 1000
    //! entries queued ahead of the sub-list the receiver is working through and
    //! stops - it never pushes the whole tree up front.
    //!
    //! The WHY this pins: pacing is invisible in an oc-to-oc run, because both
    //! halves are eager and neither ever blocks the other. It is only observable
    //! against a peer that throttles, where an unbounded up-front burst fills the
    //! socket buffer before the receiver has drained it. So the guard has to be
    //! an ordering assertion - how many sub-lists reached the wire *before* the
    //! sender first blocked for a receiver NDX - not an assertion on the final
    //! wire contents, which are identical either way.

    use std::cell::Cell;
    use std::io::{self, Cursor, Read};
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::Arc;

    use protocol::codec::{MonotonicNdxWriter, NdxCodec};
    use protocol::flist::FileEntry;
    use protocol::{CompatibilityFlags, ProtocolVersion};

    use crate::config::ServerConfig;
    use crate::generator::segments::MIN_FILECNT_LOOKAHEAD;
    use crate::generator::{GeneratorContext, segment_dispatch_totals};
    use crate::handshake::HandshakeResult;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// Sub-directories in the fixture; one INC_RECURSE sub-list each.
    const DIRS: usize = 30;
    /// Files per sub-directory, so each sub-list carries exactly this many
    /// entries. Chosen to divide `MIN_FILECNT_LOOKAHEAD` evenly, making the
    /// expected first burst an exact count rather than a range.
    const FILES_PER_DIR: usize = 100;
    /// Sub-lists the sender must send before it first blocks on the receiver:
    /// enough to reach `MIN_FILECNT_LOOKAHEAD` queued entries, and no more.
    const EXPECTED_FIRST_BURST: usize = MIN_FILECNT_LOOKAHEAD / FILES_PER_DIR;

    /// Wire reader that records the sub-list dispatch count at the moment the
    /// sender first blocks for a receiver NDX.
    struct FirstReadProbe {
        wire: Cursor<Vec<u8>>,
        dispatched_at_first_read: Rc<Cell<Option<u64>>>,
        /// What the probe answers to `has_buffered_input()`, i.e. whether the
        /// sender believes its next read can be served without blocking.
        ///
        /// This is the signal the sender reads as "am I idle?" (upstream's
        /// `poll()` returning 0, io.c:927). Setting it decides which of the two
        /// lookahead mechanisms the fixture exercises: `true` models a receiver
        /// keeping pace, so only the `MIN_FILECNT_LOOKAHEAD` floor runs and the
        /// burst is the floor's alone; `false` models a sender with time on its
        /// hands, which is when upstream grows the window past the floor.
        buffered_input: bool,
    }

    impl Read for FirstReadProbe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.dispatched_at_first_read.get().is_none() {
                self.dispatched_at_first_read
                    .set(Some(segment_dispatch_totals().0));
            }
            self.wire.read(buf)
        }
    }

    impl crate::reader::BufferedInputHint for FirstReadProbe {
        fn has_buffered_input(&self) -> bool {
            self.buffered_input
        }
    }

    /// Runs the sender over the fixture tree and reports
    /// `(sub-lists dispatched before the first receiver read, total dispatched)`.
    fn run_and_count_first_burst(buffered_input: bool) -> (usize, usize) {
        // The receiver acknowledges each completed file-list and then closes out
        // the three phases; it never requests a transfer, so every read the
        // sender performs is a genuine block on receiver progress.
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        for _ in 0..(DIRS + 3) {
            ndx.write_ndx_done(&mut wire).unwrap();
        }

        let dispatched_at_first_read = Rc::new(Cell::new(None));
        let mut reader = FirstReadProbe {
            wire: Cursor::new(wire),
            dispatched_at_first_read: Rc::clone(&dispatched_at_first_read),
            buffered_input,
        };
        let mut writer = ServerWriter::new_plain(Vec::new());
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;

        let mut ctx = generator_with_segmented_tree();
        let before = segment_dispatch_totals().0;
        ctx.run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)
            .expect("sender loop must run to completion");
        let after = segment_dispatch_totals().0;

        let first_burst = dispatched_at_first_read
            .get()
            .expect("sender must block for a receiver NDX")
            - before;
        ((first_burst) as usize, (after - before) as usize)
    }

    /// Builds an INC_RECURSE generator over a `DIRS * FILES_PER_DIR` tree.
    ///
    /// Entries are pushed in the sorted order a real `-r` scan produces
    /// (`.`, `d00`, `d00/f000`..., `d01`, ...) so the partitioner sees the same
    /// shape it does in production.
    fn generator_with_segmented_tree() -> GeneratorContext {
        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: true,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: Some(CompatibilityFlags::INC_RECURSE),
            checksum_seed: 0,
        };
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        assert!(ctx.inc_recurse(), "fixture must negotiate INC_RECURSE");

        let base: Arc<Path> = Arc::from(Path::new(""));
        let push = |ctx: &mut GeneratorContext, entry: FileEntry| {
            ctx.file_list.push(entry);
            ctx.source_bases.push(Arc::clone(&base));
        };
        push(&mut ctx, FileEntry::new_directory(".".into(), 0o755));
        for d in 0..DIRS {
            push(
                &mut ctx,
                FileEntry::new_directory(format!("d{d:02}").into(), 0o755),
            );
            for f in 0..FILES_PER_DIR {
                push(
                    &mut ctx,
                    FileEntry::new_file(format!("d{d:02}/f{f:03}").into(), 0, 0o644),
                );
            }
        }

        ctx.partition_file_list_for_inc_recurse();
        assert_eq!(
            ctx.incremental.pending_segments.len(),
            DIRS,
            "one pending sub-list per sub-directory"
        );
        assert!(
            ctx.incremental
                .pending_segments
                .iter()
                .all(|s| s.count == FILES_PER_DIR),
            "each sub-list must carry exactly {FILES_PER_DIR} entries"
        );
        ctx
    }

    #[test]
    fn sub_lists_are_paced_against_receiver_progress() {
        // Receiver keeping pace: its NDXs are already buffered, so the sender is
        // never idle and the MIN_FILECNT_LOOKAHEAD floor is the only mechanism
        // that runs. This isolates the floor, which is what the burst count
        // below measures.
        let (first_burst, total) = run_and_count_first_burst(true);

        // Pre-fix, the lookahead was computed once outside the dispatch loop, so
        // the very first `while` drained all DIRS sub-lists before the sender
        // ever read a byte back. Upstream re-tests the condition each iteration
        // and stops at MIN_FILECNT_LOOKAHEAD queued entries.
        assert_eq!(
            first_burst, EXPECTED_FIRST_BURST,
            "sender must queue {MIN_FILECNT_LOOKAHEAD} entries ahead and then wait, \
             not push all {DIRS} sub-lists up front"
        );
        assert_eq!(
            total, DIRS,
            "every sub-list must still reach the receiver by end of transfer"
        );
    }

    #[test]
    fn an_idle_sender_grows_the_lookahead_past_the_floor() {
        // upstream io.c:927-933 - when the poll ahead of a read finds nothing
        // ready, the sender spends the wait queueing one more sub-list
        // (`at_least = -1` resolves to `backlog + 1` at flist.c:2735) instead of
        // parking with the window pinned at the floor.
        //
        // The WHY: the floor is a floor, not a target. Stopping at it leaves the
        // sender idle with sub-lists in hand and the receiver with only
        // MIN_FILECNT_LOOKAHEAD entries to work through, however much slack the
        // link has. Measured on a 20 000-file push into an upstream 3.5.0
        // receiver, holding the window at the floor costs ~6-9% wall clock
        // against a window allowed to grow.
        //
        // This asserts the growth is exactly one sub-list per idle turn, which
        // is what upstream's `backlog + 1` buys: a mechanism that drained to the
        // ceiling in a single turn would also push past the floor and must not
        // pass.
        let (first_burst, total) = run_and_count_first_burst(false);

        assert_eq!(
            first_burst,
            EXPECTED_FIRST_BURST + 1,
            "an idle sender must add exactly one sub-list beyond the floor's \
             {EXPECTED_FIRST_BURST} before it parks on the receiver"
        );
        assert_eq!(
            total, DIRS,
            "every sub-list must still reach the receiver by end of transfer"
        );
    }
}

#[cfg(test)]
mod sender_batch_flush_tests {
    //! Daemon-sender write-batching guard.
    //!
    //! upstream: io.c:697-781 `perform_io()` drains `iobuf.out` only while
    //! blocking on input; a request already buffered (io.c:718
    //! `iobuf.in.len >= needed`) returns without a flush, so the sender
    //! coalesces many per-file deltas into one socket write (~24 files/write)
    //! rather than forcing a flush per file. This pins that contract: with every
    //! request already buffered, the sender must NOT flush once per transferred
    //! file. The WHY: the extra flushes are invisible in an oc-to-oc run (both
    //! ends keep pace), and only show up as a syscall-rate regression against a
    //! real peer - so the guard has to assert flush cadence, not wire contents,
    //! which are byte-identical either way.

    use std::cell::Cell;
    use std::ffi::OsString;
    use std::io::{self, Cursor, Read, Write};
    use std::path::PathBuf;
    use std::rc::Rc;

    use protocol::ProtocolVersion;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};

    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::reader::BufferedInputHint;
    use crate::receiver::SumHead;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// `ITEM_TRANSFER` (0x8000) little-endian, the iflags for a file request.
    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];

    /// Reader modelling a peer whose entire request stream is already buffered
    /// in user space: while any wire byte remains unread the next read cannot
    /// block, so `has_buffered_input` is true and the sender may skip its
    /// pre-read flush - exactly upstream's `iobuf.in.len >= needed` fast path.
    struct FullyBufferedWire {
        cur: Cursor<Vec<u8>>,
    }

    impl Read for FullyBufferedWire {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.cur.read(buf)
        }
    }

    impl BufferedInputHint for FullyBufferedWire {
        fn has_buffered_input(&self) -> bool {
            (self.cur.position() as usize) < self.cur.get_ref().len()
        }
    }

    /// Plain sink that counts `flush()` calls. In plain mode `ServerWriter`
    /// delegates `flush` straight through, so the count is the sender's
    /// socket-write cadence.
    struct FlushCountingSink {
        flushes: Rc<Cell<usize>>,
    }

    impl Write for FlushCountingSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes.set(self.flushes.get() + 1);
            Ok(())
        }
    }

    fn test_handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// Builds a generator over `n` small source files, so wire NDX `0..n` are
    /// valid in-range whole-file transfer requests.
    fn generator_with_files(n: usize) -> (tempfile::TempDir, GeneratorContext, Vec<PathBuf>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut paths = Vec::with_capacity(n);
        for i in 0..n {
            let file = dir.path().join(format!("f{i:03}.txt"));
            std::fs::write(&file, format!("payload-{i}")).expect("write source");
            paths.push(file);
        }
        let handshake = test_handshake();
        let config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: paths.iter().map(OsString::from).collect(),
            ..Default::default()
        };
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&paths).expect("build file list");
        (dir, ctx, paths)
    }

    #[test]
    fn buffered_requests_do_not_flush_per_file() {
        const FILES: usize = 12;
        let (_dir, mut ctx, _paths) = generator_with_files(FILES);

        // Receiver request stream: one whole-file transfer request per file
        // (NDX + ITEM_TRANSFER iflags + empty sum_head), then three NDX_DONEs to
        // drain phases 0 -> 1 -> 2 -> break.
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        for i in 0..FILES {
            ndx.write_ndx(&mut wire, i as i32).unwrap();
            wire.extend_from_slice(&ITEM_TRANSFER_LE);
            SumHead::empty().write(&mut wire).unwrap();
        }
        ndx.write_ndx_done(&mut wire).unwrap();
        ndx.write_ndx_done(&mut wire).unwrap();
        ndx.write_ndx_done(&mut wire).unwrap();

        let flushes = Rc::new(Cell::new(0usize));
        let mut reader = FullyBufferedWire {
            cur: Cursor::new(wire),
        };
        let mut writer = ServerWriter::new_plain(FlushCountingSink {
            flushes: Rc::clone(&flushes),
        });
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;

        let result = ctx
            .run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)
            .expect("sender loop completes with batched writes");

        assert_eq!(
            result.files_transferred, FILES,
            "every requested file must still transfer"
        );
        // Pre-fix the top-of-loop flush ran unconditionally, so the sender
        // flushed once per iteration: FILES transfers plus the phase-boundary
        // NDX_DONE echoes = FILES + 2 flushes. With the buffered-input gate the
        // per-file flush is skipped entirely and only the phase-boundary echoes
        // flush. The strict `< FILES` bound fails the instant a per-file flush
        // returns.
        assert!(
            flushes.get() < FILES,
            "sender flushed {} times for {FILES} files - expected batched writes, \
             not one flush per file",
            flushes.get()
        );
    }
}

#[cfg(test)]
mod sum_head_block_length_tests {
    //! The sender's protocol-dependent `sum_head` block-length ceiling.
    //!
    //! upstream: io.c:2370,2392-2397 `read_sum_head()` - `max_blength =
    //! protocol_version < 30 ? OLD_MAX_BLOCK_SIZE : MAX_BLOCK_SIZE` (rsync.h:164,
    //! 167: `1 << 29` and `1 << 17`). A larger `blength` prints `Invalid block
    //! length %ld [%s]` and exits `RERR_PROTOCOL`. The sender sizes its block
    //! table and match buffers from this field, so a protocol >= 30 peer that
    //! advertises up to 512 MiB blocks must be refused exactly where upstream
    //! refuses it, not accepted under the legacy ceiling.

    use protocol::codec::{MonotonicNdxWriter, NdxCodec};

    use super::proto29_keepalive_tests::{drive_multiplexed, generator_at};

    /// `ITEM_TRANSFER` (0x8000) as its 2-byte little-endian wire encoding.
    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];

    /// upstream: rsync.h:164 `MAX_BLOCK_SIZE ((int32)1 << 17)`.
    const MAX_BLOCK_SIZE: i32 = 1 << 17;

    /// A transfer request for entry 0 whose `sum_head` advertises one block
    /// of `blength` bytes, followed by that block's sums and the phase ends.
    fn request_with_blength(protocol: u8, blength: i32) -> Vec<u8> {
        let mut ndx = MonotonicNdxWriter::new(protocol);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("request ndx");
        wire.extend_from_slice(&ITEM_TRANSFER_LE);
        for field in [1i32, blength, 2, 0] {
            wire.extend_from_slice(&field.to_le_bytes());
        }
        // One block: 4-byte rolling sum + 2-byte strong sum.
        wire.extend_from_slice(&[0u8; 6]);
        for _ in 0..3 {
            ndx.write_ndx_done(&mut wire).expect("done");
        }
        wire
    }

    #[test]
    fn protocol_30_plus_refuses_a_block_length_past_max_block_size() {
        let (_dir, mut ctx) = generator_at(32);
        let err = drive_multiplexed(&mut ctx, request_with_blength(32, MAX_BLOCK_SIZE + 1))
            .expect_err("a 128 KiB + 1 block must be refused at protocol 32");
        let text = err.to_string();
        assert_eq!(
            text, "Invalid block length 131073 [sender]",
            "upstream's rejection line with who_am_i() naming the sender"
        );
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                    protocol::ProtocolViolation,
                >
            ),
            "the abort must map to RERR_PROTOCOL"
        );
    }

    /// NON-VACUITY: the ceiling is inclusive, so the largest legal block still
    /// transfers. A guard that refused every block head would fail here.
    #[test]
    fn protocol_30_plus_accepts_a_block_length_of_exactly_max_block_size() {
        let (_dir, mut ctx) = generator_at(32);
        drive_multiplexed(&mut ctx, request_with_blength(32, MAX_BLOCK_SIZE))
            .expect("MAX_BLOCK_SIZE itself is a legal block length");
    }

    /// PROTOCOL CONTROL: below protocol 30 upstream keeps OLD_MAX_BLOCK_SIZE,
    /// so the same head that protocol 32 refuses is legal. A guard that
    /// ignored the protocol version would fail here.
    #[test]
    fn protocol_29_keeps_the_legacy_ceiling() {
        let (_dir, mut ctx) = generator_at(29);
        drive_multiplexed(&mut ctx, request_with_blength(29, MAX_BLOCK_SIZE + 1))
            .expect("protocol 29 allows blocks up to OLD_MAX_BLOCK_SIZE");
    }
}

#[cfg(test)]
mod io_uring_read_ahead_tests {
    //! The sender's whole-file read path must route through the io_uring
    //! read-ahead whenever io_uring is available and several requests are
    //! already buffered - that batching is the only way the network sender
    //! cuts its per-file open/fstat/read/close syscalls. When io_uring is
    //! unavailable or disabled, the same requests must produce the identical
    //! wire stream through the ordinary per-file open.

    use std::cell::RefCell;
    use std::ffi::OsString;
    use std::io::{self, Cursor, Read, Write};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use protocol::ProtocolVersion;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};

    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::reader::BufferedInputHint;
    use crate::receiver::SumHead;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    const ITEM_TRANSFER_LE: [u8; 2] = [0x00, 0x80];

    /// A peer whose whole request stream already sits in one demuxed frame.
    struct BufferedFrame {
        cur: Cursor<Vec<u8>>,
    }

    impl Read for BufferedFrame {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.cur.read(buf)
        }
    }

    impl BufferedInputHint for BufferedFrame {
        fn has_buffered_input(&self) -> bool {
            !self.buffered_input().is_empty()
        }

        fn buffered_input(&self) -> &[u8] {
            &self.cur.get_ref()[self.cur.position() as usize..]
        }
    }

    struct SharedSink(Rc<RefCell<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn generator(paths: &[PathBuf], policy: fast_io::IoUringPolicy) -> GeneratorContext {
        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let mut config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: paths.iter().map(OsString::from).collect(),
            ..Default::default()
        };
        config.write.io_uring_policy = policy;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(paths).expect("build file list");
        ctx
    }

    fn whole_file_requests(files: usize) -> Vec<u8> {
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        for i in 0..files {
            ndx.write_ndx(&mut wire, i as i32).unwrap();
            wire.extend_from_slice(&ITEM_TRANSFER_LE);
            SumHead::empty().write(&mut wire).unwrap();
        }
        for _ in 0..3 {
            ndx.write_ndx_done(&mut wire).unwrap();
        }
        wire
    }

    /// Runs `ctx` over one buffered whole-file request per listed file and
    /// returns (wire output, files served from read-ahead).
    fn send(mut ctx: GeneratorContext, files: usize) -> (Vec<u8>, usize) {
        let out = Rc::new(RefCell::new(Vec::new()));
        let mut reader = BufferedFrame {
            cur: Cursor::new(whole_file_requests(files)),
        };
        let mut writer = ServerWriter::new_plain(SharedSink(Rc::clone(&out)));
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
        let result = ctx
            .run_transfer_loop_split(&mut reader, &mut writer, &mut progress, &mut itemize)
            .expect("sender loop completes");
        assert_eq!(result.files_transferred, files);
        drop(writer);
        let bytes = out.borrow().clone();
        (bytes, result.prefetched_files)
    }

    fn sources(dir: &Path, count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|i| {
                let path = dir.join(format!("f{i:03}.dat"));
                std::fs::write(&path, format!("payload-{i}-").repeat(i + 1)).expect("write");
                path
            })
            .collect()
    }

    #[test]
    fn buffered_whole_file_requests_are_read_through_io_uring() {
        const FILES: usize = 40;
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = sources(dir.path(), FILES);

        let (batched, served) = send(generator(&paths, fast_io::IoUringPolicy::Auto), FILES);
        let (plain, plain_served) =
            send(generator(&paths, fast_io::IoUringPolicy::Disabled), FILES);

        assert_eq!(batched, plain, "read-ahead must not change a wire byte");
        assert_eq!(plain_served, 0, "--no-io-uring keeps the per-file open");
        if fast_io::is_io_uring_available() {
            assert_eq!(
                served, FILES,
                "every buffered whole-file source must come from an io_uring batch"
            );
        } else {
            assert_eq!(
                served, 0,
                "without io_uring every source is opened per file"
            );
        }
    }

    /// A source whose size changed after the file list was built is declined
    /// by the batch and re-read through the ordinary open, which sends the
    /// fstat'd length exactly as upstream does.
    #[test]
    fn a_resized_source_falls_back_to_the_ordinary_open() {
        const FILES: usize = 8;
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = sources(dir.path(), FILES);
        // Both lists are scanned before the rewrite, so they record the same
        // stale length for file 3 and only the open path differs.
        let batched_ctx = generator(&paths, fast_io::IoUringPolicy::Auto);
        let plain_ctx = generator(&paths, fast_io::IoUringPolicy::Disabled);
        std::fs::write(
            &paths[3],
            b"grown after the scan: now much longer than the recorded flist length",
        )
        .expect("rewrite");

        let (batched, served) = send(batched_ctx, FILES);
        let (plain, _) = send(plain_ctx, FILES);

        assert_eq!(batched, plain);
        if fast_io::is_io_uring_available() {
            assert_eq!(served, FILES - 1, "only the resized file misses the batch");
        }
    }

    /// One buffered request is sent through the ordinary open: a batch of one
    /// swaps each syscall for a ring round trip and saves nothing.
    #[test]
    fn a_lone_request_is_not_batched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = sources(dir.path(), 1);
        let (_, served) = send(generator(&paths, fast_io::IoUringPolicy::Auto), 1);
        assert_eq!(served, 0);
    }
}

#[cfg(test)]
mod lazy_lookahead_scan_tests {
    //! Lookahead pacing of the lazy INC_RECURSE producer's directory SCANS.
    //!
    //! upstream: `flist.c:2739` `send_extra_file_list()` scans one directory per
    //! loop turn (`send1extra()`), and the loop head bounds the turns by the
    //! backlog: `MIN_FILECNT_LOOKAHEAD` from the send loop (`sender.c:573,607`)
    //! and `MAX_FILECNT_LOOKAHEAD` from the idle path (`io.c:903-911`). The
    //! bound therefore caps how much of the tree has been READ, not only how
    //! much has been sent - which is the whole point of the lazy producer.
    //!
    //! The WHY: a producer that scanned ahead and merely paced the emission
    //! would put identical bytes on the wire, so wire assertions cannot see it.
    //! These tests count scanned directories through the file list itself,
    //! which grows only when a directory is read.

    use std::ffi::OsString;
    use std::path::PathBuf;

    use protocol::codec::MonotonicNdxWriter;
    use protocol::{CompatibilityFlags, ProtocolVersion};

    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::generator::segments::{
        MAX_FILECNT_LOOKAHEAD, MIN_FILECNT_LOOKAHEAD, SegmentScheduler,
    };
    use crate::handshake::HandshakeResult;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;

    /// Entries in each sub-directory's sub-list; divides both bounds evenly.
    const FILES_PER_DIR: usize = 100;

    /// A lazily seeded sender over `dirs` sub-directories of
    /// [`FILES_PER_DIR`] files each, plus the tree that backs it.
    struct LazySender {
        _tree: tempfile::TempDir,
        ctx: GeneratorContext,
        scheduler: SegmentScheduler,
        initial: usize,
    }

    impl LazySender {
        fn new(dirs: usize) -> Self {
            let tree = tempfile::TempDir::new().unwrap();
            for d in 0..dirs {
                let dir = tree.path().join(format!("d{d:03}"));
                std::fs::create_dir(&dir).unwrap();
                for f in 0..FILES_PER_DIR {
                    std::fs::write(dir.join(format!("f{f:03}")), b"").unwrap();
                }
            }
            let protocol = ProtocolVersion::try_from(32u8).unwrap();
            let handshake = HandshakeResult {
                protocol,
                buffered: Vec::new(),
                compat_exchanged: true,
                client_args: None,
                io_timeout: None,
                negotiated_algorithms: None,
                compat_flags: Some(CompatibilityFlags::INC_RECURSE),
                checksum_seed: 0,
            };
            let mut config = ServerConfig {
                role: ServerRole::Generator,
                protocol,
                flag_string: "-logDtpre.".to_owned(),
                ..Default::default()
            };
            config.flags.recursive = true;
            let mut ctx = GeneratorContext::new_for_test(&handshake, config);
            ctx.lazy_flist_override = Some(true);
            let mut source = OsString::from(tree.path());
            source.push("/");
            ctx.build_file_list(&[PathBuf::from(source)]).unwrap();
            ctx.partition_file_list_for_inc_recurse();
            assert!(ctx.lazy_producer_active, "lazy producer must engage");
            let initial = ctx.file_list.len();
            let scheduler =
                SegmentScheduler::new(std::mem::take(&mut ctx.incremental.pending_segments));
            Self {
                _tree: tree,
                ctx,
                scheduler,
                initial,
            }
        }

        /// Directories read so far: each lazy scan appends one sub-list.
        fn scanned_dirs(&self) -> usize {
            (self.ctx.file_list.len() - self.initial) / FILES_PER_DIR
        }
    }

    #[test]
    fn send_loop_scans_only_up_to_the_min_lookahead() {
        let mut s = LazySender::new(30);
        let mut writer = ServerWriter::new_plain(Vec::new());
        let mut flist_writer = s.ctx.build_flist_writer();
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut flist_done = 0;

        s.ctx
            .send_extra_file_lists(
                &mut writer,
                &mut s.scheduler,
                &mut flist_writer,
                &mut ndx,
                &mut flist_done,
            )
            .unwrap();

        assert_eq!(
            s.scanned_dirs(),
            MIN_FILECNT_LOOKAHEAD / FILES_PER_DIR,
            "the send loop must read just enough directories to queue \
             {MIN_FILECNT_LOOKAHEAD} entries, not the whole tree"
        );
        assert_eq!(flist_done, s.scanned_dirs(), "every scanned dir is sent");
    }

    #[test]
    fn a_stalled_receiver_caps_scanning_at_the_max_lookahead() {
        let mut s = LazySender::new(MAX_FILECNT_LOOKAHEAD / FILES_PER_DIR + 50);
        let mut writer = ServerWriter::new_plain(Vec::new());
        let mut flist_writer = s.ctx.build_flist_writer();
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut flist_done = 0;

        // The receiver never acknowledges a list, so the backlog only grows;
        // every turn is one the sender would otherwise spend blocked.
        for _ in 0..MAX_FILECNT_LOOKAHEAD / FILES_PER_DIR * 2 {
            s.ctx
                .grow_lookahead_while_idle(
                    &mut writer,
                    &mut s.scheduler,
                    &mut flist_writer,
                    &mut ndx,
                    &mut flist_done,
                )
                .unwrap();
        }

        assert_eq!(
            s.scheduler.lookahead_total(),
            MAX_FILECNT_LOOKAHEAD,
            "the backlog must stop at the ceiling"
        );
        assert_eq!(
            s.scanned_dirs(),
            MAX_FILECNT_LOOKAHEAD / FILES_PER_DIR,
            "no directory may be read beyond the {MAX_FILECNT_LOOKAHEAD}-entry ceiling"
        );
        assert!(
            !s.ctx.lazy_scan_exhausted(),
            "the fixture must leave unscanned directories behind the ceiling"
        );
    }
}

#[cfg(all(test, unix, feature = "xattr"))]
mod xattr_request_reread_wiring_tests {
    //! The send loop answers an abbreviated-xattr request with the value the
    //! file holds when the request arrives, on both paths upstream's
    //! `write_ndx_and_attrs()` serves: a transfer (sender.c:865) and an
    //! itemize-only item (sender.c:645). upstream: xattrs.c:689-700.
    use crate::config::ServerConfig;
    use crate::generator::GeneratorContext;
    use crate::handshake::HandshakeResult;
    use crate::receiver::SumHead;
    use crate::role::ServerRole;
    use crate::writer::ServerWriter;
    use protocol::ProtocolVersion;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};
    use std::ffi::OsString;
    use std::io::Cursor;
    use std::path::PathBuf;

    const NAME: &str = "user.oc_wired";

    fn test_handshake() -> HandshakeResult {
        HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        }
    }

    /// A `-X` sender over one file whose 40-byte `NAME` value is listed
    /// abbreviated, then changed to 50 bytes of `b` before any request is
    /// read. A temp filesystem that refuses user xattrs fails the test
    /// rather than letting it report a pass unrun.
    fn sender_with_a_changed_value() -> (tempfile::TempDir, GeneratorContext, i32) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("only.txt");
        std::fs::write(&file, b"payload").expect("write source");
        xattr::set(&file, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
        let mut config = ServerConfig {
            role: ServerRole::Generator,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![OsString::from(&file)],
            ..Default::default()
        };
        config.flags.xattrs = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        ctx.build_file_list(&[PathBuf::from(&file)])
            .expect("build file list");
        // The list goes out first: a request names an item of the list the
        // receiver was sent.
        ctx.send_file_list(&mut Vec::new()).expect("send file list");
        let num = ctx.file_list()[0]
            .xattr_list()
            .and_then(|list| list.iter().find(|e| e.local_name() == NAME.as_bytes()))
            .expect("NAME listed")
            .num() as i32;
        xattr::set(&file, NAME, &[b'b'; 50]).expect("change the value");
        (dir, ctx, num)
    }

    /// The receiver's frame for NDX 0 with `iflags`, asking for item `num`.
    fn request(iflags: u16, num: i32, transfer: bool) -> Vec<u8> {
        let mut ndx = MonotonicNdxWriter::new(32);
        let mut wire = Vec::new();
        ndx.write_ndx(&mut wire, 0).expect("ndx");
        wire.extend_from_slice(&iflags.to_le_bytes());
        protocol::write_varint(&mut wire, num).expect("request num");
        protocol::write_varint(&mut wire, 0).expect("request end");
        if transfer {
            SumHead::new(0, 0, 0, 0).write(&mut wire).expect("sum_head");
        }
        ndx.write_ndx_done(&mut wire).expect("done");
        ndx.write_ndx_done(&mut wire).expect("done");
        ndx.write_ndx_done(&mut wire).expect("done");
        wire
    }

    fn sent(ctx: &mut GeneratorContext, wire: Vec<u8>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut writer = ServerWriter::new_plain(&mut out);
        let mut progress: Option<&mut dyn crate::TransferProgressCallback> = None;
        let mut itemize: Option<&mut dyn crate::ItemizeCallback> = None;
        ctx.run_transfer_loop_split(
            &mut Cursor::new(wire),
            &mut writer,
            &mut progress,
            &mut itemize,
        )
        .expect("the request is served");
        drop(writer);
        out
    }

    fn response(num: i32, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        protocol::write_varint(&mut out, num).unwrap();
        protocol::write_varint(&mut out, value.len() as i32).unwrap();
        out.extend_from_slice(value);
        protocol::write_varint(&mut out, 0).unwrap();
        out
    }

    fn assert_answers_current_value(iflags: u16, transfer: bool) {
        let (_dir, mut ctx, num) = sender_with_a_changed_value();
        let out = sent(&mut ctx, request(iflags, num, transfer));
        let fresh = response(num, &[b'b'; 50]);
        assert!(
            out.windows(fresh.len()).any(|w| w == fresh.as_slice()),
            "the response must carry the file's current value: {out:?}"
        );
        assert!(
            !out.windows(40).any(|w| w == [b'a'; 40]),
            "the file-list value must not reach the receiver"
        );
    }

    #[test]
    fn a_transfer_request_answers_with_the_current_value() {
        assert_answers_current_value(0x8000 | 0x0100, true);
    }

    #[test]
    fn an_itemize_only_request_answers_with_the_current_value() {
        assert_answers_current_value(0x0100, false);
    }
}
