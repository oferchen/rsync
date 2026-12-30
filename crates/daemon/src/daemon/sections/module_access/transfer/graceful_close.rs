// Graceful lingering-close drain for the daemon connection teardown.
//
// After the transfer engine has completed the full goodbye handshake (both
// directions of the NDX_DONE exchange) and every user-space byte has been
// flushed, the connection thread must close the socket. On Unix a `close()`
// that still has unread bytes queued in the kernel receive buffer is an
// *abortive* close: the kernel discards the data and sends a TCP RST instead of
// a clean FIN. The peer then surfaces that RST as
// "Connection reset by peer (os error 104)" on its next socket read, which the
// client maps to a partial-transfer failure (exit 23) even though the transfer
// itself completed correctly.
//
// Upstream rsync never hits this because the daemon-receiver child keeps reading
// the socket (`io.c:1145 noop_io_until_death()` loops on `read_buf()` until the
// peer dies) right up to process exit, so the kernel receive buffer is empty by
// the time `cleanup.c:286 close_all()` runs. The threaded daemon collapses that
// pattern into an explicit drain-to-EOF here: read the socket until the peer
// sends FIN (`Ok(0)`), so the final `close()` finds an empty receive buffer and
// emits a clean FIN rather than a RST.
//
// The drain is bounded by a read timeout so a wedged or silent peer can never
// pin the connection thread: an idle socket returns `TimedOut`/`WouldBlock` and
// the loop exits. This mirrors upstream's `set_io_timeout(60)` guard around
// `noop_io_until_death()`.
//
// This file is `include!`d into the `crate::daemon` scope (see
// `module_access.rs`), so it reuses the enclosing module's imports (`io`,
// `Read`, `Duration`, `NonZeroU64`, `TcpStream`).

/// Read timeout that bounds each blocking drain `read()` during the teardown
/// drain-to-EOF loop.
///
/// A silent peer returns `TimedOut` after this window so the loop exits instead
/// of parking the connection thread. Five seconds is generous for any
/// reasonable goodbye round-trip while keeping a wedged peer from pinning the
/// thread; it also matches the companion `SO_LINGER` window applied to the
/// kernel send buffer.
const GOODBYE_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a receiver that failed below protocol 31 goes on reading what the
/// client still sends.
///
/// The client may read the error messages only once it has finished writing, so
/// a shorter time turns its exit code 12 into 10 on a slow link.
///
/// upstream: io.c `noop_io_until_death()` sets a 60 second timeout if the
/// session has none, and `set_io_timeout()` halves the timeout, rounded up, for
/// the keepalives. Data that arrives that long after the receiver's last write
/// makes `maybe_send_keepalive()` send one, which finds that the generator has
/// gone and ends the process, so a client that needs longer is cut off. With a
/// silent client the process ends later, but nobody is served by that.
fn failed_receiver_drain_timeout(io_timeout: Option<NonZeroU64>) -> Duration {
    Duration::from_secs(io_timeout.map_or(60, NonZeroU64::get).div_ceil(2))
}

/// A readable connection whose blocking `read` can be bounded by a read timeout
/// so a drain-to-EOF loop can never hang on a wedged peer.
///
/// Implemented by [`DaemonStream`] (production) and `TcpStream` (tests). The
/// timeout setter mirrors `set_read_timeout`; `None` clears it.
trait PeerDrainStream: Read {
    /// Sets (or clears, with `None`) the read timeout on the underlying socket.
    fn set_drain_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl PeerDrainStream for DaemonStream {
    fn set_drain_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }
}

#[cfg(test)]
impl PeerDrainStream for TcpStream {
    fn set_drain_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }
}

/// Drains the connection's read side until the peer sends FIN (a clean `Ok(0)`
/// EOF), retrying transient conditions the way upstream's `read_timeout` does,
/// bounded by a total `timeout` budget so a wedged peer can never pin the
/// connection thread.
///
/// This is the invariant that keeps the daemon from ever performing an abortive
/// `close()`: only a real EOF (`Ok(0)`) or a genuine peer-close error ends the
/// drain, so the receive buffer is empty when the socket is finally closed and
/// the final close emits a clean FIN rather than a RST. A `close()` with unread
/// bytes still queued would make the kernel send a RST that the peer reports as
/// "Connection reset by peer".
///
/// Transient conditions (`Interrupted`, `WouldBlock`, `TimedOut`) never end the
/// drain early; they retry until the total `timeout` budget is exhausted. A
/// peer that goes on sending ends the drain at the same budget.
///
/// Breaking on `Interrupted`/`WouldBlock` before a real EOF would close the
/// socket with the peer's trailing goodbye bytes still queued, turning the clean
/// FIN into an abortive RST the peer reports as exit 23.
///
/// Errors are swallowed: this runs on the teardown path after the transfer
/// result has already been decided, so a drain hiccup must never change the
/// transfer's outcome.
///
/// upstream: `io.c:971-980 perform_io()` retries `read()` on
/// `EINTR`/`EWOULDBLOCK`/`EAGAIN` (treats them as zero progress and loops) and
/// treats only other errors as fatal; it ends solely on real EOF
/// (`io.c:972`, `n == 0`). `io.c:1145 noop_io_until_death()` loops `read_buf()`
/// on that contract until the peer FINs, bounded by `set_io_timeout`.
fn drain_until_peer_eof<S: PeerDrainStream + ?Sized>(stream: &mut S, timeout: Duration) {
    let start = std::time::Instant::now();
    drain_within(stream, timeout, timeout, |_| {}, || start.elapsed());
}

/// [`drain_until_peer_eof`] that also ends our own stream once the peer has
/// sent nothing for `quiet`, with the time since its start read from `elapsed`.
///
/// `end_of_stream` runs at most once, and not at all if the budget is spent by
/// then. With a `quiet` of zero it runs before the first read. The
/// drain goes on after it, until the peer closes or the budget is spent.
///
/// Each read may block only for what is left of the budget, so neither data nor
/// silence after data extends it.
fn drain_within<S: PeerDrainStream + ?Sized>(
    stream: &mut S,
    budget: Duration,
    quiet: Duration,
    end_of_stream: impl FnOnce(&mut S),
    elapsed: impl Fn() -> Duration,
) {
    let mut sink = [0u8; 4096];
    let mut end_of_stream = Some(end_of_stream);
    let mut quiet_at = quiet;
    loop {
        let now = elapsed();
        let mut wait = budget.saturating_sub(now);
        if wait.is_zero() {
            break;
        }
        if now >= quiet_at
            && let Some(end_of_stream) = end_of_stream.take()
        {
            end_of_stream(stream);
            continue;
        }
        if end_of_stream.is_some() {
            wait = wait.min(quiet_at.saturating_sub(now));
        }
        let _ = stream.set_drain_timeout(Some(wait));
        match stream.read(&mut sink) {
            // Peer FINed: the receive buffer is empty, the close will be clean.
            Ok(0) => break,
            // More trailing bytes (peer goodbye / codec trailer): keep draining.
            Ok(_) => quiet_at = elapsed() + quiet,
            // An interrupted syscall or the read timeout is not EOF.
            // upstream: io.c perform_io()
            Err(ref e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            // Genuine peer-close error (ConnectionReset/BrokenPipe/...): nothing
            // left to drain, stop so the close can proceed.
            Err(_) => break,
        }
    }
    let _ = stream.set_drain_timeout(None);
}

/// How long a failed server waits before it closes the connection.
///
/// upstream: cleanup.c _exit_cleanup(), `msleep(100)`
const FAILED_CLOSE_DELAY: Duration = Duration::from_millis(100);

/// Prepares the close of a session whose receiving side failed.
///
/// Without `reads_on` it only waits [`FAILED_CLOSE_DELAY`]. The close then
/// resets the connection if the client's data is still unread, as in rsync.
/// From protocol 31 on the transfer has already waited for the client.
///
/// With `reads_on` ([`core::server::receiver_reads_on`]) nothing but the end of
/// the stream tells the client of the failure, and it may still be sending. It
/// is read until it closes, and our stream ends once it has been quiet for
/// [`GOODBYE_DRAIN_TIMEOUT`]. A close with data unread would make the client
/// report a failed write, exit 10, where rsync 3.5.3's exits 12.
///
/// Upstream's end of the stream comes only with the receiver's exit, about half
/// the timeout after a client has gone quiet. Sent between two files, it makes
/// rsync 3.1.3 to 3.5.3 exit without printing the messages, so a client that
/// pauses for longer than five seconds there loses the cause. Without a timeout
/// upstream's receiver also exits early if the client's next data comes after
/// the generator has gone: `last_io_out` is still zero then, so that data makes
/// it send a keepalive at once (io.c `maybe_send_keepalive()`). That race is
/// not copied.
fn end_failed_receiver<S: PeerDrainStream + ?Sized>(
    stream: &mut S,
    reads_on: bool,
    io_timeout: Option<NonZeroU64>,
    end_of_stream: impl FnOnce(&mut S),
    pause: impl FnOnce(Duration),
    elapsed: impl Fn() -> Duration,
) {
    if !reads_on {
        pause(FAILED_CLOSE_DELAY);
        return;
    }
    drain_within(
        stream,
        failed_receiver_drain_timeout(io_timeout),
        GOODBYE_DRAIN_TIMEOUT,
        end_of_stream,
        elapsed,
    );
}

/// Ends the sending direction of the connection, so the peer reads what was
/// sent and then the end of the stream, while its own data can still be read.
///
/// Does nothing on a stdio session, whose descriptors close with the process.
fn half_close(stream: &DaemonStream, log_sink: Option<&SharedLogSink>) {
    if let Some(tcp) = stream.tcp_stream()
        && let Err(err) = core::server::writer::shutdown_send_side(tcp, Duration::from_secs(5))
        && let Some(log) = log_sink
    {
        let text = format!("daemon-sender drain-barrier shutdown failed: {err}");
        let message = rsync_warning!(text).with_role(Role::Daemon);
        log_message(log, &message);
    }
    // A QUIC relay half-closes the same way; the front process turns it into a
    // QUIC FIN.
    #[cfg(all(unix, feature = "quic"))]
    if stream.quic_relay_stream().is_some() {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
}

#[cfg(test)]
mod graceful_close_tests {
    //! Drain-to-EOF invariant tests for [`drain_until_peer_eof`].
    //!
    //! The daemon must fully drain the peer's trailing bytes and wait for the
    //! peer's FIN before closing, so the kernel receive buffer is empty and the
    //! final `close()` emits a clean FIN instead of an abortive RST. These tests
    //! pin that invariant without depending on timing luck.

    use super::{
        FAILED_CLOSE_DELAY, PeerDrainStream, drain_until_peer_eof, drain_within,
        end_failed_receiver, failed_receiver_drain_timeout,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::num::NonZeroU64;
    use std::sync::mpsc::channel;
    use std::thread;
    use std::time::{Duration, Instant};

    /// A `Read` that replays a fixed script of results, letting the drain-loop
    /// contract be pinned deterministically without depending on socket timing.
    /// Each `Ok(bytes)` yields those bytes (an empty vec is a real `Ok(0)` EOF);
    /// each `Err` yields that error. Reading past the script panics, proving the
    /// loop stopped exactly when the contract says it must.
    struct ScriptedReader {
        steps: VecDeque<io::Result<Vec<u8>>>,
        total_read: usize,
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front() {
                Some(Ok(data)) => {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    self.total_read += n;
                    Ok(n)
                }
                Some(Err(e)) => Err(e),
                None => panic!("drain read past the scripted EOF - it must stop at Ok(0)"),
            }
        }
    }

    impl PeerDrainStream for ScriptedReader {
        fn set_drain_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
    }

    /// A `Read` that never yields data and never FINs: every read is `WouldBlock`.
    /// The only way a drain over it can terminate is the total-budget deadline.
    struct AlwaysWouldBlock;

    impl Read for AlwaysWouldBlock {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::WouldBlock))
        }
    }

    impl PeerDrainStream for AlwaysWouldBlock {
        fn set_drain_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
    }

    /// The drain must retry transient `Interrupted`/`WouldBlock` errors and
    /// return only after a real `Ok(0)` EOF, having consumed every trailing byte
    /// in between. If it bailed early on either transient error (the pre-fix
    /// behaviour), the peer's goodbye bytes would be left unread and the close
    /// would abort with a RST. upstream: io.c:360/406 (`safe_read()`) retry EINTR/EAGAIN.
    #[test]
    fn retries_transient_errors_and_returns_only_on_eof() {
        let mut reader = ScriptedReader {
            steps: VecDeque::from(vec![
                Err(io::Error::from(io::ErrorKind::Interrupted)),
                Ok(b"trailing-".to_vec()),
                Err(io::Error::from(io::ErrorKind::WouldBlock)),
                Ok(b"goodbye".to_vec()),
                Ok(Vec::new()), // real EOF (Ok(0))
            ]),
            total_read: 0,
        };

        drain_until_peer_eof(&mut reader, Duration::from_secs(5));

        assert!(
            reader.steps.is_empty(),
            "drain must consume every scripted step up to and including EOF"
        );
        assert_eq!(
            reader.total_read,
            "trailing-goodbye".len(),
            "drain must read all trailing bytes, never bail early on a transient error"
        );
    }

    /// A genuinely idle peer that only ever returns `WouldBlock` and never FINs
    /// must still terminate: the total-budget deadline stops the loop even though
    /// no `Ok(0)` ever arrives. This is the anti-hang guard on the retry path -
    /// retrying transient errors must not become an unbounded spin.
    #[test]
    fn idle_socket_terminates_at_deadline() {
        let mut reader = AlwaysWouldBlock;
        let start = Instant::now();
        drain_until_peer_eof(&mut reader, Duration::from_millis(50));
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(50),
            "drain must retry transient WouldBlock until the budget is spent"
        );
    }

    /// A peer that sends one byte at each of the `arrivals`, times of the test's
    /// own clock, and never closes. A read blocks until the next one or for as
    /// long as it is allowed to.
    struct TimedPeer<'a> {
        now: &'a Cell<Duration>,
        arrivals: VecDeque<Duration>,
        allowed: RefCell<Vec<Option<Duration>>>,
    }

    impl Read for TimedPeer<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let allowed = self.allowed.borrow().last().copied().flatten();
            let until = self.now.get() + allowed.expect("a read must be bounded");
            match self.arrivals.pop_front_if(|at| *at <= until) {
                Some(at) => {
                    self.now.set(at);
                    buf[0] = 0;
                    Ok(1)
                }
                None => {
                    self.now.set(until);
                    Err(io::Error::from(io::ErrorKind::WouldBlock))
                }
            }
        }
    }

    impl PeerDrainStream for TimedPeer<'_> {
        fn set_drain_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.allowed.borrow_mut().push(timeout);
            Ok(())
        }
    }

    /// What a drain did, in seconds of the test's own clock.
    #[derive(Debug, PartialEq)]
    struct Drained {
        /// When it ended our stream.
        ended_stream: Vec<u64>,
        /// When it returned.
        returned: u64,
        /// How long each read was allowed to block.
        allowed: Vec<u64>,
    }

    fn drain(budget: u64, quiet: u64, arrivals: &[u64]) -> Drained {
        let [budget, quiet] = [budget, quiet].map(Duration::from_secs);
        observe(arrivals, |peer, end_of_stream, elapsed| {
            drain_within(peer, budget, quiet, end_of_stream, elapsed);
        })
    }

    /// Runs `drain` on a [`TimedPeer`] with these arrivals.
    fn observe(
        arrivals: &[u64],
        drain: impl FnOnce(&mut TimedPeer<'_>, &dyn Fn(&mut TimedPeer<'_>), &dyn Fn() -> Duration),
    ) -> Drained {
        let now = Cell::new(Duration::ZERO);
        let ended_stream = RefCell::new(Vec::new());
        let mut peer = TimedPeer {
            now: &now,
            arrivals: arrivals.iter().copied().map(Duration::from_secs).collect(),
            allowed: RefCell::default(),
        };
        drain(
            &mut peer,
            &|_| ended_stream.borrow_mut().push(now.get().as_secs()),
            &|| now.get(),
        );
        let allowed = peer.allowed.into_inner();
        assert!(
            matches!(allowed.last(), None | Some(None)),
            "the read timeout is cleared"
        );
        Drained {
            ended_stream: ended_stream.into_inner(),
            returned: now.get().as_secs(),
            allowed: allowed.iter().flatten().map(Duration::as_secs).collect(),
        }
    }

    /// The daemon drains a client that does not know of a failure and may have
    /// gigabytes left to send. The budget covers the whole drain: a byte now and
    /// then must not extend it, and a read after such a byte must not block for
    /// the full budget again, or one client holds the session as long as it
    /// likes.
    #[test]
    fn data_from_the_peer_does_not_extend_the_budget() {
        let drained = drain(30, 30, &[10, 20, 30, 40]);
        assert_eq!(drained.returned, 30);
        assert_eq!(drained.allowed, [30, 20, 10]);
    }

    /// rsync 3.1.3 to 3.5.3 exit without printing the messages they have not
    /// read yet when they find the end of the stream between two files, so a
    /// client that is still sending must not see it.
    #[test]
    fn the_stream_does_not_end_while_the_peer_sends() {
        let drained = drain(30, 5, &[4, 8, 12, 16, 20, 24, 28, 32]);
        assert_eq!(drained.ended_stream, [0; 0]);
        assert_eq!(drained.returned, 30);
    }

    /// A client that has sent everything waits for the end of the stream: it
    /// comes after the quiet time, counted from the last byte, and the drain
    /// goes on, because a close with unread data resets the connection.
    #[test]
    fn the_stream_ends_once_the_peer_is_quiet() {
        let silent = drain(30, 5, &[]);
        assert_eq!((silent.ended_stream, silent.returned), (vec![5], 30));
        let sent_first = drain(30, 5, &[3, 7]);
        assert_eq!(
            (sent_first.ended_stream, sent_first.returned),
            (vec![12], 30)
        );
    }

    /// A stream ends once. Data and a second pause after that change nothing.
    #[test]
    fn the_stream_ends_at_most_once() {
        let drained = drain(30, 5, &[8, 20]);
        assert_eq!((drained.ended_stream, drained.returned), (vec![5], 30));
    }

    /// A session timeout of ten seconds or less leaves no time for the pause:
    /// the drain ends with its budget and the close ends the stream.
    #[test]
    fn a_budget_within_the_quiet_time_ends_the_drain_alone() {
        for budget in [3, 5] {
            let drained = drain(budget, 5, &[]);
            assert_eq!((drained.ended_stream, drained.returned), (vec![], budget));
        }
    }

    /// Without a quiet time the stream ends before the first read, not after
    /// data that is already waiting.
    #[test]
    fn no_quiet_time_ends_the_stream_before_the_first_read() {
        assert_eq!(
            drain(5, 0, &[2]),
            Drained {
                ended_stream: vec![0],
                returned: 5,
                allowed: vec![5, 3],
            }
        );
    }

    /// The two limits of a failed push: five seconds of silence end our stream,
    /// half the session timeout ends the drain, whatever the client does.
    #[test]
    fn a_failed_push_ends_its_stream_after_five_quiet_seconds() {
        let failed = |secs, arrivals: &[u64]| {
            let drained = observe(arrivals, |peer, end_of_stream, elapsed| {
                let timeout = NonZeroU64::new(secs);
                let pause = |_: Duration| unreachable!("a receiver that reads on does not pause");
                end_failed_receiver(peer, true, timeout, end_of_stream, pause, elapsed);
            });
            (drained.ended_stream, drained.returned)
        };
        assert_eq!(failed(0, &[4, 8]), (vec![13], 30));
        assert_eq!(failed(40, &[4, 8]), (vec![13], 20));
        assert_eq!(failed(10, &[]), (vec![], 5));
    }

    /// Below protocol 31 only the forked receiver reads on. The other processes
    /// leave nobody who reads, so waiting for the client would only delay the
    /// answer to a mistyped destination or `--temp-dir` by five seconds. After
    /// a transport failure it would hold the connection and the `post-xfer
    /// exec` for nothing.
    #[test]
    fn a_session_ends_as_the_process_that_failed_ends_it() {
        let disk_full = || io::Error::other("write failed");
        let abort = || protocol::generator_protocol_violation("ABORTING");
        let transport = |kind: io::ErrorKind| io::Error::from(kind);
        let cases = [
            ("forked receiver", disk_full(), true, true),
            ("before the fork", disk_full(), false, false),
            ("generator", abort(), true, false),
            (
                "write error",
                transport(io::ErrorKind::BrokenPipe),
                true,
                false,
            ),
            (
                "lost stream",
                transport(io::ErrorKind::UnexpectedEof),
                true,
                false,
            ),
            ("timeout", transport(io::ErrorKind::TimedOut), true, false),
        ];
        for (name, error, forked, reads_on) in cases {
            let fork_point = core::server::ForkPoint::default();
            if forked {
                fork_point.mark(0);
            }
            let decided = core::server::receiver_reads_on(&error, &fork_point, 30);
            let paused = Cell::new(None);
            let drained = observe(&[], |peer, end_of_stream, elapsed| {
                let pause = |time| paused.set(Some(time));
                end_failed_receiver(peer, decided, None, end_of_stream, pause, elapsed);
            });
            let expected = if reads_on {
                (vec![5], 30, None)
            } else {
                (vec![], 0, Some(FAILED_CLOSE_DELAY))
            };
            let seen = (drained.ended_stream, drained.returned, paused.get());
            assert_eq!(seen, expected, "{name}");
        }
    }

    /// `--timeout` or the module's `timeout` sets how long a failed session may
    /// stay open, as in rsync 3.5.3: a fixed 30 seconds would hold a session
    /// with a short timeout too long, and cut off a slow client with a long one.
    #[test]
    fn failed_receiver_waits_for_half_the_session_timeout() {
        let waits = |secs| failed_receiver_drain_timeout(NonZeroU64::new(secs)).as_secs();
        assert_eq!([0, 1, 5, 60, 300].map(waits), [30, 1, 3, 30, 150]);
    }

    /// A peer that writes a trailing goodbye burst then closes must be drained
    /// to EOF: every trailing byte is consumed and the loop returns only once
    /// the FIN arrives. This is the exact shape of the teardown race - trailing
    /// goodbye/codec bytes still in flight when the daemon starts to close.
    #[test]
    fn drains_all_trailing_bytes_then_returns_on_fin() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let peer = thread::spawn(move || {
            let (mut server, _) = listener.accept().expect("accept");
            // Trailing bytes larger than one drain chunk, then FIN via drop.
            server
                .write_all(&vec![0x5Au8; 20_000])
                .expect("write trailing");
            server.flush().expect("flush trailing");
            // Drop -> FIN -> EOF on the drain side.
        });

        let mut client = TcpStream::connect(addr).expect("connect loopback");
        drain_until_peer_eof(&mut client, Duration::from_secs(5));
        // Reaching here means the loop observed EOF (Ok(0)); if it had returned
        // early on the first non-empty read, the peer's FIN would be unobserved
        // and a real close would risk an abortive RST.
        peer.join().expect("peer join");
    }

    /// A silent peer that never sends and never FINs must not pin the thread:
    /// the bounded read timeout makes the drain return promptly. This is the
    /// anti-hang guard - the drain can never block indefinitely on a wedged
    /// peer (upstream's `set_io_timeout` around `noop_io_until_death`).
    #[test]
    fn returns_promptly_when_peer_is_silent() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let (drop_tx, drop_rx) = channel::<()>();
        let peer = thread::spawn(move || {
            let (server, _) = listener.accept().expect("accept");
            // Hold the connection open, silent, until the test says to drop it.
            let _ = drop_rx.recv();
            drop(server);
        });

        let mut client = TcpStream::connect(addr).expect("connect loopback");
        // The peer stays silent until signalled below, so a drain without
        // the bounded read timeout would never return.
        drain_until_peer_eof(&mut client, Duration::from_millis(200));
        drop_tx.send(()).expect("signal peer");
        peer.join().expect("peer join");
    }

    /// A peer that FINs immediately with no data drains instantly: the first
    /// read is EOF and the loop returns without blocking. This is the common
    /// case (peer already closed by the time the daemon reaches teardown).
    #[test]
    fn returns_immediately_on_prompt_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let peer = thread::spawn(move || {
            let (server, _) = listener.accept().expect("accept");
            drop(server); // immediate FIN
        });

        let mut client = TcpStream::connect(addr).expect("connect loopback");
        // An hour-long budget: a drain that waited it out instead of
        // returning on the FIN would hang the test.
        drain_until_peer_eof(&mut client, Duration::from_secs(3600));
        peer.join().expect("peer join");
    }
}
