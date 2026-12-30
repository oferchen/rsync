use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use thiserror::Error;

use crate::commit_failure::{
    CommitDisposition, CommitOp, attach_commit_op, attach_commit_op_between, commit_op_destination,
    commit_op_failure,
};

use super::LocalCopyReport;
use super::filter_program::{
    FILE_IO_EXIT_CODE, FILE_SELECT_EXIT_CODE, INVALID_OPERAND_EXIT_CODE, MAX_DELETE_EXIT_CODE,
    MISSING_OPERANDS_EXIT_CODE, SIGNAL_EXIT_CODE, TIMEOUT_EXIT_CODE, VANISHED_EXIT_CODE,
};

/// Formats an [`io::Error`] the way upstream rsync's `rsyserr()` does.
///
/// The text is `"<strerror> (<errno>)"` (upstream `log.c:780` `": %s (%d)"`), rather than
/// Rust's `std::io::Error` `Display`, which renders `" (os error <errno>)"`.
/// Errors without an OS errno fall back to the `Display` string verbatim.
///
/// An [`io::Error`] built with `io::Error::new` around a custom payload
/// reports no `raw_os_error()` even when the payload forwards the platform
/// error's `Display`, so the trailing `" (os error N)"` is recovered from the
/// rendered text as well. Without that, wrapping an error anywhere in the I/O
/// stack would silently drop the errno upstream always prints.
#[must_use]
pub fn upstream_io_error(error: &io::Error) -> String {
    logging::upstream_errno_text(error)
}

/// A `NotFound` is a vanished source only when no receiver stage claimed it:
/// the `ENOENT` an in-place open reports after its no-create retry names the
/// destination, not a source that disappeared.
fn is_vanished_source(source: &io::Error) -> bool {
    source.kind() == io::ErrorKind::NotFound && commit_op_failure(source).is_none()
}

/// Error produced when planning or executing a local copy fails.
///
/// # Exit Code Integration
///
/// This error type uses exit codes that match upstream rsync's `errcode.h`.
/// When this error bubbles up to the `core` crate (via `ClientError`), the
/// exit codes correspond to `core::exit_code::ExitCode` variants:
///
/// | Exit Code | Upstream Name | core::exit_code::ExitCode |
/// |-----------|---------------|---------------------------|
/// | 1         | RERR_SYNTAX   | `Syntax`                  |
/// | 23        | RERR_PARTIAL  | `PartialTransfer`         |
/// | 24        | RERR_VANISHED | `Vanished`                |
/// | 25        | RERR_DEL_LIMIT| `DeleteLimit`             |
/// | 30        | RERR_TIMEOUT  | `Timeout`                 |
#[derive(Debug)]
pub struct LocalCopyError {
    kind: LocalCopyErrorKind,
    completed: Option<Box<LocalCopyReport>>,
    /// The diagnostic was already printed where the error arose, so the end
    /// of the run summarises it instead of repeating it.
    reported: bool,
}

impl fmt::Display for LocalCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.kind, f)
    }
}

impl std::error::Error for LocalCopyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.kind)
    }
}

impl From<LocalCopyErrorKind> for LocalCopyError {
    fn from(kind: LocalCopyErrorKind) -> Self {
        Self::new(kind)
    }
}

impl LocalCopyError {
    const fn new(kind: LocalCopyErrorKind) -> Self {
        Self {
            kind,
            completed: None,
            reported: false,
        }
    }

    /// Marks the error as already reported at its site.
    #[must_use]
    pub(crate) const fn reported(mut self) -> Self {
        self.reported = true;
        self
    }

    /// Reports whether the diagnostic was already printed at its site.
    #[must_use]
    pub(crate) const fn is_reported(&self) -> bool {
        self.reported
    }

    /// Attaches the report of a run that finished every entry but still owes a
    /// non-zero exit code.
    ///
    /// upstream: `cleanup.c:229-237` derives the exit code from `io_error` and
    /// `got_xfer_error` only after the transfer, its itemize lines and its
    /// statistics are complete, so the caller must still render this report.
    #[must_use]
    pub(crate) fn with_completed_report(mut self, report: LocalCopyReport) -> Self {
        self.completed = Some(Box::new(report));
        self
    }

    /// Returns the report of the completed run this error is the exit status
    /// of, or `None` when the error aborted the transfer.
    #[must_use]
    pub fn completed_report(&self) -> Option<&LocalCopyReport> {
        self.completed.as_deref()
    }

    /// Detaches the completed-run report, leaving only the exit status.
    pub fn take_completed_report(&mut self) -> Option<LocalCopyReport> {
        self.completed.take().map(|report| *report)
    }

    /// Constructs an error representing missing operands.
    #[must_use]
    pub const fn missing_operands() -> Self {
        Self::new(LocalCopyErrorKind::MissingSourceOperands)
    }

    /// Constructs an invalid-argument error.
    #[must_use]
    pub const fn invalid_argument(reason: LocalCopyArgumentError) -> Self {
        Self::new(LocalCopyErrorKind::InvalidArgument(reason))
    }

    /// Constructs an error indicating that the deletion limit was exceeded.
    #[must_use]
    pub const fn delete_limit_exceeded(skipped: u64) -> Self {
        Self::new(LocalCopyErrorKind::DeleteLimitExceeded { skipped })
    }

    /// Constructs an I/O error with action context.
    ///
    /// Accepts any type that can be converted to `PathBuf`, including `&Path`,
    /// `PathBuf`, `&str`, and `String`.
    #[must_use]
    pub fn io(action: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::new(LocalCopyErrorKind::Io {
            action,
            path: path.into(),
            source,
        })
    }

    /// Constructs a failed write of the received file at `path`.
    ///
    /// The error is tagged as the receiver's write stage, so it is reported as
    /// upstream's `write failed on %s` and ends the copy with `RERR_FILEIO`.
    /// Upstream names the destination even when the bytes went to a temp file.
    ///
    /// upstream: receiver.c:690-692 - `rsyserr(FERROR_XFER, errno, "write
    /// failed on %s", full_fname(fname))` then `exit_cleanup(RERR_FILEIO)`.
    #[must_use]
    pub fn destination_write(action: &'static str, path: &Path, source: io::Error) -> Self {
        Self::io(
            action,
            path,
            attach_commit_op(CommitOp::Write, path, source),
        )
    }

    /// Constructs a failed backup of `existing` to the name `backup`.
    ///
    /// The error is tagged as the backup stage, so an `ENOENT` from the backup
    /// side is never taken for a source that vanished, and a replaced file's
    /// failed backup ends the copy with `RERR_FILEIO`.
    ///
    /// upstream: rsync 3.5.3 rsync.c `finish_transfer()` - `if (!ok)
    /// exit_cleanup(RERR_FILEIO)`.
    #[must_use]
    pub(crate) fn backup(existing: &Path, backup: &Path, source: io::Error) -> Self {
        Self::io(
            "create backup",
            backup,
            attach_commit_op_between(CommitOp::Backup, existing, Some(backup), source),
        )
    }

    /// The tagged error of a failed receiver stage, or `self` unchanged when
    /// no stage claimed it.
    pub(crate) fn into_commit_failure(self) -> Result<io::Error, Self> {
        match self.kind {
            LocalCopyErrorKind::Io { source, .. } if commit_op_failure(&source).is_some() => {
                Ok(source)
            }
            kind => Err(Self::new(kind)),
        }
    }

    /// Constructs an error for a source argument whose initial `link_stat`
    /// failed because the path does not exist.
    ///
    /// Distinct from [`LocalCopyError::io`]'s NotFound mapping: a *source* (a
    /// command-line operand or a `--files-from` entry) that is missing when the
    /// sender stats it exits 23 (`RERR_PARTIAL`) with a `link_stat "%s" failed`
    /// message, and the transfer continues with the remaining sources. Exit 24
    /// (`RERR_VANISHED`, "file has vanished") is reserved for a file that
    /// disappears mid-transfer after it was already in the file list.
    ///
    /// upstream: `flist.c send_file_list()` - a failed `link_stat` on an arg
    /// sets `io_error |= IOERR_GENERAL`, yielding `exit_cleanup(RERR_PARTIAL)`.
    #[must_use]
    pub fn link_stat_failed(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::new(LocalCopyErrorKind::LinkStatFailed {
            path: path.into(),
            source,
        })
    }
    /// Constructs an error for a non-`--relative` DOTDIR source argument whose
    /// directory cannot be entered.
    ///
    /// upstream: `flist.c:707-715` `change_pathname()` - `change_dir %s failed`
    /// sets `IOERR_GENERAL`, yielding `RERR_PARTIAL`, and the transfer
    /// continues with the remaining sources.
    #[must_use]
    pub fn change_dir_failed(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::new(LocalCopyErrorKind::ChangeDirFailed {
            path: path.into(),
            source,
        })
    }

    /// Constructs an error for a `--files-from` source argument the sender
    /// cannot enter.
    ///
    /// upstream: `flist.c:2876-2880` `send_file_list()` - `change_dir %s
    /// failed`, then `exit_cleanup(RERR_FILESELECT)`.
    #[must_use]
    pub fn files_from_base_failed(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::new(LocalCopyErrorKind::FilesFromBaseFailed {
            path: path.into(),
            source,
        })
    }

    /// Constructs an error for a destination directory that could not be
    /// created, with or without `--mkpath`.
    ///
    /// upstream: `main.c:871-875` `get_local_name()` - `mkdir %s failed`,
    /// then `exit_cleanup(RERR_FILEIO)`; a failed `--mkpath` `make_path()`
    /// jumps to the same label (main.c:791-793).
    #[must_use]
    pub fn destination_mkdir_failed(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::new(LocalCopyErrorKind::DestinationMkdirFailed {
            path: path.into(),
            source,
        })
    }

    /// Whether this is a destination directory the receiver failed to enter.
    #[must_use]
    pub const fn is_destination_entry_failure(&self) -> bool {
        matches!(self.kind, LocalCopyErrorKind::DestinationEntryFailed { .. })
    }

    /// Constructs an error for a destination directory that cannot be entered.
    ///
    /// upstream: `main.c:809-813`, `:891-893` and `:919-922`
    /// `get_local_name()` - `change_dir#N %s failed`, then
    /// `exit_cleanup(RERR_FILESELECT)`.
    #[must_use]
    pub fn destination_entry_failed(
        entry: DestinationEntry,
        path: impl Into<PathBuf>,
        source: io::Error,
    ) -> Self {
        Self::new(LocalCopyErrorKind::DestinationEntryFailed {
            entry,
            path: path.into(),
            source,
        })
    }

    /// Constructs an error for an existing non-directory destination that
    /// cannot take the file list.
    #[must_use]
    pub const fn destination_conflict(conflict: DestinationConflict) -> Self {
        Self::new(LocalCopyErrorKind::DestinationConflict(conflict))
    }

    /// Constructs an error representing an interrupt-signal abort (exit code
    /// 20, `RERR_SIGNAL`).
    ///
    /// Raised when the per-chunk copy loop observes a pending SIGINT/SIGTERM/
    /// SIGHUP and stops mid-file so the destination guard can finalise its
    /// `--partial` file during normal unwinding.
    ///
    /// upstream: `rsync.c:sig_int()` calls `exit_cleanup(RERR_SIGNAL)`, which
    /// `log.c:log_exit()` renders as `received SIGINT, SIGTERM, or SIGHUP`
    /// (the fixed `rerr_names` entry for `RERR_SIGNAL`, log.c:118).
    #[must_use]
    pub const fn interrupted() -> Self {
        Self::new(LocalCopyErrorKind::Interrupted)
    }

    /// Constructs a partial-transfer error (exit code 23, `RERR_PARTIAL`).
    ///
    /// Raised at the end of a copy that skipped one or more entries without a
    /// per-source error to propagate - for example an `--iconv` filename that
    /// could not be transcoded to the remote charset. The per-entry diagnostic
    /// is emitted at the skip site; this error only carries the exit code and
    /// the summary message.
    ///
    /// upstream: `cleanup.c:236-237` `_exit_cleanup()` maps `io_error &
    /// IOERR_GENERAL` to `RERR_PARTIAL`.
    #[must_use]
    pub const fn partial_transfer() -> Self {
        Self::new(LocalCopyErrorKind::PartialTransfer)
    }

    /// Constructs the end-of-run summary for a transfer whose only problem was
    /// a source that vanished; each vanish was reported where it happened.
    ///
    /// upstream: `cleanup.c:234-235` maps `io_error & IOERR_VANISHED` to
    /// `RERR_VANISHED`, which `log.c:121` names `some files vanished before
    /// they could be transferred` at warning level.
    #[must_use]
    pub const fn vanished_summary() -> Self {
        Self::new(LocalCopyErrorKind::Vanished)
    }

    /// Constructs an error representing an inactivity timeout.
    #[must_use]
    pub const fn timeout(duration: Duration) -> Self {
        Self::new(LocalCopyErrorKind::Timeout { duration })
    }

    /// Constructs an error indicating the configured stop-at deadline was reached.
    #[must_use]
    pub const fn stop_at_reached(target: SystemTime) -> Self {
        Self::new(LocalCopyErrorKind::StopAtReached { target })
    }

    /// Constructs a fatal file I/O error (exit code 11, `RERR_FILEIO`) whose
    /// `message` is already worded as upstream prints it, raised by the half
    /// of the copy that `side` names.
    #[must_use]
    pub fn file_io(side: LocalCopySide, message: impl Into<String>) -> Self {
        Self::new(LocalCopyErrorKind::FileIo {
            side,
            message: message.into(),
        })
    }

    /// Constructs the fatal error for a `--backup-dir` that could not be
    /// created when a replaced file needed backing up (exit code 11,
    /// `RERR_FILEIO`).
    #[must_use]
    pub const fn backup_dir_failed() -> Self {
        Self::new(LocalCopyErrorKind::BackupDirFailed)
    }
    /// Constructs a filter syntax error (exit code 1, `RERR_SYNTAX`).
    ///
    /// upstream: exclude.c:133-137 `filter_rule_err()` - unrecognised filter rules exit with
    /// `RERR_SYNTAX` (1), not `RERR_PARTIAL` (23).
    #[must_use]
    pub fn filter_syntax(message: impl Into<String>) -> Self {
        Self::new(LocalCopyErrorKind::FilterSyntax {
            message: message.into(),
        })
    }

    /// Constructs the refusal of a `--relative` operand whose `name` in the file
    /// list would hold a `..` (exit code 1, `RERR_SYNTAX`).
    ///
    /// upstream: flist.c:2986-2995 `send_file_list()`.
    #[must_use]
    pub fn parent_dir_in_relative_path(name: impl Into<PathBuf>) -> Self {
        Self::new(LocalCopyErrorKind::ParentDirInRelativePath { name: name.into() })
    }

    /// Constructs the failure of a `--copy-as` identity switch.
    #[must_use]
    pub fn copy_as(error: ::metadata::CopyAsError) -> Self {
        Self::new(LocalCopyErrorKind::CopyAs(error))
    }

    /// Returns the exit code that mirrors upstream rsync's behaviour.
    ///
    /// See the struct-level documentation for mappings to `core::exit_code::ExitCode`.
    ///
    /// For I/O errors, `NotFound` maps to exit code 24 (`RERR_VANISHED`) while
    /// all other I/O errors map to exit code 23 (`RERR_PARTIAL`).
    ///
    /// # Upstream Reference
    ///
    /// - `cleanup.c:229-238`: `_exit_cleanup()` maps `io_error` flags to exit codes
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match &self.kind {
            LocalCopyErrorKind::MissingSourceOperands => MISSING_OPERANDS_EXIT_CODE,
            LocalCopyErrorKind::InvalidArgument(_) => INVALID_OPERAND_EXIT_CODE,
            LocalCopyErrorKind::Io { source, .. } => {
                if is_vanished_source(source) {
                    VANISHED_EXIT_CODE
                } else {
                    INVALID_OPERAND_EXIT_CODE
                }
            }
            LocalCopyErrorKind::LinkStatFailed { .. }
            | LocalCopyErrorKind::ChangeDirFailed { .. } => INVALID_OPERAND_EXIT_CODE,
            LocalCopyErrorKind::Timeout { .. } | LocalCopyErrorKind::StopAtReached { .. } => {
                TIMEOUT_EXIT_CODE
            }
            LocalCopyErrorKind::DeleteLimitExceeded { .. } => MAX_DELETE_EXIT_CODE,
            LocalCopyErrorKind::FilterSyntax { .. }
            | LocalCopyErrorKind::ParentDirInRelativePath { .. }
            | LocalCopyErrorKind::CopyAs(_) => MISSING_OPERANDS_EXIT_CODE,
            LocalCopyErrorKind::FileIo { .. }
            | LocalCopyErrorKind::BackupDirFailed
            | LocalCopyErrorKind::DestinationMkdirFailed { .. } => FILE_IO_EXIT_CODE,
            LocalCopyErrorKind::FilesFromBaseFailed { .. }
            | LocalCopyErrorKind::DestinationEntryFailed { .. } => FILE_SELECT_EXIT_CODE,
            LocalCopyErrorKind::DestinationConflict(conflict) => conflict.exit_code(),
            LocalCopyErrorKind::PartialTransfer => INVALID_OPERAND_EXIT_CODE,
            LocalCopyErrorKind::Vanished => VANISHED_EXIT_CODE,
            LocalCopyErrorKind::Interrupted => SIGNAL_EXIT_CODE,
        }
    }

    /// Returns the upstream rsync error code name for debugging.
    ///
    /// These names correspond to constants in upstream rsync's `errcode.h`.
    #[must_use]
    pub fn code_name(&self) -> &'static str {
        match &self.kind {
            LocalCopyErrorKind::MissingSourceOperands => "RERR_SYNTAX",
            LocalCopyErrorKind::InvalidArgument(_) => "RERR_PARTIAL",
            LocalCopyErrorKind::Io { source, .. } => {
                if is_vanished_source(source) {
                    "RERR_VANISHED"
                } else {
                    "RERR_PARTIAL"
                }
            }
            LocalCopyErrorKind::LinkStatFailed { .. }
            | LocalCopyErrorKind::ChangeDirFailed { .. } => "RERR_PARTIAL",
            LocalCopyErrorKind::Timeout { .. } | LocalCopyErrorKind::StopAtReached { .. } => {
                "RERR_TIMEOUT"
            }
            LocalCopyErrorKind::DeleteLimitExceeded { .. } => "RERR_DEL_LIMIT",
            LocalCopyErrorKind::FilterSyntax { .. }
            | LocalCopyErrorKind::ParentDirInRelativePath { .. }
            | LocalCopyErrorKind::CopyAs(_) => "RERR_SYNTAX",
            LocalCopyErrorKind::FileIo { .. }
            | LocalCopyErrorKind::BackupDirFailed
            | LocalCopyErrorKind::DestinationMkdirFailed { .. } => "RERR_FILEIO",
            LocalCopyErrorKind::DestinationConflict(DestinationConflict::NotADirectory) => {
                "RERR_SYNTAX"
            }
            LocalCopyErrorKind::FilesFromBaseFailed { .. }
            | LocalCopyErrorKind::DestinationEntryFailed { .. }
            | LocalCopyErrorKind::DestinationConflict(_) => "RERR_FILESELECT",
            LocalCopyErrorKind::PartialTransfer => "RERR_PARTIAL",
            LocalCopyErrorKind::Vanished => "RERR_VANISHED",
            LocalCopyErrorKind::Interrupted => "RERR_SIGNAL",
        }
    }

    /// Reports whether this is an I/O error (filesystem interaction failure).
    #[must_use]
    pub const fn is_io_error(&self) -> bool {
        matches!(self.kind, LocalCopyErrorKind::Io { .. })
    }

    /// Reports whether this error represents a vanished file (NotFound I/O error).
    ///
    /// Upstream rsync gracefully skips files that vanish during the transfer
    /// regardless of whether `--delete` is active, logging a warning and
    /// continuing with the remaining entries.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c`: vanished files produce a warning, not a fatal error
    /// - Exit code 24 (`RERR_VANISHED`) when files disappear during transfer
    #[must_use]
    pub fn is_vanished_error(&self) -> bool {
        matches!(
            &self.kind,
            LocalCopyErrorKind::Io { source, .. } if is_vanished_source(source)
        )
    }

    /// The path a vanished-file error names, or `None` for any other error.
    pub(crate) fn vanished_path(&self) -> Option<&Path> {
        match &self.kind {
            LocalCopyErrorKind::Io { path, source, .. } if is_vanished_source(source) => {
                Some(path.as_path())
            }
            _ => None,
        }
    }

    /// Reports a commit-path failure the way upstream's receiver does and
    /// decides whether the walk carries on.
    ///
    /// A failed temp create, open or rename into place prints the same
    /// `FERROR_XFER` line a network receiver does and comes back as a reported
    /// error, so the run goes on to exit 23. So does a failed staging-dir
    /// create. Any other error, or one already printed, is returned unchanged.
    ///
    /// `destination_root` is the receiver's working directory, which upstream's
    /// rename, copy and partial-dir lines name their file relative to.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:486-489`, `receiver.c:1386-1407`, `rsync.c:999-1008`.
    /// - rsync 3.5.3 receiver.c `recv_files()` - the staging-dir arm.
    #[must_use]
    pub(crate) fn report_commit_failure(self, destination_root: &Path) -> Self {
        let LocalCopyErrorKind::Io { source, .. } = &self.kind else {
            return self;
        };
        let disposition = CommitDisposition::of(source);
        if self.reported || disposition == CommitDisposition::Propagate {
            return self;
        }
        let Some((op, operand)) = commit_op_failure(source) else {
            return self;
        };
        let target = commit_op_destination(source)
            .map(|target| target.strip_prefix(destination_root).unwrap_or(target));
        let Some(line) = op.failure_line(
            &logging::full_fname(operand),
            target,
            &upstream_io_error(source),
            crate::commit_failure::commit_op_offset(source),
        ) else {
            // upstream: backup.c:498-500 - nothing is printed before the exit.
            return Self::backup_dir_failed();
        };
        // upstream: rsync.c:956-959, receiver.c:572-575, receiver.c:690-692,
        // receiver.c:714-716 and receiver.c:1454-1458 print their line, then
        // exit_cleanup(RERR_FILEIO) from the receiver.
        if let CommitDisposition::Abort(_) = disposition {
            return Self::file_io(LocalCopySide::Receiver, line);
        }
        logging::escape::eprint_terminal_line(&line);
        self.reported()
    }

    /// Reports whether this is a failed initial `link_stat` of a source
    /// argument (a missing command-line operand or `--files-from` entry).
    ///
    /// Like a vanished file, the transfer continues with the remaining
    /// sources, but the exit code is 23 (`RERR_PARTIAL`), not 24.
    #[must_use]
    pub const fn is_link_stat_failed(&self) -> bool {
        matches!(self.kind, LocalCopyErrorKind::LinkStatFailed { .. })
    }
    /// Reports whether a source argument does not exist, which stops no
    /// deletion, unlike one that cannot be examined.
    ///
    /// upstream: flist.c:3033-3037.
    pub(crate) fn is_missing_operand(&self) -> bool {
        matches!(&self.kind, LocalCopyErrorKind::LinkStatFailed { source, .. }
            if source.kind() == io::ErrorKind::NotFound)
    }
    /// Reports whether a source argument's directory could not be entered
    /// (upstream `change_dir ... failed`). Handled like a failed `link_stat`.
    #[must_use]
    pub const fn is_change_dir_failed(&self) -> bool {
        matches!(self.kind, LocalCopyErrorKind::ChangeDirFailed { .. })
    }

    /// Provides access to the underlying error kind.
    #[must_use]
    pub const fn kind(&self) -> &LocalCopyErrorKind {
        &self.kind
    }

    /// Consumes the error and returns its kind.
    #[must_use]
    pub fn into_kind(self) -> LocalCopyErrorKind {
        self.kind
    }
}

/// The half of upstream's local copy a fatal error belongs to, which names
/// the role in its exit trailer.
///
/// upstream: main.c:1534 - a local copy's client process is the sender; its
/// forked generator stats and compares the destination (generator.c:2153).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalCopySide {
    /// The half that reads and lists the source.
    Sender,
    /// The half that stats and compares the destination.
    Generator,
    /// The half that writes the received files.
    Receiver,
}

/// Classification of local copy failures.
#[derive(Debug, Error)]
pub enum LocalCopyErrorKind {
    /// No operands were supplied.
    #[error("missing source operands: supply at least one source and a destination")]
    MissingSourceOperands,
    /// Operands were invalid.
    #[error("{}", .0.message())]
    InvalidArgument(LocalCopyArgumentError),
    /// Filesystem interaction failed.
    #[error("failed to {action} '{}': {}", path.display(), upstream_io_error(source))]
    Io {
        /// Action being performed.
        action: &'static str,
        /// Path involved in the failure.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// The initial `link_stat` of a source argument failed because the path
    /// does not exist. A hard error exiting 23 (`RERR_PARTIAL`), distinct from
    /// a mid-transfer vanish (exit 24); the caller continues with the remaining
    /// sources.
    #[error("link_stat \"{}\" failed: {}", path.display(), upstream_io_error(source))]
    LinkStatFailed {
        /// The source path that could not be stat'd.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// A non-`--relative` DOTDIR source argument names a directory that
    /// cannot be entered. Exits 23 (`RERR_PARTIAL`); the caller continues with
    /// the remaining sources.
    #[error("change_dir \"{}\" failed: {}", path.display(), upstream_io_error(source))]
    ChangeDirFailed {
        /// The directory, as upstream's `full_fname()` renders it.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// The destination directory could not be created. Exits 11
    /// (`RERR_FILEIO`) before anything is transferred.
    #[error("mkdir \"{}\" failed: {}", path.display(), upstream_io_error(source))]
    DestinationMkdirFailed {
        /// The directory the transfer would have created.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// The `--files-from` source argument cannot be entered. Exits 3
    /// (`RERR_FILESELECT`) before the destination is looked at.
    #[error(
        "change_dir {} failed: {}",
        logging::full_fname(path),
        upstream_io_error(source)
    )]
    FilesFromBaseFailed {
        /// The source argument.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// A destination directory the receiver must enter cannot be entered.
    /// Exits 3 (`RERR_FILESELECT`) before anything is transferred.
    #[error(
        "{}",
        logging::ChangeDirFailed::new(entry.change_dir_step(), &logging::full_fname(path), source)
    )]
    DestinationEntryFailed {
        /// Which of upstream's `change_dir()` calls this entry mirrors.
        entry: DestinationEntry,
        /// The directory the receiver would have entered.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// An existing non-directory destination cannot take the file list.
    /// Exits 3 (`RERR_FILESELECT`) before anything is transferred.
    #[error("{}", .0.message())]
    DestinationConflict(DestinationConflict),
    /// The transfer exceeded the configured inactivity timeout.
    #[error("transfer timed out after {:.3} seconds without progress", duration.as_secs_f64())]
    Timeout {
        /// Duration of inactivity that triggered the timeout.
        duration: Duration,
    },
    /// Deletions were halted because the configured limit was exceeded.
    // upstream: generator.c:3456 - `Deletions stopped due to --max-delete
    // limit (%d skipped)` with no pluralized noun.
    #[error("Deletions stopped due to --max-delete limit ({} skipped)", logging::comma_num(*skipped))]
    DeleteLimitExceeded {
        /// Number of entries that were skipped after reaching the limit.
        skipped: u64,
    },
    /// The configured stop-at deadline was reached.
    #[error("stopping at requested limit")]
    StopAtReached {
        /// The requested wall-clock deadline.
        target: SystemTime,
    },
    /// A filter rule could not be parsed.
    ///
    /// upstream: exclude.c:1363 - `Unknown filter rule: <rule>` exits with
    /// `RERR_SYNTAX` (1).
    #[error("{message}")]
    FilterSyntax {
        /// Human-readable error message (already formatted to match upstream).
        message: String,
    },
    /// A `--relative` operand names a `..` directory in the part that goes into
    /// the file list.
    ///
    /// upstream: flist.c:2986-2995 - `exit_cleanup(RERR_SYNTAX)` (1).
    #[error("found \"..\" dir in relative path: {}", logging::slash_path(name))]
    ParentDirInRelativePath {
        /// The cleaned name upstream prints, always with `/` as a file list has it.
        name: PathBuf,
    },
    /// The `--copy-as` identity switch was refused or failed.
    ///
    /// upstream: main.c:275-340 `become_copy_as_user()` - every case exits
    /// `RERR_SYNTAX` (1).
    #[error(transparent)]
    CopyAs(::metadata::CopyAsError),
    /// A file I/O step aborted the transfer with `RERR_FILEIO` (exit 11), such
    /// as a `--fake-super` source whose `%stat` does not parse.
    ///
    /// upstream: xattrs.c:1300-1305 - `exit_cleanup(RERR_FILEIO)`.
    #[error("{message}")]
    FileIo {
        /// The half of the copy that hit the error.
        side: LocalCopySide,
        /// Human-readable error message (already formatted to match upstream).
        message: String,
    },
    /// The `--backup-dir` could not be created when a replaced file needed
    /// backing up, which aborts the transfer with `RERR_FILEIO` (exit 11) and
    /// no diagnostic beyond the exit line.
    ///
    /// upstream: backup.c:498-500 `get_backup_name()` returns NULL without a
    /// message when `make_path()` fails; rsync.c:957-959 `finish_transfer()`
    /// then calls `exit_cleanup(RERR_FILEIO)`.
    #[error("error in file IO")]
    BackupDirFailed,
    /// One or more entries were skipped, so the transfer completes with
    /// `RERR_PARTIAL` (exit 23). The per-entry cause was already reported at
    /// the skip site (e.g. an unconvertible `--iconv` filename).
    ///
    /// upstream: `log.c:120` maps `RERR_PARTIAL` to `some files/attrs were not transferred
    /// (see previous errors)`, selected when `io_error` is set at exit (`cleanup.c:236`).
    #[error("some files/attrs were not transferred (see previous errors)")]
    PartialTransfer,
    /// One or more sources vanished between the walk and their send, and
    /// nothing worse happened, so the transfer completes with
    /// `RERR_VANISHED` (exit 24). Each vanish was reported where it happened.
    ///
    /// upstream: `log.c:121` maps `RERR_VANISHED` to `some files vanished
    /// before they could be transferred`, printed as a warning
    /// (`log.c:log_exit()`).
    #[error("some files vanished before they could be transferred")]
    Vanished,
    /// The transfer was aborted by an interrupt signal (SIGINT/SIGTERM/SIGHUP),
    /// exiting `RERR_SIGNAL` (20). The copy loop stopped mid-file so the
    /// destination guard could finalise its `--partial` file.
    ///
    /// upstream: `log.c:117` maps `RERR_SIGNAL` to the fixed diagnostic
    /// `received SIGINT, SIGTERM, or SIGHUP`, emitted once by `log.c:log_exit()`.
    #[error("received SIGINT, SIGTERM, or SIGHUP")]
    Interrupted,
}

impl LocalCopyErrorKind {
    /// Returns the action, path, and source error for [`LocalCopyErrorKind::Io`] values.
    pub fn as_io(&self) -> Option<(&'static str, &Path, &io::Error)> {
        match self {
            Self::Io {
                action,
                path,
                source,
            } => Some((action, path.as_path(), source)),
            _ => None,
        }
    }
}

/// The `change_dir()` call in upstream's `get_local_name()` that enters a
/// destination directory before anything is transferred. Its number names the
/// failure line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DestinationEntry {
    /// `change_dir#1` (`main.c:809-813`): a directory that exists when it is
    /// entered, here one `--mkpath` has just made (`main.c:789-804`).
    Existing,
    /// `change_dir#2` (`main.c:891-893`): the directory the pre-flight
    /// `do_mkdir()` created.
    Created,
    /// `change_dir#3` (`main.c:919-922`): the parent of a single-file
    /// destination.
    Parent,
}

impl DestinationEntry {
    /// The `change_dir()` step whose `change_dir#N` line this entry prints.
    #[must_use]
    pub const fn change_dir_step(self) -> logging::ChangeDirStep {
        match self {
            Self::Existing => logging::ChangeDirStep::One,
            Self::Created => logging::ChangeDirStep::Two,
            Self::Parent => logging::ChangeDirStep::Three,
        }
    }
}

/// Why `get_local_name()` refuses an existing non-directory destination.
///
/// The local copy carries it in [`LocalCopyErrorKind::DestinationConflict`],
/// the network receivers inside an [`io::Error`](std::io::Error).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DestinationConflict {
    /// The file list holds more than one entry (`main.c:834-839`).
    MoreThanOneFile,
    /// The file list's only entry is a directory (`main.c:840-845`).
    DirectoryOverNonDirectory,
    /// The operand ends in a slash, so it must name a directory
    /// (`main.c:866-869`).
    NotADirectory,
}

impl DestinationConflict {
    /// The refusal of an existing non-directory, or `None` when the lone
    /// entry is a non-directory that replaces it.
    ///
    /// upstream: main.c:835-846 and :857-869 get_local_name(), in that order.
    #[must_use]
    pub const fn over_non_directory(
        file_total: usize,
        lone_directory: bool,
        trailing_slash: bool,
    ) -> Option<Self> {
        if file_total > 1 {
            Some(Self::MoreThanOneFile)
        } else if lone_directory {
            Some(Self::DirectoryOverNonDirectory)
        } else if trailing_slash {
            Some(Self::NotADirectory)
        } else {
            None
        }
    }

    /// The code upstream exits with: `RERR_SYNTAX` for a slash on a
    /// non-directory, `RERR_FILESELECT` for the other two.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::MoreThanOneFile | Self::DirectoryOverNonDirectory => FILE_SELECT_EXIT_CODE,
            Self::NotADirectory => MISSING_OPERANDS_EXIT_CODE,
        }
    }

    /// Returns the refusal carried by `error`, if it is one.
    #[must_use]
    pub fn of(error: &std::io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref().copied()
    }

    /// The line upstream prints, unprefixed, before exiting
    /// [`exit_code`](Self::exit_code).
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MoreThanOneFile => {
                "ERROR: destination must be a directory when copying more than 1 file"
            }
            Self::DirectoryOverNonDirectory => {
                "ERROR: cannot overwrite non-directory with a directory"
            }
            Self::NotADirectory => "ERROR: destination path is not a directory",
        }
    }
}

impl std::fmt::Display for DestinationConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for DestinationConflict {}

impl From<DestinationConflict> for std::io::Error {
    fn from(conflict: DestinationConflict) -> Self {
        Self::new(std::io::ErrorKind::InvalidInput, conflict)
    }
}

/// Detailed reason for operand validation failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalCopyArgumentError {
    /// A source operand was empty.
    EmptySourceOperand,
    /// The destination operand was empty.
    EmptyDestinationOperand,
    /// Multiple sources targeted a non-directory destination.
    DestinationMustBeDirectory,
    /// Unable to determine the directory name from the source operand.
    DirectoryNameUnavailable,
    /// Unable to determine the file name from the source operand.
    FileNameUnavailable,
    /// Unable to determine the link name from the source operand.
    LinkNameUnavailable,
    /// Encountered a file type that is unsupported.
    UnsupportedFileType,
    /// Attempted to replace a non-directory with a directory.
    ReplaceNonDirectoryWithDirectory,
    /// Encountered an operand that refers to a remote host or module.
    RemoteOperandUnsupported,
}

impl LocalCopyArgumentError {
    /// Returns the canonical diagnostic message associated with the error.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::EmptySourceOperand => "source operands must be non-empty",
            Self::EmptyDestinationOperand => "destination operand must be non-empty",
            Self::DestinationMustBeDirectory => {
                "destination must be an existing directory when copying multiple sources"
            }
            Self::DirectoryNameUnavailable => "cannot determine directory name",
            Self::FileNameUnavailable => "cannot determine file name",
            Self::LinkNameUnavailable => "cannot determine link name",
            Self::UnsupportedFileType => "unsupported file type encountered",
            Self::ReplaceNonDirectoryWithDirectory => {
                "cannot replace non-directory destination with directory"
            }
            Self::RemoteOperandUnsupported => {
                "remote operands are not supported: this build handles local filesystem copies only"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    /// upstream `rsyserr()` prints `"%s (%d)"` (log.c:780). An `io::Error`
    /// built around a custom payload reports no `raw_os_error()`, so the errno
    /// must still be recovered from the rendered text - otherwise wrapping an
    /// error anywhere in the I/O stack silently drops it from the message.
    #[test]
    fn upstream_io_error_recovers_errno_from_a_wrapped_error() {
        #[derive(Debug)]
        struct Wrapper(io::Error);
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.0, f)
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        // The strerror text is the platform's, so pin the shape (a trailing
        // ` (13)` and no ` (os error ...)`) rather than the wording.
        // On Windows, ERROR_ACCESS_DENIED (5) maps to Cygwin EACCES (13).
        #[cfg(unix)]
        let raw_errno = 13;
        #[cfg(not(unix))]
        let raw_errno = 5;
        let raw = io::Error::from_raw_os_error(raw_errno);
        let expected = upstream_io_error(&raw);
        assert!(
            expected.ends_with(" (13)") && !expected.contains("os error"),
            "rsyserr shape is `<strerror> (<errno>)`: {expected}"
        );

        let wrapped = io::Error::new(raw.kind(), Wrapper(io::Error::from_raw_os_error(raw_errno)));
        assert_eq!(wrapped.raw_os_error(), None);
        assert_eq!(upstream_io_error(&wrapped), expected);
    }

    /// A message that merely mentions the phrase, with no errno, is left alone.
    #[test]
    fn upstream_io_error_leaves_a_non_os_message_verbatim() {
        let error = io::Error::other("no ftruncate for over-long pre-alloc");
        assert_eq!(
            upstream_io_error(&error),
            "no ftruncate for over-long pre-alloc"
        );
    }

    #[test]
    fn local_copy_error_missing_operands() {
        let error = LocalCopyError::missing_operands();
        assert_eq!(error.exit_code(), MISSING_OPERANDS_EXIT_CODE);
        assert!(matches!(
            error.kind(),
            LocalCopyErrorKind::MissingSourceOperands
        ));
    }

    #[test]
    fn local_copy_error_missing_operands_message() {
        let error = LocalCopyError::missing_operands();
        let message = error.to_string();
        assert!(message.contains("missing source operands"));
    }

    #[test]
    fn local_copy_error_invalid_argument() {
        let error = LocalCopyError::invalid_argument(LocalCopyArgumentError::EmptySourceOperand);
        assert_eq!(error.exit_code(), INVALID_OPERAND_EXIT_CODE);
        assert!(matches!(
            error.kind(),
            LocalCopyErrorKind::InvalidArgument(_)
        ));
    }

    #[test]
    fn local_copy_error_delete_limit_exceeded() {
        let error = LocalCopyError::delete_limit_exceeded(100);
        assert_eq!(error.exit_code(), MAX_DELETE_EXIT_CODE);
        assert!(matches!(
            error.kind(),
            LocalCopyErrorKind::DeleteLimitExceeded { skipped: 100 }
        ));
    }

    #[test]
    fn local_copy_error_delete_limit_exceeded_message_matches_upstream() {
        // upstream: generator.c:3456 emits `Deletions stopped due to
        // --max-delete limit (%d skipped)` verbatim with no `entry`/`entries`
        // noun, so the count renders identically for one or many skips.
        let one = LocalCopyError::delete_limit_exceeded(1).to_string();
        let many = LocalCopyError::delete_limit_exceeded(5).to_string();
        assert!(
            one.contains("Deletions stopped due to --max-delete limit (1 skipped)"),
            "{one}"
        );
        assert!(
            many.contains("Deletions stopped due to --max-delete limit (5 skipped)"),
            "{many}"
        );
        assert!(!one.contains("entry"), "{one}");
        assert!(!many.contains("entries"), "{many}");
    }

    #[test]
    fn local_copy_error_io() {
        let io_err = io::Error::new(ErrorKind::PermissionDenied, "permission denied");
        let error = LocalCopyError::io("read", PathBuf::from("/test/file.txt"), io_err);
        assert_eq!(error.exit_code(), INVALID_OPERAND_EXIT_CODE);
        assert!(matches!(error.kind(), LocalCopyErrorKind::Io { .. }));
    }

    #[test]
    fn local_copy_error_io_message() {
        let io_err = io::Error::new(ErrorKind::NotFound, "file not found");
        let error = LocalCopyError::io("read", PathBuf::from("/test/file.txt"), io_err);
        let message = error.to_string();
        assert!(message.contains("read"));
        assert!(message.contains("/test/file.txt"));
    }

    #[test]
    fn local_copy_error_interrupted_is_signal_exit() {
        // upstream: rsync.c:sig_int -> exit_cleanup(RERR_SIGNAL) (20); the
        // diagnostic is log.c:117's fixed `received SIGINT, SIGTERM, or SIGHUP`,
        // not a per-file RERR_PARTIAL (23).
        let error = LocalCopyError::interrupted();
        assert_eq!(error.exit_code(), SIGNAL_EXIT_CODE);
        assert_eq!(error.exit_code(), 20);
        assert_eq!(error.code_name(), "RERR_SIGNAL");
        assert_eq!(error.to_string(), "received SIGINT, SIGTERM, or SIGHUP");
        assert!(matches!(error.kind(), LocalCopyErrorKind::Interrupted));
        assert!(!error.is_io_error());
    }

    #[test]
    fn local_copy_error_timeout() {
        let error = LocalCopyError::timeout(Duration::from_secs(30));
        assert_eq!(error.exit_code(), TIMEOUT_EXIT_CODE);
        assert!(matches!(error.kind(), LocalCopyErrorKind::Timeout { .. }));
    }

    #[test]
    fn local_copy_error_timeout_message() {
        let error = LocalCopyError::timeout(Duration::from_secs(30));
        let message = error.to_string();
        assert!(message.contains("timed out"));
        assert!(message.contains("30"));
    }

    #[test]
    fn local_copy_error_stop_at_reached() {
        let target = SystemTime::now();
        let error = LocalCopyError::stop_at_reached(target);
        assert_eq!(error.exit_code(), TIMEOUT_EXIT_CODE);
        assert!(matches!(
            error.kind(),
            LocalCopyErrorKind::StopAtReached { .. }
        ));
    }

    #[test]
    fn local_copy_error_into_kind() {
        let error = LocalCopyError::missing_operands();
        let kind = error.into_kind();
        assert!(matches!(kind, LocalCopyErrorKind::MissingSourceOperands));
    }

    #[test]
    fn local_copy_error_kind_as_io() {
        let io_err = io::Error::new(ErrorKind::NotFound, "file not found");
        let error = LocalCopyError::io("read", PathBuf::from("/test/file.txt"), io_err);
        let (action, path, _source) = error.kind().as_io().expect("should be Io variant");
        assert_eq!(action, "read");
        assert_eq!(path, Path::new("/test/file.txt"));
    }

    #[test]
    fn local_copy_error_kind_as_io_returns_none_for_other_variants() {
        let error = LocalCopyError::missing_operands();
        assert!(error.kind().as_io().is_none());
    }

    #[test]
    fn local_copy_argument_error_empty_source_message() {
        let error = LocalCopyArgumentError::EmptySourceOperand;
        assert!(error.message().contains("source operands"));
    }

    #[test]
    fn local_copy_argument_error_empty_destination_message() {
        let error = LocalCopyArgumentError::EmptyDestinationOperand;
        assert!(error.message().contains("destination operand"));
    }

    #[test]
    fn local_copy_argument_error_destination_must_be_directory_message() {
        let error = LocalCopyArgumentError::DestinationMustBeDirectory;
        assert!(error.message().contains("existing directory"));
    }

    /// The external-rsync delegation mechanism was removed, so the message
    /// must not steer users toward the dead `OC_RSYNC_FALLBACK` env var.
    #[test]
    fn local_copy_argument_error_remote_operand_message() {
        let error = LocalCopyArgumentError::RemoteOperandUnsupported;
        assert!(error.message().contains("remote operands"));
        assert!(!error.message().contains("OC_RSYNC_FALLBACK"));
    }

    #[test]
    fn local_copy_argument_error_all_variants_have_messages() {
        // Test that all variants have non-empty messages
        let variants = [
            LocalCopyArgumentError::EmptySourceOperand,
            LocalCopyArgumentError::EmptyDestinationOperand,
            LocalCopyArgumentError::DestinationMustBeDirectory,
            LocalCopyArgumentError::DirectoryNameUnavailable,
            LocalCopyArgumentError::FileNameUnavailable,
            LocalCopyArgumentError::LinkNameUnavailable,
            LocalCopyArgumentError::UnsupportedFileType,
            LocalCopyArgumentError::ReplaceNonDirectoryWithDirectory,
            LocalCopyArgumentError::RemoteOperandUnsupported,
        ];

        for variant in variants {
            assert!(!variant.message().is_empty());
        }
    }

    #[test]
    fn is_vanished_error_returns_true_for_not_found() {
        let io_err = io::Error::new(ErrorKind::NotFound, "file not found");
        let error = LocalCopyError::io("read", PathBuf::from("/vanished"), io_err);
        assert!(error.is_vanished_error());
    }

    #[test]
    fn is_vanished_error_returns_false_for_other_io_errors() {
        let io_err = io::Error::new(ErrorKind::PermissionDenied, "access denied");
        let error = LocalCopyError::io("read", PathBuf::from("/denied"), io_err);
        assert!(!error.is_vanished_error());
    }

    #[test]
    fn is_vanished_error_returns_false_for_non_io_errors() {
        let error = LocalCopyError::missing_operands();
        assert!(!error.is_vanished_error());
    }

    #[test]
    fn code_name_for_missing_operands() {
        let error = LocalCopyError::missing_operands();
        assert_eq!(error.code_name(), "RERR_SYNTAX");
    }

    #[test]
    fn code_name_for_invalid_argument() {
        let error = LocalCopyError::invalid_argument(LocalCopyArgumentError::EmptySourceOperand);
        assert_eq!(error.code_name(), "RERR_PARTIAL");
    }

    #[test]
    fn code_name_for_io_vanished() {
        let io_err = io::Error::new(ErrorKind::NotFound, "file not found");
        let error = LocalCopyError::io("read", PathBuf::from("/test"), io_err);
        assert_eq!(error.code_name(), "RERR_VANISHED");
    }

    #[test]
    fn code_name_for_io_general() {
        let io_err = io::Error::new(ErrorKind::PermissionDenied, "access denied");
        let error = LocalCopyError::io("read", PathBuf::from("/test"), io_err);
        assert_eq!(error.code_name(), "RERR_PARTIAL");
    }

    #[test]
    fn code_name_for_timeout() {
        let error = LocalCopyError::timeout(Duration::from_secs(30));
        assert_eq!(error.code_name(), "RERR_TIMEOUT");
    }

    #[test]
    fn code_name_for_delete_limit() {
        let error = LocalCopyError::delete_limit_exceeded(100);
        assert_eq!(error.code_name(), "RERR_DEL_LIMIT");
    }

    #[test]
    fn code_name_for_stop_at_reached() {
        let error = LocalCopyError::stop_at_reached(SystemTime::now());
        assert_eq!(error.code_name(), "RERR_TIMEOUT");
    }

    #[test]
    fn exit_code_vanished_returns_24() {
        let io_err = io::Error::new(ErrorKind::NotFound, "file vanished");
        let error = LocalCopyError::io("read", PathBuf::from("/gone"), io_err);
        assert_eq!(error.exit_code(), VANISHED_EXIT_CODE);
        assert_eq!(error.exit_code(), 24);
    }

    #[test]
    fn exit_code_permission_denied_returns_23() {
        let io_err = io::Error::new(ErrorKind::PermissionDenied, "access denied");
        let error = LocalCopyError::io("read", PathBuf::from("/denied"), io_err);
        assert_eq!(error.exit_code(), INVALID_OPERAND_EXIT_CODE);
        assert_eq!(error.exit_code(), 23);
    }

    #[test]
    fn link_stat_failed_is_partial_and_continues() {
        // A missing source argument (command-line operand or --files-from
        // entry) is a failed link_stat: exit 23 (RERR_PARTIAL), classified for
        // continue-with-remaining but NOT as a mid-transfer vanish (24).
        let io_err = io::Error::new(ErrorKind::NotFound, "no such file");
        let error = LocalCopyError::link_stat_failed(PathBuf::from("/tmp/nope"), io_err);
        assert_eq!(error.exit_code(), INVALID_OPERAND_EXIT_CODE);
        assert_eq!(error.exit_code(), 23);
        assert_eq!(error.code_name(), "RERR_PARTIAL");
        assert!(error.is_link_stat_failed());
        assert!(!error.is_vanished_error());
        assert!(!error.is_io_error());
        assert!(
            error
                .to_string()
                .starts_with("link_stat \"/tmp/nope\" failed")
        );
    }

    /// A missing file the receiver tried to create or open is the receiver's
    /// failure, not a vanished source: upstream says "file has vanished" (exit
    /// 24) only from the sender's own open (sender.c:806), and the receiver's
    /// `open %s failed` is FERROR_XFER (exit 23). The commit-op tag is what
    /// tells the two apart, never the errno.
    #[test]
    fn a_tagged_not_found_is_a_receiver_failure_not_a_vanished_source() {
        use crate::commit_failure::{CommitOp, attach_commit_op};
        let path = Path::new("/dst/a");
        let not_found = || io::Error::from(ErrorKind::NotFound);

        let source_gone = LocalCopyError::io("copy file", path, not_found());
        assert!(source_gone.is_vanished_error());
        assert_eq!(source_gone.exit_code(), VANISHED_EXIT_CODE);

        let open_failed = LocalCopyError::io(
            "copy file",
            path,
            attach_commit_op(CommitOp::Open, path, not_found()),
        );
        assert!(!open_failed.is_vanished_error());
        assert_eq!(open_failed.vanished_path(), None);
        assert_eq!(open_failed.exit_code(), INVALID_OPERAND_EXIT_CODE);
    }

    /// A failed write of the received file ends the copy the way upstream's
    /// receiver does: `write failed on %s` naming the destination, then
    /// `RERR_FILEIO` from the receiver (receiver.c:690-692).
    ///
    /// Unix arm: raw errno 28 is `ENOSPC` there but Win32
    /// `ERROR_OUT_OF_PAPER` on Windows, which has its own arm below.
    #[cfg(unix)]
    #[test]
    fn a_destination_write_failure_aborts_with_the_receivers_write_line() {
        let error = LocalCopyError::destination_write(
            "copy file",
            Path::new("/dst/a"),
            io::Error::from_raw_os_error(28),
        )
        .report_commit_failure(Path::new("/dst"));

        assert_eq!(error.exit_code(), FILE_IO_EXIT_CODE);
        match error.kind() {
            LocalCopyErrorKind::FileIo { side, message } => {
                assert_eq!(*side, LocalCopySide::Receiver);
                assert_eq!(
                    message,
                    "rsync: [receiver] write failed on \"/dst/a\": No space left on device (28)"
                );
            }
            other => panic!("expected a file I/O abort, got {other:?}"),
        }
    }

    /// Windows arm: a full disk arrives as Win32 `ERROR_DISK_FULL`, and the
    /// line must end the way rsync under Cygwin ends it, with Cygwin's
    /// `strerror` text and errno, never the Win32 message or code.
    #[cfg(windows)]
    #[test]
    fn a_destination_write_failure_aborts_with_the_receivers_write_line() {
        let disk_full = || io::Error::from_raw_os_error(logging::ERROR_DISK_FULL as i32);
        let error =
            LocalCopyError::destination_write("copy file", Path::new("/dst/a"), disk_full())
                .report_commit_failure(Path::new("/dst"));

        assert_eq!(error.exit_code(), FILE_IO_EXIT_CODE);
        match error.kind() {
            LocalCopyErrorKind::FileIo { side, message } => {
                assert_eq!(*side, LocalCopySide::Receiver);
                assert_eq!(
                    message,
                    &format!(
                        "rsync: [receiver] write failed on \"/dst/a\": {}",
                        logging::upstream_errno_text(&disk_full())
                    )
                );
                assert!(
                    !message.ends_with(&format!("({})", logging::ERROR_DISK_FULL)),
                    "the Win32 code must be translated to Cygwin's errno: {message}"
                );
            }
            other => panic!("expected a file I/O abort, got {other:?}"),
        }
    }

    /// Only the per-file commit failures are printed and marked reported, so
    /// the run carries on to exit 23; a fatal backup or close failure, and an
    /// untagged error, are handed back for the caller's abort path unchanged.
    ///
    /// upstream: receiver.c:486-489, receiver.c:1386-1407, rsync.c:999-1008 are
    /// per-file; rsync.c:956-959 and receiver.c:1454-1458 exit RERR_FILEIO.
    #[test]
    fn report_commit_failure_marks_only_per_file_commit_failures_reported() {
        use crate::commit_failure::{CommitOp, attach_commit_op};
        let root = Path::new("/dst");
        let path = Path::new("/dst/a");
        let tagged = |op| {
            LocalCopyError::io(
                "copy file",
                path,
                attach_commit_op(op, path, io::Error::from(ErrorKind::PermissionDenied)),
            )
        };
        for op in [
            CommitOp::Mkstemp,
            CommitOp::Open,
            CommitOp::Rename,
            CommitOp::Copy,
            CommitOp::PartialDir,
        ] {
            let error = tagged(op).report_commit_failure(root);
            assert!(error.is_reported(), "{op:?} skips the file");
        }
        for op in [CommitOp::Backup, CommitOp::Close] {
            let error = tagged(op).report_commit_failure(root);
            assert!(!error.is_reported(), "{op:?} aborts the run");
        }
        let untagged = LocalCopyError::io(
            "copy file",
            path,
            io::Error::from(ErrorKind::PermissionDenied),
        );
        assert!(!untagged.report_commit_failure(root).is_reported());
    }
}
