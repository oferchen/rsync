//! Pipelined transfer loop with decoupled network and disk I/O.
//!
//! Implements the core pipeline that fills a request window, computes
//! signatures (parallel when batch is large enough), sends requests
//! sequentially, and processes responses with a background disk commit
//! thread. Used by both `run_pipelined` and `run_pipelined_incremental`.
//!
//! # Upstream Reference
//!
//! - `receiver.c:1002` - `recv_files()` main reception loop
//! - `generator.c:3119-3125` - phase 1 vs phase 2 checksum length selection
//! - `io.c:perform_io()` - upstream bidirectional I/O batching via `select()`

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use logging::{debug_log, info_log};
use protocol::codec::{MonotonicNdxWriter, NdxCodec, NdxCodecEnum};
use protocol::flist::FileEntry;

use crate::delta_apply::ChecksumVerifier;
use crate::pipeline::receiver::DelayedUpdate;
use crate::pipeline::{PipelineConfig, PipelineState};
use crate::receiver::basis::{BasisFileConfig, find_basis_file_with_config};
use crate::receiver::ndx_stream::{Reply, read_reply};
use crate::receiver::{PipelineSetup, ReceiverContext};

use super::candidate_feed::{CandidateFeed, CandidateQueue};
use super::echo_pacing::{EchoPacing, FRAME_HEADER};
use crate::transfer_ops::{
    RequestConfig, ResponseContext, process_file_response_streaming, request_bytes,
    send_file_request, send_file_request_xattr,
};

/// Per-file state the response handler needs for an in-flight request: the
/// flat file-list index, destination path, the owned entry (Stage 0 clones it
/// so the loop holds no borrow into `self.file_list`) and the generator's
/// base iflags.
type InFlightFile = (usize, PathBuf, FileEntry, u32);

/// Reports whether the transfer's DESTINATION is a block or character device,
/// without following a final symlink.
///
/// This is the `--write-devices` predicate. It is keyed on the destination
/// because that is the only end that can be a device: `--write-devices` streams
/// a REGULAR source file's contents into an EXISTING device node, so the
/// sender's file-list entry describes a regular file by construction and
/// keying the predicate on it can never be true.
///
/// # Upstream Reference
///
/// - `receiver.c:1328` - `write_to_device = write_devices && IS_DEVICE(st.st_mode)`,
///   where `st` is the `do_fstat()` of the opened destination/basis descriptor
///   (`receiver.c:1301-1303`), never the file-list entry.
/// - `receiver.c:1229` - that descriptor is opened via `do_open_atfd()`, which
///   forces `O_NOFOLLOW` (`syscall.c:4662`), so a symlinked destination is not
///   followed into a device; `symlink_metadata` is the same decision.
/// - `rsync.h:1459` - `IS_DEVICE(mode)` is `S_ISCHR(mode) || S_ISBLK(mode)`. FIFOs
///   and sockets are `IS_SPECIAL` (`rsync.h:1458`) and are NOT device targets.
#[cfg(unix)]
fn destination_is_device(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        let file_type = meta.file_type();
        file_type.is_block_device() || file_type.is_char_device()
    })
}

/// Windows has no `S_ISBLK`/`S_ISCHR` destination a transfer can write through,
/// so `--write-devices` never engages there.
#[cfg(not(unix))]
fn destination_is_device(_path: &std::path::Path) -> bool {
    false
}

/// The receiver's in-flight request window - wire state and per-file state
/// held as one unit.
///
/// [`PipelineState`] tracks the outstanding wire requests, while the response
/// handler additionally needs an [`InFlightFile`] per request. Upstream needs
/// no such pairing: its receiver reads the index off the wire and then looks
/// the file up by it (`rsync.c:327-436`), so the two can never disagree. Two
/// parallel queues can, because an entry is dropped out of band when the sender
/// declines a file (`MSG_NO_SEND`). A single missed drop does not fail loudly;
/// it silently pairs every later response with the wrong file.
///
/// Owning push, pop and eviction here is what makes that unrepresentable at a
/// call site, rather than a rule each of the three sites has to remember.
struct InFlightRequests {
    wire: PipelineState,
    files: VecDeque<InFlightFile>,
}

impl InFlightRequests {
    fn new(config: PipelineConfig) -> Self {
        let wire = PipelineState::new(config);
        let files = VecDeque::with_capacity(wire.window_size());
        Self { wire, files }
    }

    fn push(&mut self, pending: crate::pipeline::PendingTransfer, file: InFlightFile) {
        self.wire.push(pending);
        self.files.push_back(file);
    }

    /// Removes the oldest request together with its file state.
    fn pop(&mut self) -> Option<(crate::pipeline::PendingTransfer, InFlightFile)> {
        let pending = self.wire.pop()?;
        let file = self
            .files
            .pop_front()
            .expect("in-flight queues are only ever pushed and popped together");
        Some((pending, file))
    }

    /// Removes the request that a reply for `ndx` answers, with its file state.
    ///
    /// The sender works through the requests in the order it reads them
    /// (sender.c:605 `send_files()`), so that is the oldest one.
    ///
    /// # Errors
    ///
    /// A reply for any other index is a protocol violation.
    fn take_answered(
        &mut self,
        ndx: i32,
    ) -> io::Result<(crate::pipeline::PendingTransfer, InFlightFile)> {
        let expected = self.oldest_ndx();
        if ndx != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sender echoed NDX {ndx} but expected {expected} - protocol violation"),
            ));
        }
        Ok(self.pop().expect("the oldest request was just seen"))
    }

    /// The wire NDX of the oldest request, which the next reply answers.
    fn oldest_ndx(&self) -> i32 {
        self.wire
            .expected_ndx()
            .expect("an answer is only read while a request is outstanding")
    }

    /// Retires the request whose wire NDX equals `ndx` from anywhere in the
    /// window, dropping both its wire and file state; returns `true` when one
    /// was found. The two parallel queues are pushed and popped in lockstep, so
    /// the position `wire` reports addresses the same entry in `files`.
    ///
    /// upstream: io.c:1319-1370 `got_flist_entry_status(FES_NO_SEND, ndx)`
    /// retires the declined entry by index, not by the receiver's window front.
    fn retire_by_ndx(&mut self, ndx: i32) -> bool {
        match self.wire.retire_ndx(ndx) {
            Some(pos) => {
                self.files.remove(pos);
                true
            }
            None => false,
        }
    }

    /// Retires the request a sender declined (`MSG_NO_SEND`), wherever it sits
    /// in the window: the sender emits the message the moment an open fails
    /// (sender.c:747,816,846), ahead of replies it has yet to write.
    ///
    /// The sender has already set its I/O error, which is what makes the run
    /// exit 23, so dropping the file is correct and not fatal.
    ///
    /// # Errors
    ///
    /// A decline for an index that was never requested, see
    /// [`unrequested_decline`].
    ///
    /// upstream: io.c:1959-1975 -> `got_flist_entry_status(FES_NO_SEND, ndx)`
    /// retires the entry by index, not by any window front.
    fn retire_declined(&mut self, ndx: i32) -> io::Result<()> {
        if self.retire_by_ndx(ndx) {
            return Ok(());
        }
        Err(unrequested_decline(ndx, self.oldest_ndx()))
    }

    fn is_empty(&self) -> bool {
        self.wire.is_empty()
    }

    fn outstanding(&self) -> usize {
        self.wire.outstanding()
    }

    fn available_slots(&self) -> usize {
        self.wire.available_slots()
    }

    /// See [`PipelineState::accepts`].
    fn accepts(&self, bytes: usize) -> bool {
        self.wire.accepts(bytes)
    }
}

/// The error for a decline that names no outstanding request: the two ends no
/// longer agree on what was asked for. upstream aborts with `RERR_PROTOCOL`
/// when `ndx < flist->ndx_start` (io.c:1322-1323).
fn unrequested_decline(ndx: i32, awaited: i32) -> io::Error {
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

/// Whether sparse writing is active for this pass.
///
/// Mirrors upstream's sparse negation on the redo pass: on entering the redo
/// after an append transfer, `recv_files` runs `if (append_mode) sparse_files =
/// -sparse_files;`, and every downstream write path gates on `sparse_files > 0`
/// (receiver.c:364,524; fileio.c:165,227). The redo rewrites the file from
/// scratch, so the append+sparse interaction no longer holds and sparse must be
/// disabled for the resend. A non-redo pass, or a redo that was not append mode,
/// keeps sparse as configured.
///
/// upstream: receiver.c:recv_files
fn sparse_enabled_for_pass(sparse: bool, append: bool, is_redo_pass: bool) -> bool {
    sparse && !(is_redo_pass && append)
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
    fn emit_drain_events<W>(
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
    fn drain_or_report<W, F>(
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
        // instead of restarting at 0, and `flist_eof` as `flist_complete` (false
        // while more segments may still arrive - the `ir-chk` phase upstream
        // renders before the list is final).
        files_done_offset: usize,
        flist_complete: bool,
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
        use crate::disk_commit::{
            BackupConfig, DELAY_UPDATES_PARTIAL_DIR, DiskCommitConfig, PartialMode,
        };
        use crate::pipeline::receiver::{PipelinedReceiver, VerifyReport};
        use crate::shared::TransferDeadline;

        // The recording passes (directories, then symlinks, then specials, then
        // the candidate scan) each record no-transfer itemize rows; the queue
        // merges them into the request stream in flist order.
        let mut candidates = CandidateQueue::new();
        self.fill_candidates(
            &mut feed,
            &mut candidates,
            pipeline_config.window_size,
            writer,
            setup,
            metadata_errors,
        )?;

        // Early return when there is nothing to transfer - avoids spawning
        // the disk-commit thread, creating codecs, and pipeline state.
        // Flush buffered itemize messages from build_files_to_transfer()
        // so the generator sees them before the NDX_DONE handshake.
        // upstream: generator.c sends itemize immediately per-file via rwrite()
        if candidates.len() == 0 {
            writer.flush()?;
            return Ok((0, 0, 0, 0, 0, Vec::new(), Vec::new()));
        }

        let deadline = self.config.stop_at.map(TransferDeadline::from_system_time);

        // upstream: receiver.c:recv_files - on entering the redo pass after an
        // append transfer, `if (append_mode) sparse_files = -sparse_files;`
        // negates sparse_files, and every downstream write path only enables
        // sparse when `sparse_files > 0`. The redo rewrites the file from
        // scratch, so the append+sparse interaction no longer applies; sparse
        // writing must be disabled for the resend.
        let use_sparse = sparse_enabled_for_pass(
            self.config.flags.sparse,
            self.config.flags.append,
            is_redo_pass,
        );

        let request_config = RequestConfig {
            protocol: self.protocol,
            write_iflags: self.protocol.supports_iflags(),
            checksum_length: setup.checksum_length,
            checksum_algorithm: setup.checksum_algorithm,
            negotiated_algorithms: self.negotiated_algorithms,
            compat_flags: self.compat_flags,
            checksum_seed: self.checksum_seed,
            // upstream: receiver.c:recv_files negates sparse_files on an
            // append-triggered redo (see use_sparse computation above).
            use_sparse,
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
            preserve_xattrs: self.config.flags.xattrs,
            want_xattr_optim: self.protocol.as_u8() >= 31
                && self.compat_flags.is_some_and(|f| {
                    !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
                }),
            // upstream: receiver.c:824-836 - a phase-2 redo negates append_mode
            // (`append_mode = -append_mode`), so the re-request is a full
            // transfer that overwrites the file rather than appending to a
            // prefix the verify pass already rejected.
            append: self.config.flags.append && !is_redo_pass,
            append_verify: self.config.flags.append_verify && !is_redo_pass,
        };

        // upstream: token.c uses a single compression context across all files.
        // For zstd the DCtx must persist across file boundaries (continuous
        // stream), so every pass - each INC_RECURSE segment and the redo -
        // reuses the session's reader.
        let mut token_reader = self.take_session_token_reader(&request_config)?;

        // Stage 0: the in-flight window OWNS its FileEntry (cloned at push,
        // bounded to the pipeline window = O(window)), so the loop no longer
        // holds a borrow into `self.file_list`.
        let mut pipeline = InFlightRequests::new(pipeline_config);
        let mut files_transferred = 0usize;
        // upstream: receiver.c:847 stats.total_transferred_size += F_LENGTH(file),
        // summed at the same point as files_transferred.
        let mut transferred_file_size = 0u64;
        let mut bytes_received = 0u64;
        let mut total_literal_bytes = 0u64;
        let mut total_matched_bytes = 0u64;

        let mut checksum_verifier = ChecksumVerifier::new(
            self.negotiated_algorithms.as_ref(),
            self.protocol,
            self.checksum_seed,
            self.compat_flags.as_ref(),
        );
        let backup = if self.config.flags.backup {
            Some(BackupConfig {
                dir_cache: std::sync::Arc::clone(&self.backup_dir_cache),
                dest_dir: setup.dest_dir.clone(),
                backup_dir: self.config.backup_dir.clone(),
                suffix: self.config.effective_backup_suffix().into(),
            })
        } else {
            None
        };
        // upstream: generator.c:2806-2825 - with `--inplace --backup` the DELTA
        // path's pre-image backup is made by the generator at basis-selection
        // time and selected as the basis (FNAMECMP_BACKUP), so thread the same
        // backup config into the basis search. The redo pass is excluded,
        // mirroring generator.c:3149 `make_backups = -make_backups` ("avoid
        // dup backup w/inplace") - the phase-1 backup must not be overwritten
        // with the now-partial destination.
        let inplace_backup_config = if self.config.write.inplace && !is_redo_pass {
            backup.clone()
        } else {
            None
        };
        // upstream: cleanup.c - compute partial mode from --partial / --partial-dir flags.
        //
        // `--delay-updates` with no explicit `--partial-dir` stages through the
        // implicit `.~tmp~` beside each destination file:
        // upstream options.c:3052-3053 `if (delay_updates && !partial_dir)
        // partial_dir = tmp_partialdir;` (`static char tmp_partialdir[] = ".~tmp~"`).
        //
        // The substitution belongs here, on the receiver, rather than on the
        // option value itself: upstream keeps the implicit directory off the wire
        // by comparing the pointer against `tmp_partialdir` before forwarding
        // `--partial-dir` (options.c:3622-3625), sending only `--delay-updates`
        // so the peer re-derives `.~tmp~` for itself. oc builds its argv from
        // `ClientConfig`, which this never touches, so the same split holds
        // without threading provenance through the option value.
        let partial_mode = match (&self.config.partial_dir, self.config.write.delay_updates) {
            (Some(dir), _) => PartialMode::PartialDir(dir.clone()),
            (None, true) => PartialMode::PartialDir(PathBuf::from(DELAY_UPDATES_PARTIAL_DIR)),
            (None, false) if self.config.flags.partial => PartialMode::Partial,
            (None, false) => PartialMode::None,
        };
        let disk_config = DiskCommitConfig {
            do_fsync: self.config.write.fsync,
            // upstream: receiver.c:recv_files negates sparse_files on an
            // append-triggered redo (see use_sparse computation above).
            use_sparse,
            preallocate: self.config.flags.preallocate,
            dest_dir: Some(setup.dest_dir.clone()),
            #[cfg(unix)]
            sandbox: setup.sandbox.clone(),
            temp_dir: self.config.temp_dir.as_ref().map(PathBuf::from),
            metadata_opts: Some(setup.metadata_opts.clone()),
            // upstream: receiver.c:1023-1026 - the receiver negates make_backups
            // for the redo pass only under `--partial` without a partial-dir
            // ("prevents double backup"): the failed first pass already backed
            // up the original when it kept the partial over the destination.
            // Any other redo commit backs up the destination like a first-pass
            // one. The generator's own negation (generator.c:3149) is the
            // `inplace_backup_config` gate above.
            //
            // In place, the disk thread makes the backup for the generator, whose
            // negation holds for every redo: the backup of the first pass has the
            // old contents, and the file no longer does.
            backup: if is_redo_pass
                && (self.config.write.inplace || partial_mode == PartialMode::Partial)
            {
                None
            } else {
                backup
            },
            acl_cache: setup.acl_cache.clone(),
            acl_id_map: setup.acl_id_map.clone(),
            xattr_filter: self.xattr_name_filter_arc(),
            am_root: self.config.am_root(),
            io_uring_policy: self.config.write.io_uring_policy,
            io_uring_depth: self.config.write.io_uring_depth,
            partial_mode,
            delay_updates: self.config.write.delay_updates,
            append_verify: self.config.flags.append_verify && !is_redo_pass,
            daemon_module: self.config.connection.daemon_module.clone(),
            served_root: self.config.connection.served_root.clone(),
            ..DiskCommitConfig::default()
        };
        // upstream: receiver.c:1227,1238 - `stdout_format_has_i` and `read_batch`
        // are globals in `recv_files()`; here they travel with the mediator that
        // owns the verification result.
        let mut pipelined_receiver =
            PipelinedReceiver::new(disk_config)?.with_verify_report(VerifyReport {
                out_format_forwards_i: self.config.flags.info_flags.out_format_forwards_i,
                read_batch: self.local_replay,
            });
        if is_redo_pass {
            let _ = pipelined_receiver.take_redo_indices();
        }

        let result = (|| -> io::Result<PipelineResult> {
            // Track how many requests the sender has received (flushed) but
            // not yet responded to. We only flush the write buffer when this
            // drops to zero - otherwise the sender already has queued requests.
            //
            // upstream: io.c perform_io() uses select() for bidirectional I/O,
            // naturally batching writes until the output buffer is full.
            // Snapshot the operator inputs the wire-basis resolver reads. They
            // are per-session, not per-file, and the response loop borrows
            // `self` mutably, so the borrow cannot be held across it.
            let wire_basis_dirs = self.config.reference_directories.clone();
            let wire_basis_fuzzy_level = self.config.flags.fuzzy_level;
            // The `--inplace --backup` delta-basis backup spec borrows `setup`
            // (not `self`), so it can live across the response half of the
            // loop. `Copy`, so the rayon signature closure captures it whole.
            let inplace_backup = inplace_backup_config.as_ref().map(|backup_config| {
                crate::receiver::InplaceBackupSpec::new(
                    backup_config,
                    crate::disk_commit::BackupEnv {
                        #[cfg(unix)]
                        sandbox: setup.sandbox.as_deref(),
                        #[cfg(unix)]
                        dest_dir: Some(setup.dest_dir.as_path()),
                        metadata_opts: Some(&setup.metadata_opts),
                        fsync: self.config.write.fsync,
                    },
                )
            });
            let mut flushed_pending: usize = 0;
            let mut phase_ended = false;
            // Requests whose signature is ready, held back while the bytes in
            // flight leave them no room.
            let mut ready = VecDeque::new();

            loop {
                // upstream: io.c:807 - perform_io() acts on got_kill_signal at
                // its loop boundary, never mid-frame. Same here: a shutdown
                // request between two file responses aborts the loop, and the
                // `pipelined_receiver.shutdown()` below hands the disk thread
                // its Shutdown message so the in-flight temp file is finalised
                // per --partial / --partial-dir.
                crate::shared::check_shutdown()?;
                if let Some(ref dl) = deadline
                    && dl.is_reached()
                {
                    break;
                }

                // Collect a batch of files, compute signatures (potentially in
                // parallel for incremental sync), then send requests sequentially.
                {
                    use rayon::prelude::*;

                    // Stage 0: resolve each queued flist index to an owned
                    // FileEntry clone as it enters the window (bounded by
                    // available_slots <= window size), releasing the borrow on
                    // `self.file_list` before the rest of the loop body.
                    self.fill_candidates(
                        &mut feed,
                        &mut candidates,
                        pipeline.available_slots().saturating_sub(ready.len()),
                        writer,
                        setup,
                        metadata_errors,
                    )?;
                    let batch: Vec<(usize, FileEntry, PathBuf, u32)> = candidates
                        .take(pipeline.available_slots().saturating_sub(ready.len()))
                        .map(|(idx, path, iflags)| (idx, self.itemize_row_entry(idx), path, iflags))
                        .collect();

                    // The phase-2 redo takes this same path: upstream re-enters
                    // the ordinary `recv_generator()` for a redo index
                    // (generator.c:3163), so the redo re-stats the destination,
                    // re-runs the basis selection, and re-sends a block
                    // signature via `generate_and_send_sums()` (generator.c:2906)
                    // - only with `csum_length = SUM_LENGTH` and `append_mode`
                    // negated (generator.c:3140,3148), both already applied by
                    // the caller and by `request_config` above. The retained
                    // in-place partial IS the redo's basis.
                    if !(batch.is_empty() && ready.is_empty()) {
                        // Extract basis config fields for the closure to avoid
                        // capturing &self across rayon worker boundaries.
                        let fuzzy_level = self.config.flags.fuzzy_level;
                        let ref_dirs = &self.config.reference_directories;
                        let partial_dir = self.config.partial_dir.as_deref();
                        let protocol = self.protocol;
                        let compat_flags = self.compat_flags;
                        let whole_file = self.config.flags.whole_file;
                        let block_size = self.config.block_size;
                        let dest_dir = &setup.dest_dir;
                        #[cfg(unix)]
                        let sandbox = setup.sandbox.as_deref();
                        let checksum_length = setup.checksum_length;
                        let checksum_algorithm = setup.checksum_algorithm;
                        let sig_threshold = self
                            .parallel_thresholds
                            .for_op(crate::parallel_io::ParallelOp::Signature);

                        // The generator's `generating and sending sums for %d`
                        // trace names the same wire NDX the request carries.
                        // Resolve it here, before the parallel map: the closures
                        // below deliberately capture only locals so they never
                        // borrow `self` across rayon workers.
                        let batch_ndxs: Vec<i32> = batch
                            .iter()
                            .map(|&(file_idx, ..)| self.flat_to_wire_ndx(file_idx))
                            .collect();

                        // Ordering: wire protocol requires file requests in file-list index order.
                        // Preserved by par_iter().map().collect() + sequential zip/send loop below.
                        // Violation sends signatures for wrong files, corrupting delta transfer.
                        let sig_results: Vec<_> = if batch.len() >= sig_threshold {
                            let session = logging::Session::capture();
                            batch
                                .par_iter()
                                .zip(batch_ndxs.par_iter())
                                .map(|((_, file_entry, file_path, base_iflags), &ndx)| {
                                    let _log = session.enter();
                                    // A metadata-only record transfers no data,
                                    // so no basis search is needed.
                                    if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0
                                    {
                                        return crate::receiver::basis::BasisFileResult::EMPTY;
                                    }
                                    let basis_config = BasisFileConfig {
                                        #[cfg(unix)]
                                        sandbox,
                                        ndx,
                                        file_path,
                                        dest_dir,
                                        relative_path: file_entry.path(),
                                        target_size: file_entry.size(),
                                        target_mtime: file_entry.mtime(),
                                        fuzzy_level,
                                        reference_directories: ref_dirs,
                                        partial_dir,
                                        protocol,
                                        checksum_length,
                                        checksum_algorithm,
                                        whole_file,
                                        compat_flags,
                                        block_size,
                                        inplace_backup,
                                    };
                                    find_basis_file_with_config(&basis_config)
                                })
                                .collect()
                        } else {
                            batch
                                .iter()
                                .zip(batch_ndxs.iter())
                                .map(|((_, file_entry, file_path, base_iflags), &ndx)| {
                                    if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0
                                    {
                                        return crate::receiver::basis::BasisFileResult::EMPTY;
                                    }
                                    let basis_config = BasisFileConfig {
                                        #[cfg(unix)]
                                        sandbox,
                                        ndx,
                                        file_path,
                                        dest_dir,
                                        relative_path: file_entry.path(),
                                        target_size: file_entry.size(),
                                        target_mtime: file_entry.mtime(),
                                        fuzzy_level,
                                        reference_directories: ref_dirs,
                                        partial_dir,
                                        protocol,
                                        checksum_length,
                                        checksum_algorithm,
                                        whole_file,
                                        compat_flags,
                                        block_size,
                                        inplace_backup,
                                    };
                                    find_basis_file_with_config(&basis_config)
                                })
                                .collect()
                        };

                        // Send requests sequentially (wire order matters), as
                        // far as the sender can take them while it is blocked
                        // on an answer (PipelineState::accepts).
                        ready.extend(batch.into_iter().zip(sig_results));
                        while let Some(((_, file_entry, _, _), basis)) = ready.front() {
                            let bytes = request_bytes(
                                basis.signature.as_ref(),
                                basis.xname.as_deref(),
                                request_config.append,
                                self.received_xattr_list(file_entry),
                            );
                            if !pipeline.accepts(bytes) {
                                break;
                            }
                            let Some((file, mut basis_result)) = ready.pop_front() else {
                                break;
                            };
                            let (file_idx, file_entry, file_path, base_iflags) = file;
                            // upstream: generator.c:3355-3364 - the keepalive
                            // checks of the entries since the last record, which
                            // wrote nothing (receiver::loopchk).
                            if !is_redo_pass {
                                self.keepalive_checks_before(file_idx, writer)?;
                            }
                            if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
                                self.send_no_transfer_itemize(
                                    writer,
                                    &mut *ndx_write_codec,
                                    &mut pipeline,
                                    &setup.dest_dir,
                                    file_idx,
                                    file_entry,
                                    file_path,
                                    base_iflags,
                                    bytes,
                                )?;
                                if !is_redo_pass {
                                    self.keepalive_checks_before(file_idx + 1, writer)?;
                                }
                                continue;
                            }
                            // upstream: generator.c:2789-2791 - `rsyserr(FERROR,
                            // errno, "failed to open %s, continuing",
                            // full_fname(fnamecmp))`. `FERROR` leaves
                            // `got_xfer_error` clear (log.c:606-607), so the
                            // exit code is unchanged. Emitted here, on the
                            // session thread and in request order, ahead of the
                            // whole-file request for the same entry.
                            if let Some(error) = basis_result.open_failure.take() {
                                // upstream: syscall.c:3394-3405 - a confinement
                                // refusal prints as ELOOP.
                                let shown = fast_io::refusal_errno::reported_refusal(&error);
                                // `fnamecmp` is the partial file when that was
                                // the choice, else the destination.
                                let unopened =
                                    basis_result.basis_path.as_deref().unwrap_or(&file_path);
                                let _ = self.emit_error_line(
                                    writer,
                                    &format!(
                                        "rsync: [{}] failed to open {}, continuing: {}\n",
                                        crate::role_trailer::GENERATOR,
                                        self.full_fname_in_dest(dest_dir, unopened),
                                        logging::upstream_errno_text(
                                            shown.as_ref().unwrap_or(&error)
                                        ),
                                    ),
                                );
                            }
                            // upstream: generator.c:652,687 - before requesting
                            // the file the generator diffs the sender's xattrs
                            // against the basis (fnamecmp) and requests every
                            // abbreviated value it cannot resolve locally. Use
                            // the same basis the delta selected so --fuzzy /
                            // --link-dest / --compare-dest / --partial-dir bases
                            // drive the resolution in upstream's priority order.
                            // upstream: generator.c:2930-2932 - INFO_GTE(BACKUP, 1)
                            // "backed up X to Y" for the `--inplace --backup`
                            // delta-path pre-image copy made during basis
                            // selection. Emitted here, on the session thread,
                            // because a rayon signature worker's thread-local
                            // verbosity is never seeded (same reason as
                            // `queue_backup_notice` for the disk thread).
                            if let Some(notice) = basis_result.backup_notice.take() {
                                info_log!(
                                    Backup,
                                    1,
                                    "backed up {} to {}",
                                    notice.original.display(),
                                    notice.backup.display()
                                );
                            }
                            let xattr_request = self.build_xattr_request(
                                &file_entry,
                                basis_result.basis_path.as_deref(),
                            );
                            let pending = send_file_request_xattr(
                                writer,
                                &mut *ndx_write_codec,
                                self.flat_to_wire_ndx(file_idx),
                                file_path.clone(),
                                basis_result.signature,
                                basis_result.basis_path,
                                basis_result.fnamecmp_type,
                                basis_result.xname.as_deref(),
                                file_entry.size(),
                                base_iflags,
                                &request_config,
                                xattr_request.as_ref(),
                            )?
                            .with_request_bytes(bytes);

                            pipeline.push(pending, (file_idx, file_path, file_entry, base_iflags));
                            // upstream: generator.c:3359 - the entry's own check,
                            // now that its request is buffered.
                            if !is_redo_pass {
                                self.keepalive_checks_before(file_idx + 1, writer)?;
                            }
                        }
                    }
                }

                if end_phase_after_requests && !phase_ended && ready.is_empty() {
                    // An empty queue may still have a chunk left to decide.
                    if candidates.len() == 0 {
                        self.fill_candidates(
                            &mut feed,
                            &mut candidates,
                            1,
                            writer,
                            setup,
                            metadata_errors,
                        )?;
                    }
                    if candidates.is_finished() {
                        // upstream: generate_files() checks every entry before its NDX_DONE
                        // (generator.c:3355-3370): those after the last record are checked here.
                        self.keepalive_checks_before(self.file_list.len(), writer)?;
                        self.write_phase_end(writer)?;
                        phase_ended = true;
                    }
                }

                if pipeline.is_empty() {
                    break;
                }

                // Flush only when the sender has no queued requests left.
                if flushed_pending == 0 {
                    writer.flush()?;
                    flushed_pending = pipeline.outstanding();
                }

                // Process one answer to a previously flushed request. Read
                // marker-aware: an INC_RECURSE sub-list segment can arrive just
                // before any reply, and this receiver, as the sink, takes it in.
                // upstream: rsync.c:328-451 read_ndx_and_attrs().
                let reply = read_reply(
                    &mut *reader,
                    &mut *ndx_read_codec,
                    self,
                    request_config.preserve_xattrs,
                    request_config.want_xattr_optim,
                )?;
                let (wire_ndx, sender_attrs) = match reply {
                    Reply::Item(ndx, attrs) => (ndx, attrs),
                    Reply::Declined(ndx) => {
                        pipeline.retire_declined(ndx)?;
                        flushed_pending = flushed_pending.saturating_sub(1);
                        continue;
                    }
                    // upstream: receiver.c:917-950 - the sender ended the phase
                    // with requests unanswered. Upstream's receiver tracks no
                    // outstanding requests and takes the NDX_DONE as the phase
                    // advance, so the pass ends here and the rest of the window
                    // is abandoned; nothing reached the disk thread for it.
                    Reply::PhaseEnd => {
                        self.note_early_sender_ndx_done();
                        break;
                    }
                };
                let (pending, (file_idx, file_path, file_entry, base_iflags)) =
                    pipeline.take_answered(wire_ndx)?;
                flushed_pending = flushed_pending.saturating_sub(1);

                // upstream: sender.c:306-308 - a non-transfer item is logged by
                // the sender and echoed back via write_ndx_and_attrs(); nothing
                // follows its attributes.
                if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
                    self.trace_recv_files(wire_ndx);
                    self.apply_non_transfer_echo(
                        writer,
                        &setup.dest_dir,
                        &setup.metadata_opts,
                        &file_entry,
                        &sender_attrs,
                        metadata_errors,
                    );
                    continue;
                }

                // upstream: receiver.c:769-770 DEBUG_GTE(RECV, 1)
                debug_log!(Recv, 1, "recv_files({})", file_entry.path().display());

                let response_ctx = ResponseContext {
                    config: &request_config,
                    #[cfg(unix)]
                    sandbox: setup.sandbox.as_ref(),
                    #[cfg(unix)]
                    dest_dir: Some(setup.dest_dir.as_path()),
                    wire_basis: crate::transfer_ops::wire_basis::WireBasis {
                        entry_relative_path: file_entry.path(),
                        basis_dirs: &wire_basis_dirs,
                        fuzzy_level: wire_basis_fuzzy_level,
                    },
                };

                let xattr_list = self.resolve_xattr_list(&file_entry);
                let is_device_target =
                    self.config.write.write_devices && destination_is_device(&file_path);
                let log_name = self.client_name_line(file_idx, &file_entry, is_redo_pass);
                let result = process_file_response_streaming(
                    reader,
                    pending,
                    sender_attrs,
                    &response_ctx,
                    self,
                    &mut checksum_verifier,
                    pipelined_receiver.file_sender(),
                    pipelined_receiver.buf_return_rx(),
                    file_idx,
                    &file_entry,
                    is_device_target,
                    xattr_list,
                    log_name,
                    &mut token_reader,
                )?;

                // upstream: receiver.c:722 - the sum read here stays in
                // `sender_file_sum` for the log_item() that follows.
                if self.daemon_log_active {
                    self.sender_file_sum.set(crate::progress::file_sum_buf(
                        &result.expected_checksum[..result.checksum_len],
                    ));
                    self.daemon_log_data_read.set(result.data_read);
                }
                self.note_event_row_data_read(file_idx, result.data_read);
                pipelined_receiver.note_commit_sent(
                    result.expected_checksum,
                    result.checksum_len,
                    file_path,
                    // upstream: receiver.c:1242 - the verification-failure line
                    // names `f_name(file, ..)`, not the joined destination path.
                    file_entry.path().clone(),
                    file_idx,
                    result.is_inplace,
                );
                self.note_generator_notice(&file_entry);

                // Non-blocking: collect any ready disk results.
                let (_disk_bytes, disk_meta_errors) =
                    self.drain_or_report(writer, &mut pipelined_receiver, |pr| {
                        pr.drain_ready_results()
                    })?;
                metadata_errors.extend(disk_meta_errors);

                // upstream: receiver.c:1185-1224 - a committed file (recv_ok == 1)
                // gets an immediate MSG_SUCCESS so the sender can unlink its
                // --remove-source-files source. Emit for every file the drain
                // just confirmed committed.
                self.emit_drain_events(writer, &mut pipelined_receiver)?;

                // upstream: io.c:887 stats.total_read only counts bytes read
                // off the wire. Matched-from-basis bytes never traverse the
                // read fd, so exclude them from bytes_received.
                bytes_received += result.literal_bytes;
                total_literal_bytes += result.literal_bytes;
                total_matched_bytes += result.matched_bytes;
                files_transferred += 1;
                transferred_file_size += file_entry.size();

                {
                    // upstream: generator.c:2363-2375 - the transfer itemize is
                    // emitted right after the file request. With
                    // log_before_transfer == 0 (`am_server`) the row is logged
                    // after the transfer, so a server-mode receiver emits it
                    // here. Client-mode receivers (log_before_transfer == 1)
                    // already emitted it in the linear candidate pass to keep
                    // the stdout interleaving with skip/unchanged rows.
                    if !self.config.connection.client_mode {
                        use crate::generator::ItemFlags;
                        let iflags = ItemFlags::from_raw(base_iflags);
                        // Routed through the deferral seam for consistency with
                        // the other emit sites. A server-mode receiver never
                        // produces a client-visible row (record_itemize gates on
                        // client_mode), so this stays the no-op it already was,
                        // whether or not deferral is active.
                        let _ = self.emit_or_record_itemize(writer, file_idx, &iflags, &file_entry);
                    }
                }

                if let Some(cb) = progress.as_mut() {
                    let event = crate::TransferProgressEvent {
                        path: file_entry.path(),
                        file_bytes: result.total_bytes,
                        total_file_bytes: Some(file_entry.size()),
                        files_done: files_done_offset + files_transferred,
                        // upstream: progress.c:87-90 - `to-chk` counts down by
                        // file-list position (set_current_file_index(), the
                        // flat index here) over every entry received so far.
                        total_files: self.file_list.len(),
                        files_remaining: self.file_list.len().saturating_sub(file_idx + 1),
                        // The batch drivers pass `flist_complete = true` (the
                        // whole list is materialized before transfer). The
                        // streaming INC_RECURSE driver passes `flist_eof`, which
                        // is false until the last sub-list arrives - upstream
                        // renders `ir-chk` while the list is still growing and
                        // `to-chk` once complete. upstream: progress.c:87-90
                        // rprint_progress.
                        flist_eof: flist_complete,
                    };
                    cb.on_file_transferred(&event);
                }
            }

            // Drain all remaining disk results
            let (_disk_bytes, disk_meta_errors) = self.drain_or_report(
                writer,
                &mut pipelined_receiver,
                crate::pipeline::receiver::PipelinedReceiver::drain_all_results,
            )?;
            metadata_errors.extend(disk_meta_errors);

            // upstream: receiver.c:1185-1224 - flush MSG_SUCCESS for the final
            // batch of files the blocking drain just confirmed committed, so the
            // sender unlinks their --remove-source-files sources.
            self.emit_drain_events(writer, &mut pipelined_receiver)?;

            // A file staged by --delay-updates has passed verification; the
            // sweep withdraws it again if its rename fails.
            let delayed = pipelined_receiver.take_delayed_updates();
            for update in &delayed {
                self.note_hardlink_verified(update.file_index);
            }

            // upstream: generator.c:2645 finish_hard_link() itemizes every
            // follower once the leader completes, before the phase-1 NDX_DONE.
            // Emit through the request-phase NDX diff-state (never the redo
            // pass, which carries no new followers) so a pushing client's
            // sender renders each `hf...` / `=> leader` row.
            if !is_redo_pass && !self.itemize_followers_per_segment {
                let leaders = self.hardlink_leaders();
                let end = self.file_list.len();
                let mut next = 0;
                while next < end {
                    #[cfg(unix)]
                    let resume = self.emit_hardlink_follower_itemize(
                        writer,
                        ndx_write_codec.inner_mut(),
                        &leaders,
                        next..end,
                        &setup.dest_dir,
                        setup.sandbox.as_deref(),
                    )?;
                    #[cfg(not(unix))]
                    let resume = self.emit_hardlink_follower_itemize(
                        writer,
                        ndx_write_codec.inner_mut(),
                        &leaders,
                        next..end,
                        &setup.dest_dir,
                    )?;
                    next = resume;
                    // The last batch's echoes are read at the phase boundary.
                    if next < end {
                        self.read_follower_echoes(&mut *reader, ndx_read_codec)?;
                    }
                }
            }

            let redo_indices = pipelined_receiver.take_redo_indices();
            self.record_touched_blocks(pipelined_receiver.touched_blocks_4k());

            Ok((
                files_transferred,
                transferred_file_size,
                bytes_received,
                total_literal_bytes,
                total_matched_bytes,
                redo_indices,
                delayed,
            ))
        })();

        // A failed pass still owes the outcome of every file the disk thread
        // was given: its per-file lines, and its fatal error if that came
        // first in upstream's sequential order.
        let result = result.map_err(|error| {
            let (error, disk_meta_errors) = pipelined_receiver.settle_after_failure(error);
            metadata_errors.extend(disk_meta_errors);
            let _ = self.emit_drain_events(writer, &mut pipelined_receiver);
            error
        });

        // Graceful shutdown regardless of success or failure.
        let _ = pipelined_receiver.shutdown();
        self.session_token_reader = Some(token_reader);

        result
    }

    /// Takes the session's token decoder, building it on first use. The caller
    /// hands it back through `session_token_reader` when its pass ends.
    fn take_session_token_reader(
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
    fn send_no_transfer_itemize<W: Write + ?Sized>(
        &self,
        writer: &mut W,
        ndx_write_codec: &mut impl protocol::codec::NdxCodec,
        pipeline: &mut InFlightRequests,
        dest_dir: &Path,
        file_idx: usize,
        file_entry: FileEntry,
        file_path: PathBuf,
        base_iflags: u32,
        request_bytes: usize,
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
            crate::pipeline::PendingTransfer::new_full_transfer(wire_ndx, file_path.clone(), 0)
                .with_request_bytes(request_bytes),
            (file_idx, file_path, file_entry, base_iflags),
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
    /// The dry-run rows do not wait for their echoes, as far as [`EchoPacing`]
    /// allows. With INC_RECURSE the echoes are read before this returns, since
    /// the sub-list's own `NDX_DONE` exchange follows; without it they are left
    /// to [`Self::exchange_phase_done`], which reads them behind the `NDX_DONE`
    /// that ends the rows.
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
    pub(in crate::receiver) fn run_plan_loop<
        R: Read,
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        plan: &[super::candidates::DryRunItem],
        ndx_write_codec: &mut MonotonicNdxWriter,
        ndx_read_codec: &mut NdxCodecEnum,
        mut batch: Option<&mut OnlyWriteBatchRequests<'_>>,
    ) -> io::Result<(usize, u64)> {
        if plan.is_empty() {
            writer.flush()?;
            return Ok((0, 0));
        }

        let mut transfer_items = 0usize;
        let mut transferred_size = 0u64;
        let write_iflags = self.protocol.supports_iflags();
        // upstream: generator.c:682, receiver.c:987 - without do_xfers no xattr
        // request is written and the echo carries no values.
        let preserve_xattrs = self.requests_xattr_values();
        let mut pacing = EchoPacing::default();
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
                    ndx_write_codec.write_ndx(&mut row, self.itemize_wire_ndx(file_idx))?;

                    // upstream: generator.c:2375-2387 then itemize() at 581-600 - the
                    // iflags shortint carries the full itemize bits computed against the
                    // pre-transfer destination (ITEM_IS_NEW for an absent one, the
                    // attribute diff for an existing one). Sending a bare ITEM_TRANSFER
                    // here made every pushed file render as `<f.........` instead of
                    // `<f+++++++++` and left the peer's created-file tally at zero.
                    if write_iflags {
                        row.extend_from_slice(&((item_iflags & 0xFFFF) as u16).to_le_bytes());
                    }
                    if pacing.is_full(row.len()) {
                        writer.flush()?;
                        while pacing.must_drain(row.len()) {
                            self.read_row_echo(reader, ndx_read_codec)?;
                            pacing.answered();
                        }
                    }
                    writer.write_all(&row)?;
                    pacing.sent_row(row.len());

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
                info_log!(
                    Name,
                    1,
                    "{}",
                    self.listed_path(&self.file_list[file_idx]).display()
                );
            }
        }

        writer.flush()?;
        if self
            .compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE))
        {
            for _ in 0..pacing.rows() {
                self.read_row_echo(reader, ndx_read_codec)?;
            }
        } else {
            self.dry_run_echoes += pacing.rows();
        }
        Ok((transfer_items, transferred_size))
    }

    /// Reads the echo of one row that asked for no data.
    ///
    /// upstream: sender.c:637-639 - the sender echoes a record that is not a
    /// transfer with write_ndx_and_attrs() and never opens a file for it, and a
    /// dry-run sender has do_xfers clear and echoes a transfer the same way
    /// (sender.c:698-702), so no decline can answer such a row.
    fn read_row_echo<R: Read>(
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
    pub(in crate::receiver) fn run_only_write_batch_loop<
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
    ) -> io::Result<()> {
        if plan.is_empty() {
            writer.flush()?;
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
        )?;

        if requests.token_reader.is_some() {
            self.session_token_reader = requests.token_reader;
        }
        writer.flush()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::PendingTransfer;

    /// A window holding one request per index, oldest first.
    fn window(indices: &[i32]) -> InFlightRequests {
        let mut requests = InFlightRequests::new(PipelineConfig::default());
        for &ndx in indices {
            let path = PathBuf::from(format!("f{ndx}"));
            requests.push(
                PendingTransfer::new_full_transfer(ndx, path.clone(), 0),
                (
                    ndx as usize,
                    path.clone(),
                    FileEntry::new_file(path, 0, 0o100644),
                    0,
                ),
            );
        }
        requests
    }

    /// The wire index and the file index of the request a reply was matched to.
    /// They are equal in [`window`], so a pair that differs means the two
    /// queues have slipped against each other.
    fn answered(requests: &mut InFlightRequests, ndx: i32) -> (i32, usize) {
        let (pending, file) = requests.take_answered(ndx).expect("the reply is expected");
        (pending.ndx(), file.0)
    }

    /// WHY: a reply carries data for one file. Written to any other file it is
    /// corruption, so a reply for a request that is not the oldest is refused.
    #[test]
    fn a_reply_that_is_not_for_the_oldest_request_is_refused() {
        let mut requests = window(&[0, 1]);
        let Err(err) = requests.take_answered(1) else {
            panic!("an out-of-order reply must be refused");
        };
        assert_eq!(
            err.to_string(),
            "sender echoed NDX 1 but expected 0 - protocol violation"
        );
        assert_eq!(answered(&mut requests, 0), (0, 0));
    }

    /// WHY: the sender declines a file ahead of the replies it still owes, so
    /// the entry can sit anywhere in the window. The replies around it must keep
    /// their own files.
    #[test]
    fn a_declined_file_leaves_the_others_paired_with_their_replies() {
        let mut requests = window(&[0, 1, 2, 3]);
        requests.retire_declined(2).expect("a later request");
        requests.retire_declined(0).expect("the oldest request");
        assert_eq!(answered(&mut requests, 1), (1, 1));
        assert_eq!(answered(&mut requests, 3), (3, 3));
        assert!(requests.is_empty());
    }

    /// WHY: a decline for a file that was not asked for means the two ends no
    /// longer agree on the requests; carrying on could pair replies wrongly.
    #[test]
    fn a_decline_for_a_file_never_requested_is_refused() {
        let mut requests = window(&[4]);
        let err = requests.retire_declined(9).expect_err("never requested");
        assert_eq!(
            err.to_string(),
            "sender declined NDX 9 while the receiver awaited NDX 4 - \
             request stream desynchronised"
        );
    }

    // upstream: receiver.c:recv_files negates sparse_files on the redo pass only
    // when append_mode was set, because the redo rewrites the file from scratch
    // and the append+sparse interaction no longer applies. These cases pin that
    // negation so a regression re-enabling sparse on an append-triggered redo
    // (which would diverge from upstream's `sparse_files > 0` write gating)
    // fails the build rather than silently producing a wrong destination file.

    #[test]
    fn append_triggered_redo_disables_sparse() {
        // --append + --sparse, redo pass: upstream negates sparse_files.
        assert!(!sparse_enabled_for_pass(true, true, true));
    }

    #[test]
    fn normal_pass_keeps_sparse_per_config() {
        // Non-redo transfer with --sparse: sparse stays enabled regardless of
        // whether --append was requested.
        assert!(sparse_enabled_for_pass(true, false, false));
        assert!(sparse_enabled_for_pass(true, true, false));
    }

    #[test]
    fn redo_without_append_keeps_sparse_per_config() {
        // A redo that was not append mode does not negate sparse_files upstream,
        // so sparse follows the configured flag.
        assert!(sparse_enabled_for_pass(true, false, true));
    }

    #[test]
    fn sparse_disabled_stays_disabled() {
        // Without --sparse there is nothing to negate in any pass.
        assert!(!sparse_enabled_for_pass(false, true, true));
        assert!(!sparse_enabled_for_pass(false, false, false));
    }
}
