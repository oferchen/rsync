//! Unified stream abstraction for plain TCP and stdio daemon connections.
//!
//! [`DaemonStream`] transparently handles plain `TcpStream` and stdio-based
//! connections behind a single type that implements `Read + Write`. This lets
//! the daemon's session handler, greeting exchange, and module access code
//! operate identically regardless of the transport.
//!
//! The `Stdio` variant supports the `--server --daemon` remote-shell daemon
//! mode where stdin/stdout are used instead of a TCP socket.
//! upstream: main.c:2188-2192 - under `am_server`, `if (am_daemon)
//! return start_daemon(STDIN_FILENO, STDOUT_FILENO);`

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::time::Duration;

#[cfg(all(unix, feature = "quic"))]
use crate::quic_relay::QuicRelay;

use fast_io::transport::Transport;

/// The two descriptors of a stdio session, polled together.
#[cfg(unix)]
pub(crate) type StdioTransport = fast_io::transport::FdTransport<Arc<File>, Arc<File>>;

/// The two handles of a stdio session, which block.
#[cfg(not(unix))]
pub(crate) type StdioTransport = fast_io::transport::BlockingStreams<Arc<File>, Arc<File>>;

/// Joined stdin/stdout pair for daemon stdio mode.
///
/// Reads come from stdin, writes go to stdout. This supports the
/// `--server --daemon` remote-shell daemon mode where the daemon protocol
/// runs over an existing connection's stdin/stdout rather than a TCP socket.
///
/// The handles are not buffered, so nothing the client sends is held back from
/// the transfer. On Unix they are in non-blocking mode, and reads and writes
/// here wait for the client.
///
/// upstream: main.c:2192 - `start_daemon(STDIN_FILENO, STDOUT_FILENO)`
/// (clientserver.c:1676) serves the daemon protocol over the inherited file
/// descriptors.
pub struct StdioPair {
    input: Arc<File>,
    output: Arc<File>,
    transport: StdioTransport,
    /// Whether a remote shell spawned this daemon (upstream `am_daemon < 0`)
    /// rather than inetd (`am_daemon > 0`).
    remote_shell: bool,
}

impl StdioPair {
    /// Creates a new stdio pair that reads `input` and writes `output`, for a
    /// daemon that was not spawned by a remote shell (inetd).
    ///
    /// # Errors
    ///
    /// Returns the error of switching a descriptor to non-blocking mode.
    pub fn new(input: File, output: File) -> io::Result<Self> {
        let (input, output) = (Arc::new(input), Arc::new(output));
        Ok(Self {
            transport: stdio_transport(&input, &output)?,
            input,
            output,
            remote_shell: false,
        })
    }

    /// Creates a stdio pair for a daemon a remote shell spawned with
    /// `--server --daemon` (upstream `am_daemon < 0`), whose stderr reaches
    /// the client through that shell.
    ///
    /// # Errors
    ///
    /// Same as [`Self::new`].
    pub fn remote_shell(input: File, output: File) -> io::Result<Self> {
        Ok(Self {
            remote_shell: true,
            ..Self::new(input, output)?
        })
    }

    /// The pair on this process's own standard input and output, as a remote
    /// shell hands them over.
    ///
    /// Both stay in non-blocking mode after the session, as rsync leaves them.
    ///
    /// upstream: main.c main() - set_nonblocking() on both, then start_daemon()
    ///
    /// # Errors
    ///
    /// Returns the error of switching or duplicating a descriptor.
    pub fn inherited() -> io::Result<Self> {
        fast_io::force_nonblocking_stdio()?;
        Self::remote_shell(unbuffered(io::stdin())?, unbuffered(io::stdout())?)
    }

    /// The transport a transfer runs over: the same two handles.
    pub(crate) fn transport(&self) -> io::Result<StdioTransport> {
        stdio_transport(&self.input, &self.output)
    }
}

/// Reads `input` and writes `output`, polling both where they can be polled.
fn stdio_transport(input: &Arc<File>, output: &Arc<File>) -> io::Result<StdioTransport> {
    let (input, output) = (Arc::clone(input), Arc::clone(output));
    #[cfg(unix)]
    let transport = StdioTransport::pair(input, output)?;
    #[cfg(not(unix))]
    let transport = StdioTransport::new(input, output);
    Ok(transport)
}

/// Another handle on a standard stream, past the buffer std keeps for it.
#[cfg(unix)]
fn unbuffered(stream: impl std::os::fd::AsFd) -> io::Result<File> {
    Ok(stream.as_fd().try_clone_to_owned()?.into())
}

/// Another handle on a standard stream, past the buffer std keeps for it.
#[cfg(windows)]
fn unbuffered(stream: impl std::os::windows::io::AsHandle) -> io::Result<File> {
    Ok(stream.as_handle().try_clone_to_owned()?.into())
}

/// A daemon connection that is either a plain TCP stream or a stdio pair for
/// remote-shell daemon mode.
///
/// Implements `Read` and `Write` by delegating to the inner stream,
/// making it a drop-in replacement for `TcpStream` in the daemon's
/// session handler pipeline.
///
/// # Variants
///
/// - `Plain` - unencrypted TCP.
/// - `Stdio` - stdin/stdout pair for `--server --daemon` remote-shell mode.
pub enum DaemonStream {
    /// Unencrypted TCP connection.
    Plain(TcpStream),

    /// Stdio-based connection for remote-shell daemon mode.
    ///
    /// Used when the daemon is invoked via `--server --daemon` over an
    /// existing connection (e.g., SSH). Reads from stdin, writes to stdout.
    /// upstream: main.c:2192 - `start_daemon(STDIN_FILENO, STDOUT_FILENO)`.
    Stdio(StdioPair),

    /// QUIC connection relayed by the QUIC front process (oc extension,
    /// feature `quic`, default off).
    ///
    /// The front process terminates QUIC and hands the daemon one end of a
    /// local connection, so the session sees a plain byte stream: the peer's
    /// FIN arrives as EOF and a cut connection as a reset.
    /// It carries no `TcpStream` (so [`DaemonStream::tcp_stream`] is `None`,
    /// like `Stdio`) and is not a stdio pipe. Upstream has no QUIC transport -
    /// this is oc-original.
    #[cfg(all(unix, feature = "quic"))]
    QuicRelay(QuicRelay),
}

impl DaemonStream {
    /// Wraps a plain TCP stream (no encryption).
    pub fn plain(stream: TcpStream) -> Self {
        Self::Plain(stream)
    }

    /// Wraps a stdio pair for remote-shell daemon mode.
    pub fn stdio(pair: StdioPair) -> Self {
        Self::Stdio(pair)
    }

    /// Wraps a QUIC connection relayed by the QUIC front process (oc
    /// extension, feature `quic`).
    #[cfg(all(unix, feature = "quic"))]
    pub fn quic_relay(relay: QuicRelay) -> Self {
        Self::QuicRelay(relay)
    }

    /// Configures the read timeout on the underlying TCP socket.
    ///
    /// Delegates to `TcpStream::set_read_timeout`. No-op for stdio streams
    /// (pipes do not support socket timeouts).
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(dur),
            Self::Stdio(_) => Ok(()),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => s.set_read_timeout(dur),
        }
    }

    /// Configures the write timeout on the underlying TCP socket.
    ///
    /// No-op for stdio streams.
    pub fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_write_timeout(dur),
            Self::Stdio(_) => Ok(()),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => s.set_write_timeout(dur),
        }
    }

    /// Enables or disables `TCP_NODELAY` on the underlying socket.
    ///
    /// No-op for stdio streams.
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.set_nodelay(nodelay),
            Self::Stdio(_) => Ok(()),
            // TCP_NODELAY has no QUIC analogue; the transport paces its own
            // datagrams, so this is a no-op rather than an error.
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(_) => Ok(()),
        }
    }

    /// Shuts down the read, write, or both halves of the connection.
    ///
    /// No-op for stdio streams (stdin/stdout are closed when the process
    /// exits). A QUIC relay has only its write half to shut down.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.shutdown(how),
            Self::Stdio(_) => Ok(()),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => match how {
                Shutdown::Read => Ok(()),
                Shutdown::Write | Shutdown::Both => s.finish_output(),
            },
        }
    }

    /// Returns a reference to the underlying `TcpStream`, if available.
    ///
    /// Returns `None` for stdio streams which have no underlying TCP socket.
    pub fn tcp_stream(&self) -> Option<&TcpStream> {
        match self {
            Self::Plain(s) => Some(s),
            Self::Stdio(_) => None,
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(_) => None,
        }
    }

    /// Returns `true` if a remote shell spawned this daemon (upstream
    /// `am_daemon < 0`), so its stderr reaches the client.
    ///
    /// upstream: clientserver.c:1217-1218 - only `am_daemon > 0` (a listener or
    /// inetd) forces `msgs2stderr = 0`.
    pub fn is_remote_shell(&self) -> bool {
        matches!(self, Self::Stdio(pair) if pair.remote_shell)
    }

    /// Returns `true` if this is a stdio-based connection.
    pub fn is_stdio(&self) -> bool {
        self.stdio_pair().is_some()
    }

    /// Returns the stdio pair, if this is a stdio-based connection.
    pub(crate) fn stdio_pair(&self) -> Option<&StdioPair> {
        match self {
            Self::Stdio(pair) => Some(pair),
            Self::Plain(_) => None,
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(_) => None,
        }
    }

    /// Returns the relay, if this is a QUIC connection.
    ///
    /// The transfer stage splits it into independent read/write handles with
    /// [`QuicRelay::try_clone`].
    #[cfg(all(unix, feature = "quic"))]
    pub fn quic_relay_stream(&self) -> Option<&QuicRelay> {
        match self {
            Self::QuicRelay(s) => Some(s),
            _ => None,
        }
    }

    /// Consumes the `DaemonStream` and returns the inner `TcpStream`.
    ///
    /// For the `Plain` variant this is a no-op unwrap.
    ///
    /// # Panics
    ///
    /// Panics if called on a `Stdio` variant, which has no `TcpStream`.
    pub fn into_tcp_stream(self) -> TcpStream {
        match self {
            Self::Plain(s) => s,
            Self::Stdio(_) => panic!("cannot extract TcpStream from Stdio variant"),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(_) => panic!("cannot extract TcpStream from QuicRelay variant"),
        }
    }
}

impl Read for DaemonStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Stdio(pair) => pair.transport.read_waiting(buf),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => s.read(buf),
        }
    }
}

impl Write for DaemonStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Stdio(pair) => pair.transport.write_waiting(buf),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Stdio(pair) => pair.transport.flush(),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => s.flush(),
        }
    }
}

impl std::fmt::Debug for DaemonStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(s) => f.debug_tuple("DaemonStream::Plain").field(s).finish(),
            Self::Stdio(_) => f
                .debug_tuple("DaemonStream::Stdio")
                .field(&"<stdio>")
                .finish(),
            #[cfg(all(unix, feature = "quic"))]
            Self::QuicRelay(s) => f.debug_tuple("DaemonStream::QuicRelay").field(s).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;
    use std::net::TcpListener;

    /// Creates a connected pair of TCP streams for testing.
    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn plain_read_write_roundtrip() {
        let (client, server) = connected_pair();
        let mut daemon = DaemonStream::plain(server);
        let mut client = client;

        let payload = b"hello daemon";
        client.write_all(payload).unwrap();
        client.flush().unwrap();

        let mut buf = [0u8; 64];
        let n = daemon.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], payload);
    }

    #[test]
    fn plain_write_read_roundtrip() {
        let (client, server) = connected_pair();
        let mut daemon = DaemonStream::plain(server);

        let payload = b"response from daemon";
        daemon.write_all(payload).unwrap();
        daemon.flush().unwrap();

        let mut client = client;
        let mut buf = [0u8; 64];
        let n = client.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], payload);
    }

    #[test]
    fn plain_tcp_stream_ref() {
        let (_client, server) = connected_pair();
        let addr = server.local_addr().unwrap();
        let daemon = DaemonStream::plain(server);
        assert_eq!(daemon.tcp_stream().unwrap().local_addr().unwrap(), addr);
    }

    #[test]
    fn plain_into_tcp_stream() {
        let (_client, server) = connected_pair();
        let addr = server.local_addr().unwrap();
        let daemon = DaemonStream::plain(server);
        let recovered = daemon.into_tcp_stream();
        assert_eq!(recovered.local_addr().unwrap(), addr);
    }

    #[test]
    fn plain_set_timeouts() {
        let (_client, server) = connected_pair();
        let daemon = DaemonStream::plain(server);
        let dur = Some(Duration::from_secs(5));
        daemon.set_read_timeout(dur).unwrap();
        daemon.set_write_timeout(dur).unwrap();
    }

    #[test]
    fn plain_set_nodelay() {
        let (_client, server) = connected_pair();
        let daemon = DaemonStream::plain(server);
        daemon.set_nodelay(true).unwrap();
    }

    /// A stdio session that has `input` to read, and what it writes.
    fn stdio_session(input: &[u8]) -> (DaemonStream, File) {
        let mut from_client = tempfile::tempfile().unwrap();
        from_client.write_all(input).unwrap();
        from_client.rewind().unwrap();
        let to_client = tempfile::tempfile().unwrap();
        let pair = StdioPair::new(from_client, to_client.try_clone().unwrap()).unwrap();
        (DaemonStream::stdio(pair), to_client)
    }

    /// Only a daemon a remote shell spawned keeps a stderr the client sees;
    /// inetd and the listener do not (clientserver.c:1217-1218).
    #[test]
    fn only_a_remote_shell_stdio_pair_reports_a_remote_shell() {
        let file = || tempfile::tempfile().unwrap();
        let pair = StdioPair::remote_shell(file(), file()).unwrap();
        assert!(DaemonStream::stdio(pair).is_remote_shell());
        let pair = StdioPair::new(file(), file()).unwrap();
        assert!(!DaemonStream::stdio(pair).is_remote_shell());
    }

    #[test]
    fn plain_shutdown() {
        let (_client, server) = connected_pair();
        let daemon = DaemonStream::plain(server);
        daemon.shutdown(Shutdown::Both).unwrap();
    }

    #[test]
    fn plain_debug_format() {
        let (_client, server) = connected_pair();
        let daemon = DaemonStream::plain(server);
        let debug = format!("{daemon:?}");
        assert!(debug.contains("Plain"), "got: {debug}");
    }

    #[test]
    fn stdio_read_write_roundtrip() {
        let input = b"hello from client";
        let (mut daemon, mut to_client) = stdio_session(input);

        let mut buf = [0u8; 64];
        let n = daemon.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], input);

        let response = b"hello from daemon";
        daemon.write_all(response).unwrap();
        daemon.flush().unwrap();
        to_client.rewind().unwrap();
        let mut sent = Vec::new();
        to_client.read_to_end(&mut sent).unwrap();
        assert_eq!(sent, response);
    }

    /// A transfer reads the client while it waits to write, so that neither
    /// side stops for ever when both have much to send. The remote shell may
    /// hand over descriptors in either mode.
    ///
    /// upstream: io.c perform_io()
    #[cfg(unix)]
    #[test]
    fn a_stdio_transfer_sees_input_while_the_output_is_full() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        const NOW: Option<Duration> = Some(Duration::ZERO);
        for nonblocking in [false, true] {
            let (input, mut from_client) = io::pipe().unwrap();
            let (_to_client, output) = io::pipe().unwrap();
            let (input, output) = (OwnedFd::from(input), OwnedFd::from(output));
            if nonblocking {
                for fd in [&input, &output] {
                    // A socket type only for its safe call; the mode is that
                    // of any descriptor.
                    let fd = fd.try_clone().unwrap();
                    UnixStream::from(fd).set_nonblocking(true).unwrap();
                }
            }
            let pair = StdioPair::remote_shell(input.into(), output.into()).unwrap();
            let mut transfer = pair.transport().unwrap();

            let block = [0u8; 65536];
            while transfer.try_write(&block).unwrap().is_some() {}
            assert!(!transfer.wait(true, true, NOW).unwrap().readable);
            from_client.write_all(b"data").unwrap();
            let ready = transfer.wait(true, true, NOW).unwrap();
            assert!(
                ready.readable && !ready.writable,
                "{nonblocking}: {ready:?}"
            );
            let mut buf = [0u8; 8];
            assert_eq!(transfer.try_read(&mut buf).unwrap(), Some(4));
            assert_eq!(&buf[..4], b"data");
        }
    }

    #[test]
    fn stdio_is_stdio() {
        let (daemon, _to_client) = stdio_session(b"");
        assert!(daemon.is_stdio());
    }

    #[test]
    fn plain_is_not_stdio() {
        let (_client, server) = connected_pair();
        let daemon = DaemonStream::plain(server);
        assert!(!daemon.is_stdio());
    }

    #[test]
    fn stdio_tcp_stream_is_none() {
        let (daemon, _to_client) = stdio_session(b"");
        assert!(daemon.tcp_stream().is_none());
    }

    #[test]
    fn stdio_set_timeouts_are_noop() {
        let (daemon, _to_client) = stdio_session(b"");
        let dur = Some(Duration::from_secs(5));
        daemon.set_read_timeout(dur).unwrap();
        daemon.set_write_timeout(dur).unwrap();
    }

    #[test]
    fn stdio_set_nodelay_is_noop() {
        let (daemon, _to_client) = stdio_session(b"");
        daemon.set_nodelay(true).unwrap();
    }

    #[test]
    fn stdio_shutdown_is_noop() {
        let (daemon, _to_client) = stdio_session(b"");
        daemon.shutdown(Shutdown::Both).unwrap();
    }

    #[test]
    fn stdio_debug_format() {
        let (daemon, _to_client) = stdio_session(b"");
        let debug = format!("{daemon:?}");
        assert!(debug.contains("Stdio"), "got: {debug}");
    }
}
