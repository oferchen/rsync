//! The `MSG_ERROR_EXIT` exchange that ends a failed transfer.
//!
//! A side that hits a fatal error sends its code and then reads the peer until
//! the peer is gone (cleanup.c:263-274, io.c:1145-1164 noop_io_until_death()).
//! A side that receives the code answers it and exits through the same path
//! (io.c:2031-2069). Both ends therefore close with nothing unread, so neither
//! sees a reset.
//!
//! Upstream splits the receiving side into a generator and a receiver after
//! do_recv() forks (main.c:1141). The receiver reads the socket, but its
//! `send_msg()` goes to the generator over a pipe, and the generator repeats a
//! code on the socket only from its own read_a_msg(). oc runs one process, so
//! the answer is chosen from where upstream's socket reader would stand.

use std::io::{self, Read, Write};

use protocol::MessageCode;

use crate::ForkPoint;
use crate::reader::ServerReader;
use crate::writer::ServerWriter;

/// The upstream process that reads the socket when a `MSG_ERROR_EXIT` arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitReader {
    /// The sender (`am_sender`).
    Sender,
    /// The receiving side before do_recv() forks: neither `am_generator` nor
    /// `am_receiver` is set yet.
    UnforkedReceiver,
    /// The receiver child after the fork (`am_receiver`).
    ForkedReceiver,
    /// The receiving side's generator, exiting on a failure of its own after
    /// the fork (`am_generator`, with `am_receiver` clear).
    Generator,
}

impl ExitReader {
    /// The name upstream's who_am_i() gives this process (rsync.c:1074-1082).
    pub(crate) const fn who(self) -> &'static str {
        match self {
            Self::Sender => "sender",
            Self::UnforkedReceiver => "Receiver",
            Self::ForkedReceiver => "receiver",
            Self::Generator => "generator",
        }
    }

    /// The reader for a receiving side's own failure: the generator when it
    /// raised `error`, else the receiver, forked or not.
    ///
    /// A per-directory filter file is the generator's to read, for `--delete`
    /// (upstream: generator.c:375 delete_in_dir()).
    pub(crate) fn for_receiver(error: &io::Error, forked: bool) -> Self {
        let generator = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<protocol::ProtocolViolation>())
            .is_some_and(protocol::ProtocolViolation::raised_by_generator)
            || filters::PerDirMergeStop::of(error).is_some();
        match (generator, forked) {
            (true, _) => Self::Generator,
            (false, true) => Self::ForkedReceiver,
            (false, false) => Self::UnforkedReceiver,
        }
    }
}

/// The code _exit_cleanup() runs with for a failure of this side's own.
///
/// A read that outlived a socket's receive timeout is `--timeout` expiring,
/// RERR_TIMEOUT, however the socket reported it (upstream: io.c:265-272
/// check_timeout()).
pub(crate) fn local_exit_code(error: &io::Error) -> i32 {
    match error.kind() {
        io::ErrorKind::WouldBlock => RERR_TIMEOUT,
        _ => crate::error::rerr_for_io_error(error),
    }
}

/// upstream: errcode.h `RERR_TIMEOUT`.
const RERR_TIMEOUT: i32 = 30;

/// How the wait for the peer's exit failed, in upstream's words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitWaitFailure {
    /// io.c:982-989 `rsyserr(FERROR_SOCKET, errno, "read error")`: the text
    /// after the `RSYNC_NAME ": "` prefix log.c:763-780 puts in front of it.
    ReadError(String),
    /// io.c:267-268 `[who] io timeout after N seconds -- exiting`, unprefixed.
    Timeout(String),
}

impl ExitWaitFailure {
    /// The line as a daemon logs it, with the `rsync: ` prefix a read error
    /// carries (log.c:763-780).
    #[must_use]
    pub fn log_line(&self) -> String {
        match self {
            Self::ReadError(text) => format!("rsync: {text}"),
            Self::Timeout(text) => text.clone(),
        }
    }
}

/// A client transfer's error carried together with the failed wait that
/// followed it, so the caller prints the wait's line after the `rsync error:`
/// trailer the error produces, as _exit_cleanup() does (cleanup.c:242-274:
/// log_exit() runs before noop_io_until_death()).
#[derive(Debug)]
struct AfterExitWait {
    error: io::Error,
    failure: ExitWaitFailure,
}

impl std::fmt::Display for AfterExitWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for AfterExitWait {}

/// Attaches the failed wait to the error that ended the transfer, keeping the
/// error's kind.
pub(crate) fn after_exit_wait(error: io::Error, failure: ExitWaitFailure) -> io::Error {
    io::Error::new(error.kind(), AfterExitWait { error, failure })
}

/// Separates a client transfer's error from the failed wait for the peer's
/// exit that followed it, if one did.
#[must_use]
pub fn split_exit_wait(error: io::Error) -> (io::Error, Option<ExitWaitFailure>) {
    if !error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            AfterExitWait,
        >,
    ) {
        return (error, None);
    }
    let kind = error.kind();
    match error.into_inner().map(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::downcast::<
            AfterExitWait,
        >,
    ) {
        Some(Ok(wait)) => (wait.error, Some(wait.failure)),
        Some(Err(inner)) => (io::Error::new(kind, inner), None),
        None => (io::Error::from(kind), None),
    }
}

/// The `MSG_ERROR_EXIT` frame a side writes to the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Echo {
    /// The zero-length frame (`send_msg(MSG_ERROR_EXIT, "", 0, 0)`).
    Empty,
    /// The 4-byte frame carrying a code (`send_msg_int(MSG_ERROR_EXIT, val)`).
    Code(i32),
}

/// What reaches the socket when `reader` receives a `MSG_ERROR_EXIT` carrying
/// `received` (`None` for the zero-length frame), at `protocol`.
///
/// upstream: io.c:2043-2065 read_a_msg(). A zero-length frame is answered only
/// by a process that is neither sender nor generator; after the fork that is
/// the receiver child, whose answer goes to the generator, which does not
/// repeat a zero-length frame. A code is answered at protocol 31 and up: a
/// generator or receiver sends the code back (the forked receiver through the
/// generator), anyone else the zero-length frame.
pub(crate) const fn echo_for(
    reader: ExitReader,
    received: Option<i32>,
    protocol: u8,
) -> Option<Echo> {
    match (received, reader) {
        (None, ExitReader::UnforkedReceiver) => Some(Echo::Empty),
        (None, _) => None,
        (Some(_), _) if protocol < 31 => None,
        (Some(code), ExitReader::ForkedReceiver | ExitReader::Generator) => Some(Echo::Code(code)),
        (Some(_), _) => Some(Echo::Empty),
    }
}

/// Whether a side exiting with `code` waits for the peer to go before it
/// closes the connection.
///
/// upstream: cleanup.c:263-274 - a nonzero code that is not a transport failure
/// (`RERR_SOCKETIO`, `RERR_STREAMIO`, `RERR_SIGNAL1`, `RERR_TIMEOUT`) calls
/// noop_io_until_death() when `protocol_version >= 31 || am_receiver`; that
/// returns at once unless the connection is a daemon socket
/// (io.c:1152-1154, `msgs2stderr` is clear only there, clientserver.c:1218).
/// upstream: main.c:1248-1255 - the generator reads its receiver, not the
/// peer, so its noop_io_until_death() never waits for the peer.
///
/// The `am_receiver` half is [`receiver_reads_on`]. Upstream's receiving side is
/// two processes. Below protocol 31 the receiver waits, but the generator,
/// which owns the connection towards the peer, flushes its messages and exits,
/// and that ends the transfer. This side is one process and stands for the
/// generator there: the peer is told of the failure only from protocol 31 on
/// (`MSG_ERROR_EXIT`), so waiting would leave each side waiting for the other.
pub(crate) const fn waits_for_peer(
    code: i32,
    protocol: u8,
    reader: ExitReader,
    over_daemon_socket: bool,
) -> bool {
    over_daemon_socket
        && is_reportable(code)
        && protocol >= 31
        && !matches!(reader, ExitReader::Generator)
}

/// Whether a daemon whose receiving side failed with `error` still has to read
/// what its client sends, although the client is not told of the failure.
///
/// Only the receiver process does so, below protocol 31, while its generator
/// flushes the messages and exits. A failure before the fork, or of the
/// generator, leaves no process that reads: a failing generator ends its
/// receiver with `SIGUSR1` first (`kill_all()`). Those close the connection
/// after 100 ms, and so does a transport failure.
///
/// upstream: cleanup.c _exit_cleanup(), main.c do_recv() (`am_receiver = 1`)
#[must_use]
pub fn receiver_reads_on(error: &io::Error, fork_point: &ForkPoint, protocol: u8) -> bool {
    let forked = fork_point.total_read_at_fork().is_some();
    reads_on(
        local_exit_code(error),
        protocol,
        ExitReader::for_receiver(error, forked),
    )
}

const fn reads_on(code: i32, protocol: u8, reader: ExitReader) -> bool {
    matches!(reader, ExitReader::ForkedReceiver) && is_reportable(code) && protocol < 31
}

/// Whether a side exiting with `code` flushes the messages it still has queued
/// for the peer, at any protocol version.
///
/// upstream: cleanup.c:263-278 - every process but the sender runs
/// `io_flush(MSG_FLUSH)`, below protocol 31 through the `else if (!am_sender)`
/// arm. After the fork the receiver's messages leave through the generator,
/// which flushes them the same way.
pub(crate) const fn flushes_queued_messages(code: i32, reader: ExitReader) -> bool {
    is_reportable(code) && !matches!(reader, ExitReader::Sender)
}

/// Whether `code` is a failure the connection can still carry: nonzero and not
/// one of the transport failures cleanup.c:263-264 excludes.
const fn is_reportable(code: i32) -> bool {
    const RERR_SOCKETIO: i32 = 10;
    const RERR_STREAMIO: i32 = 12;
    const RERR_SIGNAL1: i32 = 19;
    !matches!(
        code,
        0 | RERR_SOCKETIO | RERR_STREAMIO | RERR_SIGNAL1 | RERR_TIMEOUT
    )
}

/// Writes `echo` and flushes it.
///
/// upstream: io.c:2049-2050 sends the zero-length frame with
/// `io_flush(FULL_FLUSH)`; the code is flushed by _exit_cleanup()'s
/// `io_flush(MSG_FLUSH)` (cleanup.c:272-273).
pub(crate) fn send_echo<W: Write>(writer: &mut ServerWriter<W>, echo: Echo) -> io::Result<()> {
    match echo {
        Echo::Empty => writer.send_message(MessageCode::ErrorExit, &[])?,
        Echo::Code(code) => writer.send_error_exit(code)?,
    }
    writer.flush_all_pending()
}

/// Reads the peer until it closes the connection or sends a `MSG_ERROR_EXIT`,
/// answering that frame as `reader_side` would.
///
/// Data is discarded and every other message is handled as the transfer would
/// handle it. The read is bounded by the connection's `--timeout`, or by 60
/// seconds when none is set, through the transport the reader sits on.
///
/// Returns how the wait itself failed, if it did: a read error or the
/// `--timeout` expiry (io.c:267-268, already worded so by the transport).
///
/// upstream: io.c:1145-1164 noop_io_until_death(); io.c:877 - end of input
/// there is a quiet exit (`kluge_around_eof == 2`); a `MSG_ERROR_EXIT` read
/// there re-enters _exit_cleanup(), which leaves without waiting again.
pub(crate) fn drain_until_peer_exits<R: Read, W: Write>(
    reader: &mut ServerReader<R>,
    writer: &mut ServerWriter<W>,
    reader_side: ExitReader,
    protocol: u8,
) -> Option<ExitWaitFailure> {
    let mut sink = [0u8; 1024];
    loop {
        let read = reader.read(&mut sink);
        if let Some(received) = reader.take_error_exit() {
            let received = (received != 0).then_some(received);
            if let Some(echo) = echo_for(reader_side, received, protocol) {
                let _ = send_echo(writer, echo);
            }
            return None;
        }
        match read {
            // The multiplex layer reports a close between frames as a
            // truncated header; both are the peer's exit.
            Ok(0) => return None,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return None,
            // upstream: io.c:979-980 - an interrupted or not-ready read is
            // retried; only the transport's --timeout ends the wait.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                return Some(ExitWaitFailure::Timeout(error.to_string()));
            }
            Err(error) => {
                return Some(ExitWaitFailure::ReadError(format!(
                    "[{}] read error: {}",
                    reader_side.who(),
                    logging::upstream_errno_text(&error)
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of io.c:2043-2065 for every socket reader, frame length and
    /// protocol side of the 31 boundary.
    #[test]
    fn echo_follows_read_a_msg() {
        use Echo::{Code, Empty};
        use ExitReader::{ForkedReceiver, Generator, Sender, UnforkedReceiver};
        let cases = [
            (UnforkedReceiver, None, 32, Some(Empty)),
            (ForkedReceiver, None, 32, None),
            (Sender, None, 32, None),
            (UnforkedReceiver, None, 30, Some(Empty)),
            (UnforkedReceiver, Some(11), 32, Some(Empty)),
            (ForkedReceiver, Some(11), 32, Some(Code(11))),
            (Sender, Some(11), 32, Some(Empty)),
            (Sender, Some(11), 31, Some(Empty)),
            (Sender, Some(11), 30, None),
            (ForkedReceiver, Some(11), 30, None),
            (Generator, None, 32, None),
            (Generator, Some(11), 32, Some(Code(11))),
            (Generator, Some(11), 30, None),
        ];
        for (reader, received, protocol, expected) in cases {
            assert_eq!(
                echo_for(reader, received, protocol),
                expected,
                "{reader:?} receiving {received:?} at protocol {protocol}"
            );
        }
    }

    /// cleanup.c:263-278: a refusal that is only queued never reaches the
    /// client, so every receiving process flushes it. A sender does not, and a
    /// failed transport has nothing left to carry it.
    #[test]
    fn only_a_receiving_side_flushes_and_not_onto_a_failed_transport() {
        use ExitReader::{ForkedReceiver, Generator, Sender, UnforkedReceiver};
        for reader in [UnforkedReceiver, ForkedReceiver, Generator] {
            for code in [1, 2, 3, 11, 23] {
                assert!(flushes_queued_messages(code, reader), "{reader:?} {code}");
            }
            for code in [0, 10, 12, 19, 30] {
                assert!(!flushes_queued_messages(code, reader), "{reader:?} {code}");
            }
        }
        assert!(!flushes_queued_messages(3, Sender));
    }

    /// WHY: a socket receive timeout surfacing at the exit is `--timeout`
    /// expiring; graded as anything else it would hold the side open waiting
    /// on a peer that has gone silent, which cleanup.c:263 never does for
    /// RERR_TIMEOUT.
    #[test]
    fn a_socket_read_timeout_exits_as_rerr_timeout() {
        assert_eq!(
            local_exit_code(&io::Error::from(io::ErrorKind::WouldBlock)),
            30
        );
        assert_eq!(
            local_exit_code(&io::Error::from(io::ErrorKind::TimedOut)),
            30
        );
        assert_eq!(
            local_exit_code(&io::Error::from(io::ErrorKind::BrokenPipe)),
            10
        );
    }

    /// cleanup.c _exit_cleanup() with io.c noop_io_until_death(): only a daemon
    /// socket waits, and only for a nonzero code that is not a transport
    /// failure. The generator never waits (main.c do_recv()): a client that
    /// stays silent would otherwise hold the session.
    ///
    /// Below protocol 31 only the receiver process waits, while the generator
    /// closes the connection. The receiving side is one process here and must
    /// do what the generator does, or it holds the connection for a peer that
    /// nobody told to exit.
    #[test]
    fn waiting_follows_exit_cleanup() {
        use ExitReader::{ForkedReceiver, Generator, Sender, UnforkedReceiver};
        for reader in [Sender, UnforkedReceiver, ForkedReceiver] {
            assert!(!waits_for_peer(11, 32, reader, false), "{reader:?}");
            for code in [0, 10, 12, 19, 30] {
                assert!(!waits_for_peer(code, 32, reader, true), "{reader:?} {code}");
            }
        }
        for protocol in 28..=33 {
            for reader in [Sender, UnforkedReceiver, ForkedReceiver] {
                let waits = waits_for_peer(11, protocol, reader, true);
                assert_eq!(waits, protocol >= 31, "{reader:?} {protocol}");
            }
            assert!(!waits_for_peer(2, protocol, Generator, true), "{protocol}");
        }
    }

    /// cleanup.c _exit_cleanup() below protocol 31: `am_receiver` is set only in the
    /// forked receiver, so no other process reads on, and none does after a
    /// transport failure.
    #[test]
    fn only_a_forked_receiver_reads_on_and_not_after_a_transport_failure() {
        use ExitReader::{ForkedReceiver, Generator, Sender, UnforkedReceiver};
        for protocol in [28, 29, 30] {
            for code in [1, 2, 3, 11, 22] {
                assert!(reads_on(code, protocol, ForkedReceiver), "{code}");
                for reader in [Sender, UnforkedReceiver, Generator] {
                    assert!(!reads_on(code, protocol, reader), "{reader:?} {code}");
                }
            }
            for code in [0, 10, 12, 19, 30] {
                assert!(!reads_on(code, protocol, ForkedReceiver), "{code}");
            }
        }
        assert!(!reads_on(11, 31, ForkedReceiver));
    }

    /// WHY: only the generator's own abort is the generator's exit; any other
    /// receiving-side failure keeps the receiver's rows above.
    #[test]
    fn the_generator_exits_only_on_its_own_failure() {
        let own = protocol::generator_protocol_violation("ABORTING");
        assert_eq!(ExitReader::for_receiver(&own, true), ExitReader::Generator);
        assert_eq!(ExitReader::for_receiver(&own, false), ExitReader::Generator);
        let other = protocol::protocol_violation("bad");
        assert_eq!(
            ExitReader::for_receiver(&other, true),
            ExitReader::ForkedReceiver
        );
        assert_eq!(
            ExitReader::for_receiver(&other, false),
            ExitReader::UnforkedReceiver
        );
        let io = io::Error::other("disk");
        assert_eq!(
            ExitReader::for_receiver(&io, true),
            ExitReader::ForkedReceiver
        );
    }

    /// WHY: a wait here would last for as long as the peer likes.
    #[cfg(unix)]
    #[test]
    fn a_filter_file_that_stops_the_run_is_the_generators_exit() {
        let dir = tempfile::tempdir().unwrap();
        let rules = dir.path().join(".rules");
        fast_io::mkfifo(&rules, 0o600_u32).unwrap();
        let stop =
            filters::read_per_dir_merge_file(&rules, filters::RuleSource::Argument).unwrap_err();
        let reader = ExitReader::for_receiver(&stop, true);
        assert_eq!(reader, ExitReader::Generator);
        for protocol in 28..=33 {
            assert!(!waits_for_peer(11, protocol, reader, true), "{protocol}");
        }
    }

    /// A peer stream of multiplexed frames, ending at `eof`.
    fn peer(frames: &[(MessageCode, &[u8])]) -> ServerReader<io::Cursor<Vec<u8>>> {
        let mut wire = Vec::new();
        for (code, payload) in frames {
            protocol::send_msg(&mut wire, *code, payload).unwrap();
        }
        ServerReader::new_plain(io::Cursor::new(wire))
            .activate_multiplex()
            .unwrap()
    }

    /// The frames written to `out`, decoded.
    fn frames(out: &[u8]) -> Vec<(MessageCode, Vec<u8>)> {
        let mut cursor = io::Cursor::new(out);
        let mut decoded = Vec::new();
        while (cursor.position() as usize) < out.len() {
            let mut payload = Vec::new();
            let code = protocol::recv_msg_into(&mut cursor, &mut payload).unwrap();
            decoded.push((code, payload));
        }
        decoded
    }

    fn drained(
        frames_in: &[(MessageCode, &[u8])],
        side: ExitReader,
        protocol: u8,
    ) -> Vec<(MessageCode, Vec<u8>)> {
        let mut reader = peer(frames_in);
        let mut out = Vec::new();
        {
            let mut writer = ServerWriter::new_plain(&mut out)
                .activate_multiplex()
                .unwrap();
            assert_eq!(
                drain_until_peer_exits(&mut reader, &mut writer, side, protocol),
                None
            );
            writer.flush().unwrap();
        }
        frames(&out)
    }

    /// WHY: a side waiting for its peer to go must answer the peer's
    /// zero-length frame before it closes, as 3.5.1's pre-fork receiver does;
    /// the 3.5.1 client otherwise reads a reset and prints `read error`.
    #[test]
    fn the_unforked_receiver_answers_the_peers_empty_frame_and_stops() {
        let out = drained(
            &[
                (MessageCode::Data, b"late data"),
                (MessageCode::ErrorExit, b""),
                (MessageCode::Data, b"never read"),
            ],
            ExitReader::UnforkedReceiver,
            32,
        );
        assert_eq!(out, vec![(MessageCode::ErrorExit, Vec::new())]);
    }

    /// WHY: a sender and a forked receiver leave the zero-length frame
    /// unanswered on the socket (io.c:2043-2051), so adding an answer would put
    /// a frame on the wire 3.5.1 never sends.
    #[test]
    fn sender_and_forked_receiver_leave_the_empty_frame_unanswered() {
        for side in [ExitReader::Sender, ExitReader::ForkedReceiver] {
            let out = drained(&[(MessageCode::ErrorExit, b"")], side, 32);
            assert!(out.is_empty(), "{side:?} wrote {out:?}");
        }
    }

    /// WHY: a peer's code is answered by the forked receiver with the same
    /// code and by the sender with an empty frame, only from protocol 31.
    #[test]
    fn a_code_is_answered_by_role_from_protocol_31() {
        let code = 11i32.to_le_bytes();
        let frame = [(MessageCode::ErrorExit, &code[..])];
        assert_eq!(
            drained(&frame, ExitReader::ForkedReceiver, 32),
            vec![(MessageCode::ErrorExit, code.to_vec())]
        );
        assert_eq!(
            drained(&frame, ExitReader::Sender, 32),
            vec![(MessageCode::ErrorExit, Vec::new())]
        );
        assert!(drained(&frame, ExitReader::Sender, 30).is_empty());
    }

    /// A peer that resets the connection mid-wait.
    struct Reset;

    impl Read for Reset {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(104))
        }
    }

    /// WHY: a reset during the wait is reported in upstream's rsyserr form,
    /// naming the process that waits; that line is what a 3.5.1 client prints
    /// when an oc daemon closed with its answer unread.
    #[test]
    fn a_reset_during_the_wait_is_reported_as_upstreams_read_error() {
        let mut reader = ServerReader::new_plain(Reset).activate_multiplex().unwrap();
        let mut writer = ServerWriter::new_plain(Vec::new())
            .activate_multiplex()
            .unwrap();
        let failure = drain_until_peer_exits(&mut reader, &mut writer, ExitReader::Sender, 32)
            .expect("the reset ends the wait");
        let errno_text = logging::upstream_errno_text(&io::Error::from_raw_os_error(104));
        assert_eq!(
            failure.log_line(),
            format!("rsync: [sender] read error: {errno_text}")
        );
    }

    /// WHY: the failed wait rides out of a client transfer behind the error
    /// that ended it, which must come back unchanged - kind, text and any
    /// typed inner error - for the caller to classify, with the wait's line
    /// beside it to print after the trailer.
    #[test]
    fn a_failed_wait_travels_behind_the_error_and_splits_off_intact() {
        let failure = ExitWaitFailure::ReadError("[Receiver] read error: x (104)".to_owned());
        let wrapped = after_exit_wait(
            io::Error::new(io::ErrorKind::PermissionDenied, "mkdir failed"),
            failure.clone(),
        );
        assert_eq!(wrapped.kind(), io::ErrorKind::PermissionDenied);
        let (error, split) = split_exit_wait(wrapped);
        assert_eq!(split, Some(failure));
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "mkdir failed");

        let plain = io::Error::from_raw_os_error(13);
        let (error, split) = split_exit_wait(plain);
        assert_eq!(split, None);
        assert_eq!(error.raw_os_error(), Some(13));
    }

    /// WHY: the wait ends at the peer's close without writing anything; the
    /// data read on the way is discarded.
    #[test]
    fn the_wait_ends_quietly_at_the_peers_close() {
        let out = drained(
            &[(MessageCode::Data, b"tail of the transfer")],
            ExitReader::UnforkedReceiver,
            32,
        );
        assert!(out.is_empty());
    }
}
