//! Pipelined transfer loop with decoupled network and disk I/O.
//!
//! Implements the core pipeline that fills a request window, computes
//! signatures (parallel when batch is large enough), sends requests
//! sequentially, and processes responses with a background disk commit
//! thread. Used by both `run_pipelined` and `run_pipelined_incremental`.
//!
//! # Upstream Reference
//!
//! - `receiver.c:736` - `recv_files()` main reception loop
//! - `generator.c:2157-2163` - phase 1 vs phase 2 checksum length selection
//! - `io.c:perform_io()` - upstream bidirectional I/O batching via `select()`

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use logging::{debug_log, info_log};
use protocol::codec::{MonotonicNdxWriter, NdxCodec, NdxCodecEnum};
use protocol::flist::FileEntry;

use crate::delta_apply::ChecksumVerifier;
use crate::pipeline::receiver::DelayedUpdate;
use crate::pipeline::{PipelineConfig, PipelineState};
use crate::receiver::basis::{BasisFileConfig, find_basis_file_with_config};
use crate::receiver::{PipelineSetup, ReceiverContext};

use super::candidate_feed::{CandidateFeed, CandidateQueue};
use crate::transfer_ops::{
    RequestConfig, ResponseContext, process_file_response_streaming, send_file_request,
    send_file_request_xattr,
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
/// - `receiver.c:1187` - `write_to_device = write_devices && IS_DEVICE(st.st_mode)`,
///   where `st` is the `do_fstat()` of the opened destination/basis descriptor
///   (`receiver.c:1160-1162`), never the file-list entry.
/// - `receiver.c:1092` - that descriptor is opened via `do_open_atfd()`, which
///   forces `O_NOFOLLOW` (`syscall.c:4016`), so a symlinked destination is not
///   followed into a device; `symlink_metadata` is the same decision.
/// - `rsync.h:1396` - `IS_DEVICE(mode)` is `S_ISCHR(mode) || S_ISBLK(mode)`. FIFOs
///   and sockets are `IS_SPECIAL` (`rsync.h:1395`) and are NOT device targets.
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
/// no such pairing: its receiver is NDX-ADDRESSED, reading the index off the
/// wire and then looking the file up by it (`rsync.c:322-431`), so the two can
/// never disagree. oc's pipelined driver is instead FIFO-POSITIONAL, which
/// makes two parallel queues a standing hazard - and a live one, because an
/// entry can be dropped out of band when the sender declines a file
/// (`MSG_NO_SEND`). A single missed drop does not fail loudly; it silently
/// pairs every later response with the wrong file.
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

    /// Re-inserts a popped front request together with its file state at the
    /// head of the window. Used when an out-of-order `MSG_NO_SEND` retired a
    /// later entry and the popped front is still awaited.
    fn restore_front(&mut self, pending: crate::pipeline::PendingTransfer, file: InFlightFile) {
        self.wire.restore_front(pending);
        self.files.push_front(file);
    }

    /// Retires the request whose wire NDX equals `ndx` from anywhere in the
    /// window, dropping both its wire and file state; returns `true` when one
    /// was found. The two parallel queues are pushed and popped in lockstep, so
    /// the position `wire` reports addresses the same entry in `files`.
    ///
    /// upstream: io.c:1232-1281 `got_flist_entry_status(FES_NO_SEND, ndx)`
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

    /// Retires the request a sender declined (`MSG_NO_SEND`) while the popped
    /// `front` was awaited, whichever read the decline interrupted.
    ///
    /// A decline for `awaited` drops the front, which is already popped. A
    /// decline for a later request retires that entry and puts the front back,
    /// because the front's own reply is still coming: an upstream sender emits
    /// `MSG_NO_SEND` the moment an open fails (sender.c:678,733,761), ahead of
    /// the replies it has yet to write.
    ///
    /// The sender has already set its I/O error, which is what makes the run
    /// exit 23, so dropping the file is correct and not fatal.
    ///
    /// # Errors
    ///
    /// A decline for an index that was never requested is a desync. upstream
    /// aborts with `RERR_PROTOCOL` when `ndx < flist->ndx_start`
    /// (io.c:1228-1229).
    ///
    /// upstream: io.c:1854-1863 -> `got_flist_entry_status(FES_NO_SEND, ndx)`
    /// retires the entry by index, not by any window front.
    fn retire_declined(
        &mut self,
        ndx: i32,
        awaited: i32,
        pending: crate::pipeline::PendingTransfer,
        front: InFlightFile,
    ) -> io::Result<()> {
        if ndx == awaited {
            return Ok(());
        }
        if self.retire_by_ndx(ndx) {
            self.restore_front(pending, front);
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "sender declined NDX {ndx} while the receiver awaited NDX {awaited} - \
                 request stream desynchronised"
            ),
        ))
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
}

/// Result type for the pipelined transfer closure:
/// `(files_transferred, transferred_file_size, bytes, literal, matched, redo_indices,
/// delayed_updates)`. `transferred_file_size` mirrors upstream `receiver.c:800`
/// `stats.total_transferred_size += F_LENGTH(file)`, summed at the same point as
/// `files_transferred`.
type PipelineResult = (usize, u64, u64, u64, u64, Vec<usize>, Vec<DelayedUpdate>);

/// Whether sparse writing is active for this pass.
///
/// Mirrors upstream's sparse negation on the redo pass: on entering the redo
/// after an append transfer, `recv_files` runs `if (append_mode) sparse_files =
/// -sparse_files;`, and every downstream write path gates on `sparse_files > 0`
/// (receiver.c:343,498; fileio.c:159,204). The redo rewrites the file from
/// scratch, so the append+sparse interaction no longer holds and sparse must be
/// disabled for the resend. A non-redo pass, or a redo that was not append mode,
/// keeps sparse as configured.
///
/// upstream: receiver.c:recv_files
fn sparse_enabled_for_pass(sparse: bool, append: bool, is_redo_pass: bool) -> bool {
    sparse && !(is_redo_pass && append)
}

impl ReceiverContext {
    /// Sends `MSG_SUCCESS(ndx)` for each confirmed flat index when
    /// `--remove-source-files` is active; otherwise discards them.
    ///
    /// upstream: receiver.c:1342-1343 and receiver.c:730-731 -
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
    /// - `log.c:251-346` - `rwrite()`: `am_server` sends the frame and returns,
    ///   otherwise `FERROR_XFER`/`FWARNING` go to stderr and `FINFO` to stdout
    /// - `receiver.c:1104-1107` - the `failed verification` warning/error text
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
    /// upstream: receiver.c:1345-1376 - each file's success or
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
                    self.send_source_removals(writer, vec![flat_idx])?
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
    /// - `rsync-3.5.2/cleanup.c:243-254` - `_exit_cleanup()` flushes queued
    ///   messages on the fatal path.
    /// - `rsync-3.5.2/rsync.c:897-900` - the backup failure that makes this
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
        // connection; the phase-2 redo pass (generator.c:2178-2216) re-requests a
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
        // upstream's generator does without INC_RECURSE (generator.c:2917-2919),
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

        let deadline = TransferDeadline::from_system_time(self.config.stop_at);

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
            partial_dir: self.config.has_partial_dir || self.config.write.delay_updates,
            io_uring_policy: self.config.write.io_uring_policy,
            io_uring_depth: self.config.write.io_uring_depth,
            preserve_xattrs: self.config.flags.xattrs,
            want_xattr_optim: self.protocol.as_u8() >= 31
                && self.compat_flags.is_some_and(|f| {
                    !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
                }),
            // upstream: receiver.c:777-789 - a phase-2 redo negates append_mode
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
        // upstream: receiver.c:800 stats.total_transferred_size += F_LENGTH(file),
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
                backup_dir: self.config.backup_dir.as_ref().map(PathBuf::from),
                suffix: self.config.effective_backup_suffix().into(),
            })
        } else {
            None
        };
        // upstream: generator.c:2371-2399 - with `--inplace --backup` the DELTA
        // path's pre-image backup is made by the generator at basis-selection
        // time and selected as the basis (FNAMECMP_BACKUP), so thread the same
        // backup config into the basis search. The redo pass is excluded,
        // mirroring generator.c:2659 `make_backups = -make_backups` ("avoid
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
        // upstream options.c:2627-2628 `if (delay_updates && !partial_dir)
        // partial_dir = tmp_partialdir;` (`static char tmp_partialdir[] = ".~tmp~"`).
        //
        // The substitution belongs here, on the receiver, rather than on the
        // option value itself: upstream keeps the implicit directory off the wire
        // by comparing the pointer against `tmp_partialdir` before forwarding
        // `--partial-dir` (options.c:3062-3065), sending only `--delay-updates`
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
            // upstream: generator.c:2703 `make_backups = -make_backups`
            // negates make_backups during the redo pass so the inplace
            // pre-image copy does not overwrite the good phase-1 backup
            // with the now-corrupted destination.
            backup: if is_redo_pass { None } else { backup },
            acl_cache: setup.acl_cache.clone(),
            acl_id_map: setup.acl_id_map.clone(),
            xattr_filter: self.xattr_name_filter_arc(),
            io_uring_policy: self.config.write.io_uring_policy,
            io_uring_depth: self.config.write.io_uring_depth,
            partial_mode,
            delay_updates: self.config.write.delay_updates,
            append_verify: self.config.flags.append_verify && !is_redo_pass,
            daemon_module: self.config.connection.daemon_module.clone(),
            daemon_module_root: self.config.connection.daemon_module_root.clone(),
            ..DiskCommitConfig::default()
        };
        // upstream: receiver.c:1088,1101 - `stdout_format_has_i` and `read_batch`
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

            if let Some(wire_cfg) = self
                .model_b_wire
                .clone()
                .filter(|_| writer.is_output_multiplexed())
            {
                // Prototype (I/O model B). upstream: main.c:1078 do_recv() -
                // the generator writes the socket and the receiver reads it,
                // so a full outbound path never stops the replies from being
                // consumed. The request window is the queue between the two.
                use crate::model_b::{OpWriter, WireOp, lock_for_generator};
                use crate::receiver::basis::BasisFileResult;
                use rayon::prelude::*;
                use std::sync::atomic::{AtomicBool, Ordering};
                use std::sync::{Condvar, Mutex, PoisonError};

                struct Shared {
                    window: InFlightRequests,
                    /// What the receiver thread has for the peer, in order.
                    ops: Vec<WireOp>,
                    generator_done: bool,
                    receiver_done: bool,
                    generator_waiting: bool,
                    receiver_waiting: bool,
                }

                // The descriptor changes hands with nothing buffered.
                writer.flush()?;

                let refill_at = (pipeline.wire.window_size() / 2).max(1);
                let preserve_xattrs = self.config.flags.xattrs;
                let fuzzy_level = self.config.flags.fuzzy_level;
                let partial_dir_owned = self.config.partial_dir.clone();
                let partial_dir = partial_dir_owned.as_deref();
                let protocol = self.protocol;
                let compat_flags = self.compat_flags;
                let whole_file = self.config.flags.whole_file;
                let block_size = self.config.block_size;
                let sig_threshold = self
                    .parallel_thresholds
                    .for_op(crate::parallel_io::ParallelOp::Signature);
                let dest_dir = &setup.dest_dir;
                #[cfg(unix)]
                let sandbox = setup.sandbox.as_deref();
                let checksum_length = setup.checksum_length;
                let checksum_algorithm = setup.checksum_algorithm;
                let ref_dirs = &wire_basis_dirs;
                let session = logging::Session::capture();

                let shared = Mutex::new(Shared {
                    window: pipeline,
                    ops: Vec::new(),
                    generator_done: false,
                    receiver_done: false,
                    generator_waiting: false,
                    receiver_waiting: false,
                });
                let changed = Condvar::new();
                let ctx = Mutex::new(&mut *self);
                let ctx_wanted = AtomicBool::new(false);
                let transfer_bit = crate::generator::ItemFlags::ITEM_TRANSFER;

                let generate = || -> io::Result<Vec<(PathBuf, String)>> {
                    let _log = session.enter();
                    let mut wire = wire_cfg.open()?;
                    let mut out = OpWriter::default();
                    let mut meta_errors = Vec::new();
                    let mut finished = false;
                    let outcome = (|| -> io::Result<()> {
                        loop {
                            crate::shared::check_shutdown()?;
                            if deadline.as_ref().is_some_and(|dl| dl.is_reached()) {
                                finished = true;
                            }
                            let (ops, slots, idle, stop) = {
                                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                                (
                                    std::mem::take(&mut s.ops),
                                    s.window.available_slots(),
                                    s.window.is_empty(),
                                    s.receiver_done,
                                )
                            };
                            crate::model_b::replay(ops, &mut wire)?;
                            if stop {
                                return Ok(());
                            }
                            if finished || (slots < refill_at && !idle) {
                                // Nothing to request now: the peer gets what
                                // is buffered before this thread sleeps.
                                wire.flush()?;
                                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                                if finished && !s.generator_done {
                                    s.generator_done = true;
                                    if s.receiver_waiting {
                                        changed.notify_all();
                                    }
                                }
                                while s.ops.is_empty()
                                    && !s.receiver_done
                                    && (finished
                                        || (s.window.available_slots() < refill_at
                                            && !s.window.is_empty()))
                                {
                                    s.generator_waiting = true;
                                    s = changed.wait(s).unwrap_or_else(PoisonError::into_inner);
                                    s.generator_waiting = false;
                                }
                                continue;
                            }

                            let batch: Vec<(usize, FileEntry, PathBuf, u32, i32)> = {
                                let guard = lock_for_generator(&ctx, &ctx_wanted, &mut wire)?;
                                let this: &ReceiverContext = &guard;
                                this.fill_candidates(
                                    &mut feed,
                                    &mut candidates,
                                    slots,
                                    &mut out,
                                    setup,
                                    &mut meta_errors,
                                )?;
                                candidates
                                    .take(slots)
                                    .map(|(idx, path, iflags)| {
                                        let ndx = if iflags & transfer_bit == 0 {
                                            this.itemize_wire_ndx(idx)
                                        } else {
                                            this.flat_to_wire_ndx(idx)
                                        };
                                        (idx, this.itemize_row_entry(idx), path, iflags, ndx)
                                    })
                                    .collect()
                            };
                            out.replay(&mut wire)?;

                            let find = |(_, file_entry, file_path, base_iflags, ndx): &(
                                usize,
                                FileEntry,
                                PathBuf,
                                u32,
                                i32,
                            )| {
                                if base_iflags & transfer_bit == 0 {
                                    return BasisFileResult::EMPTY;
                                }
                                find_basis_file_with_config(&BasisFileConfig {
                                    #[cfg(unix)]
                                    sandbox,
                                    ndx: *ndx,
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
                                })
                            };
                            let sig_results: Vec<_> = if batch.len() >= sig_threshold {
                                batch
                                    .par_iter()
                                    .map(|item| {
                                        let _log = session.enter();
                                        find(item)
                                    })
                                    .collect()
                            } else {
                                batch.iter().map(find).collect()
                            };

                            for ((file_idx, file_entry, file_path, base_iflags, ndx), mut basis) in
                                batch.into_iter().zip(sig_results)
                            {
                                let pending = if base_iflags & transfer_bit == 0 {
                                    // upstream: generator.c:584-587
                                    ndx_write_codec.write_ndx(&mut out, ndx)?;
                                    out.write_all(&((base_iflags & 0xFFFF) as u16).to_le_bytes())?;
                                    crate::pipeline::PendingTransfer::new_full_transfer(
                                        ndx,
                                        file_path.clone(),
                                        0,
                                    )
                                } else {
                                    if let Some(notice) = basis.backup_notice.take() {
                                        info_log!(
                                            Backup,
                                            1,
                                            "backed up {} to {}",
                                            notice.original.display(),
                                            notice.backup.display()
                                        );
                                    }
                                    let xattr_request = if preserve_xattrs {
                                        lock_for_generator(&ctx, &ctx_wanted, &mut wire)?
                                            .build_xattr_request(
                                                &file_entry,
                                                basis.basis_path.as_deref(),
                                            )
                                    } else {
                                        None
                                    };
                                    send_file_request_xattr(
                                        &mut out,
                                        &mut *ndx_write_codec,
                                        ndx,
                                        file_path.clone(),
                                        basis.signature,
                                        basis.basis_path,
                                        basis.fnamecmp_type,
                                        basis.xname.as_deref(),
                                        file_entry.size(),
                                        base_iflags,
                                        &request_config,
                                        xattr_request.as_ref(),
                                    )?
                                };
                                out.replay(&mut wire)?;
                                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                                s.window
                                    .push(pending, (file_idx, file_path, file_entry, base_iflags));
                                if s.receiver_waiting {
                                    changed.notify_all();
                                }
                            }

                            {
                                let guard = lock_for_generator(&ctx, &ctx_wanted, &mut wire)?;
                                let this: &ReceiverContext = &guard;
                                if candidates.len() == 0 {
                                    this.fill_candidates(
                                        &mut feed,
                                        &mut candidates,
                                        1,
                                        &mut out,
                                        setup,
                                        &mut meta_errors,
                                    )?;
                                }
                                if candidates.is_finished() {
                                    // upstream: generator.c:2917-2919
                                    if end_phase_after_requests && !phase_ended {
                                        this.write_phase_end(&mut out)?;
                                        phase_ended = true;
                                    }
                                    finished = true;
                                }
                            }
                            out.replay(&mut wire)?;
                            wire.flush()?;
                        }
                    })();
                    // Requests already queued are answered only once the peer
                    // has them, whatever stopped this thread.
                    let flushed = wire.flush();
                    {
                        let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        s.generator_done = true;
                        changed.notify_all();
                    }
                    outcome.and(flushed).map(|()| meta_errors)
                };

                let generated = std::thread::scope(|scope| -> io::Result<_> {
                    let generator = std::thread::Builder::new()
                        .name("generator".to_owned())
                        .spawn_scoped(scope, generate)?;
                    let mut to_peer = OpWriter::default();
                    let received = (|| -> io::Result<()> {
                        loop {
                            crate::shared::check_shutdown()?;
                            if let Some(ref dl) = deadline
                                && dl.is_reached()
                            {
                                break;
                            }
                            let next = {
                                let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                                if !to_peer.ops.is_empty() {
                                    s.ops.append(&mut to_peer.ops);
                                    if s.generator_waiting {
                                        changed.notify_all();
                                    }
                                }
                                loop {
                                    if let Some(next) = s.window.pop() {
                                        if s.generator_waiting
                                            && (s.window.available_slots() >= refill_at
                                                || s.window.is_empty())
                                        {
                                            changed.notify_all();
                                        }
                                        break Some(next);
                                    }
                                    if s.generator_done {
                                        break None;
                                    }
                                    s.receiver_waiting = true;
                                    s = changed.wait(s).unwrap_or_else(PoisonError::into_inner);
                                    s.receiver_waiting = false;
                                }
                            };
                            let Some((pending, (file_idx, file_path, file_entry, base_iflags))) =
                                next
                            else {
                                break;
                            };
                            // The generator thread asked for the context:
                            // let it in before taking it again.
                            while ctx_wanted.load(Ordering::Acquire) {
                                std::thread::yield_now();
                            }
                            let mut guard = ctx.lock().unwrap_or_else(PoisonError::into_inner);
                            let this: &mut ReceiverContext = &mut guard;

                            if base_iflags & transfer_bit == 0 {
                                let echo = crate::receiver::ndx_stream::read_ndx_and_attrs(
                                    &mut *reader,
                                    &mut *ndx_read_codec,
                                    this,
                                    request_config.preserve_xattrs,
                                    request_config.want_xattr_optim,
                                );
                                match echo {
                                    Ok(Some(_)) => {}
                                    Ok(None) => {
                                        this.note_early_sender_ndx_done();
                                        break;
                                    }
                                    Err(err) => {
                                        let Some(ndx) =
                                            crate::reader::FileDeclinedError::declined_ndx(&err)
                                        else {
                                            return Err(err);
                                        };
                                        let awaited = this.flat_to_wire_ndx(file_idx);
                                        let front = (file_idx, file_path, file_entry, base_iflags);
                                        shared
                                            .lock()
                                            .unwrap_or_else(PoisonError::into_inner)
                                            .window
                                            .retire_declined(ndx, awaited, pending, front)?;
                                    }
                                }
                                continue;
                            }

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

                            let xattr_list = this.resolve_xattr_list(&file_entry);
                            let is_device_target = this.config.write.write_devices
                                && destination_is_device(&file_path);
                            let log_name = this.client_name_line(file_idx, &file_entry, is_redo_pass);
                            let response = process_file_response_streaming(
                                reader,
                                &mut *ndx_read_codec,
                                pending,
                                &response_ctx,
                                this,
                                &mut checksum_verifier,
                                pipelined_receiver.file_sender(),
                                pipelined_receiver.buf_return_rx(),
                                file_idx,
                                &file_entry,
                                is_device_target,
                                xattr_list,
                                log_name,
                                &mut token_reader,
                            );
                            let result = match response? {
                                crate::transfer_ops::ResponseProgress::Received(result) => result,
                                crate::transfer_ops::ResponseProgress::PhaseEnd => {
                                    this.note_early_sender_ndx_done();
                                    break;
                                }
                                crate::transfer_ops::ResponseProgress::Declined { pending, ndx } => {
                                    let awaited = this.flat_to_wire_ndx(file_idx);
                                    let front = (file_idx, file_path, file_entry, base_iflags);
                                    shared
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .window
                                        .retire_declined(ndx, awaited, pending, front)?;
                                    continue;
                                }
                            };

                            if this.daemon_log_active {
                                this.sender_file_sum.set(crate::progress::file_sum_buf(
                                    &result.expected_checksum[..result.checksum_len],
                                ));
                                this.daemon_log_data_read.set(result.data_read);
                            }
                            pipelined_receiver.note_commit_sent(
                                result.expected_checksum,
                                result.checksum_len,
                                file_path,
                                file_entry.path().clone(),
                                file_idx,
                                result.is_inplace,
                            );
                            this.note_generator_notice(&file_entry);

                            let (_disk_bytes, disk_meta_errors) = this.drain_or_report(
                                &mut to_peer,
                                &mut pipelined_receiver,
                                |pr| pr.drain_ready_results(),
                            )?;
                            metadata_errors.extend(disk_meta_errors);
                            // upstream: receiver.c:1345-1347 send_msg_success()
                            // goes to the generator, which writes it.
                            this.emit_drain_events(&mut to_peer, &mut pipelined_receiver)?;

                            bytes_received += result.literal_bytes;
                            total_literal_bytes += result.literal_bytes;
                            total_matched_bytes += result.matched_bytes;
                            files_transferred += 1;
                            transferred_file_size += file_entry.size();

                            if !this.config.connection.client_mode {
                                use crate::generator::ItemFlags;
                                let iflags = ItemFlags::from_raw(base_iflags);
                                let _ = this.emit_or_record_itemize(
                                    &mut to_peer,
                                    file_idx,
                                    &iflags,
                                    &file_entry,
                                );
                            }

                            if let Some(cb) = progress.as_mut() {
                                let event = crate::TransferProgressEvent {
                                    path: file_entry.path(),
                                    file_bytes: result.total_bytes,
                                    total_file_bytes: Some(file_entry.size()),
                                    files_done: files_done_offset + files_transferred,
                                    total_files: this.file_list.len(),
                                    files_remaining: this
                                        .file_list
                                        .len()
                                        .saturating_sub(file_idx + 1),
                                    flist_eof: flist_complete,
                                };
                                cb.on_file_transferred(&event);
                            }
                        }
                        Ok(())
                    })();
                    {
                        let mut s = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        s.ops.append(&mut to_peer.ops);
                        s.receiver_done = true;
                        changed.notify_all();
                    }
                    let generated = generator
                        .join()
                        .map_err(|_| io::Error::other("generator thread panicked"))?;
                    received?;
                    generated
                })?;
                metadata_errors.extend(generated);
            } else {
            loop {
                // upstream: io.c:768 - perform_io() acts on got_kill_signal at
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
                        pipeline.available_slots(),
                        writer,
                        setup,
                        metadata_errors,
                    )?;
                    let batch: Vec<(usize, FileEntry, PathBuf, u32)> = candidates
                        .take(pipeline.available_slots())
                        .map(|(idx, path, iflags)| (idx, self.itemize_row_entry(idx), path, iflags))
                        .collect();

                    // The phase-2 redo takes this same path: upstream re-enters
                    // the ordinary `recv_generator()` for a redo index
                    // (generator.c:2200), so the redo re-stats the destination,
                    // re-runs the basis selection, and re-sends a block
                    // signature via `generate_and_send_sums()` (generator.c:1967)
                    // - only with `csum_length = SUM_LENGTH` and `append_mode`
                    // negated (generator.c:2178,2186), both already applied by
                    // the caller and by `request_config` above. The retained
                    // in-place partial IS the redo's basis.
                    if !batch.is_empty() {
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

                        // Send requests sequentially (wire order matters).
                        for ((file_idx, file_entry, file_path, base_iflags), mut basis_result) in
                            batch.into_iter().zip(sig_results)
                        {
                            if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
                                self.send_no_transfer_itemize(
                                    writer,
                                    &mut *ndx_write_codec,
                                    &mut pipeline,
                                    file_idx,
                                    file_entry,
                                    file_path,
                                    base_iflags,
                                )?;
                                continue;
                            }
                            // upstream: generator.c:606,598 - before requesting
                            // the file the generator diffs the sender's xattrs
                            // against the basis (fnamecmp) and requests every
                            // abbreviated value it cannot resolve locally. Use
                            // the same basis the delta selected so --fuzzy /
                            // --link-dest / --compare-dest / --partial-dir bases
                            // drive the resolution in upstream's priority order.
                            // upstream: generator.c:2491-2493 - INFO_GTE(BACKUP, 1)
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
                            )?;

                            pipeline.push(pending, (file_idx, file_path, file_entry, base_iflags));
                        }
                    }
                }

                if end_phase_after_requests && !phase_ended {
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

                // Process one response from a previously flushed request.
                let (pending, (file_idx, file_path, file_entry, base_iflags)) =
                    pipeline.pop().expect("pipeline not empty");
                flushed_pending = flushed_pending.saturating_sub(1);

                // upstream: sender.c:303-305 - a non-transfer item is logged by
                // the sender and echoed back via write_ndx_and_attrs(); consume
                // the echo here so the response stream stays aligned with the
                // transfer replies that follow it in FIFO order.
                //
                // Read through the marker-aware primitive, exactly as the main
                // reply read does at the bottom of this loop
                // (read_response_header -> read_ndx_and_attrs). An INC_RECURSE
                // sub-list segment marker can interleave immediately before this
                // echo once the eager flist drain is removed (RS-3b): the
                // metadata-only rows are merged into the same request stream as
                // the transfers, so the sender may emit a segment header between
                // two replies. The receiver sink receives such a marker rather
                // than misreading it as this echo's NDX and desyncing. Without
                // INC_RECURSE (flist_eof set on entry) no marker ever arrives and
                // this reads the identical bytes it did before - byte-neutral on
                // the live path. upstream: rsync.c:322-431 read_ndx_and_attrs().
                if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
                    let echo = crate::receiver::ndx_stream::read_ndx_and_attrs(
                        &mut *reader,
                        &mut *ndx_read_codec,
                        self,
                        request_config.preserve_xattrs,
                        request_config.want_xattr_optim,
                    );
                    match echo {
                        Ok(Some(_)) => {}
                        // upstream: rsync.c:334-335 + receiver.c:852-876 - the
                        // sender's NDX_DONE is its phase boundary, whatever is
                        // still outstanding.
                        Ok(None) => {
                            self.note_early_sender_ndx_done();
                            break;
                        }
                        // A sender that cannot open a later file says so while
                        // this echo is awaited; the echo is still coming.
                        Err(err) => {
                            let Some(ndx) = crate::reader::FileDeclinedError::declined_ndx(&err)
                            else {
                                return Err(err);
                            };
                            let awaited = self.flat_to_wire_ndx(file_idx);
                            let front = (file_idx, file_path, file_entry, base_iflags);
                            pipeline.retire_declined(ndx, awaited, pending, front)?;
                        }
                    }
                    continue;
                }

                // upstream: receiver.c:724-725 DEBUG_GTE(RECV, 1)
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
                let response = process_file_response_streaming(
                    reader,
                    &mut *ndx_read_codec,
                    pending,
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
                );
                let result = match response? {
                    crate::transfer_ops::ResponseProgress::Received(result) => result,
                    // upstream: receiver.c:852-876 - the sender ended the phase
                    // with this request unanswered. Upstream's receiver tracks no
                    // outstanding requests and takes the NDX_DONE as the phase
                    // advance, so the pass ends here and the rest of the window
                    // is abandoned; nothing reached the disk thread for it.
                    crate::transfer_ops::ResponseProgress::PhaseEnd => {
                        self.note_early_sender_ndx_done();
                        break;
                    }
                    crate::transfer_ops::ResponseProgress::Declined { pending, ndx } => {
                        let awaited = self.flat_to_wire_ndx(file_idx);
                        let front = (file_idx, file_path, file_entry, base_iflags);
                        pipeline.retire_declined(ndx, awaited, pending, front)?;
                        continue;
                    }
                };

                // upstream: receiver.c:687 - the sum read here stays in
                // `sender_file_sum` for the log_item() that follows.
                if self.daemon_log_active {
                    self.sender_file_sum.set(crate::progress::file_sum_buf(
                        &result.expected_checksum[..result.checksum_len],
                    ));
                    self.daemon_log_data_read.set(result.data_read);
                }
                pipelined_receiver.note_commit_sent(
                    result.expected_checksum,
                    result.checksum_len,
                    file_path,
                    // upstream: receiver.c:1105 - the verification-failure line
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

                // upstream: receiver.c:1079-1085 - a committed file (recv_ok == 1)
                // gets an immediate MSG_SUCCESS so the sender can unlink its
                // --remove-source-files source. Emit for every file the drain
                // just confirmed committed.
                self.emit_drain_events(writer, &mut pipelined_receiver)?;

                // upstream: io.c:838 stats.total_read only counts bytes read
                // off the wire. Matched-from-basis bytes never traverse the
                // read fd, so exclude them from bytes_received.
                bytes_received += result.literal_bytes;
                total_literal_bytes += result.literal_bytes;
                total_matched_bytes += result.matched_bytes;
                files_transferred += 1;
                transferred_file_size += file_entry.size();

                {
                    // upstream: generator.c:1962-1974 - the transfer itemize is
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
                        // upstream: progress.c:80-83 - `to-chk` counts down by
                        // file-list position (set_current_file_index(), the
                        // flat index here) over every entry received so far.
                        total_files: self.file_list.len(),
                        files_remaining: self.file_list.len().saturating_sub(file_idx + 1),
                        // The batch drivers pass `flist_complete = true` (the
                        // whole list is materialized before transfer). The
                        // streaming INC_RECURSE driver passes `flist_eof`, which
                        // is false until the last sub-list arrives - upstream
                        // renders `ir-chk` while the list is still growing and
                        // `to-chk` once complete. upstream: progress.c:80-83
                        // rprint_progress.
                        flist_eof: flist_complete,
                    };
                    cb.on_file_transferred(&event);
                }
            }
            }

            // Drain all remaining disk results
            let (_disk_bytes, disk_meta_errors) =
                self.drain_or_report(writer, &mut pipelined_receiver, |pr| pr.drain_all_results())?;
            metadata_errors.extend(disk_meta_errors);

            // upstream: receiver.c:1079-1085 - flush MSG_SUCCESS for the final
            // batch of files the blocking drain just confirmed committed, so the
            // sender unlinks their --remove-source-files sources.
            self.emit_drain_events(writer, &mut pipelined_receiver)?;

            // upstream: generator.c:2210 finish_hard_link() itemizes every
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
            let delayed = pipelined_receiver.take_delayed_updates();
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

    /// Writes one metadata-only itemize record (`NDX + iflags`, nothing else)
    /// and queues its pending echo behind the in-flight transfer requests.
    ///
    /// The record produces no sum head, basis byte, or xname - the framing
    /// bits were stripped at record time (`record_no_transfer_itemize`).
    /// The sender answers it with a bare `write_ndx_and_attrs()` echo, so a
    /// placeholder pending rides the FIFO queue and the pop side consumes the
    /// echo in order with the transfer replies.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:584-587` - `write_ndx()` + `write_shortint(iflags)`
    /// - `sender.c:295-297` - the sender logs the row, then echoes the attrs
    #[allow(clippy::too_many_arguments)]
    fn send_no_transfer_itemize<W: Write + ?Sized>(
        &self,
        writer: &mut W,
        ndx_write_codec: &mut impl protocol::codec::NdxCodec,
        pipeline: &mut InFlightRequests,
        file_idx: usize,
        file_entry: FileEntry,
        file_path: PathBuf,
        base_iflags: u32,
    ) -> io::Result<()> {
        let wire_ndx = self.itemize_wire_ndx(file_idx);
        ndx_write_codec.write_ndx(&mut *writer, wire_ndx)?;
        writer.write_all(&((base_iflags & 0xFFFF) as u16).to_le_bytes())?;
        pipeline.push(
            crate::pipeline::PendingTransfer::new_full_transfer(wire_ndx, file_path.clone(), 0),
            (file_idx, file_path, file_entry, base_iflags),
        );
        Ok(())
    }

    /// The wire loop of a mode that writes nothing to the destination: one
    /// itemize record per planned entry, each answered by the sender's echo.
    ///
    /// Without `batch` this is the `--dry-run` loop. It mirrors upstream
    /// generator.c during `!do_xfers`: sends NDX and iflags for each planned
    /// item, reads the echoed NDX+iflags from the sender. No sum head or file
    /// data is exchanged. This is what makes a push dry run print anything at
    /// all: on a push this side is the server receiver, its rows never reach
    /// the user's terminal directly, and the client sender renders them from
    /// exactly these iflags.
    ///
    /// With `batch` it is the `--only-write-batch` loop: the entries that are
    /// not transferred are itemized exactly as above, and each transfer item
    /// becomes a real request through [`OnlyWriteBatchRequests::request`].
    ///
    /// The plan carries non-transfer items too - a new directory, a new symlink,
    /// an attribute-only regular-file change - because upstream's `itemize()`
    /// writes NDX + iflags for every entry with significant flags, not just the
    /// ones with `ITEM_TRANSFER` (generator.c:581-600), and the peer's
    /// `send_files()` echoes both kinds (sender.c:295-311 for non-transfer,
    /// sender.c:348-351 for `!do_xfers` transfers).
    ///
    /// Returns `(transfer_items, transferred_size)` - upstream bumps
    /// `stats.xferred_files` and `stats.total_transferred_size` before the
    /// `if (!do_xfers)` continue (receiver.c:797-800), so a dry run reports the
    /// same "Number of regular files transferred" as the real run would.
    ///
    /// upstream: generator.c:1895-1996 - `!do_xfers` path sends write_ndx() then
    /// goto cleanup, skipping write_sum_head(). sender.c:469-486 - `!do_xfers`
    /// logs the item and echoes write_ndx_and_attrs() without receive_sums().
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
        let preserve_xattrs = self.config.flags.xattrs;
        let want_xattr_optim = self.protocol.as_u8() >= 31
            && self.compat_flags.is_some_and(|f| {
                !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
            });

        // upstream: io.c perform_io() flushes output via select() while waiting
        // for input. We flush once before blocking on each response read, but
        // only when needed (the multiplex dirty-flag skips redundant syscalls).
        for &(file_idx, item_iflags) in plan {
            let needs_transfer = item_iflags & crate::generator::ItemFlags::ITEM_TRANSFER != 0;
            if needs_transfer {
                // upstream: receiver.c:799-800 - xferred_files and
                // total_transferred_size are summed before the `!do_xfers`
                // continue, so a dry run reports what the real run would move.
                transfer_items += 1;
                transferred_size += self.file_list[file_idx].size();
            }

            // upstream: generator.c:627,607-610 - below protocol 29 itemize()
            // logs a non-transfer item locally and writes nothing; only the
            // notify_others write_ndx() (generator.c:2376) crosses the wire.
            // The peer's sender implies ITEM_TRANSFER for every pre-29 NDX
            // (rsync.c:384-385), so a directory NDX here is a protocol error.
            if !write_iflags && !needs_transfer {
                continue;
            }

            let echoed = match batch.as_deref_mut() {
                // upstream: generator.c:2433-2452 - with do_xfers set the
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
                    // upstream: generator.c:1975 - write_ndx(f_out, ndx); a released
                    // sub-list head goes out on its gap NDX (generator.c:2787).
                    let wire_ndx = self.itemize_wire_ndx(file_idx);
                    ndx_write_codec.write_ndx(&mut *writer, wire_ndx)?;

                    // upstream: generator.c:1974-1984 then itemize() at 581-600 - the
                    // iflags shortint carries the full itemize bits computed against the
                    // pre-transfer destination (ITEM_IS_NEW for an absent one, the
                    // attribute diff for an existing one). Sending a bare ITEM_TRANSFER
                    // here made every pushed file render as `<f.........` instead of
                    // `<f+++++++++` and left the peer's created-file tally at zero.
                    if write_iflags {
                        writer.write_all(&((item_iflags & 0xFFFF) as u16).to_le_bytes())?;
                    }

                    // Flush before blocking on the sender's echo. The multiplex
                    // writer's dirty-flag optimization skips the syscall when the
                    // request fits within the 64KB buffer and no prior data was
                    // pending - matching upstream's batched iobuf_out pattern.
                    writer.flush()?;

                    // upstream: sender.c:589-591 - the sender echoes a record
                    // that is not a transfer with write_ndx_and_attrs() and
                    // never opens a file for it, and a dry-run sender has
                    // do_xfers clear and echoes a transfer the same way
                    // (sender.c:647-651), so no decline can arrive here.
                    self.read_non_transfer_echo(
                        reader,
                        ndx_read_codec,
                        preserve_xattrs,
                        want_xattr_optim,
                    )?;
                    true
                }
            };

            // upstream: rsync.c:672-676 set_file_attrs emits the bare-name
            // notice AFTER the transfer decision is known. In dry-run the
            // sender's echo confirms the file would have been transferred,
            // so emit the "updated" line at the post-decision point to
            // match upstream wire order. Under `-i`/`-vi` the itemize row
            // already carries the name, so the bare name is suppressed.
            // Transfer items only: a directory's `-v` name line is produced by
            // the deferred `verbose_dir_lines` buffer, so naming it here too
            // would double it. A file the sender declined is not named.
            if echoed
                && needs_transfer
                && self.config.flags.verbose
                && self.config.connection.client_mode
                && !self.should_emit_itemize()
            {
                info_log!(Name, 1, "{}", self.file_list[file_idx].path().display());
            }
        }

        writer.flush()?;
        Ok((transfer_items, transferred_size))
    }

    /// Reads the sender's `write_ndx_and_attrs()` echo of one non-transfer-mode
    /// request (`--dry-run`, `--only-write-batch`).
    ///
    /// Marker-aware, with this receiver as the sink: once INC_RECURSE sub-lists
    /// are consumed lazily, the sender may put the next sub-list
    /// (`NDX_FLIST_OFFSET` + entries) ahead of the echo, and that segment is
    /// appended to the file list here instead of being misread as the echo's
    /// NDX. Without INC_RECURSE no marker is ever sent, so the bytes consumed
    /// are exactly the plain NDX + attrs read.
    ///
    /// upstream: rsync.c:322-431 - `read_ndx_and_attrs()`.
    fn read_non_transfer_echo<R: Read>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        ndx_read_codec: &mut NdxCodecEnum,
        preserve_xattrs: bool,
        want_xattr_optim: bool,
    ) -> io::Result<()> {
        match crate::receiver::ndx_stream::read_ndx_and_attrs(
            reader,
            ndx_read_codec,
            self,
            preserve_xattrs,
            want_xattr_optim,
        )? {
            Some(_) => Ok(()),
            // upstream: rsync.c:334-335 - NDX_DONE ends the phase; an echo still
            // outstanding means the sender dropped it.
            None => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sender ended the phase (NDX_DONE) while a non-transfer echo was \
                 still outstanding - protocol violation",
            )),
        }
    }

    /// Receiver loop for `--only-write-batch=X` (upstream `write_batch < 0`).
    ///
    /// Unlike a dry run through [`run_plan_loop`](Self::run_plan_loop), the
    /// generator sends REAL block checksums (a full sum head + signature per
    /// file), because
    /// upstream forces `dry_run = 1` only after `do_xfers` is computed
    /// (main.c:1950), so `do_xfers` stays 1 and the sender needs the checksums
    /// to build its batch. Nothing is written to the destination either way -
    /// upstream's `write_batch < 0` arm logs the item and `continue`s
    /// (receiver.c:827-833) - but where the sender's delta goes differs by
    /// direction, and so does what this loop must read back:
    ///
    /// - PUSH (this side is the remote server receiver, `am_server`): the
    ///   client sender diverted its token stream into its own batch fd
    ///   (sender.c:510 `f_xfer = write_batch < 0 ? batch_fd : f_out`), so only
    ///   the bare NDX+attrs echo from `write_ndx_and_attrs(f_out, ...)`
    ///   (sender.c:469-486) reaches the wire. Reading further would block forever.
    /// - PULL (this side is the local client receiver, `!am_server`): upstream
    ///   never forwards the flag to the remote sender (options.c:2860 sits in
    ///   the `am_sender` block), so that sender is an ordinary one writing sum
    ///   head + delta + file checksum onto the wire. Upstream drains it with
    ///   `discard_receive_data()` (receiver.c:829-830); skipping the read would
    ///   desync the connection - the next NDX read would parse delta bytes as a
    ///   frame header. The batch is recorded by the local tee on the read side
    ///   (io.c `write_batch_monitor_in`), so the stream must actually flow.
    ///
    /// Requests are sent one file at a time, flushing before each echo read, so
    /// there is no risk of a buffer-fill deadlock against a large signature.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1950` - `if (write_batch < 0) dry_run = 1` (do_xfers stays 1)
    /// - `sender.c:768-769` - `write_ndx_and_attrs(f_out); write_sum_head(f_xfer)`
    /// - `receiver.c:827-833` - `write_batch < 0`: log, `if (!am_server)`
    ///   `discard_receive_data()`, no dest write
    /// - `receiver.c:540-543` - `discard_receive_data()`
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
            partial_dir: self.config.has_partial_dir || self.config.write.delay_updates,
            io_uring_policy: self.config.write.io_uring_policy,
            io_uring_depth: self.config.write.io_uring_depth,
            preserve_xattrs,
            want_xattr_optim,
            append: self.config.flags.append,
            append_verify: self.config.flags.append_verify,
        };

        // upstream: receiver.c:829 `if (!am_server) discard_receive_data(...)`.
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
        // upstream: receiver.c:531 - `receive_data()` always trails the token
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
            // One request is outstanding at a time, so this window is empty
            // whenever an echo is read and a decline can only name the file
            // being awaited.
            in_flight: InFlightRequests::new(PipelineConfig::synchronous()),
        };
        // upstream: generator.c:625-630 - itemize() writes NDX + iflags for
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
    in_flight: InFlightRequests,
}

impl OnlyWriteBatchRequests<'_> {
    /// Requests one file with its real itemize flags and a real sum head, and
    /// consumes the sender's answer. Returns `false` when the sender declined
    /// the file.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2410-2431` - `notify_others` writes the NDX and calls
    ///   `itemize()` with the real stat, so the iflags carry the attribute
    ///   diff and not a bare `ITEM_TRANSFER`
    /// - `generator.c:2440-2452` - the sum head and block checksums follow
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
        // upstream: generator.c:1998-2006 - compute the basis signature and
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
            // backup branch (generator.c:2277 vs :2328) - no pre-image
            // copy is made and the basis stays FNAMECMP_FNAME.
            inplace_backup: None,
        };
        let basis = find_basis_file_with_config(&basis_config);

        // upstream: generator.c:1976 write_ndx + write_sum_head(f_out, s).
        let pending = send_file_request(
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

        // upstream: sender.c:477-494 - write_ndx_and_attrs(f_out, ...) echo.
        // This sender keeps do_xfers set (main.c:1950 forces dry_run only
        // after do_xfers is computed), so it opens the file before the echo
        // and answers one it cannot send with MSG_NO_SEND instead
        // (sender.c:678, 733, 761). No echo follows; the file is skipped.
        if let Err(err) = ctx.read_non_transfer_echo(
            reader,
            ndx_read_codec,
            self.request_config.preserve_xattrs,
            self.request_config.want_xattr_optim,
        ) {
            let Some(ndx) = crate::reader::FileDeclinedError::declined_ndx(&err) else {
                return Err(err);
            };
            let awaited = ctx.flat_to_wire_ndx(file_idx);
            let front = (
                file_idx,
                file_path.to_path_buf(),
                ctx.file_list[file_idx].clone(),
                iflags,
            );
            self.in_flight
                .retire_declined(ndx, awaited, pending, front)?;
            return Ok(false);
        }

        if let Some(token_reader) = self.token_reader.as_mut() {
            // upstream: sender.c:452 write_sum_head(f_xfer, s) - on a pull
            // `f_xfer == f_out`, so the sum head and the whole delta land
            // on the wire and must be consumed to keep the sender in
            // lockstep (receiver.c:829-830 discard_receive_data()).
            let echoed_sum_head = crate::receiver::wire::SumHead::read(reader)?;
            token_reader.reset();
            crate::delta_apply::discard_delta_stream(
                reader,
                token_reader,
                u64::from(echoed_sum_head.count),
                self.discard_checksum_len,
            )?;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::sparse_enabled_for_pass;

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
