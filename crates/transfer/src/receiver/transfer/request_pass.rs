//! One pass of transfer requests: what was asked for, and what came back.
//!
//! The generator half writes requests ([`TransferPass::request`]); the receiver
//! half reads one answer at a time ([`TransferPass::answer`]) and hands the
//! file to the disk commit thread, which lives as long as the pass.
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
use protocol::codec::{MonotonicNdxWriter, NdxCodecEnum};
use protocol::flist::FileEntry;

use super::candidate_feed::Candidate;
use super::echo_pacing::{FRAME_HEADER, WINDOW};
use super::list_walk::Unfinished;
use super::pipeline::unrequested_decline;
use crate::delta_apply::ChecksumVerifier;
use crate::disk_commit::{
    BackupConfig, BackupEnv, DELAY_UPDATES_PARTIAL_DIR, DiskCommitConfig, PartialMode,
};
use crate::pipeline::receiver::{DelayedUpdate, PipelinedReceiver, VerifyReport};
use crate::pipeline::{PipelineConfig, PipelineState};
use crate::receiver::basis::{BasisFileConfig, find_basis_file_with_config};
use crate::receiver::itemize::FOLLOWER_FLAGS;
use crate::receiver::ndx_stream::{Reply, read_reply};
use crate::receiver::{PipelineSetup, REDO_CHECKSUM_LENGTH, ReceiverContext};
use crate::transfer_ops::{
    RequestConfig, ResponseContext, process_file_response_streaming, send_file_request_xattr,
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
fn destination_is_device(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;

    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        let file_type = meta.file_type();
        file_type.is_block_device() || file_type.is_char_device()
    })
}

/// Windows has no `S_ISBLK`/`S_ISCHR` destination a transfer can write through,
/// so `--write-devices` never engages there.
#[cfg(not(unix))]
fn destination_is_device(_path: &Path) -> bool {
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
pub(super) struct InFlightRequests {
    wire: PipelineState,
    files: VecDeque<InFlightFile>,
    loads: VecDeque<Load>,
    /// Sum of the bytes in `loads`.
    unanswered: usize,
    /// Bytes written since the last request, which the next one accounts for.
    pending: usize,
}

/// What one unanswered request takes on the way to the sender.
#[derive(Clone, Copy)]
pub(super) struct Load {
    /// The sub-list the request belongs to.
    pub(super) list: usize,
    /// Its size, rounded up.
    pub(super) bytes: usize,
}

impl InFlightRequests {
    pub(super) fn new(config: PipelineConfig) -> Self {
        let wire = PipelineState::new(config);
        let files = VecDeque::with_capacity(wire.window_size());
        let loads = VecDeque::with_capacity(wire.window_size());
        Self {
            wire,
            files,
            loads,
            unanswered: 0,
            pending: 0,
        }
    }

    pub(super) fn push(
        &mut self,
        pending: crate::pipeline::PendingTransfer,
        file: InFlightFile,
        mut load: Load,
    ) {
        load.bytes += std::mem::take(&mut self.pending);
        self.wire.push(pending);
        self.files.push_back(file);
        self.loads.push_back(load);
        self.unanswered += load.bytes;
    }

    /// Whether a request may join the unanswered ones, next to `other` bytes
    /// that are on the way as well.
    ///
    /// Requests of one list go out as far as the window has slots, whatever
    /// their size. Those of several lists may be unanswered together only as
    /// long as they all fit into the smallest pipe ([`WINDOW`]): where the
    /// connection cannot be polled (Windows) this side does not read while it
    /// writes, so a write that blocked behind a sender that is itself writing
    /// would never end.
    ///
    /// With no request and nothing `other` unanswered a request always goes out.
    /// While one is unanswered, none joins it when the `output_is_full`: reading
    /// that answer lets the sender go on, and the output is sent meanwhile.
    ///
    /// upstream: io.c - the output buffer holds 64 KiB, and perform_io()
    /// goes on reading while it is written.
    fn admits(&self, load: Load, other: usize, output_is_full: bool) -> bool {
        match self.loads.front() {
            Some(_) if output_is_full => false,
            Some(oldest) if oldest.list == load.list => true,
            None if other == 0 => true,
            _ => self.has_room(load.bytes + other),
        }
    }

    /// Whether `bytes` more fit into the smallest pipe.
    fn has_room(&self, bytes: usize) -> bool {
        self.unanswered + self.pending + bytes <= WINDOW
    }

    /// Forgets every request: the sender answers none of them any more.
    fn abandon(&mut self) {
        self.wire.drain().for_each(drop);
        self.files.clear();
        self.loads.clear();
        self.unanswered = 0;
        self.pending = 0;
    }

    /// Removes the oldest request together with its file state.
    pub(super) fn pop(&mut self) -> Option<(crate::pipeline::PendingTransfer, InFlightFile)> {
        let pending = self.wire.pop()?;
        let file = self
            .files
            .pop_front()
            .expect("in-flight queues are only ever pushed and popped together");
        self.unanswered -= self.loads.pop_front().map_or(0, |load| load.bytes);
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
    pub(super) fn take_answered(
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
    pub(super) fn oldest_ndx(&self) -> i32 {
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
    pub(super) fn retire_by_ndx(&mut self, ndx: i32) -> bool {
        match self.wire.retire_ndx(ndx) {
            Some(pos) => {
                self.files.remove(pos);
                self.unanswered -= self.loads.remove(pos).map_or(0, |load| load.bytes);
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
    pub(super) fn retire_declined(&mut self, ndx: i32) -> io::Result<()> {
        if self.retire_by_ndx(ndx) {
            return Ok(());
        }
        Err(unrequested_decline(ndx, self.oldest_ndx()))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.wire.is_empty()
    }

    pub(super) fn outstanding(&self) -> usize {
        self.wire.outstanding()
    }

    pub(super) fn available_slots(&self) -> usize {
        self.wire.available_slots()
    }
}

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

/// The connection and the reports a pass writes to.
///
/// The codec pair is the connection's own: upstream keeps one
/// `prev_positive`/`prev_negative` per direction (io.c `write_ndx`/`read_ndx`),
/// so every pass, the redo included, goes on from the last index.
pub(super) struct PassIo<'io, 'cb, R: Read, W: ?Sized> {
    pub(super) reader: &'io mut crate::reader::ServerReader<R>,
    pub(super) writer: &'io mut W,
    pub(super) ndx_write: &'io mut MonotonicNdxWriter,
    pub(super) ndx_read: &'io mut NdxCodecEnum,
    pub(super) metadata_errors: &'io mut Vec<(PathBuf, String)>,
    pub(super) progress: &'io mut Option<&'cb mut dyn crate::TransferProgressCallback>,
}

/// What a pass moved.
#[derive(Default)]
pub(super) struct PassTotals {
    pub(super) files: usize,
    pub(super) file_size: u64,
    pub(super) bytes_received: u64,
    pub(super) literal_bytes: u64,
    pub(super) matched_bytes: u64,
    pub(super) redo: Vec<usize>,
    pub(super) delayed: Vec<DelayedUpdate>,
}

impl PassTotals {
    /// Adds what another pass moved.
    pub(super) fn add(&mut self, other: Self) {
        self.files += other.files;
        self.file_size += other.file_size;
        self.bytes_received += other.bytes_received;
        self.literal_bytes += other.literal_bytes;
        self.matched_bytes += other.matched_bytes;
        self.redo.extend(other.redo);
        self.delayed.extend(other.delayed);
    }
}

/// The most a file index or an attribute number takes on the wire.
const INDEX: usize = 5;

/// The most a request without a basis takes on the wire: frame header, index,
/// flags, basis type, basename length, sum head and the end of the xattr request.
const PLAIN_REQUEST: usize = FRAME_HEADER + INDEX + 2 + 1 + 2 + 16 + INDEX;

/// The most a request takes on the wire: a plain one, and its basename, xattr
/// numbers and block sums.
fn request_len(
    basis: &crate::receiver::basis::BasisFileResult,
    xattrs: Option<&protocol::xattr::XattrList>,
) -> usize {
    let blocks = basis.signature.as_ref().map_or(0, |signature| {
        signature.blocks().len() * (4 + usize::from(signature.layout().strong_sum_length().get()))
    });
    PLAIN_REQUEST
        + basis.xname.as_ref().map_or(0, Vec::len)
        + xattrs.map_or(0, |list| list.iter().count()) * INDEX
        + blocks
}

/// The requests of one phase and the disk thread that commits their files.
pub(super) struct TransferPass<'s> {
    setup: &'s PipelineSetup,
    is_redo: bool,
    request_config: RequestConfig,
    /// The backup spec of a `--inplace --backup` delta basis.
    inplace_backup: Option<BackupConfig>,
    /// The operator inputs the wire-basis resolver reads for every answer.
    wire_basis_dirs: Vec<crate::config::ReferenceDirectory>,
    checksum_verifier: ChecksumVerifier,
    disk: PipelinedReceiver,
    window: InFlightRequests,
    /// The sub-list at work.
    list: usize,
    /// Requests the sender has been given (flushed) and has not answered. The
    /// write buffer is flushed when this drops to zero: until then the sender
    /// has work queued.
    ///
    /// upstream: io.c perform_io() uses select() for bidirectional I/O,
    /// naturally batching writes until the output buffer is full.
    flushed: usize,
    /// Files earlier passes transferred, for the running count of `--progress`.
    files_done_before: usize,
    /// The sender ended the phase; it answers nothing more.
    ended: bool,
    totals: PassTotals,
}

impl<'s> TransferPass<'s> {
    /// Starts a pass and its disk commit thread.
    pub(super) fn open(
        ctx: &ReceiverContext,
        setup: &'s PipelineSetup,
        pipeline_config: PipelineConfig,
        is_redo: bool,
        files_done_before: usize,
    ) -> io::Result<Self> {
        // upstream: generator.c check_for_finished_files() - the redo sends
        // full-length block sums.
        let checksum_length = if is_redo {
            REDO_CHECKSUM_LENGTH
        } else {
            setup.checksum_length
        };
        // upstream: receiver.c:recv_files - on entering the redo pass after an
        // append transfer, `if (append_mode) sparse_files = -sparse_files;`
        // negates sparse_files, and every downstream write path only enables
        // sparse when `sparse_files > 0`. The redo rewrites the file from
        // scratch, so the append+sparse interaction no longer applies; sparse
        // writing must be disabled for the resend.
        let use_sparse =
            sparse_enabled_for_pass(ctx.config.flags.sparse, ctx.config.flags.append, is_redo);

        let request_config = RequestConfig {
            protocol: ctx.protocol,
            write_iflags: ctx.protocol.supports_iflags(),
            checksum_length,
            checksum_algorithm: setup.checksum_algorithm,
            negotiated_algorithms: ctx.negotiated_algorithms,
            compat_flags: ctx.compat_flags,
            checksum_seed: ctx.checksum_seed,
            // upstream: receiver.c:recv_files negates sparse_files on an
            // append-triggered redo (see use_sparse computation above).
            use_sparse,
            do_fsync: ctx.config.write.fsync,
            temp_dir: ctx.config.temp_dir.clone(),
            write_devices: ctx.config.write.write_devices,
            inplace: ctx.config.write.inplace,
            inplace_partial: ctx.config.write.inplace_partial,
            preserve_perms: ctx.config.flags.perms,
            partial_dir: ctx.config.partial_dir_in_effect(),
            am_daemon: ctx.config.connection.served_module_root().is_some(),
            io_uring_policy: ctx.config.write.io_uring_policy,
            io_uring_depth: ctx.config.write.io_uring_depth,
            preserve_xattrs: ctx.config.flags.xattrs,
            want_xattr_optim: ctx.protocol.as_u8() >= 31
                && ctx.compat_flags.is_some_and(|f| {
                    !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
                }),
            // upstream: receiver.c:824-836 - a phase-2 redo negates append_mode
            // (`append_mode = -append_mode`), so the re-request is a full
            // transfer that overwrites the file rather than appending to a
            // prefix the verify pass already rejected.
            append: ctx.config.flags.append && !is_redo,
            append_verify: ctx.config.flags.append_verify && !is_redo,
        };

        let checksum_verifier = ChecksumVerifier::new(
            ctx.negotiated_algorithms.as_ref(),
            ctx.protocol,
            ctx.checksum_seed,
            ctx.compat_flags.as_ref(),
        );
        let backup = if ctx.config.flags.backup {
            Some(BackupConfig {
                dir_cache: std::sync::Arc::clone(&ctx.backup_dir_cache),
                dest_dir: setup.dest_dir.clone(),
                backup_dir: ctx.config.backup_dir.clone(),
                suffix: ctx.config.effective_backup_suffix().into(),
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
        let inplace_backup = if ctx.config.write.inplace && !is_redo {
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
        let partial_mode = match (&ctx.config.partial_dir, ctx.config.write.delay_updates) {
            (Some(dir), _) => PartialMode::PartialDir(dir.clone()),
            (None, true) => PartialMode::PartialDir(PathBuf::from(DELAY_UPDATES_PARTIAL_DIR)),
            (None, false) if ctx.config.flags.partial => PartialMode::Partial,
            (None, false) => PartialMode::None,
        };
        let disk_config = DiskCommitConfig {
            do_fsync: ctx.config.write.fsync,
            // upstream: receiver.c:recv_files negates sparse_files on an
            // append-triggered redo (see use_sparse computation above).
            use_sparse,
            preallocate: ctx.config.flags.preallocate,
            dest_dir: Some(setup.dest_dir.clone()),
            #[cfg(unix)]
            sandbox: setup.sandbox.clone(),
            temp_dir: ctx.config.temp_dir.as_ref().map(PathBuf::from),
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
            backup: if is_redo && (ctx.config.write.inplace || partial_mode == PartialMode::Partial)
            {
                None
            } else {
                backup
            },
            acl_cache: setup.acl_cache.clone(),
            acl_id_map: setup.acl_id_map.clone(),
            xattr_filter: ctx.xattr_name_filter_arc(),
            am_root: ctx.config.am_root(),
            io_uring_policy: ctx.config.write.io_uring_policy,
            io_uring_depth: ctx.config.write.io_uring_depth,
            partial_mode,
            delay_updates: ctx.config.write.delay_updates,
            append_verify: ctx.config.flags.append_verify && !is_redo,
            daemon_module: ctx.config.connection.daemon_module.clone(),
            served_root: ctx.config.connection.served_root.clone(),
            ..DiskCommitConfig::default()
        };
        // upstream: receiver.c:1227,1238 - `stdout_format_has_i` and `read_batch`
        // are globals in `recv_files()`; here they travel with the mediator that
        // owns the verification result.
        let mut disk = PipelinedReceiver::new(disk_config)?.with_verify_report(VerifyReport {
            out_format_forwards_i: ctx.config.flags.info_flags.out_format_forwards_i,
            read_batch: ctx.local_replay,
        });
        if is_redo {
            let _ = disk.take_redo_indices();
        }

        Ok(Self {
            setup,
            is_redo,
            request_config,
            inplace_backup,
            wire_basis_dirs: ctx.config.reference_directories.clone(),
            checksum_verifier,
            disk,
            window: InFlightRequests::new(pipeline_config),
            list: 0,
            flushed: 0,
            files_done_before,
            ended: false,
            totals: PassTotals::default(),
        })
    }

    /// The state every pass of the transfer shares.
    pub(super) const fn setup(&self) -> &'s PipelineSetup {
        self.setup
    }

    /// Whether this is the phase-2 redo.
    pub(super) const fn is_redo(&self) -> bool {
        self.is_redo
    }

    /// Requests that may still be written before an answer is read.
    pub(super) fn free_slots(&self) -> usize {
        self.window.available_slots()
    }

    /// Whether every request has its answer.
    pub(super) fn is_answered(&self) -> bool {
        self.window.is_empty()
    }

    /// Whether the sender still has something to answer: a request, a row or the
    /// release of a list.
    fn awaits_answer(&self, ctx: &ReceiverContext) -> bool {
        !self.is_answered() || !ctx.segment_echoes_owed.is_empty()
    }

    /// Whether the sender ended the phase.
    pub(super) const fn has_ended(&self) -> bool {
        self.ended
    }

    /// Whether the outcome of every file has been collected.
    pub(super) fn is_settled(&self) -> bool {
        self.is_answered() && self.disk.uncollected_files().next().is_none()
    }

    /// Turns to the work on sub-list `list`.
    pub(super) fn begin_list<W: crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &ReceiverContext,
        writer: &mut W,
        list: usize,
    ) {
        self.list = list;
        self.limit_messages(ctx, writer);
    }

    /// Counts the messages that went out, which the sender has read once it
    /// answers the next request, and limits the coming ones to the smallest pipe
    /// ([`WINDOW`]) while a file of another list is unfinished. The sender may
    /// be blocked on an answer that nobody reads, and then reads nothing itself.
    ///
    /// A plain request still fits next to them, as it may be what proves them read.
    ///
    /// Inside one list they go out freely, as its requests do. Those kept back are
    /// of several lists, so the limit stays until the last of them is out.
    fn limit_messages<W: crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &ReceiverContext,
        writer: &mut W,
    ) {
        self.window.pending += writer.take_message_bytes();
        let used = self.window.unanswered
            + self.window.pending
            + ctx.unechoed_release_bytes()
            + PLAIN_REQUEST;
        let requested = self.window.loads.front().map(|oldest| oldest.list);
        let being_written = self
            .disk
            .uncollected_files()
            .next()
            .map(|(idx, _)| ctx.list_of_wire_ndx(ctx.flat_to_wire_ndx(idx)));
        let spans_lists = [requested, being_written]
            .into_iter()
            .flatten()
            .any(|list| list != self.list);
        let limited =
            spans_lists || !ctx.segment_echoes_owed.is_empty() || writer.keeps_messages_back();
        writer.limit_messages(limited.then(|| WINDOW.saturating_sub(used)));
    }

    /// Takes the files that failed verification, to request them again.
    pub(super) fn take_redo(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.totals.redo)
    }

    /// Files transferred so far.
    pub(super) const fn files(&self) -> usize {
        self.totals.files
    }

    /// Gives up the unanswered requests.
    fn abandon(&mut self) {
        self.window.abandon();
        self.flushed = 0;
    }

    /// Sends what has been written so far on its way.
    pub(super) fn flush<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.flush()?;
        self.flushed = self.window.outstanding();
        Ok(())
    }

    /// The files that are requested or being written: file-list index and
    /// destination path.
    pub(super) fn unsettled_files(&self) -> impl Iterator<Item = (usize, &Path)> {
        self.window
            .files
            .iter()
            .filter(|(.., iflags)| iflags & crate::generator::ItemFlags::ITEM_TRANSFER != 0)
            .map(|(idx, path, ..)| (*idx, path.as_path()))
            .chain(self.disk.uncollected_files())
    }

    /// The files that are requested, being written or to be requested again.
    pub(super) fn unfinished_files(&self) -> impl Iterator<Item = usize> + '_ {
        self.unsettled_files()
            .map(|(idx, _)| idx)
            .chain(self.totals.redo.iter().copied())
    }

    /// What this pass holds back.
    ///
    /// upstream: generator.c check_for_finished_files() -
    /// `first_flist->in_progress || first_flist->to_redo`.
    pub(super) fn unfinished(&self, ctx: &ReceiverContext) -> Unfinished {
        let uncollected = self.disk.uncollected_files().next().map(|(idx, _)| idx);
        let redo = self.totals.redo.iter().min().copied();
        let first = [uncollected, redo]
            .into_iter()
            .flatten()
            .map(|idx| ctx.flat_to_wire_ndx(idx))
            .chain(self.window.wire.expected_ndx())
            .min();
        Unfinished {
            first,
            awaits_answer: !self.is_answered(),
            bytes: self.window.unanswered,
        }
    }

    /// Bytes written since the last request, which a release may account for.
    pub(super) const fn pending_mut(&mut self) -> &mut usize {
        &mut self.window.pending
    }

    /// Writes the row of the hard-link follower `idx`, which names its leader.
    ///
    /// upstream: hlink.c maybe_hard_link().
    pub(super) fn follower_row<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        idx: usize,
        leader: &[u8],
    ) -> io::Result<()> {
        self.release_lists(ctx, io, idx, false)?;
        let ndx = ctx.flat_to_wire_ndx(idx);
        let load = Load {
            list: ctx.list_of_wire_ndx(ndx),
            bytes: ReceiverContext::hardlink_follower_row_len(leader),
        };
        self.begin_list(ctx, io.writer, load.list);
        while (io.writer.keeps_messages_back() && self.awaits_answer(ctx))
            || (!self.is_answered()
                && (self.free_slots() == 0
                    || !self
                        .window
                        .has_room(load.bytes + ctx.unechoed_release_bytes())))
        {
            self.answer(ctx, io)?;
        }
        if self.ended {
            return Ok(());
        }
        ReceiverContext::write_hardlink_follower_row(
            &mut *io.writer,
            io.ndx_write.inner_mut(),
            ndx,
            leader,
        )?;
        let entry = ctx.file_list[idx].clone();
        self.window.push(
            crate::pipeline::PendingTransfer::new_full_transfer(ndx, PathBuf::new(), 0),
            (idx, PathBuf::new(), entry, FOLLOWER_FLAGS),
            load,
        );
        self.limit_messages(ctx, io.writer);
        self.release_lists(ctx, io, idx, true)
    }

    /// Writes the requests and rows of `candidates`, at most
    /// [`Self::free_slots`] of them: computes their signatures, in parallel
    /// when there are enough of them, then sends them in list order.
    pub(super) fn request<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        candidates: impl Iterator<Item = Candidate>,
    ) -> io::Result<()> {
        use rayon::prelude::*;

        // Each index is resolved to an owned FileEntry as it enters the window,
        // so the pass holds no borrow of the file list.
        let batch: Vec<(usize, FileEntry, PathBuf, u32)> = candidates
            .map(|(idx, path, iflags)| (idx, ctx.itemize_row_entry(idx), path, iflags))
            .collect();
        if batch.is_empty() {
            return Ok(());
        }
        let setup = self.setup;
        let inplace_backup = self.inplace_backup.as_ref().map(|backup_config| {
            crate::receiver::InplaceBackupSpec::new(
                backup_config,
                BackupEnv {
                    #[cfg(unix)]
                    sandbox: setup.sandbox.as_deref(),
                    #[cfg(unix)]
                    dest_dir: Some(setup.dest_dir.as_path()),
                    metadata_opts: Some(&setup.metadata_opts),
                    fsync: ctx.config.write.fsync,
                },
            )
        });

        // The phase-2 redo takes this same path: upstream re-enters
        // the ordinary `recv_generator()` for a redo index
        // (generator.c:3163), so the redo re-stats the destination,
        // re-runs the basis selection, and re-sends a block
        // signature via `generate_and_send_sums()` (generator.c:2906)
        // - only with `csum_length = SUM_LENGTH` and `append_mode`
        // negated (generator.c:3140,3148), both already applied by
        // `request_config`. The retained
        // in-place partial IS the redo's basis.
        // Extract basis config fields for the closure to avoid
        // capturing &self across rayon worker boundaries.
        let fuzzy_level = ctx.config.flags.fuzzy_level;
        let ref_dirs = &ctx.config.reference_directories;
        let partial_dir = ctx.config.partial_dir.as_deref();
        let protocol = ctx.protocol;
        let compat_flags = ctx.compat_flags;
        let whole_file = ctx.config.flags.whole_file;
        let block_size = ctx.config.block_size;
        let dest_dir = &setup.dest_dir;
        #[cfg(unix)]
        let sandbox = setup.sandbox.as_deref();
        let checksum_length = self.request_config.checksum_length;
        let checksum_algorithm = setup.checksum_algorithm;
        let sig_threshold = ctx
            .parallel_thresholds
            .for_op(crate::parallel_io::ParallelOp::Signature);

        // The generator's `generating and sending sums for %d`
        // trace names the same wire NDX the request carries.
        // Resolve it here, before the parallel map: the closures
        // below deliberately capture only locals so they never
        // borrow `self` across rayon workers.
        let batch_ndxs: Vec<i32> = batch
            .iter()
            .map(|&(file_idx, ..)| ctx.flat_to_wire_ndx(file_idx))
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
                    if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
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
                    if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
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
            self.release_lists(ctx, io, file_idx, false)?;
            let is_row = base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0;
            let xattr_request = if is_row {
                None
            } else {
                // upstream: generator.c:652,687 - before requesting the file the
                // generator diffs the sender's xattrs against the basis
                // (fnamecmp) and requests every abbreviated value it cannot
                // resolve locally. Use the same basis the delta selected so
                // --fuzzy / --link-dest / --compare-dest / --partial-dir bases
                // drive the resolution in upstream's priority order.
                ctx.build_xattr_request(&file_entry, basis_result.basis_path.as_deref())
            };
            let wire_ndx = ctx.itemize_wire_ndx(file_idx);
            let load = Load {
                list: ctx.list_of_wire_ndx(wire_ndx),
                bytes: request_len(&basis_result, xattr_request.as_ref()),
            };
            // Messages kept back go out ahead of the request, as they were
            // written ahead of it. With nothing left to read the request goes
            // along with those that fit: its answer proves them read. A request
            // never waits for room as such: its block sums may be larger than any
            // pipe, and a sender that is blocked on file data makes no room until
            // that data is read here.
            self.begin_list(ctx, io.writer, load.list);
            while (io.writer.keeps_messages_back() && self.awaits_answer(ctx))
                || !self
                    .window
                    .admits(load, ctx.unechoed_release_bytes(), ctx.output_is_full())
            {
                self.answer(ctx, io)?;
            }
            if self.ended {
                return Ok(());
            }
            // upstream: generator.c:3355-3364 - the keepalive
            // checks of the entries since the last record, which
            // wrote nothing (receiver::loopchk).
            if !self.is_redo {
                ctx.keepalive_checks_before(file_idx, io.writer)?;
            }
            if is_row {
                ctx.send_no_transfer_itemize(
                    &mut *io.writer,
                    &mut *io.ndx_write,
                    &mut self.window,
                    &setup.dest_dir,
                    file_idx,
                    file_entry,
                    file_path,
                    base_iflags,
                    load,
                )?;
                self.limit_messages(ctx, io.writer);
                if !self.is_redo {
                    ctx.keepalive_checks_before(file_idx + 1, io.writer)?;
                }
                self.release_lists(ctx, io, file_idx, true)?;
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
                let unopened = basis_result.basis_path.as_deref().unwrap_or(&file_path);
                let _ = ctx.emit_error_line(
                    &mut *io.writer,
                    &format!(
                        "rsync: [{}] failed to open {}, continuing: {}\n",
                        crate::role_trailer::GENERATOR,
                        ctx.full_fname_in_dest(dest_dir, unopened),
                        logging::upstream_errno_text(shown.as_ref().unwrap_or(&error)),
                    ),
                );
            }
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
            let pending = send_file_request_xattr(
                &mut *io.writer,
                &mut *io.ndx_write,
                ctx.flat_to_wire_ndx(file_idx),
                file_path.clone(),
                basis_result.signature,
                basis_result.basis_path,
                basis_result.fnamecmp_type,
                basis_result.xname.as_deref(),
                file_entry.size(),
                base_iflags,
                &self.request_config,
                xattr_request.as_ref(),
            )?;

            self.window.push(
                pending,
                (file_idx, file_path, file_entry, base_iflags),
                load,
            );
            self.limit_messages(ctx, io.writer);
            // upstream: generator.c:3359 - the entry's own check,
            // now that its request is buffered.
            if !self.is_redo {
                ctx.keepalive_checks_before(file_idx + 1, io.writer)?;
            }
            self.release_lists(ctx, io, file_idx, true)?;
        }
        Ok(())
    }

    /// Lets the sender free the lists that are finished, before (`false`) or
    /// after (`true`) the entry `file_idx` is dealt with.
    fn release_lists<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        file_idx: usize,
        done: bool,
    ) -> io::Result<()> {
        let unfinished = self.unfinished(ctx);
        if ctx.release_lists_at(
            file_idx,
            done,
            unfinished,
            &mut self.window.pending,
            &mut *io.ndx_write,
            &mut *io.writer,
        )? {
            self.flush(io.writer)?;
        }
        self.limit_messages(ctx, io.writer);
        Ok(())
    }

    /// Reads one answer, after flushing when the sender has nothing queued.
    pub(super) fn answer<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
    ) -> io::Result<()> {
        self.read_answer(ctx, io)?;
        self.limit_messages(ctx, io.writer);
        Ok(())
    }

    fn read_answer<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
    ) -> io::Result<()> {
        if self.flushed == 0 {
            self.flush(io.writer)?;
        }
        // Only the echo of a release is left to wait for.
        if self.window.is_empty() {
            return ctx.read_list_frame(&mut *io.reader, &mut *io.ndx_read);
        }

        // Process one answer to a previously flushed request. Read
        // marker-aware: an INC_RECURSE sub-list segment can arrive just
        // before any reply, and this receiver, as the sink, takes it in.
        // upstream: rsync.c:328-451 read_ndx_and_attrs().
        let reply = read_reply(
            &mut *io.reader,
            &mut *io.ndx_read,
            ctx,
            self.request_config.preserve_xattrs,
            self.request_config.want_xattr_optim,
        )?;
        let (wire_ndx, sender_attrs) = match reply {
            Reply::Item(ndx, attrs) => (ndx, attrs),
            Reply::Declined(ndx) => {
                self.window.retire_declined(ndx)?;
                self.flushed = self.flushed.saturating_sub(1);
                return Ok(());
            }
            // upstream: receiver.c:917-950 - the sender ended the phase
            // with requests unanswered. Upstream's receiver tracks no
            // outstanding requests and takes the NDX_DONE as the phase
            // advance, so the pass ends here and the rest of the window
            // is abandoned; nothing reached the disk thread for it.
            Reply::PhaseEnd => {
                ctx.note_early_sender_ndx_done();
                self.ended = true;
                self.abandon();
                return Ok(());
            }
        };
        let (pending, (file_idx, file_path, file_entry, base_iflags)) =
            self.window.take_answered(wire_ndx)?;
        self.flushed = self.flushed.saturating_sub(1);

        // upstream: sender.c:306-308 - a non-transfer item is logged by
        // the sender and echoed back via write_ndx_and_attrs(); nothing
        // follows its attributes.
        if base_iflags & crate::generator::ItemFlags::ITEM_TRANSFER == 0 {
            ctx.trace_recv_files(wire_ndx);
            ctx.apply_non_transfer_echo(
                &mut *io.writer,
                &self.setup.dest_dir,
                &self.setup.metadata_opts,
                &file_entry,
                &sender_attrs,
                io.metadata_errors,
            );
            return Ok(());
        }

        // upstream: receiver.c:769-770 DEBUG_GTE(RECV, 1)
        debug_log!(Recv, 1, "recv_files({})", file_entry.path().display());

        let response_ctx = ResponseContext {
            config: &self.request_config,
            #[cfg(unix)]
            sandbox: self.setup.sandbox.as_ref(),
            #[cfg(unix)]
            dest_dir: Some(self.setup.dest_dir.as_path()),
            wire_basis: crate::transfer_ops::wire_basis::WireBasis {
                entry_relative_path: file_entry.path(),
                basis_dirs: &self.wire_basis_dirs,
                fuzzy_level: ctx.config.flags.fuzzy_level,
            },
        };

        let xattr_list = ctx.resolve_xattr_list(&file_entry);
        let is_device_target = ctx.config.write.write_devices && destination_is_device(&file_path);
        let log_name = ctx.client_name_line(file_idx, &file_entry, self.is_redo);
        // upstream: token.c uses a single compression context across all files.
        // For zstd the DCtx must persist across file boundaries (continuous
        // stream), so every pass reuses the session's reader.
        let mut token_reader = ctx.take_session_token_reader(&self.request_config)?;
        let result = process_file_response_streaming(
            &mut *io.reader,
            pending,
            sender_attrs,
            &response_ctx,
            ctx,
            &mut self.checksum_verifier,
            self.disk.file_sender(),
            self.disk.buf_return_rx(),
            file_idx,
            &file_entry,
            is_device_target,
            xattr_list,
            log_name,
            &mut token_reader,
        );
        ctx.session_token_reader = Some(token_reader);
        let result = result?;

        // upstream: receiver.c:722 - the sum read here stays in
        // `sender_file_sum` for the log_item() that follows.
        if ctx.daemon_log_active {
            ctx.sender_file_sum.set(crate::progress::file_sum_buf(
                &result.expected_checksum[..result.checksum_len],
            ));
            ctx.daemon_log_data_read.set(result.data_read);
        }
        ctx.note_event_row_data_read(file_idx, result.data_read);
        self.disk.note_commit_sent(
            result.expected_checksum,
            result.checksum_len,
            file_path,
            // upstream: receiver.c:1242 - the verification-failure line
            // names `f_name(file, ..)`, not the joined destination path.
            file_entry.path().clone(),
            file_idx,
            result.is_inplace,
        );
        ctx.note_generator_notice(&file_entry);

        // Non-blocking: collect any ready disk results.
        let (_disk_bytes, disk_meta_errors) =
            ctx.drain_or_report(&mut *io.writer, &mut self.disk, |pr| {
                pr.drain_ready_results()
            })?;
        io.metadata_errors.extend(disk_meta_errors);

        // upstream: receiver.c:1185-1224 - a committed file (recv_ok == 1)
        // gets an immediate MSG_SUCCESS so the sender can unlink its
        // --remove-source-files source. Emit for every file the drain
        // just confirmed committed.
        ctx.emit_drain_events(&mut *io.writer, &mut self.disk)?;
        self.totals.redo.extend(self.disk.drain_redo_indices());

        // upstream: io.c:887 stats.total_read only counts bytes read
        // off the wire. Matched-from-basis bytes never traverse the
        // read fd, so exclude them from bytes_received.
        // upstream: receiver.c:847 stats.total_transferred_size += F_LENGTH(file),
        // summed at the same point as the file count.
        self.totals.bytes_received += result.literal_bytes;
        self.totals.literal_bytes += result.literal_bytes;
        self.totals.matched_bytes += result.matched_bytes;
        self.totals.files += 1;
        self.totals.file_size += file_entry.size();

        {
            // upstream: generator.c:2363-2375 - the transfer itemize is
            // emitted right after the file request. With
            // log_before_transfer == 0 (`am_server`) the row is logged
            // after the transfer, so a server-mode receiver emits it
            // here. Client-mode receivers (log_before_transfer == 1)
            // already emitted it in the linear candidate pass to keep
            // the stdout interleaving with skip/unchanged rows.
            if !ctx.config.connection.client_mode {
                use crate::generator::ItemFlags;
                let iflags = ItemFlags::from_raw(base_iflags);
                // Routed through the deferral seam for consistency with
                // the other emit sites. A server-mode receiver never
                // produces a client-visible row (record_itemize gates on
                // client_mode), so this stays the no-op it already was,
                // whether or not deferral is active.
                let _ = ctx.emit_or_record_itemize(&mut *io.writer, file_idx, &iflags, &file_entry);
            }
        }

        if let Some(cb) = io.progress.as_mut() {
            let event = crate::TransferProgressEvent {
                path: file_entry.path(),
                file_bytes: result.total_bytes,
                total_file_bytes: Some(file_entry.size()),
                files_done: self.files_done_before + self.totals.files,
                // upstream: progress.c:87-90 - `to-chk` counts down by
                // file-list position (set_current_file_index(), the
                // flat index here) over every entry received so far.
                total_files: ctx.file_list.len(),
                files_remaining: ctx.file_list.len().saturating_sub(file_idx + 1),
                // Upstream renders `ir-chk` while the list is still
                // growing and `to-chk` once it is complete.
                // upstream: progress.c rprint_progress().
                flist_eof: ctx.flist_eof,
            };
            cb.on_file_transferred(&event);
        }
        Ok(())
    }

    /// Waits until the disk thread has settled every file it was given.
    pub(super) fn collect<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
    ) -> io::Result<()> {
        let (_disk_bytes, disk_meta_errors) = ctx.drain_or_report(
            &mut *io.writer,
            &mut self.disk,
            PipelinedReceiver::drain_all_results,
        )?;
        io.metadata_errors.extend(disk_meta_errors);

        // upstream: receiver.c recv_files() - MSG_SUCCESS for the files the drain
        // just confirmed committed, so the sender unlinks their
        // --remove-source-files sources.
        ctx.emit_drain_events(&mut *io.writer, &mut self.disk)?;
        self.totals.redo.extend(self.disk.drain_redo_indices());

        // A file staged by --delay-updates has passed verification; the
        // sweep withdraws it again if its rename fails.
        let delayed = self.disk.take_delayed_updates();
        for update in &delayed {
            ctx.note_hardlink_verified(update.file_index);
        }
        self.totals.delayed.extend(delayed);
        Ok(())
    }

    /// Ends the pass and its disk thread. `outcome` is how the wire side ended.
    ///
    /// A failed pass still owes the outcome of every file the disk thread was
    /// given: its per-file lines, and its fatal error if that came first in
    /// upstream's sequential order.
    pub(super) fn close<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        outcome: io::Result<()>,
    ) -> io::Result<PassTotals> {
        let result = match outcome {
            Ok(()) => {
                self.totals.redo.extend(self.disk.take_redo_indices());
                ctx.record_touched_blocks(self.disk.touched_blocks_4k());
                Ok(self.totals)
            }
            Err(error) => {
                let (error, disk_meta_errors) = self.disk.settle_after_failure(error);
                io.metadata_errors.extend(disk_meta_errors);
                let _ = ctx.emit_drain_events(&mut *io.writer, &mut self.disk);
                Err(error)
            }
        };
        let _ = self.disk.shutdown();
        result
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
                Load { list: 0, bytes: 20 },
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

    /// WHY: block sums of large files are kept in memory until the sender has room
    /// for them. Without this bound a sender that is slow to read would leave the
    /// sums of the whole window there; with no request to wait for, a refusal
    /// would never end.
    #[test]
    fn no_request_joins_another_while_the_output_is_full() {
        let load = Load { list: 0, bytes: 20 };
        assert!(window(&[0]).admits(load, 0, false));
        assert!(!window(&[0]).admits(load, 0, true));
        assert!(window(&[]).admits(load, 0, true));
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
