//! The receive loops: one that moves files, one for the modes that do not.
//!
//! The first drives a [`TransferPass`] from a candidate feed; it is used by both
//! `run_pipelined` and `run_pipelined_incremental`.
//!
//! # Upstream Reference
//!
//! - `receiver.c:1002` - `recv_files()` main reception loop
//! - `generator.c:3119-3125` - phase 1 vs phase 2 checksum length selection
//! - `io.c:perform_io()` - upstream bidirectional I/O batching via `select()`

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use logging::{debug_log, info_log};
use protocol::codec::{MonotonicNdxWriter, NdxCodec, NdxCodecEnum};
use protocol::flist::FileEntry;

use crate::delta_apply::ChecksumVerifier;
use crate::pipeline::PipelineConfig;
use crate::pipeline::receiver::DelayedUpdate;
use crate::receiver::basis::{BasisFileConfig, find_basis_file_with_config};
use crate::receiver::ndx_stream::{Reply, read_reply};
use crate::receiver::{PipelineSetup, ReceiverContext};

use super::candidate_feed::{CandidateFeed, CandidateQueue};
use super::echo_pacing::{EchoPacing, FRAME_HEADER};
use super::request_pass::{InFlightRequests, Load, PassIo, PassTotals, TransferPass};
use crate::transfer_ops::{RequestConfig, send_file_request};

/// The error for a decline that names no outstanding request: the two ends no
/// longer agree on what was asked for. upstream aborts with `RERR_PROTOCOL`
/// when `ndx < flist->ndx_start` (io.c:1322-1323).
pub(super) fn unrequested_decline(ndx: i32, awaited: i32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "sender declined NDX {ndx} while the receiver awaited NDX {awaited} - \
             request stream desynchronised"
        ),
    )
}

/// The sender ended the phase while an echo was still to come.
pub(super) fn sender_dropped_an_echo() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "sender ended the phase (NDX_DONE) while a non-transfer echo was \
         still outstanding - protocol violation",
    )
}

/// Result type for the pipelined transfer closure:
/// `(files_transferred, transferred_file_size, bytes, literal, matched, redo_indices,
/// delayed_updates)`. `transferred_file_size` mirrors upstream `receiver.c:847`
/// `stats.total_transferred_size += F_LENGTH(file)`, summed at the same point as
/// `files_transferred`.
type PipelineResult = (usize, u64, u64, u64, u64, Vec<usize>, Vec<DelayedUpdate>);

impl From<PipelineResult> for PassTotals {
    fn from(
        (files, file_size, bytes_received, literal_bytes, matched_bytes, redo, delayed): PipelineResult,
    ) -> Self {
        Self {
            files,
            file_size,
            bytes_received,
            literal_bytes,
            matched_bytes,
            redo,
            delayed,
        }
    }
}

/// How `recv_generator()` settled an entry it did not request from the sender,
/// which selects the `remove_source_files` test upstream applies before
/// `goto return_with_success`.
#[derive(Clone, Copy, Debug)]
pub(in crate::receiver) enum Settled {
    /// Already in place, found in an alternate directory, or a device or
    /// special file made here: confirmed under `--remove-source-files` only.
    ///
    /// upstream: generator.c:2414, :2504, :2547, :2634, :2735 -
    /// `remove_source_files == 1`.
    InPlace,
    /// A symlink made here: "one of the items that the old
    /// `--remove-sent-files` option would remove", so either spelling
    /// confirms it.
    ///
    /// upstream: generator.c:2460-2464 - `if (remove_source_files)`.
    SymlinkCreated,
}

impl ReceiverContext {
    /// Sends `MSG_SUCCESS(ndx)` for each confirmed flat index when
    /// `--remove-source-files` is active; otherwise discards them.
    ///
    /// upstream: receiver.c:1502-1503 and receiver.c:777-778 -
    /// `if (remove_source_files || ...) send_msg_success(fname, ndx)`.
    pub(in crate::receiver) fn send_source_removals<W>(
        &self,
        writer: &mut W,
        confirmed: Vec<usize>,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        if !self.config.flags.remove_source_files {
            return Ok(());
        }
        for flat_idx in confirmed {
            writer.send_msg_success(self.flat_to_wire_ndx(flat_idx))?;
        }
        Ok(())
    }

    /// Sends `MSG_SUCCESS(ndx)` for an entry the generator settled without
    /// requesting it, so the sender removes its source.
    ///
    /// upstream: generator.c:2737-2740 `return_with_success:` -
    /// `if (!dry_run) send_msg_success(fname, ndx)`, reached from every
    /// `goto return_with_success`; io.c:1286 keeps a batch-only generator
    /// silent.
    pub(in crate::receiver) fn send_generator_success<W>(
        &self,
        writer: &mut W,
        flat_idx: usize,
        settled: Settled,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let flags = &self.config.flags;
        let wanted = match settled {
            Settled::InPlace => flags.remove_source_files && !flags.remove_sent_files,
            Settled::SymlinkCreated => flags.remove_source_files,
        };
        if wanted && !flags.dry_run && !flags.only_write_batch {
            writer.send_msg_success(self.flat_to_wire_ndx(flat_idx))?;
        }
        Ok(())
    }

    /// Delivers the diagnostics the pipelined receiver queued (failed
    /// verification, per-file transfer errors) to the sink upstream's
    /// `rwrite()` selects for this process.
    ///
    /// A SERVER receiver (the far end of a push) frames each line for the
    /// client; a CLIENT receiver (a pull) owns the terminal and writes to its
    /// own stdout/stderr. Sending a frame from a client receiver is not merely
    /// a cosmetic slip: the peer is a `--server --sender` whose stdout IS the
    /// wire, so the text it renders lands in the middle of the multiplexed
    /// stream and desyncs the very phase-2 redo the warning announces.
    ///
    /// The queued text carries no trailing newline (it is asserted verbatim by
    /// the queueing unit tests); upstream's `rprintf` format strings end in
    /// `\n`, so the terminator is appended here, at the single point where the
    /// line becomes output.
    ///
    /// # Upstream Reference
    ///
    /// - `log.c:545-642` - `rwrite()`: `am_server` sends the frame and returns,
    ///   otherwise `FERROR_XFER`/`FWARNING` go to stderr and `FINFO` to stdout
    /// - `receiver.c:1241-1244` - the `failed verification` warning/error text
    fn emit_pipeline_messages<W>(
        &self,
        writer: &mut W,
        messages: Vec<(protocol::MessageCode, String)>,
    ) where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        for (code, text) in messages {
            let line = format!("{text}\n");
            // A diagnostic that cannot be delivered must not abort the
            // transfer; upstream's rwrite() likewise ignores the write result.
            let _ = match code {
                protocol::MessageCode::ErrorXfer => self.emit_error_xfer_line(writer, &line),
                protocol::MessageCode::Warning => self.emit_warning_line(writer, &line),
                protocol::MessageCode::Error => self.emit_error_line(writer, &line),
                _ => self.emit_info_line(writer, &line),
            };
        }
    }

    /// Emits the per-file outcomes the last drain queued, in the order the
    /// disk thread produced them, so a file's `MSG_SUCCESS` and the warnings
    /// of the files around it reach the peer in file order.
    ///
    /// upstream: receiver.c:1505-1538 - each file's success or
    /// failed-verification report is sent before the next file is received.
    pub(super) fn emit_drain_events<W>(
        &self,
        writer: &mut W,
        pipelined_receiver: &mut crate::pipeline::receiver::PipelinedReceiver,
    ) -> io::Result<()>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        use crate::pipeline::receiver::PeerEvent;
        for event in pipelined_receiver.drain_peer_events() {
            match event {
                PeerEvent::Message(code, text) => {
                    self.emit_pipeline_messages(writer, vec![(code, text)]);
                }
                PeerEvent::Success(flat_idx) => {
                    self.note_hardlink_verified(flat_idx);
                    self.send_source_removals(writer, vec![flat_idx])?;
                }
            }
        }
        Ok(())
    }

    /// Runs one commit drain, flushing whatever the drain queued for the peer
    /// even when the drain itself is fatal.
    ///
    /// A bare `?` on the drain returns before `emit_peer_messages`, so the
    /// per-file diagnostic that explains the abort - `keep_backup failed: ...`
    /// for the commit-path backup that upstream answers with
    /// `exit_cleanup(RERR_FILEIO)` - dies with the loop and the operator sees
    /// only the exit line. Upstream loses nothing here: `_exit_cleanup()`
    /// reaches `io_flush(MSG_FLUSH)` before the process ends, so the `FERROR`
    /// the failed operation printed is already on its way out.
    ///
    /// # Upstream Reference
    ///
    /// - `cleanup.c:263-274` - `_exit_cleanup()` flushes queued
    ///   messages on the fatal path.
    /// - `rsync.c:956-959` - the backup failure that makes this
    ///   path reachable.
    pub(super) fn drain_or_report<W, F>(
        &self,
        writer: &mut W,
        pipelined_receiver: &mut crate::pipeline::receiver::PipelinedReceiver,
        drain: F,
    ) -> io::Result<(u64, Vec<(PathBuf, String)>)>
    where
        W: crate::writer::MsgInfoSender + ?Sized,
        F: FnOnce(
            &mut crate::pipeline::receiver::PipelinedReceiver,
        ) -> io::Result<(u64, Vec<(PathBuf, String)>)>,
    {
        let outcome = drain(pipelined_receiver);
        if outcome.is_err() {
            // The drain's own error outranks a failure to report it.
            let _ = self.emit_drain_events(writer, pipelined_receiver);
        }
        outcome
    }

    /// Pipelined transfer loop with decoupled network/disk I/O.
    ///
    /// Fills a sliding window of file requests, computes signatures in parallel
    /// when the batch exceeds the configured signature threshold, then processes responses
    /// with a background disk commit thread. Returns
    /// `(files_transferred, bytes, literal, matched, redo_indices, delayed_updates)`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::receiver) fn run_pipeline_loop_decoupled<
        R: Read,
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        pipeline_config: PipelineConfig,
        setup: &PipelineSetup,
        mut feed: CandidateFeed<'_>,
        metadata_errors: &mut Vec<(PathBuf, String)>,
        is_redo_pass: bool,
        // Progress accounting across multiple invocations. Every driver calls
        // this once per batch of the file list (a candidate chunk or an
        // INC_RECURSE sub-list segment) and passes the running transferred-file
        // count as the offset, so `files_done` keeps climbing across calls
        // instead of restarting at 0.
        files_done_offset: usize,
        progress: &mut Option<&mut dyn crate::TransferProgressCallback>,
        // The connection-wide NDX diff-state codecs. Upstream io.c::write_ndx /
        // read_ndx keep a single static prev_positive/prev_negative for the whole
        // connection; the phase-2 redo pass (generator.c:3140-3180) re-requests a
        // file through that SAME state. The caller therefore threads one codec
        // pair through both the phase-1 and the redo call so the redo request's
        // positive NDX diff-encodes against the last phase-1 index, not a reset
        // base. Creating fresh codecs per pass (the pre-fix bug) reset
        // prev_positive to -1, so the daemon-sender decoded the redo NDX against
        // its running state and mis-read the file index, truncating the mux
        // stream ("multiplexed frame truncated").
        ndx_write_codec: &mut MonotonicNdxWriter,
        ndx_read_codec: &mut NdxCodecEnum,
        // Write the phase-ending NDX_DONE once the last request is out, as
        // upstream's generator does without INC_RECURSE (generator.c:3368-3370),
        // instead of leaving it to `finalize_transfer`.
        end_phase_after_requests: bool,
    ) -> io::Result<PipelineResult> {
        let mut candidates = CandidateQueue::new();
        self.fill_candidates(
            &mut feed,
            &mut candidates,
            pipeline_config.window_size,
            writer,
            setup,
            metadata_errors,
        )?;

        // Nothing to transfer: no disk thread, but the itemize messages of the
        // candidate pass go out before the NDX_DONE handshake.
        // upstream: generator.c sends itemize immediately per-file via rwrite()
        if candidates.len() == 0 {
            writer.flush()?;
            return Ok((0, 0, 0, 0, 0, Vec::new(), Vec::new()));
        }

        let mut pass = TransferPass::open(
            self,
            setup,
            pipeline_config,
            is_redo_pass,
            files_done_offset,
        )?;
        let mut io = PassIo {
            reader,
            writer,
            ndx_write: ndx_write_codec,
            ndx_read: ndx_read_codec,
            metadata_errors,
            progress,
        };
        let outcome = self.drive_pass(
            &mut pass,
            &mut io,
            &mut feed,
            &mut candidates,
            end_phase_after_requests,
        );
        let totals = pass.close(self, &mut io, outcome)?;
        Ok((
            totals.files,
            totals.file_size,
            totals.bytes_received,
            totals.literal_bytes,
            totals.matched_bytes,
            totals.redo,
            totals.delayed,
        ))
    }

    /// Requests everything `feed` yields and reads the answers, then settles
    /// the files and itemizes the hard links to them.
    fn drive_pass<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        pass: &mut TransferPass<'_>,
        io: &mut PassIo<'_, '_, R, W>,
        feed: &mut CandidateFeed<'_>,
        candidates: &mut CandidateQueue,
        end_phase_after_requests: bool,
    ) -> io::Result<()> {
        use crate::shared::TransferDeadline;

        let deadline = self.config.stop_at.map(TransferDeadline::from_system_time);
        let setup = pass.setup();
        let mut phase_ended = false;
        loop {
            // upstream: io.c:807 - perform_io() acts on got_kill_signal at
            // its loop boundary, never mid-frame. Same here: a shutdown
            // request between two file responses aborts the loop, and
            // `TransferPass::close` hands the disk thread its Shutdown message
            // so the in-flight temp file is finalised per --partial /
            // --partial-dir.
            crate::shared::check_shutdown()?;
            if deadline.as_ref().is_some_and(TransferDeadline::is_reached) {
                break;
            }

            self.fill_candidates(
                feed,
                candidates,
                pass.free_slots(),
                io.writer,
                setup,
                io.metadata_errors,
            )?;
            let slots = pass.free_slots();
            pass.request(self, io, candidates.take(slots))?;

            if end_phase_after_requests && !phase_ended {
                // An empty queue may still have a chunk left to decide.
                if candidates.len() == 0 {
                    self.fill_candidates(
                        feed,
                        candidates,
                        1,
                        io.writer,
                        setup,
                        io.metadata_errors,
                    )?;
                }
                if candidates.is_finished() {
                    // upstream: generate_files() checks every entry before its NDX_DONE
                    // (generator.c:3355-3370): those after the last record are checked here.
                    self.keepalive_checks_before(self.file_list.len(), io.writer)?;
                    self.write_phase_end(io.writer)?;
                    phase_ended = true;
                }
            }

            if pass.is_answered() {
                break;
            }
            pass.answer(self, io)?;
        }

        pass.collect(self, io)?;
        if pass.is_redo() || self.streams_lists {
            return Ok(());
        }

        // upstream: generator.c:2645 finish_hard_link() itemizes every
        // follower once the leader completes, before the phase-1 NDX_DONE.
        // Emit through the request-phase NDX diff-state (never the redo
        // pass, which carries no new followers) so a pushing client's
        // sender renders each `hf...` / `=> leader` row.
        let leaders = self.hardlink_leaders();
        let end = self.file_list.len();
        let mut next = 0;
        while next < end {
            next = self.emit_hardlink_follower_itemize(
                io.writer,
                io.ndx_write.inner_mut(),
                &leaders,
                next..end,
                &setup.dest_dir,
                #[cfg(unix)]
                setup.sandbox.as_deref(),
            )?;
            // The last batch's echoes are read at the phase boundary.
            if next < end {
                self.read_follower_echoes(&mut *io.reader, io.ndx_read)?;
            }
        }
        Ok(())
    }

    /// Takes the session's token decoder, building it on first use. The caller
    /// hands it back through `session_token_reader` when its pass ends.
    pub(super) fn take_session_token_reader(
        &mut self,
        request_config: &RequestConfig,
    ) -> io::Result<crate::token_reader::TokenReader> {
        match self.session_token_reader.take() {
            Some(reader) => Ok(reader),
            None => request_config.create_token_reader(),
        }
    }

    /// Writes the xattr request that follows an `ITEM_REPORT_XATTR` row: the
    /// abbreviated values the destination entry does not hold.
    ///
    /// upstream: generator.c:687 - `send_xattr_request(NULL, file, ...)`, under
    /// the `preserve_xattrs && do_xfers` gate four lines above it.
    fn write_item_xattr_request<W: Write + ?Sized>(
        &self,
        writer: &mut W,
        dest_dir: &Path,
        entry: &FileEntry,
    ) -> io::Result<()> {
        let dest = if entry.path().as_os_str() == "." {
            dest_dir.to_path_buf()
        } else {
            dest_dir.join(entry.path())
        };
        match self.build_xattr_request(entry, Some(&dest)) {
            Some(list) => crate::receiver::write_xattr_request(&mut *writer, &list),
            None => protocol::write_varint(&mut *writer, 0),
        }
    }

    /// Writes one metadata-only itemize record (`NDX + iflags`, nothing else)
    /// and queues its pending echo behind the in-flight transfer requests.
    ///
    /// The record produces no sum head, basis byte, or xname - the framing
    /// bits were stripped at record time (`record_no_transfer_itemize`). An
    /// `ITEM_REPORT_XATTR` row is followed by its xattr request. The sender
    /// answers with a `write_ndx_and_attrs()` echo, so a
    /// placeholder pending rides the FIFO queue and the pop side consumes the
    /// echo in order with the transfer replies.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:673-676` - `write_ndx()` + `write_shortint(iflags)`
    /// - `sender.c:306-308` - the sender logs the row, then echoes the attrs
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_no_transfer_itemize<W: Write + ?Sized>(
        &self,
        writer: &mut W,
        ndx_write_codec: &mut impl protocol::codec::NdxCodec,
        pipeline: &mut InFlightRequests,
        dest_dir: &Path,
        file_idx: usize,
        file_entry: FileEntry,
        file_path: PathBuf,
        base_iflags: u32,
        load: Load,
    ) -> io::Result<()> {
        let wire_ndx = self.itemize_wire_ndx(file_idx);
        ndx_write_codec.write_ndx(&mut *writer, wire_ndx)?;
        writer.write_all(&((base_iflags & 0xFFFF) as u16).to_le_bytes())?;
        // upstream: generator.c:679-685 - the request for the abbreviated
        // values the destination entry (fnamecmp == fname) does not hold. A
        // row never carries ITEM_XNAME_FOLLOWS, so the `want_xattr_optim`
        // exception cannot apply.
        if base_iflags & crate::generator::ItemFlags::ITEM_REPORT_XATTR != 0 {
            self.write_item_xattr_request(&mut *writer, dest_dir, &file_entry)?;
        }
        pipeline.push(
            crate::pipeline::PendingTransfer::new_full_transfer(wire_ndx, file_path.clone(), 0),
            (file_idx, file_path, file_entry, base_iflags),
            load,
        );
        Ok(())
    }

    /// The wire loop of a mode that writes nothing to the destination: one
    /// itemize record per planned entry, each answered by the sender's echo.
    ///
    /// Without `batch` this is the `--dry-run` loop. It mirrors upstream
    /// generator.c during `!do_xfers`: sends NDX and iflags for each planned
    /// item, and no sum head or file data is exchanged. This is what makes a
    /// push dry run print anything at all: on a push this side is the server
    /// receiver, its rows never reach the user's terminal directly, and the
    /// client sender renders them from exactly these iflags.
    ///
    /// The dry-run rows do not wait for their echoes, as far as `pacing` allows.
    /// The caller reads the ones that are left, and flushes.
    ///
    /// With `batch` it is the `--only-write-batch` loop: the entries that are
    /// not transferred are itemized exactly as above, each transfer item
    /// becomes a real request through [`OnlyWriteBatchRequests::request`], and
    /// every row waits for its answer.
    ///
    /// The plan carries non-transfer items too - a new directory, a new symlink,
    /// an attribute-only regular-file change - because upstream's `itemize()`
    /// writes NDX + iflags for every entry with significant flags, not just the
    /// ones with `ITEM_TRANSFER` (generator.c:670-689), and the peer's
    /// `send_files()` echoes both kinds (sender.c:306-324 for non-transfer,
    /// sender.c:361-364 for `!do_xfers` transfers).
    ///
    /// Returns `(transfer_items, transferred_size)` - upstream bumps
    /// `stats.xferred_files` and `stats.total_transferred_size` before the
    /// `if (!do_xfers)` continue (receiver.c:844-847), so a dry run reports the
    /// same "Number of regular files transferred" as the real run would.
    ///
    /// upstream: generator.c:2294-2399 - `!do_xfers` path sends write_ndx() then
    /// goto cleanup, skipping write_sum_head(). generator.c:3368-3370 - without
    /// INC_RECURSE the phase's `NDX_DONE` follows the last row at once.
    /// sender.c:483-500 - `!do_xfers` logs the item and echoes
    /// write_ndx_and_attrs() without receive_sums().
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_plan_loop<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        plan: &[super::candidates::DryRunItem],
        ndx_write_codec: &mut MonotonicNdxWriter,
        ndx_read_codec: &mut NdxCodecEnum,
        mut batch: Option<&mut OnlyWriteBatchRequests<'_>>,
        pacing: &mut EchoPacing,
    ) -> io::Result<(usize, u64)> {
        let mut transfer_items = 0usize;
        let mut transferred_size = 0u64;
        let write_iflags = self.protocol.supports_iflags();
        // upstream: generator.c:682, receiver.c:987 - without do_xfers no xattr
        // request is written and the echo carries no values.
        let preserve_xattrs = self.requests_xattr_values();
        let mut row = Vec::new();

        for &(file_idx, item_iflags) in plan {
            let needs_transfer = item_iflags & crate::generator::ItemFlags::ITEM_TRANSFER != 0;
            if needs_transfer {
                if self.config.connection.dry_run_is_one_sided {
                    return Err(crate::OptionsRejected::OneSidedDryRun.into());
                }
                // upstream: receiver.c:846-847 - xferred_files and
                // total_transferred_size are summed before the `!do_xfers`
                // continue, so a dry run reports what the real run would move.
                transfer_items += 1;
                transferred_size += self.file_list[file_idx].size();
            }

            // upstream: generator.c:673,690-693 - below protocol 29 itemize()
            // logs a non-transfer item locally and writes nothing; only the
            // notify_others write_ndx() (generator.c:2872) crosses the wire.
            // The peer's sender implies ITEM_TRANSFER for every pre-29 NDX
            // (rsync.c:389-390), so a directory NDX here is a protocol error.
            if !write_iflags && !needs_transfer {
                continue;
            }

            if self.release_lists_at(
                file_idx,
                false,
                pacing.unfinished(),
                pacing.pending_mut(),
                ndx_write_codec,
                &mut *writer,
            )? {
                writer.flush()?;
            }
            // upstream: generator.c:3355-3364 - see receiver::loopchk.
            pacing.wrote(FRAME_HEADER * self.keepalive_checks_before(file_idx, writer)?);
            let named = match batch.as_deref_mut() {
                // upstream: generator.c:2886-2915 - with do_xfers set the
                // request goes on to carry a real sum head.
                Some(batch) if needs_transfer => batch.request(
                    self,
                    reader,
                    writer,
                    ndx_write_codec,
                    ndx_read_codec,
                    file_idx,
                    item_iflags,
                )?,
                _ => {
                    row.clear();
                    // upstream: generator.c:2376 - write_ndx(f_out, ndx); a released
                    // sub-list head goes out on its gap NDX (generator.c:3324).
                    let ndx = self.itemize_wire_ndx(file_idx);
                    ndx_write_codec.write_ndx(&mut row, ndx)?;

                    // upstream: generator.c:2375-2387 then itemize() at 581-600 - the
                    // iflags shortint carries the full itemize bits computed against the
                    // pre-transfer destination (ITEM_IS_NEW for an absent one, the
                    // attribute diff for an existing one). Sending a bare ITEM_TRANSFER
                    // here made every pushed file render as `<f.........` instead of
                    // `<f+++++++++` and left the peer's created-file tally at zero.
                    if write_iflags {
                        row.extend_from_slice(&((item_iflags & 0xFFFF) as u16).to_le_bytes());
                    }
                    let len = row.len() + self.unechoed_release_bytes();
                    if pacing.is_full(len) {
                        writer.flush()?;
                        while pacing.must_drain(len) {
                            self.read_row_echo(reader, ndx_read_codec)?;
                            pacing.answered();
                        }
                    }
                    writer.write_all(&row)?;
                    pacing.sent_row(ndx, row.len());

                    if let Some(batch) = batch.as_deref() {
                        // upstream: generator.c:682-687 - `--only-write-batch`
                        // keeps do_xfers set, so the request follows the row.
                        if preserve_xattrs
                            && item_iflags & crate::generator::ItemFlags::ITEM_REPORT_XATTR != 0
                        {
                            self.write_item_xattr_request(
                                &mut *writer,
                                &batch.setup.dest_dir,
                                &self.file_list[file_idx],
                            )?;
                        }
                        writer.flush()?;
                        self.read_row_echo(reader, ndx_read_codec)?;
                        pacing.answered();
                    }
                    true
                }
            };
            pacing.wrote(FRAME_HEADER * self.keepalive_checks_before(file_idx + 1, writer)?);
            if self.release_lists_at(
                file_idx,
                true,
                pacing.unfinished(),
                pacing.pending_mut(),
                ndx_write_codec,
                &mut *writer,
            )? {
                writer.flush()?;
            }

            // upstream: rsync.c:868-872 set_file_attrs emits the bare-name
            // notice AFTER the transfer decision is known. A dry-run sender
            // cannot decline a row, so the row itself settles it. Under
            // `-i`/`-vi` the itemize row already carries the name, so the bare
            // name is suppressed. Transfer items only: a directory's `-v` name
            // line is produced by the deferred `verbose_dir_lines` buffer, so
            // naming it here too would double it. A file the sender of an
            // `--only-write-batch` run declined is not named.
            if named
                && needs_transfer
                && self.config.flags.verbose
                && self.config.connection.client_mode
                && !self.should_emit_itemize()
            {
                info_log!(Name, 1, "{}", self.file_list[file_idx].path().display());
            }
        }

        Ok((transfer_items, transferred_size))
    }

    /// Reads the echo of one row that asked for no data.
    ///
    /// upstream: sender.c:637-639 - the sender echoes a record that is not a
    /// transfer with write_ndx_and_attrs() and never opens a file for it, and a
    /// dry-run sender has do_xfers clear and echoes a transfer the same way
    /// (sender.c:698-702), so no decline can answer such a row.
    pub(super) fn read_row_echo<R: Read>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        let preserve_xattrs = self.requests_xattr_values();
        let want_xattr_optim = self.protocol.as_u8() >= 31
            && self.compat_flags.is_some_and(|f| {
                !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
            });
        match self.read_non_transfer_echo(
            reader,
            ndx_read_codec,
            preserve_xattrs,
            want_xattr_optim,
        )? {
            None => Ok(()),
            Some(declined) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "sender declined NDX {declined} of a row that asked for no data - \
                     request stream desynchronised"
                ),
            )),
        }
    }

    /// Reads the sender's `write_ndx_and_attrs()` echo of one non-transfer-mode
    /// request (`--dry-run`, `--only-write-batch`), or the index of a file it
    /// declined instead.
    ///
    /// Marker-aware, with this receiver as the sink: once INC_RECURSE sub-lists
    /// are consumed lazily, the sender may put the next sub-list
    /// (`NDX_FLIST_OFFSET` + entries) ahead of the echo, and that segment is
    /// appended to the file list here instead of being misread as the echo's
    /// NDX. Without INC_RECURSE no marker is ever sent, so the bytes consumed
    /// are exactly the plain NDX + attrs read.
    ///
    /// upstream: rsync.c:328-451 - `read_ndx_and_attrs()`.
    fn read_non_transfer_echo<R: Read>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        ndx_read_codec: &mut NdxCodecEnum,
        preserve_xattrs: bool,
        want_xattr_optim: bool,
    ) -> io::Result<Option<i32>> {
        match read_reply(
            reader,
            ndx_read_codec,
            self,
            preserve_xattrs,
            want_xattr_optim,
        )? {
            Reply::Item(ndx, _) => {
                self.trace_recv_files(ndx);
                Ok(None)
            }
            Reply::Declined(ndx) => Ok(Some(ndx)),
            // upstream: rsync.c:339-340 - NDX_DONE ends the phase; an echo still
            // outstanding means the sender dropped it.
            Reply::PhaseEnd => Err(sender_dropped_an_echo()),
        }
    }

    /// Names the entry behind a wire NDX the receiver has just read.
    ///
    /// upstream: receiver.c:974-975 - recv_files() prints this for every
    /// index it reads, before it knows whether the sender will transfer it,
    /// so an itemize-only echo (a directory, a symlink, an up-to-date file)
    /// is named as well as a transfer. Under INC_RECURSE a directory's row
    /// travels on the gap NDX just below its sub-list, which names that
    /// sub-list's directory (receiver.c:954-960).
    pub(in crate::receiver) fn trace_recv_files(&self, wire_ndx: i32) {
        if !logging::debug_gte(logging::DebugFlag::Recv, 1) {
            return;
        }
        let name = match self.wire_to_flat_ndx(wire_ndx) {
            Some(flat_idx) => self.file_list[flat_idx].path().clone(),
            None => match self.gap_ndx_dir_name(wire_ndx) {
                Some(name) => name,
                None => return,
            },
        };
        debug_log!(Recv, 1, "recv_files({})", name.display());
    }

    /// Receiver loop for `--only-write-batch=X` (upstream `write_batch < 0`).
    ///
    /// Unlike a dry run through [`run_plan_loop`](Self::run_plan_loop), the
    /// generator sends REAL block checksums (a full sum head + signature per
    /// file), because
    /// upstream forces `dry_run = 1` only after `do_xfers` is computed
    /// (main.c:2163), so `do_xfers` stays 1 and the sender needs the checksums
    /// to build its batch. Nothing is written to the destination either way -
    /// upstream's `write_batch < 0` arm logs the item and `continue`s
    /// (receiver.c:874-884) - but where the sender's delta goes differs by
    /// direction, and so does what this loop must read back:
    ///
    /// - PUSH (this side is the remote server receiver, `am_server`): the
    ///   client sender diverted its token stream into its own batch fd
    ///   (sender.c:557 `f_xfer = write_batch < 0 ? batch_fd : f_out`), so only
    ///   the bare NDX+attrs echo from `write_ndx_and_attrs(f_out, ...)`
    ///   (sender.c:483-500) reaches the wire. Reading further would block forever.
    /// - PULL (this side is the local client receiver, `!am_server`): upstream
    ///   never forwards the flag to the remote sender (options.c:3414 sits in
    ///   the `am_sender` block), so that sender is an ordinary one writing sum
    ///   head + delta + file checksum onto the wire. Upstream drains it with
    ///   `discard_receive_data()` (receiver.c:876-877); skipping the read would
    ///   desync the connection - the next NDX read would parse delta bytes as a
    ///   frame header. The batch is recorded by the local tee on the read side
    ///   (io.c `write_batch_monitor_in`), so the stream must actually flow.
    ///
    /// Requests are sent one file at a time, flushing before each echo read, so
    /// there is no risk of a buffer-fill deadlock against a large signature.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:2163` - `if (write_batch < 0) dry_run = 1` (do_xfers stays 1)
    /// - `sender.c:865-866` - `write_ndx_and_attrs(f_out); write_sum_head(f_xfer)`
    /// - `receiver.c:874-884` - `write_batch < 0`: log, `if (!am_server)`
    ///   `discard_receive_data()`, no dest write
    /// - `receiver.c:567-570` - `discard_receive_data()`
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_only_write_batch_loop<
        R: Read,
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        plan: &[super::candidates::DryRunItem],
        files_to_transfer: &[(usize, PathBuf, u32)],
        setup: &PipelineSetup,
        ndx_write_codec: &mut MonotonicNdxWriter,
        ndx_read_codec: &mut NdxCodecEnum,
        pacing: &mut EchoPacing,
    ) -> io::Result<()> {
        if plan.is_empty() {
            return Ok(());
        }

        let preserve_xattrs = self.config.flags.xattrs;
        let want_xattr_optim = self.protocol.as_u8() >= 31
            && self.compat_flags.is_some_and(|f| {
                !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
            });

        let request_config = RequestConfig {
            protocol: self.protocol,
            write_iflags: self.protocol.supports_iflags(),
            checksum_length: setup.checksum_length,
            checksum_algorithm: setup.checksum_algorithm,
            negotiated_algorithms: self.negotiated_algorithms,
            compat_flags: self.compat_flags,
            checksum_seed: self.checksum_seed,
            use_sparse: self.config.flags.sparse,
            do_fsync: self.config.write.fsync,
            temp_dir: self.config.temp_dir.clone(),
            write_devices: self.config.write.write_devices,
            inplace: self.config.write.inplace,
            inplace_partial: self.config.write.inplace_partial,
            preserve_perms: self.config.flags.perms,
            partial_dir: self.config.partial_dir_in_effect(),
            am_daemon: self.config.connection.served_module_root().is_some(),
            io_uring_policy: self.config.write.io_uring_policy,
            io_uring_depth: self.config.write.io_uring_depth,
            preserve_xattrs,
            want_xattr_optim,
            append: self.config.flags.append,
            append_verify: self.config.flags.append_verify,
        };

        // upstream: receiver.c:876 `if (!am_server) discard_receive_data(...)`.
        // `client_mode` is oc's `!am_server`, so only a pull drains a delta.
        let discard_sender_data = self.config.connection.client_mode;
        // upstream: token.c keeps one decompression context for the whole
        // session (the zstd DCtx must survive file boundaries), so build the
        // reader once and `reset()` it per file.
        let token_reader = if discard_sender_data {
            Some(self.take_session_token_reader(&request_config)?)
        } else {
            None
        };
        // upstream: receiver.c:558 - `receive_data()` always trails the token
        // stream with `read_buf(f_in, sender_file_sum, xfer_sum_len)`, even on
        // the discard path where there is nothing to verify against.
        let discard_checksum_len = ChecksumVerifier::new(
            self.negotiated_algorithms.as_ref(),
            self.protocol,
            self.checksum_seed,
            self.compat_flags.as_ref(),
        )
        .digest_len();

        let mut requests = OnlyWriteBatchRequests {
            setup,
            paths: files_to_transfer
                .iter()
                .map(|(file_idx, path, _)| (*file_idx, path.as_path()))
                .collect(),
            request_config,
            token_reader,
            discard_checksum_len,
        };
        // upstream: generator.c:671-676 - itemize() writes NDX + iflags for
        // every entry with significant flags whatever write_batch says, so the
        // wire is driven from the same plan a dry run uses.
        self.run_plan_loop(
            reader,
            writer,
            plan,
            ndx_write_codec,
            ndx_read_codec,
            Some(&mut requests),
            pacing,
        )?;

        if requests.token_reader.is_some() {
            self.session_token_reader = requests.token_reader;
        }
        Ok(())
    }
}

/// The transfer requests of one `--only-write-batch` run.
///
/// Holds what stays the same from file to file, so
/// [`ReceiverContext::run_plan_loop`] can hand it each transfer item of the
/// plan in turn.
pub(in crate::receiver) struct OnlyWriteBatchRequests<'a> {
    setup: &'a PipelineSetup,
    /// Destination path of every file the candidate pass selected.
    paths: std::collections::HashMap<usize, &'a std::path::Path>,
    request_config: RequestConfig,
    /// Present on a pull, where the sender's delta has to be drained.
    token_reader: Option<crate::token_reader::TokenReader>,
    discard_checksum_len: usize,
}

impl OnlyWriteBatchRequests<'_> {
    /// Requests one file with its real itemize flags and a real sum head, and
    /// consumes the sender's answer. Returns `false` when the sender declined
    /// the file.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2836-2884` - `notify_others` writes the NDX and calls
    ///   `itemize()` with the real stat, so the iflags carry the attribute
    ///   diff and not a bare `ITEM_TRANSFER`
    /// - `generator.c:2893-2915` - the sum head and block checksums follow
    #[allow(clippy::too_many_arguments)]
    fn request<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        ndx_write_codec: &mut MonotonicNdxWriter,
        ndx_read_codec: &mut NdxCodecEnum,
        file_idx: usize,
        iflags: u32,
    ) -> io::Result<bool> {
        let Some(&file_path) = self.paths.get(&file_idx) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("planned transfer of file index {file_idx} has no destination path"),
            ));
        };
        let setup = self.setup;
        let file_entry = &ctx.file_list[file_idx];
        // upstream: generator.c:2401-2409 - compute the basis signature and
        // send a real sum head so the sender can diff against the receiver's
        // basis (empty when no basis exists, driving a whole-file batch).
        let basis_config = BasisFileConfig {
            #[cfg(unix)]
            sandbox: setup.sandbox.as_deref(),
            ndx: ctx.flat_to_wire_ndx(file_idx),
            file_path,
            dest_dir: &setup.dest_dir,
            relative_path: file_entry.path(),
            target_size: file_entry.size(),
            target_mtime: file_entry.mtime(),
            fuzzy_level: ctx.config.flags.fuzzy_level,
            reference_directories: &ctx.config.reference_directories,
            partial_dir: ctx.config.partial_dir.as_deref(),
            protocol: ctx.protocol,
            checksum_length: setup.checksum_length,
            checksum_algorithm: setup.checksum_algorithm,
            whole_file: ctx.config.flags.whole_file,
            compat_flags: ctx.compat_flags,
            block_size: ctx.config.block_size,
            // upstream: `--only-write-batch` clears do_xfers, so the
            // generator bails to notify_others before the delta-path
            // backup branch (generator.c:2759 vs :2806) - no pre-image
            // copy is made and the basis stays FNAMECMP_FNAME.
            inplace_backup: None,
        };
        let basis = find_basis_file_with_config(&basis_config);

        // upstream: generator.c:2377 write_ndx + write_sum_head(f_out, s).
        send_file_request(
            writer,
            &mut *ndx_write_codec,
            ctx.flat_to_wire_ndx(file_idx),
            file_path.to_path_buf(),
            basis.signature,
            basis.basis_path,
            basis.fnamecmp_type,
            basis.xname.as_deref(),
            file_entry.size(),
            iflags,
            &self.request_config,
        )?;

        // Flush before blocking on the echo so the sender has the full
        // request. On a push it reads the sum head, writes the delta into
        // its own batch fd, and echoes only NDX+attrs back to us.
        writer.flush()?;

        // upstream: sender.c:483-500 - write_ndx_and_attrs(f_out, ...) echo.
        // This sender keeps do_xfers set (main.c:2163 forces dry_run only
        // after do_xfers is computed), so it opens the file before the echo
        // and answers one it cannot send with MSG_NO_SEND instead
        // (sender.c:747, 816, 846). No echo follows; the file is skipped.
        // One request is outstanding at a time, so it is the only one a
        // decline can name.
        if let Some(declined) = ctx.read_non_transfer_echo(
            reader,
            ndx_read_codec,
            self.request_config.preserve_xattrs,
            self.request_config.want_xattr_optim,
        )? {
            let awaited = ctx.flat_to_wire_ndx(file_idx);
            if declined != awaited {
                return Err(unrequested_decline(declined, awaited));
            }
            return Ok(false);
        }

        if let Some(token_reader) = self.token_reader.as_mut() {
            // upstream: sender.c:458 write_sum_head(f_xfer, s) - on a pull
            // `f_xfer == f_out`, so the sum head and the whole delta land
            // on the wire and must be consumed to keep the sender in
            // lockstep (receiver.c:876-877 discard_receive_data()).
            let echoed_sum_head = crate::receiver::wire::SumHead::read(reader)?;
            token_reader.reset();
            crate::delta_apply::discard_delta_stream(
                reader,
                token_reader,
                echoed_sum_head.layout(),
                self.discard_checksum_len,
            )?;
        }
        Ok(true)
    }
}
