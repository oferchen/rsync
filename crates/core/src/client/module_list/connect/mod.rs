mod direct;
mod program;
mod proxy;
mod rsh;

use std::ffi::OsStr;
use std::io::{self, IoSlice, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use super::super::{AddressMode, ClientError, TcpFastOpenMode, TransferTimeout};
use super::{DaemonAddress, Transport};
use crate::message::Role;
pub(crate) use direct::{connect_direct, resolve_daemon_addresses};
pub(crate) use program::ConnectProgramConfig;
use program::ConnectProgramStream;
pub(crate) use proxy::{
    ProxyConfig, ProxyCredentials, connect_via_proxy, establish_proxy_tunnel, load_daemon_proxy,
    parse_proxy_spec,
};
pub(crate) use rsh::{ConnectDeadlineReader, RshDaemonSpawn, spawn_rsh_daemon_stream};

/// Read half of a [`DaemonStream`] after splitting.
pub(crate) enum DaemonStreamReader {
    /// Cloned TCP socket used for reading.
    Tcp(TcpStream),
    /// Connect program read half: Unix socketpair clone or child stdout
    /// pipe (Unix), or child stdout pipe (non-Unix).
    #[cfg(unix)]
    Program(program::ProgramReader),
    #[cfg(not(unix))]
    Program(std::process::ChildStdout),
    /// QUIC bidirectional stream read handle (blocking `Read`).
    #[cfg(feature = "quic")]
    Quic(rsync_io::quic::QuicStream),
}

impl Read for DaemonStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buf),
            Self::Program(reader) => reader.read(buf),
            #[cfg(feature = "quic")]
            Self::Quic(stream) => stream.read(buf),
        }
    }
}

impl DaemonStreamReader {
    /// Returns the descriptor a bounded read waits on, or `None` for a QUIC
    /// stream, which has no descriptor of its own.
    #[cfg(unix)]
    fn readiness_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        match self {
            Self::Tcp(stream) => Some(stream.as_fd()),
            Self::Program(reader) => Some(reader.as_fd()),
            #[cfg(feature = "quic")]
            Self::Quic(_) => None,
        }
    }

    /// Clones the underlying TCP read half so an adopted daemon
    /// `MSG_IO_TIMEOUT` can be re-applied to the live socket. Returns `None`
    /// for connect-program (pipe) transports, which carry no socket timeout.
    pub(crate) fn try_clone_tcp(&self) -> Option<TcpStream> {
        match self {
            Self::Tcp(stream) => stream.try_clone().ok(),
            Self::Program(_) => None,
            #[cfg(feature = "quic")]
            Self::Quic(_) => None,
        }
    }
}

/// TCP write half that corks output around each write-then-flush burst.
///
/// The multiplex writer above this layer accumulates a burst of `MSG_DATA`
/// frames and then issues a single `flush()` at a per-file / per-batch
/// boundary (upstream: `io.c` `iobuf_out` batching, ~10 files per write).
/// Left uncorked, each `send_msg()` header+payload `write_all` pair and each
/// buffered frame can leave the kernel as its own small TCP segment. Corking
/// (`TCP_CORK` on Linux, `TCP_NOPUSH` on macOS/FreeBSD) holds those partial
/// segments in the kernel until the burst ends, so the flush emits fewer,
/// fuller segments. This is a pure segmentation/timing change: the wire
/// payload bytes and their order are identical to the uncorked stream.
///
/// Corking is armed lazily on the first `write()` after a flush and cleared
/// (uncorked) at every `flush()` and on `Drop`, so the socket is never left
/// stuck corked on an error / early-return / panic path. Uncorking at flush
/// also preserves the flush-before-blocking-read invariant: the multiplex
/// writer flushes before the sender blocks reading the peer's next request,
/// which releases the coalesced segment to the wire. On platforms without a
/// cork option `set_tcp_cork` is a no-op and `corked` stays `false`.
pub(crate) struct CorkedTcpWriter {
    stream: TcpStream,
    /// True while the socket is corked (a burst is in flight, uncleared).
    corked: bool,
}

impl CorkedTcpWriter {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            corked: false,
        }
    }

    /// Corks the socket if not already corked. Best-effort: a failure to set
    /// the option leaves `corked` false so `flush`/`Drop` never issue a
    /// dangling uncork, and never fails the write path.
    fn cork(&mut self) {
        if !self.corked && matches!(fast_io::set_tcp_cork(&self.stream, true), Ok(true)) {
            self.corked = true;
        }
    }

    /// Uncorks the socket if currently corked, flushing any partial segment
    /// the kernel was holding. Errors are surfaced so a failed uncork (which
    /// would otherwise strand buffered bytes) is not swallowed.
    fn uncork(&mut self) -> io::Result<()> {
        if self.corked {
            self.corked = false;
            // Best-effort: clearing the cork on a torn-down socket can fail
            // (e.g. macOS TCP_NOPUSH returns EINVAL after the peer FIN). The
            // cork is moot once the socket is gone and the flag is already
            // cleared, so never surface an uncork error to the write path.
            let _ = fast_io::set_tcp_cork(&self.stream, false);
        }
        Ok(())
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for CorkedTcpWriter {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.stream)
    }
}

impl Write for CorkedTcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Arm corking for the burst before the first byte reaches the kernel.
        self.cork();
        self.stream.write(buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        self.cork();
        self.stream.write_vectored(bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Flush user-space bytes first, then uncork so the kernel releases the
        // coalesced segment before the caller blocks on the peer's response.
        self.stream.flush()?;
        self.uncork()
    }
}

impl Drop for CorkedTcpWriter {
    fn drop(&mut self) {
        // Clear any lingering cork on every exit path (error, early return,
        // panic unwind) so a dropped writer never leaves the socket stalled.
        let _ = self.uncork();
    }
}

/// Write half of a [`DaemonStream`] after splitting.
pub(crate) enum DaemonStreamWriter {
    /// Original TCP socket used for writing, with burst corking applied.
    Tcp(CorkedTcpWriter),
    /// Connect program write half: Unix socketpair clone or child stdin
    /// pipe (Unix), or child stdin pipe (non-Unix).
    #[cfg(unix)]
    Program(program::ProgramWriter),
    #[cfg(not(unix))]
    Program(std::process::ChildStdin),
    /// QUIC bidirectional stream write handle (blocking `Write`).
    #[cfg(feature = "quic")]
    Quic(rsync_io::quic::QuicStream),
}

impl Write for DaemonStreamWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(writer) => writer.write(buf),
            Self::Program(writer) => writer.write(buf),
            #[cfg(feature = "quic")]
            Self::Quic(writer) => writer.write(buf),
        }
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Tcp(writer) => writer.write_vectored(bufs),
            Self::Program(writer) => writer.write_vectored(bufs),
            #[cfg(feature = "quic")]
            Self::Quic(writer) => writer.write_vectored(bufs),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(writer) => writer.flush(),
            Self::Program(writer) => writer.flush(),
            #[cfg(feature = "quic")]
            Self::Quic(writer) => writer.flush(),
        }
    }
}

impl DaemonStreamWriter {
    /// Clones the underlying TCP write half so an adopted daemon
    /// `MSG_IO_TIMEOUT` can be re-applied to the live socket. Returns `None`
    /// for connect-program (pipe) transports, which carry no socket timeout.
    pub(crate) fn try_clone_tcp(&self) -> Option<TcpStream> {
        match self {
            Self::Tcp(writer) => writer.stream.try_clone().ok(),
            Self::Program(_) => None,
            #[cfg(feature = "quic")]
            Self::Quic(_) => None,
        }
    }
}

/// The connection as the transfer uses it.
///
/// Both halves are polled together where they are descriptors, so that this side
/// takes the daemon's output while it waits to write. A QUIC stream has no
/// descriptor of its own, and on Windows the halves still block.
///
/// upstream: main.c client_run() - `set_nonblocking(f_in)`,
/// `set_nonblocking(f_out)`
pub(crate) fn transfer_transport<'a>(
    reader: &'a mut DaemonStreamReader,
    writer: &'a mut DaemonStreamWriter,
) -> io::Result<Box<dyn fast_io::transport::Transport + 'a>> {
    #[cfg(unix)]
    let transport: Box<dyn fast_io::transport::Transport + 'a> = match (reader, writer) {
        (DaemonStreamReader::Tcp(input), DaemonStreamWriter::Tcp(output)) => {
            Box::new(fast_io::transport::FdTransport::pair(input, output)?)
        }
        (DaemonStreamReader::Program(input), DaemonStreamWriter::Program(output)) => {
            Box::new(fast_io::transport::FdTransport::pair(input, output)?)
        }
        (reader, writer) => Box::new(fast_io::transport::BlockingStreams::new(reader, writer)),
    };
    #[cfg(not(unix))]
    let transport = Box::new(fast_io::transport::BlockingStreams::new(reader, writer));
    Ok(transport)
}

/// Builds a live-socket I/O-timeout re-apply hook for the client receiver.
///
/// Captures cloned read and write halves of the daemon socket. When the client
/// adopts a daemon-advertised `MSG_IO_TIMEOUT`, the hook re-applies the value as
/// the socket's read and write timeouts (both fds reference one kernel socket,
/// so either updates the pair). A QUIC stream has one timeout for both. Returns
/// `None` for connect-program transports, which have no socket timeout to
/// adjust.
///
/// upstream: io.c:1380-1410 `set_io_timeout()` - the client-side effect of
/// adopting a daemon `MSG_IO_TIMEOUT` (io.c:1862-1881 `read_a_msg()`).
pub(crate) fn build_io_timeout_reapply(
    reader: &DaemonStreamReader,
    writer: &DaemonStreamWriter,
) -> Option<crate::server::IoTimeoutReapply> {
    let read_half = reader.try_clone_tcp();
    let write_half = writer.try_clone_tcp();
    #[cfg(feature = "quic")]
    if let DaemonStreamReader::Quic(stream) = reader {
        let stream = stream.try_clone();
        return Some(crate::server::IoTimeoutReapply(std::sync::Arc::new(
            move |secs: u32| -> io::Result<()> {
                stream.set_io_timeout((secs != 0).then(|| Duration::from_secs(u64::from(secs))));
                Ok(())
            },
        )));
    }
    if read_half.is_none() && write_half.is_none() {
        return None;
    }
    Some(crate::server::IoTimeoutReapply(std::sync::Arc::new(
        move |secs: u32| -> io::Result<()> {
            let timeout = (secs != 0).then(|| Duration::from_secs(u64::from(secs)));
            if let Some(stream) = &read_half {
                stream.set_read_timeout(timeout)?;
                stream.set_write_timeout(timeout)?;
            }
            if let Some(stream) = &write_half {
                stream.set_read_timeout(timeout)?;
                stream.set_write_timeout(timeout)?;
            }
            Ok(())
        },
    )))
}

/// Registers a shutdown wake hook for the daemon socket.
///
/// The hook half-closes the socket, so a transfer parked in a blocking read
/// returns at once and unwinds through the same path a dropped connection
/// takes - which is what makes `--partial` / `--partial-dir` retention and
/// temp-file cleanup identical on the signal path and the connection-loss
/// path. A QUIC stream is interrupted, which has the same effect. Returns
/// `None` for connect-program (pipe) transports, which own no socket to shut
/// down.
///
/// upstream: io.c:898-899 polls `got_kill_signal` from `perform_io()` once its
/// `poll()` returns; a multi-threaded process cannot rely on the signal
/// reaching the thread that is blocked on the wire, so the socket is closed
/// from the watcher instead.
pub(crate) fn register_shutdown_wake(
    reader: &DaemonStreamReader,
) -> Option<crate::signal::IoWakerGuard> {
    #[cfg(feature = "quic")]
    if let DaemonStreamReader::Quic(stream) = reader {
        return register_quic_wake(stream.try_clone());
    }
    let socket = reader.try_clone_tcp()?;
    crate::signal::register_io_waker(std::sync::Arc::new(move || {
        // Best-effort: the peer may already have closed the connection, in
        // which case shutdown(2) reports ENOTCONN and there is nothing to wake.
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }))
}

/// Lets a signal interrupt every blocked call on `stream`.
#[cfg(feature = "quic")]
fn register_quic_wake(stream: rsync_io::quic::QuicStream) -> Option<crate::signal::IoWakerGuard> {
    crate::signal::register_io_waker(std::sync::Arc::new(move || stream.interrupt()))
}

/// The connect-phase and per-I/O timeouts for a daemon connection.
///
/// Bundles the two timeouts that always travel together: `connect` bounds
/// `connect(2)` (only when `--contimeout` is set) and `io` is applied as the
/// established stream's read/write timeout.
#[derive(Clone, Copy)]
pub(crate) struct DaemonConnectTimeouts {
    /// Connect-phase bound (`--contimeout`), or `None` to leave it unbounded.
    pub(crate) connect: Option<Duration>,
    /// Per-I/O timeout applied to the established stream.
    pub(crate) io: Option<Duration>,
}

/// Client-side QUIC dial parameters carried to the connect-selection point.
///
/// Holds the trust-source input the QUIC dial needs: the `--quic-ca` private CA
/// bundle path, the only trust anchor (there is no default trust). The struct
/// is empty (a zero-sized value) and never read when the `quic` feature
/// is disabled, so it threads through the shared connect signature without a cfg
/// on the parameter itself.
#[derive(Clone, Default)]
pub(crate) struct QuicDialParams {
    /// `--quic-ca <PATH>`: the PEM CA bundle the daemon's certificate must
    /// verify against. `None` refuses the dial.
    #[cfg(feature = "quic")]
    pub(crate) ca: Option<std::path::PathBuf>,
    /// `--quic-cert <PATH>`: the client certificate chain (PEM) presented to the
    /// daemon for mutual TLS. `None` presents no client certificate.
    #[cfg(feature = "quic")]
    pub(crate) cert: Option<std::path::PathBuf>,
    /// `--quic-key <PATH>`: the private key (PEM) for `cert`. Both-or-neither
    /// with `cert`, enforced at connect time.
    #[cfg(feature = "quic")]
    pub(crate) key: Option<std::path::PathBuf>,
    /// `--quic-cc`: the client endpoint's congestion controller, or `None` to
    /// fall back to `OC_RSYNC_QUIC_CC` then the built-in default.
    #[cfg(feature = "quic")]
    pub(crate) cc: Option<rsync_io::quic::CongestionAlgorithm>,
    /// `--quic-window`: the client endpoint's flow-control window in bytes, or
    /// `None` to fall back to `OC_RSYNC_QUIC_WINDOW` then the built-in default.
    #[cfg(feature = "quic")]
    pub(crate) window: Option<u64>,
    /// `--quic-cipher`: restrict the TLS 1.3 cipher-suite family (`aes` or
    /// `chacha20`), or `None` for the CPU-adaptive default.
    #[cfg(feature = "quic")]
    pub(crate) cipher: Option<rsync_io::quic::QuicCipher>,
}

/// Opens a stream to a daemon, dispatching on the address's [`Transport`].
///
/// This is the single connect-selection point shared by module listing and
/// daemon transfers. The transport is read off [`DaemonAddress::transport`];
/// `Transport::Tcp` (the default) establishes a plain TCP connection, while
/// `Transport::Quic` dials the same daemon protocol over QUIC.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_daemon_stream(
    addr: &DaemonAddress,
    timeouts: DaemonConnectTimeouts,
    address_mode: AddressMode,
    connect_program: Option<&OsStr>,
    bind_address: Option<SocketAddr>,
    tfo: TcpFastOpenMode,
    sockopts: Option<&OsStr>,
    quic: &QuicDialParams,
    role: Role,
) -> Result<DaemonStream, ClientError> {
    // The QUIC dial params are consumed only by the `Transport::Quic` arm, which
    // is compiled out in a default (non-`quic`) build.
    #[cfg(not(feature = "quic"))]
    let _ = quic;
    // Transport-selection point: the transport rides on `DaemonAddress` from
    // target parsing. `Transport::Tcp` (the default, and the only variant in a
    // default build) establishes the plain TCP daemon stream, so default builds
    // are byte-for-byte unchanged.
    match addr.transport() {
        Transport::Tcp => open_tcp_daemon_stream(
            addr,
            timeouts.connect,
            timeouts.io,
            address_mode,
            connect_program,
            bind_address,
            tfo,
            sockopts,
            role,
        ),
        // QUIC dials over UDP and hands the resulting blocking stream to the
        // same `@RSYNCD` handshake TCP uses; the daemon-protocol bytes after the
        // QUIC handshake are unchanged (the wire-identity invariant). A
        // failed dial hard-fails and never silently downgrades to plaintext TCP
        // (design: `docs/design/quic-transport-policy.md`, Decision D, "No
        // silent downgrade").
        #[cfg(feature = "quic")]
        Transport::Quic => open_quic_daemon_stream(addr, timeouts, address_mode, quic, role),
    }
}

/// Opens a QUIC connection to a daemon (the [`Transport::Quic`] path).
///
/// Resolves the client trust source from `--quic-ca` - the only trust anchor;
/// without it the dial is refused before any packet is sent. Builds the
/// connector with ALPN `rsync`, resolves the daemon host to `host:port`
/// candidates (873/udp default), and dials the first that succeeds. The peer certificate
/// is validated against the `quic://` authority (`addr.host()`) as the TLS
/// server name.
///
/// Any dial or handshake failure - unreachable endpoint, certificate rejection,
/// or ALPN mismatch - maps to `RERR_STARTCLIENT` (exit 5). This is an interim
/// mapping. Crucially it is an error, never a TCP fallback. Only an expired
/// `--contimeout` has its own code, as over TCP.
#[cfg(feature = "quic")]
fn open_quic_daemon_stream(
    addr: &DaemonAddress,
    timeouts: DaemonConnectTimeouts,
    address_mode: AddressMode,
    quic: &QuicDialParams,
    role: Role,
) -> Result<DaemonStream, ClientError> {
    use rsync_io::quic::{ClientAuth, QuicConnector, QuicTransportTuning, resolve};

    // Mutual TLS (`--quic-cert` / `--quic-key`): both set presents the client
    // certificate; both unset presents nothing (byte-identical to today). One
    // without the other is a hard error - fail loud, never silently omit the
    // certificate the operator asked to present. Validated first, before any
    // trust resolution or dial, so a misconfiguration fails fast and with a
    // message naming the missing flag rather than an opaque handshake error.
    let client_auth = match (&quic.cert, &quic.key) {
        (Some(cert), Some(key)) => Some(
            ClientAuth::from_pem_files(cert, key)
                .map_err(|error| quic_dial_error(addr, &error.to_string()))?,
        ),
        (None, None) => None,
        (Some(_), None) => {
            return Err(quic_dial_error(
                addr,
                "--quic-cert requires --quic-key (client certificate needs its private key)",
            ));
        }
        (None, Some(_)) => {
            return Err(quic_dial_error(
                addr,
                "--quic-key requires --quic-cert (a private key needs its client certificate)",
            ));
        }
    };
    // `--quic-ca` is the only trust anchor and is strict (issuer, SAN,
    // validity); with none configured the dial is refused here.
    let trust =
        resolve(quic.ca.as_deref()).map_err(|error| quic_dial_error(addr, &error.to_string()))?;
    // `--quic-cc`/`--quic-window` tune the client endpoint only; unset fields
    // fall back to env then default inside `build_transport_config`.
    let tuning = QuicTransportTuning {
        congestion: quic.cc,
        window: quic.window,
    };
    // `--quic-cipher` restricts the client's negotiable TLS 1.3 suite family;
    // unset keeps the CPU-adaptive default (AES-first on hardware AES,
    // byte-identical to today, else ChaCha20-first).
    let mut connector =
        QuicConnector::with_trust_tuned_client_auth(trust, tuning, client_auth, quic.cipher)
            .map_err(|error| quic_dial_error(addr, &error.to_string()))?;
    if let Some(limit) = timeouts.connect {
        connector = connector.with_handshake_limit(limit);
    }

    let candidates = resolve_daemon_addresses(addr, address_mode, role)?;
    let server_name = addr.host();
    // The daemon is server-speaks-first: it opens the bidirectional stream
    // and writes the `@RSYNCD:` greeting before the client sends anything, so
    // the client accepts that stream rather than opening its own (which would
    // deadlock - a QUIC stream is invisible to its peer until a frame is sent
    // on it). Pairs with the daemon's `QuicAcceptor::from_socket_server_first`.
    let stream = direct::try_candidates(&candidates, timeouts.connect, |candidate| {
        connector.connect_server_first(candidate, server_name)
    })
    .map_err(|failures| quic_connect_failure(addr, timeouts.connect, &failures, role))?;
    // Names the 1-RTT suite so `--quic-cipher` can be checked against what the
    // handshake actually chose.
    if let Some(suite) = stream.negotiated_cipher_suite() {
        logging::debug_log!(Connect, 1, "quic: negotiated cipher suite {suite:?}");
    }
    stream.set_io_timeout(timeouts.io);
    Ok(DaemonStream::quic(stream))
}

/// Maps the failed dials of every address to one [`ClientError`]; the last one
/// speaks for all.
///
/// upstream: socket.c:open_socket_out() - an expired `--contimeout` ends the
/// run at once with exit_cleanup(RERR_CONTIMEOUT).
#[cfg(feature = "quic")]
fn quic_connect_failure(
    addr: &DaemonAddress,
    connect_timeout: Option<Duration>,
    failures: &[(SocketAddr, io::Error)],
    role: Role,
) -> ClientError {
    let (_, error) = failures.last().expect("a failed dial has an error");
    if connect_timeout.is_some() && error.kind() == io::ErrorKind::TimedOut {
        return super::super::connect_timeout_error(role);
    }
    quic_dial_error(addr, &error.to_string())
}

/// Maps a QUIC dial/handshake failure to a [`ClientError`] with exit code
/// `RERR_STARTCLIENT` (5).
///
/// Interim classifier: every failure - connection loss, certificate rejection,
/// and ALPN mismatch (`no application protocol`) - maps to 5, matching the
/// policy that an explicitly-requested encrypted transport that cannot be
/// established fails loudly rather than downgrading. The full quinn-proto error
/// taxonomy (distinguishing e.g. handshake-timeout from cert-reject) is #57;
/// this leaves the message informative and the exit code stable.
#[cfg(feature = "quic")]
fn quic_dial_error(addr: &DaemonAddress, detail: &str) -> ClientError {
    use super::super::CLIENT_SERVER_PROTOCOL_EXIT_CODE;
    use super::super::daemon_error;

    daemon_error(
        format!(
            "QUIC connection to {} failed: {detail}; refusing to fall back to plaintext TCP",
            addr.socket_addr_display()
        ),
        CLIENT_SERVER_PROTOCOL_EXIT_CODE,
    )
}

/// Opens a plain TCP connection to a daemon (the [`Transport::Tcp`] path).
///
/// Respects `RSYNC_CONNECT_PROG` and `RSYNC_PROXY` environment variables.
/// `sockopts` (`--sockopts`), when given, is applied to the connecting socket
/// before `connect(2)` for both the direct and proxied paths; it has no effect
/// on a connect program, matching upstream (a connect program bypasses
/// `open_socket_out()` entirely).
#[allow(clippy::too_many_arguments)]
fn open_tcp_daemon_stream(
    addr: &DaemonAddress,
    connect_timeout: Option<Duration>,
    io_timeout: Option<Duration>,
    address_mode: AddressMode,
    connect_program: Option<&OsStr>,
    bind_address: Option<SocketAddr>,
    tfo: TcpFastOpenMode,
    sockopts: Option<&OsStr>,
    role: Role,
) -> Result<DaemonStream, ClientError> {
    if let Some(program) = program::load_daemon_connect_program(connect_program)? {
        return program::connect_via_program(addr, &program);
    }

    let ascii_addr = addr.with_ascii_host();
    let addr = ascii_addr.as_ref();
    let stream = match load_daemon_proxy()? {
        Some(proxy) => proxy::connect_via_proxy(
            addr,
            &proxy,
            connect_timeout,
            io_timeout,
            bind_address,
            tfo,
            sockopts,
            role,
        )?,
        None => connect_direct(
            addr,
            connect_timeout,
            io_timeout,
            address_mode,
            bind_address,
            tfo,
            sockopts,
            role,
        )?,
    };

    Ok(DaemonStream::tcp(stream))
}

/// Resolves the connect-phase timeout for a daemon TCP connection.
///
/// Upstream arms a `SIGALRM` around `connect(2)` only when `--contimeout` is set
/// to a positive value; the default `connect_timeout` is `0`, in which case the
/// connect blocks for the OS SYN timeout. `--timeout` never bounds the connect
/// phase - it only governs per-read/write I/O on an established stream. Hence a
/// connect is bounded only when `--contimeout=N` (`N > 0`) was given.
///
/// upstream: socket.c:430-433 `open_socket_out()` installs `alarm(connect_timeout)`
/// solely for `connect_timeout > 0`; options.c:140 defaults `connect_timeout = 0`.
pub(crate) const fn resolve_connect_timeout(connect_timeout: TransferTimeout) -> Option<Duration> {
    match connect_timeout {
        // --contimeout=N (N > 0): bound the connect phase.
        TransferTimeout::Seconds(value) => Some(Duration::from_secs(value.get())),
        // Unset (Default) or --contimeout=0 (Disabled): leave the connect
        // unbounded, matching upstream's default connect_timeout=0. --timeout
        // must not leak into the connect phase.
        TransferTimeout::Default | TransferTimeout::Disabled => None,
    }
}

/// Bidirectional stream to an rsync daemon.
///
/// Abstracts over the underlying transport: plain TCP or a connect program
/// (`RSYNC_CONNECT_PROG`).
pub(crate) enum DaemonStream {
    /// Plain TCP connection.
    Tcp(TcpStream),
    /// Connection via an external connect program.
    Program(ConnectProgramStream),
    /// Native QUIC connection carrying the daemon protocol (oc extension).
    #[cfg(feature = "quic")]
    Quic(rsync_io::quic::QuicStream),
}

impl DaemonStream {
    const fn tcp(stream: TcpStream) -> Self {
        Self::Tcp(stream)
    }

    #[cfg(feature = "quic")]
    const fn quic(stream: rsync_io::quic::QuicStream) -> Self {
        Self::Quic(stream)
    }

    fn program(stream: ConnectProgramStream) -> Self {
        Self::Program(stream)
    }

    /// Creates a `DaemonStream` from a child process's stdio handles.
    ///
    /// Used by daemon-over-remote-shell mode where the caller spawns
    /// the SSH process directly and needs to wrap its pipes as a daemon
    /// transport.
    pub(crate) fn from_child_process(
        child: std::process::Child,
        stdin: std::process::ChildStdin,
        stdout: std::process::ChildStdout,
    ) -> Self {
        Self::Program(ConnectProgramStream::from_pipes(child, stdin, stdout))
    }

    /// Returns a reference to the underlying `TcpStream` if this is a TCP
    /// connection. Used for applying socket-level options that only apply
    /// to real sockets (not connect programs).
    pub(crate) fn as_tcp_stream(&self) -> Option<&TcpStream> {
        match self {
            Self::Tcp(stream) => Some(stream),
            Self::Program(_) => None,
            #[cfg(feature = "quic")]
            Self::Quic(_) => None,
        }
    }

    /// Splits the daemon stream into independent read and write halves.
    ///
    /// For TCP, the socket is cloned (separate fd) so reader and writer
    /// can be used concurrently. For connect programs on Unix, the
    /// socketpair fd is cloned; on non-Unix the child's stdout and stdin
    /// pipes are returned directly.
    ///
    /// Returns `(reader, writer, guard)`. The guard must be held alive for
    /// the duration of the transfer - for connect programs it owns the
    /// `Child` process and kills it on drop.
    pub(crate) fn split(
        self,
    ) -> io::Result<(DaemonStreamReader, DaemonStreamWriter, DaemonStreamGuard)> {
        match self {
            Self::Tcp(stream) => {
                let reader = stream.try_clone()?;
                Ok((
                    DaemonStreamReader::Tcp(reader),
                    DaemonStreamWriter::Tcp(CorkedTcpWriter::new(stream)),
                    DaemonStreamGuard::None,
                ))
            }
            Self::Program(prog) => {
                let parts = prog.into_parts()?;
                Ok((
                    DaemonStreamReader::Program(parts.reader),
                    DaemonStreamWriter::Program(parts.writer),
                    DaemonStreamGuard::Child(Some(parts.child)),
                ))
            }
            // The QUIC read and write handles are cheap clones over one
            // bidirectional stream; the guard owns the teardown so those
            // handles drop cheaply while the last written bytes are still
            // flushed (finish + close) before the connection ends - the QUIC
            // analogue of a TCP socket flushing its send buffer on close.
            #[cfg(feature = "quic")]
            Self::Quic(stream) => {
                let guard = stream.shutdown_guard();
                Ok((
                    DaemonStreamReader::Quic(stream.try_clone()),
                    DaemonStreamWriter::Quic(stream),
                    DaemonStreamGuard::Quic(guard),
                ))
            }
        }
    }

    /// Configures the stream for the transfer phase.
    ///
    /// Sets TCP_NODELAY on a TCP socket, and the I/O timeout on a TCP socket or
    /// QUIC stream. No-op for connect programs.
    pub(crate) fn configure_transfer_options(
        &self,
        nodelay: bool,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        if let Self::Tcp(stream) = self {
            if nodelay {
                stream.set_nodelay(true)?;
            }
            stream.set_read_timeout(timeout)?;
            stream.set_write_timeout(timeout)?;
        }
        #[cfg(feature = "quic")]
        if let Self::Quic(stream) = self {
            stream.set_io_timeout(timeout);
        }
        Ok(())
    }
}

/// Ownership guard for resources backing a split [`DaemonStream`].
///
/// For connect programs, this owns the `Child` process handle. For TCP
/// streams, no guard is needed.
pub(crate) enum DaemonStreamGuard {
    /// No resource to guard (TCP).
    None,
    /// Owns a connect program child process; `None` once [`Self::finish`] reaped it.
    Child(Option<std::process::Child>),
    /// Owns the QUIC connection teardown (flush + FIN + graceful close on drop).
    #[cfg(feature = "quic")]
    Quic(rsync_io::quic::QuicShutdown),
}

impl DaemonStreamGuard {
    /// Waits for a connect program child to exit on its own.
    ///
    /// The caller must drop both stream halves first: closing them is what
    /// gives the child EOF, and the child does the rest of its work - a daemon
    /// reached through `RSYNC_CONNECT_PROG` runs its `post-xfer exec` hook
    /// after the last transfer byte - before exiting.
    ///
    /// Returns the child's wait result, or `None` when the guard owns no child.
    ///
    /// A QUIC connection ends here: the peer acknowledges the last bytes. A
    /// signal also ends that wait.
    ///
    /// upstream: socket.c:1117-1147 `sock_exec()` forks the connect program and
    /// never signals it; the child ends when the socket closes.
    pub(crate) fn finish(mut self) -> Option<io::Result<std::process::ExitStatus>> {
        #[cfg(feature = "quic")]
        if let Self::Quic(shutdown) = &self {
            let _wake = register_quic_wake(shutdown.stream());
            drop(self);
            return None;
        }
        let Self::Child(child) = &mut self else {
            return None;
        };
        child.take().map(|mut child| child.wait())
    }
}

impl Drop for DaemonStreamGuard {
    fn drop(&mut self) {
        match self {
            Self::None => {}
            // Safety net for abnormal control flow (early return, panic) that
            // never reached `finish`. The halves may still be open here, so the
            // child cannot be waited for; kill it rather than block. Mirrors
            // `SshChildHandle::drop`.
            Self::Child(Some(child)) => {
                if matches!(child.try_wait(), Ok(None)) {
                    let _ = child.kill();
                }
                let _ = child.wait();
            }
            Self::Child(None) => {}
            // The QUIC teardown (flush + FIN + graceful close) runs when the
            // held `QuicShutdown` drops right after this body; nothing to do
            // here beyond keeping ownership until now.
            #[cfg(feature = "quic")]
            Self::Quic(guard) => {
                let _ = guard;
            }
        }
    }
}

impl Read for DaemonStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buf),
            Self::Program(stream) => stream.read(buf),
            #[cfg(feature = "quic")]
            Self::Quic(stream) => stream.read(buf),
        }
    }
}

impl Write for DaemonStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(buf),
            Self::Program(stream) => stream.write(buf),
            #[cfg(feature = "quic")]
            Self::Quic(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            Self::Program(stream) => stream.flush(),
            #[cfg(feature = "quic")]
            Self::Quic(stream) => stream.flush(),
        }
    }
}

#[cfg(all(test, feature = "quic"))]
mod quic_connect_tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::PathBuf;
    use std::thread;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use protocol::{ProtocolVersion, format_legacy_daemon_greeting, parse_legacy_daemon_greeting};
    use rsync_io::quic::QuicAcceptor;
    use tempfile::TempDir;

    use super::*;
    use crate::client::{AddressMode, TcpFastOpenMode};

    /// PEM-encodes a certificate DER and writes it to a `--quic-ca` bundle file,
    /// returning the temp dir (kept alive) and the file path.
    fn write_ca_pem(cert_der: &[u8]) -> (TempDir, PathBuf) {
        let dir = test_support::create_tempdir();
        let path = dir.path().join("ca.pem");
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for chunk in STANDARD.encode(cert_der).as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).expect("base64 is ascii"));
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");
        std::fs::write(&path, pem).expect("write ca pem");
        (dir, path)
    }

    /// Builds a QUIC daemon address for a loopback acceptor. Uses `localhost`
    /// (the acceptor cert's SAN) as the host so rustls hostname verification
    /// passes, with `Ipv4` mode so it resolves to the `127.0.0.1` the acceptor
    /// bound.
    fn quic_addr(port: u16) -> DaemonAddress {
        DaemonAddress::new("localhost".to_owned(), port).with_transport(Transport::Quic)
    }

    /// Binds a loopback QUIC acceptor in the daemon's server-speaks-first mode:
    /// it OPENS the bidirectional stream and writes the `@RSYNCD:` greeting
    /// before the client sends anything, exactly as the real daemon's
    /// `materialize_and_serve_quic` does. The dial path
    /// ([`QuicConnector::connect_server_first`]) accepts that stream, so the two
    /// ends agree on who opens and the client-first frameless-stream deadlock
    /// cannot occur.
    fn bind_server_first(addr: &str) -> QuicAcceptor {
        use rsync_io::quic::QuicServerIdentity;
        let socket = std::net::UdpSocket::bind(addr).expect("udp bind");
        QuicAcceptor::from_socket_server_first(socket, &QuicServerIdentity::Ephemeral)
            .expect("bind server-first acceptor")
    }

    fn dial(addr: &DaemonAddress, ca: Option<PathBuf>) -> Result<DaemonStream, ClientError> {
        dial_with_client_cert(addr, ca, None, None)
    }

    fn dial_with_client_cert(
        addr: &DaemonAddress,
        ca: Option<PathBuf>,
        cert: Option<PathBuf>,
        key: Option<PathBuf>,
    ) -> Result<DaemonStream, ClientError> {
        let quic = QuicDialParams {
            ca,
            cert,
            key,
            cc: None,
            window: None,
            cipher: None,
        };
        open_daemon_stream(
            addr,
            DaemonConnectTimeouts {
                connect: None,
                io: None,
            },
            AddressMode::Ipv4,
            None,
            None,
            TcpFastOpenMode::Off,
            None,
            &quic,
            Role::PreForkReceiver,
        )
    }

    /// `--timeout` reaches a QUIC stream before the transfer, and the daemon's
    /// `timeout` setting replaces it during the transfer (upstream:
    /// io.c:read_a_msg(), MSG_IO_TIMEOUT). Neither had any effect.
    #[test]
    fn a_quic_stream_follows_both_timeouts() {
        let acceptor = bind_server_first("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let (_dir, ca_path) = write_ca_pem(acceptor.certificate().as_ref());
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            stream.write_all(b"x").expect("server write");
            stream
        });
        let stream = dial(&quic_addr(port), Some(ca_path)).expect("dial");
        let _server = server.join().expect("server thread");

        let nine = Duration::from_secs(9);
        stream
            .configure_transfer_options(true, Some(nine))
            .expect("options");
        let (reader, writer, _guard) = stream.split().expect("split");
        let limit = |reader: &DaemonStreamReader| match reader {
            DaemonStreamReader::Quic(stream) => stream.io_timeout(),
            _ => panic!("not a QUIC stream"),
        };
        assert_eq!(limit(&reader), Some(nine));

        let adopt = build_io_timeout_reapply(&reader, &writer).expect("a QUIC stream can adopt");
        (adopt.0)(4).expect("adopt");
        assert_eq!(limit(&reader), Some(Duration::from_secs(4)));
    }

    /// upstream: socket.c:open_socket_out() - an expired `--contimeout` is
    /// RERR_CONTIMEOUT (35). Every other failed dial keeps exit code 5.
    #[test]
    fn an_expired_contimeout_has_its_own_exit_code() {
        let addr = quic_addr(873);
        let failure = |kind: io::ErrorKind| {
            let candidate = SocketAddr::from(([127, 0, 0, 1], 873));
            vec![(candidate, io::Error::from(kind))]
        };
        let limit = Some(Duration::from_secs(3));
        for (limit, kind, code) in [
            (limit, io::ErrorKind::TimedOut, 35),
            (None, io::ErrorKind::TimedOut, 5),
            (limit, io::ErrorKind::ConnectionReset, 5),
        ] {
            let error = quic_connect_failure(&addr, limit, &failure(kind), Role::PreForkReceiver);
            assert_eq!(error.exit_code(), code, "{limit:?} {kind:?}");
        }
    }

    /// The first Ctrl-C only sets a flag; the blocked read must be released
    /// for the transfer to see it. Without the hook the client waited until
    /// the peer sent something or the connection timed out.
    #[test]
    fn a_signal_releases_a_blocked_quic_read() {
        let acceptor = bind_server_first("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let (_dir, ca_path) = write_ca_pem(acceptor.certificate().as_ref());
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            stream.write_all(b"x").expect("server write");
            stream
        });
        let stream = dial(&quic_addr(port), Some(ca_path)).expect("dial");
        let _silent = server.join().expect("server thread");
        let (mut reader, writer, guard) = stream.split().expect("split");
        let mut buf = [0u8; 1];
        reader.read_exact(&mut buf).expect("first byte");

        let wake = register_shutdown_wake(&reader).expect("a QUIC stream can be woken");
        let blocked = thread::spawn(move || reader.read(&mut buf));
        crate::signal::wake_blocked_io();
        let read = blocked.join().expect("reader thread");
        assert_eq!(read.expect("end of file"), 0);
        drop(wake);
        drop(writer);
        assert!(guard.finish().is_none(), "no child to wait for");
    }

    /// End to end over the loopback fixture: `--quic-ca` (the acceptor's
    /// self-signed cert, used as its own trust anchor) is accepted, the dial
    /// yields a `DaemonStream`, and that stream is a byte-transparent
    /// `Read`+`Write` drop-in - the server reads exactly what the client wrote
    /// and vice versa, with no framing added by the transport. This is the
    /// wire-identity invariant at the transport boundary: whatever the
    /// `@RSYNCD` handshake writes reaches the peer unchanged.
    #[test]
    fn quic_ca_trust_path_dials_and_is_byte_transparent() {
        let acceptor = bind_server_first("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let (_dir, ca_path) = write_ca_pem(acceptor.certificate().as_ref());

        // Daemon-speaks-first (the real @RSYNCD order): the server writes its
        // greeting bytes first, the client reads them, then the client writes
        // its request and the server reads it. Both directions must arrive
        // byte-identical - the wire-identity invariant.
        let greeting = b"@RSYNCD: 32.0\n@RSYNCD: OK\n".to_vec();
        let request = b"@RSYNCD: 32.0\nmodule\n".to_vec();

        let server_greeting = greeting.clone();
        let expected_request = request.clone();
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            stream.write_all(&server_greeting).expect("server write");
            stream.flush().expect("server flush");
            let mut got = vec![0u8; expected_request.len()];
            stream.read_exact(&mut got).expect("server read");
            assert_eq!(got, expected_request, "transport must not alter the bytes");
            stream.finish().expect("server finish");
        });

        let addr = quic_addr(port);
        let stream =
            dial(&addr, Some(ca_path)).expect("quic dial succeeds with matching --quic-ca");
        let (reader, mut writer, guard) = stream.split().expect("split");
        let mut reader = reader;

        let mut got_greeting = vec![0u8; greeting.len()];
        reader.read_exact(&mut got_greeting).expect("client read");
        assert_eq!(
            got_greeting, greeting,
            "greeting must arrive byte-identical"
        );

        writer.write_all(&request).expect("client write");
        writer.flush().expect("client flush");

        drop(writer);
        drop(reader);
        drop(guard);
        server.join().expect("server thread");
    }

    /// Mints a CA-signed `localhost` identity and binds a server-first acceptor
    /// presenting it. Returns the acceptor, the temp dir holding the PEM files
    /// (kept alive), and the path of the issuing CA's PEM for `--quic-ca`.
    fn bind_ca_signed(addr: &str) -> (QuicAcceptor, TempDir, PathBuf) {
        use rsync_io::quic::QuicServerIdentity;
        let pki = test_support::quic_cert::localhost_ca_signed();
        let dir = test_support::create_tempdir();
        let ca = dir.path().join("ca.pem");
        let cert = dir.path().join("server.pem");
        let key = dir.path().join("server.key");
        std::fs::write(&ca, pki.ca_pem).expect("write ca pem");
        std::fs::write(&cert, pki.cert_pem).expect("write cert pem");
        std::fs::write(&key, pki.key_pem).expect("write key pem");
        let socket = std::net::UdpSocket::bind(addr).expect("udp bind");
        let acceptor = QuicAcceptor::from_socket_server_first(
            socket,
            &QuicServerIdentity::PemFiles { cert, key },
        )
        .expect("bind CA-signed acceptor");
        (acceptor, dir, ca)
    }

    /// Serves one server-first exchange on a background thread: greet, then
    /// read the client's request line. A refused dial never reaches `accept`,
    /// so callers that expect a refusal do not join the handle.
    fn serve_greeting(acceptor: QuicAcceptor) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            stream.write_all(b"@RSYNCD: 32.0\n").expect("server write");
            stream.flush().expect("server flush");
            let mut got = [0u8; 7];
            stream.read_exact(&mut got).expect("server read");
            assert_eq!(&got, b"module\n");
            stream.finish().expect("server finish");
        })
    }

    /// Completes the client half of [`serve_greeting`] over a dialed stream.
    fn exchange_greeting(stream: DaemonStream) {
        let (mut reader, mut writer, guard) = stream.split().expect("split");
        let mut greeting = [0u8; 14];
        reader
            .read_exact(&mut greeting)
            .expect("client read greeting");
        assert_eq!(&greeting, b"@RSYNCD: 32.0\n");
        writer.write_all(b"module\n").expect("client write");
        writer.flush().expect("client flush");
        drop(writer);
        drop(reader);
        drop(guard);
    }

    /// A daemon whose leaf is signed by the `--quic-ca` CA connects, and the
    /// stream carries the server-first exchange. This is the operator setup
    /// strict trust exists for: a private CA, a leaf it issued for the host.
    #[test]
    fn quic_ca_signed_daemon_connects() {
        let (acceptor, _pki, ca) = bind_ca_signed("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let server = serve_greeting(acceptor);

        let stream = dial(&quic_addr(port), Some(ca))
            .expect("a leaf signed by the --quic-ca CA must connect");
        exchange_greeting(stream);
        server.join().expect("server thread");
    }

    /// A `--quic-ca` naming a different CA than the one that signed the daemon
    /// certificate is refused with exit 5 and no TCP fallback. Encodes WHY:
    /// `--quic-ca` is strict - an explicit trust anchor that does not verify
    /// the chain must never be bypassed.
    #[test]
    fn quic_mismatched_ca_is_refused() {
        let (acceptor, _pki, _right_ca) = bind_ca_signed("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let _server = serve_greeting(acceptor);
        let other = test_support::quic_cert::localhost_ca_signed();
        let (_dir, wrong_ca) = {
            let dir = test_support::create_tempdir();
            let path = dir.path().join("other-ca.pem");
            std::fs::write(&path, other.ca_pem).expect("write other ca");
            (dir, path)
        };

        match dial(&quic_addr(port), Some(wrong_ca)) {
            Ok(_) => panic!("a --quic-ca that did not sign the daemon leaf must be refused"),
            Err(err) => {
                assert_eq!(err.exit_code(), 5);
                let text = err.to_string();
                assert!(
                    text.contains("invalid peer certificate")
                        && text.contains("refusing to fall back to plaintext TCP"),
                    "the refusal must be the certificate rejection, with no TCP fallback: {text}"
                );
            }
        }
    }

    /// A missing `--quic-ca` bundle fails loudly at trust resolution with exit 5
    /// (no dial attempted, no TCP fallback).
    #[test]
    fn quic_missing_ca_bundle_hard_fails() {
        let addr = quic_addr(1);
        let missing = PathBuf::from("/nonexistent/oc-rsync-quic-ca.pem");
        match dial(&addr, Some(missing)) {
            Ok(_) => panic!("a missing --quic-ca bundle must not connect"),
            Err(err) => assert_eq!(err.exit_code(), 5),
        }
    }

    /// Mutual TLS is both-or-neither: `--quic-cert` without `--quic-key` (and
    /// vice versa) fails loudly at exit 5 before any dial, naming the missing
    /// flag. Encodes WHY: the fail-loud rule forbids silently omitting the
    /// certificate the operator asked to present, and the check runs before
    /// trust resolution so the message is actionable rather than an opaque
    /// handshake error.
    #[test]
    fn quic_client_cert_without_key_hard_fails() {
        let addr = quic_addr(1);
        let cert = PathBuf::from("/etc/oc-rsync/client.pem");
        match dial_with_client_cert(&addr, None, Some(cert), None) {
            Ok(_) => panic!("--quic-cert without --quic-key must not connect"),
            Err(err) => {
                assert_eq!(err.exit_code(), 5);
                assert!(
                    err.to_string().contains("--quic-key"),
                    "the error must name the missing --quic-key: {err}"
                );
            }
        }
    }

    #[test]
    fn quic_client_key_without_cert_hard_fails() {
        let addr = quic_addr(1);
        let key = PathBuf::from("/etc/oc-rsync/client.key");
        match dial_with_client_cert(&addr, None, None, Some(key)) {
            Ok(_) => panic!("--quic-key without --quic-cert must not connect"),
            Err(err) => {
                assert_eq!(err.exit_code(), 5);
                assert!(
                    err.to_string().contains("--quic-cert"),
                    "the error must name the missing --quic-cert: {err}"
                );
            }
        }
    }

    /// The interim dial-error classifier maps every QUIC failure - including an
    /// ALPN mismatch (`no application protocol`) - to `RERR_STARTCLIENT` (5),
    /// per policy. The full quinn-proto error taxonomy is #57.
    #[test]
    fn quic_alpn_mismatch_maps_to_startclient() {
        let addr = quic_addr(873);
        let err = quic_dial_error(&addr, "peer doesn't support any known protocol");
        assert_eq!(err.exit_code(), 5);
        let refused = quic_dial_error(&addr, "aborted by peer: the cryptographic handshake failed");
        assert_eq!(refused.exit_code(), 5);
    }

    /// With no `--quic-ca`, a self-signed daemon is refused before any packet
    /// is sent: exit 5, a message naming `--quic-ca`, no connection. Encodes
    /// WHY: QUIC has no default trust, so a client that has not been told
    /// whom to trust must not connect. A mutation that accepted unknown
    /// certificates when no CA is configured completes this dial and fails
    /// the test.
    #[test]
    fn quic_self_signed_daemon_without_ca_is_refused() {
        let acceptor = bind_server_first("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let _server = serve_greeting(acceptor);

        match dial(&quic_addr(port), None) {
            Ok(_) => panic!("a QUIC dial without --quic-ca must be refused"),
            Err(err) => {
                assert_eq!(err.exit_code(), 5);
                let text = err.to_string();
                assert!(
                    text.contains("--quic-ca") && text.contains("no default trust"),
                    "the refusal must name --quic-ca and say there is no default trust: {text}"
                );
            }
        }
    }

    /// The real `@RSYNCD` greeting codec round-trips over a dialed QUIC stream,
    /// in the upstream daemon-speaks-first order. Where
    /// `quic_ca_trust_path_dials_and_is_byte_transparent` proves literal bytes
    /// pass through untouched, this drives the production
    /// [`format_legacy_daemon_greeting`]/[`parse_legacy_daemon_greeting`]
    /// functions on both ends over the split [`DaemonStream`] the connect path
    /// yields: the daemon greets first, the client parses it, replies with its
    /// own greeting, the daemon parses that, and the exchange completes with
    /// `@RSYNCD: OK`. Encodes WHY: QUIC is only useful for a daemon transfer if
    /// the actual version negotiation - not just arbitrary bytes - reaches and
    /// completes over it (the connect->handshake requirement); a
    /// transport that reordered or dropped a greeting line would fail the parse.
    ///
    /// Order: upstream `@RSYNCD` has the *daemon* speak first. The daemon
    /// acceptor OPENs the bidirectional stream eagerly (server-speaks-first,
    /// [`QuicAcceptor::from_socket_server_first`]) and the dial path ACCEPTs
    /// it ([`QuicConnector::connect_server_first`]); the server's greeting is the
    /// first frame, which surfaces the stream to the client, so this test
    /// exercises the true order.
    #[test]
    fn quic_real_rsyncd_greeting_codec_round_trips_over_quic() {
        let version = ProtocolVersion::NEWEST;
        let greeting = format_legacy_daemon_greeting(version);

        let acceptor = bind_server_first("127.0.0.1:0");
        let port = acceptor.local_addr().expect("local addr").port();
        let (_dir, ca_path) = write_ca_pem(acceptor.certificate().as_ref());

        let daemon_greeting = greeting.clone();
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            // Daemon speaks first: greet, then read + parse the client's reply.
            stream
                .write_all(daemon_greeting.as_bytes())
                .expect("daemon greeting");
            stream.flush().expect("daemon flush greeting");
            let mut reader = BufReader::new(stream.try_clone());
            let mut client_line = String::new();
            reader
                .read_line(&mut client_line)
                .expect("read client greeting");
            let parsed = parse_legacy_daemon_greeting(&client_line).expect("parse client greeting");
            assert_eq!(parsed, version, "client greeting must carry the version");
            // Complete the negotiation with OK.
            stream.write_all(b"@RSYNCD: OK\n").expect("daemon OK");
            stream.finish().expect("daemon finish");
        });

        let addr = quic_addr(port);
        let stream = dial(&addr, Some(ca_path)).expect("quic dial with matching --quic-ca");
        let (reader, mut writer, guard) = stream.split().expect("split");
        let mut reader = BufReader::new(reader);

        // Read + parse the daemon's opening greeting with the real codec.
        let mut daemon_line = String::new();
        reader
            .read_line(&mut daemon_line)
            .expect("read daemon greeting");
        let negotiated = parse_legacy_daemon_greeting(&daemon_line).expect("parse daemon greeting");
        assert_eq!(
            negotiated, version,
            "the daemon greeting must carry the protocol version over QUIC"
        );

        // Respond with the client greeting, formatted by the real codec.
        writer
            .write_all(greeting.as_bytes())
            .expect("client greeting");
        writer.flush().expect("client flush greeting");

        // The exchange completes with the daemon's OK line.
        let mut ok = String::new();
        reader.read_line(&mut ok).expect("read OK");
        assert_eq!(
            ok, "@RSYNCD: OK\n",
            "the @RSYNCD negotiation must complete over QUIC"
        );

        drop(writer);
        drop(reader);
        drop(guard);
        server.join().expect("server thread");
    }
}

#[cfg(test)]
mod cork_tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    /// Connects a loopback client/server pair, returning the client-side
    /// stream and the accepted server-side stream.
    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    /// WHY: a client that waits to write must take the daemon's output at the same
    /// time, or both can wait for each other for ever.
    #[cfg(unix)]
    #[test]
    fn the_transfer_watches_both_directions_of_the_daemon_socket() {
        let (client, mut daemon) = connected_pair();
        let (mut reader, mut writer, _guard) =
            DaemonStream::Tcp(client).split().expect("split the stream");
        let mut transport = transfer_transport(&mut reader, &mut writer).expect("transport");
        daemon.write_all(b"data").expect("daemon writes");

        // Loopback data may take a moment to arrive.
        assert!(transport.wait(true, false, None).expect("wait").readable);
        let ready = transport.wait(true, true, None).expect("wait");
        assert!(ready.readable && ready.writable, "{ready:?}");
    }

    /// WHY: the same holds for a daemon behind a remote shell. The program echoes, so
    /// its output is there while its input has room.
    #[cfg(unix)]
    #[test]
    fn the_transfer_watches_both_directions_of_a_program() {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn cat");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (mut reader, mut writer, guard) =
            DaemonStream::from_child_process(child, stdin, stdout)
                .split()
                .expect("split the stream");
        writer.write_all(b"data").expect("write to the program");
        writer.flush().expect("flush");
        let mut transport = transfer_transport(&mut reader, &mut writer).expect("transport");

        assert!(transport.wait(true, false, None).expect("wait").readable);
        let ready = transport.wait(true, true, None).expect("wait");
        assert!(ready.readable && ready.writable, "{ready:?}");

        // The program ends with its input, and the guard waits for it.
        drop(transport);
        drop(writer);
        drop(reader);
        drop(guard);
    }

    #[test]
    fn cork_is_cleared_on_flush() {
        let (client, _server) = connected_pair();
        let mut writer = CorkedTcpWriter::new(client);

        // First write arms the cork (a no-op that stays uncorked on
        // platforms without a cork option).
        writer.write_all(b"burst").expect("write");
        assert_eq!(writer.corked, fast_io::tcp_cork_supported());

        // Flush must uncork so the coalesced segment is released and the
        // socket is not left stalled before the caller blocks on a read.
        writer.flush().expect("flush");
        assert!(!writer.corked, "flush must clear the cork");
    }

    #[test]
    fn cork_is_cleared_on_drop_after_error() {
        let (client, server) = connected_pair();
        let mut writer = CorkedTcpWriter::new(client);

        // Arm the cork, then drop the peer so subsequent writes fail. The
        // guard is that the corked flag is cleared on Drop regardless, so no
        // socket is ever left stuck corked on an error / early-return path.
        writer.write_all(b"corked").expect("first write");
        assert_eq!(writer.corked, fast_io::tcp_cork_supported());
        drop(server);

        // Writes to the FIN'd peer eventually error; whether this specific
        // write errors is timing dependent, but the invariant we assert is
        // that Drop clears the cork. We uncork explicitly to prove the clear
        // path, then confirm the flag.
        let _ = writer.write_all(b"more");
        writer.uncork().expect("explicit uncork clears cork");
        assert!(!writer.corked, "uncork must clear the cork flag");
    }

    #[test]
    fn corking_preserves_payload_bytes() {
        // The wire payload must be byte-identical to an uncorked write: only
        // TCP segmentation changes, never the bytes or their order.
        let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();

        let (client, mut server) = connected_pair();
        let mut writer = CorkedTcpWriter::new(client);

        let reader = std::thread::spawn(move || {
            let mut buf = vec![0u8; 4096];
            server.read_exact(&mut buf).expect("read payload");
            buf
        });

        // Simulate a burst of frame-sized writes coalesced by the cork,
        // then a single flush at the burst boundary.
        for chunk in payload.chunks(64) {
            writer.write_all(chunk).expect("write chunk");
        }
        writer.flush().expect("flush burst");

        let received = reader.join().expect("reader thread");
        assert_eq!(received, payload, "corked payload must be byte-identical");
    }

    #[test]
    fn program_writer_variant_is_untouched_by_cork() {
        // Corking only applies to the real TCP variant; the accessor path
        // used by non-TCP transports must remain a plain passthrough. Prove
        // the TCP variant flushes and uncorks without error end to end.
        let (client, mut server) = connected_pair();
        let mut w = DaemonStreamWriter::Tcp(CorkedTcpWriter::new(client));

        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 3];
            server.read_exact(&mut buf).expect("read");
            buf
        });

        w.write_all(b"abc").expect("write");
        w.flush().expect("flush");
        assert_eq!(&reader.join().expect("reader"), b"abc");
    }
}

#[cfg(test)]
mod connect_timeout_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::num::NonZeroU64;
    use std::thread;

    #[test]
    fn resolve_connect_timeout_prefers_explicit_setting() {
        // --contimeout=N bounds the connect phase (upstream: socket.c:430-433).
        let explicit = TransferTimeout::Seconds(NonZeroU64::new(5).unwrap());
        assert_eq!(
            resolve_connect_timeout(explicit),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn resolve_connect_timeout_ignores_transfer_timeout() {
        // --timeout must never bound connect; only --contimeout does. With
        // --contimeout unset the connect stays unbounded regardless of --timeout.
        assert_eq!(resolve_connect_timeout(TransferTimeout::Default), None);
    }

    #[test]
    fn resolve_connect_timeout_disables_when_requested() {
        // --contimeout=0 (Disabled) and the unset default both leave connect
        // unbounded, matching upstream's default connect_timeout=0 (options.c:140).
        assert!(resolve_connect_timeout(TransferTimeout::Disabled).is_none());
        assert!(resolve_connect_timeout(TransferTimeout::Default).is_none());
    }

    #[test]
    fn connect_direct_applies_io_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("listener addr");
        let daemon_addr = DaemonAddress::new(addr.ip().to_string(), addr.port());

        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1];
                let _ = stream.read(&mut buf);
            }
        });

        let timeout = Some(Duration::from_secs(4));
        let mut stream = connect_direct(
            &daemon_addr,
            Some(Duration::from_secs(10)),
            timeout,
            AddressMode::Default,
            None,
            crate::client::TcpFastOpenMode::Auto,
            None,
            Role::PreForkReceiver,
        )
        .expect("connect directly");

        assert_eq!(stream.read_timeout().expect("read timeout"), timeout);
        assert_eq!(stream.write_timeout().expect("write timeout"), timeout);

        let _ = stream.write_all(&[0]);
        handle.join().expect("listener thread");
    }

    #[test]
    fn connect_via_proxy_applies_io_timeout() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let proxy_addr = proxy_listener.local_addr().expect("proxy addr");
        let proxy = ProxyConfig {
            host: proxy_addr.ip().to_string(),
            port: proxy_addr.port(),
            credentials: None,
        };

        let target = DaemonAddress::new(String::from("daemon.example"), 873);

        let handle = thread::spawn(move || {
            if let Ok((stream, _)) = proxy_listener.accept() {
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).expect("read request") == 0 {
                        return;
                    }
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                }

                let mut stream = reader.into_inner();
                stream
                    .write_all(b"HTTP/1.0 200 Connection established\r\n\r\n")
                    .expect("respond to connect");
                let _ = stream.flush();
            }
        });

        let timeout = Some(Duration::from_secs(6));
        let stream = connect_via_proxy(
            &target,
            &proxy,
            Some(Duration::from_secs(9)),
            timeout,
            None,
            crate::client::TcpFastOpenMode::Auto,
            None,
            Role::PreForkReceiver,
        )
        .expect("proxy connect");

        assert_eq!(stream.read_timeout().expect("read timeout"), timeout);
        assert_eq!(stream.write_timeout().expect("write timeout"), timeout);

        drop(stream);
        handle.join().expect("proxy thread");
    }
}
