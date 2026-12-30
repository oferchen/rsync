use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use thiserror::Error;

use super::summary::ClientSummary;
use crate::auth::supported_daemon_digest_list;
use crate::exit_code::{ErrorCodification, ExitCode, HasExitCode, exit_trailer};
use crate::message::{Message, ProcessPhase, Role};
use crate::rsync_error;
use engine::local_copy::{
    DestinationEntry, LocalCopyError, LocalCopyErrorKind, LocalCopySide, upstream_io_error,
};
use rsync_io::ssh::{CleanupChild, RemoteOperandParseError};

// upstream: errcode.h - Exit code definitions

/// Exit code returned when client functionality is unavailable.
pub const FEATURE_UNAVAILABLE_EXIT_CODE: i32 = ExitCode::Syntax.as_i32();
/// Exit code returned when a daemon violates the protocol.
pub const PROTOCOL_INCOMPATIBLE_EXIT_CODE: i32 = ExitCode::Protocol.as_i32();
/// Exit code returned for errors selecting input/output files or directories.
pub const FILE_SELECTION_EXIT_CODE: i32 = ExitCode::FileSelect.as_i32();
/// Exit code returned when starting client-server protocol fails.
pub const CLIENT_SERVER_PROTOCOL_EXIT_CODE: i32 = ExitCode::StartClient.as_i32();
/// Exit code returned when socket I/O fails.
pub const SOCKET_IO_EXIT_CODE: i32 = ExitCode::SocketIo.as_i32();
/// Exit code returned when file I/O fails.
pub const FILE_IO_EXIT_CODE: i32 = ExitCode::FileIo.as_i32();
/// Exit code returned for IPC errors (inter-process communication).
pub const IPC_EXIT_CODE: i32 = ExitCode::Ipc.as_i32();
/// Exit code used when a copy partially or wholly fails.
pub const PARTIAL_TRANSFER_EXIT_CODE: i32 = ExitCode::PartialTransfer.as_i32();
/// Exit code returned when remote command is not found.
pub const REMOTE_COMMAND_NOT_FOUND_EXIT_CODE: i32 = ExitCode::CommandNotFound.as_i32();
/// Exit code returned when a negotiated capability is not supported.
pub const UNSUPPORTED_EXIT_CODE: i32 = ExitCode::Unsupported.as_i32();

/// Error returned when the client orchestration fails.
///
/// Uses the centralized `ExitCode` enum to ensure exit codes match
/// upstream rsync behavior. Exit codes are defined in upstream `errcode.h`
/// and mapped to string names in `log.c`.
#[derive(Clone, Debug, Error)]
#[error("{message}")]
pub struct ClientError {
    exit_code: ExitCode,
    message: Message,
    lead_line: Option<Box<LeadLine>>,
    output: Option<Box<HeldOutput>>,
    preceding: Option<Box<Self>>,
    peer_error_exit: bool,
    after_trailer: Option<Box<AfterTrailer>>,
}

/// Output of the failed run that the caller still has to render. A run either
/// finished every entry or was aborted, so there is at most one.
#[derive(Clone, Debug)]
enum HeldOutput {
    /// Everything a run that finished has to print, totals included.
    Completed(ClientSummary),
    /// The listing and rows an aborted run had produced.
    Unfinished(ClientSummary),
}

/// The line upstream prints before log_exit()'s trailer, if a failure has one.
#[derive(Clone, Debug, Default)]
struct AfterTrailer {
    line: Option<LeadLine>,
    cleanup_child: Option<Arc<CleanupChild>>,
}

#[derive(Clone, Debug)]
enum LeadLine {
    /// `rprintf(FERROR, RSYNC_NAME ": ...")` lines, each prefixed with the
    /// program name.
    Program(Vec<String>),
    /// Unprefixed `rprintf(FERROR, ...)` cause lines, one per upstream call.
    Cause(Vec<String>),
    /// Bytes another process wrote to stderr verbatim, line endings
    /// included, then a program-prefixed line.
    #[cfg_attr(not(feature = "embedded-ssh"), allow(dead_code))]
    ShellStderrThenProgram(String, String),
}
impl ClientError {
    /// Creates a new [`ClientError`] from the supplied exit code and message.
    pub(crate) const fn with_code(exit_code: ExitCode, message: Message) -> Self {
        Self {
            exit_code,
            message,
            lead_line: None,
            output: None,
            preceding: None,
            peer_error_exit: false,
            after_trailer: None,
        }
    }

    /// Attaches a remote-shell child cleanup guard so `SIGUSR1` is sent only
    /// after this error has been rendered and dropped.
    #[must_use]
    pub(crate) fn with_cleanup_child(mut self, child: Option<CleanupChild>) -> Self {
        if let Some(child) = child {
            let entry = self
                .after_trailer
                .get_or_insert_with(|| Box::new(AfterTrailer::default()));
            entry.cleanup_child = Some(Arc::new(child));
        }
        self
    }

    /// Attaches the line the wait for the peer's exit printed when it failed,
    /// which upstream writes after this failure's trailer: _exit_cleanup()
    /// calls log_exit() before noop_io_until_death() (cleanup.c:242-274).
    #[must_use]
    pub(crate) fn followed_by_exit_wait(mut self, failure: crate::server::ExitWaitFailure) -> Self {
        let line = match failure {
            crate::server::ExitWaitFailure::ReadError(text) => LeadLine::Program(vec![text]),
            crate::server::ExitWaitFailure::Timeout(text) => LeadLine::Cause(vec![text]),
        };
        self.after_trailer
            .get_or_insert_with(|| Box::new(AfterTrailer::default()))
            .line = Some(line);
        self
    }

    /// Returns the `RSYNC_NAME ": <text>"` line printed after the exit
    /// trailer, if the wait for the peer's exit failed with one. The caller
    /// prefixes the program name, as for [`Self::program_line`].
    pub fn trailing_program_line(&self) -> Option<&str> {
        match self.after_trailer.as_deref().and_then(|a| a.line.as_ref()) {
            Some(LeadLine::Program(lines)) => lines.first().map(String::as_str),
            _ => None,
        }
    }

    /// Returns the unprefixed line printed after the exit trailer, if the wait
    /// for the peer's exit failed with one.
    pub fn trailing_cause_line(&self) -> Option<&str> {
        match self.after_trailer.as_deref().and_then(|a| a.line.as_ref()) {
            Some(LeadLine::Cause(lines)) => lines.first().map(String::as_str),
            _ => None,
        }
    }

    /// Returns whether the run ended on the peer's `MSG_ERROR_EXIT`.
    ///
    /// upstream: io.c:2069 exits through `_exit_cleanup(val, __FILE__, 0 -
    /// __LINE__)`, and the negative line keeps log_exit() from printing a
    /// trailer (cleanup.c:242-246) unless `--log-file` is set without
    /// `--info=stats`; the peer already reported the failure.
    #[must_use]
    pub const fn ended_by_peer_error_exit(&self) -> bool {
        self.peer_error_exit
    }

    /// Exits with `exit_code` while keeping this report's trailer: the process
    /// that printed it is not the one whose status ends the run.
    #[must_use]
    pub(crate) const fn with_exit_code(mut self, exit_code: ExitCode) -> Self {
        self.exit_code = exit_code;
        self
    }

    /// Records `earlier` as a report another process printed before this one.
    ///
    /// upstream: a forked pull client's receiver reports its failure and exits
    /// before the generator, its parent, reports and exits (main.c:1141).
    #[must_use]
    pub(crate) fn after(mut self, earlier: Self) -> Self {
        self.preceding = Some(Box::new(earlier));
        self
    }

    /// Returns the report printed before this one, if another process ended
    /// the run first.
    #[must_use]
    pub fn preceding(&self) -> Option<&Self> {
        self.preceding.as_deref()
    }

    /// Attaches the cause upstream prints, unprefixed, before the exit
    /// trailer.
    ///
    /// upstream: xattrs.c:1300-1305 - `rprintf(FERROR, "Corrupt ...")` and
    /// then `exit_cleanup()`, whose log_exit() trailer follows it.
    fn with_cause_line(self, line: String) -> Self {
        self.with_cause_lines(vec![line])
    }

    /// Attaches several unprefixed cause lines, one per upstream
    /// `rprintf(FERROR, ...)` call. Each is its own terminal line, so a
    /// newline is never embedded in one: `rwrite()` would escape it as
    /// `\#012` (log.c:425-428), keeping only the trailing one raw (log.c:650).
    pub(crate) fn with_cause_lines(mut self, lines: Vec<String>) -> Self {
        self.lead_line = Some(Box::new(LeadLine::Cause(lines)));
        self
    }
    /// Attaches the summary of a transfer that finished every entry but still
    /// exits non-zero, so the caller renders it before the exit trailer.
    ///
    /// upstream: `cleanup.c:229-237` turns `io_error` / `got_xfer_error` into
    /// the exit code only after the itemize lines and statistics are written.
    #[must_use]
    pub(crate) fn with_completed_summary(mut self, summary: ClientSummary) -> Self {
        self.output = Some(Box::new(HeldOutput::Completed(summary)));
        self
    }
    /// Detaches the summary of the completed transfer this error is the exit
    /// status of; `None` when the error aborted the transfer.
    pub fn take_completed_summary(&mut self) -> Option<ClientSummary> {
        match *self
            .output
            .take_if(|output| matches!(**output, HeldOutput::Completed(_)))?
        {
            HeldOutput::Completed(summary) | HeldOutput::Unfinished(summary) => Some(summary),
        }
    }
    /// Attaches the listing and rows an aborted run had already produced. They
    /// are rendered without totals.
    ///
    /// upstream: log.c:548-642 rwrite() writes each line as it is produced, so
    /// an abort cannot take back the ones before it.
    #[must_use]
    pub(crate) fn with_unfinished_summary(mut self, summary: ClientSummary) -> Self {
        self.output = Some(Box::new(HeldOutput::Unfinished(summary)));
        self
    }
    /// Detaches what an aborted run had produced before it failed.
    pub fn take_unfinished_summary(&mut self) -> Option<ClientSummary> {
        match *self
            .output
            .take_if(|output| matches!(**output, HeldOutput::Unfinished(_)))?
        {
            HeldOutput::Completed(summary) | HeldOutput::Unfinished(summary) => Some(summary),
        }
    }
    /// Creates a new [`ClientError`] from an i32 exit code and message.
    ///
    /// If the exit code doesn't map to a known `ExitCode` variant,
    /// [`ExitCode::PartialTransfer`] is used as a fallback.
    ///
    /// This is the primary constructor for backward compatibility with
    /// existing code that uses i32 exit codes.
    pub(crate) fn new(exit_code: i32, message: Message) -> Self {
        let code = ExitCode::from_i32(exit_code).unwrap_or(ExitCode::PartialTransfer);
        Self::with_code(code, message)
    }

    /// Returns the exit code associated with this error.
    #[must_use]
    pub const fn code(&self) -> ExitCode {
        self.exit_code
    }

    /// Returns the exit code as an i32 for backward compatibility.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        self.exit_code.as_i32()
    }

    /// Returns the formatted diagnostic message that should be emitted.
    pub const fn message(&self) -> &Message {
        &self.message
    }

    /// Returns the line upstream prints as `RSYNC_NAME ": <text>"` before the
    /// exit trailer, if this failure has one. The caller prefixes the program
    /// name so the line carries the same brand as the trailer.
    pub fn program_line(&self) -> Option<&str> {
        self.program_lines().first().map(String::as_str)
    }

    /// Returns every line upstream prints as `RSYNC_NAME ": <text>"` before
    /// the exit trailer, in order; empty when this failure has none.
    pub fn program_lines(&self) -> &[String] {
        match self.lead_line.as_deref() {
            Some(LeadLine::Program(lines)) => lines,
            Some(LeadLine::ShellStderrThenProgram(_, line)) => std::slice::from_ref(line),
            _ => &[],
        }
    }

    /// Returns the first line upstream prints verbatim before the exit
    /// trailer, if this failure has one; see [`Self::cause_lines`].
    pub fn cause_line(&self) -> Option<&str> {
        self.cause_lines().first().map(String::as_str)
    }

    /// Returns every line upstream prints verbatim before the exit trailer,
    /// in order; empty when this failure has none.
    pub fn cause_lines(&self) -> &[String] {
        match self.lead_line.as_deref() {
            Some(LeadLine::Cause(lines)) => lines,
            _ => &[],
        }
    }

    /// Returns the bytes a remote shell wrote to stderr before this failure,
    /// to be written verbatim, line endings included.
    pub fn shell_stderr(&self) -> Option<&str> {
        match self.lead_line.as_deref() {
            Some(LeadLine::ShellStderrThenProgram(text, _)) => Some(text),
            _ => None,
        }
    }
}

impl HasExitCode for ClientError {
    fn exit_code(&self) -> ExitCode {
        self.exit_code
    }
}

impl ErrorCodification for ClientError {
    fn error_code(&self) -> u32 {
        match self.exit_code {
            ExitCode::Ok => 0,
            ExitCode::Syntax => 100,
            ExitCode::Protocol => 200,
            ExitCode::FileSelect => 300,
            ExitCode::Unsupported => 400,
            ExitCode::StartClient => 500,
            ExitCode::SocketIo => 1000,
            ExitCode::FileIo => 1100,
            ExitCode::StreamIo => 1200,
            ExitCode::MessageIo => 1300,
            ExitCode::Ipc => 1400,
            ExitCode::Crashed => 1500,
            ExitCode::Terminated => 1600,
            ExitCode::Signal1 => 1900,
            ExitCode::Signal => 2000,
            ExitCode::WaitChild => 2100,
            ExitCode::Malloc => 2200,
            ExitCode::PartialTransfer => 2300,
            ExitCode::Vanished => 2400,
            ExitCode::DeleteLimit => 2500,
            ExitCode::Timeout => 3000,
            ExitCode::ConnectionTimeout => 3500,
            ExitCode::CommandFailed => 12400,
            ExitCode::CommandKilled => 12500,
            ExitCode::CommandRun => 12600,
            ExitCode::CommandNotFound => 12700,
            // A raw child/remote status with no named RERR_* code; encode the
            // raw value into a distinct diagnostic range.
            ExitCode::Other(code) => 900_000u32.wrapping_add(code as u32),
        }
    }

    fn user_message(&self) -> String {
        self.message.to_string()
    }

    fn error_code_name(&self) -> &'static str {
        match self.exit_code {
            ExitCode::Ok => "RERR_OK",
            ExitCode::Syntax => "RERR_SYNTAX",
            ExitCode::Protocol => "RERR_PROTOCOL",
            ExitCode::FileSelect => "RERR_FILESELECT",
            ExitCode::Unsupported => "RERR_UNSUPPORTED",
            ExitCode::StartClient => "RERR_STARTCLIENT",
            ExitCode::SocketIo => "RERR_SOCKETIO",
            ExitCode::FileIo => "RERR_FILEIO",
            ExitCode::StreamIo => "RERR_STREAMIO",
            ExitCode::MessageIo => "RERR_MESSAGEIO",
            ExitCode::Ipc => "RERR_IPC",
            ExitCode::Crashed => "RERR_CRASHED",
            ExitCode::Terminated => "RERR_TERMINATED",
            ExitCode::Signal1 => "RERR_SIGNAL1",
            ExitCode::Signal => "RERR_SIGNAL",
            ExitCode::WaitChild => "RERR_WAITCHILD",
            ExitCode::Malloc => "RERR_MALLOC",
            ExitCode::PartialTransfer => "RERR_PARTIAL",
            ExitCode::Vanished => "RERR_VANISHED",
            ExitCode::DeleteLimit => "RERR_DEL_LIMIT",
            ExitCode::Timeout => "RERR_TIMEOUT",
            ExitCode::ConnectionTimeout => "RERR_CONTIMEOUT",
            ExitCode::CommandFailed => "RERR_CMD_FAILED",
            ExitCode::CommandKilled => "RERR_CMD_KILLED",
            ExitCode::CommandRun => "RERR_CMD_RUN",
            ExitCode::CommandNotFound => "RERR_CMD_NOTFOUND",
            // upstream: log.c:135 rerr_name() returns NULL for an unrecognized
            // code, so it has no RERR_* name.
            ExitCode::Other(_) => "RERR_UNKNOWN",
        }
    }
}

#[cold]
pub(crate) fn missing_operands_error() -> ClientError {
    // Exits 23 (RERR_PARTIAL). Upstream prints usage() and exits RERR_SYNTAX (1)
    // when no operand is given (main.c:2183-2186).
    let code = ExitCode::PartialTransfer;
    let message = rsync_error!(
        code.as_i32(),
        "missing source operands: supply at least one source and a destination"
    )
    .with_role(Role::Client);
    ClientError::with_code(code, message)
}

/// Creates an invalid argument error from an i32 exit code.
///
/// If the exit code doesn't map to a known `ExitCode` variant,
/// [`ExitCode::PartialTransfer`] is used as a fallback.
#[cold]
pub(crate) fn invalid_argument_error(text: &str, exit_code: i32) -> ClientError {
    let code = ExitCode::from_i32(exit_code).unwrap_or(ExitCode::PartialTransfer);
    let message = rsync_error!(code.as_i32(), "{}", text).with_role(Role::Client);
    ClientError::with_code(code, message)
}

/// The report a locally aborted transfer ends on.
///
/// upstream: every fatal site prints its own line with rprintf(FERROR, ...)
/// and then calls exit_cleanup(code), whose log_exit() adds the
/// `rsync error: <description> (code N) at file(line) [role]` trailer
/// (log.c:1220-1246). So the error's text is the cause line and the trailer
/// follows, as for a refused filter rule (exclude.c:133-137, then
/// RERR_SYNTAX). Two aborts print the trailer alone: a shutdown signal, which
/// a client sender's handler ends with exit_cleanup(RERR_SIGNAL)
/// (rsync.c:927), and a receiver site that already printed its own line
/// before exit_cleanup(RERR_FILEIO) - the write, seek, fsync, close or backup
/// of a received file (receiver.c:572-575, :690-716, :1454-1457).
#[cold]
pub(crate) fn local_abort_error(error: &io::Error, exit_code: ExitCode, role: Role) -> ClientError {
    if transfer::shared::is_signal_shutdown(error) || reported_fatal_commit(error) {
        remote_exit_error(exit_code, role)
    } else {
        cause_line_error(error.to_string(), exit_code, role)
    }
}

/// Whether `error` came from a receiver site that has already reported itself
/// and ends the transfer with `RERR_FILEIO`.
pub(crate) fn reported_fatal_commit(error: &std::io::Error) -> bool {
    matches!(
        transfer::temp_guard::CommitDisposition::of(error),
        transfer::temp_guard::CommitDisposition::Abort(_)
    )
}

/// Maps a remote-operand parse failure to a syntax error prefixed by `context`.
///
/// A dash-led host keeps upstream's bare refusal text (main.c:1830-1833), so
/// it reads the same whichever operand carried it.
#[cold]
pub(crate) fn remote_operand_error(context: &str, error: &RemoteOperandParseError) -> ClientError {
    match error {
        RemoteOperandParseError::InvalidHost => invalid_argument_error(&error.to_string(), 1),
        _ => invalid_argument_error(&format!("{context}: {error}"), 1),
    }
}

/// Creates an invalid argument error with a typed exit code.
#[cold]
pub(crate) fn invalid_argument_error_typed(text: &str, exit_code: ExitCode) -> ClientError {
    invalid_argument_error_typed_with_role(text, exit_code, Role::Client)
}

/// Creates a typed-exit-code error tagged with an explicit trailer role.
///
/// upstream: log.c:1242-1243 log_exit() tags the diagnostic with who_am_i()
/// (rsync.c:1074), the local process role, never a bare "client". Remote SSH
/// paths pass the direction-derived role so a push reports `[sender]` and a
/// pull `[receiver]`.
#[cold]
pub(crate) fn invalid_argument_error_typed_with_role(
    text: &str,
    exit_code: ExitCode,
    role: Role,
) -> ClientError {
    let message = rsync_error!(exit_code.as_i32(), "{}", text).with_role(role);
    ClientError::with_code(exit_code, message)
}

/// Builds the final line for a remote/child process exit.
///
/// upstream: log.c:1220-1246 log_exit() renders the winning exit code by its
/// rerr_name (log.c:1233) - or "unexplained error" for an unknown raw code
/// (log.c:1234-1235) - as `rsync error: <name> (code N) at ... [<role>=<ver>]`,
/// or `rsync warning: ...` for RERR_VANISHED.
/// The role is who_am_i() (rsync.c:1074): the local process role, not "client".
///
/// Any stderr the remote/child wrote (genuine ssh-transport diagnostics or the
/// remote rsync's own error lines) is streamed to our stderr in real time by
/// the SSH aux-channel drain, mirroring upstream's inherited ssh fd2
/// passthrough, so it is never re-appended here.
#[cold]
pub(crate) fn remote_exit_error(exit_code: ExitCode, role: Role) -> ClientError {
    ClientError::with_code(exit_code, exit_trailer(exit_code).with_role(role))
}

/// Builds the error for a run the peer ended with `MSG_ERROR_EXIT`, which
/// exits with the peer's code.
///
/// upstream: io.c:2031-2069 - see [`ClientError::ended_by_peer_error_exit`].
#[cold]
pub(crate) fn peer_error_exit_error(exit_code: ExitCode, role: Role) -> ClientError {
    let mut error = remote_exit_error(exit_code, role);
    error.peer_error_exit = true;
    error
}

#[cold]
pub(crate) fn map_local_copy_error(error: LocalCopyError) -> ClientError {
    let exit_code_i32 = error.exit_code();
    match error.into_kind() {
        LocalCopyErrorKind::MissingSourceOperands => missing_operands_error(),
        LocalCopyErrorKind::InvalidArgument(reason) => {
            invalid_argument_error(reason.message(), exit_code_i32)
        }
        LocalCopyErrorKind::Io {
            action,
            path,
            source,
        } => io_error(action, &path, source),
        LocalCopyErrorKind::LinkStatFailed { path, source } => {
            // upstream: flist.c:3038-3039 send_file_list() - a missing source
            // argument is reported by the sender as `link_stat %s failed` via
            // FERROR_XFER and exits RERR_PARTIAL (23). Deliberately not routed through io_error(),
            // whose NotFound branch maps to RERR_VANISHED (24) for files that
            // disappear mid-transfer.
            let code = ExitCode::PartialTransfer;
            let text = format!(
                "link_stat \"{}\" failed: {}",
                path.display(),
                upstream_io_error(&source)
            );
            let message = rsync_error!(code.as_i32(), text).with_role(Role::Sender);
            ClientError::with_code(code, message)
        }
        LocalCopyErrorKind::ChangeDirFailed { path, source } => {
            // upstream: flist.c:707-715 change_pathname() - RERR_PARTIAL (23).
            let code = ExitCode::PartialTransfer;
            let text = format!(
                "change_dir \"{}\" failed: {}",
                path.display(),
                upstream_io_error(&source)
            );
            let message = rsync_error!(code.as_i32(), text).with_role(Role::Sender);
            ClientError::with_code(code, message)
        }
        LocalCopyErrorKind::FilesFromBaseFailed { path, source } => {
            // upstream: flist.c:2876-2880 send_file_list() - the local client
            // is the sender.
            let line = format!(
                "[sender] change_dir {} failed: {}",
                full_fname_as_given(&path),
                upstream_io_error(&source)
            );
            program_line_error(line, ExitCode::FileSelect, Role::Sender)
        }
        LocalCopyErrorKind::DestinationMkdirFailed { path, source } => {
            // upstream: main.c:871-875 get_local_name() runs before the fork,
            // so rsyserr() and log_exit() both name the `Receiver`
            // (rsync.c:1074-1082 who_am_i()).
            let line = format!(
                "[Receiver] mkdir {} failed: {}",
                full_fname_as_given(&path),
                upstream_io_error(&source)
            );
            program_line_error(line, ExitCode::FileIo, Role::PreForkReceiver)
        }
        LocalCopyErrorKind::DestinationEntryFailed {
            entry,
            path,
            source,
        } => {
            // upstream: main.c:809-813, :891-893, :919-922 get_local_name() -
            // `rsyserr(FERROR, errno, "change_dir#N %s failed",
            // full_fname(dest_path))`.
            let name = entered_name(entry, &path);
            let failed = logging::ChangeDirFailed::new(entry.change_dir_step(), &name, &source);
            let line = format!("[Receiver] {failed}");
            program_line_error(line, ExitCode::FileSelect, Role::PreForkReceiver)
        }
        LocalCopyErrorKind::DestinationConflict(conflict) => {
            // upstream: main.c:834-845 get_local_name() - an unprefixed
            // `rprintf(FERROR, ...)`, then `exit_cleanup(RERR_FILESELECT)`.
            remote_exit_error(ExitCode::FileSelect, Role::PreForkReceiver)
                .with_cause_line(conflict.message().to_owned())
        }
        LocalCopyErrorKind::Timeout { duration } => {
            let code = ExitCode::Timeout;
            let text = format!(
                "transfer timed out after {:.3} seconds without progress",
                duration.as_secs_f64()
            );
            let message = rsync_error!(code.as_i32(), text).with_role(Role::Client);
            ClientError::with_code(code, message)
        }
        LocalCopyErrorKind::DeleteLimitExceeded { .. } => {
            // The engine already printed generator.c:3454-3457's `Deletions
            // stopped due to --max-delete limit (%d skipped)` warning. What is
            // left is log_exit()'s trailer: log.c:122 names RERR_DEL_LIMIT `the
            // --max-delete limit stopped deletions`, and a local copy's client
            // is the sending half (main.c:1534), so who_am_i() is `sender`.
            let code = ExitCode::DeleteLimit;
            let message = rsync_error!(code.as_i32(), "the --max-delete limit stopped deletions")
                .with_role(Role::Sender);
            ClientError::with_code(code, message)
        }
        LocalCopyErrorKind::StopAtReached { .. } => {
            let code = ExitCode::from_i32(exit_code_i32).unwrap_or(ExitCode::PartialTransfer);
            let message =
                rsync_error!(code.as_i32(), "stopping at requested limit").with_role(Role::Client);
            ClientError::with_code(code, message)
        }
        LocalCopyErrorKind::PartialTransfer => {
            // upstream: cleanup.c:236-237 maps a set `io_error` to RERR_PARTIAL,
            // whose log.c:120 name `some files/attrs were not transferred
            // (see previous errors)` is printed by the sending half (e.g. an unconvertible --iconv filename), so
            // who_am_i() tags the diagnostic `[sender]`. The per-entry cause
            // was already emitted at the skip site.
            let code = ExitCode::PartialTransfer;
            let message = rsync_error!(
                code.as_i32(),
                "some files/attrs were not transferred (see previous errors)"
            )
            .with_role(Role::Sender);
            ClientError::with_code(code, message)
        }
        LocalCopyErrorKind::Vanished => {
            // upstream: cleanup.c:234-235 maps IOERR_VANISHED to RERR_VANISHED;
            // log.c:121 names it at warning level, from the sending half
            // (main.c:1534), each vanish having been reported at its site.
            let code = ExitCode::Vanished;
            let message =
                crate::rsync_warning!("some files vanished before they could be transferred")
                    .with_code(code.as_i32())
                    .with_role(Role::Sender);
            ClientError::with_code(code, message)
        }
        // upstream: exclude.c:133-137 filter_rule_err() / exclude.c:1373-1379 -
        // the rule error on its own line, then exit_cleanup(RERR_SYNTAX). The
        // per-directory merge file is read by the forked sender while it builds
        // the file list (flist.c:2190 push_local_filters()), so who_am_i()
        // names the sender.
        LocalCopyErrorKind::FilterSyntax { message } => {
            fatal_with_cause(message, ExitCode::Syntax, Role::Sender)
        }
        // upstream: flist.c:2986-2995 - printed bare by the half that builds the
        // file list, then exit_cleanup(RERR_SYNTAX).
        kind @ LocalCopyErrorKind::ParentDirInRelativePath { .. } => {
            fatal_with_cause(kind.to_string(), ExitCode::Syntax, Role::Sender)
        }
        // upstream: main.c:1511 - the local client is the sender when it
        // switches identity.
        LocalCopyErrorKind::CopyAs(failed) => copy_as_error(&failed, Role::Sender),
        // upstream: xattrs.c:1300-1305 - the cause is printed on its own line,
        // then exit_cleanup(RERR_FILEIO) adds log_exit()'s trailer, tagged with
        // the half that hit it.
        LocalCopyErrorKind::FileIo { side, message } => {
            let role = match side {
                LocalCopySide::Sender => Role::Sender,
                LocalCopySide::Generator => Role::Generator,
                LocalCopySide::Receiver => Role::Receiver,
            };
            file_io_error(message, role)
        }
        // upstream: rsync.c:957-959 finish_transfer() - the receiver calls
        // exit_cleanup(RERR_FILEIO) with nothing printed first, because
        // get_backup_name() fails silently (backup.c:498-500), so log_exit()'s
        // line is the whole diagnostic.
        LocalCopyErrorKind::BackupDirFailed => {
            let code = ExitCode::FileIo;
            let message =
                rsync_error!(code.as_i32(), "{}", code.description()).with_role(Role::Receiver);
            ClientError::with_code(code, message)
        }
        // upstream: rsync.c:896 sig_int() - a signal to the process group stops
        // the sender in exit_cleanup(RERR_SIGNAL) and the generator through
        // io.c:619 handle_kill_signal(); each prints its own log_exit() line.
        LocalCopyErrorKind::Interrupted => {
            signal_interrupt_error(Role::Generator).after(signal_interrupt_error(Role::Sender))
        }
    }
}

/// Builds a fatal `RERR_FILEIO` (11) failure: the cause on its own line, then
/// log_exit()'s `error in file IO` trailer tagged with `role`.
///
/// upstream: xattrs.c:1300-1305 get_stat_xattr() - `rprintf(FERROR, ...)`
/// then `exit_cleanup(RERR_FILEIO)`.
#[cold]
fn file_io_error(cause: String, role: Role) -> ClientError {
    fatal_with_cause(cause, ExitCode::FileIo, role)
}

/// Builds a fatal failure printed as upstream's `rprintf(FERROR, cause)` then
/// `exit_cleanup(code)`: the cause on its own line, then log_exit()'s trailer
/// naming `code` and tagged with `role`.
#[cold]
fn fatal_with_cause(cause: String, code: ExitCode, role: Role) -> ClientError {
    let trailer = rsync_error!(code.as_i32(), "{}", code.description()).with_role(role);
    ClientError::with_code(code, trailer).with_cause_line(cause)
}

/// Maps a receiving client's corrupt `--fake-super` destination record to
/// upstream's generator failure, if `error` is one.
///
/// upstream: generator.c:1709-1713 link_stat() -> xattrs.c:1438 x_lstat() ->
/// xattrs.c:1300-1305 - the generator reads the destination, so the trailer
/// names the generator.
pub(crate) fn corrupt_fake_super_destination_error(error: &io::Error) -> Option<ClientError> {
    metadata::is_corrupt_fake_super(error)
        .then(|| file_io_error(error.to_string(), Role::Generator))
}

/// Builds the single signal-abort diagnostic emitted when a transfer is
/// interrupted by SIGINT/SIGTERM/SIGHUP.
///
/// upstream: `rsync.c:sig_int()` calls `exit_cleanup(RERR_SIGNAL)` (20), and
/// `cleanup.c:_exit_cleanup()` routes it through `log.c:log_exit()`, which
/// renders the fixed `rerr_names` entry for `RERR_SIGNAL` (log.c:118) as
/// `rsync error: received SIGINT, SIGTERM, or SIGHUP (code 20) at ... [<role>]`.
/// The three interrupt signals share one message; upstream never names the
/// specific signal here. `role` is the interrupted half, as who_am_i() would
/// report it.
#[cold]
pub(crate) fn signal_interrupt_error(role: Role) -> ClientError {
    let code = ExitCode::Signal;
    let message =
        rsync_error!(code.as_i32(), "received SIGINT, SIGTERM, or SIGHUP").with_role(role);
    ClientError::with_code(code, message)
}

#[cold]
pub(crate) fn compile_filter_error(pattern: &str, error: &dyn fmt::Display) -> ClientError {
    let code = ExitCode::Syntax;
    let text = format!("failed to compile filter pattern '{pattern}': {error}");
    let message = rsync_error!(code.as_i32(), text).with_role(Role::Client);
    ClientError::with_code(code, message)
}

#[cold]
pub(crate) fn io_error(action: &str, path: &Path, error: io::Error) -> ClientError {
    // upstream: flist.c:1750 / sender.c:805 set IOERR_VANISHED for ENOENT and
    // IOERR_GENERAL otherwise; cleanup.c:234-237 turns those into
    // RERR_VANISHED (24) and RERR_PARTIAL (23).
    let code = if error.kind() == io::ErrorKind::NotFound {
        ExitCode::Vanished
    } else {
        ExitCode::PartialTransfer
    };
    let path_display = path.display();
    // upstream: flist.c:1751 / sender.c:806 - rprintf(c, "file has vanished: %s\n",
    // full_fname(...)). full_fname() wraps the path in double quotes (util1.c:1677).
    // Both call sites (send_file_list building the flist and send_files opening a
    // source file) run under am_sender, so who_am_i() yields the `sender` role for
    // vanished (RERR_VANISHED) and per-file read I/O (RERR_PARTIAL) errors alike.
    let text = if error.kind() == io::ErrorKind::NotFound {
        format!("file has vanished: \"{path_display}\"")
    } else {
        format!(
            "failed to {action} '{path_display}': {}",
            upstream_io_error(&error)
        )
    };
    let message = rsync_error!(code.as_i32(), text).with_role(Role::Sender);
    ClientError::with_code(code, message)
}

/// The destination name a `change_dir#N` failure prints.
///
/// upstream: main.c:809-813 prints `full_fname(dest_path)` with the operand as
/// given, so an existing destination named with a trailing slash keeps it;
/// `change_dir#2` lops the slash first (main.c:864) and `change_dir#3` names
/// the parent.
fn entered_name(entry: DestinationEntry, path: &Path) -> String {
    if entry == DestinationEntry::Existing {
        full_fname_as_given(path)
    } else {
        logging::full_fname(path)
    }
}

/// `full_fname()` of a destination operand as given, keeping a trailing slash
/// the cleaned form drops: upstream prints `dest_path` unaltered.
fn full_fname_as_given(path: &Path) -> String {
    let name = logging::full_fname(path);
    let with_slash = path.as_os_str().as_encoded_bytes().ends_with(b"/") && !name.ends_with("/\"");
    match name.strip_suffix('"') {
        Some(unquoted) if with_slash => format!("{unquoted}/\""),
        _ => name,
    }
}

/// Validates a `--temp-dir` argument before transferring, mirroring upstream's
/// receiver-side check.
///
/// upstream: main.c:1118-1133 `do_recv()` stats `tmpdir` and, on failure,
/// `exit_cleanup()`s before any file is transferred:
/// - stat succeeds but the path is not a directory -> `The temp-dir is not a
///   directory: <path>` with `RERR_SYNTAX` (1).
/// - stat fails with `ENOENT` -> `The temp-dir does not exist: <path>` with
///   `RERR_SYNTAX` (1).
/// - any other stat failure -> `Failed to stat temp-dir <path>: <errno>` with
///   `RERR_FILEIO` (11).
///
/// `tmpdir` is a receiver-only option (options.c:3674-3677 forwards `--temp-dir`
/// to the remote only when `am_sender`), so callers invoke this only when the
/// local process receives - a local copy or a pull, never a push. The
/// diagnostic is tagged `Receiver`, upstream's `who_am_i()` in `do_recv()`
/// before its fork.
#[cold]
pub(crate) fn validate_temp_dir(temp_dir: &Path) -> Result<(), ClientError> {
    match fast_io::literal_path(temp_dir).and_then(std::fs::metadata) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(temp_dir_error(
            format!("The temp-dir is not a directory: {}", temp_dir.display()),
            ExitCode::Syntax,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(temp_dir_error(
            format!("The temp-dir does not exist: {}", temp_dir.display()),
            ExitCode::Syntax,
        )),
        Err(error) => Err(temp_dir_error(
            format!(
                "Failed to stat temp-dir {}: {}",
                temp_dir.display(),
                upstream_io_error(&error)
            ),
            ExitCode::FileIo,
        )),
    }
}

/// Validates a `--backup-dir` argument before transferring, mirroring
/// upstream's receiver-side check.
///
/// upstream: main.c:1094-1115 `do_recv()` - a backup directory that is not a
/// directory is `RERR_SYNTAX` (1), any stat failure but `ENOENT` is
/// `RERR_FILEIO` (11). Like `--temp-dir`, callers invoke this only when the
/// local process receives; a relative value resolves against `dest_dir`.
#[cold]
pub(crate) fn validate_backup_dir(backup_dir: &Path, dest_dir: &Path) -> Result<(), ClientError> {
    transfer::check_backup_dir(backup_dir, dest_dir).map_err(|refusal| {
        let code = match refusal {
            transfer::BackupDirRefusal::NotDirectory(_) => ExitCode::Syntax,
            transfer::BackupDirRefusal::Stat(..) => ExitCode::FileIo,
        };
        temp_dir_error(refusal.to_string(), code)
    })
}

/// upstream: main.c:1094-1133 - do_recv() makes both checks before it forks
/// (main.c:1141), so the receiving client is still the lone `Receiver`.
#[cold]
fn temp_dir_error(text: String, code: ExitCode) -> ClientError {
    let role = Role::who_am_i(false, false, ProcessPhase::BeforeFork);
    let message = rsync_error!(code.as_i32(), text).with_role(role);
    ClientError::with_code(code, message)
}

#[cold]
pub(crate) fn socket_error(
    action: &str,
    target: impl fmt::Display,
    error: io::Error,
) -> ClientError {
    let code = ExitCode::SocketIo;
    let text = format!("failed to {action} {target}: {}", upstream_io_error(&error));
    let message = rsync_error!(code.as_i32(), text).with_role(Role::Client);
    ClientError::with_code(code, message)
}

/// Builds the report for a `--contimeout` expiry during `connect(2)`.
///
/// Upstream's `open_socket_out()` calls `exit_cleanup(RERR_CONTIMEOUT)` (exit
/// code 35) when the `SIGALRM` armed by `--contimeout` fires mid-connect,
/// before it reports any address, so only log_exit()'s trailer is printed.
///
/// upstream: socket.c:437-438 open_socket_out() - a failed connect exits
/// RERR_CONTIMEOUT once the alarm has set connect_timeout to -1.
#[cold]
pub(crate) fn connect_timeout_error(role: Role) -> ClientError {
    remote_exit_error(ExitCode::ConnectionTimeout, role)
}

/// Reports that a daemon connection made through a remote shell was not
/// established before `--contimeout` expired.
///
/// upstream: io.c:175-179 `handshake_poll_timeout_ms()` - `rprintf(FERROR,
/// "[%s] connection timed out -- exiting\n", who_am_i());
/// exit_cleanup(RERR_CONTIMEOUT);`
#[cold]
pub(crate) fn connection_timed_out_error() -> ClientError {
    let code = ExitCode::ConnectionTimeout;
    let message =
        rsync_error!(code.as_i32(), "connection timed out -- exiting").with_role(Role::Client);
    ClientError::with_code(code, message)
}

/// Reports the peer closing the protocol stream early, as upstream's two lines:
///
/// ```text
/// rsync: connection unexpectedly closed (<N> bytes received so far) [<role>]
/// rsync error: <rerr_name> (code <exit_code>) at ... [<role>=<version>]
/// ```
///
/// The first line is [`ClientError::program_line`]; the error's message is the
/// trailer. `exit_code` is `RERR_STREAMIO` unless a remote-shell child exited
/// with a worse status, which then names the trailer while the whine stays.
///
/// upstream: io.c:305-309 whine_about_eof() prints the first line, then
/// `exit_cleanup(RERR_STREAMIO)` takes the worse child status (cleanup.c:169-170)
/// and log_exit() prints the second (log.c:1220-1246).
#[cold]
pub fn connection_unexpectedly_closed_error(
    bytes_received: u64,
    exit_code: ExitCode,
    role: Role,
) -> ClientError {
    program_line_error(eof_whine(bytes_received, role), exit_code, role)
}

/// upstream: io.c:305-309 whine_about_eof()'s line.
fn eof_whine(bytes_received: u64, role: Role) -> String {
    format!(
        "connection unexpectedly closed ({bytes_received} bytes received so far) [{}]",
        role.as_str()
    )
}

/// Reports a remote shell that exited before the protocol started.
///
/// The shell prints its own diagnostic (`shell_stderr`, exactly as the shell
/// wrote it - ssh ends each message in `"\r\n"`), the client then
/// finds the stream closed and whines about it, and `exit_cleanup()` takes
/// the shell's status over `RERR_STREAMIO` for the trailer
/// (io.c:305-309, cleanup.c:165-171). An ssh that cannot connect exits 255,
/// which log_exit() names "unexplained error".
#[cold]
#[cfg_attr(not(feature = "embedded-ssh"), allow(dead_code))]
pub(crate) fn remote_shell_failed_error(
    shell_stderr: String,
    exit_code: ExitCode,
    role: Role,
) -> ClientError {
    let mut error = remote_exit_error(exit_code, role);
    error.lead_line = Some(Box::new(LeadLine::ShellStderrThenProgram(
        shell_stderr,
        eof_whine(0, role),
    )));
    error
}

/// Reports a fatal failure upstream announces with one `RSYNC_NAME ": ..."`
/// line before log_exit()'s trailer for `exit_code`.
///
/// upstream: rprintf()/rsyserr() of the cause, then `exit_cleanup()`, whose
/// log_exit() prints the trailer (log.c:1220-1246).
#[cold]
pub(crate) fn program_line_error(line: String, exit_code: ExitCode, role: Role) -> ClientError {
    program_lines_error(vec![line], exit_code, role)
}

/// Reports a fatal failure upstream announces with several
/// `RSYNC_NAME ": ..."` lines before log_exit()'s trailer for `exit_code`.
#[cold]
fn program_lines_error(lines: Vec<String>, exit_code: ExitCode, role: Role) -> ClientError {
    let mut error = remote_exit_error(exit_code, role);
    error.lead_line = Some(Box::new(LeadLine::Program(lines)));
    error
}

/// Reports a daemon host every resolved address of which refused or failed
/// the connection.
///
/// upstream: socket.c:465-476 open_socket_out() - one `rsyserr(FERROR, errno,
/// "failed to connect to %s (%s)", h, addr)` per failed address, in
/// resolution order, then clientserver.c:165-166 `exit_cleanup(RERR_SOCKETIO)`.
#[cold]
pub(crate) fn connect_failure_error(
    host: &str,
    failures: &[(SocketAddr, io::Error)],
    role: Role,
) -> ClientError {
    let who = role.as_str();
    let lines = failures
        .iter()
        .map(|(address, error)| {
            format!(
                "[{who}] failed to connect to {host} ({}): {}",
                address.ip(),
                upstream_io_error(error)
            )
        })
        .collect();
    program_lines_error(lines, ExitCode::SocketIo, role)
}

/// Reports a daemon host name that did not resolve.
///
/// upstream: socket.c:403-407 open_socket_out() - `rprintf(FERROR, RSYNC_NAME
/// ": getaddrinfo: %s %s: %s\n", h, portbuf, gai_strerror(error))`, then
/// `exit_cleanup(RERR_SOCKETIO)`.
#[cold]
pub(crate) fn getaddrinfo_error(
    host: &str,
    port: u16,
    error: &io::Error,
    role: Role,
) -> ClientError {
    let text = error.to_string();
    // std renders a resolver failure as this prefix plus gai_strerror().
    let reason = text
        .strip_prefix("failed to lookup address information: ")
        .unwrap_or(&text);
    program_line_error(
        format!("getaddrinfo: {host} {port}: {reason}"),
        ExitCode::SocketIo,
        role,
    )
}

/// Reports a refused or failed `--copy-as` switch.
///
/// upstream: main.c:275-340 become_copy_as_user() - a bad spec is an
/// unprefixed rprintf(FERROR), a failed call an rsyserr() line, which starts
/// with the program name; every case is exit_cleanup(RERR_SYNTAX).
#[cold]
pub(crate) fn copy_as_error(error: &metadata::CopyAsError, role: Role) -> ClientError {
    let line = error.to_string();
    if error.is_rsyserr() {
        program_line_error(line, ExitCode::Syntax, role)
    } else {
        cause_line_error(line, ExitCode::Syntax, role)
    }
}

/// Reports a fatal failure upstream announces with one unprefixed line before
/// log_exit()'s trailer for `exit_code`.
///
/// upstream: `rprintf(FERROR, ...)` of the cause, then `exit_cleanup()`.
#[cold]
pub(crate) fn cause_line_error(line: String, exit_code: ExitCode, role: Role) -> ClientError {
    remote_exit_error(exit_code, role).with_cause_line(line)
}

/// [`cause_line_error`] for a cause upstream prints with several
/// `rprintf(FERROR, ...)` calls, one line each.
pub(crate) fn cause_lines_error(
    lines: Vec<String>,
    exit_code: ExitCode,
    role: Role,
) -> ClientError {
    remote_exit_error(exit_code, role).with_cause_lines(lines)
}

/// Creates a daemon error from an i32 exit code.
///
/// If the exit code doesn't map to a known `ExitCode` variant,
/// [`ExitCode::PartialTransfer`] is used as a fallback.
#[cold]
pub(crate) fn daemon_error(text: impl Into<String>, exit_code: i32) -> ClientError {
    let code = ExitCode::from_i32(exit_code).unwrap_or(ExitCode::PartialTransfer);
    let message = rsync_error!(code.as_i32(), "{}", text.into()).with_role(Role::Client);
    ClientError::with_code(code, message)
}

/// Reports the fatal failure to agree on a daemon-auth digest with the server.
///
/// upstream: compat.c:388-411 - when `parse_negotiate_str()` finds no mutual
/// name the client prints three lines to stderr and calls
/// `exit_cleanup(RERR_UNSUPPORTED)`. There is no fallback digest on this path:
/// substituting one sends a hash upstream never sends, so callers must surface
/// this rather than continuing.
///
/// `server_list` is echoed verbatim, exactly as upstream echoes its `tmpbuf`.
#[cold]
pub(crate) fn daemon_auth_negotiation_error(server_list: &str) -> ClientError {
    // upstream prints the failure, the peer's list, then our own - the last one
    // rebuilt from `nno->saw` with a leading space, hence "list:" not "list: ".
    eprintln!("Failed to negotiate a daemon auth checksum choice.");
    eprintln!("Server list: {server_list}");
    eprintln!("Client list: {}", supported_daemon_digest_list());

    daemon_error(ExitCode::Unsupported.description(), UNSUPPORTED_EXIT_CODE)
}

#[cold]
pub(crate) fn daemon_protocol_error(text: &str) -> ClientError {
    daemon_error(
        format!("unexpected response from daemon: {text}"),
        PROTOCOL_INCOMPATIBLE_EXIT_CODE,
    )
}

#[cold]
pub(crate) fn daemon_authentication_required_error(reason: &str) -> ClientError {
    let detail = if reason.is_empty() {
        "daemon requires authentication for module listing".to_owned()
    } else {
        format!("daemon requires authentication for module listing: {reason}")
    };

    daemon_error(detail, FEATURE_UNAVAILABLE_EXIT_CODE)
}

#[cold]
pub(crate) fn daemon_authentication_failed_error(reason: Option<&str>) -> ClientError {
    let detail = match reason {
        Some(text) if !text.is_empty() => {
            format!("daemon rejected provided credentials: {text}")
        }
        _ => "daemon rejected provided credentials".to_owned(),
    };

    daemon_error(detail, FEATURE_UNAVAILABLE_EXIT_CODE)
}

#[cold]
pub(crate) fn daemon_access_denied_error(reason: &str) -> ClientError {
    let detail = if reason.is_empty() {
        "daemon denied access to module listing".to_owned()
    } else {
        format!("daemon denied access to module listing: {reason}")
    };

    daemon_error(detail, PARTIAL_TRANSFER_EXIT_CODE)
}

#[cold]
pub(crate) fn daemon_listing_unavailable_error(reason: &str) -> ClientError {
    let trimmed = reason.trim();
    let detail = if trimmed.is_empty() {
        "daemon refused module listing".to_owned()
    } else {
        format!("daemon refused module listing: {trimmed}")
    };

    daemon_error(detail, FEATURE_UNAVAILABLE_EXIT_CODE)
}

/// Reports that an `ssh://` operand was given but the built-in SSH client was
/// not compiled into this build, so the transfer has no transport.
///
/// Without the `embedded-ssh` feature the `ssh://` scheme has no handler: the
/// subprocess ssh path parses `ssh://user@host/path` as a `host:path` spec with
/// host `ssh`, producing a confusing "could not resolve hostname ssh". This
/// surfaces the real cause with an actionable remedy instead. The exit code
/// matches the other feature-unavailable diagnostics ([`ExitCode::Syntax`], via
/// [`FEATURE_UNAVAILABLE_EXIT_CODE`]).
///
/// oc-specific: upstream rsync has no `ssh://` operand scheme.
///
/// Only compiled when `embedded-ssh` is absent - that is the sole configuration
/// in which an `ssh://` operand has no transport and this diagnostic fires.
#[cfg(not(feature = "embedded-ssh"))]
#[cold]
pub(crate) fn ssh_url_requires_embedded_ssh() -> ClientError {
    daemon_error(
        "ssh:// URLs require the built-in SSH client, which is not compiled \
         into this build (rebuild with the 'embedded-ssh' feature). For the \
         standard SSH transport, use a host:path source with -e ssh instead.",
        FEATURE_UNAVAILABLE_EXIT_CODE,
    )
}

/// Reports that a `quic://` operand was given but the QUIC transport was not
/// compiled into this build, so the transfer has no transport.
///
/// Without the `quic` feature the `quic://` scheme is not recognised as a
/// daemon URL, so the operand falls through to the subprocess ssh path, which
/// parses `quic://host/module` as a `host:path` spec with host `quic` and fails
/// with a confusing "could not resolve hostname quic". This surfaces the real
/// cause with an actionable remedy instead. The exit code matches the other
/// feature-unavailable diagnostics ([`ExitCode::Syntax`], via
/// [`FEATURE_UNAVAILABLE_EXIT_CODE`]).
///
/// oc-specific: upstream rsync has no `quic://` operand scheme.
///
/// Only compiled when `quic` is absent - that is the sole configuration in
/// which a `quic://` operand has no transport and this diagnostic fires.
#[cfg(not(feature = "quic"))]
#[cold]
pub(crate) fn quic_url_requires_quic_feature() -> ClientError {
    daemon_error(
        "quic:// URLs require the QUIC transport, which is not compiled into \
         this build (rebuild with the 'quic' feature). For the daemon protocol \
         over TCP, use an rsync:// or host::module target instead.",
        FEATURE_UNAVAILABLE_EXIT_CODE,
    )
}

/// Enables idiomatic error conversion using the `?` operator.
///
/// # Examples
///
/// ```ignore
/// fn do_local_copy() -> Result<(), ClientError> {
///     let result: Result<(), LocalCopyError> = local_copy_plan.execute();
///     result?; // Automatically converts LocalCopyError to ClientError
///     Ok(())
/// }
/// ```
impl From<LocalCopyError> for ClientError {
    fn from(error: LocalCopyError) -> Self {
        map_local_copy_error(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn upstream_io_error_uses_bare_errno_suffix() {
        // upstream rsync renders "<strerror> (<errno>)" (log.c:780), not Rust's
        // "<strerror> (os error <errno>)".
        let err = io::Error::from_raw_os_error(2);
        let text = upstream_io_error(&err);
        assert!(text.ends_with(" (2)"), "got: {text}");
        assert!(!text.contains("os error"), "got: {text}");

        // Errors without an OS errno fall back to the Display string verbatim.
        let custom = io::Error::other("boom");
        assert_eq!(upstream_io_error(&custom), "boom");
    }

    mod exit_codes_tests {
        use super::*;

        #[test]
        fn exit_codes_have_expected_values() {
            assert_eq!(FEATURE_UNAVAILABLE_EXIT_CODE, 1);
            assert_eq!(PROTOCOL_INCOMPATIBLE_EXIT_CODE, 2);
            assert_eq!(FILE_SELECTION_EXIT_CODE, 3);
            assert_eq!(CLIENT_SERVER_PROTOCOL_EXIT_CODE, 5);
            assert_eq!(SOCKET_IO_EXIT_CODE, 10);
            assert_eq!(FILE_IO_EXIT_CODE, 11);
            assert_eq!(IPC_EXIT_CODE, 14);
            assert_eq!(PARTIAL_TRANSFER_EXIT_CODE, 23);
            assert_eq!(ExitCode::DeleteLimit.as_i32(), 25);
            assert_eq!(REMOTE_COMMAND_NOT_FOUND_EXIT_CODE, 127);
        }
    }

    mod client_error_tests {
        use super::*;

        /// upstream: xattrs.c:1300-1305 prints the cause on its own line and
        /// exit_cleanup(RERR_FILEIO) adds log_exit()'s `error in file IO`
        /// trailer, tagged with the half that hit it.
        #[test]
        fn a_file_io_failure_prints_its_cause_then_the_file_io_trailer() {
            for (side, role) in [
                (LocalCopySide::Sender, Role::Sender),
                (LocalCopySide::Generator, Role::Generator),
                (LocalCopySide::Receiver, Role::Receiver),
            ] {
                let cause = "Corrupt user.rsync.%stat xattr attached to \"/d/f\": \"x\"";
                let error = map_local_copy_error(LocalCopyError::file_io(side, cause));
                assert_eq!(error.code(), ExitCode::FileIo);
                assert_eq!(error.cause_line(), Some(cause));
                assert_eq!(error.message().text(), ExitCode::FileIo.description());
                assert_eq!(error.message().role(), Some(role));
            }
        }

        /// upstream: exclude.c:133-137 filter_rule_err() - a rule refused out
        /// of a per-directory merge file is printed bare, then
        /// exit_cleanup(RERR_SYNTAX) adds the trailer. The forked sender reads
        /// that file while building the file list, so who_am_i() is `sender`.
        #[test]
        fn a_per_directory_rule_refusal_prints_the_rule_then_the_sender_syntax_trailer() {
            let cause = "Unknown filter rule: <rule from /t/src/bar/.excl line 1>";
            let error = map_local_copy_error(LocalCopyError::filter_syntax(cause));
            assert_eq!(error.code(), ExitCode::Syntax);
            assert_eq!(error.cause_line(), Some(cause));
            assert_eq!(error.message().text(), ExitCode::Syntax.description());
            assert_eq!(error.message().role(), Some(Role::Sender));
        }

        /// upstream: flist.c:2986-2995 - the refusal is printed bare by the
        /// sender, then exit_cleanup(RERR_SYNTAX) adds the trailer.
        #[test]
        fn a_parent_dir_in_a_relative_path_prints_its_name_then_the_syntax_trailer() {
            let error =
                map_local_copy_error(LocalCopyError::parent_dir_in_relative_path("c/../no"));
            assert_eq!(error.code(), ExitCode::Syntax);
            assert_eq!(
                error.cause_line(),
                Some("found \"..\" dir in relative path: c/../no")
            );
            assert_eq!(error.message().text(), ExitCode::Syntax.description());
            assert_eq!(error.message().role(), Some(Role::Sender));
        }
        #[test]
        fn new_and_accessors() {
            let code = ExitCode::StartClient;
            let message = rsync_error!(code.as_i32(), "test error").with_role(Role::Client);
            let error = ClientError::with_code(code, message);

            assert_eq!(error.exit_code(), code.as_i32());
            assert_eq!(error.code(), code);
            let _ = error.message();
        }

        #[test]
        fn clone() {
            let code = ExitCode::SocketIo;
            let message = rsync_error!(code.as_i32(), "socket error").with_role(Role::Client);
            let error = ClientError::with_code(code, message);
            let cloned = error.clone();

            assert_eq!(error.exit_code(), cloned.exit_code());
            assert_eq!(error.code(), cloned.code());
        }

        #[test]
        fn debug_format() {
            let code = ExitCode::Syntax;
            let message = rsync_error!(code.as_i32(), "debug test").with_role(Role::Client);
            let error = ClientError::with_code(code, message);
            let debug = format!("{error:?}");

            assert!(debug.contains("ClientError"));
            assert!(debug.contains("exit_code"));
        }

        #[test]
        fn display_format() {
            let code = ExitCode::Syntax;
            let message =
                rsync_error!(code.as_i32(), "display test message").with_role(Role::Client);
            let error = ClientError::with_code(code, message);
            let display = format!("{error}");

            assert!(display.contains("display test message"));
        }

        #[test]
        fn new_uses_fallback_for_unknown_code() {
            let message = rsync_error!(999, "unknown code").with_role(Role::Client);
            let error = ClientError::new(999, message);

            assert_eq!(error.code(), ExitCode::PartialTransfer);
        }

        #[test]
        fn has_exit_code_trait() {
            let code = ExitCode::Protocol;
            let message = rsync_error!(code.as_i32(), "test").with_role(Role::Client);
            let error = ClientError::with_code(code, message);

            let trait_code: ExitCode = HasExitCode::exit_code(&error);
            assert_eq!(trait_code, code);
        }

        #[test]
        fn from_local_copy_error() {
            let local_error = LocalCopyError::missing_operands();
            let client_error: ClientError = local_error.into();

            // missing_operands maps to PartialTransfer (23) in ClientError, even
            // though LocalCopyError uses Syntax (1).
            assert_eq!(client_error.code(), ExitCode::PartialTransfer);
        }

        #[test]
        fn from_local_copy_error_timeout() {
            use std::time::Duration;

            let local_error = LocalCopyError::timeout(Duration::from_secs(30));
            let client_error: ClientError = local_error.into();

            assert_eq!(client_error.code(), ExitCode::Timeout);
            assert!(client_error.to_string().contains("timed out"));
        }

        #[test]
        fn from_local_copy_error_delete_limit() {
            let local_error = LocalCopyError::delete_limit_exceeded(5);
            let client_error: ClientError = local_error.into();

            assert_eq!(client_error.code(), ExitCode::DeleteLimit);
            assert!(client_error.to_string().contains("max-delete"));
        }

        #[test]
        fn map_local_copy_error_for_stop_at_reports_message() {
            let deadline = std::time::SystemTime::now();
            let expected_code = LocalCopyError::stop_at_reached(deadline).exit_code();
            let mapped = map_local_copy_error(LocalCopyError::stop_at_reached(deadline));

            assert_eq!(mapped.exit_code(), expected_code);
            assert!(
                mapped.to_string().contains("stopping at requested limit"),
                "{mapped}"
            );
        }
    }

    mod error_factory_tests {
        use super::*;

        #[test]
        fn missing_operands_error_uses_correct_code() {
            let error = missing_operands_error();
            assert_eq!(error.exit_code(), PARTIAL_TRANSFER_EXIT_CODE);
            assert!(error.to_string().contains("missing source operands"));
        }

        #[test]
        fn invalid_argument_error_uses_provided_code() {
            let error = invalid_argument_error("invalid option", FILE_SELECTION_EXIT_CODE);
            assert_eq!(error.exit_code(), FILE_SELECTION_EXIT_CODE);
            assert_eq!(error.code(), ExitCode::FileSelect);
            assert!(error.to_string().contains("invalid option"));
        }

        #[test]
        fn invalid_argument_error_uses_fallback_for_unknown() {
            let error = invalid_argument_error("unknown code", 999);
            assert_eq!(error.code(), ExitCode::PartialTransfer);
            assert!(error.to_string().contains("unknown code"));
        }

        #[test]
        fn invalid_argument_error_typed_uses_exit_code() {
            let error = invalid_argument_error_typed("typed error", ExitCode::FileSelect);
            assert_eq!(error.code(), ExitCode::FileSelect);
            assert!(error.to_string().contains("typed error"));
        }

        /// upstream: main.c:1126-1128 do_recv() - a missing --temp-dir prints
        /// "The temp-dir does not exist: <path>" and exit_cleanup(RERR_SYNTAX=1).
        #[test]
        fn validate_temp_dir_missing_is_syntax_error() {
            let dir = test_support::create_tempdir();
            let missing = dir.path().join("does-not-exist");
            let error = validate_temp_dir(&missing).expect_err("missing temp-dir must error");
            assert_eq!(error.exit_code(), 1);
            assert_eq!(error.code(), ExitCode::Syntax);
            let msg = error.to_string();
            assert!(msg.contains("The temp-dir does not exist:"), "{msg}");
            assert!(msg.contains(&missing.display().to_string()), "{msg}");
            // upstream: main.c:1128 is reached before do_recv() forks; 3.5.2
            // prints `... at main.c(1069) [Receiver=3.5.2]`.
            assert!(msg.contains("[Receiver="), "{msg}");
        }

        /// upstream: main.c:1122-1124 do_recv() - an existing non-directory
        /// prints "The temp-dir is not a directory: <path>" and RERR_SYNTAX.
        #[test]
        fn validate_temp_dir_non_directory_is_syntax_error() {
            let dir = test_support::create_tempdir();
            let file = dir.path().join("a-file");
            std::fs::write(&file, b"x").expect("write");
            let error = validate_temp_dir(&file).expect_err("file temp-dir must error");
            assert_eq!(error.exit_code(), 1);
            assert_eq!(error.code(), ExitCode::Syntax);
            assert!(
                error
                    .to_string()
                    .contains("The temp-dir is not a directory:"),
                "{error}"
            );
        }

        /// upstream: main.c:1118-1121 do_recv() - an existing directory passes
        /// the check without error.
        #[test]
        fn validate_temp_dir_existing_directory_is_ok() {
            let dir = test_support::create_tempdir();
            assert!(validate_temp_dir(dir.path()).is_ok());
        }

        #[test]
        fn compile_filter_error_uses_correct_code() {
            let pattern = "*.txt";
            let parse_error = "invalid regex";
            let error = compile_filter_error(pattern, &parse_error);

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("failed to compile filter pattern"));
            assert!(msg.contains(pattern));
            assert!(msg.contains(parse_error));
        }

        /// upstream: cleanup.c:236-237 - non-NotFound I/O errors map to
        /// RERR_PARTIAL (exit code 23). The per-file read failure is detected
        /// by the sender (sender.c:808-810 send_files), so it carries the
        /// `[sender]` role, not `[client]`.
        #[test]
        fn io_error_non_notfound_uses_partial_transfer_code_and_sender_role() {
            let io_err = io::Error::new(ErrorKind::PermissionDenied, "permission denied");
            let error = io_error("read", Path::new("/test/file.txt"), io_err);

            assert_eq!(error.exit_code(), PARTIAL_TRANSFER_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("failed to read"));
            assert!(msg.contains("/test/file.txt"));
            assert!(msg.contains("[sender="), "{msg}");
        }

        /// upstream: cleanup.c:234-235 - NotFound I/O errors map to
        /// RERR_VANISHED (exit code 24). Upstream emits `file has vanished`
        /// from the sender (flist.c:1751 / sender.c:806), so who_am_i() tags
        /// the diagnostic `[sender]`, not `[client]`.
        #[test]
        fn io_error_notfound_uses_vanished_code_and_sender_role() {
            let io_err = io::Error::new(ErrorKind::NotFound, "file not found");
            let error = io_error("read", Path::new("/test/file.txt"), io_err);

            assert_eq!(error.exit_code(), ExitCode::Vanished.as_i32());
            let msg = error.to_string();
            assert!(msg.contains("file has vanished"));
            assert!(msg.contains("/test/file.txt"));
            assert!(msg.contains("[sender="), "{msg}");
        }

        /// upstream: flist.c:3038 send_file_list() - a missing source argument
        /// (failed link_stat) exits RERR_PARTIAL (23) with `link_stat "%s"
        /// failed`, NOT the RERR_VANISHED (24) "file has vanished" path used
        /// for files that disappear mid-transfer.
        #[test]
        fn map_link_stat_failed_uses_partial_not_vanished() {
            let io_err = io::Error::new(ErrorKind::NotFound, "No such file or directory");
            let local_error =
                LocalCopyError::link_stat_failed(Path::new("/tmp/nope").to_path_buf(), io_err);
            let client_error = map_local_copy_error(local_error);

            assert_eq!(client_error.code(), ExitCode::PartialTransfer);
            let msg = client_error.to_string();
            assert!(msg.contains("link_stat \"/tmp/nope\" failed"), "{msg}");
            assert!(!msg.contains("file has vanished"), "{msg}");
        }

        /// upstream: main.c:871-875 get_local_name() - `rsyserr(FERROR, errno,
        /// "mkdir %s failed", full_fname(dest_path))` then
        /// `exit_cleanup(RERR_FILEIO)`. It runs before the fork, so both the
        /// line and the trailer name the `Receiver`.
        /// upstream: main.c:809-813 prints the existing destination as the
        /// operand was given, so `dest/` keeps its slash; main.c:864 lops it
        /// before `change_dir#2`.
        #[test]
        fn change_dir_1_keeps_the_operands_trailing_slash_and_change_dir_2_drops_it() {
            let eloop = || io::Error::from(ErrorKind::PermissionDenied);
            let line = |entry, path: &str| {
                map_local_copy_error(LocalCopyError::destination_entry_failed(
                    entry,
                    Path::new(path),
                    eloop(),
                ))
                .program_line()
                .map(str::to_owned)
            };
            let tail = upstream_io_error(&eloop());
            assert_eq!(
                line(DestinationEntry::Existing, "/var/dest/"),
                Some(format!(
                    "[Receiver] change_dir#1 \"/var/dest/\" failed: {tail}"
                ))
            );
            assert_eq!(
                line(DestinationEntry::Existing, "/var/dest"),
                Some(format!(
                    "[Receiver] change_dir#1 \"/var/dest\" failed: {tail}"
                ))
            );
            assert_eq!(
                line(DestinationEntry::Created, "/var/new/"),
                Some(format!(
                    "[Receiver] change_dir#2 \"/var/new\" failed: {tail}"
                ))
            );
        }

        #[test]
        fn map_destination_entry_failed_reports_change_dir_3_as_receiver() {
            let temp = tempfile::tempdir().expect("tempdir");
            let parent = temp.path().join("nodir");
            let missing = || std::fs::metadata(&parent).expect_err("parent is missing");
            let local_error = LocalCopyError::destination_entry_failed(
                DestinationEntry::Parent,
                &parent,
                missing(),
            );
            let client_error = map_local_copy_error(local_error);
            assert_eq!(client_error.code(), ExitCode::FileSelect);
            assert_eq!(client_error.exit_code(), 3);
            let expected = format!(
                "[Receiver] change_dir#3 {} failed: {}",
                logging::full_fname(&parent),
                upstream_io_error(&missing())
            );
            assert_eq!(client_error.program_line(), Some(expected.as_str()));
            let msg = client_error.to_string();
            assert!(msg.contains("(code 3)"), "{msg}");
            assert!(msg.contains("[Receiver="), "{msg}");
        }

        #[test]
        fn map_destination_conflict_prints_upstream_cause_unprefixed() {
            use engine::local_copy::DestinationConflict;
            for (conflict, line) in [
                (
                    DestinationConflict::MoreThanOneFile,
                    "ERROR: destination must be a directory when copying more than 1 file",
                ),
                (
                    DestinationConflict::DirectoryOverNonDirectory,
                    "ERROR: cannot overwrite non-directory with a directory",
                ),
            ] {
                let client_error =
                    map_local_copy_error(LocalCopyError::destination_conflict(conflict));
                assert_eq!(client_error.exit_code(), 3);
                assert_eq!(client_error.cause_line(), Some(line));
                assert_eq!(client_error.program_line(), None);
                let msg = client_error.to_string();
                assert!(msg.contains("(code 3)"), "{msg}");
                assert!(msg.contains("[Receiver="), "{msg}");
            }
        }

        #[test]
        fn map_destination_mkdir_failed_reports_file_io_as_receiver() {
            // The errno a failed mkdir reports for a read-only parent.
            #[cfg(unix)]
            let (raw, cause) = (13, "Permission denied (13)");
            // Windows reports ERROR_ACCESS_DENIED (5), which maps to Cygwin
            // EACCES (13) so the message matches 3.5.1 under Cygwin.
            #[cfg(not(unix))]
            let (raw, cause) = (5, "Permission denied (13)");
            let io_err = io::Error::from_raw_os_error(raw);
            let local_error =
                LocalCopyError::destination_mkdir_failed(Path::new("/tmp/ro/new"), io_err);
            let client_error = map_local_copy_error(local_error);

            assert_eq!(client_error.code(), ExitCode::FileIo);
            assert_eq!(client_error.exit_code(), 11);
            assert_eq!(
                client_error.program_line(),
                Some(format!("[Receiver] mkdir \"/tmp/ro/new\" failed: {cause}").as_str())
            );
            let msg = client_error.to_string();
            assert!(msg.contains("(code 11)"), "{msg}");
            assert!(msg.contains("[Receiver="), "{msg}");
        }

        /// upstream: rsync.c:sig_int -> exit_cleanup(RERR_SIGNAL) (20);
        /// log.c:log_exit renders the fixed log.c:118 rerr_names entry
        /// `received SIGINT, SIGTERM, or SIGHUP (code 20)` once per process: the
        /// sender's line first, then the generator's. The per-file RERR_PARTIAL (23) must not leak
        /// into the code shown, and the wording must not read "interrupted by
        /// signal".
        #[test]
        fn map_interrupted_uses_signal_code_and_upstream_wording() {
            let client_error = map_local_copy_error(LocalCopyError::interrupted());

            assert_eq!(client_error.code(), ExitCode::Signal);
            assert_eq!(client_error.exit_code(), 20);
            let sender = client_error.preceding().expect("the sender's line");
            assert!(sender.preceding().is_none());
            for (report, role) in [(sender, "[sender="), (&client_error, "[generator=")] {
                let msg = report.to_string();
                assert!(msg.contains("received SIGINT, SIGTERM, or SIGHUP"), "{msg}");
                assert!(msg.contains("(code 20)"), "{msg}");
                assert!(msg.contains(role), "{msg}");
                assert!(!msg.contains("interrupted by signal"), "{msg}");
                assert!(!msg.contains("(code 23)"), "{msg}");
            }
        }

        #[test]
        fn signal_interrupt_error_matches_map_output() {
            let direct = signal_interrupt_error(Role::Sender);
            assert_eq!(direct.code(), ExitCode::Signal);
            let mapped = map_local_copy_error(LocalCopyError::interrupted());
            assert_eq!(
                Some(direct.to_string()),
                mapped.preceding().map(ToString::to_string)
            );
        }

        #[test]
        fn socket_error_uses_correct_code() {
            let io_err = io::Error::new(ErrorKind::ConnectionRefused, "connection refused");
            let error = socket_error("connect to", "localhost:873", io_err);

            assert_eq!(error.exit_code(), SOCKET_IO_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("failed to connect to localhost:873"));
        }

        /// The whine and the exit trailer are two lines: the whine names the
        /// bytes received and the role, the trailer only the exit code's name.
        /// Backup and monitoring tools grep for the whine verbatim.
        ///
        /// upstream: io.c:305-309 whine_about_eof(), log.c:1220-1246 log_exit().
        #[test]
        fn connection_unexpectedly_closed_splits_whine_from_trailer() {
            let error =
                connection_unexpectedly_closed_error(1024, ExitCode::StreamIo, Role::Sender);
            assert_eq!(error.code(), ExitCode::StreamIo);
            assert_eq!(
                error.program_line(),
                Some("connection unexpectedly closed (1024 bytes received so far) [sender]")
            );
            let trailer = error.to_string();
            assert!(
                trailer.contains("error in rsync protocol data stream (code 12)"),
                "{trailer}"
            );
            assert!(trailer.contains("[sender="), "{trailer}");
            assert!(!trailer.contains("unexpectedly closed"), "{trailer}");
        }
        /// A remote shell that failed to connect: its own line, the whine,
        /// then the trailer for its status 255 (io.c:305-309,
        /// cleanup.c:165-171), as rsync 3.5.1 prints them over a failing ssh.
        #[test]
        fn a_failed_remote_shell_prints_its_line_the_whine_and_its_status() {
            let error = remote_shell_failed_error(
                "ssh: Could not resolve hostname nope: Name or service not known\r\n".to_owned(),
                ExitCode::from_raw(255),
                Role::Sender,
            );
            assert_eq!(error.exit_code(), 255);
            assert_eq!(
                error.shell_stderr(),
                Some("ssh: Could not resolve hostname nope: Name or service not known\r\n")
            );
            assert_eq!(error.cause_line(), None);
            assert_eq!(
                error.program_line(),
                Some("connection unexpectedly closed (0 bytes received so far) [sender]")
            );
            let trailer = error.to_string();
            assert!(
                trailer.contains("unexplained error (code 255)"),
                "{trailer}"
            );
            assert!(trailer.contains("[sender="), "{trailer}");
        }

        /// A worse remote-shell status names the trailer; the whine is
        /// printed regardless (cleanup.c:169-170 picks the code after it).
        #[test]
        fn connection_unexpectedly_closed_keeps_whine_under_a_worse_code() {
            let error =
                connection_unexpectedly_closed_error(0, ExitCode::CommandNotFound, Role::Receiver);
            assert_eq!(error.exit_code(), 127);
            assert_eq!(
                error.program_line(),
                Some("connection unexpectedly closed (0 bytes received so far) [receiver]")
            );
            assert!(
                error
                    .to_string()
                    .contains("remote command not found (code 127)"),
                "{error}"
            );
        }
        #[test]
        fn other_errors_have_no_program_line() {
            assert_eq!(
                remote_exit_error(ExitCode::StreamIo, Role::Sender).program_line(),
                None
            );
        }
        /// A raw remote/child exit (`ExitCode::Other`) must render upstream's
        /// canonical `log_exit()` line: the rerr_name fallback "unexplained
        /// error" plus the raw `(code N)` suffix, tagged with the local process
        /// role - never a bare `[client]`.
        ///
        /// upstream: log.c:1242 - `rsync error: %s (code %d) at %s(%d) [%s=%s]`
        /// where the name comes from rerr_name()/"unexplained error" (log.c:1233-1235)
        /// and the role from who_am_i() (rsync.c:1074).
        #[test]
        fn remote_exit_error_renders_unexplained_error_with_sender_role() {
            let error = remote_exit_error(ExitCode::Other(42), Role::Sender);

            assert_eq!(error.exit_code(), 42);
            assert_eq!(error.code(), ExitCode::Other(42));

            let rendered = error.to_string();
            assert!(
                rendered.contains("unexplained error (code 42)"),
                "missing upstream phrasing: {rendered}"
            );
            assert!(
                rendered.contains("[sender="),
                "must carry the local role, not [client]: {rendered}"
            );
            assert!(
                !rendered.contains("connection unexpectedly closed"),
                "must not merge the EOF whine into the error line: {rendered}"
            );
        }

        /// A raw exit 6 has no name in upstream: `errcode.h` defines no code 6
        /// and `rerr_names` has no entry for it, so `log_exit()` renders the
        /// "unexplained error" fallback with the raw code.
        ///
        /// upstream: errcode.h:29-31 (5 then 10), log.c:1233-1235
        #[test]
        fn remote_exit_6_renders_unexplained_error() {
            let error = remote_exit_error(ExitCode::from_raw(6), Role::Sender);
            assert_eq!(error.exit_code(), 6);
            assert_eq!(error.code(), ExitCode::Other(6));
            let rendered = error.to_string();
            assert!(
                rendered.contains("unexplained error (code 6)"),
                "exit 6 must use upstream's unnamed-code text: {rendered}"
            );
        }
        /// A pull tags the diagnostic with the receiver role, and a named exit
        /// code (here RERR_STREAMIO) renders its rerr_name, mirroring
        /// `log_exit()` for both winning-code paths.
        #[test]
        fn remote_exit_error_uses_receiver_role_and_named_rerr() {
            let error = remote_exit_error(ExitCode::StreamIo, Role::Receiver);
            let rendered = error.to_string();
            assert!(
                rendered.contains("error in rsync protocol data stream (code 12)"),
                "missing rerr_name: {rendered}"
            );
            assert!(rendered.contains("[receiver="), "missing role: {rendered}");
        }

        /// The remote child writes its stderr straight to ours, so it is never
        /// merged into this error line: the rendered text is exactly the
        /// rerr_name and role, with no trailing stderr echo.
        #[test]
        fn remote_exit_error_never_appends_stderr_context() {
            let error = remote_exit_error(ExitCode::Other(42), Role::Sender);
            let rendered = error.to_string();
            assert!(
                rendered.contains("unexplained error (code 42)"),
                "rerr_name must stand alone: {rendered}"
            );
            assert!(
                !rendered.contains("SSH stderr"),
                "captured ssh stderr must not be re-appended: {rendered}"
            );
        }

        #[test]
        fn daemon_error_uses_provided_code() {
            let code = ExitCode::Crashed.as_i32();
            let error = daemon_error("test daemon error", code);
            assert_eq!(error.exit_code(), code);
            assert_eq!(error.code(), ExitCode::Crashed);
            assert!(error.to_string().contains("test daemon error"));
        }

        #[test]
        fn daemon_error_uses_fallback_for_unknown() {
            let error = daemon_error("unknown daemon error", 999);
            assert_eq!(error.code(), ExitCode::PartialTransfer);
            assert!(error.to_string().contains("unknown daemon error"));
        }

        #[test]
        fn daemon_protocol_error_uses_correct_code() {
            let error = daemon_protocol_error("malformed response");

            assert_eq!(error.exit_code(), PROTOCOL_INCOMPATIBLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("unexpected response from daemon"));
            assert!(msg.contains("malformed response"));
        }

        #[test]
        fn daemon_authentication_required_error_with_empty_reason() {
            let error = daemon_authentication_required_error("");

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("daemon requires authentication for module listing"));
            assert!(!msg.contains("module listing: "));
        }

        #[test]
        fn daemon_authentication_required_error_with_reason() {
            let error = daemon_authentication_required_error("password required");

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("module listing: password required"));
        }

        #[test]
        fn daemon_authentication_failed_error_with_none() {
            let error = daemon_authentication_failed_error(None);

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("daemon rejected provided credentials"));
            assert!(!msg.contains("credentials: "));
        }

        #[test]
        fn daemon_authentication_failed_error_with_empty_string() {
            let error = daemon_authentication_failed_error(Some(""));

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("daemon rejected provided credentials"));
            assert!(!msg.contains("credentials: "));
        }

        #[test]
        fn daemon_authentication_failed_error_with_reason() {
            let error = daemon_authentication_failed_error(Some("wrong password"));

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("credentials: wrong password"));
        }

        #[test]
        fn daemon_access_denied_error_with_empty_reason() {
            let error = daemon_access_denied_error("");

            assert_eq!(error.exit_code(), PARTIAL_TRANSFER_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("daemon denied access to module listing"));
            assert!(!msg.contains("listing: "));
        }

        #[test]
        fn daemon_access_denied_error_with_reason() {
            let error = daemon_access_denied_error("IP not allowed");

            assert_eq!(error.exit_code(), PARTIAL_TRANSFER_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("listing: IP not allowed"));
        }

        #[test]
        fn daemon_listing_unavailable_error_with_empty_reason() {
            let error = daemon_listing_unavailable_error("");

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("daemon refused module listing"));
            assert!(!msg.contains("listing: "));
        }

        #[test]
        fn daemon_listing_unavailable_error_with_whitespace_reason() {
            let error = daemon_listing_unavailable_error("   ");

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("daemon refused module listing"));
            assert!(!msg.contains("listing: "));
        }

        #[cfg(not(feature = "embedded-ssh"))]
        #[test]
        fn ssh_url_requires_embedded_ssh_is_actionable() {
            let error = ssh_url_requires_embedded_ssh();

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("ssh:// URLs require the built-in SSH client"));
            assert!(msg.contains("embedded-ssh"));
            assert!(msg.contains("-e ssh"));
        }

        #[cfg(not(feature = "quic"))]
        #[test]
        fn quic_url_requires_quic_feature_is_actionable() {
            let error = quic_url_requires_quic_feature();

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("quic:// URLs require the QUIC transport"));
            assert!(msg.contains("'quic' feature"));
            assert!(msg.contains("rsync://"));
        }

        #[test]
        fn daemon_listing_unavailable_error_with_reason() {
            let error = daemon_listing_unavailable_error("listing disabled");

            assert_eq!(error.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
            let msg = error.to_string();
            assert!(msg.contains("listing: listing disabled"));
        }
    }
}
