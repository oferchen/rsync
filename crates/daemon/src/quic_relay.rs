//! The local connection between the QUIC front process and a session.
//!
//! The front process ends QUIC and relays the bytes of a connection over a
//! Unix socket pair. A socket pair alone cannot say how the client's stream
//! ended: a finished stream and a cut one both read as end of file. A second
//! pair, the end channel, carries that one fact.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use platform::fd_pass::RELAY_FDS;

/// Sent on the end channel when the client finished its stream.
const FINISHED: u8 = b'F';
/// Sent on the end channel when the client's stream was cut.
const CUT: u8 = b'C';

/// Creates both ends of a relayed connection.
pub(crate) fn relay_pair() -> io::Result<(RelayFront, QuicRelay)> {
    let (front_stream, session_stream) = UnixStream::pair()?;
    let (front_end, session_end) = UnixStream::pair()?;
    Ok((
        RelayFront {
            stream: front_stream,
            end: front_end,
        },
        QuicRelay::new(session_stream, session_end),
    ))
}

/// The front process's end of a relayed connection.
#[derive(Debug)]
pub(crate) struct RelayFront {
    stream: UnixStream,
    end: UnixStream,
}

impl RelayFront {
    /// The byte stream to and from the session.
    pub(crate) const fn stream(&self) -> &UnixStream {
        &self.stream
    }

    /// Ends the session's input. `finished` tells whether the client ended its
    /// stream or the connection was cut.
    ///
    /// The verdict is sent first, so it is there when the session reads the
    /// end of file.
    pub(crate) fn end_input(&self, finished: bool) {
        let verdict = if finished { FINISHED } else { CUT };
        // A failure means that the session is gone.
        let _ = (&self.end).write_all(&[verdict]);
        let _ = self.stream.shutdown(Shutdown::Write);
    }

    /// Blocks until the session has closed the connection, normally by its
    /// exit. The session sends nothing here, so only the end can arrive.
    pub(crate) fn wait_until_closed(&self) {
        let _ = (&self.end).read(&mut [0u8; 1]);
    }

    /// Refuses further output of the session, whose writes then fail as on a
    /// closed TCP connection.
    pub(crate) fn refuse_output(&self) {
        let _ = self.stream.shutdown(Shutdown::Read);
    }
}

/// The session's end of a relayed QUIC connection.
///
/// Reads and writes like a connected socket. A stream that the client did not
/// finish ends with the error of a reset TCP connection.
#[derive(Debug)]
pub struct QuicRelay {
    stream: UnixStream,
    end: Arc<StreamEnd>,
}

/// How the client's stream ended, asked once and shared by all clones.
#[derive(Debug)]
struct StreamEnd {
    channel: UnixStream,
    finished: OnceLock<bool>,
}

impl StreamEnd {
    /// Whether the client finished its stream. Call only at end of file: the
    /// front process has sent the verdict by then, or it is gone.
    fn finished(&self) -> bool {
        *self.finished.get_or_init(|| {
            let mut verdict = [0u8; 1];
            (&self.channel).read_exact(&mut verdict).is_ok() && verdict[0] == FINISHED
        })
    }
}

impl QuicRelay {
    fn new(stream: UnixStream, channel: UnixStream) -> Self {
        Self {
            stream,
            end: Arc::new(StreamEnd {
                channel,
                finished: OnceLock::new(),
            }),
        }
    }

    /// Rebuilds the connection from the descriptors of [`QuicRelay::fds`].
    pub(crate) fn from_fds([stream, end]: [OwnedFd; RELAY_FDS]) -> Self {
        Self::new(UnixStream::from(stream), UnixStream::from(end))
    }

    /// The descriptors to pass to another process.
    pub(crate) fn fds(&self) -> [BorrowedFd<'_>; RELAY_FDS] {
        [self.stream.as_fd(), self.end.channel.as_fd()]
    }

    /// The numbers of the descriptors that keep the connection open.
    pub(crate) fn raw_fds(&self) -> [RawFd; RELAY_FDS] {
        self.fds().map(|fd| fd.as_raw_fd())
    }

    /// Returns a second handle to the same connection.
    ///
    /// # Errors
    ///
    /// Returns the error of the failed descriptor duplication.
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            end: Arc::clone(&self.end),
        })
    }

    /// Bounds each read, as `UnixStream::set_read_timeout` does.
    ///
    /// # Errors
    ///
    /// Returns the error of the socket option.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    /// Bounds each write, as `UnixStream::set_write_timeout` does.
    ///
    /// # Errors
    ///
    /// Returns the error of the socket option.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    /// Finishes the output. The front process turns this into a QUIC FIN.
    ///
    /// # Errors
    ///
    /// Returns the error of `shutdown(2)`.
    pub fn finish_output(&self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Write)
    }
}

impl AsFd for QuicRelay {
    /// The byte stream, for a caller that polls it. It must still read through
    /// this type, which tells a cut stream from a finished one.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

impl Read for QuicRelay {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.stream.read(buf)?;
        if read == 0 && !buf.is_empty() && !self.end.finished() {
            return Err(fast_io::connection_reset());
        }
        Ok(read)
    }
}

impl Write for QuicRelay {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transfer polls the connection. It must learn there, too, that half an
    /// upload is not all of it.
    #[test]
    fn a_polled_cut_stream_ends_with_a_reset() {
        use fast_io::transport::{FdTransport, Transport};

        for finished in [true, false] {
            let (front, session) = relay_pair().expect("relay pair");
            let mut transport = FdTransport::socket(session).expect("transport");
            assert_eq!(
                transport.try_read(&mut [0u8; 1]).expect("no data yet"),
                None
            );
            front.end_input(finished);
            assert!(transport.wait(true, false, None).expect("wait").readable);
            let end = transport.try_read(&mut [0u8; 1]);
            if finished {
                assert_eq!(end.expect("end of file"), Some(0));
            } else {
                let error = end.expect_err("a cut stream is an error");
                assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            }
        }
    }

    /// A session that took a cut stream for a finished one could treat half of
    /// an upload as all of it. Bytes that arrived before the cut still count.
    #[test]
    fn a_cut_stream_ends_with_a_reset_and_a_finished_one_with_end_of_file() {
        for finished in [true, false] {
            let (front, mut session) = relay_pair().expect("relay pair");
            front.stream().write_all(b"tail").expect("write");
            front.end_input(finished);

            let mut tail = [0u8; 4];
            session.read_exact(&mut tail).expect("bytes before the end");
            assert_eq!(&tail, b"tail");
            let mut clone = session.try_clone().expect("clone");
            for reader in [&mut session, &mut clone] {
                let end = reader.read(&mut [0u8; 1]);
                if finished {
                    assert_eq!(end.expect("end of file"), 0);
                } else {
                    let error = end.expect_err("a cut stream is an error");
                    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
                }
            }
        }
    }

    /// The front process can die without a word; nobody finished the stream.
    #[test]
    fn a_dead_front_process_reads_as_a_cut() {
        let (front, mut session) = relay_pair().expect("relay pair");
        drop(front);
        let error = session
            .read(&mut [0u8; 1])
            .expect_err("a dead relay is an error");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }
}
