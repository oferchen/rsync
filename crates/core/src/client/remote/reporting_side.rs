//! Which upstream process reports a failed remote transfer.
//!
//! A pushing upstream client is one process, the sender. A pulling client
//! receives the file list as one process (`who_am_i()` = `"Receiver"`), then
//! forks in `do_recv()` (main.c:1141): the child becomes the receiver and the
//! parent the generator, and each reports its own failures (rsync.c:1074-1082).
//! oc runs both halves in one context, so it names the process upstream would
//! from the [`ForkPoint`] the receiver marks.
//!
//! [`local_failure_error`] is the one class mapping both the remote-shell and
//! the daemon transports use for a failure of the client's own half.

use std::io;

use engine::local_copy::upstream_io_error;
use protocol::wire::CodecFailure;

use crate::client::error::{
    ClientError, cause_line_error, connection_unexpectedly_closed_error, copy_as_error,
    local_abort_error, program_line_error, remote_exit_error,
};
use crate::exit_code::{ExitCode, merge_exit_status};
use crate::message::{ProcessPhase, Role};
use crate::server::{
    DestRootMkdirError, DestRootSelectError, FilesFromBaseError, ForkPoint, SafeReadError,
    TimeoutExpired,
};

/// The process that reports a failure, by the client's role and, on a pull,
/// the side of upstream's fork the failure struck.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReportingSide {
    /// A pushing client: one process, the sender.
    Sender,
    /// A pulling client before the fork: the lone `Receiver`.
    PreFork,
    /// A pulling client after the fork, with the raw bytes the generator read.
    PostFork {
        /// The generator's `stats.total_read` when the stream ended.
        generator_read: u64,
    },
}

impl ReportingSide {
    /// The side a client of `local_role` is on once its transfer stopped.
    pub(crate) fn of(local_role: Role, fork_point: &ForkPoint) -> Self {
        match (local_role, fork_point.total_read_at_fork()) {
            (Role::Sender, _) => Self::Sender,
            (_, None) => Self::PreFork,
            (_, Some(generator_read)) => Self::PostFork { generator_read },
        }
    }

    /// The process whose exit trailer closes the run: after the fork the
    /// generator, the parent, is the last to exit (main.c:1236).
    pub(crate) const fn exit_role(self) -> Role {
        self.who_am_i(ProcessPhase::ForkedGenerator)
    }

    /// The process that hits a failure of the client's own receive: the
    /// receiver child once forked.
    pub(crate) const fn local_role(self) -> Role {
        self.who_am_i(ProcessPhase::ForkedReceiver)
    }

    /// upstream's `who_am_i()` on this side of the fork, `forked` being the
    /// half that reports once there are two.
    const fn who_am_i(self, forked: ProcessPhase) -> Role {
        match self {
            Self::Sender => Role::who_am_i(false, true, ProcessPhase::BeforeFork),
            Self::PreFork => Role::who_am_i(false, false, ProcessPhase::BeforeFork),
            Self::PostFork { .. } => Role::who_am_i(false, false, forked),
        }
    }

    /// Completes the report of a fatal failure in the client's own receive.
    ///
    /// upstream: cleanup.c:261-277 - a receiver child exiting with any code but
    /// `RERR_SOCKETIO`, `RERR_STREAMIO`, `RERR_SIGNAL1` or `RERR_TIMEOUT` sends
    /// `MSG_ERROR_EXIT`, and the generator exits silently with that code. For
    /// those four it sends nothing, so the generator meets end-of-file on the
    /// error pipe, whines with its own read count and exits `RERR_STREAMIO`
    /// (io.c:305-309), after the receiver's report.
    ///
    /// `generator_exit` is the generator's code, `RERR_STREAMIO` or the
    /// remote-shell child's worse status (cleanup.c:165-171).
    pub(crate) fn finish(self, report: ClientError, generator_exit: ExitCode) -> ClientError {
        match self {
            Self::PostFork { generator_read }
                if crate::exit_code::receiver_exit_is_unannounced(report.code()) =>
            {
                connection_unexpectedly_closed_error(
                    generator_read,
                    generator_exit,
                    Role::Generator,
                )
                .after(report)
            }
            _ => report,
        }
    }
}

/// Reports a merge file that ended the run in the process `role`.
///
/// upstream: exclude.c parse_filter_file() - rsyserr(), or rprintf() for a name
/// that came out of a file, then exit_cleanup(RERR_FILEIO).
pub(crate) fn merge_stop_error(stop: &filters::PerDirMergeStop, role: Role) -> ClientError {
    if stop.is_bare() {
        cause_line_error(stop.to_string(), ExitCode::FileIo, role)
    } else {
        program_line_error(format!("[{role}] {stop}"), ExitCode::FileIo, role)
    }
}

/// Maps a failure of the client's own half of a transfer to upstream's report.
///
/// `child_exit` is the remote-shell child's status, `None` on a daemon socket;
/// exit_cleanup() keeps the worse of it and the local code (cleanup.c:165-171).
/// `io_timeout` is the client's own `--timeout` in seconds.
pub(crate) fn local_failure_error(
    error: &io::Error,
    child_exit: Option<ExitCode>,
    side: ReportingSide,
    bytes_received: u64,
    io_timeout: Option<u64>,
) -> ClientError {
    let role = side.local_role();
    let who = role.as_str();
    let worse = |code: ExitCode| child_exit.map_or(code, |child| merge_exit_status(code, child));
    // upstream: main.c:1511 and :1546 client_run() - the switch happens
    // before either side forks, in the process who_am_i() names.
    if let Some(failed) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<metadata::CopyAsError>())
    {
        return copy_as_error(failed, role);
    }
    // upstream: main.c:871-875 get_local_name() - rsyserr() then
    // exit_cleanup(RERR_FILEIO), before the remote sender has finished.
    if let Some(failed) = DestRootMkdirError::of(error) {
        let line = format!(
            "[{who}] mkdir {} failed: {}",
            failed.fname(),
            upstream_io_error(failed.source_error())
        );
        return program_line_error(line, ExitCode::FileIo, role);
    }
    // upstream: main.c:847-852 and :919-923 get_local_name() - rsyserr()
    // then exit_cleanup(RERR_FILESELECT) when the destination cannot be
    // stat()ed for any reason but its absence, or its parent cannot be
    // entered.
    if let Some(failed) = DestRootSelectError::of(error) {
        return program_line_error(format!("[{who}] {failed}"), ExitCode::FileSelect, role);
    }
    // upstream: flist.c:2876-2880 send_file_list() - rsyserr() then
    // exit_cleanup(RERR_FILESELECT) when the `--files-from` source argument
    // cannot be entered.
    if let Some(failed) = FilesFromBaseError::of(error) {
        return program_line_error(format!("[{who}] {failed}"), ExitCode::FileSelect, role);
    }
    // The receiving side reads per-directory filter files only in its delete
    // pass, which is the generator's.
    if let Some(stop) = filters::PerDirMergeStop::of(error) {
        let role = match side {
            ReportingSide::PostFork { .. } => Role::Generator,
            _ => role,
        };
        return merge_stop_error(stop, role);
    }
    // upstream: token.c - a compression library failure is
    // rprintf(FERROR, ...) of a fixed line, then exit_cleanup(RERR_STREAMIO).
    if let Some(failed) = CodecFailure::of(error) {
        let report = cause_line_error(failed.to_string(), ExitCode::StreamIo, role);
        return side.finish(report, ExitCode::StreamIo);
    }
    // upstream: io.c:288-310 whine_about_eof() - the peer closed the stream.
    // The forked receiver cannot reap the parent's child, so only a lone
    // receiver takes its status.
    if error.kind() == io::ErrorKind::UnexpectedEof {
        let own = match side {
            ReportingSide::PostFork { .. } => ExitCode::StreamIo,
            _ => worse(ExitCode::StreamIo),
        };
        let report = connection_unexpectedly_closed_error(bytes_received, own, role);
        return side.finish(report, worse(ExitCode::StreamIo));
    }
    // upstream: io.c:1031-1037 perform_io() - a failed write of the peer's
    // stream is rsyserr(FERROR_SOCKET, errno, "write error") and
    // exit_cleanup(RERR_SOCKETIO), whatever errno the write returned.
    if let Some(failed) = crate::server::PeerWriteError::of(error) {
        // upstream: main.c:1141 do_recv() - after the fork the generator, the
        // parent, is the process that writes the peer's stream, so a failed
        // write is its report and its exit, folded with the remote shell's
        // status (cleanup.c:165-171). The receiver child meets the closed
        // stream on its own read (io.c:305-309) and exits 12, which is not
        // the client's exit.
        if let ReportingSide::PostFork { .. } = side {
            let line = format!(
                "[{}] write error: {}",
                Role::Generator.as_str(),
                upstream_io_error(failed)
            );
            let report = program_line_error(line, worse(ExitCode::SocketIo), Role::Generator);
            let receiver_eof =
                connection_unexpectedly_closed_error(bytes_received, ExitCode::StreamIo, role);
            return report.after(receiver_eof);
        }
        let line = format!("[{who}] write error: {}", upstream_io_error(failed));
        let report = program_line_error(line, worse(ExitCode::SocketIo), role);
        return side.finish(report, ExitCode::StreamIo);
    }
    // upstream: io.c perform_io() - `rprintf(FERROR, "stopping at requested
    // limit\n")`, then exit_cleanup(RERR_TIMEOUT).
    if transfer::shared::is_stop_time_reached(error) {
        return timed_out_error(side, |role| {
            cause_line_error(error.to_string(), ExitCode::Timeout, role)
        });
    }
    // upstream: io.c:265-272 check_timeout() - no input within the timeout,
    // which may be the daemon's. The line has the seconds without any I/O.
    let wait_ended = matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    );
    let own_timeout = io_timeout.filter(|_| wait_ended);
    if let Some(seconds) = TimeoutExpired::idle_secs(error).or(own_timeout) {
        return timed_out_error(side, |role| process_timeout_error(role, seconds));
    }
    // upstream: io.c:357-364 safe_read() - before multiplexed I/O starts a
    // failed read is RERR_STREAMIO, not perform_io()'s RERR_SOCKETIO.
    if let Some(failed) = SafeReadError::of(error) {
        let line = format!(
            "[{who}] safe_read failed to read {} bytes: {}",
            failed.requested(),
            upstream_io_error(failed.source_error())
        );
        let report = program_line_error(line, ExitCode::StreamIo, role);
        return side.finish(report, ExitCode::StreamIo);
    }
    // upstream: a RERR_PROTOCOL refusal is rprintf(FERROR, <line>) then
    // exit_cleanup(RERR_PROTOCOL), e.g. exclude.c:1944-1946 and
    // hlink.c:141-149; the line stands bare above log_exit()'s trailer. A
    // bare exit_cleanup(RERR_PROTOCOL) prints the trailer alone.
    if let Some(violation) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<protocol::ProtocolViolation>())
    {
        // upstream: generator.c:2091-2093 - a violation the receiving side's
        // generator raises is reported by that process, under its own role.
        let role = match side {
            ReportingSide::PostFork { .. } if violation.raised_by_generator() => Role::Generator,
            _ => role,
        };
        let report = match violation.cause_line() {
            Some(line) => cause_line_error(line.to_owned(), ExitCode::Protocol, role),
            None => remote_exit_error(ExitCode::Protocol, role),
        };
        return side.finish(report, ExitCode::Protocol);
    }
    // upstream: io.c:994-1016 perform_io() - a failed read of the peer's
    // stream is rsyserr(FERROR_SOCKET, errno, "read error") and
    // exit_cleanup(RERR_SOCKETIO).
    if logging::upstream_errno(error).is_some()
        && matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
        )
    {
        let line = format!("[{who}] read error: {}", upstream_io_error(error));
        let report = program_line_error(line, worse(ExitCode::SocketIo), role);
        return side.finish(report, ExitCode::StreamIo);
    }
    let transfer_exit = ExitCode::from_io_error(error);
    // upstream: cleanup.c:129-134 keeps the first exit code, and
    // cleanup.c:165-171 folds in the child's status only if a WNOHANG poll
    // finds it already gone. A failure the client raises itself - a refused
    // filter rule (exclude.c:1944-1946), an unenterable destination
    // (main.c:810-813), a --checksum-choice the file list cannot use
    // (checksum.c:637-639) - leaves the remote side blocked on its input, so
    // the poll finds it running and the local code stands. A status learned
    // only after the stream closed - the embedded transport's exit report -
    // is that child's own EOF code (12) instead, so only a failure of the
    // stream itself means the peer went first.
    let peer_went_first = matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::WriteZero
    );
    let exit = if peer_went_first {
        worse(transfer_exit)
    } else {
        transfer_exit
    };
    let report = if exit == transfer_exit {
        local_abort_error(error, transfer_exit, role)
    } else {
        remote_exit_error(exit, side.exit_role())
    };
    side.finish(report, ExitCode::StreamIo)
}

/// Reports a run that ended with `RERR_TIMEOUT`: a peer silent for longer than
/// `--timeout`, or the `--stop-at` time. `line` is the cause as the process of
/// the given role prints it.
///
/// Both processes of a pull look at the stop time. The report is the one of
/// the generator, whose code is the run's.
///
/// upstream: io.c:262-272 check_timeout() returns early for `am_receiver`, so
/// once forked it is the generator that times out. Its exit_cleanup() then
/// sends the receiver SIGUSR1 (cleanup.c:221-222), whose handler exits
/// `RERR_SIGNAL1` with its own trailer (main.c:1878-1882); the generator's
/// `RERR_TIMEOUT` is the run's exit code.
fn timed_out_error(side: ReportingSide, cause: impl Fn(Role) -> ClientError) -> ClientError {
    match side {
        ReportingSide::PostFork { .. } => remote_exit_error(ExitCode::Signal1, Role::Receiver)
            .with_exit_code(ExitCode::Timeout)
            .after(cause(Role::Generator)),
        _ => cause(side.local_role()),
    }
}

/// The line and exit code of the one process that times out.
///
/// upstream: io.c check_timeout()
pub(super) fn process_timeout_error(role: Role, seconds: u64) -> ClientError {
    let line = format!("[{role}] io timeout after {seconds} seconds -- exiting");
    cause_line_error(line, ExitCode::Timeout, role)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::error::remote_exit_error;

    fn forked_at(total_read: u64) -> ForkPoint {
        let point = ForkPoint::default();
        point.mark(total_read);
        point
    }

    #[test]
    fn a_push_is_always_the_sender() {
        assert_eq!(
            ReportingSide::of(Role::Sender, &forked_at(10)),
            ReportingSide::Sender
        );
    }

    #[test]
    fn a_pull_is_the_lone_receiver_until_the_fork() {
        let side = ReportingSide::of(Role::PreForkReceiver, &ForkPoint::default());
        assert_eq!(side, ReportingSide::PreFork);
        assert_eq!(side.exit_role().as_str(), "Receiver");
        assert_eq!(side.local_role().as_str(), "Receiver");
    }

    #[test]
    fn after_the_fork_the_receiver_fails_and_the_generator_exits() {
        let side = ReportingSide::of(Role::PreForkReceiver, &forked_at(58));
        assert_eq!(side, ReportingSide::PostFork { generator_read: 58 });
        assert_eq!(side.local_role(), Role::Receiver);
        assert_eq!(side.exit_role(), Role::Generator);
    }

    /// The four codes cleanup.c:262-263 keeps off the error pipe leave the
    /// generator to whine and exit 12 after the receiver's own report.
    #[test]
    fn a_stream_class_failure_after_the_fork_ends_on_the_generator_whine() {
        let side = ReportingSide::PostFork { generator_read: 79 };
        for code in [
            ExitCode::SocketIo,
            ExitCode::StreamIo,
            ExitCode::Signal1,
            ExitCode::Timeout,
        ] {
            let report = side.finish(remote_exit_error(code, Role::Receiver), ExitCode::StreamIo);
            assert_eq!(report.code(), ExitCode::StreamIo, "{code:?}");
            assert_eq!(
                report.program_line(),
                Some("connection unexpectedly closed (79 bytes received so far) [generator]")
            );
            assert!(report.to_string().contains("[generator="), "{report}");
            let earlier = report.preceding().expect("receiver report first");
            assert_eq!(earlier.code(), code);
            assert!(earlier.to_string().contains("[receiver="), "{earlier}");
        }
    }

    /// Any other code reaches the generator as MSG_ERROR_EXIT, which exits
    /// with it silently.
    #[test]
    fn other_failures_after_the_fork_end_on_the_receiver_report() {
        let side = ReportingSide::PostFork { generator_read: 79 };
        let report = side.finish(
            remote_exit_error(ExitCode::FileIo, Role::Receiver),
            ExitCode::StreamIo,
        );
        assert_eq!(report.code(), ExitCode::FileIo);
        assert!(report.preceding().is_none());
    }

    /// After the fork a closed stream reaches both processes: the receiver
    /// whines with its own count and 12, the generator with the count it
    /// inherited, and the run takes the worse of 12 and the child's status
    /// (cleanup.c:165-171), which the receiver child cannot reap.
    #[test]
    fn an_eof_after_the_fork_reports_receiver_then_generator() {
        let eof = io::Error::from(io::ErrorKind::UnexpectedEof);
        let side = ReportingSide::PostFork { generator_read: 58 };
        let report = local_failure_error(&eof, Some(ExitCode::Signal), side, 1954, None);
        assert_eq!(report.code(), ExitCode::Signal);
        assert_eq!(
            report.program_line(),
            Some("connection unexpectedly closed (58 bytes received so far) [generator]")
        );
        let receiver = report.preceding().expect("the receiver reports first");
        assert_eq!(receiver.code(), ExitCode::StreamIo);
        assert_eq!(
            receiver.program_line(),
            Some("connection unexpectedly closed (1954 bytes received so far) [receiver]")
        );
    }

    /// A connection that the system gives up is a read error (10) with the
    /// system's text, also when `--timeout` is set. Only an expired
    /// `--timeout` is 30.
    #[test]
    fn a_lost_peer_is_a_read_error_and_not_a_timeout() {
        let lost = fast_io::connection_timed_out();
        for io_timeout in [None, Some(9)] {
            let report = local_failure_error(&lost, None, ReportingSide::Sender, 7, io_timeout);
            assert_eq!(report.code(), ExitCode::SocketIo);
            let line = report.program_line().expect("a line");
            assert!(line.starts_with("[sender] read error: "), "{line}");
        }
        let expired = io::Error::from(io::ErrorKind::TimedOut);
        let report = local_failure_error(&expired, None, ReportingSide::Sender, 7, Some(9));
        assert_eq!(report.code(), ExitCode::Timeout);
    }

    /// WHY: a daemon can end the run with its own timeout. The user must see exit
    /// code 30, also without a `--timeout`, and the time that has really passed.
    #[test]
    fn the_timeout_of_the_daemon_is_reported_with_its_own_time() {
        for io_timeout in [None, Some(60)] {
            for (side, who) in [
                (ReportingSide::PreFork, "Receiver"),
                (ReportingSide::PostFork { generator_read: 26 }, "generator"),
            ] {
                let expired = TimeoutExpired::error(who, 5);
                let report = local_failure_error(&expired, None, side, 26, io_timeout);
                assert_eq!(report.code(), ExitCode::Timeout, "{report}");
                let first = report.preceding().unwrap_or(&report);
                let line = format!("[{who}] io timeout after 5 seconds -- exiting");
                assert_eq!(first.cause_line(), Some(line.as_str()));
            }
        }
    }

    /// Before the fork the lone `Receiver` reads the stream; a reset there is
    /// its `read error` and RERR_SOCKETIO, with nobody after it.
    #[test]
    fn a_reset_before_the_fork_is_the_receivers_read_error() {
        let reset = io::Error::from_raw_os_error(if cfg!(windows) {
            10054
        } else if cfg!(target_os = "linux") {
            104
        } else {
            54
        });
        let report = local_failure_error(&reset, None, ReportingSide::PreFork, 10, None);
        assert_eq!(report.code(), ExitCode::SocketIo);
        let line = report.program_line().expect("read error line");
        assert!(line.starts_with("[Receiver] read error: "), "{line}");
        assert!(report.preceding().is_none());
    }

    /// WHY: io.c:1031-1037 reports a failed write as `write error` with that
    /// write's errno and RERR_SOCKETIO, whatever the errno: a reset met by a
    /// write is not a `read error`, and a broken pipe is not a bare cause.
    #[cfg(unix)]
    #[test]
    fn a_failed_write_is_the_writers_write_error() {
        let reset = if cfg!(target_os = "linux") { 104 } else { 54 };
        for errno in [32, reset] {
            for (side, who) in [
                (ReportingSide::Sender, "sender"),
                (ReportingSide::PreFork, "Receiver"),
            ] {
                let cause = io::Error::from_raw_os_error(errno);
                let failed =
                    crate::server::PeerWriteError::wrap(io::Error::from_raw_os_error(errno));
                let report = local_failure_error(&failed, None, side, 23, None);
                assert_eq!(report.code(), ExitCode::SocketIo, "{who} errno {errno}");
                assert_eq!(
                    report.program_line(),
                    Some(format!("[{who}] write error: {}", upstream_io_error(&cause)).as_str()),
                );
            }
        }
    }

    /// WHY: after do_recv()'s fork (main.c:1141) the generator writes the
    /// peer's stream, so a failed write is the generator's `write error` and
    /// RERR_SOCKETIO (io.c:1031-1037), or the remote shell's worse status once
    /// it is reaped (cleanup.c:165-171). The receiver's own end-of-file report
    /// (io.c:305-309) comes first and its 12 never decides the run: a pull
    /// whose sender dies mid-delta exits 10 or 22, never 12.
    #[cfg(unix)]
    #[test]
    fn a_failed_write_after_the_fork_is_the_generators_and_never_exits_12() {
        let side = ReportingSide::PostFork {
            generator_read: 112,
        };
        for (child, expected) in [
            (None, ExitCode::SocketIo),
            (Some(ExitCode::Malloc), ExitCode::Malloc),
        ] {
            let cause = io::Error::from_raw_os_error(32);
            let failed = crate::server::PeerWriteError::wrap(io::Error::from_raw_os_error(32));
            let report = local_failure_error(&failed, child, side, 104, None);
            assert_eq!(report.code(), expected, "child {child:?}");
            assert_eq!(
                report.program_line(),
                Some(format!("[generator] write error: {}", upstream_io_error(&cause)).as_str()),
            );
            assert!(report.to_string().contains("[generator="), "{report}");
            let receiver = report.preceding().expect("the receiver reports first");
            assert_eq!(receiver.code(), ExitCode::StreamIo);
            assert_eq!(
                receiver.program_line(),
                Some("connection unexpectedly closed (104 bytes received so far) [receiver]")
            );
        }
    }

    /// A file-I/O failure after the fork reaches the generator as
    /// MSG_ERROR_EXIT, so the receiver's report is the last word and its code
    /// the run's (cleanup.c:262-272).
    #[test]
    fn a_file_io_failure_after_the_fork_ends_on_the_receiver() {
        let full = io::Error::new(io::ErrorKind::StorageFull, "disk full");
        let side = ReportingSide::PostFork { generator_read: 58 };
        let report = local_failure_error(&full, None, side, 1954, None);
        assert_eq!(report.code(), ExitCode::FileIo);
        assert!(report.to_string().contains("[receiver="), "{report}");
        assert!(report.preceding().is_none());
    }

    /// The stop time is no expired `--timeout`: its own line is printed, also
    /// when both options are given, and the run exits 30 on both sides of the
    /// fork (io.c perform_io()).
    #[test]
    fn a_stop_time_prints_its_own_line_and_exits_30() {
        const LINE: Option<&str> = Some("stopping at requested limit");
        let stopped = transfer::TransferDeadline::as_io_error();
        for timeout in [None, Some(5)] {
            let report = local_failure_error(&stopped, None, ReportingSide::Sender, 0, timeout);
            assert_eq!(report.code(), ExitCode::Timeout);
            assert_eq!(report.cause_line(), LINE);
            assert!(report.to_string().contains("[sender="), "{report}");

            let side = ReportingSide::PostFork { generator_read: 58 };
            let report = local_failure_error(&stopped, None, side, 1954, timeout);
            assert_eq!(report.code(), ExitCode::Timeout);
            let generator = report.preceding().expect("the generator reports first");
            assert_eq!(generator.cause_line(), LINE);
        }
    }

    /// A refused `--copy-as` spec prints upstream's bare FERROR line, a failed
    /// call its rsyserr line under the program name; both exit RERR_SYNTAX
    /// (main.c:275-340), not the code the io::Error kind would map to.
    #[test]
    fn a_copy_as_failure_exits_1_with_upstreams_line_shape() {
        let wrap = |err| io::Error::new(io::ErrorKind::InvalidInput, err);
        let refused = wrap(metadata::CopyAsError::InvalidUser("nosuchuser".into()));
        let report = local_failure_error(&refused, None, ReportingSide::PreFork, 0, None);
        assert_eq!(report.code(), ExitCode::Syntax);
        assert_eq!(
            report.cause_line(),
            Some("Invalid copy-as user: nosuchuser")
        );

        let failed = wrap(metadata::CopyAsError::Syscall {
            who: "Receiver",
            call: "getpwuid",
            errno: 0,
        });
        let report = local_failure_error(&failed, None, ReportingSide::PreFork, 0, None);
        assert_eq!(report.code(), ExitCode::Syntax);
        assert_eq!(report.cause_line(), None);
        // rsyserr() prints the platform's own strerror(0): glibc says
        // "Success", macOS "Undefined error: 0".
        assert_eq!(
            report.program_lines(),
            [format!(
                "[Receiver] getpwuid failed: {} (0)",
                logging::strerror(0)
            )]
        );
    }

    /// A protocol refusal prints its own line bare, then log_exit()'s
    /// RERR_PROTOCOL trailer (hlink.c:141-149), not a read error or a code
    /// derived from the error kind.
    #[test]
    fn a_protocol_refusal_is_its_bare_line_then_the_code_2_trailer() {
        let refusal = protocol::protocol_violation("hard-link gnum 2 precedes flist start 5");
        let report = local_failure_error(&refusal, None, ReportingSide::PreFork, 0, None);
        assert_eq!(report.code(), ExitCode::Protocol);
        assert_eq!(
            report.cause_line(),
            Some("hard-link gnum 2 precedes flist start 5")
        );
        assert!(
            report
                .to_string()
                .starts_with("rsync error: protocol incompatibility (code 2) at "),
            "{report}"
        );
    }

    /// Every local abort that reaches the fallthrough prints its own text as
    /// the cause line, then log_exit()'s trailer for the code it maps to
    /// (log.c:1220-1246), never a `transfer failed: ` prefix. The cases span
    /// the kinds and codes the fallthrough sees, a refused filter rule
    /// (RERR_SYNTAX, exclude.c:133-137) among them.
    #[test]
    fn a_fallthrough_abort_is_its_cause_line_then_its_codes_trailer() {
        let cases = [
            io::Error::other("unexplained local failure"),
            io::Error::new(io::ErrorKind::InvalidInput, "unexpected end of filter rule"),
            io::Error::new(io::ErrorKind::InvalidData, "bad index in file list"),
            io::Error::new(io::ErrorKind::PermissionDenied, "cannot open"),
            io::Error::new(io::ErrorKind::NotFound, "no such entry"),
            io::Error::new(io::ErrorKind::StorageFull, "disk full"),
            io::Error::new(io::ErrorKind::Unsupported, "not supported here"),
            io::Error::new(io::ErrorKind::OutOfMemory, "allocation refused"),
            io::Error::new(io::ErrorKind::BrokenPipe, "peer gone"),
        ];
        for error in cases {
            let code = ExitCode::from_io_error(&error);
            let report = local_failure_error(&error, None, ReportingSide::PreFork, 0, None);
            let rendered = report.to_string();
            assert!(!rendered.contains("transfer failed: "), "{rendered}");
            assert_eq!(
                report.cause_line(),
                Some(error.to_string().as_str()),
                "{rendered}"
            );
            assert_eq!(report.code(), code, "{rendered}");
            let trailer = format!(
                "rsync error: {} (code {}) at ",
                code.description(),
                code.as_i32()
            );
            assert!(rendered.starts_with(&trailer), "{rendered} vs {trailer}");
        }
    }

    /// A destination that cannot be stat()ed is refused with rsync's own
    /// line and RERR_FILESELECT (main.c:847-852), not the mkdir failure's
    /// RERR_FILEIO.
    #[test]
    fn an_unstatable_destination_is_the_receivers_line_and_code_3() {
        let cause = io::Error::other("stat refused");
        let refusal = crate::server::DestRootSelectError::into_io(
            crate::server::SelectStep::Stat,
            "\"/d/file/x/\"".to_owned(),
            cause,
        );
        let report = local_failure_error(&refusal, None, ReportingSide::PreFork, 0, None);
        assert_eq!(report.code(), ExitCode::FileSelect);
        let line = report.program_line().expect("the receiver's line");
        assert!(
            line.ends_with("ERROR: cannot stat destination \"/d/file/x/\": stat refused"),
            "{line}"
        );
        assert!(!report.to_string().contains("transfer failed"), "{report}");
    }

    /// A shutdown signal ends a client sender with the bare RERR_SIGNAL
    /// trailer, as rsync.c:927 exits from inside the handler; it used to read
    /// `transfer failed: received SIGINT, ...`.
    #[test]
    fn a_shutdown_signal_is_the_bare_code_20_trailer() {
        let signal = fast_io::signal::shutdown_error();
        let report = local_failure_error(&signal, None, ReportingSide::PreFork, 0, None);
        assert_eq!(report.code(), ExitCode::Signal);
        assert!(report.cause_line().is_none(), "{report}");
        assert!(
            report
                .to_string()
                .starts_with("rsync error: received SIGINT, SIGTERM, or SIGHUP (code 20) at "),
            "{report}"
        );
    }

    /// A bare exit_cleanup(RERR_PROTOCOL) prints only the trailer
    /// (sender.c:423-425).
    #[test]
    fn a_bare_protocol_exit_is_the_code_2_trailer_alone() {
        let report = local_failure_error(
            &protocol::bare_protocol_exit(),
            None,
            ReportingSide::PreFork,
            0,
            None,
        );
        assert_eq!(report.code(), ExitCode::Protocol);
        assert!(report.cause_line().is_none(), "{report}");
        assert!(
            report
                .to_string()
                .starts_with("rsync error: protocol incompatibility (code 2) at "),
            "{report}"
        );
    }

    #[test]
    fn before_the_fork_there_is_no_generator_to_report() {
        let report = ReportingSide::PreFork.finish(
            remote_exit_error(ExitCode::StreamIo, Role::PreForkReceiver),
            ExitCode::StreamIo,
        );
        assert!(report.preceding().is_none());
        assert!(report.program_line().is_none());
    }
}
