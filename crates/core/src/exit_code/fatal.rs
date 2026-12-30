//! What a server reports for a failure that ends its transfer: the cause
//! upstream prints with `rprintf(FERROR, ...)`, then log_exit()'s trailer.

use std::io;

use engine::local_copy::{DestinationConflict, upstream_io_error};
use filters::PerDirMergeStop;
use transfer::{
    DestRootMkdirError, DestRootSelectError, FilesFromBaseError, ForkPoint, OptionsRejected,
    PeerWriteError, ServerRole,
};

use crate::branding::Brand;

use super::ExitCode;
use crate::message::{Message, ProcessPhase, Role};

/// The process a server's fatal report names: upstream's `who_am_i()` at the
/// moment `error` ended the transfer.
///
/// A sending server is the sender throughout. A receiving server is the lone
/// `Receiver` until `fork_point` is marked - through `setup_protocol()`, the
/// file list, `get_local_name()` and do_recv()'s `--backup-dir` and
/// `--temp-dir` checks (main.c:1094-1133) - and two processes after it. Of
/// those the receiver child reports the failures of its own commit path
/// (receiver.c:572-575, :690-692, :714-716, :1454-1458, rsync.c:956-959); the
/// generator, the parent, reports everything else.
///
/// upstream: rsync.c:1074-1082 who_am_i(), main.c:1141 do_recv()
#[must_use]
pub fn server_who(role: ServerRole, fork_point: &ForkPoint, error: &io::Error) -> Role {
    let phase = if fork_point.total_read_at_fork().is_none() {
        ProcessPhase::BeforeFork
    } else if matches!(
        transfer::temp_guard::CommitDisposition::of(error),
        transfer::temp_guard::CommitDisposition::Abort(_)
    ) {
        ProcessPhase::ForkedReceiver
    } else {
        ProcessPhase::ForkedGenerator
    };
    Role::who_am_i(true, role == ServerRole::Generator, phase)
}

/// The exit code of a failure upstream reports as `rprintf(FERROR, cause)`
/// followed by `exit_cleanup(code)`, or `None` for any other failure.
///
/// upstream: xattrs.c:1300-1305 get_stat_xattr() (RERR_FILEIO), main.c
/// get_local_name() (RERR_FILEIO, RERR_FILESELECT, RERR_SYNTAX),
/// main.c:1398-1401 do_server_recv() (RERR_SYNTAX), util2.c:73-80 my_alloc()
/// (RERR_MALLOC), and every RERR_PROTOCOL refusal, e.g. exclude.c:1944-1946
#[must_use]
pub fn cause_line_exit_code(error: &io::Error) -> Option<ExitCode> {
    if metadata::is_corrupt_fake_super(error)
        || DestRootMkdirError::of(error).is_some()
        || PerDirMergeStop::of(error).is_some()
    {
        Some(ExitCode::FileIo)
    } else if let Some(conflict) = DestinationConflict::of(error) {
        ExitCode::from_i32(conflict.exit_code())
    } else if DestRootSelectError::of(error).is_some() || FilesFromBaseError::of(error).is_some() {
        Some(ExitCode::FileSelect)
    } else if let Some(refusal) = OptionsRejected::of(error) {
        ExitCode::from_i32(refusal.exit_code())
    } else if PeerWriteError::of(error).is_some() {
        Some(ExitCode::SocketIo)
    } else if error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::MallocFailure,
        >,
    ) {
        Some(ExitCode::Malloc)
    } else if error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::ProtocolViolation,
        >,
    ) {
        Some(ExitCode::Protocol)
    } else if error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::ChoiceRefused,
        >,
    ) {
        Some(ExitCode::Unsupported)
    } else {
        None
    }
}

/// The line that closes a run which exits with `code`.
///
/// `RERR_VANISHED` is `rsync warning: ...`, every other code `rsync error: ...`.
///
/// upstream: log.c log_exit()
#[track_caller]
pub fn exit_trailer(code: ExitCode) -> Message {
    Message::from_exit_code(code.as_i32())
        .unwrap_or_else(|| Message::error(code.as_i32(), code.description()))
        .with_source(crate::tracked_message_source!())
}

/// The lines a server reports when `error` ends its transfer with `code`.
///
/// The failure's own cause comes first, when upstream prints one, then the
/// `rsync error: ... (code N) at ... [role=version]` trailer. Every line is
/// newline-terminated.
///
/// upstream: log.c:1220-1246 log_exit()
#[must_use]
pub fn fatal_report_lines(
    error: &io::Error,
    code: ExitCode,
    role: Role,
    brand: Brand,
) -> Vec<Vec<u8>> {
    let mut lines = Vec::with_capacity(2);
    let mut role = role;
    let bare = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<protocol::ProtocolViolation>())
        .is_some_and(|violation| violation.cause_line().is_none());
    if let Some(failed) = DestRootMkdirError::of(error) {
        // upstream: main.c:1362 - do_server_recv() runs get_local_name() before
        // do_recv() forks, so `role` is the lone Receiver (rsync.c:1074-1082),
        // and rsyserr() prefixes the program name (log.c:730-748).
        lines.push(
            format!(
                "{}: [{role}] mkdir {} failed: {}\n",
                brand.client_program_name(),
                failed.fname(),
                upstream_io_error(failed.source_error())
            )
            .into_bytes(),
        );
    } else if let Some(failed) = DestRootSelectError::of(error) {
        // upstream: main.c:847-852 and :919-923 - the same get_local_name()
        // call, so the same pre-fork role and rsyserr() program prefix as the
        // mkdir above.
        lines.push(format!("{}: [{role}] {failed}\n", brand.client_program_name()).into_bytes());
    } else if let Some(failed) = FilesFromBaseError::of(error) {
        // upstream: flist.c:2876-2880 send_file_list() - rsyserr() in the
        // sender, before the first file-list byte.
        lines.push(format!("{}: [{role}] {failed}\n", brand.client_program_name()).into_bytes());
    } else if let Some(stop) = PerDirMergeStop::of(error) {
        // upstream: exclude.c parse_filter_file() - rsyserr(), or rprintf() for
        // a name that came out of a file.
        let line = stop.line(brand.client_program_name(), role.as_str());
        lines.push(format!("{line}\n").into_bytes());
    } else if let Some(failed) = PeerWriteError::of(error) {
        // upstream: io.c:1031-1037 perform_io() - `rsyserr(FERROR_SOCKET, errno,
        // "write error")` with `msgs2stderr = 1`, so the server's own stderr
        // carries it, under the role that wrote (who_am_i()).
        lines.push(
            format!(
                "{}: [{role}] write error: {}\n",
                brand.client_program_name(),
                upstream_io_error(failed)
            )
            .into_bytes(),
        );
    } else if error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::ChoiceRefused,
        >,
    ) {
        // upstream: compat.c:452-455 - setup_protocol() refuses the choice
        // before do_server_recv()/do_server_sender() run, while who_am_i()
        // still answers "server" (rsync.c:1074-1077).
        role = Role::Server;
        lines.push(format!("{error}\n").into_bytes());
    } else if cause_line_exit_code(error).is_some() && !bare {
        lines.push(format!("{error}\n").into_bytes());
    }
    let trailer = exit_trailer(code).with_role(role).with_brand(brand);
    if let Ok(line) = trailer.to_line_bytes() {
        lines.push(line);
    }
    lines
}

/// Whether a forked receiver child exiting with `code` leaves its report
/// unsent, so its generator meets end-of-file on the error pipe instead.
///
/// upstream: cleanup.c:262-277 - only a code other than `RERR_SOCKETIO`,
/// `RERR_STREAMIO`, `RERR_SIGNAL1` and `RERR_TIMEOUT` sends `MSG_ERROR_EXIT`
/// and flushes the queued messages (`io_flush(MSG_FLUSH)`).
#[must_use]
pub const fn receiver_exit_is_unannounced(code: ExitCode) -> bool {
    matches!(
        code,
        ExitCode::SocketIo | ExitCode::StreamIo | ExitCode::Signal1 | ExitCode::Timeout
    )
}

/// The newline-terminated lines a server's generator reports when its forked
/// receiver dies unannounced: the end-of-file whine naming the generator's
/// own read count, then its `RERR_STREAMIO` trailer.
///
/// upstream: io.c:305-309 whine_about_eof(), log.c:1220-1246 log_exit()
#[must_use]
pub fn generator_eof_report_lines(total_read: u64, brand: Brand) -> Vec<Vec<u8>> {
    let mut lines = vec![
        format!(
            "{}: connection unexpectedly closed ({total_read} bytes received so far) [{}]\n",
            brand.client_program_name(),
            Role::Generator.as_str()
        )
        .into_bytes(),
    ];
    let code = ExitCode::StreamIo;
    let trailer = crate::rsync_error!(code.as_i32(), "{}", code.description())
        .with_role(Role::Generator)
        .with_brand(brand);
    if let Ok(line) = trailer.to_line_bytes() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A vanished file is a warning, so a log or a mail filter that looks for
    /// `rsync error:` must not match it. The other codes keep that word, also
    /// one without a name of its own.
    ///
    /// upstream: log.c log_exit()
    #[test]
    fn only_a_vanished_file_closes_the_report_with_a_warning() {
        let error = io::Error::other("ended by the peer");
        for (code, start) in [
            (24, "rsync warning: some files vanished before "),
            (23, "rsync error: some files/attrs were not transferred "),
            (42, "rsync error: unexplained error (code 42) at "),
        ] {
            let lines = fatal_report_lines(
                &error,
                ExitCode::from_raw(code),
                Role::Sender,
                Brand::Upstream,
            );
            let last = String::from_utf8_lossy(lines.last().expect("a trailer"));
            assert!(last.starts_with(start), "{last}");
            assert!(last.contains("[sender="), "{last}");
        }
    }

    fn forked() -> ForkPoint {
        let point = ForkPoint::default();
        point.mark(0);
        point
    }

    /// WHY: a receiving server is one process, `Receiver`, until do_recv()
    /// forks (main.c:1141, rsync.c:1081), so a refusal from setup_protocol()
    /// (compat.c:706-714 `--fuzzy requires protocol 29 or higher`) is never
    /// the generator's. Measured on 3.5.2: `[Receiver=3.5.2]` on a push to a
    /// remote-shell server and in a daemon's log, where oc said `[generator=`.
    #[test]
    fn a_receiving_server_is_the_lone_receiver_until_it_forks() {
        let cause = "--fuzzy requires protocol 29 or higher (negotiated 28).";
        let refusal = protocol::protocol_violation(cause);
        let who = server_who(ServerRole::Receiver, &ForkPoint::default(), &refusal);
        assert_eq!(who, Role::PreForkReceiver);
        let lines = fatal_report_lines(&refusal, ExitCode::Protocol, who, Brand::Upstream);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], format!("{cause}\n").into_bytes());
        let trailer = String::from_utf8(lines[1].clone()).expect("utf-8");
        assert!(
            trailer.starts_with("rsync error: protocol incompatibility (code 2) at "),
            "{trailer}"
        );
        assert!(trailer.contains(" [Receiver="), "{trailer}");
    }

    /// Once forked the generator, the parent, is the process left to report
    /// (main.c:1236), and a sending server is the sender on either side of a
    /// fork it never makes (rsync.c:1078).
    #[test]
    fn after_the_fork_the_generator_reports_and_a_sender_never_changes() {
        let refusal = protocol::protocol_violation("refused");
        assert_eq!(
            server_who(ServerRole::Receiver, &forked(), &refusal),
            Role::Generator
        );
        for point in [ForkPoint::default(), forked()] {
            assert_eq!(
                server_who(ServerRole::Generator, &point, &refusal),
                Role::Sender
            );
        }
    }

    /// A bare exit_cleanup(RERR_PROTOCOL) prints the code-2 trailer alone
    /// (sender.c:423-425).
    #[test]
    fn a_bare_protocol_exit_reports_the_trailer_alone() {
        let lines = fatal_report_lines(
            &protocol::bare_protocol_exit(),
            ExitCode::Protocol,
            Role::Sender,
            Brand::Upstream,
        );
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with(b"rsync error: protocol incompatibility (code 2) at "),
            "{}",
            String::from_utf8_lossy(&lines[0])
        );
    }

    /// The operator has to learn which file ended the run.
    #[cfg(unix)]
    #[test]
    fn a_per_directory_fifo_is_named_before_the_trailer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join(".rules");
        fast_io::mkfifo(&fifo, 0o600_u32).expect("mkfifo");
        let error = filters::read_per_dir_merge_file(&fifo, filters::RuleSource::Argument)
            .expect_err("a FIFO");
        assert_eq!(cause_line_exit_code(&error), Some(ExitCode::FileIo));
        let lines = fatal_report_lines(&error, ExitCode::FileIo, Role::Generator, Brand::Upstream);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            String::from_utf8_lossy(&lines[0]),
            format!(
                "rsync: [generator] failed to open exclude file {}: it is a FIFO\n",
                fifo.display()
            )
        );
    }

    /// A failure upstream prints a cause for is reported with that cause
    /// before the trailer; any other failure gets the trailer alone.
    #[test]
    fn the_cause_precedes_the_trailer_only_when_upstream_prints_one() {
        let refused = protocol::malloc_failure("[sender] exceeded --max-alloc=1048576 setting");
        let lines = fatal_report_lines(&refused, ExitCode::Malloc, Role::Sender, Brand::Upstream);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], b"[sender] exceeded --max-alloc=1048576 setting\n");
        let trailer = String::from_utf8(lines[1].clone()).expect("utf-8");
        assert!(
            trailer.starts_with("rsync error: error allocating core memory buffers (code 22) at "),
            "{trailer}"
        );
        assert!(trailer.contains("[sender="), "{trailer}");
        assert!(trailer.ends_with('\n'));

        let lines = fatal_report_lines(
            &OptionsRejected::HiddenDirectory.into(),
            ExitCode::Syntax,
            Role::PreForkReceiver,
            Brand::Upstream,
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            b"Your options have been rejected by the server.\n"
        );

        for (refusal, code) in [
            (OptionsRejected::HiddenDirectory, ExitCode::Syntax),
            (OptionsRejected::OneSidedDryRun, ExitCode::Protocol),
        ] {
            let error = refusal.into();
            assert_eq!(cause_line_exit_code(&error), Some(code), "{refusal:?}");
            assert_eq!(ExitCode::from_io_error(&error), code, "{refusal:?}");
        }

        let plain = io::Error::other("boom");
        let lines = fatal_report_lines(
            &plain,
            ExitCode::PartialTransfer,
            Role::Sender,
            Brand::Upstream,
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(b"rsync error: "));
    }

    /// A server receiver that cannot create the destination root prints
    /// rsyserr()'s line and a trailer naming the unforked receiver, and exits
    /// RERR_FILEIO even for the EACCES its ErrorKind would grade 3.
    ///
    /// upstream: main.c:871-875, main.c:1362, rsync.c:1074-1082
    #[test]
    fn a_dest_root_mkdir_failure_reports_as_the_unforked_receiver() {
        // The errno a failed mkdir reports for a read-only parent.
        #[cfg(unix)]
        let (raw, cause) = (13, "Permission denied (13)");
        // Windows reports ERROR_ACCESS_DENIED (5), which maps to Cygwin
        // EACCES (13) so the message matches 3.5.1 under Cygwin.
        #[cfg(not(unix))]
        let (raw, cause) = (5, "Permission denied (13)");
        let failed = DestRootMkdirError::into_io(
            "\"/srv/ro/new\"".to_owned(),
            io::Error::from_raw_os_error(raw),
        );
        assert_eq!(cause_line_exit_code(&failed), Some(ExitCode::FileIo));
        let who = server_who(ServerRole::Receiver, &ForkPoint::default(), &failed);
        let lines = fatal_report_lines(&failed, ExitCode::FileIo, who, Brand::Upstream);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            String::from_utf8(lines[0].clone()).expect("utf-8"),
            format!("rsync: [Receiver] mkdir \"/srv/ro/new\" failed: {cause}\n")
        );
        let trailer = String::from_utf8(lines[1].clone()).expect("utf-8");
        assert!(
            trailer.starts_with("rsync error: error in file IO (code 11) at "),
            "{trailer}"
        );
        assert!(trailer.contains("[Receiver="), "{trailer}");
    }

    /// WHY: a server that refuses an occupied destination prints upstream's
    /// bare line, with no `rsync: [Receiver]` prefix, and the refusal's own
    /// code, which the client relays.
    ///
    /// upstream: main.c:835-846 and :866-869 - `rprintf(FERROR, ...)`
    #[test]
    fn an_occupied_destination_reports_upstreams_bare_line() {
        for (conflict, code, line) in [
            (
                DestinationConflict::MoreThanOneFile,
                ExitCode::FileSelect,
                "ERROR: destination must be a directory when copying more than 1 file\n",
            ),
            (
                DestinationConflict::DirectoryOverNonDirectory,
                ExitCode::FileSelect,
                "ERROR: cannot overwrite non-directory with a directory\n",
            ),
            (
                DestinationConflict::NotADirectory,
                ExitCode::Syntax,
                "ERROR: destination path is not a directory\n",
            ),
        ] {
            let error = io::Error::from(conflict);
            assert_eq!(cause_line_exit_code(&error), Some(code));
            let who = server_who(ServerRole::Receiver, &ForkPoint::default(), &error);
            let lines = fatal_report_lines(&error, code, who, Brand::Upstream);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], line.as_bytes());
            let trailer = String::from_utf8(lines[1].clone()).expect("utf-8");
            assert!(trailer.contains("[Receiver="), "{trailer}");
        }
    }

    /// WHY: a server whose write to the client fails reports it on its own
    /// stderr as upstream does - `[role] write error: <errno>` under the role
    /// that wrote, then the RERR_SOCKETIO trailer (io.c:1031-1037) - instead of
    /// a bare trailer.
    #[cfg(unix)]
    #[test]
    fn a_servers_failed_write_is_its_write_error_line_and_code_10() {
        let failed = PeerWriteError::wrap(io::Error::from_raw_os_error(32));
        assert_eq!(cause_line_exit_code(&failed), Some(ExitCode::SocketIo));
        let lines = fatal_report_lines(&failed, ExitCode::SocketIo, Role::Sender, Brand::Upstream);
        assert_eq!(lines.len(), 2);
        assert_eq!(
            String::from_utf8(lines[0].clone()).expect("utf-8"),
            "rsync: [sender] write error: Broken pipe (32)\n"
        );
        let trailer = String::from_utf8(lines[1].clone()).expect("utf-8");
        assert!(
            trailer.starts_with("rsync error: error in socket IO (code 10) at "),
            "{trailer}"
        );
        assert!(trailer.contains("[sender="), "{trailer}");
    }

    /// WHY: a token index past MAX_TOKEN_INDEX, or a run that would pass it,
    /// is upstream's invalid_compressed_token(): its line, then log_exit()'s
    /// code-2 trailer, never the streamio(12) bucket. The error comes from the
    /// receiver's own token reader, so a re-wrap between the decoder and the
    /// exit-code mapper that drops the RERR_PROTOCOL tag fails here.
    ///
    /// upstream: token.c:528-532, :544-545, :551-552
    #[test]
    fn an_out_of_range_compressed_token_is_upstreams_line_and_code_2() {
        use protocol::wire::{TOKEN_LONG, TOKENRUN_LONG};
        let above_max = [&[TOKEN_LONG][..], &i32::MAX.to_le_bytes()].concat();
        let run_overflow = [
            &[TOKENRUN_LONG][..],
            &0x7fff_fffe_i32.to_le_bytes(),
            &1u16.to_le_bytes(),
        ]
        .concat();
        for wire in [above_max, run_overflow] {
            let mut reader = transfer::token_reader::TokenReader::new(
                Some(protocol::CompressionAlgorithm::Zlib),
                31,
            )
            .expect("zlib token reader");
            let Err(err) = reader.read_token(&mut io::Cursor::new(&wire)) else {
                panic!("token stream {wire:02x?} must be refused");
            };
            assert_eq!(cause_line_exit_code(&err), Some(ExitCode::Protocol));
            let lines =
                fatal_report_lines(&err, ExitCode::Protocol, Role::Receiver, Brand::Upstream);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0], b"invalid token number in compressed stream\n");
            let trailer = String::from_utf8(lines[1].clone()).expect("utf-8");
            assert!(
                trailer.starts_with("rsync error: protocol incompatibility (code 2) at "),
                "{trailer}"
            );
        }
    }
}
