//! `PipelinedReceiver` - mediator between network and disk threads.
//!
//! Owns the channels and the disk commit thread, coordinating lifecycle,
//! error collection, and graceful shutdown. Supports upstream rsync's
//! redo mechanism: when a file's whole-file checksum fails verification,
//! it is queued for retransmission in phase 2 instead of aborting the
//! entire transfer.
//!
//! # Upstream Reference
//!
//! - `receiver.c:1375` - `send_msg_int(MSG_REDO, ndx)` on checksum failure
//! - `generator.c:2620` - `check_for_finished_files()` processes redo queue
//! - `receiver.c:852-871` - phase transition on `NDX_DONE`

use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::thread::JoinHandle;

use protocol::MessageCode;

use crate::pipeline::spsc::{self, TryRecvError};

use crate::delta_apply::ChecksumVerifier;
use crate::disk_commit::{DiskCommitConfig, DiskThreadHandle, PartialMode, spawn_disk_thread};
use crate::full_fname::full_fname_path;
use crate::pipeline::messages::{CommitResult, FileDiagnostic, FileMessage};
use engine::commit_failure::CommitDisposition;

/// A file `--delay-updates` staged in its partial dir, awaiting the phase-2
/// rename onto its final path.
///
/// Only a file that committed cleanly is staged, so `file_index` names the
/// `MSG_SUCCESS` owed to the sender once that rename lands.
///
/// # Upstream Reference
///
/// - `receiver.c:1325-1327` - `bitbag_set_bit(delayed_bits, ndx)`, `recv_ok = 2`.
/// - `receiver.c:723-733` - `handle_delayed_updates()` renames, then sends
///   `MSG_SUCCESS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelayedUpdate {
    /// Where the disk thread left the file (upstream `partialptr`).
    pub staging: PathBuf,
    /// The destination the sweep renames it to (upstream `fname`).
    pub final_path: PathBuf,
    /// Flat file-list index, mapped to the wire NDX for `MSG_SUCCESS`.
    pub file_index: usize,
}

/// Expected checksum for a pending file, used for deferred verification.
///
/// Stored in a FIFO queue by `PipelinedReceiver`. When the disk thread
/// returns a `CommitResult` with a computed checksum, it is compared
/// against the next `PendingChecksum` in the queue.
struct PendingChecksum {
    expected: [u8; ChecksumVerifier::MAX_DIGEST_LEN],
    len: usize,
    file_path: PathBuf,
    /// The file's name as it appears in the file list, i.e. upstream's
    /// `f_name(file, ..)`.
    ///
    /// Kept beside the joined destination path in [`Self::file_path`] because
    /// the two diagnostics this queue feeds want different renderings: the
    /// `mkstemp` failure names the temp file it tried to create, while the
    /// verification failure names the transferred file the way upstream's
    /// receiver does - relative to the destination root it `change_dir()`ed
    /// into, never as an absolute path.
    ///
    /// upstream: receiver.c:898 - `fname = local_name ? local_name : f_name(file, fbuf)`
    /// upstream: receiver.c:1369 - `local_name ? f_name(file, NULL) : fname`, so
    /// the flist name is printed in both the `local_name` and the plain case.
    flist_name: PathBuf,
    /// File list index for this file, used to identify which file to redo.
    file_index: usize,
    /// Whether this file was written in place (`--inplace`/`--append`).
    ///
    /// Selects the upstream `keptstr` wording on a verification failure: an
    /// in-place update is "retained" rather than "discarded", because the
    /// destination inode was overwritten and cannot be rolled back.
    ///
    /// upstream: receiver.c:1353-1358 - `!inplace` gates the "discarded" word.
    is_inplace: bool,
}

/// One per-file outcome the receiver reports to its peer.
#[derive(Debug, PartialEq, Eq)]
pub enum PeerEvent {
    /// A diagnostic line, carrying the upstream `rwrite()` code so a fatal
    /// transfer error stays `MSG_ERROR_XFER` and the peer exits 23. Bytes,
    /// because a line may name a file whose name is not UTF-8.
    Message(MessageCode, Vec<u8>),
    /// A committed file at its final path, by flat index (`recv_ok == 1`).
    Success(usize),
}

/// Mediator that coordinates the network ingest thread with the disk
/// commit thread via bounded channels, including deferred checksum
/// verification.
///
/// When `redo_enabled` is `true`, checksum mismatches in phase 1 are
/// collected in `redo_indices` instead of returning errors. The caller
/// retrieves the list via [`Self::take_redo_indices`] and retransmits
/// those files in phase 2 with empty basis (whole-file transfer).
pub struct PipelinedReceiver {
    file_tx: spsc::Sender<FileMessage>,
    result_rx: spsc::Receiver<io::Result<CommitResult>>,
    /// Per-file diagnostics the disk thread reports while it works on a file,
    /// each sent before that file's result.
    diagnostic_rx: spsc::Receiver<FileDiagnostic>,
    /// A diagnostic taken from `diagnostic_rx` that belongs to a later result.
    held_diagnostic: Option<FileDiagnostic>,
    /// Results taken from `result_rx` so far, the position the next one has.
    results_taken: u64,
    /// Return channel for buffer recycling from the disk thread.
    buf_return_rx: spsc::Receiver<Vec<u8>>,
    disk_thread: Option<JoinHandle<()>>,
    /// Number of commits sent but not yet collected.
    pending_commits: usize,
    /// Queue of expected checksums for deferred verification.
    /// Consumed FIFO when collecting `CommitResult`s, since the disk thread
    /// processes files in the same order they are submitted.
    expected_checksums: VecDeque<PendingChecksum>,
    /// File indices that failed checksum verification and should be retried.
    /// Mirrors upstream `redo_list` in `io.c:223`.
    redo_indices: Vec<usize>,
    /// Whether the redo mechanism is active (phase 1). When false (phase 2),
    /// checksum mismatches are hard errors.
    redo_enabled: bool,
    /// Count of files skipped because their output could not be opened or
    /// renamed into place. Each one is an `FERROR_XFER`, so the run exits 23.
    skipped_file_count: u32,
    /// Distinct 4 KiB logical blocks written across every committed file.
    /// upstream: fileio.c:218-243 `stats.touched_blocks_4k`.
    touched_blocks_4k: u64,
    /// Per-file outcomes for the peer - diagnostics from checksum
    /// verification and commit failures, and `MSG_SUCCESS` confirmations - in
    /// the order the disk thread produced them. The caller drains them with
    /// [`Self::drain_peer_events`] and emits them in that order, as upstream's
    /// receiver reports each file before moving to the next.
    events: Vec<PeerEvent>,
    /// Files staged to `.~tmp~` partial dir when `--delay-updates` is active.
    /// The receiver performs a bulk rename sweep at the phase 2 boundary.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:837`: `delayed_bits = bitbag_create()`
    /// - `receiver.c:875`: `handle_delayed_updates()` sweep
    delayed_updates: Vec<DelayedUpdate>,
    /// Partial-retention mode for the session, captured from the disk-commit
    /// config before it is moved into the disk thread. Selects the upstream
    /// `keptstr` wording on a verification failure.
    ///
    /// upstream: receiver.c:1353-1358 - `keep_partial`/`partial_dir` gating.
    partial_mode: PartialMode,
    /// Daemon module served by this process, captured from the disk-commit
    /// config. Gates the ` (in MODULE)` suffix that `full_fname()` appends to
    /// the quoted path in the `mkstemp` failure line.
    ///
    /// upstream: util1.c:1548 - `if (module_id >= 0)` in `full_fname()`.
    daemon_module: Option<String>,
    /// Module root and destination directory, i.e. upstream's `module_dir` and
    /// the `curr_dir` the receiver `chdir()`ed into (`main.c:836`
    /// `change_dir(dest_path, ..)`). Together they make the `mkstemp` failure
    /// name its temp file relative to the module root.
    ///
    /// upstream: util1.c:1543 - `p1 = curr_dir + module_dirlen`.
    served_root: Option<crate::config::ServedRoot>,
    dest_dir: Option<PathBuf>,
    /// Session state behind the verification-failure report, seeded by
    /// [`Self::with_verify_report`].
    verify_report: VerifyReport,
}

/// The session state upstream's receiver consults when a whole-file
/// verification fails, beyond what the per-file `PendingChecksum` carries.
///
/// Both fields are process-wide globals upstream and are `false` by default
/// there, so [`Default`] reproduces a plain, non-batch run with no `%i` in the
/// per-file format.
///
/// upstream: receiver.c:1351,1101 - the two globals read by `case 0:`.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct VerifyReport {
    /// The resolved per-file output format carries `%i`, i.e. upstream's
    /// `stdout_format_has_i`. Together with `INFO_GTE(NAME, 1)` it is what
    /// lets the `FWARNING` form print at all.
    ///
    /// upstream: receiver.c:1351 - `msgtype == FERROR_XFER || INFO_GTE(NAME, 1)
    /// || stdout_format_has_i`.
    pub out_format_forwards_i: bool,
    /// This receiver is replaying a recorded batch (`--read-batch`), i.e.
    /// upstream's `read_batch`. Selects the retry wording: a batch replay may
    /// only *try* the redo, because the recorded stream may not carry it.
    ///
    /// upstream: receiver.c:1364 - `redostr = read_batch ? " (may try again)"
    /// : " (will try again)"`.
    pub read_batch: bool,
}

/// Projects this receiver's partial-retention mode onto the three upstream
/// variables `receiver.c:1353-1357` reads.
///
/// Upstream keeps `keep_partial`, `partialptr` and `partial_dir` separately;
/// oc collapses them into one session-wide [`PartialMode`], so a mode other
/// than [`PartialMode::None`] always has a partial path to retain.
fn partial_state(partial_mode: &PartialMode) -> (bool, bool, bool) {
    match partial_mode {
        PartialMode::None => (false, false, false),
        PartialMode::Partial => (true, true, false),
        PartialMode::PartialDir(_) => (true, true, true),
    }
}

/// Builds the diagnostic upstream's receiver emits for a file that failed its
/// whole-file verification, or `None` when upstream stays silent.
///
/// The rule itself is [`logging::verification_failure`]; this maps the
/// receiver's own state onto it and converts upstream's `msgtype` into the
/// multiplexed code the warning queue carries. The local-copy executor
/// supplies its own state to the same function, so neither path can drift the
/// wording, the severity or the emission gate away from the other.
///
/// `name` is the file's *file list* name. Upstream's receiver has already
/// `change_dir()`ed into the destination root (`main.c:836`), so `fname` - and
/// `f_name(file, NULL)` in the `local_name` case - renders relative to it; the
/// joined absolute destination path is never what a user sees here.
///
/// `redoing` is upstream's global of the same name: false in phase 1, where a
/// failure is a retryable `FWARNING`, and true in the phase-2 redo, where the
/// same failure is a fatal `FERROR_XFER` with no retry left to promise.
///
/// upstream: receiver.c:1349-1378.
fn verification_failure_report(
    name: &std::path::Path,
    partial_mode: &PartialMode,
    is_inplace: bool,
    redoing: bool,
    report: VerifyReport,
) -> Option<(MessageCode, String)> {
    let (keep_partial, has_partial_path, partial_dir) = partial_state(partial_mode);
    let (code, message) = logging::verification_failure(
        name,
        logging::VerifyFailure {
            redoing,
            read_batch: report.read_batch,
            stdout_format_has_i: report.out_format_forwards_i,
            keep_partial,
            has_partial_path,
            partial_dir,
            inplace: is_inplace,
        },
    )?;
    // upstream: log.c:439-444 - the receiver's rprintf(msgtype, ..) travels to
    // the client as the multiplexed message for that log code.
    let code = MessageCode::from_log_code(code)
        .expect("FERROR_XFER and FWARNING both have multiplexed equivalents");
    Some((code, message))
}

impl PipelinedReceiver {
    /// Spawns the disk commit thread and returns a new mediator.
    ///
    /// # Errors
    ///
    /// Propagates the `io::Error` from [`spawn_disk_thread`] when the disk
    /// commit thread cannot be spawned (typically `EAGAIN`/`RLIMIT_NPROC`).
    pub fn new(config: DiskCommitConfig) -> io::Result<Self> {
        Self::with_disk_thread(config, spawn_disk_thread)
    }

    /// [`Self::new`] with every disk-thread queue at `capacity`, below the
    /// minimum a configuration may ask for.
    #[cfg(all(test, target_os = "linux"))]
    fn with_channel_capacity(config: DiskCommitConfig, capacity: usize) -> io::Result<Self> {
        Self::with_disk_thread(config, |config| {
            crate::disk_commit::spawn_with_capacity(config, capacity)
        })
    }

    fn with_disk_thread(
        config: DiskCommitConfig,
        spawn: impl FnOnce(DiskCommitConfig) -> io::Result<DiskThreadHandle>,
    ) -> io::Result<Self> {
        let partial_mode = config.partial_mode.clone();
        let daemon_module = config.daemon_module.clone();
        let served_root = config.served_root.clone();
        let dest_dir = config.dest_dir.clone();
        let h = spawn(config)?;
        Ok(Self {
            file_tx: h.file_tx,
            result_rx: h.result_rx,
            diagnostic_rx: h.diagnostic_rx,
            held_diagnostic: None,
            results_taken: 0,
            buf_return_rx: h.buf_return_rx,
            disk_thread: Some(h.join_handle),
            pending_commits: 0,
            expected_checksums: VecDeque::new(),
            redo_indices: Vec::new(),
            redo_enabled: true,
            skipped_file_count: 0,
            touched_blocks_4k: 0,
            events: Vec::new(),
            delayed_updates: Vec::new(),
            partial_mode,
            daemon_module,
            served_root,
            dest_dir,
            verify_report: VerifyReport::default(),
        })
    }

    /// Seeds the session state the verification-failure report reads.
    ///
    /// Separate from [`Self::new`] because it carries no disk-commit meaning:
    /// the disk thread neither knows nor cares about the client's output format
    /// or a batch replay. The default is upstream's default global state, so a
    /// receiver that never calls this reports exactly as a plain run does.
    #[must_use]
    pub fn with_verify_report(mut self, report: VerifyReport) -> Self {
        self.verify_report = report;
        self
    }

    /// Returns the path context `full_fname()` renders against.
    ///
    /// Only the ` (in MODULE)` suffix is gated on a selected module (upstream
    /// `module_id < 0`); the `curr_dir` prefix applies to every process, so a
    /// non-daemon receiver still anchors at its working directory.
    fn full_fname_paths(&self) -> crate::full_fname::FullFnamePaths<'_> {
        crate::full_fname::FullFnamePaths::receiver(
            self.daemon_module.as_deref(),
            self.served_root.as_ref(),
            self.dest_dir.as_deref(),
        )
    }

    /// Formats the receiver's temp-file creation failure the way upstream does.
    ///
    /// Upstream names the temp file it tried to create, not the destination it
    /// would eventually have been renamed to, so a denied write into a module
    /// reads `mkstemp ".new.txt.a2dBeL" (in romod) failed` - never the
    /// server's absolute path. The attempted name rides along on the error
    /// from [`crate::temp_guard::open_tmpfile`]; `dest` is the fallback for an
    /// error raised anywhere else in the commit.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:465-466` - `rsyserr(FERROR_XFER, errno, "mkstemp %s failed",
    ///   full_fname(fnametmp))`
    ///
    /// `None` when upstream prints nothing for the failure (see
    /// [`crate::temp_guard::CommitOp::failure_line`]).
    fn commit_failure(&self, dest: &std::path::Path, error: &io::Error) -> Option<String> {
        let (op, named) = match crate::temp_guard::commit_op_failure(error) {
            Some((op, path)) => (Some(op), path),
            None => (None, dest),
        };
        let name = full_fname_path(named, self.full_fname_paths());
        let reason = logging::upstream_errno_text(error);
        let op = op.unwrap_or(crate::temp_guard::CommitOp::Mkstemp);
        // upstream: rsync-3.5.2/rsync.c:919-921 names the rename/copy target
        // relative to the receiver's destination root; backup.c:402-403 names
        // the backup as chosen.
        let target = match op {
            crate::temp_guard::CommitOp::Rename
            | crate::temp_guard::CommitOp::Copy
            | crate::temp_guard::CommitOp::PartialDir => {
                let target = crate::temp_guard::commit_op_destination(error).unwrap_or(dest);
                Some(
                    self.dest_dir
                        .as_deref()
                        .and_then(|root| target.strip_prefix(root).ok())
                        .unwrap_or(target),
                )
            }
            crate::temp_guard::CommitOp::Backup => crate::temp_guard::commit_op_destination(error),
            _ => None,
        };
        op.failure_line(
            &name,
            target,
            &reason,
            crate::temp_guard::commit_op_offset(error),
        )
    }

    /// Formats a failed metadata apply the way upstream reports it.
    ///
    /// Upstream's `set_file_attrs()` does not swallow a failed chmod/chown/
    /// utimes: each arm calls `rsyserr(FERROR_XFER, errno, "failed to set ...
    /// on %s", full_fname(fname))` and then `goto cleanup`. The diagnostic is
    /// not verbosity-gated, so an operator sees it at the default `-a`.
    ///
    /// `message` is the disk thread's rendering of the failure: upstream's
    /// `rsyserr()` text for a `set_file_attrs()` step, with the path through
    /// `full_fname()`, or the error's own text for an ACL or xattr step.
    ///
    /// Emitting this as `FERROR_XFER` (not `FINFO`) is what makes the peer's
    /// `rwrite()` set `got_xfer_error`, matching the exit 23 the collected
    /// error already forces through `IOERR_GENERAL` - so the code and the
    /// diagnostic now come from one decision instead of the code alone.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:814-816` - `rsyserr(FERROR_XFER, errno, "failed to set
    ///   permissions on %s", full_fname(fname))` in `set_file_attrs()`.
    /// - `rsync.c:784` - the sibling `"failed to set times on %s"` arm.
    /// - `log.c:338` - receipt of `FERROR_XFER` sets `got_xfer_error = 1`.
    fn metadata_failure(message: &str) -> String {
        format!("rsync: [receiver] {message}")
    }

    /// Queues a non-fatal failure the disk thread reported for a file that
    /// still went on to commit, as `FERROR_XFER`, and records it so the run
    /// ends with code 23.
    fn queue_xfer_failure(
        &mut self,
        failure: (PathBuf, String),
        meta_errors: &mut Vec<(PathBuf, String)>,
    ) {
        self.events.push(PeerEvent::Message(
            MessageCode::ErrorXfer,
            Self::metadata_failure(&failure.1).into_bytes(),
        ));
        meta_errors.push(failure);
    }

    /// Queues a failed trim of the preallocated overestimate as `FERROR_XFER`
    /// (`receiver.c:668-671`), which also ends the run with code 23. The disk
    /// thread already built the full `rsyserr` line.
    fn queue_receive_notices(
        &mut self,
        result: &mut CommitResult,
        meta_errors: &mut Vec<(PathBuf, String)>,
    ) {
        if let Some(failure) = result.truncate_error.take() {
            self.events.push(PeerEvent::Message(
                MessageCode::ErrorXfer,
                failure.1.clone().into_bytes(),
            ));
            meta_errors.push(failure);
        }
    }

    /// Queues the per-file diagnostics of the result just taken, ahead of
    /// anything queued for that result.
    ///
    /// The disk thread sends a file's diagnostics before its result, so once
    /// that result is taken they are all visible here. A diagnostic stamped for
    /// a later result is held back until that result is taken, so each line
    /// sits between the previous file's lines and its own. When nothing was
    /// sent this is one `try_recv` on an empty queue.
    fn queue_file_diagnostics(&mut self) {
        let file = self.results_taken;
        self.results_taken += 1;
        while let Some(diagnostic) = self
            .held_diagnostic
            .take()
            .or_else(|| self.diagnostic_rx.try_recv().ok())
        {
            if diagnostic.file != file {
                self.held_diagnostic = Some(diagnostic);
                return;
            }
            self.events
                .push(PeerEvent::Message(diagnostic.code, diagnostic.line));
        }
    }

    /// Returns a reference to the channel sender for `FileMessage` items.
    ///
    /// Pass this to [`crate::transfer_ops::process_file_response_streaming`].
    #[inline]
    pub fn file_sender(&self) -> &spsc::Sender<FileMessage> {
        &self.file_tx
    }

    /// Returns a reference to the buffer return receiver.
    ///
    /// Pass this to [`crate::transfer_ops::process_file_response_streaming`]
    /// so it can reuse buffers returned by the disk thread.
    #[inline]
    pub fn buf_return_rx(&self) -> &spsc::Receiver<Vec<u8>> {
        &self.buf_return_rx
    }

    /// Increments the pending-commit counter and records the expected checksum
    /// for deferred verification.
    ///
    /// Call this after `process_file_response_streaming` successfully returns
    /// (meaning it sent `Commit` through the channel).
    pub fn note_commit_sent(
        &mut self,
        expected_checksum: [u8; ChecksumVerifier::MAX_DIGEST_LEN],
        checksum_len: usize,
        file_path: PathBuf,
        flist_name: PathBuf,
        file_index: usize,
        is_inplace: bool,
    ) {
        self.pending_commits += 1;
        self.expected_checksums.push_back(PendingChecksum {
            expected: expected_checksum,
            len: checksum_len,
            file_path,
            flist_name,
            file_index,
            is_inplace,
        });
    }

    /// Decides whether a failed commit skips one file or stops the whole run,
    /// and records the per-file diagnostic when it skips.
    ///
    /// Returns `None` when the file was skipped and the transfer may continue,
    /// or `Some(error)` for the caller to propagate.
    ///
    /// Upstream answers commit failures by the operation that failed, never by
    /// the errno - see [`CommitDisposition`]:
    ///
    /// - a failed temp create, in-place open or rename into place is per-file.
    ///   `receiver.c:465-468`, `receiver.c:1242-1261` and `rsync.c:918-927`
    ///   report it as `FERROR_XFER` and `recv_files()` moves to the next file,
    ///   so the run ends at `RERR_PARTIAL` (23).
    /// - a failed backup is fatal. `finish_transfer()` answers
    ///   `!make_backup(fname, False)` with `exit_cleanup(RERR_FILEIO)`, which
    ///   does not return. Continuing would let every later file overwrite the
    ///   pre-image its own backup was asked to preserve, so the abort - not the
    ///   exit code - is the data guarantee. The `FERROR` diagnostic
    ///   `make_backup()` already printed is kept, matching upstream's two-line
    ///   output (the per-file reason, then the fatal exit line).
    /// - a failed `close()` of the received file is fatal for the same reason
    ///   and with the same exit: `receiver.c:1296-1300` reports
    ///   `close failed on %s` and calls `exit_cleanup(RERR_FILEIO)`.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/rsync.c:897-900` - `finish_transfer()`:
    ///   `if (!ok) exit_cleanup(RERR_FILEIO);`
    /// - `rsync-3.5.2/cleanup.c:103` - `_exit_cleanup()` is `NORETURN`.
    /// - `rsync-3.5.2/cleanup.c:113-117` - the first code in wins, and
    ///   `cleanup.c:210-218` only reaches for `RERR_PARTIAL` when no code has
    ///   been claimed, so `RERR_FILEIO` (11) outranks the 23 the accumulated
    ///   `got_xfer_error` would otherwise produce.
    /// - `rsync-3.5.2/receiver.c:465-468` - the contrasting per-file `mkstemp`
    ///   failure that does continue.
    fn absorb_commit_error(
        &mut self,
        error: io::Error,
        meta_errors: &mut Vec<(PathBuf, String)>,
    ) -> Option<io::Error> {
        let pending = self.expected_checksums.pop_front();
        let path = pending.map(|p| p.file_path).unwrap_or_default();
        match CommitDisposition::of(&error) {
            CommitDisposition::SkipFile => {
                // FERROR_XFER, not FINFO: the peer's rwrite() sets
                // got_xfer_error, so the run exits 23 (RERR_PARTIAL).
                self.queue_commit_failure(MessageCode::ErrorXfer, &path, &error);
                meta_errors.push((path, error.to_string()));
                self.skipped_file_count += 1;
                None
            }
            CommitDisposition::Abort(code) => {
                // upstream: fileio.c:307-310 - an in-place skip whose lseek
                // failed prints its own line before the write-failed one.
                if let Some((crate::temp_guard::CommitOp::Write, _)) =
                    crate::temp_guard::commit_op_failure(&error)
                    && let Some(offset) = crate::temp_guard::commit_op_offset(&error)
                {
                    self.events.push(PeerEvent::Message(
                        MessageCode::ErrorXfer,
                        format!(
                            "rsync: [receiver] lseek returned -1, not {offset}: {}",
                            logging::upstream_errno_text(&error)
                        )
                        .into_bytes(),
                    ));
                }
                self.queue_commit_failure(code, &path, &error);
                Some(error)
            }
            CommitDisposition::Discard => {
                // Plain FERROR: the peer prints the line without setting
                // got_xfer_error, so the file is dropped and the exit code is
                // left alone (receiver.c:1319-1325).
                self.queue_commit_failure(MessageCode::Error, &path, &error);
                None
            }
            CommitDisposition::Propagate => Some(error),
        }
    }

    /// Queues the diagnostic for a failed commit, when upstream prints one.
    fn queue_commit_failure(
        &mut self,
        code: MessageCode,
        dest: &std::path::Path,
        error: &io::Error,
    ) {
        if let Some(message) = self.commit_failure(dest, error) {
            self.events
                .push(PeerEvent::Message(code, message.into_bytes()));
        }
    }

    /// Non-blockingly drains all available commit results.
    ///
    /// Returns accumulated (bytes_written, metadata_errors).
    /// Permission-denied errors from the disk thread are treated as recoverable
    /// per-file errors - logged and added to `meta_errors` rather than aborting
    /// the transfer. A failed backup and every other disk error are propagated;
    /// see `absorb_commit_error` for the split.
    /// Verifies per-file checksums when the disk thread returns a computed digest.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1242-1260` - `recv_files()` reports the open failure and continues
    pub fn drain_ready_results(&mut self) -> io::Result<(u64, Vec<(PathBuf, String)>)> {
        let mut bytes = 0u64;
        let mut meta_errors = Vec::new();

        loop {
            let next = self.result_rx.try_recv();
            if next.is_ok() {
                self.queue_file_diagnostics();
            }
            match next {
                Ok(Ok(mut result)) => {
                    // upstream: receiver.c:668-671 - the ftruncate line comes
                    // before the verify (receiver.c:677) and finish_transfer().
                    self.queue_receive_notices(&mut result, &mut meta_errors);
                    self.queue_backup_notice(&result);
                    self.verify_checksum(&result)?;
                    bytes += result.bytes_written;
                    self.record_touched_blocks(result.touched_blocks_4k);
                    if let Some(err) = result.metadata_error {
                        self.queue_xfer_failure(err, &mut meta_errors);
                    }
                    self.pending_commits = self.pending_commits.saturating_sub(1);
                }
                Ok(Err(e)) => {
                    self.pending_commits = self.pending_commits.saturating_sub(1);
                    if let Some(err) = self.absorb_commit_error(e, &mut meta_errors) {
                        return Err(err);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.pending_commits > 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "disk commit thread disconnected with pending commits",
                        ));
                    }
                    break;
                }
            }
        }

        Ok((bytes, meta_errors))
    }

    /// Blocks until all pending commits have been collected.
    ///
    /// Returns accumulated (bytes_written, metadata_errors).
    /// Permission-denied errors from the disk thread are treated as recoverable
    /// per-file errors - logged and added to `meta_errors` rather than aborting
    /// the transfer. A failed backup and every other disk error are propagated;
    /// see `absorb_commit_error` for the split.
    /// Verifies per-file checksums when the disk thread returns a computed digest.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1242-1260` - `recv_files()` reports the open failure and continues
    pub fn drain_all_results(&mut self) -> io::Result<(u64, Vec<(PathBuf, String)>)> {
        let mut bytes = 0u64;
        let mut meta_errors = Vec::new();

        while self.pending_commits > 0 {
            let next = self.result_rx.recv();
            if next.is_ok() {
                self.queue_file_diagnostics();
            }
            match next {
                Ok(Ok(mut result)) => {
                    // upstream: receiver.c:668-671 - the ftruncate line comes
                    // before the verify (receiver.c:677) and finish_transfer().
                    self.queue_receive_notices(&mut result, &mut meta_errors);
                    self.queue_backup_notice(&result);
                    self.verify_checksum(&result)?;
                    bytes += result.bytes_written;
                    self.record_touched_blocks(result.touched_blocks_4k);
                    if let Some(err) = result.metadata_error {
                        self.queue_xfer_failure(err, &mut meta_errors);
                    }
                    self.pending_commits -= 1;
                }
                Ok(Err(e)) => {
                    self.pending_commits -= 1;
                    if let Some(err) = self.absorb_commit_error(e, &mut meta_errors) {
                        return Err(err);
                    }
                }
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "disk commit thread disconnected with pending commits",
                    ));
                }
            }
        }

        Ok((bytes, meta_errors))
    }

    /// Adds a committed file's touched blocks, saturating at `INT64_MAX` like
    /// upstream's `int64` counter (fileio.c:236-237).
    fn record_touched_blocks(&mut self, blocks: u64) {
        self.touched_blocks_4k = self
            .touched_blocks_4k
            .saturating_add(blocks)
            .min(i64::MAX as u64);
    }

    /// Returns the distinct 4 KiB logical blocks written by every commit
    /// collected so far. upstream: fileio.c:218-243.
    pub fn touched_blocks_4k(&self) -> u64 {
        self.touched_blocks_4k
    }

    /// Returns the number of files skipped because their output could not be
    /// opened or renamed into place.
    ///
    /// Each skip is an `FERROR_XFER`, which maps to exit code 23 (`RERR_PARTIAL`).
    pub fn skipped_file_count(&self) -> u32 {
        self.skipped_file_count
    }

    /// Verifies a commit result's computed checksum against the expected value.
    ///
    /// Pops the next expected checksum from the FIFO queue (files are processed
    /// in submission order).
    ///
    /// When `redo_enabled` is true (phase 1), checksum mismatches queue the file
    /// index into `redo_indices` and log a warning - mirroring upstream
    /// `receiver.c:1372-1376` which sends `MSG_REDO` and continues.
    ///
    /// When `redo_enabled` is false (phase 2), checksum mismatches are logged
    /// as errors but do not abort the transfer - mirroring upstream
    /// `receiver.c:1349-1371` where `redoing=1` uses `FERROR_XFER`.
    fn verify_checksum(&mut self, result: &CommitResult) -> io::Result<()> {
        let pending = match self.expected_checksums.pop_front() {
            Some(p) => p,
            None => return Ok(()),
        };

        if let Some(ref computed) = result.computed_checksum
            && (computed.len != pending.len
                || computed.bytes[..computed.len] != pending.expected[..pending.len])
        {
            self.events.extend(
                verification_failure_report(
                    &pending.flist_name,
                    &self.partial_mode,
                    pending.is_inplace,
                    !self.redo_enabled,
                    self.verify_report,
                )
                .into_iter()
                .map(|(code, text)| PeerEvent::Message(code, text.into_bytes())),
            );
            if self.redo_enabled {
                // upstream: receiver.c:1375 - `send_msg_int(MSG_REDO,
                // ndx)` sits OUTSIDE the emit `if`, so a suppressed
                // diagnostic never costs the retry that corrects the file.
                self.redo_indices.push(pending.file_index);
            }
            // In phase 2, upstream logs the error but continues the transfer.
            return Ok(());
        }

        // upstream: receiver.c:1325-1344 - a file staged by --delay-updates is
        // `recv_ok == 2`, which sends nothing yet. Its MSG_SUCCESS waits for
        // handle_delayed_updates() to rename it into place (receiver.c:723-733);
        // confirming it now would let the sender unlink a source whose only
        // copy is still in the partial dir, and lose it if that rename fails.
        if let Some(ref staged) = result.delayed_path {
            self.delayed_updates.push(DelayedUpdate {
                staging: staged.clone(),
                final_path: pending.file_path,
                file_index: pending.file_index,
            });
            return Ok(());
        }
        // upstream: receiver.c:1345-1347 - the file committed cleanly
        // (finish_transfer succeeded and any wire checksum verified), i.e.
        // `recv_ok == 1`. Record it as a confirmed success so the receiver can
        // emit MSG_SUCCESS(ndx) to the sender, which drives the deferred
        // --remove-source-files unlink of the confirmed source.
        self.events.push(PeerEvent::Success(pending.file_index));
        Ok(())
    }

    /// Queues the upstream `INFO_GTE(BACKUP, 1)` line for a successful
    /// `--backup` rename produced by the disk thread, in its file's place
    /// among the other per-file outcomes.
    ///
    /// upstream: backup.c:433 - `rprintf(FINFO, "backed up %s to %s\n",
    /// fname, buf)` on the `success:` label of `make_backup()`.
    fn queue_backup_notice(&mut self, result: &CommitResult) {
        if let Some(ref notice) = result.backup_notice
            && logging::info_gte(logging::InfoFlag::Backup, 1)
        {
            self.events.push(PeerEvent::Message(
                MessageCode::Info,
                format!(
                    "backed up {} to {}",
                    notice.original.display(),
                    notice.backup.display()
                )
                .into_bytes(),
            ));
        }
    }

    /// Returns and clears the accumulated delayed update entries.
    ///
    /// The receiver calls this at the phase 2 boundary and renames each file
    /// from its staging location to the final destination.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:875`: `handle_delayed_updates()` at phase 2
    pub fn take_delayed_updates(&mut self) -> Vec<DelayedUpdate> {
        std::mem::take(&mut self.delayed_updates)
    }

    /// Drains the per-file outcomes queued since the last call, in production
    /// order.
    ///
    /// Call this after `drain_ready_results` / `drain_all_results`. A
    /// `Success` becomes `MSG_SUCCESS(ndx)` when `--remove-source-files` is
    /// active and is discarded otherwise, so the queue stays bounded either
    /// way. A `Message` goes to the sink `rwrite()` selects.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1345-1347`: `send_msg_success(fname, ndx)` on `recv_ok == 1`.
    /// - `receiver.c:1349-1376`: the failed-verification report for that file.
    /// - `io.c:1831-1846`: sender-side `MSG_SUCCESS` handler -> `successful_send`.
    pub fn drain_peer_events(&mut self) -> Vec<PeerEvent> {
        std::mem::take(&mut self.events)
    }

    /// Returns the list of file indices that need redo (failed checksum in phase 1).
    ///
    /// After calling this, the redo list is empty and `redo_enabled` is set to
    /// `false` so that subsequent checksum failures in phase 2 are hard-logged.
    pub fn take_redo_indices(&mut self) -> Vec<usize> {
        self.redo_enabled = false;
        std::mem::take(&mut self.redo_indices)
    }

    /// Returns the number of files queued for redo.
    pub fn redo_count(&self) -> usize {
        self.redo_indices.len()
    }

    /// Sends `Shutdown` and joins the disk thread.
    ///
    /// Implicitly drains remaining results. Returns the final accumulated
    /// (bytes_written, metadata_errors).
    pub fn shutdown(mut self) -> io::Result<(u64, Vec<(PathBuf, String)>)> {
        let result = self.drain_all_results();

        // Send shutdown - ignore error (thread may have already exited).
        let _ = self.file_tx.send(FileMessage::Shutdown);

        if let Some(handle) = self.disk_thread.take() {
            let _ = handle.join();
        }

        result
    }
}

/// Renders upstream's `keep_backup failed` diagnostic, naming both operands of
/// the failing move when the raising site attached the second one.
///
/// The two receiver paths that can fail a backup - the commit path and the
/// non-regular obstacle path - print the same upstream format string, so they
/// share this one owner rather than keeping a copy each.
///
/// `full_fname` supplies the first pair of quotes and the format string the
/// second; a failure raised before a destination was chosen has only the one
/// operand to name, so it renders without the arrow.
///
/// upstream: `rsync-3.5.2/backup.c:402-403` - `rsyserr(FERROR, errno,
/// "keep_backup failed: %s -> \"%s\"", full_fname(fname), buf)`.
pub(crate) fn keep_backup_failed_line(name: &str, error: &io::Error, reason: &str) -> String {
    // `Backup` always renders a line; only `BackupDir` is silent.
    crate::temp_guard::CommitOp::Backup
        .failure_line(
            name,
            crate::temp_guard::commit_op_destination(error),
            reason,
            None,
        )
        .unwrap_or_default()
}

#[cfg(test)]
impl PipelinedReceiver {
    /// Drains only the queued diagnostics, leaving confirmations queued.
    pub fn drain_warnings(&mut self) -> Vec<(MessageCode, String)> {
        self.drain_warning_bytes()
            .into_iter()
            .map(|(code, line)| (code, String::from_utf8_lossy(&line).into_owned()))
            .collect()
    }

    /// Drains only the queued diagnostics as the bytes the peer receives.
    pub fn drain_warning_bytes(&mut self) -> Vec<(MessageCode, Vec<u8>)> {
        let mut warnings = Vec::new();
        self.events.retain(|event| match event {
            PeerEvent::Message(code, text) => {
                warnings.push((*code, text.clone()));
                false
            }
            PeerEvent::Success(_) => true,
        });
        warnings
    }

    /// Drains only the queued confirmations, leaving diagnostics queued.
    pub fn drain_new_success_indices(&mut self) -> Vec<usize> {
        let mut confirmed = Vec::new();
        self.events.retain(|event| match event {
            PeerEvent::Success(index) => {
                confirmed.push(*index);
                false
            }
            PeerEvent::Message(..) => true,
        });
        confirmed
    }
}

impl Drop for PipelinedReceiver {
    fn drop(&mut self) {
        // Best-effort shutdown: send Shutdown and join.
        let _ = self.file_tx.send(FileMessage::Shutdown);
        if let Some(handle) = self.disk_thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds the config a `--delay-updates` receiver actually runs with.
    ///
    /// `--delay-updates` always stages through a partial directory: upstream
    /// substitutes the implicit `.~tmp~` when the operator named none
    /// (options.c:2572-2573), and oc mirrors that where the receiver derives
    /// its `PartialMode`. A `delay_updates` config carrying no partial mode is
    /// a state the production path cannot produce.
    fn delay_updates_config() -> DiskCommitConfig {
        DiskCommitConfig {
            delay_updates: true,
            partial_mode: PartialMode::PartialDir(std::path::PathBuf::from(
                crate::disk_commit::DELAY_UPDATES_PARTIAL_DIR,
            )),
            ..DiskCommitConfig::default()
        }
    }
    use crate::pipeline::messages::BeginMessage;

    #[test]
    fn spawn_and_shutdown() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let (bytes, errors) = pr.shutdown().unwrap();
        assert_eq!(bytes, 0);
        assert!(errors.is_empty());
    }

    #[test]
    fn write_file_through_mediator() {
        let dir = test_support::create_tempdir();
        let file_path = dir.path().join("test.dat");

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        pr.file_sender()
            .send(FileMessage::Begin(Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 100,
                file_entry_index: 0,
                checksum_verifier: None,
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: None,
                log_name: None,
            })))
            .unwrap();

        pr.file_sender()
            .send(FileMessage::Chunk(b"test data".to_vec()))
            .unwrap();

        pr.file_sender()
            .send(FileMessage::Commit {
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        let (bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(bytes, 9);
        assert!(errors.is_empty());

        assert_eq!(std::fs::read(&file_path).unwrap(), b"test data");

        let (extra_bytes, _) = pr.shutdown().unwrap();
        assert_eq!(extra_bytes, 0);
    }

    #[test]
    fn drain_ready_returns_empty_when_nothing_pending() {
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let (bytes, errors) = pr.drain_ready_results().unwrap();
        assert_eq!(bytes, 0);
        assert!(errors.is_empty());
        drop(pr);
    }

    #[test]
    fn drop_cleans_up_thread() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        drop(pr); // Should not hang or panic.
    }

    #[test]
    fn redo_initially_empty() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        assert_eq!(pr.redo_count(), 0);
        drop(pr);
    }

    #[test]
    fn take_redo_indices_disables_redo() {
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        assert!(pr.redo_enabled);
        let indices = pr.take_redo_indices();
        assert!(indices.is_empty());
        assert!(!pr.redo_enabled);
        drop(pr);
    }

    #[test]
    fn checksum_mismatch_queues_redo_in_phase1() {
        use crate::pipeline::messages::ComputedChecksum;

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        // Simulate a committed file with a mismatching checksum.
        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;

        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            file_path: PathBuf::from("/dest/file.txt"),
            flist_name: PathBuf::from("file.txt"),
            file_index: 7,
            is_inplace: false,
        });

        // Create a CommitResult with a different computed checksum.
        let mut computed_bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        computed_bytes[0] = 0xBB;
        let result = CommitResult {
            bytes_written: 100,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: computed_bytes,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        };

        // In phase 1 (redo_enabled=true), this should NOT return an error.
        pr.verify_checksum(&result).unwrap();

        // The file should be queued for redo.
        assert_eq!(pr.redo_count(), 1);
        let indices = pr.take_redo_indices();
        assert_eq!(indices, vec![7]);

        // After take_redo_indices, redo is disabled (phase 2).
        assert!(!pr.redo_enabled);
        assert_eq!(pr.redo_count(), 0);

        drop(pr);
    }

    #[test]
    fn checksum_mismatch_logs_error_in_phase2() {
        use crate::pipeline::messages::ComputedChecksum;

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        // Move to phase 2.
        let _ = pr.take_redo_indices();
        assert!(!pr.redo_enabled);

        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;

        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            file_path: PathBuf::from("/dest/file2.txt"),
            flist_name: PathBuf::from("file2.txt"),
            file_index: 3,
            is_inplace: false,
        });

        let mut computed_bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        computed_bytes[0] = 0xCC;
        let result = CommitResult {
            bytes_written: 200,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: computed_bytes,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        };

        // In phase 2, mismatch should still return Ok (error is logged, not fatal).
        pr.verify_checksum(&result).unwrap();

        // No redo queued in phase 2.
        assert_eq!(pr.redo_count(), 0);

        drop(pr);
    }

    #[test]
    fn checksum_match_does_not_queue_redo() {
        use crate::pipeline::messages::ComputedChecksum;

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;
        expected[1] = 0xBB;

        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            file_path: PathBuf::from("/dest/ok.txt"),
            flist_name: PathBuf::from("ok.txt"),
            file_index: 5,
            is_inplace: false,
        });

        // Same checksum - should succeed without redo.
        let result = CommitResult {
            bytes_written: 50,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: expected,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        };

        pr.verify_checksum(&result).unwrap();
        assert_eq!(pr.redo_count(), 0);

        drop(pr);
    }

    /// A cleanly committed file is recorded for `MSG_SUCCESS` emission, and only
    /// once, so the sender is told to unlink the source exactly one time.
    ///
    /// This is the receiver half of the `--remove-source-files` crash-safety
    /// contract: a `Success` event is queued only inside `verify_checksum`
    /// while draining a post-rename `CommitResult`, so recording an index here
    /// means the file has durably landed at the destination. A refactor that
    /// confirmed a source before the commit completed - the data-loss bug this
    /// mechanism prevents - would have to add a second producer, which this test
    /// would expose as an out-of-band success.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1345-1347` - `send_msg_success(fname, ndx)` on `recv_ok == 1`.
    #[test]
    fn clean_commit_records_msg_success_once() {
        use crate::pipeline::messages::ComputedChecksum;

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;
        expected[1] = 0xBB;

        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            file_path: PathBuf::from("/dest/ok.txt"),
            flist_name: PathBuf::from("ok.txt"),
            file_index: 9,
            is_inplace: false,
        });

        // A matching checksum on a committed (post-rename) result confirms the file.
        let result = CommitResult {
            bytes_written: 64,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: expected,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        };

        pr.verify_checksum(&result).unwrap();

        // The confirmed index is queued so the caller emits MSG_SUCCESS(ndx).
        assert_eq!(
            pr.drain_new_success_indices(),
            vec![9],
            "a durably committed file must be confirmed for MSG_SUCCESS"
        );
        // Draining clears it, so the sender is never told to unlink twice.
        assert!(
            pr.drain_new_success_indices().is_empty(),
            "a confirmation must not be replayed on a second drain"
        );

        drop(pr);
    }

    /// A file that fails checksum verification (a would-be-corrupt commit that is
    /// discarded and queued for redo) must NOT be confirmed, so no `MSG_SUCCESS`
    /// reaches the sender and it keeps the source for the retry.
    ///
    /// This is the receiver-side guard against data loss on a failed commit: the
    /// mismatch branch of `verify_checksum` returns before the
    /// `Success` push, so an interrupted or corrupt transfer never
    /// tells the sender its source landed safely. Without this assertion a
    /// refactor could push the success before the checksum check and silently
    /// re-introduce the inline-unlink data-loss bug.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1349-1378` - checksum failure discards the update and redoes it.
    /// - `receiver.c:1345-1347` - `send_msg_success` runs only on `recv_ok == 1`.
    #[test]
    fn checksum_mismatch_withholds_msg_success() {
        use crate::pipeline::messages::ComputedChecksum;

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;

        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            file_path: PathBuf::from("/dest/corrupt.txt"),
            flist_name: PathBuf::from("corrupt.txt"),
            file_index: 4,
            is_inplace: false,
        });

        // A different computed checksum: the update is discarded and queued for redo.
        let mut computed_bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        computed_bytes[0] = 0xBB;
        let result = CommitResult {
            bytes_written: 100,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: computed_bytes,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        };

        pr.verify_checksum(&result).unwrap();

        // The file is redone, not confirmed: the sender receives no MSG_SUCCESS
        // and therefore never unlinks the source of a discarded update.
        assert_eq!(pr.redo_count(), 1, "a failed verification queues a redo");
        assert!(
            pr.drain_new_success_indices().is_empty(),
            "a discarded update must never confirm a source removal"
        );

        drop(pr);
    }

    /// A backed-up clean file, a failed verification and another clean file
    /// must reach the peer in that order. Queuing confirmations apart from
    /// diagnostics sent every `MSG_SUCCESS` of a drain ahead of the warning
    /// between them, and a live backup notice jumped ahead of both.
    /// upstream: receiver.c:1345-1376 reports each file before the next;
    /// backup.c:433 prints the notice from that file's finish_transfer().
    #[test]
    fn peer_events_keep_file_order_across_success_and_warning() {
        use crate::pipeline::messages::{BackupNotice, ComputedChecksum};

        let context = logging::LogContext::new();
        let _session = logging::enter(std::sync::Arc::clone(&context));
        // upstream: receiver.c:1351 prints the FWARNING form only at NAME >= 1.
        logging::apply_info_flag("backup1").unwrap();
        logging::apply_info_flag("name1").unwrap();
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let mut good = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        good[0] = 0xAA;
        let mut bad = good;
        bad[0] = 0xBB;
        for (index, name, computed) in [(1, "one", good), (2, "two", bad), (3, "three", good)] {
            pr.expected_checksums.push_back(PendingChecksum {
                expected: good,
                len: 4,
                file_path: PathBuf::from(format!("/dest/{name}")),
                flist_name: PathBuf::from(name),
                file_index: index,
                is_inplace: false,
            });
            let result = CommitResult {
                bytes_written: 4,
                touched_blocks_4k: 0,
                file_entry_index: index,
                truncate_error: None,
                metadata_error: None,
                computed_checksum: Some(ComputedChecksum {
                    bytes: computed,
                    len: 4,
                }),
                delayed_path: None,
                backup_notice: (index == 1).then(|| BackupNotice {
                    original: PathBuf::from(name),
                    backup: PathBuf::from("one~"),
                }),
            };
            pr.queue_backup_notice(&result);
            pr.verify_checksum(&result).unwrap();
        }

        let events = pr.drain_peer_events();
        assert!(
            matches!(
                events.as_slice(),
                [
                    PeerEvent::Message(MessageCode::Info, notice),
                    PeerEvent::Success(1),
                    PeerEvent::Message(_, warning),
                    PeerEvent::Success(3),
                ] if notice == b"backed up one to one~"
                    && String::from_utf8_lossy(warning).contains("two")
            ),
            "{events:?}"
        );
        assert!(pr.drain_peer_events().is_empty(), "a drain is not replayed");
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_on_output_is_recoverable() {
        use std::os::unix::fs::PermissionsExt;

        // Check if running as root via /proc or whoami fallback.
        // Root bypasses permission checks so the test would be meaningless.
        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }

        let dir = test_support::create_tempdir();
        // Create a read-only directory so file creation inside fails
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o555)).unwrap();

        let file_path = readonly_dir.join("test.dat");
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        // Send a file destined for the read-only directory
        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 9,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"test data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();

        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        // Should NOT return an error - permission denied is recoverable
        let (bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(bytes, 0, "no bytes written for failed file");
        assert_eq!(errors.len(), 1, "one error recorded");
        assert!(
            errors[0].1.contains("ermission denied") || errors[0].1.contains("EACCES"),
            "error should mention permission denied: {}",
            errors[0].1
        );
        assert_eq!(pr.skipped_file_count(), 1);

        // Restore permissions for cleanup
        let _ = std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o755));
        drop(pr);
    }

    /// Pipelined-path mirror of #6249's synchronous discard test: a receiver
    /// whose temp-file create fails mid-transfer on a MULTI-CHUNK delta must not
    /// desync the disk-thread result stream. The network thread has already
    /// lifted the whole delta off the wire and enqueued it as `Begin` + several
    /// `Chunk`s + `Commit`; when `open_tmpfile()` fails, the disk thread must
    /// drain those queued messages (the channel analog of upstream
    /// `discard_receive_data`, receiver.c:1015-1022) rather than returning
    /// immediately and mis-parsing the next `Chunk` as a "message without
    /// Begin". The file is marked failed and folded to a per-file partial
    /// (IOERR_GENERAL -> RERR_PARTIAL, exit 23), never a fatal desync (exit 12).
    ///
    /// A MATCH-token delta on the wire becomes basis-copied `Chunk`s on this
    /// channel, so multiple chunks reproduce the exact desync a MATCH delta
    /// would trigger. Before the fix the orphaned `Chunk`/`Commit` messages
    /// produced a spurious second error; a single clean recoverable error here
    /// proves the drain works.
    #[cfg(unix)]
    #[test]
    fn multi_chunk_temp_create_failure_drains_without_desync_exit_23() {
        use crate::generator::io_error_flags::{IOERR_GENERAL, to_exit_code};
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses the read-only dir bit, so the create would succeed.
        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }

        let dir = test_support::create_tempdir();
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o555)).unwrap();

        let file_path = readonly_dir.join("multi.dat");
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        // Drive the non-coalesced path: an explicit Begin followed by several
        // Chunks and a Commit - exactly what the network thread emits for a
        // delta that reduces to multiple (basis-copied) chunks.
        pr.file_sender()
            .send(FileMessage::Begin(Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 9,
                file_entry_index: 0,
                checksum_verifier: None,
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: None,
                log_name: None,
            })))
            .unwrap();
        pr.file_sender()
            .send(FileMessage::Chunk(b"aaa".to_vec()))
            .unwrap();
        pr.file_sender()
            .send(FileMessage::Chunk(b"bbb".to_vec()))
            .unwrap();
        pr.file_sender()
            .send(FileMessage::Chunk(b"ccc".to_vec()))
            .unwrap();
        pr.file_sender()
            .send(FileMessage::Commit {
                expected_checksum: Default::default(),
            })
            .unwrap();

        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        // Exactly ONE recoverable error - no spurious second error from
        // orphaned Chunk/Commit messages, no propagated fatal Err (exit 12).
        let (bytes, errors) = pr
            .drain_all_results()
            .expect("temp-create failure must be recoverable, not a fatal desync");
        assert_eq!(bytes, 0, "no bytes written for the failed file");
        assert_eq!(
            errors.len(),
            1,
            "the drained multi-chunk file yields exactly one per-file error"
        );
        assert_eq!(pr.skipped_file_count(), 1);

        // The failed file sets IOERR_GENERAL, which maps to RERR_PARTIAL (23),
        // matching upstream's FERROR_XFER -> got_xfer_error -> _exit(RERR_PARTIAL).
        assert_eq!(
            to_exit_code(IOERR_GENERAL),
            23,
            "temp-create failure must yield RERR_PARTIAL (exit 23), not fatal (12)"
        );

        // The disk thread survived the drain and processes the next file
        // cleanly - proof the result stream is still aligned.
        let ok_path = dir.path().join("after.dat");
        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: ok_path.clone(),
                    target_size: 4,
                    file_entry_index: 1,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"next".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            ok_path.clone(),
            PathBuf::from(ok_path.file_name().unwrap()),
            1,
            false,
        );
        let (bytes2, errors2) = pr.drain_all_results().unwrap();
        assert_eq!(bytes2, 4, "the following file transfers normally");
        assert!(errors2.is_empty());
        assert_eq!(std::fs::read(&ok_path).unwrap(), b"next");

        let _ = std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o755));
        drop(pr);
    }

    #[test]
    fn permission_error_count_starts_at_zero() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        assert_eq!(pr.skipped_file_count(), 0);
        drop(pr);
    }

    /// A failed output `mkstemp()` must surface as a `MSG_ERROR_XFER` warning,
    /// not `MSG_INFO`. The distinction is load-bearing: the peer's `rwrite()`
    /// The NON-BLOCKING drain must report a failed metadata apply too.
    ///
    /// `drain_ready_results` and `drain_all_results` are two separate copies of
    /// the collection loop, and the transfer driver calls BOTH: the pipelined
    /// receiver polls the non-blocking one every iteration
    /// (`receiver/transfer/pipeline.rs`) and blocks on the other only at the
    /// end of a phase. A diagnostic present in one and absent from the other is
    /// invisible for every file that completes mid-transfer - which is nearly
    /// all of them.
    ///
    /// Its sibling
    /// [`Self::metadata_apply_failure_drains_as_error_xfer_warning`] exercises
    /// only the blocking arm, so the non-blocking emission was deletable with
    /// the suite still green. Two drains, two cells, deliberately not one
    /// parameterised cell: a shared cell that happens to reach one arm is how
    /// that gap arose.
    ///
    /// The loop terminates on `pending_commits`, NOT on having collected a
    /// warning. That is load-bearing: `pending_commits` is decremented by the
    /// drain regardless of whether the emission is present, so removing the
    /// push makes this cell FAIL rather than hang.
    ///
    /// upstream: rsync.c:814-816 `set_file_attrs()`.
    #[cfg(unix)]
    #[test]
    fn metadata_apply_failure_drains_as_error_xfer_warning_when_polled() {
        use std::time::{Duration, Instant};

        let dir = test_support::create_tempdir();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file_path = link.join("payload.dat");

        let mut entry =
            protocol::flist::FileEntry::new_file(PathBuf::from("payload.dat"), 9, 0o640);
        entry.set_mtime(1_000_000_000, 0);

        let config = DiskCommitConfig {
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_permissions(true)
                    .preserve_times(true),
            ),
            ..DiskCommitConfig::default()
        };
        let mut pr = PipelinedReceiver::new(config).unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 9,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: Some(entry),
                    log_name: None,
                }),
                data: b"test data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from("payload.dat"),
            0,
            false,
        );

        // Poll the way the transfer loop does: take whatever the disk thread has
        // finished so far, until it has finished everything.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut errors = Vec::new();
        while pr.pending_commits > 0 {
            assert!(
                Instant::now() < deadline,
                "the disk thread never returned the commit; the non-blocking \
                 drain could not be exercised"
            );
            let (_bytes, drained) = pr.drain_ready_results().unwrap();
            errors.extend(drained);
            std::thread::yield_now();
        }

        assert_eq!(
            errors.len(),
            1,
            "the fixture must actually fail the metadata apply on this arm too"
        );

        let warnings = pr.drain_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the non-blocking drain must queue the diagnostic, not just count it"
        );
        assert_eq!(
            warnings[0].0,
            MessageCode::ErrorXfer,
            "same log code as the blocking arm - one rule, two drains"
        );
        assert!(
            warnings[0].1.starts_with("rsync: [receiver] failed to "),
            "must carry upstream's `failed to ...` wording: {}",
            warnings[0].1
        );
        assert!(
            warnings[0].1.contains("payload.dat"),
            "must name the file it could not apply to: {}",
            warnings[0].1
        );
    }

    /// A metadata apply that fails must be REPORTED, not merely counted.
    ///
    /// Upstream's `set_file_attrs()` never swallows one: every arm calls
    /// `rsyserr(FERROR_XFER, errno, "failed to set ... on %s", ...)` before
    /// giving up (`rsync.c:784` for times, `rsync.c:814-816` for permissions).
    /// The diagnostic is not verbosity-gated, so it prints at a plain `-a`.
    ///
    /// oc collected the failure into `metadata_errors`, which sets
    /// `IOERR_GENERAL` and forces exit 23, and then rendered nothing anywhere -
    /// `stats.metadata_errors` has no consumer outside this crate. The result
    /// was a transfer that exits 23 with an unapplied mode and an empty stderr
    /// even at `-vvv --debug=all`, which is unreportable in the field.
    ///
    /// The fixture is the live shape measured against real rsync 3.5.0: a
    /// destination whose parent is a symlink. `fast_io::secure_chmod_at` walks
    /// the parent with `openat2(RESOLVE_NO_SYMLINKS)` on Linux and a leaf-only
    /// `openat(O_NOFOLLOW|O_DIRECTORY)` elsewhere; both refuse a symlinked
    /// parent (`ELOOP` / `ENOTDIR`), so the apply fails on every Unix without
    /// needing root or a contrived permission bit.
    ///
    /// The data still lands - only the metadata apply fails - which is exactly
    /// the case that used to be invisible.
    ///
    /// upstream: rsync.c:814-816 `set_file_attrs()`; log.c:418 - `FERROR_XFER`
    /// receipt sets `got_xfer_error = 1`, the exit-23 half this pairs with.
    #[cfg(unix)]
    #[test]
    fn metadata_apply_failure_drains_as_error_xfer_warning() {
        let dir = test_support::create_tempdir();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // The parent component is the symlink, so the confined walk refuses it
        // on both the openat2 and the O_NOFOLLOW platform arm.
        let file_path = link.join("payload.dat");

        let mut entry =
            protocol::flist::FileEntry::new_file(PathBuf::from("payload.dat"), 9, 0o640);
        entry.set_mtime(1_000_000_000, 0);

        let config = DiskCommitConfig {
            metadata_opts: Some(
                metadata::MetadataOptions::new()
                    .preserve_permissions(true)
                    .preserve_times(true),
            ),
            ..DiskCommitConfig::default()
        };
        let mut pr = PipelinedReceiver::new(config).unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 9,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: Some(entry),
                    log_name: None,
                }),
                data: b"test data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from("payload.dat"),
            0,
            false,
        );

        let (_bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(
            errors.len(),
            1,
            "the fixture must actually fail the metadata apply, or this test \
             proves nothing"
        );

        let warnings = pr.drain_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "the failed metadata apply must queue exactly one diagnostic"
        );
        assert_eq!(
            warnings[0].0,
            MessageCode::ErrorXfer,
            "upstream reports it on FERROR_XFER, which is what sets \
             got_xfer_error and yields exit 23"
        );
        assert!(
            warnings[0].1.starts_with("rsync: [receiver] failed to "),
            "must carry upstream's `failed to ...` wording: {}",
            warnings[0].1
        );
        assert!(
            warnings[0].1.contains("payload.dat"),
            "must name the file it could not apply to: {}",
            warnings[0].1
        );
    }

    /// What one drain of the commit results returns.
    #[cfg(target_os = "linux")]
    type DrainOutcome = io::Result<(u64, Vec<(PathBuf, String)>)>;

    /// Receives an 11-byte file named `name` that the file list sized at 4 MiB
    /// under `--preallocate`, through either commit path, and returns the
    /// receiver, the destination and the drain's outcome. `arm` runs before
    /// the file is sent, to arm fault seams. `poll` collects through the
    /// non-blocking drain the transfer loop uses, looping on `pending_commits`
    /// so a missing result fails, not hangs.
    #[cfg(target_os = "linux")]
    fn receive_short_preallocated_file(
        name: &std::ffi::OsStr,
        whole_file: bool,
        poll: bool,
        arm: impl FnOnce(),
    ) -> (PipelinedReceiver, tempfile::TempDir, PathBuf, DrainOutcome) {
        let dir = test_support::create_tempdir();
        let file_path = dir.path().join(name);
        let config = DiskCommitConfig {
            preallocate: true,
            ..DiskCommitConfig::default()
        };
        let mut pr = PipelinedReceiver::new(config).unwrap();
        arm();
        send_short_preallocated_file(&mut pr, &file_path, whole_file, 0);

        let outcome = if poll {
            poll_until_collected(&mut pr)
        } else {
            pr.drain_all_results()
        };
        (pr, dir, file_path, outcome)
    }

    /// Sends one 11-byte file at `file_path`, sized at 4 MiB so a reservation
    /// would overshoot, and records its commit as file `index`.
    #[cfg(target_os = "linux")]
    fn send_short_preallocated_file(
        pr: &mut PipelinedReceiver,
        file_path: &std::path::Path,
        whole_file: bool,
        index: usize,
    ) {
        let begin = Box::new(BeginMessage {
            file_path: file_path.to_path_buf(),
            target_size: 4 << 20,
            file_entry_index: index,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        });
        let data = b"hello world".to_vec();
        let messages = if whole_file {
            vec![FileMessage::WholeFile {
                begin,
                data,
                expected_checksum: Default::default(),
            }]
        } else {
            vec![
                FileMessage::Begin(begin),
                FileMessage::Chunk(data),
                FileMessage::Commit {
                    expected_checksum: Default::default(),
                },
            ]
        };
        for message in messages {
            pr.file_sender().send(message).unwrap();
        }
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.to_path_buf(),
            PathBuf::from(file_path.file_name().unwrap()),
            index,
            false,
        );
    }

    /// Collects every pending commit through the non-blocking drain.
    #[cfg(target_os = "linux")]
    fn poll_until_collected(pr: &mut PipelinedReceiver) -> DrainOutcome {
        let (mut bytes, mut errors) = (0, Vec::new());
        while pr.pending_commits > 0 {
            let (drained_bytes, drained) = pr.drain_ready_results()?;
            bytes += drained_bytes;
            errors.extend(drained);
            std::thread::yield_now();
        }
        Ok((bytes, errors))
    }

    /// upstream's `do_fallocate` warning for `path` failing with ENOSPC, as
    /// the bytes the peer receives.
    ///
    /// upstream: receiver.c:495-496 - `rsyserr(FWARNING, errno, "do_fallocate
    /// %s", full_fname(fname))`.
    #[cfg(target_os = "linux")]
    fn fallocate_warning(path: &std::path::Path) -> Vec<u8> {
        use std::os::unix::ffi::OsStrExt;
        [
            b"rsync: [receiver] do_fallocate \"".as_slice(),
            path.as_os_str().as_bytes(),
            b"\": No space left on device (28)",
        ]
        .concat()
    }

    /// A file name that is not UTF-8: `caf\351`, Latin-1 for "cafe" with an
    /// acute accent.
    #[cfg(target_os = "linux")]
    fn non_utf8_name() -> &'static std::ffi::OsStr {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b"caf\xe9.dat")
    }

    /// A failed trim of the overestimate is reported and the file carries on.
    /// Upstream calls `rsyserr(FERROR_XFER, errno, "ftruncate failed on %s",
    /// full_fname(fname))` and nothing more: the file still goes through
    /// verification and `finish_transfer()`, and `FERROR_XFER` sets
    /// `got_xfer_error`, so the run ends with code 23. No filesystem refuses
    /// the trim on demand, so the disk thread's next trim is told to.
    ///
    /// upstream: receiver.c:668-671; log.c:418 - `got_xfer_error = 1`.
    #[cfg(target_os = "linux")]
    fn assert_failed_trim_is_reported_and_the_file_lands(whole_file: bool, poll: bool) {
        use crate::generator::io_error_flags::{IOERR_GENERAL, to_exit_code};

        let (mut pr, _dir, file_path, outcome) = receive_short_preallocated_file(
            std::ffi::OsStr::new("payload.dat"),
            whole_file,
            poll,
            || {
                crate::disk_commit::commit_fault::TRUNCATE.arm(fast_io::errno::EIO);
            },
        );
        let (bytes, errors) = outcome.expect("a failed trim must not stop the file or the run");
        assert_eq!(
            pr.drain_warnings(),
            vec![(
                MessageCode::ErrorXfer,
                format!(
                    "rsync: [receiver] ftruncate failed on \"{}\": Input/output error (5)",
                    file_path.display()
                ),
            )],
            "exactly upstream's line, on FERROR_XFER"
        );
        assert_eq!(bytes, 11);
        assert_eq!(
            std::fs::read(&file_path).unwrap(),
            b"hello world",
            "the file must still be verified and committed"
        );
        assert_eq!(errors.len(), 1, "the failure is a recorded transfer error");
        // A recorded error sets IOERR_GENERAL (receiver/transfer/pipelined.rs),
        // which is RERR_PARTIAL.
        assert_eq!(to_exit_code(IOERR_GENERAL), 23);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_preallocation_trim_on_a_whole_file_is_reported_and_it_lands() {
        assert_failed_trim_is_reported_and_the_file_lands(true, false);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_preallocation_trim_is_reported_when_results_are_polled() {
        assert_failed_trim_is_reported_and_the_file_lands(true, true);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_preallocation_trim_on_a_streamed_file_is_reported_and_it_lands() {
        assert_failed_trim_is_reported_and_the_file_lands(false, false);
    }

    /// upstream: receiver.c:495-496 - a failed `do_fallocate()` is an
    /// `FWARNING` naming the file; the file is received and committed, and
    /// nothing is recorded against the exit code. Nothing was reserved, so
    /// there is no trim either. The line names the file byte for byte, so a
    /// name that is not UTF-8 reaches the peer as 3.5.2 sends it, and it comes
    /// ahead of the file's own outcome through both drains.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_preallocation_warns_and_the_file_lands_without_an_error() {
        for whole_file in [true, false] {
            for poll in [false, true] {
                let (mut pr, _dir, file_path, outcome) =
                    receive_short_preallocated_file(non_utf8_name(), whole_file, poll, || {
                        crate::disk_commit::commit_fault::FALLOCATE.arm(fast_io::errno::ENOSPC);
                    });
                let (bytes, errors) = outcome.expect("a failed reservation must not stop the file");
                assert_eq!(
                    pr.drain_peer_events(),
                    vec![
                        PeerEvent::Message(MessageCode::Warning, fallocate_warning(&file_path)),
                        PeerEvent::Success(0),
                    ],
                    "upstream's line on FWARNING, then the file's success \
                     (whole_file={whole_file}, poll={poll})"
                );
                assert_eq!(bytes, 11);
                assert_eq!(std::fs::read(&file_path).unwrap(), b"hello world");
                assert!(errors.is_empty(), "a warning does not change the exit code");
            }
        }
    }

    /// The `do_fallocate` warning is printed when the reservation fails, so a
    /// fatal failure later in the same file cannot swallow it. Upstream prints
    /// the warning at receiver.c:495-496, then `close failed on` and exits at
    /// receiver.c:1296-1300; both drains keep that order.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_preallocation_warns_before_a_fatal_close_of_the_same_file() {
        for whole_file in [true, false] {
            for poll in [false, true] {
                let (mut pr, _dir, file_path, outcome) =
                    receive_short_preallocated_file(non_utf8_name(), whole_file, poll, || {
                        crate::disk_commit::commit_fault::FALLOCATE.arm(fast_io::errno::ENOSPC);
                        crate::disk_commit::close_fault::arm(fast_io::errno::EIO);
                    });
                let error = outcome.expect_err("a failed close must abort the transfer");
                assert_eq!(crate::error::rerr_for_io_error(&error), 11);
                let lines = pr.drain_warning_bytes();
                let context = format!("whole_file={whole_file}, poll={poll}: {lines:?}");
                assert_eq!(lines.len(), 2, "{context}");
                assert_eq!(
                    lines[0],
                    (MessageCode::Warning, fallocate_warning(&file_path)),
                    "{context}"
                );
                assert_eq!(lines[1].0, MessageCode::Error, "{context}");
                assert!(
                    lines[1]
                        .1
                        .starts_with(b"rsync: [receiver] close failed on "),
                    "{context}"
                );
            }
        }
    }

    /// A file that fails still takes a result position, so the next file's
    /// notice is stamped past it: file 0 cannot create its temp file because
    /// its directory is missing (`mkstemp %s failed`, FERROR_XFER,
    /// receiver.c:466), file 1's reservation fails, and file 0's error line
    /// comes before file 1's warning through both drains.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_file_keeps_the_next_files_notice_after_its_error_line() {
        for whole_file in [true, false] {
            for poll in [false, true] {
                let dir = test_support::create_tempdir();
                let config = DiskCommitConfig {
                    preallocate: true,
                    ..DiskCommitConfig::default()
                };
                let mut pr = PipelinedReceiver::new(config).unwrap();
                crate::disk_commit::commit_fault::FALLOCATE.arm(fast_io::errno::ENOSPC);
                let failing = dir.path().join("missing").join("f0");
                let landing = dir.path().join("f1");
                send_short_preallocated_file(&mut pr, &failing, whole_file, 0);
                send_short_preallocated_file(&mut pr, &landing, whole_file, 1);
                let outcome = if poll {
                    poll_until_collected(&mut pr)
                } else {
                    pr.drain_all_results()
                };
                let context = format!("whole_file={whole_file}, poll={poll}");
                outcome.expect("a skipped file does not stop the transfer");
                let events = pr.drain_peer_events();
                assert_eq!(events.len(), 3, "{context}: {events:?}");
                assert!(
                    matches!(&events[0], PeerEvent::Message(MessageCode::ErrorXfer, line)
                        if line.starts_with(b"rsync: [receiver] mkstemp ")),
                    "{context}: {events:?}"
                );
                assert_eq!(
                    events[1..],
                    [
                        PeerEvent::Message(MessageCode::Warning, fallocate_warning(&landing)),
                        PeerEvent::Success(1),
                    ],
                    "{context}"
                );
                assert_eq!(
                    std::fs::read(&landing).unwrap(),
                    b"hello world",
                    "{context}"
                );
            }
        }
    }

    /// Pins the tightest interleaving behind `diagnostic_capacity`: the result
    /// queue is full, the receiver has taken a result but not yet drained its
    /// notices, and the disk thread sends the next file's notice. At channel
    /// capacity 1 the result queue holds 2, so 4 notices are queued at that
    /// moment and the fourth must still find a free slot.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_notice_sent_while_a_taken_result_awaits_its_drain_does_not_wait() {
        let dir = test_support::create_tempdir();
        let config = DiskCommitConfig {
            preallocate: true,
            ..DiskCommitConfig::default()
        };
        let mut pr = PipelinedReceiver::with_channel_capacity(config, 1).unwrap();
        crate::disk_commit::commit_fault::FALLOCATE.arm_every_call(fast_io::errno::ENOSPC);
        for index in 0..4 {
            let path = dir.path().join(format!("f{index}"));
            send_short_preallocated_file(&mut pr, &path, true, index);
        }
        // Results 0 and 1 fill the result queue; the disk thread parks on
        // result 2 with file 3 waiting in the file queue.
        while pr.result_rx.producer_parks() == 0 {
            std::thread::yield_now();
        }
        // Take result 0 and hold its drain. The disk thread queues result 2,
        // sends notice 3, then parks on result 3 - unless notice 3 parked first.
        let taken = pr.result_rx.try_recv().unwrap().unwrap();
        while pr.diagnostic_rx.producer_parks() == 0 && pr.result_rx.producer_parks() < 2 {
            std::thread::yield_now();
        }
        let notice_parks = pr.diagnostic_rx.producer_parks();

        pr.queue_file_diagnostics();
        pr.verify_checksum(&taken).unwrap();
        pr.pending_commits -= 1;
        pr.drain_all_results().unwrap();
        assert_eq!(notice_parks, 0, "the disk thread waited to send a notice");
    }

    /// A full diagnostics queue would stop the disk thread until the receiver
    /// next takes a result, so the queue is sized to always have room. With
    /// every queue at capacity 1 - below the configured minimum - and every
    /// file's reservation failing, the disk thread never once waits to send a
    /// warning, and each file's warning precedes its own success.
    #[cfg(target_os = "linux")]
    #[test]
    fn diagnostics_never_make_the_disk_thread_wait_at_capacity_one() {
        const FILES: usize = 40;
        let dir = test_support::create_tempdir();
        let config = DiskCommitConfig {
            preallocate: true,
            ..DiskCommitConfig::default()
        };
        let mut pr = PipelinedReceiver::with_channel_capacity(config, 1).unwrap();
        crate::disk_commit::commit_fault::FALLOCATE.arm_every_call(fast_io::errno::ENOSPC);

        let paths: Vec<PathBuf> = (0..FILES)
            .map(|index| dir.path().join(format!("f{index}")))
            .collect();
        for (index, path) in paths.iter().enumerate() {
            send_short_preallocated_file(&mut pr, path, index % 2 == 0, index);
            pr.drain_ready_results().unwrap();
            assert_eq!(
                pr.diagnostic_rx.producer_parks(),
                0,
                "the disk thread waited to send a diagnostic (file {index})"
            );
        }
        poll_until_collected(&mut pr).unwrap();
        assert_eq!(pr.diagnostic_rx.producer_parks(), 0);

        let expected: Vec<PeerEvent> = paths
            .iter()
            .enumerate()
            .flat_map(|(index, path)| {
                [
                    PeerEvent::Message(MessageCode::Warning, fallocate_warning(path)),
                    PeerEvent::Success(index),
                ]
            })
            .collect();
        assert_eq!(pr.drain_peer_events(), expected);
    }

    /// The commit path runs mkstemp, backup, rename and metadata behind one
    /// `Result`, so a `PermissionDenied` from any of them reaches the same
    /// reporting arm. Upstream gives each site its own text - `mkstemp %s
    /// failed` (`rsync-3.5.2/receiver.c:465-466`), `rename %s -> "%s"`
    /// (`rsync-3.5.2/rsync.c:919-921`), `keep_backup failed`
    /// (`rsync-3.5.2/backup.c:402-403`) -
    /// and oc must not label all three `mkstemp`.
    ///
    /// The untagged arm is the one that matters for regressions: an error
    /// raised outside the tagged stages still renders under `mkstemp` with the
    /// DESTINATION name, and that fallback is what made a non-mkstemp failure
    /// read as a temp-create failure in CI.
    #[cfg(unix)]
    #[test]
    fn commit_failure_names_the_operation_that_failed() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let dest = std::path::Path::new("/srv/mod/payload");
        let temp = std::path::Path::new("/srv/mod/.payload.a2dBeL");
        let denied = || io::Error::from_raw_os_error(fast_io::errno::EACCES);

        let mkstemp = pr
            .commit_failure(
                dest,
                &crate::temp_guard::attach_commit_op(
                    crate::temp_guard::CommitOp::Mkstemp,
                    temp,
                    denied(),
                ),
            )
            .expect("mkstemp renders");
        let backup = pr
            .commit_failure(
                dest,
                &crate::temp_guard::attach_commit_op(
                    crate::temp_guard::CommitOp::Backup,
                    dest,
                    denied(),
                ),
            )
            .expect("backup renders");
        let rename = pr
            .commit_failure(
                dest,
                &crate::temp_guard::attach_commit_op(
                    crate::temp_guard::CommitOp::Rename,
                    dest,
                    denied(),
                ),
            )
            .expect("rename renders");
        let untagged = pr
            .commit_failure(dest, &denied())
            .expect("untagged renders");

        assert!(
            mkstemp.contains("mkstemp") && mkstemp.contains(".payload.a2dBeL"),
            "mkstemp keeps upstream's text and names the TEMP file: {mkstemp}"
        );
        assert!(
            backup.contains("keep_backup failed") && !backup.contains("mkstemp"),
            "a backup failure must not be labelled mkstemp: {backup}"
        );
        assert!(
            rename.starts_with("rsync: [receiver] rename \"") && !rename.contains("mkstemp"),
            "a rename failure must not be labelled mkstemp: {rename}"
        );
        assert!(
            untagged.contains("mkstemp") && untagged.contains("payload"),
            "an untagged error keeps the historical fallback: {untagged}"
        );
        for rendered in [&mkstemp, &backup, &rename, &untagged] {
            assert!(
                rendered.ends_with("Permission denied (13)"),
                "every arm renders strerror + errno like rsyserr: {rendered}"
            );
        }
    }

    /// upstream prints BOTH operands of the failing copy: `keep_backup failed:
    /// %s -> "%s"` over `full_fname(fname)` and the backup destination `buf`
    /// (`rsync-3.5.2/backup.c:402-403`). Naming only the pre-image loses the
    /// path the backup was going TO, which is the half that identifies WHERE
    /// the failure happened - under a restricted shell that path is the pinned
    /// `/proc/self/fd/N/...` handle, and without it the message cannot be told
    /// apart from an unrelated failure on the same file.
    ///
    /// The `->` arrow and the quotes around the destination are upstream's own
    /// framing, so they are asserted rather than left to taste.
    #[cfg(unix)]
    #[test]
    fn keep_backup_failure_names_the_backup_destination_it_was_moving_to() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let dest = std::path::Path::new("/srv/mod/payload");
        let backup_dir = std::path::Path::new("/proc/self/fd/5/payload");

        let both = pr
            .commit_failure(
                dest,
                &crate::temp_guard::attach_commit_op_between(
                    crate::temp_guard::CommitOp::Backup,
                    dest,
                    Some(backup_dir),
                    io::Error::from_raw_os_error(fast_io::errno::ENOENT),
                ),
            )
            .expect("both renders");
        assert!(
            both.contains("-> \"/proc/self/fd/5/payload\""),
            "the backup destination must be named, quoted, after the arrow: {both}"
        );
        assert!(
            both.contains("payload") && both.contains("keep_backup failed"),
            "the pre-image operand and upstream's text both survive: {both}"
        );

        // Non-vacuity: a backup failure raised before a destination was chosen
        // still renders, with the one operand it has. Without this companion the
        // assertion above would also pass for an implementation that printed the
        // arrow unconditionally with an empty second operand.
        let one_operand = pr
            .commit_failure(
                dest,
                &crate::temp_guard::attach_commit_op(
                    crate::temp_guard::CommitOp::Backup,
                    dest,
                    io::Error::from_raw_os_error(fast_io::errno::ENOENT),
                ),
            )
            .expect("one_operand renders");
        assert!(
            one_operand.contains("keep_backup failed") && !one_operand.contains("->"),
            "with no destination there is no arrow to print: {one_operand}"
        );
    }

    /// Pins the shared owner directly, not just through `commit_failure`.
    ///
    /// Two receiver paths can fail a backup - the commit path and the
    /// non-regular obstacle path (`receiver::directory::obstacle`) - and both
    /// build their line here. Asserting on the owner keeps the contract stated
    /// once, so the obstacle path cannot drift into printing one operand again
    /// without this failing.
    #[cfg(unix)]
    #[test]
    fn the_shared_keep_backup_line_names_both_operands() {
        let backup = std::path::Path::new("/backup/authorized_keys");
        let tagged = crate::temp_guard::attach_commit_op_between(
            crate::temp_guard::CommitOp::Backup,
            std::path::Path::new("./authorized_keys"),
            Some(backup),
            io::Error::from_raw_os_error(fast_io::errno::ENOENT),
        );
        assert_eq!(
            keep_backup_failed_line(
                "./authorized_keys",
                &tagged,
                "No such file or directory (2)"
            ),
            "rsync: [receiver] keep_backup failed: ./authorized_keys -> \
             \"/backup/authorized_keys\": No such file or directory (2)"
        );

        // Non-vacuity: without a destination there is no arrow, so the
        // assertion above cannot be satisfied by emitting the arrow always.
        let untagged = crate::temp_guard::attach_commit_op(
            crate::temp_guard::CommitOp::Backup,
            std::path::Path::new("./authorized_keys"),
            io::Error::from_raw_os_error(fast_io::errno::ENOENT),
        );
        assert_eq!(
            keep_backup_failed_line(
                "./authorized_keys",
                &untagged,
                "No such file or directory (2)"
            ),
            "rsync: [receiver] keep_backup failed: ./authorized_keys: No such file or directory (2)"
        );
    }

    /// The errno must come from the error, not from a literal. A hardcoded
    /// `(13)` renders every failure as `Permission denied` regardless of what
    /// actually happened, which is why the CI line could not be trusted to
    /// describe its own cause.
    #[cfg(unix)]
    #[test]
    fn commit_failure_reports_the_real_errno() {
        let pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let dest = std::path::Path::new("/srv/mod/payload");
        let rendered = pr
            .commit_failure(dest, &io::Error::from_raw_os_error(fast_io::errno::EPERM))
            .expect("an untagged error renders");
        assert!(
            rendered.ends_with("(1)"),
            "EPERM must render as (1), not the EACCES literal: {rendered}"
        );
        assert!(
            !rendered.contains("(13)"),
            "the errno must not be hardcoded: {rendered}"
        );
    }

    /// Wiring proof for the rename stage: the tag has to be attached by the
    /// real commit path, not merely spellable in a unit test.
    ///
    /// A writable `--temp-dir` with a read-only destination directory lets
    /// mkstemp SUCCEED and the rename onto the destination fail `EACCES`,
    /// which is the one shape that separates the two stages end to end.
    #[cfg(unix)]
    #[test]
    fn a_failed_rename_is_reported_as_a_rename_not_a_mkstemp() {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses the read-only dir bit, so the rename would succeed.
        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }
        let dir = test_support::create_tempdir();
        let temp_dir = dir.path().join("tmp");
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir(&temp_dir).unwrap();
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o555)).unwrap();
        let file_path = readonly_dir.join("payload.dat");

        let config = DiskCommitConfig {
            temp_dir: Some(temp_dir.clone()),
            dest_dir: Some(dir.path().to_path_buf()),
            ..DiskCommitConfig::default()
        };
        let mut pr = PipelinedReceiver::new(config).unwrap();
        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 9,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"test data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );
        let (_bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(errors.len(), 1, "one recoverable per-file error");
        let warnings = pr.drain_warnings();
        assert_eq!(
            warnings.len(),
            1,
            "one warning queued for the failed rename"
        );
        // upstream: rsync.c:919-921 names the temp file, then the target
        // relative to the destination root.
        let line = &warnings[0].1;
        let temp_prefix = format!(
            "rsync: [receiver] rename \"{}/payload.dat.",
            temp_dir.display()
        );
        assert!(
            line.starts_with(&temp_prefix),
            "the temp file is the first operand: {line}"
        );
        assert!(
            line.ends_with("\" -> \"readonly/payload.dat\": Permission denied (13)"),
            "the destination-relative target is the second operand: {line}"
        );
        assert!(
            !warnings[0].1.contains("mkstemp"),
            "mkstemp SUCCEEDED here - labelling this mkstemp is the defect: {}",
            warnings[0].1
        );
    }

    /// only sets `got_xfer_error` (yielding exit 23, `RERR_PARTIAL`) on
    /// `FERROR_XFER` receipt (upstream log.c:418). Routing this as `MSG_INFO`
    /// would let a client-sender push against a read-only destination exit 0,
    /// silently masking that no file was transferred.
    #[cfg(unix)]
    #[test]
    fn output_open_failure_drains_as_error_xfer_warning() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses the read-only dir bit, so mkstemp would succeed.
        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }

        let dir = test_support::create_tempdir();
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o555)).unwrap();

        let file_path = readonly_dir.join("denied.dat");
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 9,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"test data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        let (_bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(errors.len(), 1, "one recoverable per-file error");

        let warnings = pr.drain_warnings();
        assert_eq!(warnings.len(), 1, "one warning queued for the failed open");
        assert_eq!(
            warnings[0].0,
            MessageCode::ErrorXfer,
            "output-open failure must be MSG_ERROR_XFER so the peer exits 23"
        );
        // Outside a daemon module upstream's module_id is -1 and module_dirlen
        // is 0, so full_fname() neither strips a prefix nor appends a suffix:
        // the absolute temp path stays exactly as a local or SSH run prints it
        // (util1.c:1543-1548).
        let expected_prefix = format!(
            "rsync: [receiver] mkstemp \"{}/.denied.dat.",
            readonly_dir.display()
        );
        assert!(
            warnings[0].1.starts_with(&expected_prefix)
                && warnings[0].1.ends_with("\" failed: Permission denied (13)"),
            "message should mirror upstream receiver.c:465-466 \"mkstemp %s failed\" \
             with the absolute temp name: {}",
            warnings[0].1
        );
        assert!(
            !warnings[0].1.contains(" (in "),
            "non-daemon run must not carry a module suffix: {}",
            warnings[0].1
        );

        let _ = std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o755));
        drop(pr);
    }

    /// Drives one denied `mkstemp` through the disk thread and returns the
    /// single queued warning, with the module context the daemon would supply.
    #[cfg(unix)]
    fn denied_mkstemp_warning(
        readonly_dir: &std::path::Path,
        served_root: Option<crate::config::ServedRoot>,
        dest_dir: Option<PathBuf>,
    ) -> String {
        let file_path = readonly_dir.join("denied.dat");
        let mut pr = PipelinedReceiver::new(DiskCommitConfig {
            daemon_module: Some("mymod".to_string()),
            served_root,
            dest_dir,
            ..DiskCommitConfig::default()
        })
        .unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 9,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"test data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        let (_bytes, _errors) = pr.drain_all_results().unwrap();
        let mut warnings = pr.drain_warnings();
        assert_eq!(warnings.len(), 1);
        drop(pr);
        warnings.remove(0).1
    }

    /// Serving a daemon module, upstream's `full_fname()` appends
    /// ` (in MODULE)` after the closing quote and renders the path relative to
    /// the module root, so the receiver's `mkstemp` failure names the module
    /// the client asked for and never the server's real filesystem layout.
    /// It also names the *temp* file, not the destination it would have been
    /// renamed to.
    ///
    /// Ground truth, rsync 3.4.4 daemon, module `romod` at `/tmp/modrel/romod`,
    /// `rsync -r src/new.txt rsync://h:p/romod/`:
    ///
    /// ```text
    /// rsync: [receiver] mkstemp ".new.txt.a2dBeL" (in romod) failed: Permission denied (13)
    /// ```
    ///
    /// upstream: util1.c:1543-1548 inside `full_fname()`, reached from
    /// receiver.c:465-466 `rsyserr(..., "mkstemp %s failed", full_fname(fnametmp))`.
    #[cfg(unix)]
    #[test]
    fn output_open_failure_names_daemon_module() {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }

        let dir = test_support::create_tempdir();
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o555)).unwrap();

        // The client pushed into the module root itself: upstream's curr_dir
        // equals module_dir, so p1 is empty and the temp name is bare.
        let at_root = denied_mkstemp_warning(
            &readonly_dir,
            Some(crate::config::ServedRoot::new(readonly_dir.clone(), false)),
            Some(readonly_dir.clone()),
        );
        assert!(
            at_root.starts_with("rsync: [receiver] mkstemp \".denied.dat.")
                && at_root.ends_with("\" (in mymod) failed: Permission denied (13)"),
            "module-root push must name the bare temp file: {at_root}"
        );

        // The client pushed into `readonly/` under the module root: upstream's
        // p1 is `/readonly` and p2 collapses to `/`, so the render is anchored
        // at the module root with a leading slash.
        let in_subdir = denied_mkstemp_warning(
            &readonly_dir,
            Some(crate::config::ServedRoot::new(
                dir.path().to_path_buf(),
                false,
            )),
            Some(readonly_dir.clone()),
        );
        assert!(
            in_subdir.starts_with("rsync: [receiver] mkstemp \"/readonly/.denied.dat.")
                && in_subdir.ends_with("\" (in mymod) failed: Permission denied (13)"),
            "sub-directory push must anchor at the module root: {in_subdir}"
        );
        assert!(
            !in_subdir.contains(&dir.path().display().to_string()),
            "the server's absolute path must never reach the client: {in_subdir}"
        );

        let _ = std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o755));
    }

    /// Drives one mismatching commit through `verify_checksum` and returns the
    /// queued diagnostics, so every wording and gating assertion below exercises
    /// the production branch rather than restating a format string.
    ///
    /// `verbose` seeds the thread-local `NAME` info level the way `-v` does, and
    /// `report` supplies the two session globals upstream reads alongside it.
    fn queued_verification_messages(
        verbose: u8,
        report: VerifyReport,
        redo_enabled: bool,
    ) -> Vec<(MessageCode, String)> {
        use crate::pipeline::messages::ComputedChecksum;
        use logging::VerbosityConfig;

        logging::init(VerbosityConfig::from_verbose_level(verbose));

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default())
            .unwrap()
            .with_verify_report(report);
        pr.redo_enabled = redo_enabled;

        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;
        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            // A deep absolute destination path: if it ever reaches the message
            // the assertions below fail loudly instead of matching a substring.
            file_path: PathBuf::from("/abs/dest/root/sub/payload.bin"),
            flist_name: PathBuf::from("sub/payload.bin"),
            file_index: 0,
            is_inplace: false,
        });

        let mut computed_bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        computed_bytes[0] = 0xBB;
        let result = CommitResult {
            bytes_written: 100,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: computed_bytes,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        };
        pr.verify_checksum(&result).unwrap();
        pr.drain_warnings()
    }

    /// Under `-v` the phase-1 line must be upstream's verbatim, naming the file
    /// as the file list does.
    ///
    /// The flist name is what upstream renders: its receiver has already
    /// `change_dir()`ed into the destination root (`main.c:836`), so `fname` -
    /// and `f_name(file, NULL)` in the `local_name` case - is destination
    /// relative. An absolute path here is a real divergence a user sees.
    ///
    /// upstream: receiver.c:1366-1370.
    #[test]
    fn verbose_phase1_warning_matches_upstream_verbatim() {
        let msgs = queued_verification_messages(1, VerifyReport::default(), true);
        assert_eq!(
            msgs,
            vec![(
                MessageCode::Warning,
                "WARNING: sub/payload.bin failed verification -- update discarded (will try again)."
                    .to_string()
            )]
        );
    }

    /// Without `-v`, `-i`, or a `%i` out-format, upstream stays silent about a
    /// phase-1 failure it is about to retry - but it still queues the redo.
    ///
    /// Both halves matter: suppressing the line must not suppress the retry, or
    /// the destination is left wrong without any diagnostic at all.
    ///
    /// upstream: receiver.c:1351 gates only the `rprintf`; the
    /// `send_msg_int(MSG_REDO, ndx)` at receiver.c:1375 sits outside it.
    #[test]
    fn default_verbosity_suppresses_the_phase1_warning_but_not_the_redo() {
        use crate::pipeline::messages::ComputedChecksum;
        use logging::VerbosityConfig;

        logging::init(VerbosityConfig::from_verbose_level(0));
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let mut expected = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        expected[0] = 0xAA;
        pr.expected_checksums.push_back(PendingChecksum {
            expected,
            len: 4,
            file_path: PathBuf::from("/abs/dest/root/payload.bin"),
            flist_name: PathBuf::from("payload.bin"),
            file_index: 9,
            is_inplace: false,
        });
        let mut computed_bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
        computed_bytes[0] = 0xBB;
        pr.verify_checksum(&CommitResult {
            bytes_written: 100,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: Some(ComputedChecksum {
                bytes: computed_bytes,
                len: 4,
            }),
            delayed_path: None,
            backup_notice: None,
        })
        .unwrap();

        assert!(
            pr.drain_warnings().is_empty(),
            "-a alone must print nothing"
        );
        assert_eq!(
            pr.take_redo_indices(),
            vec![9],
            "the retry must survive the suppressed diagnostic"
        );
    }

    /// `-i` (or any `--out-format` carrying `%i`) satisfies the gate on its own,
    /// with no `-v`: upstream ORs `stdout_format_has_i` with `INFO_GTE(NAME, 1)`.
    ///
    /// upstream: receiver.c:1351.
    #[test]
    fn out_format_i_alone_reports_the_phase1_warning() {
        let report = VerifyReport {
            out_format_forwards_i: true,
            read_batch: false,
        };
        let msgs = queued_verification_messages(0, report, true);
        assert_eq!(msgs.len(), 1, "%i alone must satisfy the gate: {msgs:?}");
        assert_eq!(msgs[0].0, MessageCode::Warning);
    }

    /// A `--read-batch` replay says "may try again": the recorded stream is not
    /// guaranteed to carry the redo the way a live sender does.
    ///
    /// upstream: receiver.c:1364 - `redostr = read_batch ? " (may try again)"
    /// : " (will try again)"`.
    #[test]
    fn read_batch_replay_says_may_try_again() {
        let report = VerifyReport {
            out_format_forwards_i: false,
            read_batch: true,
        };
        let msgs = queued_verification_messages(1, report, true);
        assert_eq!(
            msgs,
            vec![(
                MessageCode::Warning,
                "WARNING: sub/payload.bin failed verification -- update discarded (may try again)."
                    .to_string()
            )]
        );
    }

    /// The phase-2 form is a `FERROR_XFER`, which short-circuits the emit gate,
    /// so it prints at default verbosity and carries no retry suffix.
    ///
    /// upstream: receiver.c:1351-1352,1099-1100 - `msgtype == FERROR_XFER` is the
    /// first disjunct, and `redostr = ""` on that branch.
    #[test]
    fn phase2_error_is_ungated_and_has_no_retry_suffix() {
        let msgs = queued_verification_messages(0, VerifyReport::default(), false);
        assert_eq!(
            msgs,
            vec![(
                MessageCode::ErrorXfer,
                "ERROR: sub/payload.bin failed verification -- update discarded.".to_string()
            )]
        );
    }

    /// Each [`PartialMode`] must project onto the three upstream variables
    /// `receiver.c:1353-1357` reads. The `keptstr` chain those variables drive
    /// is pinned by the table in `logging::verify_failure`; what this test owns
    /// is the projection, the only part of the rule that is oc-specific.
    ///
    /// The end-to-end wordings below (`queued_verification_messages`) then
    /// confirm the projection and the shared rule agree on the live path.
    #[test]
    fn partial_state_projects_onto_the_upstream_variables() {
        assert_eq!(
            partial_state(&PartialMode::None),
            (false, false, false),
            "no retention: keep_partial and partialptr are both unset"
        );
        assert_eq!(
            partial_state(&PartialMode::Partial),
            (true, true, false),
            "--partial retains at the destination name, with no partial-dir"
        );
        assert_eq!(
            partial_state(&PartialMode::PartialDir(PathBuf::from("/pd"))),
            (true, true, true),
            "--partial-dir also sets partial_dir, which selects its own keptstr"
        );
    }

    /// The projection and the shared rule together must still produce every
    /// upstream `keptstr`, reached through this receiver's own types.
    ///
    /// upstream: receiver.c:1353-1358.
    #[test]
    fn every_kept_str_is_reachable_through_partial_mode() {
        for (partial_mode, is_inplace, expected) in [
            (PartialMode::None, false, "discarded"),
            (PartialMode::None, true, "retained"),
            (PartialMode::Partial, false, "retained"),
            (
                PartialMode::PartialDir(PathBuf::from("/pd")),
                false,
                "put into partial-dir",
            ),
        ] {
            let (_, message) = verification_failure_report(
                std::path::Path::new("sub/payload.bin"),
                &partial_mode,
                is_inplace,
                true,
                VerifyReport::default(),
            )
            .expect("the FERROR_XFER form is unconditional");
            assert_eq!(
                message,
                format!("ERROR: sub/payload.bin failed verification -- update {expected}.")
            );
        }
    }

    /// A staged `--delay-updates` file is tracked for the phase-2 sweep and is
    /// NOT yet a confirmed success.
    ///
    /// Confirming it at commit time is the source-data-loss bug: under
    /// `--remove-source-files` the sender unlinks the source on `MSG_SUCCESS`,
    /// while the only copy still sits in the partial dir, so a failed final
    /// rename leaves the file nowhere.
    ///
    /// upstream: receiver.c:1325-1344 - `recv_ok = 2` sends nothing;
    /// receiver.c:730-731 - `send_msg_success()` only after the rename.
    #[test]
    fn a_staged_file_is_deferred_to_the_sweep_not_confirmed() {
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();

        // Simulate a pending checksum entry (which carries the final path).
        pr.expected_checksums.push_back(PendingChecksum {
            expected: [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            len: 0,
            file_path: PathBuf::from("/dest/file.txt"),
            flist_name: PathBuf::from("file.txt"),
            file_index: 7,
            is_inplace: false,
        });

        let result = CommitResult {
            bytes_written: 42,
            touched_blocks_4k: 0,
            file_entry_index: 0,
            truncate_error: None,
            metadata_error: None,
            computed_checksum: None,
            delayed_path: Some(PathBuf::from("/dest/.~tmp~/file.txt")),
            backup_notice: None,
        };

        pr.verify_checksum(&result).unwrap();

        assert!(
            pr.drain_new_success_indices().is_empty(),
            "a staged file must not be confirmed before its rename"
        );
        assert_eq!(
            pr.take_delayed_updates(),
            vec![DelayedUpdate {
                staging: PathBuf::from("/dest/.~tmp~/file.txt"),
                final_path: PathBuf::from("/dest/file.txt"),
                file_index: 7,
            }]
        );

        drop(pr);
    }

    /// Verifies that `take_delayed_updates` returns empty when no files
    /// were staged.
    #[test]
    fn take_delayed_updates_empty_when_no_delays() {
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        assert!(pr.take_delayed_updates().is_empty());
        drop(pr);
    }

    /// Verifies that when `PipelinedReceiver` is dropped (simulating an
    /// interrupted transfer), staged files remain in `.~tmp~/` and are not
    /// renamed. The caller never calls `handle_delayed_updates()`, so files
    /// persist as valid partials for resume.
    ///
    /// upstream: receiver.c:875 - handle_delayed_updates() only after
    /// successful transfer; interruption leaves staged files intact.
    #[test]
    fn delay_updates_drop_without_sweep_preserves_staged_files() {
        let dir = test_support::create_tempdir();
        let file_path = dir.path().join("drop_staged.dat");

        let mut pr = PipelinedReceiver::new(delay_updates_config()).unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 11,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"drop staged".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();

        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        let (bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(bytes, 11);
        assert!(errors.is_empty());

        // Collect delayed updates but do NOT call handle_delayed_updates().
        let updates = pr.take_delayed_updates();
        assert_eq!(updates.len(), 1);

        // Drop the mediator (simulating interrupted transfer).
        drop(pr);

        // File must remain in staging, not at final destination.
        assert!(
            !file_path.exists(),
            "final path must not exist when sweep is skipped"
        );
        let staging = dir.path().join(".~tmp~").join("drop_staged.dat");
        assert!(
            staging.exists(),
            "staged file must persist after mediator drop"
        );
        assert_eq!(std::fs::read(&staging).unwrap(), b"drop staged");
    }

    /// Verifies that `PipelinedReceiver::shutdown()` with delay_updates does
    /// not perform the rename sweep. The sweep is the caller's responsibility,
    /// not the mediator's. When the caller does not sweep (interrupt path),
    /// staged files persist.
    #[test]
    fn delay_updates_shutdown_without_sweep_preserves_staged_files() {
        let dir = test_support::create_tempdir();
        let file_path = dir.path().join("shutdown_staged.dat");

        let mut pr = PipelinedReceiver::new(delay_updates_config()).unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 14,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"shutdown stage".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();

        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        // Explicit shutdown (not drop) - still no sweep.
        let (bytes, errors) = pr.shutdown().unwrap();
        assert_eq!(bytes, 14);
        assert!(errors.is_empty());

        // File must remain staged.
        assert!(
            !file_path.exists(),
            "final path must not exist after shutdown without sweep"
        );
        let staging = dir.path().join(".~tmp~").join("shutdown_staged.dat");
        assert!(staging.exists(), "staged file must persist after shutdown");
        assert_eq!(std::fs::read(&staging).unwrap(), b"shutdown stage");
    }

    /// End-to-end: disk thread with `delay_updates` stages a file, and
    /// `PipelinedReceiver` captures the delayed path through the result
    /// drain.
    #[test]
    fn delay_updates_end_to_end_through_mediator() {
        let dir = test_support::create_tempdir();
        let file_path = dir.path().join("e2e.dat");

        let mut pr = PipelinedReceiver::new(delay_updates_config()).unwrap();

        pr.file_sender()
            .send(FileMessage::WholeFile {
                begin: Box::new(BeginMessage {
                    file_path: file_path.clone(),
                    target_size: 10,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                }),
                data: b"e2e staged".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();

        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.clone(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        let (bytes, errors) = pr.drain_all_results().unwrap();
        assert_eq!(bytes, 10);
        assert!(errors.is_empty());

        // Final path should NOT exist - file is staged.
        assert!(!file_path.exists());

        // Staging path should exist.
        let staging = dir.path().join(".~tmp~").join("e2e.dat");
        assert!(staging.exists());
        assert_eq!(std::fs::read(&staging).unwrap(), b"e2e staged");

        // PipelinedReceiver tracked the delayed update.
        let updates = pr.take_delayed_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].staging, staging);
        assert_eq!(updates[0].final_path, file_path);
        assert!(
            pr.drain_new_success_indices().is_empty(),
            "the staged file is confirmed by the sweep, not the commit"
        );

        drop(pr);
    }

    /// Drives one received file through the disk thread with the next close
    /// armed to fail `EIO`, returning the drain's error and the queued lines.
    ///
    /// `chunked` selects the Begin/Chunk/Commit path (`process_file`) over the
    /// coalesced WholeFile path (`process_whole_file`): both end a file with
    /// the same checked close and both must abort.
    #[cfg(unix)]
    fn drain_with_failing_close(
        file_path: &std::path::Path,
        chunked: bool,
    ) -> (io::Error, Vec<(MessageCode, String)>) {
        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let begin = BeginMessage {
            file_path: file_path.to_path_buf(),
            target_size: 7,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        };
        crate::disk_commit::close_fault::arm(fast_io::errno::EIO);
        if chunked {
            let tx = pr.file_sender();
            tx.send(FileMessage::Begin(Box::new(begin))).unwrap();
            tx.send(FileMessage::Chunk(b"payload".to_vec())).unwrap();
            tx.send(FileMessage::Commit {
                expected_checksum: Default::default(),
            })
            .unwrap();
        } else {
            pr.file_sender()
                .send(FileMessage::WholeFile {
                    begin: Box::new(begin),
                    data: b"payload".to_vec(),
                    expected_checksum: Default::default(),
                })
                .unwrap();
        }
        pr.note_commit_sent(
            [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
            0,
            file_path.to_path_buf(),
            PathBuf::from(file_path.file_name().unwrap()),
            0,
            false,
        );

        let error = pr
            .drain_all_results()
            .expect_err("a failed close must abort the transfer");
        (error, pr.drain_warnings())
    }

    /// A received file whose `close(2)` fails is fatal: exit `RERR_FILEIO`
    /// with upstream's `close failed on` line, and the file is never put into
    /// place. On NFS-like filesystems close is where a failed write surfaces,
    /// so treating it as success would install a file whose bytes never landed.
    ///
    /// upstream: receiver.c:1296-1300 - `rsyserr(FERROR, errno, "close failed
    /// on %s", full_fname(fnametmp)); exit_cleanup(RERR_FILEIO);`
    #[cfg(unix)]
    #[test]
    fn a_failed_close_aborts_with_rerr_fileio_on_both_commit_paths() {
        for chunked in [false, true] {
            let dir = test_support::create_tempdir();
            let file_path = dir.path().join("payload.bin");

            let (error, warnings) = drain_with_failing_close(&file_path, chunked);

            assert_eq!(
                crate::error::rerr_for_io_error(&error),
                11,
                "chunked={chunked}"
            );
            let (op, temp) = crate::temp_guard::commit_op_failure(&error)
                .expect("the close failure carries its operation");
            assert_eq!(op, crate::temp_guard::CommitOp::Close);
            assert_ne!(temp, file_path, "upstream names the temp file, fnametmp");
            assert_eq!(
                warnings,
                vec![(
                    MessageCode::Error,
                    format!(
                        "rsync: [receiver] close failed on \"{}\": {}",
                        temp.display(),
                        // strerror(EIO) differs between libcs (glibc "Input/output
                        // error", musl "I/O error"); upstream rsyserr uses the local one.
                        logging::upstream_errno_text(&io::Error::from_raw_os_error(5))
                    )
                )],
                "chunked={chunked}"
            );
            assert!(
                !file_path.exists(),
                "a file whose close failed must not be renamed into place (chunked={chunked})"
            );
        }
    }

    /// The skip-or-abort split follows the failed operation, whatever the
    /// errno: a full disk, a read-only mount or an over-long name while
    /// creating, opening or renaming the output skips that one file, as
    /// upstream's per-site `FERROR_XFER` + `continue` does.
    ///
    /// upstream: receiver.c:465-468, receiver.c:1242-1261, rsync.c:918-927
    /// (per-file); rsync.c:897-900 and receiver.c:1296-1300 (RERR_FILEIO).
    #[cfg(unix)]
    #[test]
    fn commit_disposition_is_decided_by_the_operation_not_the_errno() {
        use crate::temp_guard::{CommitOp, attach_commit_op};
        let tagged = |op, errno| {
            attach_commit_op(
                op,
                std::path::Path::new("/dest/f"),
                io::Error::from_raw_os_error(errno),
            )
        };
        for errno in [
            fast_io::errno::EACCES,
            fast_io::errno::ENOSPC,
            fast_io::errno::EROFS,
            fast_io::errno::ENAMETOOLONG,
            fast_io::errno::EISDIR,
            fast_io::errno::ENOENT,
        ] {
            for op in [
                CommitOp::Mkstemp,
                CommitOp::Open,
                CommitOp::Rename,
                CommitOp::Copy,
            ] {
                assert_eq!(
                    CommitDisposition::of(&tagged(op, errno)),
                    CommitDisposition::SkipFile,
                    "{op:?} errno {errno}"
                );
            }
            assert_eq!(
                CommitDisposition::of(&tagged(CommitOp::Backup, errno)),
                CommitDisposition::Abort(MessageCode::ErrorXfer)
            );
            assert_eq!(
                CommitDisposition::of(&tagged(CommitOp::Close, errno)),
                CommitDisposition::Abort(MessageCode::Error)
            );
            assert_eq!(
                CommitDisposition::of(&io::Error::from_raw_os_error(errno)),
                CommitDisposition::Propagate,
                "an untagged error is not a commit-path failure"
            );
        }
    }

    /// An `--inplace` output that cannot be created is skipped with upstream's
    /// `open %s failed` line and the next file still lands.
    ///
    /// The destination directory is 0555 and the file does not exist yet, so
    /// the create fails `EACCES`, the no-create retry then finds no file, and
    /// the error that reaches the report is the last arm's `ENOENT` - exactly
    /// what rsync 3.5.1 prints for the same fixture:
    /// `rsync: [receiver] open "<dir>/a" failed: No such file or directory (2)`.
    /// Treating that non-`EACCES` errno as fatal was the defect: oc exited 3.
    ///
    /// upstream: receiver.c:1221-1244, receiver.c:1255-1261 (`continue`).
    #[cfg(target_os = "linux")]
    #[test]
    fn an_inplace_open_failure_skips_the_file_with_the_open_wording() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }
        let dir = test_support::create_tempdir();
        let readonly_dir = dir.path().join("readonly");
        std::fs::create_dir(&readonly_dir).unwrap();
        std::fs::set_permissions(&readonly_dir, PermissionsExt::from_mode(0o555)).unwrap();
        let blocked = readonly_dir.join("a");
        let landed = dir.path().join("b");

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        for (index, path) in [&blocked, &landed].into_iter().enumerate() {
            pr.file_sender()
                .send(FileMessage::WholeFile {
                    begin: Box::new(BeginMessage {
                        file_path: path.clone(),
                        target_size: 7,
                        file_entry_index: index,
                        checksum_verifier: None,
                        is_device_target: false,
                        is_inplace: true,
                        one_inplace_target: None,
                        append_offset: 0,
                        xattr_list: None,
                        xattr_basis: None,
                        dest_mode_basis: None,
                        file_entry: None,
                        log_name: None,
                    }),
                    data: b"payload".to_vec(),
                    expected_checksum: Default::default(),
                })
                .unwrap();
            pr.note_commit_sent(
                [0u8; ChecksumVerifier::MAX_DIGEST_LEN],
                0,
                path.clone(),
                PathBuf::from(path.file_name().unwrap()),
                index,
                true,
            );
        }

        let (bytes, errors) = pr
            .drain_all_results()
            .expect("a failed in-place open is per-file, not fatal");

        assert_eq!(bytes, 7, "only the second file is written");
        assert_eq!(errors.len(), 1);
        assert_eq!(pr.skipped_file_count(), 1);
        assert_eq!(
            pr.drain_warnings(),
            vec![(
                MessageCode::ErrorXfer,
                format!(
                    "rsync: [receiver] open \"{}\" failed: No such file or directory (2)",
                    blocked.display()
                )
            )]
        );
        assert_eq!(std::fs::read(&landed).unwrap(), b"payload");
    }

    /// The copy fallback's failure reads `copy`, not `rename`, and the outer
    /// rename tag does not overwrite the inner copy tag.
    ///
    /// upstream: rsync.c:919-921 - `ret == -2 ? "copy" : "rename"`.
    #[cfg(unix)]
    #[test]
    fn a_failed_copy_fallback_is_reported_as_copy() {
        use crate::temp_guard::{CommitOp, attach_commit_op_between};
        let pr = PipelinedReceiver::new(DiskCommitConfig {
            dest_dir: Some(PathBuf::from("/srv/dest")),
            ..DiskCommitConfig::default()
        })
        .unwrap();
        let temp = std::path::Path::new("/srv/tmp/.f.AbC123");
        let dest = std::path::Path::new("/srv/dest/sub/f");
        let copy = attach_commit_op_between(
            CommitOp::Copy,
            temp,
            Some(dest),
            io::Error::from_raw_os_error(fast_io::errno::ENOSPC),
        );
        let rewrapped = attach_commit_op_between(CommitOp::Rename, temp, Some(dest), copy);

        assert_eq!(
            CommitDisposition::of(&rewrapped),
            CommitDisposition::SkipFile
        );
        assert_eq!(
            pr.commit_failure(dest, &rewrapped).as_deref(),
            Some(
                "rsync: [receiver] copy \"/srv/tmp/.f.AbC123\" -> \"sub/f\": No space left on device (28)"
            )
        );
    }

    /// The fatal receive-path sites each print upstream's own line at upstream's
    /// level, and every one exits RERR_FILEIO.
    ///
    /// upstream: receiver.c:545-548 (lseek of), 658-660 (write failed on),
    /// 679-681 (fsync failed on), fileio.c:307-310 (lseek returned).
    #[test]
    fn fatal_receive_sites_print_upstream_lines_at_upstream_levels() {
        use crate::temp_guard::{CommitOp, attach_commit_op, attach_commit_op_at};

        let dest = std::path::Path::new("dest/a");
        let enospc = || io::Error::from_raw_os_error(28);
        let espipe = || io::Error::from_raw_os_error(29);
        let text = |e: io::Error| logging::upstream_errno_text(&e);

        let mut pr = PipelinedReceiver::new(DiskCommitConfig::default()).unwrap();
        let name = full_fname_path(dest, pr.full_fname_paths());
        let cells = [
            (
                attach_commit_op(CommitOp::Write, dest, enospc()),
                vec![(
                    MessageCode::ErrorXfer,
                    format!(
                        "rsync: [receiver] write failed on {name}: {}",
                        text(enospc())
                    ),
                )],
            ),
            (
                attach_commit_op_at(CommitOp::Write, dest, 4096, espipe()),
                vec![
                    (
                        MessageCode::ErrorXfer,
                        format!(
                            "rsync: [receiver] lseek returned -1, not 4096: {}",
                            text(espipe())
                        ),
                    ),
                    (
                        MessageCode::ErrorXfer,
                        format!(
                            "rsync: [receiver] write failed on {name}: {}",
                            text(espipe())
                        ),
                    ),
                ],
            ),
            (
                attach_commit_op(CommitOp::Fsync, dest, io::Error::from_raw_os_error(22)),
                vec![(
                    MessageCode::Error,
                    format!(
                        "rsync: [receiver] fsync failed on {name}: {}",
                        text(io::Error::from_raw_os_error(22))
                    ),
                )],
            ),
            // EACCES would grade RERR_FILESELECT by its ErrorKind; the site
            // still exits RERR_FILEIO, as exit_cleanup(RERR_FILEIO) does for
            // any errno.
            (
                attach_commit_op(CommitOp::Write, dest, io::Error::from_raw_os_error(13)),
                vec![(
                    MessageCode::ErrorXfer,
                    format!(
                        "rsync: [receiver] write failed on {name}: {}",
                        text(io::Error::from_raw_os_error(13))
                    ),
                )],
            ),
            (
                attach_commit_op_at(CommitOp::Seek, dest, 4096, espipe()),
                vec![(
                    MessageCode::ErrorXfer,
                    format!(
                        "rsync: [receiver] lseek of {name} returned -1, not 4096: {}",
                        text(espipe())
                    ),
                )],
            ),
        ];

        for (error, expected) in cells {
            let mut meta_errors = Vec::new();
            let fatal = pr
                .absorb_commit_error(error, &mut meta_errors)
                .expect("every site is fatal");
            assert_eq!(crate::error::rerr_for_io_error(&fatal), 11);
            assert_eq!(pr.drain_warnings(), expected);
            assert!(
                meta_errors.is_empty(),
                "a fatal site is not a per-file error"
            );
        }
    }
}
