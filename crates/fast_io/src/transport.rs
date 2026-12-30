//! Non-blocking transfer transports with a readiness wait.
//!
//! Upstream drives every transfer byte through one `perform_io()` loop that
//! `poll(2)`s the input and output descriptors together, reading whatever has
//! arrived while it waits to write (upstream: io.c:1118-1121). That needs a
//! transport that can be asked "would this read or write block?" and "wake me
//! when either side is ready". [`Transport`](crate::transport::Transport) is that contract; every
//! connection kind implements it once, so the loop above it has one shape.
//!
//! The descriptors are switched to non-blocking mode when the transport is
//! built, as upstream does once at session start (upstream: main.c:1418-1419
//! for a server, main.c:1467-1468 for a client, util1.c:54
//! set_nonblocking()). Every duplicate of a descriptor shares that mode, so it
//! is undone when the transport goes: the end of a daemon session reads another
//! handle of the socket with a read timeout, which needs a blocking one.

use std::io;
use std::time::Duration;

/// Which directions a [`Transport::wait`] found ready.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Readiness {
    /// A read would not block: data, end of file or a pending error.
    pub readable: bool,
    /// A write would not block, or would fail at once.
    pub writable: bool,
}

/// A connection that reads and writes without blocking and can wait for
/// either direction.
///
/// Reads and writes never block: a call that would is answered `Ok(None)`.
/// The only blocking call is [`Transport::wait`], which sleeps until a
/// requested direction is ready or the timeout passes.
pub trait Transport {
    /// Reads into `buf` without blocking.
    ///
    /// Returns `Ok(Some(n))` for `n` bytes read, `Ok(Some(0))` at end of file
    /// and `Ok(None)` when no byte is available yet.
    ///
    /// # Errors
    ///
    /// Returns the transport's read error.
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>>;

    /// Writes from `buf` without blocking.
    ///
    /// Returns `Ok(Some(n))` for `n` bytes accepted and `Ok(None)` when the
    /// transport has no room yet.
    ///
    /// # Errors
    ///
    /// Returns the transport's write error, such as a broken pipe.
    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>>;

    /// Blocks until input is readable (when `input`), output is writable (when
    /// `output`), or `timeout` passes; `None` waits without a bound.
    ///
    /// A timeout returns a [`Readiness`] with neither flag set.
    ///
    /// # Errors
    ///
    /// Returns the wait error. An invalid descriptor is
    /// [`io::ErrorKind::InvalidInput`], which upstream treats as fatal
    /// (upstream: io.c:907-922 POLLNVAL).
    fn wait(
        &mut self,
        input: bool,
        output: bool,
        timeout: Option<Duration>,
    ) -> io::Result<Readiness>;

    /// Lets `period` pass without writing, for a caller that owes the
    /// bandwidth limit some time. With `input` it ends early when input
    /// becomes readable, and the [`Readiness`] says so; it never reports
    /// output.
    ///
    /// Without `input` nothing is polled: a peer that is gone would end every
    /// poll at once.
    ///
    /// # Errors
    ///
    /// As [`Transport::wait`].
    fn pause(&mut self, input: bool, period: Duration) -> io::Result<Readiness> {
        if input {
            return self.wait(true, false, Some(period));
        }
        std::thread::sleep(period);
        Ok(Readiness::default())
    }

    /// Whether [`Transport::wait`] and [`Transport::pause`] watch the input, so
    /// that a read never blocks. Without it a caller must send what the peer may
    /// be waiting for before it reads.
    fn can_poll(&self) -> bool {
        true
    }

    /// Pushes out anything the transport itself holds back. A descriptor
    /// holds nothing, so the default does nothing.
    ///
    /// # Errors
    ///
    /// Returns the transport's flush error.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    /// How many bytes [`Transport::try_write`] has taken that are not yet handed
    /// over to the system. A descriptor hands them over at once, so the default
    /// is 0. While it is not, the process must not end.
    ///
    /// After an answer above 0 the next [`Transport::wait`] for output ends as
    /// soon as fewer are left, and no longer when there is room. A write takes
    /// that back.
    ///
    /// # Errors
    ///
    /// Returns the error of a write that failed after its bytes were taken.
    fn finish_writes(&mut self) -> io::Result<usize> {
        Ok(0)
    }

    /// Reads into `buf`, waiting until there is something to read.
    ///
    /// For the lines before a transfer, which are read one after the other.
    ///
    /// upstream: io.c safe_read() polls before it reads
    ///
    /// # Errors
    ///
    /// Returns the read or wait error, never "would block".
    fn read_waiting(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(n) = self.try_read(buf)? {
                return Ok(n);
            }
            self.wait(true, false, None)?;
        }
    }

    /// Writes from `buf`, waiting until there is room for some of it.
    ///
    /// upstream: io.c safe_write() polls after a write that found no room
    ///
    /// # Errors
    ///
    /// Returns the write or wait error, never "would block".
    fn write_waiting(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            if let Some(n) = self.try_write(buf)? {
                return Ok(n);
            }
            self.wait(false, true, None)?;
        }
    }
}

/// A [`Transport`] over a blocking reader and writer that cannot be polled:
/// an in-memory stream, or a caller-supplied `Read`/`Write` pair.
///
/// Its reads and writes block, so a wait never offers both directions: a
/// wait that wants output reports only writable, and one that wants only
/// input reports readable. The loop above therefore never reads while it is
/// waiting to write - the behaviour of a blocking connection, kept exactly.
///
/// For the same reason it never answers "would block": a blocking socket that
/// reports `WouldBlock` has hit its `SO_RCVTIMEO`/`SO_SNDTIMEO` (`--timeout`),
/// so that error reaches the caller unchanged, as it did before the core.
pub struct BlockingStreams<R, W> {
    reader: R,
    writer: W,
}

impl<R: io::Read, W: io::Write> BlockingStreams<R, W> {
    /// Wraps a blocking `reader` and `writer`.
    pub fn new(reader: R, writer: W) -> Self {
        Self { reader, writer }
    }
}

impl<R: io::Read, W: io::Write> Transport for BlockingStreams<R, W> {
    fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        match retry_interrupted(|| self.reader.read(buf)) {
            Ok(0) if crate::signal::shutdown_requested() => Err(crate::signal::shutdown_error()),
            other => attribute_to_shutdown(other).map(Some),
        }
    }

    fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
        attribute_to_shutdown(retry_interrupted(|| self.writer.write(buf))).map(Some)
    }

    fn wait(
        &mut self,
        input: bool,
        output: bool,
        _timeout: Option<Duration>,
    ) -> io::Result<Readiness> {
        Ok(Readiness {
            readable: input && !output,
            writable: output,
        })
    }

    fn can_poll(&self) -> bool {
        false
    }

    /// A blocking stream cannot say whether input is there, so it only sleeps.
    fn pause(&mut self, _input: bool, period: Duration) -> io::Result<Readiness> {
        std::thread::sleep(period);
        Ok(Readiness::default())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// Reports an I/O failure that follows a shutdown request as the shutdown.
///
/// A blocking stream has no descriptor to poll, so a signal taken by another
/// thread reaches a blocked call only when the signal watcher shuts the wire
/// down under it (`core::signal::wake_blocked_io`). The call then fails with
/// `EPIPE` or similar, which is the shutdown's doing, not the peer's.
fn attribute_to_shutdown<T>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(_) if crate::signal::shutdown_requested() => Err(crate::signal::shutdown_error()),
        other => other,
    }
}

/// Retries a call that a signal interrupted, unless that signal requested a
/// shutdown: then the call is not reissued and the shutdown error is returned.
///
/// A blocking write interrupted by SIGTERM used to be reissued at once and
/// block again, so the transfer never stopped (task 757). upstream: the
/// handler exits from inside the signal (rsync.c:908, rsync.c:927), so a
/// blocked call never resumes.
fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if crate::signal::shutdown_requested() {
                    return Err(crate::signal::shutdown_error());
                }
            }
            other => return other,
        }
    }
}

/// Maps a would-block result to `Ok(None)` and retries an interrupted call.
#[cfg(any(unix, windows))]
fn non_blocking<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<Option<T>> {
    match retry_interrupted(&mut op) {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(unix)]
pub use unix::FdTransport;

#[cfg(unix)]
mod unix {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::time::Duration;

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    use super::{Readiness, Transport, attribute_to_shutdown, non_blocking};

    /// upstream: io.c:39-40 `POLL_RD_BITS` and `POLL_WR_BITS`.
    const READ_BITS: PollFlags = PollFlags::IN
        .union(PollFlags::PRI)
        .union(PollFlags::ERR)
        .union(PollFlags::HUP);
    const WRITE_BITS: PollFlags = PollFlags::OUT.union(PollFlags::ERR).union(PollFlags::HUP);

    /// A [`Transport`] over descriptors: a pipe pair (an rsh child or a
    /// `--server`'s stdio) or one socket used in both directions.
    pub struct FdTransport<I, O = File> {
        input: I,
        output: O,
        /// Both directions share one descriptor (a socket), so a wait polls
        /// a single row carrying both events (upstream: io.c:826-836).
        shared: bool,
        /// Undo the switch to non-blocking mode on drop.
        _blocking_again: [Option<BlockingAgain>; 2],
    }

    /// Gives a descriptor its previous status flags back.
    struct BlockingAgain {
        fd: OwnedFd,
        flags: OFlags,
    }

    impl Drop for BlockingAgain {
        fn drop(&mut self) {
            let _ = fcntl_setfl(&self.fd, self.flags);
        }
    }

    impl<I: AsFd + Read, O: AsFd + Write> FdTransport<I, O> {
        /// A transport reading `input` and writing `output`, both switched to
        /// non-blocking mode.
        ///
        /// # Errors
        ///
        /// Returns the `fcntl(2)` or `dup(2)` error.
        pub fn pair(input: I, output: O) -> io::Result<Self> {
            let blocking_again = [
                set_nonblocking(input.as_fd())?,
                set_nonblocking(output.as_fd())?,
            ];
            Ok(Self {
                input,
                output,
                shared: false,
                _blocking_again: blocking_again,
            })
        }
    }

    impl<S: AsFd + Read> FdTransport<S, File> {
        /// A transport over one socket used in both directions, switched to
        /// non-blocking mode. Writes go through a duplicate of the descriptor,
        /// which shares the open file description and its status flags.
        ///
        /// # Errors
        ///
        /// Returns the `fcntl(2)` or `dup(2)` error.
        pub fn socket(stream: S) -> io::Result<Self> {
            let blocking_again = [set_nonblocking(stream.as_fd())?, None];
            let output = File::from(stream.as_fd().try_clone_to_owned()?);
            Ok(Self {
                input: stream,
                output,
                shared: true,
                _blocking_again: blocking_again,
            })
        }
    }

    /// Switches `fd` to non-blocking mode and returns what undoes it, or `None`
    /// when it was in that mode already.
    ///
    /// upstream: util1.c:54 set_nonblocking() - OR `O_NONBLOCK` into the
    /// descriptor's status flags.
    fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<Option<BlockingAgain>> {
        let flags = fcntl_getfl(fd)?;
        if flags.contains(OFlags::NONBLOCK) {
            return Ok(None);
        }
        let blocking_again = BlockingAgain {
            fd: fd.try_clone_to_owned()?,
            flags,
        };
        fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
        Ok(Some(blocking_again))
    }

    impl<I: AsFd + Read, O: AsFd + Write> Transport for FdTransport<I, O> {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            // The signal watcher of a client shuts its socket down, which
            // reads as the end of the input.
            match non_blocking(|| self.input.read(buf)) {
                Ok(Some(0)) if crate::signal::shutdown_requested() => {
                    Err(crate::signal::shutdown_error())
                }
                other => attribute_to_shutdown(other),
            }
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            attribute_to_shutdown(non_blocking(|| self.output.write(buf)))
        }

        fn flush(&mut self) -> io::Result<()> {
            self.output.flush()
        }

        fn wait(
            &mut self,
            input: bool,
            output: bool,
            timeout: Option<Duration>,
        ) -> io::Result<Readiness> {
            let in_events = if input {
                PollFlags::IN | PollFlags::PRI
            } else {
                PollFlags::empty()
            };
            let out_events = if output {
                PollFlags::OUT
            } else {
                PollFlags::empty()
            };
            let timeout = timeout.map(Timespec::try_from).transpose().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "poll timeout out of range")
            })?;
            let in_fd = self.input.as_fd();
            let out_fd = self.output.as_fd();
            // upstream: io.c perform_io() - one descriptor serving both
            // directions gets a single row carrying both events, and a
            // direction nobody asked for gets none: poll reports a hang-up on
            // a row without events too, which would end every wait at once.
            // The wake descriptor is the last row; it turns readable when a
            // shutdown is requested, on whichever thread the signal landed.
            let mut fds = Vec::with_capacity(3);
            let mut row = |fd, events: PollFlags| {
                (!events.is_empty()).then(|| {
                    fds.push(PollFd::from_borrowed_fd(fd, events));
                    fds.len() - 1
                })
            };
            let (in_row, out_row) = if self.shared {
                let both = row(in_fd, in_events | out_events);
                (both, both)
            } else {
                (row(in_fd, in_events), row(out_fd, out_events))
            };
            let wake = crate::signal::wake_fd();
            if let Some(fd) = wake {
                fds.push(PollFd::from_borrowed_fd(fd, PollFlags::IN));
            }
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) => {}
                // upstream: io.c:922-942 - an interrupted poll is an empty one.
                Err(rustix::io::Errno::INTR) => {}
                Err(errno) => return Err(errno.into()),
            }
            if crate::signal::shutdown_requested() {
                return Err(crate::signal::shutdown_error());
            }
            let answer =
                |row: Option<usize>| row.map_or(PollFlags::empty(), |row| fds[row].revents());
            let revents = (answer(in_row), answer(out_row));
            // upstream: io.c:907-922 - a bad descriptor is reported through
            // revents, not the return value.
            if revents.0.contains(PollFlags::NVAL) || revents.1.contains(PollFlags::NVAL) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "poll reported an invalid descriptor",
                ));
            }
            Ok(Readiness {
                readable: input && revents.0.intersects(READ_BITS),
                writable: output && revents.1.intersects(WRITE_BITS),
            })
        }
    }
}

#[cfg(windows)]
pub use windows::SocketTransport;

#[cfg(any(windows, test))]
mod pipe;
#[cfg(windows)]
pub use pipe::PipeTransport;

#[cfg(windows)]
mod windows {
    use std::io::{self, Read, Write};
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;
    use std::time::Duration;

    use windows_sys::Win32::Networking::WinSock::{
        POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, SOCKET, SOCKET_ERROR, WSAPOLLFD,
        WSAPoll,
    };

    use super::{Readiness, Transport, non_blocking};

    /// A [`Transport`] over one TCP socket used in both directions, waited on
    /// with `WSAPoll`.
    pub struct SocketTransport {
        stream: TcpStream,
    }

    impl SocketTransport {
        /// Switches `stream` to non-blocking mode and wraps it.
        ///
        /// # Errors
        ///
        /// Returns the `ioctlsocket` error.
        pub fn new(stream: TcpStream) -> io::Result<Self> {
            stream.set_nonblocking(true)?;
            Ok(Self { stream })
        }
    }

    impl Transport for SocketTransport {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            non_blocking(|| self.stream.read(buf))
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            non_blocking(|| self.stream.write(buf))
        }

        fn wait(
            &mut self,
            input: bool,
            output: bool,
            timeout: Option<Duration>,
        ) -> io::Result<Readiness> {
            let mut events = 0;
            if input {
                events |= POLLRDNORM;
            }
            if output {
                events |= POLLWRNORM;
            }
            let mut fd = WSAPOLLFD {
                fd: self.stream.as_raw_socket() as SOCKET,
                events,
                revents: 0,
            };
            let timeout_ms =
                timeout.map_or(-1, |t| i32::try_from(t.as_millis()).unwrap_or(i32::MAX));
            // SAFETY: `fd` is one valid, initialised WSAPOLLFD on the stack and
            // the count passed is 1, so WSAPoll reads and writes only it. The
            // socket it names is owned by `self.stream`, which outlives the call.
            let rc = unsafe { WSAPoll(&raw mut fd, 1, timeout_ms) };
            if rc == SOCKET_ERROR {
                return Err(io::Error::last_os_error());
            }
            if fd.revents & POLLNVAL != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "WSAPoll reported an invalid socket",
                ));
            }
            let failed = fd.revents & (POLLERR | POLLHUP) != 0;
            Ok(Readiness {
                readable: input && (fd.revents & POLLRDNORM != 0 || failed),
                writable: output && (fd.revents & POLLWRNORM != 0 || failed),
            })
        }
    }
}

#[cfg(test)]
mod blocking_tests {
    use std::io::{self, Cursor};
    use std::time::Duration;

    use super::{BlockingStreams, Readiness, Transport};

    /// WHY: a stream that cannot be polled must never be read while the loop
    /// waits to write, or a blocking read would stall the write forever.
    #[test]
    fn a_wait_for_output_never_offers_input() {
        let mut t = BlockingStreams::new(Cursor::new(b"in".to_vec()), Vec::new());
        assert_eq!(
            t.wait(true, true, None).unwrap(),
            Readiness {
                readable: false,
                writable: true
            }
        );
        assert_eq!(
            t.wait(true, false, None).unwrap(),
            Readiness {
                readable: true,
                writable: false
            }
        );
        let mut buf = [0u8; 2];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(2));
        assert_eq!(t.try_write(b"out").unwrap(), Some(3));
    }

    /// A reader standing in for a blocking socket whose `SO_RCVTIMEO` expired.
    struct TimedOutSocket;

    impl std::io::Read for TimedOutSocket {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::WouldBlock.into())
        }
    }

    /// WHY: on a blocking socket `WouldBlock` is the `--timeout` firing. Read
    /// as "not ready", the core would wait (instantly ready) and retry forever,
    /// so a client facing a silent daemon never times out - upstream's
    /// msg-io-timeout-zero test caught exactly that hang.
    #[test]
    fn a_blocking_socket_timeout_is_an_error_not_a_retry() {
        let mut t = BlockingStreams::new(TimedOutSocket, Vec::new());
        let err = t.try_read(&mut [0u8; 1]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    /// A connection that is ready for a direction only after a wait for it.
    #[derive(Default)]
    struct Late {
        ready: Readiness,
        waits: Vec<(bool, bool)>,
    }

    impl Transport for Late {
        fn try_read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
            Ok(self.ready.readable.then_some(buf.len()))
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<Option<usize>> {
            Ok(self.ready.writable.then_some(buf.len()))
        }

        fn wait(
            &mut self,
            input: bool,
            output: bool,
            _timeout: Option<Duration>,
        ) -> io::Result<Readiness> {
            assert!(self.waits.is_empty(), "the first wait was the wrong one");
            self.waits.push((input, output));
            self.ready = Readiness {
                readable: input,
                writable: output,
            };
            Ok(self.ready)
        }
    }

    /// WHY: a daemon that a remote shell started talks over descriptors that
    /// may be in non-blocking mode. The lines before the transfer must wait for
    /// the client there; "nothing yet" ended the session with exit 12.
    #[test]
    fn a_waiting_call_waits_for_its_own_direction() {
        let mut t = Late::default();
        assert_eq!(t.read_waiting(&mut [0u8; 3]).unwrap(), 3);
        assert_eq!(t.waits, [(true, false)]);

        let mut t = Late::default();
        assert_eq!(t.write_waiting(b"line").unwrap(), 4);
        assert_eq!(t.waits, [(false, true)]);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::{FdTransport, Readiness, Transport};

    const NOW: Option<Duration> = Some(Duration::ZERO);

    fn pair() -> (FdTransport<UnixStream>, UnixStream) {
        let (ours, peer) = UnixStream::pair().unwrap();
        (FdTransport::socket(ours).unwrap(), peer)
    }

    /// WHY: perform_io must never park in read(2); an empty transport answers
    /// "nothing yet" instead of blocking (upstream: io.c:977 EWOULDBLOCK).
    #[test]
    fn an_empty_read_reports_would_block() {
        let (mut t, _peer) = pair();
        let mut buf = [0u8; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), None);
        assert_eq!(t.wait(true, false, NOW).unwrap(), Readiness::default());
    }

    /// WHY: the loop reads as soon as poll says input is there.
    #[test]
    fn arrived_input_is_readable_and_read() {
        let (mut t, mut peer) = pair();
        peer.write_all(b"peer").unwrap();
        let ready = t.wait(true, true, NOW).unwrap();
        assert!(ready.readable && ready.writable);
        let mut buf = [0u8; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(4));
        assert_eq!(&buf[..4], b"peer");
    }

    /// WHY: a full send buffer must make the writer wait in poll, not spin
    /// and not block in write(2) (upstream: io.c:1037 EWOULDBLOCK).
    #[test]
    fn a_full_output_reports_would_block_and_not_writable() {
        let (mut t, mut peer) = pair();
        let chunk = [0u8; 65536];
        let mut sent = 0usize;
        while let Some(n) = t.try_write(&chunk).unwrap() {
            sent += n;
        }
        assert!(sent > 0);
        assert!(!t.wait(false, true, NOW).unwrap().writable);
        let mut drain = vec![0u8; sent];
        peer.read_exact(&mut drain).unwrap();
        assert!(t.wait(false, true, NOW).unwrap().writable);
    }

    /// WHY: a peer that closes is input upstream must still read - EOF is a
    /// readable event (POLL_RD_BITS includes POLLHUP), and a write then fails
    /// rather than blocking.
    #[test]
    fn a_closed_peer_is_readable_eof_and_a_write_error() {
        let (mut t, peer) = pair();
        drop(peer);
        assert!(t.wait(true, false, NOW).unwrap().readable);
        let mut buf = [0u8; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(0));
        let err = t.try_write(b"x").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// WHY: an rsh transport has two descriptors; each direction must be
    /// polled on its own row and reported separately.
    #[test]
    fn a_pipe_pair_reports_each_direction_from_its_own_descriptor() {
        let (in_ours, mut in_peer) = UnixStream::pair().unwrap();
        let (out_ours, _out_peer) = UnixStream::pair().unwrap();
        let mut t = FdTransport::pair(in_ours, out_ours).unwrap();
        assert_eq!(
            t.wait(true, true, NOW).unwrap(),
            Readiness {
                readable: false,
                writable: true
            }
        );
        in_peer.write_all(b"x").unwrap();
        assert!(t.wait(true, false, NOW).unwrap().readable);
    }

    /// WHY: poll reports a closed output even to a caller that waits for input
    /// only. Such a wait would end at once, again and again, and the process
    /// would spin until the peer sends something. The wait has to last as long
    /// as it was asked to.
    #[test]
    fn a_closed_output_does_not_end_a_wait_for_input() {
        const ASKED: Duration = Duration::from_millis(20);
        let (input, _in_peer) = UnixStream::pair().unwrap();
        let (output, out_peer) = UnixStream::pair().unwrap();
        drop(out_peer);
        let mut t = FdTransport::pair(input, output).unwrap();
        let start = std::time::Instant::now();
        assert_eq!(
            t.wait(true, false, Some(ASKED)).unwrap(),
            Readiness::default()
        );
        assert!(start.elapsed() >= ASKED);
    }

    /// WHY: building the transport is what switches the descriptor to
    /// non-blocking mode, as upstream's set_nonblocking() does at start.
    #[test]
    fn construction_sets_nonblocking() {
        use rustix::fs::{OFlags, fcntl_getfl};
        let (ours, _peer) = UnixStream::pair().unwrap();
        let alias = ours.try_clone().unwrap();
        let _t = FdTransport::socket(ours).unwrap();
        // The flag lives on the open file description, which `alias` shares.
        let flags = fcntl_getfl(&alias).unwrap();
        assert!(flags.contains(OFlags::NONBLOCK));
    }

    /// WHY: the daemon ends a session by reading another handle of the socket
    /// until the client closes. That handle shares the mode of this one, and in
    /// non-blocking mode the read would return at once and spin.
    #[test]
    fn dropping_a_transport_gives_the_descriptors_their_mode_back() {
        use rustix::fs::{OFlags, fcntl_getfl};
        let nonblocking = |fd: &UnixStream| fcntl_getfl(fd).unwrap().contains(OFlags::NONBLOCK);

        let (ours, _peer) = UnixStream::pair().unwrap();
        let alias = ours.try_clone().unwrap();
        drop(FdTransport::socket(ours).unwrap());
        assert!(!nonblocking(&alias), "a socket");

        let (input, output) = UnixStream::pair().unwrap();
        let aliases = [input.try_clone().unwrap(), output.try_clone().unwrap()];
        drop(FdTransport::pair(input, output).unwrap());
        assert!(!aliases.iter().any(nonblocking), "a pair");

        let (ours, _peer) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let alias = ours.try_clone().unwrap();
        drop(FdTransport::socket(ours).unwrap());
        assert!(nonblocking(&alias), "a mode set before stays");
    }

    /// WHY: on a signal the watcher of a client shuts the socket down to wake a
    /// blocked read. That end of input is the doing of the signal. Taken for the
    /// end of the daemon, it would be reported as a lost connection.
    #[test]
    fn the_end_of_input_after_a_shutdown_request_is_the_shutdown() {
        let (mut t, peer) = pair();
        drop(peer);
        crate::signal::reset_shutdown_for_testing();
        assert_eq!(t.try_read(&mut [0u8; 1]).unwrap(), Some(0));
        crate::signal::mark_shutdown();
        let err = t.try_read(&mut [0u8; 1]).unwrap_err();
        crate::signal::reset_shutdown_for_testing();
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<crate::signal::SignalShutdown>
            ),
            "{err}"
        );
    }

    /// Task 757: a write interrupted by the signal that requested a shutdown
    /// must not be reissued. It used to be, and the reissued write blocked
    /// for good on a peer that had stopped reading. Without a shutdown an
    /// interrupted call is still retried.
    #[test]
    fn an_interrupted_call_is_not_reissued_once_a_shutdown_is_requested() {
        let interrupted_twice = |calls: &mut u32| -> std::io::Result<()> {
            *calls += 1;
            if *calls < 3 {
                Err(std::io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        };
        crate::signal::reset_shutdown_for_testing();
        let mut calls = 0;
        assert!(super::retry_interrupted(|| interrupted_twice(&mut calls)).is_ok());
        assert_eq!(calls, 3, "without a shutdown the call is retried");

        crate::signal::mark_shutdown();
        let mut calls = 0;
        let err = super::retry_interrupted(|| interrupted_twice(&mut calls)).unwrap_err();
        assert_eq!(calls, 1, "the interrupted call must not be reissued");
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<crate::signal::SignalShutdown>
            ),
            "{err}"
        );
        crate::signal::reset_shutdown_for_testing();
    }

    /// Task 757: a blocking stream has nothing to poll, so when the signal
    /// lands on another thread the watcher shuts the wire down under the
    /// blocked write (core's `wake_blocked_io`). The write must then end with
    /// the shutdown error, not the `EPIPE` the shutdown causes. Here the
    /// writing thread masks the signal, the test thread takes it and then
    /// does the watcher's part.
    #[test]
    fn a_shut_down_wire_ends_a_blocked_stream_write_with_the_shutdown_error() {
        use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask, raise};
        use std::sync::mpsc;

        extern "C" fn on_signal(_: std::os::raw::c_int) {
            crate::signal::mark_shutdown();
        }

        crate::signal::reset_shutdown_for_testing();
        crate::signal::install_signal_handler(libc::SIGUSR1, on_signal).unwrap();

        let (ours, _peer) = UnixStream::pair().unwrap();
        let watcher_end = ours.try_clone().unwrap();
        let reader = ours.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        let writer = std::thread::spawn(move || {
            let mut blocked = SigSet::empty();
            blocked.add(Signal::SIGUSR1);
            pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&blocked), None).unwrap();
            let mut streams = super::BlockingStreams::new(reader, ours);
            let chunk = [0u8; 65536];
            let err = loop {
                if let Err(err) = streams.try_write(&chunk) {
                    break err;
                }
            };
            tx.send(err).unwrap();
        });

        raise(Signal::SIGUSR1).unwrap();
        watcher_end.shutdown(std::net::Shutdown::Both).unwrap();
        // The bound only turns the hang this test exists for into a failure.
        let err = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the blocked write never returned");
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<crate::signal::SignalShutdown>
            ),
            "{err}"
        );
        writer.join().unwrap();
        crate::signal::reset_shutdown_for_testing();
    }

    /// Task 757: a process-directed signal reaches one thread that does not
    /// block it, which need not be the thread waiting on the wire. Here the
    /// waiting thread blocks the signal and the signal is raised on another
    /// thread; the wait must still end, through the wake socket, with the
    /// shutdown error. Without the wake row the wait parks until the peer
    /// reads, which this peer never does.
    #[test]
    fn a_signal_taken_by_another_thread_ends_a_blocked_wait() {
        use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask, raise};
        use std::sync::mpsc;

        extern "C" fn on_signal(_: std::os::raw::c_int) {
            crate::signal::mark_shutdown();
        }

        crate::signal::arm_wake().unwrap();
        crate::signal::reset_shutdown_for_testing();
        crate::signal::install_signal_handler(libc::SIGUSR2, on_signal).unwrap();

        let (ours, _peer) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        {
            let mut filler = &ours;
            while filler.write(&[0u8; 65536]).is_ok() {}
        }
        let (tx, rx) = mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let mut blocked = SigSet::empty();
            blocked.add(Signal::SIGUSR2);
            pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&blocked), None).unwrap();
            let mut transport = FdTransport::socket(ours).unwrap();
            tx.send(transport.wait(false, true, None)).unwrap();
        });

        raise(Signal::SIGUSR2).unwrap();
        // The bound only turns the hang this test exists for into a failure.
        let result = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the blocked wait never returned");
        let err = result.unwrap_err();
        assert!(
            err.get_ref().is_some_and(
                <dyn std::error::Error + Send + Sync>::is::<crate::signal::SignalShutdown>
            ),
            "{err}"
        );
        waiter.join().unwrap();
        crate::signal::reset_shutdown_for_testing();
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::time::Duration;

    use super::{Readiness, SocketTransport, Transport};

    const NOW: Option<Duration> = Some(Duration::ZERO);

    fn pair() -> (SocketTransport, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        (SocketTransport::new(ours).unwrap(), peer)
    }

    /// WHY: perform_io must never park in recv(); an empty socket answers
    /// "nothing yet" (upstream: io.c:977 EWOULDBLOCK).
    #[test]
    fn an_empty_read_reports_would_block() {
        let (mut t, _peer) = pair();
        let mut buf = [0u8; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), None);
        assert!(!t.wait(true, false, NOW).unwrap().readable);
    }

    /// WHY: WSAPoll's POLLRDNORM must surface as readable so the loop reads
    /// what has arrived.
    #[test]
    fn arrived_input_is_readable_and_read() {
        let (mut t, mut peer) = pair();
        peer.write_all(b"peer").unwrap();
        let ready = t.wait(true, false, None).unwrap();
        assert_eq!(
            ready,
            Readiness {
                readable: true,
                writable: false
            }
        );
        let mut buf = [0u8; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(4));
        assert_eq!(&buf[..4], b"peer");
    }

    /// WHY: a full send buffer must make the writer wait, not spin.
    #[test]
    fn a_full_output_reports_would_block_and_not_writable() {
        let (mut t, mut peer) = pair();
        let chunk = [0u8; 65536];
        let mut sent = 0usize;
        while let Some(n) = t.try_write(&chunk).unwrap() {
            sent += n;
        }
        assert!(sent > 0);
        assert!(!t.wait(false, true, NOW).unwrap().writable);
        let mut drain = vec![0u8; sent];
        peer.read_exact(&mut drain).unwrap();
        assert!(t.wait(false, true, None).unwrap().writable);
    }

    /// WHY: a peer that closes is input upstream still reads - end of file is
    /// a readable event.
    #[test]
    fn a_closed_peer_is_readable_eof() {
        let (mut t, peer) = pair();
        drop(peer);
        assert!(t.wait(true, false, None).unwrap().readable);
        let mut buf = [0u8; 8];
        assert_eq!(t.try_read(&mut buf).unwrap(), Some(0));
    }
}
