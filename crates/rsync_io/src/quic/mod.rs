//! Feature-gated sans-IO QUIC transport: `quinn-proto` driven by a dedicated
//! I/O thread.
//!
//! Establishes a QUIC connection over a UDP socket with an in-process
//! self-signed certificate, opens one bidirectional stream, and exposes it as
//! a blocking [`std::io::Read`] / [`std::io::Write`] pair - the same shape
//! the SSH transports present to the negotiation layer. No async runtime: a
//! plain thread owns the UDP socket and the
//! `quinn_proto::Endpoint`/`Connection` state machines. Datagrams are fed via
//! `Endpoint::handle`, timers via `Connection::poll_timeout`/`handle_timeout`,
//! and outgoing packets via `Connection::poll_transmit`.
//!
//! This model won the concurrency-model decision over a confined
//! current-thread tokio runtime around `quinn`; see
//! `docs/design/quic-transport-concurrency-model.md` for the measurements and
//! rationale.
//!
//! # Concurrency primitive
//!
//! The blocking facade and the I/O thread exchange bytes through a
//! condvar-guarded buffer pair (one `Mutex<State>` + one `Condvar`), not an
//! mpsc channel: stream reads and writes need backpressure in both directions
//! plus shared flags (EOF, FIN acknowledgement, terminal errors), and a single
//! guarded struct expresses all of that directly where channels would still
//! need a mutex beside them.
//!
//! The I/O thread sleeps waiting for datagrams (bounded by the quinn timer),
//! so the facade wakes it through a dedicated wake channel - a Unix stream
//! pair polled beside the socket, or on Windows a one-byte loopback datagram
//! to the endpoint's own port that is discarded before the QUIC state
//! machine. A 100 ms sleep cap bounds the impact of a hypothetically lost
//! wake. Socket I/O goes through `quinn-udp` (see the `udp` module): GSO
//! trains, batched and GRO-coalesced receives, ECN, and the don't-fragment
//! bit that lets path-MTU discovery grow packets past 1200 bytes.
//!
//! # Teardown
//!
//! The driver thread makes progress regardless of what the facade is doing,
//! so the final transport ACK goes out promptly by construction - there is no
//! equivalent of the confined runtime's "nothing polls between blocking
//! calls" hazard. [`QuicStream::finish`] still blocks until the peer
//! acknowledged (or stopped) the send stream, and [`QuicStream::close`]
//! blocks until the connection has drained (and, on a client endpoint, the
//! driver thread exited; a server endpoint's driver keeps serving its other
//! connections).
//!
//! # Scope
//!
//! No certificate-file loading, CLI flags, daemon integration, or config
//! surface. The acceptor generates a fresh self-signed certificate at bind
//! time and exposes its DER encoding so a connector can pin it.

mod admission;
mod cipher;
mod driver;
mod error;
mod trust;
mod tuning;
mod udp;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use bandwidth::{BandwidthLimiter, ThrottlingWriter};

use bytes::Bytes;
use fast_io::late_wait::LateWaits;
use quinn_proto::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn_proto::{ClientConfig, ServerConfig};
pub use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

pub use admission::{
    INCOMING_BUFFER_PER_ATTEMPT, IncomingLimits, RETRY_TOKEN_LIFETIME, RETRY_UNDER_LOAD_THRESHOLD,
    RetryPolicy,
};
pub use cipher::QuicCipher;
use cipher::client_provider;
pub use driver::FINISH_STALL_LIMIT;
use driver::{HANDSHAKE_LIMIT, Role, bind_endpoint, spawn_io};
use tuning::build_transport_config;
pub use tuning::{CongestionAlgorithm, QuicTransportTuning};

pub use error::{
    TransportFault, connect_fault, connection_fault, driver_gone, io_fault, stream_reset,
};
pub use quinn_proto::{ConnectError, ConnectionError, TransportError, TransportErrorCode, VarInt};

pub use trust::{ClientAuth, load_cert_chain_and_key, load_private_ca, private_ca_file, resolve};

/// ALPN protocol identifier advertised on every QUIC connection.
pub const ALPN_RSYNC: &[u8] = b"rsync";

/// Facade-to-driver send buffer capacity; writers block once it is full.
const SEND_CAP: usize = 4 * 1024 * 1024;
/// Driver-to-facade receive high-water mark; the driver stops draining the
/// QUIC stream (letting flow control throttle the peer) until the facade
/// consumes down to half of this. Data of a connection that ended passes it.
const RECV_HIGH_WATER: usize = 4 * 1024 * 1024;
/// Upper bound on one blocking `recv_from`; bounds recovery from a lost wake
/// datagram without relying on it for correctness.
const MAX_SLEEP: Duration = Duration::from_millis(100);
/// Largest possible UDP datagram payload.
const DATAGRAM_BUF: usize = 65535;

fn io_err(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::other(err)
}

/// Maps a `with_single_cert` failure, naming the operator mistake rustls
/// reports only as `KeyMismatch`.
fn identity_err(err: rustls::Error) -> io::Error {
    match err {
        rustls::Error::InconsistentKeys(_) => io::Error::new(
            io::ErrorKind::InvalidInput,
            "the private key does not match the certificate",
        ),
        other => io_err(other),
    }
}

fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// How the connection ended, recorded once by the driver.
#[derive(Clone, Debug)]
enum Terminal {
    /// Close with code 0, by the peer or by us. The peer sends it once its
    /// stream is finished; the FIN, never the close, ends the stream.
    Closed,
    /// A signal ended the session; see [`QuicStream::interrupt`].
    Interrupted,
    /// Any other connection loss, classified so the surfaced `io::Error`
    /// carries the `ErrorKind`/tag `core::ExitCode::from_io_error` maps to the
    /// parity exit code (see [`error`]).
    Error(error::TransportFault),
}

impl Terminal {
    fn from_loss(reason: &ConnectionError) -> Self {
        match reason {
            ConnectionError::ApplicationClosed(close)
                if close.error_code == error::CloseReason::Finished.code() =>
            {
                Self::Closed
            }
            ConnectionError::LocallyClosed => Self::Closed,
            other => Self::Error(error::connection_fault(other)),
        }
    }
}

/// State shared between the blocking facade and the driver thread.
#[derive(Default)]
struct State {
    /// Handshake finished and the bidirectional stream exists.
    stream_ready: bool,
    /// Remote address of the established connection, recorded by the driver
    /// once the connection exists. On a server endpoint this is the connecting
    /// client's address; the daemon uses it as the session peer for logging
    /// and `hosts allow`/`hosts deny` evaluation.
    peer: Option<SocketAddr>,
    /// TLS 1.3 suite the connection negotiated, recorded by a client driver
    /// once the stream exists (see `cipher::keyed_suite`). `None` on a server.
    negotiated_suite: Option<rustls::CipherSuite>,
    /// Ordered stream data awaiting facade reads.
    recv: VecDeque<Bytes>,
    recv_len: usize,
    /// Peer sent FIN; EOF once `recv` drains.
    recv_fin: bool,
    /// Driver stopped draining at the high-water mark; the facade re-signals
    /// once it has consumed below half.
    recv_paused: bool,
    /// Facade bytes awaiting submission to the QUIC send stream.
    send: VecDeque<u8>,
    /// Facade requested FIN after the buffered bytes.
    send_fin: bool,
    /// Our FIN and every byte before it were acknowledged by the peer.
    send_finished: bool,
    /// Peer stopped reading our stream; further writes fail.
    send_stopped: bool,
    /// The stream ends soon, so a peer that takes no data for this long is
    /// given up; see [`QuicStream::limit_stall`].
    stall_limit: Option<Duration>,
    /// Facade requested a graceful connection close.
    close_requested: bool,
    /// Last facade handle dropped; close the connection.
    shutdown: bool,
    /// The application owns this connection: a client dialled it, or a
    /// server's [`QuicAcceptor::accept`] handed it out. A server connection
    /// that is not yet accepted when its acceptor is dropped is closed.
    accepted: bool,
    /// The client's address was validated by a stateless Retry before the
    /// server accepted the connection.
    retry_validated: bool,
    /// The `--timeout` in force; see [`QuicStream::set_io_timeout`].
    io_timeout: Option<Duration>,
    /// When a read or write last moved data. Kept only for `io_timeout`.
    last_io: Option<Instant>,
    /// How the connection ended, if it has.
    terminal: Option<Terminal>,
    /// The connection has drained, or the driver thread exited.
    drained: bool,
}

struct Shared {
    state: Mutex<State>,
    cond: Condvar,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
            cond: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.cond
            .wait(guard)
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Endpoint-wide state shared between the facades and the driver thread.
#[derive(Default)]
struct HubState {
    /// Facade work is queued for the driver.
    pending: bool,
    /// Driver is asleep waiting for datagrams and needs a wake.
    sleeping: bool,
    /// Server connections whose stream is ready, awaiting
    /// [`QuicAcceptor::accept`].
    queue: VecDeque<Arc<Shared>>,
    /// The acceptor was stopped: no further connection will be accepted.
    accept_closed: bool,
    /// The driver thread has exited.
    driver_exited: bool,
    /// Why the driver exited, when it failed rather than finished.
    fault: Option<error::TransportFault>,
    /// The latest `clock_ahead` that the driver has fully worked with.
    #[cfg(test)]
    clock_seen: Duration,
}

/// One endpoint's driver: its wake socket, thread handle, and accept queue.
///
/// Lock order: a facade may take the [`Hub`] lock while holding its
/// connection's [`Shared`] lock, never the reverse.
struct Hub {
    state: Mutex<HubState>,
    cond: Condvar,
    wake: udp::Waker,
    thread: Mutex<Option<JoinHandle<()>>>,
    role: Role,
    /// The socket's GSO segment limit as the driver last saw it.
    gso_segments: AtomicUsize,
    /// The limit a facade last traced; see [`Io::trace_udp_events`].
    gso_traced: AtomicUsize,
    /// Transmits the kernel refused; see [`udp::SendErrors`].
    send_errors: Mutex<udp::SendErrors>,
    /// How far the tests have moved the driver's clock ahead.
    #[cfg(test)]
    clock_ahead: Mutex<Duration>,
    /// Makes the facade move the clock instead of waiting, and refuse a wait
    /// without a limit, so that a test of `io_timeout` never waits.
    #[cfg(test)]
    facade_skips_time: std::sync::atomic::AtomicBool,
    /// How much too long the next wait skipped that way takes.
    #[cfg(test)]
    facade_oversleeps: Mutex<Duration>,
    /// Transmits the driver sent as multi-datagram GSO trains.
    #[cfg(test)]
    gso_trains: AtomicUsize,
}

impl Hub {
    fn new(wake: udp::Waker, role: Role, gso_segments: usize) -> Self {
        Self {
            state: Mutex::new(HubState::default()),
            cond: Condvar::new(),
            wake,
            thread: Mutex::new(None),
            role,
            gso_segments: AtomicUsize::new(gso_segments),
            gso_traced: AtomicUsize::new(gso_segments),
            send_errors: Mutex::new(udp::SendErrors::default()),
            #[cfg(test)]
            clock_ahead: Mutex::new(Duration::ZERO),
            #[cfg(test)]
            facade_skips_time: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            facade_oversleeps: Mutex::new(Duration::ZERO),
            #[cfg(test)]
            gso_trains: AtomicUsize::new(0),
        }
    }

    /// The driver's clock. Every limit of the driver reads it.
    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + self.clock_ahead()
    }

    #[cfg(test)]
    fn clock_ahead(&self) -> Duration {
        *self.clock_ahead.lock().expect("clock")
    }

    /// Records that the driver has applied every limit at `ahead`.
    #[cfg(test)]
    fn clock_was_used(&self, ahead: Duration) {
        self.lock().clock_seen = ahead;
        self.cond.notify_all();
    }

    /// Moves the driver's clock ahead and waits until the driver has applied
    /// every limit at the new time.
    #[cfg(test)]
    fn advance_clock(&self, by: Duration) {
        let ahead = {
            let mut clock = self.clock_ahead.lock().expect("clock");
            *clock += by;
            *clock
        };
        self.signal();
        let mut hub = self.lock();
        while hub.clock_seen < ahead && !hub.driver_exited {
            hub = self.cond.wait(hub).unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send_errors(&self) -> MutexGuard<'_, udp::SendErrors> {
        self.send_errors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn set_thread(&self, handle: JoinHandle<()>) {
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
    }

    /// Marks facade work pending and wakes the driver if it is asleep.
    fn signal(&self) {
        let mut hub = self.lock();
        hub.pending = true;
        if hub.sleeping {
            self.wake.wake();
        }
    }

    fn join(&self) {
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// Handle shared by the facade types of one connection. Dropping the last
/// facade handle runs `Drop for Io` and tells the driver to close that
/// connection.
struct Io {
    shared: Arc<Shared>,
    hub: Arc<Hub>,
}

/// What a read or write knows about its own waits.
#[derive(Default)]
struct Waited {
    /// When it began to wait.
    since: Option<Instant>,
    late: LateWaits,
}

impl Io {
    /// Marks facade work pending and wakes the driver if it is asleep.
    fn signal(&self) {
        self.hub.signal();
    }

    /// Records that data has moved, if somebody asks for it.
    fn mark_io(&self, st: &mut State) {
        if st.io_timeout.is_some() {
            st.last_io = Some(self.hub.now());
        }
    }

    /// Waits until the driver has news for a read or write that cannot go on,
    /// but only until nothing has moved in either direction for `io_timeout`.
    ///
    /// After a wait that ended much too late, because this process was stopped,
    /// the driver gets half that time to hand over what has arrived meanwhile.
    ///
    /// upstream: io.c:check_timeout() compares MAX(last_io_out, last_io_in).
    fn wait_for_peer<'a>(
        &self,
        st: MutexGuard<'a, State>,
        waited: &mut Waited,
    ) -> io::Result<MutexGuard<'a, State>> {
        let now = self.hub.now();
        let since = *waited.since.get_or_insert(now);
        let idle_since = st.last_io.map_or(since, |at| at.max(since));
        let deadline = st
            .io_timeout
            .and_then(|limit| Some((limit, idle_since.checked_add(limit)?)));
        let Some((limit, deadline)) = deadline else {
            #[cfg(test)]
            assert!(
                !self.hub.facade_skips_time.load(Ordering::Relaxed),
                "this wait has no limit"
            );
            return Ok(self.shared.wait(st));
        };
        if now >= deadline {
            let text = format!("io timeout after {} seconds -- exiting", limit.as_secs());
            return Err(io::Error::new(io::ErrorKind::TimedOut, text));
        }
        let left = deadline - now;
        let st = self.wait_at_most(st, left);
        let end = self.hub.now();
        if waited
            .late
            .forgive(left, end.saturating_duration_since(now))
        {
            waited.since = end.checked_sub(limit / 2);
        }
        Ok(st)
    }

    /// Waits for the driver's news, no longer than `left`.
    fn wait_at_most<'a>(&self, st: MutexGuard<'a, State>, left: Duration) -> MutexGuard<'a, State> {
        #[cfg(test)]
        if self.hub.facade_skips_time.load(Ordering::Relaxed) {
            let over = std::mem::take(&mut *self.hub.facade_oversleeps.lock().expect("clock"));
            *self.hub.clock_ahead.lock().expect("clock") += left + over;
            return st;
        }
        self.shared
            .cond
            .wait_timeout(st, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// Ends the connection for this side now, without waiting.
    fn end_now(&self, terminal: Terminal) {
        let mut st = self.shared.lock();
        st.terminal.get_or_insert(terminal);
        st.close_requested = true;
        self.shared.cond.notify_all();
        self.signal();
    }

    /// Traces what the driver observed on its socket: a GSO fallback, and
    /// each send errno the first time it occurs. Debug events raised on the
    /// driver thread never reach the output, so the facade thread reports
    /// them the next time it writes or lets the connection go.
    fn trace_udp_events(&self) {
        let now = self.hub.gso_segments.load(Ordering::Relaxed);
        let before = self.hub.gso_traced.swap(now, Ordering::Relaxed);
        if now < before {
            logging::debug_log!(
                Connect,
                1,
                "quic udp offload: GSO fell back from {before} to {now} segments per send"
            );
        }
        for error in self.hub.send_errors().untraced() {
            logging::debug_log!(Connect, 1, "quic udp send failed: {error}; treated as loss");
        }
    }

    /// Joins the driver thread once the connection has drained, when the
    /// driver exists only for this connection (a client endpoint). A server
    /// endpoint's driver outlives each connection and keeps serving the rest.
    fn join(&self) {
        if self.hub.role == Role::Client {
            self.hub.join();
        }
    }
}

impl Drop for Io {
    fn drop(&mut self) {
        self.trace_udp_events();
        let mut st = self.shared.lock();
        st.shutdown = true;
        self.signal();
    }
}

/// Blocks until the bidirectional stream exists (or the connection failed).
fn wait_stream(io: &Arc<Io>) -> io::Result<QuicStream> {
    let mut st = io.shared.lock();
    loop {
        if st.stream_ready {
            return Ok(QuicStream { io: Arc::clone(io) });
        }
        match &st.terminal {
            Some(Terminal::Closed | Terminal::Interrupted) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "connection closed before a stream was established",
                ));
            }
            Some(Terminal::Error(fault)) => return Err(fault.to_io_error()),
            None => {}
        }
        if st.drained {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "QUIC driver exited before a stream was established",
            ));
        }
        st = io.shared.wait(st);
    }
}

/// The TLS identity a [`QuicAcceptor`] presents to connecting clients.
///
/// Mirrors the daemon's Decision A (docs/design/quic-transport-policy.md): an
/// operator either supplies a certificate/key pair on disk, or the listener
/// mints a fresh in-memory self-signed certificate at bind time that is never
/// persisted and rotates on every restart.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QuicServerIdentity {
    /// Generate a fresh self-signed certificate valid for `localhost` in
    /// memory at bind time. Nothing is written to disk and the identity
    /// changes on every bind.
    Ephemeral,
    /// Load the PEM-encoded certificate chain and private key from the given
    /// paths. The chain's first certificate is the leaf presented for pinning.
    PemFiles {
        /// Path to the PEM certificate chain (leaf first).
        cert: PathBuf,
        /// Path to the PEM private key (PKCS#8, PKCS#1, or SEC1).
        key: PathBuf,
    },
}

impl QuicServerIdentity {
    /// Materializes the leaf certificate, the full chain, and the private key
    /// for this identity.
    ///
    /// For [`QuicServerIdentity::Ephemeral`] this generates a self-signed
    /// certificate via `rcgen`. For [`QuicServerIdentity::PemFiles`] it reads
    /// and parses the operator-supplied PEM files, surfacing an
    /// [`io::Error`] when a file is missing, unreadable, or contains no
    /// certificate.
    fn materialize(
        &self,
    ) -> io::Result<(
        CertificateDer<'static>,
        Vec<CertificateDer<'static>>,
        PrivateKeyDer<'static>,
    )> {
        match self {
            Self::Ephemeral => {
                let issued = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
                    .map_err(io_err)?;
                let certificate = issued.cert.der().clone();
                let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
                    issued.signing_key.serialize_der(),
                ));
                Ok((certificate.clone(), vec![certificate], key))
            }
            Self::PemFiles { cert, key } => {
                // Shared loader (one owner): the client's mutual-TLS cert
                // (`trust::ClientAuth`) parses identical chain/key shapes.
                let (chain, key) = trust::load_cert_chain_and_key(cert, key)?;
                let leaf = chain
                    .first()
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("no certificate found in {}", cert.display()),
                        )
                    })?
                    .clone();
                Ok((leaf, chain, key))
            }
        }
    }
}

/// A server endpoint's TLS identity and transport configuration, loaded once
/// and reusable for any number of [`QuicAcceptor::from_setup`] endpoints.
///
/// Building it is the step that reads the operator's certificate, key and
/// client CA from disk; turning it into a live acceptor reads nothing.
#[derive(Clone)]
pub struct QuicServerSetup {
    certificate: CertificateDer<'static>,
    config: Arc<ServerConfig>,
    opens_stream: bool,
    retry: RetryPolicy,
}

impl QuicServerSetup {
    /// Builds the setup for the rsync daemon: the server OPENS each
    /// connection's bidirectional stream and speaks first (see
    /// [`QuicAcceptor::from_socket_server_first`]). With `client_ca`, every
    /// client must present a certificate anchored by it (see
    /// [`QuicAcceptor::from_socket_server_first_mutual`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the server TLS configuration cannot be built.
    pub fn server_first(
        identity: &QuicServerIdentity,
        client_ca: Option<RootCertStore>,
    ) -> io::Result<Self> {
        Self::build(identity, true, client_ca)
    }

    fn build(
        identity: &QuicServerIdentity,
        opens_stream: bool,
        client_ca: Option<RootCertStore>,
    ) -> io::Result<Self> {
        let (certificate, chain, key) = identity.materialize()?;

        let versions = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io_err)?;
        // Default off: no `client_ca` means `with_no_client_auth`, byte-identical
        // to the pre-mutual-TLS path. A configured client CA installs a
        // `WebPkiClientVerifier` that requires and verifies a client certificate
        // against those roots (the daemon-side mirror of `--quic-ca`).
        let mut server_crypto = match client_ca {
            None => versions
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .map_err(identity_err)?,
            Some(roots) => {
                let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots),
                    crypto_provider(),
                )
                .build()
                .map_err(io_err)?;
                versions
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(chain, key)
                    .map_err(identity_err)?
            }
        };
        server_crypto.alpn_protocols = vec![ALPN_RSYNC.to_vec()];

        let mut server_config = ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_crypto).map_err(io_err)?,
        ));
        // The daemon's own endpoint takes env/default tuning; client `--quic-*`
        // flags configure the client endpoint, never the server's.
        let peer_streams = u32::from(!opens_stream);
        server_config.transport_config(build_transport_config(
            QuicTransportTuning::default(),
            peer_streams,
        )?);
        // `hosts allow` judges the address of the handshake, so the client may
        // not move to another one afterwards.
        server_config.migration(false);
        IncomingLimits::default().apply(&mut server_config);
        Ok(Self {
            certificate,
            config: Arc::new(server_config),
            opens_stream,
            retry: RetryPolicy::default(),
        })
    }

    /// Replaces the default admission settings: when a new connection is
    /// answered with a stateless Retry, and how much quinn may hold for
    /// connection attempts not yet disposed of.
    #[must_use]
    pub fn with_admission(mut self, retry: RetryPolicy, limits: IncomingLimits) -> Self {
        let mut config = (*self.config).clone();
        limits.apply(&mut config);
        self.config = Arc::new(config);
        self.retry = retry;
        self
    }

    /// DER encoding of the certificate the endpoint presents.
    pub fn certificate(&self) -> &CertificateDer<'static> {
        &self.certificate
    }
}

impl std::fmt::Debug for QuicServerSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicServerSetup")
            .field("opens_stream", &self.opens_stream)
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

/// QUIC listener: binds a UDP socket, generates a self-signed certificate,
/// and accepts a blocking stream for each incoming connection.
///
/// One driver thread serves every connection on the endpoint. Dropping the
/// acceptor stops admitting connections and closes those not yet accepted;
/// streams already handed out keep working until they close, after which the
/// driver exits.
pub struct QuicAcceptor {
    hub: Arc<Hub>,
    certificate: CertificateDer<'static>,
    local: SocketAddr,
}

impl QuicAcceptor {
    /// Binds a QUIC server endpoint on `addr` with a fresh self-signed
    /// certificate valid for `localhost`.
    ///
    /// Convenience wrapper over [`QuicAcceptor::from_socket`] that binds a
    /// plain [`UdpSocket`] to `addr` and presents an ephemeral in-memory
    /// certificate. Callers that need dual-stack isolation
    /// (`IPV6_V6ONLY`) or an operator-supplied certificate build the socket
    /// themselves and call [`QuicAcceptor::from_socket`].
    ///
    /// # Errors
    ///
    /// Returns an error when the UDP socket cannot be bound or the endpoint cannot be built.
    pub fn bind(addr: SocketAddr) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        Self::from_socket(socket, &QuicServerIdentity::Ephemeral)
    }

    /// Wraps an already-bound `socket` in a QUIC server endpoint presenting
    /// the certificate selected by `identity`.
    ///
    /// The caller owns the UDP socket, so it also owns every socket option
    /// that must be set before `bind(2)` - notably `IPV6_V6ONLY`, which the
    /// daemon sets on its IPv6 listener so a dual-stack QUIC bind does not
    /// collide with the paired IPv4 socket (mirrors the TCP listener's
    /// `set_only_v6(true)`). This crate deliberately keeps that policy in the
    /// caller so it stays identical to the TCP path.
    ///
    /// The accepted stream is client-opened: the peer opens the single
    /// bidirectional stream and speaks first. For the server-speaks-first rsync
    /// daemon (which writes the `@RSYNCD:` greeting before the client sends
    /// anything) use [`QuicAcceptor::from_socket_server_first`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error when the TLS configuration or endpoint cannot be built.
    pub fn from_socket(socket: UdpSocket, identity: &QuicServerIdentity) -> io::Result<Self> {
        Self::from_socket_with(socket, identity, false, None)
    }

    /// Like [`QuicAcceptor::from_socket`], but the server OPENS the single
    /// bidirectional stream and speaks first.
    ///
    /// This is the rsync daemon's mode: the daemon writes the `@RSYNCD:`
    /// greeting before the client sends anything, and a QUIC stream is invisible
    /// to its peer until a frame is sent on it, so the speaker must be the
    /// opener or both sides deadlock. The peer must connect with
    /// [`QuicConnector::connect_server_first`].
    ///
    /// # Errors
    ///
    /// Returns an error when the TLS configuration or endpoint cannot be built.
    pub fn from_socket_server_first(
        socket: UdpSocket,
        identity: &QuicServerIdentity,
    ) -> io::Result<Self> {
        Self::from_socket_with(socket, identity, true, None)
    }

    /// Like [`QuicAcceptor::from_socket_server_first`], but the daemon requires
    /// and verifies a client certificate (mutual TLS).
    ///
    /// `client_ca` is the trust-anchor store (loaded from the daemon's
    /// `quic client ca file` directive via
    /// [`load_private_ca`]) against which each connecting client's certificate
    /// chain is verified. A client that presents no certificate, or one not
    /// anchored by `client_ca`, is rejected in the TLS handshake before any
    /// `@RSYNCD:` byte is exchanged. This is the daemon-side mirror of the
    /// client's `--quic-ca` server verification; the presented server identity
    /// (`identity`) is unchanged from the plain path.
    ///
    /// # Errors
    ///
    /// Returns an error when the TLS configuration or endpoint cannot be built.
    pub fn from_socket_server_first_mutual(
        socket: UdpSocket,
        identity: &QuicServerIdentity,
        client_ca: RootCertStore,
    ) -> io::Result<Self> {
        Self::from_socket_with(socket, identity, true, Some(client_ca))
    }

    fn from_socket_with(
        socket: UdpSocket,
        identity: &QuicServerIdentity,
        opens_stream: bool,
        client_ca: Option<RootCertStore>,
    ) -> io::Result<Self> {
        let setup = QuicServerSetup::build(identity, opens_stream, client_ca)?;
        Self::from_setup(socket, &setup)
    }

    /// Wraps an already-bound `socket` in a QUIC server endpoint configured by
    /// a [`QuicServerSetup`] built earlier.
    ///
    /// This is the only constructor that reads nothing from the filesystem:
    /// the certificate, key and client CA were loaded when `setup` was built.
    /// A process that must give up filesystem access before its QUIC driver
    /// thread exists (the daemon's QUIC front process) builds the setup first,
    /// sandboxes itself, and only then calls this.
    ///
    /// # Errors
    ///
    /// Returns an error when the socket address cannot be read or the endpoint or its I/O
    /// driver cannot be started.
    pub fn from_setup(socket: UdpSocket, setup: &QuicServerSetup) -> io::Result<Self> {
        let local = socket.local_addr()?;
        let bound = bind_endpoint(socket, Some(Arc::clone(&setup.config)))?;
        let hub = spawn_io(bound, Role::Server, setup.opens_stream, setup.retry, None)?;
        Ok(Self {
            hub,
            certificate: setup.certificate.clone(),
            local,
        })
    }

    /// Returns the bound local address (useful with port 0).
    ///
    /// # Errors
    ///
    /// Returns the socket error.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    /// DER encoding of the self-signed certificate, for pinning by a
    /// [`QuicConnector`].
    pub fn certificate(&self) -> &CertificateDer<'static> {
        &self.certificate
    }

    /// Blocks until the next client connects and its bidirectional stream
    /// exists, and returns that stream.
    ///
    /// May be called any number of times: each call yields the next
    /// connection, in the order their streams became ready. Fails once the
    /// driver thread has exited: after a socket failure, or when the last
    /// connection has ended after [`QuicAcceptor::stop_accepting`].
    ///
    /// # Errors
    ///
    /// Returns the endpoint's fault when the driver has stopped.
    pub fn accept(&self) -> io::Result<QuicStream> {
        let mut hub = self.hub.lock();
        loop {
            if let Some(shared) = hub.queue.pop_front() {
                drop(hub);
                shared.lock().accepted = true;
                return Ok(QuicStream {
                    io: Arc::new(Io {
                        shared,
                        hub: Arc::clone(&self.hub),
                    }),
                });
            }
            if hub.driver_exited {
                return Err(match &hub.fault {
                    Some(fault) => fault.to_io_error(),
                    None => error::driver_gone("QUIC driver exited"),
                });
            }
            hub = self
                .hub
                .cond
                .wait(hub)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Stops taking connections; the accepted ones go on.
    ///
    /// New clients are refused, and a connection that no
    /// [`QuicAcceptor::accept`] has returned is closed. Dropping the acceptor
    /// does the same.
    pub fn stop_accepting(&self) {
        let queued = {
            let mut hub = self.hub.lock();
            hub.accept_closed = true;
            std::mem::take(&mut hub.queue)
        };
        // Released outside the hub lock: the driver closes these connections
        // because nobody accepted them.
        drop(queued);
        self.hub.signal();
    }

    /// Whether [`QuicAcceptor::stop_accepting`] has not been called.
    #[must_use]
    pub fn is_accepting(&self) -> bool {
        !self.hub.lock().accept_closed
    }
}

impl Drop for QuicAcceptor {
    fn drop(&mut self) {
        self.stop_accepting();
    }
}

impl std::fmt::Debug for QuicAcceptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicAcceptor")
            .field("local_addr", &self.local)
            .finish_non_exhaustive()
    }
}

/// How a [`QuicConnector`] decides whether to trust the server's certificate.
///
/// The connector's connect path is identical for every variant - the trust
/// source only shapes the rustls [`rustls::ClientConfig`] the handshake runs
/// against. The client connect path supplies [`QuicTrust::Roots`] built from
/// the `--quic-ca` bundle (see [`resolve`]); there is no default trust source.
/// Tests use [`QuicTrust::Pinned`].
///
/// See `docs/design/quic-security-model.md` (section 7.1).
pub enum QuicTrust {
    /// Trust exactly one certificate, verifying the chain against it as the
    /// sole trust anchor. The zero-dependency escape hatch and the shape the
    /// loopback tests use.
    Pinned(CertificateDer<'static>),
    /// Verify the server's certificate chain against a root store - the
    /// private CA bundle supplied via `--quic-ca`.
    Roots(RootCertStore),
}

impl std::fmt::Debug for QuicTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pinned(_) => f.write_str("QuicTrust::Pinned(..)"),
            Self::Roots(_) => f.write_str("QuicTrust::Roots(..)"),
        }
    }
}

/// QUIC client: connects to an acceptor over a trust source it is configured
/// with (an exact pin or a root store - see [`QuicTrust`]).
pub struct QuicConnector {
    config: ClientConfig,
    handshake_limit: Duration,
}

impl QuicConnector {
    /// Creates a client configuration that trusts exactly
    /// `server_certificate`. Convenience wrapper over
    /// [`QuicConnector::with_trust`] with [`QuicTrust::Pinned`], preserved as
    /// the exact-pin path used by the loopback tests.
    ///
    /// # Errors
    ///
    /// Returns an error when the client TLS configuration cannot be built.
    pub fn new(server_certificate: &CertificateDer<'_>) -> io::Result<Self> {
        Self::pinned(server_certificate.clone().into_owned())
    }

    /// Creates a connector that trusts exactly `server_certificate`.
    ///
    /// # Errors
    ///
    /// Returns an error when the client TLS configuration cannot be built.
    pub fn pinned(server_certificate: CertificateDer<'static>) -> io::Result<Self> {
        Self::with_trust(QuicTrust::Pinned(server_certificate))
    }

    /// Creates a connector whose trust decision is supplied by `trust`, taking
    /// congestion control and flow-control windows from the environment and
    /// built-in defaults. Convenience wrapper over
    /// [`QuicConnector::with_trust_tuned`] with default tuning.
    ///
    /// # Errors
    ///
    /// Returns an error when the client configuration cannot be built.
    pub fn with_trust(trust: QuicTrust) -> io::Result<Self> {
        Self::with_trust_tuned(trust, QuicTransportTuning::default())
    }

    /// Creates a connector whose trust decision is supplied by `trust` and
    /// whose transport tuning (congestion controller, flow-control windows) is
    /// resolved from `tuning` (CLI `--quic-cc`/`--quic-window`), falling back to
    /// the environment and defaults inside `build_transport_config`.
    ///
    /// Every trust variant produces a TLS 1.3, ALPN-`rsync` client config
    /// through the one shared builder below; only the verifier stage differs.
    /// This is the constructor the `--quic-ca` resolution feeds.
    ///
    /// # Errors
    ///
    /// Returns an error when the client configuration cannot be built.
    pub fn with_trust_tuned(trust: QuicTrust, tuning: QuicTransportTuning) -> io::Result<Self> {
        Self::with_trust_tuned_client_auth(trust, tuning, None, None)
    }

    /// Like [`QuicConnector::with_trust_tuned`], but the client presents
    /// `client_auth` (a certificate chain + private key) in the QUIC handshake
    /// for mutual TLS, and `cipher` may override the negotiable cipher-suite
    /// family.
    ///
    /// `client_auth` is `Some` only when both `--quic-cert` and `--quic-key`
    /// were supplied; `None` reproduces today's behaviour exactly - the client
    /// presents no certificate (rustls `with_no_client_auth`). `cipher` is
    /// `Some` only when `--quic-cipher` was supplied; `None` keeps the
    /// CPU-adaptive default (see `client_provider`), byte-identical to the
    /// pre-`--quic-cipher` client on hosts with hardware AES. The server-trust
    /// decision (`trust`) and transport tuning are unaffected. The certificate
    /// is installed via rustls `with_client_auth_cert`.
    ///
    /// # Errors
    ///
    /// Returns an error when the TLS configuration, client certificate or cipher selection is
    /// rejected.
    pub fn with_trust_tuned_client_auth(
        trust: QuicTrust,
        tuning: QuicTransportTuning,
        client_auth: Option<ClientAuth>,
        cipher: Option<QuicCipher>,
    ) -> io::Result<Self> {
        let builder = rustls::ClientConfig::builder_with_provider(client_provider(cipher))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io_err)?;
        let builder = match trust {
            QuicTrust::Pinned(certificate) => {
                let mut roots = RootCertStore::empty();
                roots.add(certificate).map_err(io_err)?;
                builder.with_root_certificates(roots)
            }
            QuicTrust::Roots(roots) => builder.with_root_certificates(roots),
        };
        // Default off: no `client_auth` keeps `with_no_client_auth`, so the
        // handshake is byte-identical to the pre-mutual-TLS client. A supplied
        // certificate is presented via `with_client_auth_cert`.
        let mut client_crypto = match client_auth {
            None => builder.with_no_client_auth(),
            Some(auth) => builder
                .with_client_auth_cert(auth.chain, auth.key)
                .map_err(io_err)?,
        };
        client_crypto.alpn_protocols = vec![ALPN_RSYNC.to_vec()];

        let mut config = ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(client_crypto).map_err(io_err)?,
        ));
        // The daemon opens the stream; see `connect_server_first`.
        config.transport_config(build_transport_config(tuning, 1)?);
        Ok(Self {
            config,
            handshake_limit: HANDSHAKE_LIMIT,
        })
    }

    /// Limits how long [`QuicConnector::connect`] and
    /// [`QuicConnector::connect_server_first`] may take, `--contimeout`. The
    /// default is 30 seconds.
    #[must_use]
    pub fn with_handshake_limit(mut self, limit: Duration) -> Self {
        self.handshake_limit = limit;
        self
    }

    /// Connects to `addr`, validating the peer as `server_name`, and opens the
    /// single bidirectional stream (the client speaks first).
    ///
    /// For the server-speaks-first rsync daemon - where the client must instead
    /// accept the stream the daemon opens and read its `@RSYNCD:` greeting
    /// first - use [`QuicConnector::connect_server_first`].
    ///
    /// # Errors
    ///
    /// Returns an error when the connection or stream cannot be established.
    pub fn connect(&self, addr: SocketAddr, server_name: &str) -> io::Result<QuicStream> {
        self.connect_with(addr, server_name, true)
    }

    /// Like [`QuicConnector::connect`], but the client ACCEPTS the single
    /// bidirectional stream the server opens and lets the server speak first.
    ///
    /// This is the mode for connecting to the rsync daemon, whose acceptor is
    /// built with [`QuicAcceptor::from_socket_server_first`]; the daemon writes
    /// the `@RSYNCD:` greeting before the client sends anything.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection cannot be established or the server's stream does
    /// not arrive.
    pub fn connect_server_first(
        &self,
        addr: SocketAddr,
        server_name: &str,
    ) -> io::Result<QuicStream> {
        self.connect_with(addr, server_name, false)
    }

    fn connect_with(
        &self,
        addr: SocketAddr,
        server_name: &str,
        opens_stream: bool,
    ) -> io::Result<QuicStream> {
        wait_stream(&self.dial(addr, server_name, opens_stream)?)
    }

    /// Starts the handshake.
    fn dial(&self, addr: SocketAddr, server_name: &str, opens_stream: bool) -> io::Result<Arc<Io>> {
        let bind_ip: IpAddr = match addr {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let socket = UdpSocket::bind(SocketAddr::new(bind_ip, 0))?;
        let (mut endpoint, udp, waker) = bind_endpoint(socket, None)?;
        let (handle, conn) = endpoint
            .connect(Instant::now(), self.config.clone(), addr, server_name)
            .map_err(|e| error::connect_fault(&e))?;
        let shared = Arc::new(Shared::new());
        shared.lock().accepted = true;
        let hub = spawn_io(
            (endpoint, udp, waker),
            Role::Client,
            opens_stream,
            RetryPolicy::Never,
            Some((handle, conn, Arc::clone(&shared), self.handshake_limit)),
        )?;
        Ok(Arc::new(Io { shared, hub }))
    }
}

impl std::fmt::Debug for QuicConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicConnector").finish_non_exhaustive()
    }
}

/// One bidirectional QUIC stream exposed as blocking `Read` + `Write`.
///
/// Keeps the driver thread (and thus the endpoint and connection) alive while
/// in use; dropping every handle signals the driver to close the connection
/// and exit.
pub struct QuicStream {
    io: Arc<Io>,
}

impl QuicStream {
    /// Signals end-of-stream to the peer and blocks until every written byte
    /// has been acknowledged.
    ///
    /// The driver thread keeps transmitting and retransmitting while this
    /// blocks, so acknowledgement arrives without the peer having to issue
    /// blocking calls of its own. A peer that closes at once still
    /// acknowledges: its close frame travels with the last ACK.
    ///
    /// # Errors
    ///
    /// Returns the stream's terminal fault, or an error when the peer stopped
    /// the stream or closed before it had all of it, or the driver has gone
    /// away.
    pub fn finish(&mut self) -> io::Result<()> {
        let shared = &self.io.shared;
        let mut st = shared.lock();
        st.send_fin = true;
        self.io.signal();
        loop {
            if st.send_finished {
                return Ok(());
            }
            if st.send_stopped {
                return Err(stopped_by_peer());
            }
            match &st.terminal {
                Some(Terminal::Closed | Terminal::Interrupted) => return Err(disconnected()),
                Some(Terminal::Error(fault)) => return Err(fault.to_stream_error()),
                None => {}
            }
            if st.drained {
                return Err(error::driver_gone(
                    "driver exited before the stream finished",
                ));
            }
            st = shared.wait(st);
        }
    }

    /// Returns a second handle to the same bidirectional stream.
    ///
    /// Reads touch only the receive path and writes only the send path, so an
    /// independent read handle and write handle over one clone pair never
    /// contend beyond the shared lock. This is what lets a caller split the
    /// stream into a blocking [`Read`] half and a blocking [`Write`] half - the
    /// shape the daemon `@RSYNCD` handshake needs - without cloning a socket.
    #[must_use]
    pub fn try_clone(&self) -> Self {
        Self {
            io: Arc::clone(&self.io),
        }
    }

    /// Limits how long a read or write may wait while nothing moves in either
    /// direction, `--timeout`. `None` waits forever.
    ///
    /// The error has the kind `TimedOut`. Keep-alive packets of QUIC do not
    /// count: they show that the peer's host is there, not that its rsync goes
    /// on. A wait that has begun follows the new limit.
    pub fn set_io_timeout(&self, limit: Option<Duration>) {
        self.io.shared.lock().io_timeout = limit;
        self.io.shared.cond.notify_all();
    }

    /// The limit set by [`QuicStream::set_io_timeout`].
    #[must_use]
    pub fn io_timeout(&self) -> Option<Duration> {
        self.io.shared.lock().io_timeout
    }

    /// Returns the remote peer's address for this connection.
    ///
    /// On a stream accepted by a [`QuicAcceptor`] this is the connecting
    /// client's address, recorded by the driver when the connection was
    /// established. Returns `None` only if the connection ended before the
    /// address was recorded, which cannot happen for a stream returned by
    /// [`QuicAcceptor::accept`] (the stream exists only after the connection
    /// does).
    #[must_use]
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.io.shared.lock().peer
    }

    /// The TLS 1.3 cipher suite this connection negotiated, on a stream a
    /// [`QuicConnector`] dialled. `None` on a server-side stream, which does
    /// not observe its suite.
    pub fn negotiated_cipher_suite(&self) -> Option<rustls::CipherSuite> {
        self.io.shared.lock().negotiated_suite
    }

    /// Whether the server sent this connection's client a stateless Retry and
    /// accepted it only once the client echoed the token. Always `false` on a
    /// stream a [`QuicConnector`] dialled.
    #[must_use]
    pub fn retry_validated(&self) -> bool {
        self.io.shared.lock().retry_validated
    }

    /// Wraps this stream's write half in the shared bandwidth-pacing decorator
    /// so `--bwlimit` throttles QUIC egress exactly as it throttles the TCP/SSH
    /// sender socket.
    ///
    /// This routes QUIC writes through [`ThrottlingWriter`] - the same
    /// [`BandwidthLimiter`]-driven decorator the TCP/SSH sender installs at the
    /// bottom of its writer stack - rather than re-implementing the clamp and
    /// pace loop on the stream. Pass `Some(limiter)` on the sender role and
    /// `None` on the receiver (or `--bwlimit=0`), where the wrapper is a
    /// zero-overhead passthrough. Because [`QuicStream`] is a byte pipe, the
    /// decorator paces the exact wire bytes handed to the driver, matching
    /// upstream's `sleep_for_bwlimit` on the raw socket write (`io.c:1050`).
    ///
    /// The returned writer owns this handle; obtain the read half first via
    /// [`QuicStream::try_clone`] when a split read/write pair is needed.
    #[must_use]
    pub fn throttled_writer(self, limiter: Option<BandwidthLimiter>) -> ThrottlingWriter<Self> {
        ThrottlingWriter::new(self, limiter)
    }

    /// Builds a teardown guard for this connection.
    ///
    /// Dropping the guard finishes the send stream (flushing every buffered
    /// byte and its FIN, then blocking until the peer acknowledges it or the
    /// connection ends) and then closes the connection gracefully. This is the
    /// QUIC analogue of a TCP socket flushing its send buffer as it closes:
    /// hold the guard for the lifetime of a transfer and let it drop last, so
    /// no trailing bytes are truncated by an abrupt close.
    #[must_use]
    pub fn shutdown_guard(&self) -> QuicShutdown {
        QuicShutdown {
            io: Arc::clone(&self.io),
        }
    }

    /// Limits how long the peer may take no data from now on, as
    /// [`QuicStream::finish`] does with [`FINISH_STALL_LIMIT`].
    ///
    /// For a relay whose source has ended: a blocked write must not keep it
    /// for as long as the peer likes.
    pub fn limit_stall(&self, limit: Duration) {
        self.io.shared.lock().stall_limit = Some(limit);
        self.io.signal();
    }

    /// Cuts the connection at once, without waiting.
    ///
    /// Every blocked or later read and write on any handle fails, and the peer
    /// sees the connection as cut unless [`QuicStream::finish`] had succeeded.
    pub fn abort(&self) {
        self.io.end_now(Terminal::Error(error::aborted_here()));
    }

    /// Cuts the connection at once because a signal ends the program.
    ///
    /// Blocked and later calls on any handle return as after `shutdown(2)` of
    /// both halves of a TCP socket: a read reports end of file and a write a
    /// broken pipe. An interrupted transfer then ends in the same way on both
    /// transports.
    pub fn interrupt(&self) {
        self.io.end_now(Terminal::Interrupted);
    }

    /// Closes the connection and blocks until it has drained (and, on a
    /// client, until the driver thread exited).
    ///
    /// Without a [`QuicStream::finish`] that succeeded before, the peer sees
    /// the connection as cut.
    pub fn close(self) {
        {
            let shared = &self.io.shared;
            let mut st = shared.lock();
            st.close_requested = true;
            self.io.signal();
            while !st.drained {
                st = shared.wait(st);
            }
        }
        self.io.join();
    }
}

/// The error of a write that nobody will read because the connection is
/// closed, a broken pipe as on TCP.
fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "connection closed")
}

/// The error of a write after the peer's STOP_SENDING.
fn stopped_by_peer() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "stream stopped by peer")
}

impl Read for QuicStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let shared = &self.io.shared;
        let mut st = shared.lock();
        let mut waited = Waited::default();
        loop {
            if !st.recv.is_empty() {
                let mut copied = 0;
                while copied < buf.len() {
                    let Some(mut chunk) = st.recv.pop_front() else {
                        break;
                    };
                    let take = chunk.len().min(buf.len() - copied);
                    buf[copied..copied + take].copy_from_slice(&chunk[..take]);
                    copied += take;
                    st.recv_len -= take;
                    if take < chunk.len() {
                        let rest = chunk.split_off(take);
                        st.recv.push_front(rest);
                        break;
                    }
                }
                if st.recv_paused && st.recv_len < RECV_HIGH_WATER / 2 {
                    st.recv_paused = false;
                    self.io.signal();
                }
                self.io.mark_io(&mut st);
                return Ok(copied);
            }
            if st.recv_fin {
                return Ok(0);
            }
            match &st.terminal {
                Some(Terminal::Closed) => return Err(error::closed_early().to_stream_error()),
                Some(Terminal::Interrupted) => return Ok(0),
                Some(Terminal::Error(fault)) => return Err(fault.to_stream_error()),
                None => {}
            }
            if st.drained {
                return Err(error::driver_gone("driver exited mid-stream"));
            }
            st = self.io.wait_for_peer(st, &mut waited)?;
        }
    }
}

impl Write for QuicStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.io.trace_udp_events();
        let shared = &self.io.shared;
        let mut st = shared.lock();
        let mut waited = Waited::default();
        loop {
            if let Some(terminal) = &st.terminal {
                return Err(match terminal {
                    Terminal::Closed | Terminal::Interrupted => disconnected(),
                    // A faulted close keeps its classification (timeout stays a
                    // timeout, a protocol failure stays a protocol failure)
                    // instead of collapsing every write failure to BrokenPipe.
                    Terminal::Error(fault) => fault.to_stream_error(),
                });
            }
            if st.send_stopped {
                return Err(stopped_by_peer());
            }
            if st.send_fin {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "write after finish",
                ));
            }
            let space = SEND_CAP - st.send.len();
            if space > 0 {
                let take = space.min(buf.len());
                st.send.extend(buf[..take].iter().copied());
                self.io.mark_io(&mut st);
                self.io.signal();
                return Ok(take);
            }
            if st.drained {
                return Err(error::driver_gone("driver exited mid-stream"));
            }
            st = self.io.wait_for_peer(st, &mut waited)?;
        }
    }

    /// No-op: bytes are handed to the driver as they are written; use
    /// [`QuicStream::finish`] as the delivery barrier for the final write.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl std::fmt::Debug for QuicStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicStream").finish_non_exhaustive()
    }
}

/// Connection teardown guard produced by [`QuicStream::shutdown_guard`].
///
/// On drop it flushes the send stream and FIN, blocks until the peer has
/// acknowledged them (or the connection ended), then closes the connection
/// gracefully and joins the driver thread. Keeping teardown in one guard - held
/// alongside independent read/write handles cloned from the same stream - gives
/// those handles simple `Drop`s (a reference-count decrement) while still
/// guaranteeing the last written bytes reach the peer before the close, exactly
/// as a TCP socket flushes its send buffer on close. The wait has a bound: a
/// peer that is there but takes no more data is given up after a minute.
pub struct QuicShutdown {
    io: Arc<Io>,
}

impl QuicShutdown {
    /// A handle to the stream that this guard ends.
    #[must_use]
    pub fn stream(&self) -> QuicStream {
        QuicStream {
            io: Arc::clone(&self.io),
        }
    }
}

impl Drop for QuicShutdown {
    fn drop(&mut self) {
        let shared = &self.io.shared;
        // Flush + FIN, then wait for the delivery barrier: every queued byte is
        // drained to the send stream and acknowledged, or the connection ended.
        {
            let mut st = shared.lock();
            st.send_fin = true;
            self.io.signal();
            while !(st.send_finished || st.send_stopped || st.terminal.is_some() || st.drained) {
                st = shared.wait(st);
            }
        }
        // The driver closes with code 0 if the FIN was acknowledged; wait until
        // the connection has drained.
        {
            let mut st = shared.lock();
            st.close_requested = true;
            self.io.signal();
            while !st.drained {
                st = shared.wait(st);
            }
        }
        self.io.join();
    }
}

impl std::fmt::Debug for QuicShutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicShutdown").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    /// A [`QuicTrust::Roots`] store built from the server certificate yields a
    /// working connector without touching `connect`. Encodes WHY the trust
    /// source is pluggable: `--quic-ca` arrives as a `RootCertStore`, and the
    /// connector must accept one without any change to the pin-based path the
    /// loopback tests exercise.
    #[test]
    fn roots_trust_source_builds_connector() {
        let acceptor =
            QuicAcceptor::bind("127.0.0.1:0".parse().expect("addr")).expect("bind acceptor");
        let mut roots = RootCertStore::empty();
        roots
            .add(acceptor.certificate().clone().into_owned())
            .expect("add cert");
        QuicConnector::with_trust(QuicTrust::Roots(roots)).expect("build roots connector");
    }

    /// The ALPN identifier advertised on every QUIC connection is exactly
    /// `rsync`. This is a wire-format constant, not an internal name: a QUIC
    /// rsync peer completes the handshake only when the client advertises this
    /// exact protocol id, so a rename would silently break interop (the connect
    /// path maps an ALPN mismatch to `RERR_STARTCLIENT`). TLS 1.3 and this ALPN
    /// are mandatory under QUIC; both loopback round-trip tests succeed
    /// precisely because the shared client/acceptor config advertises `rsync`
    /// over TLS 1.3 (both built with `.with_protocol_versions(&[&TLS13])`).
    #[test]
    fn alpn_identifier_is_the_rsync_wire_constant() {
        assert_eq!(ALPN_RSYNC, b"rsync");
    }

    /// Waits for the peer's FIN. A server that closes before it has the FIN
    /// makes the client's `finish` fail.
    fn wait_for_fin(stream: &mut QuicStream) {
        assert_eq!(stream.read(&mut [0u8; 1]).expect("read to FIN"), 0);
    }

    /// Drives one `ping`/`pong` round trip against `acceptor`, pinning the
    /// client to `cert`. Proves the acceptor's presented certificate is the
    /// one under test and the byte pipe works end to end.
    fn round_trip_pinned(acceptor: QuicAcceptor, cert: CertificateDer<'static>) {
        let addr = acceptor.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).expect("read");
            assert_eq!(&buf, b"ping");
            stream.write_all(b"pong").expect("write");
            stream.finish().expect("finish");
            wait_for_fin(&mut stream);
        });

        let connector = QuicConnector::new(&cert).expect("build connector");
        let mut stream = connector.connect(addr, "localhost").expect("connect");
        stream.write_all(b"ping").expect("write");
        stream.finish().expect("finish");
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).expect("read reply");
        assert_eq!(&reply, b"pong");
        stream.close();
        server.join().expect("server thread");
    }

    /// Drives one `ping`/`pong` round trip against `acceptor` with a client
    /// pinned to `cert` and its cipher family fixed to `cipher`. The acceptor
    /// offers the full provider suite list, so a completed handshake proves the
    /// client's restricted offer interoperates, and the stream must report
    /// `expected` as the negotiated suite: the report is what the
    /// `--debug=connect` diagnostic and the interop cells check `--quic-cipher`
    /// against, so a probe that named the Initial suite would pass them falsely.
    fn round_trip_cipher(
        acceptor: QuicAcceptor,
        cert: CertificateDer<'static>,
        cipher: QuicCipher,
        expected: rustls::CipherSuite,
    ) {
        let addr = acceptor.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            let mut buf = [0u8; 4];
            stream.read_exact(&mut buf).expect("read");
            assert_eq!(&buf, b"ping");
            stream.write_all(b"pong").expect("write");
            stream.finish().expect("finish");
            wait_for_fin(&mut stream);
        });

        let connector = QuicConnector::with_trust_tuned_client_auth(
            QuicTrust::Pinned(cert),
            QuicTransportTuning::default(),
            None,
            Some(cipher),
        )
        .expect("build connector");
        let mut stream = connector.connect(addr, "localhost").expect("connect");
        assert_eq!(stream.negotiated_cipher_suite(), Some(expected));
        stream.write_all(b"ping").expect("write");
        stream.finish().expect("finish");
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).expect("read reply");
        assert_eq!(&reply, b"pong");
        stream.close();
        server.join().expect("server thread");
    }

    /// A bulk upload leaves the client as multi-datagram trains exactly when
    /// the socket reports segmentation offload (Linux GSO, Windows USO): one
    /// send per train instead of one per packet is the syscall saving this
    /// driver exists for. Where the socket reports one segment, no train may
    /// be built, since the platform could not split it.
    #[test]
    fn bulk_upload_uses_trains_exactly_when_the_socket_offers_them() {
        let trains = bulk_upload();
        let probe = UdpSocket::bind("127.0.0.1:0").expect("bind probe");
        let (probe, _waker) = udp::UdpIo::new(probe, DATAGRAM_BUF).expect("probe");
        if probe.max_transmit_segments() > 1 {
            assert!(trains > 0, "no transmit carried more than one datagram");
        } else {
            assert_eq!(trains, 0, "a train was built on a one-segment socket");
        }
    }

    /// The one-datagram-per-send driver path, which macOS, Windows without
    /// USO and the BSDs always take, must move a bulk upload intact. Forcing
    /// it here lets Linux CI cover that path too.
    #[test]
    fn bulk_upload_round_trips_one_datagram_per_send() {
        driver::SINGLE_DATAGRAM.set(true);
        let trains = bulk_upload();
        driver::SINGLE_DATAGRAM.set(false);
        assert_eq!(trains, 0, "a train was built on a one-segment socket");
    }

    /// Uploads 4 MiB through a loopback connection, checks it arrived
    /// intact, and returns how many transmits left as GSO trains.
    fn bulk_upload() -> usize {
        const LEN: usize = 4 << 20;
        let acceptor =
            QuicAcceptor::bind("127.0.0.1:0".parse().expect("addr")).expect("bind acceptor");
        let cert = acceptor.certificate().clone().into_owned();
        let addr = acceptor.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            let mut got = Vec::new();
            stream.read_to_end(&mut got).expect("read");
            assert_eq!(got.len(), LEN);
            assert!(got.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
        });
        let connector = QuicConnector::new(&cert).expect("connector");
        let mut stream = connector.connect(addr, "localhost").expect("connect");
        let payload: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
        stream.write_all(&payload).expect("write");
        stream.finish().expect("finish");
        server.join().expect("server thread");
        let trains = stream.io.hub.gso_trains.load(Ordering::Relaxed);
        stream.close();
        trains
    }

    /// A client forced to ChaCha20-Poly1305 (`--quic-cipher=chacha20`) completes
    /// a real QUIC handshake and round trip. Combined with the
    /// `client_provider` unit tests (which prove the ChaCha20 override offers
    /// only ChaCha20-Poly1305), a completed handshake means the connection
    /// negotiated ChaCha20-Poly1305.
    #[test]
    fn quic_cipher_chacha20_round_trips() {
        let acceptor =
            QuicAcceptor::bind("127.0.0.1:0".parse().expect("addr")).expect("bind acceptor");
        let cert = acceptor.certificate().clone().into_owned();
        round_trip_cipher(
            acceptor,
            cert,
            QuicCipher::ChaCha20,
            rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        );
    }

    /// A client forced to AES-GCM (`--quic-cipher=aes`) completes a real QUIC
    /// handshake and round trip. With the unit tests proving the AES override
    /// offers only AES-GCM, a completed handshake means the connection
    /// negotiated AES-GCM.
    #[test]
    fn quic_cipher_aes_round_trips() {
        let acceptor =
            QuicAcceptor::bind("127.0.0.1:0".parse().expect("addr")).expect("bind acceptor");
        let cert = acceptor.certificate().clone().into_owned();
        round_trip_cipher(
            acceptor,
            cert,
            QuicCipher::Aes,
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
        );
    }

    /// `from_socket` with an ephemeral identity binds a caller-owned UDP socket
    /// and serves a round trip - the identity-parameterized path is
    /// behaviorally identical to the historical `bind` helper.
    #[test]
    fn from_socket_ephemeral_binds_and_round_trips() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor = QuicAcceptor::from_socket(socket, &QuicServerIdentity::Ephemeral)
            .expect("bind ephemeral");
        let cert = acceptor.certificate().clone().into_owned();
        round_trip_pinned(acceptor, cert);
    }

    /// Wraps DER bytes in a PEM block. The workspace builds `rcgen` without its
    /// `pem` feature, so the test encodes the block itself: base64 (64-column
    /// wrapped) between the standard `-----BEGIN/END <label>-----` markers.
    fn der_to_pem(label: &str, der: &[u8]) -> String {
        use base64::Engine as _;
        use std::fmt::Write as _;
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        let mut out = format!("-----BEGIN {label}-----\n");
        for chunk in body.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).expect("base64 is ascii"));
            out.push('\n');
        }
        let _ = writeln!(out, "-----END {label}-----");
        out
    }

    /// `from_socket` with a `PemFiles` identity presents the operator-supplied
    /// certificate verbatim: the listener's leaf cert equals the one on disk
    /// and a client pinned to it completes a round trip. Encodes WHY Files
    /// identity matters - the daemon `quic cert file` / `quic key file`
    /// directives must yield a stable, on-disk identity, not a fresh ephemeral
    /// one.
    #[test]
    fn from_socket_pem_files_presents_configured_cert() {
        let issued = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .expect("generate cert");
        let dir = test_support::create_tempdir();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(
            &cert_path,
            der_to_pem("CERTIFICATE", issued.cert.der().as_ref()),
        )
        .expect("write cert pem");
        std::fs::write(
            &key_path,
            der_to_pem("PRIVATE KEY", &issued.signing_key.serialize_der()),
        )
        .expect("write key pem");
        let expected = issued.cert.der().clone();

        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor = QuicAcceptor::from_socket(
            socket,
            &QuicServerIdentity::PemFiles {
                cert: cert_path,
                key: key_path,
            },
        )
        .expect("bind pem files");
        assert_eq!(
            acceptor.certificate(),
            &expected,
            "listener must present the configured leaf certificate"
        );
        round_trip_pinned(acceptor, expected);
    }

    /// A `PemFiles` identity pointing at a missing certificate surfaces the
    /// file error instead of silently falling back to an ephemeral identity.
    #[test]
    fn from_socket_pem_files_missing_cert_errors() {
        let dir = test_support::create_tempdir();
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let err = QuicAcceptor::from_socket(
            socket,
            &QuicServerIdentity::PemFiles {
                cert: dir.path().join("absent-cert.pem"),
                key: dir.path().join("absent-key.pem"),
            },
        )
        .expect_err("a missing certificate file must fail the bind");
        let _ = err;
    }

    /// Builds a CA and a client leaf certificate signed by it (SAN
    /// `oc-rsync-client`, `clientAuth` EKU), returning `(ca_pem, cert_pem,
    /// key_pem)`. The leaf/key are what a client presents via `--quic-cert` /
    /// `--quic-key`; the CA PEM is what the daemon's `quic client ca file`
    /// loads to anchor it. Each call produces an independent CA, so two calls
    /// model a trusted vs an untrusted issuer.
    fn ca_and_client_identity() -> (String, String, String) {
        use rcgen::{
            BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
            KeyUsagePurpose,
        };

        let ca_key = KeyPair::generate().expect("ca key");
        let mut ca_params =
            CertificateParams::new(vec!["oc-rsync client test ca".to_owned()]).expect("ca params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::CrlSign,
        ];
        let ca_cert = ca_params.self_signed(&ca_key).expect("self-sign ca");
        let ca_pem = der_to_pem("CERTIFICATE", ca_cert.der().as_ref());
        let issuer = Issuer::new(ca_params, ca_key);

        let leaf_key = KeyPair::generate().expect("leaf key");
        let mut leaf_params =
            CertificateParams::new(vec!["oc-rsync-client".to_owned()]).expect("leaf params");
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let leaf = leaf_params
            .signed_by(&leaf_key, &issuer)
            .expect("sign leaf");
        let cert_pem = der_to_pem("CERTIFICATE", leaf.der().as_ref());
        let key_pem = der_to_pem("PRIVATE KEY", &leaf_key.serialize_der());
        (ca_pem, cert_pem, key_pem)
    }

    /// Writes the CA/cert/key PEMs into `dir` and returns their paths as
    /// `(ca, cert, key)`.
    fn write_pems(
        dir: &std::path::Path,
        ca: &str,
        cert: &str,
        key: &str,
    ) -> (PathBuf, PathBuf, PathBuf) {
        let ca_path = dir.join("client-ca.pem");
        let cert_path = dir.join("client-cert.pem");
        let key_path = dir.join("client-key.pem");
        std::fs::write(&ca_path, ca).expect("write ca");
        std::fs::write(&cert_path, cert).expect("write cert");
        std::fs::write(&key_path, key).expect("write key");
        (ca_path, cert_path, key_path)
    }

    /// Binds a mutual-TLS acceptor requiring a client cert anchored by
    /// `client_ca_roots`, spawns a server thread that accepts one connection and
    /// sends `b"ok"`, and returns `(addr, pinned_server_cert, join_handle)`. The
    /// server tolerates a rejected handshake (`accept` returning `Err`) so the
    /// refusal tests do not panic in the server thread.
    fn bind_mutual_server(
        client_ca_roots: RootCertStore,
    ) -> (SocketAddr, CertificateDer<'static>, QuicAcceptor) {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor = QuicAcceptor::from_socket_server_first_mutual(
            socket,
            &QuicServerIdentity::Ephemeral,
            client_ca_roots,
        )
        .expect("bind mutual acceptor");
        let addr = acceptor.local_addr().expect("local addr");
        let server_cert = acceptor.certificate().clone().into_owned();
        (addr, server_cert, acceptor)
    }

    /// Mutual TLS happy path: a client presenting a certificate anchored by the
    /// daemon's configured client CA completes the handshake and the byte pipe
    /// works. Encodes WHY mutual TLS matters: the daemon requires a client
    /// certificate, and one signed by the trusted CA is exactly what must be
    /// accepted.
    #[test]
    fn mutual_tls_accepts_client_signed_by_configured_ca() {
        let (ca_pem, cert_pem, key_pem) = ca_and_client_identity();
        let dir = test_support::create_tempdir();
        let (ca_path, cert_path, key_path) = write_pems(dir.path(), &ca_pem, &cert_pem, &key_pem);

        let client_ca = load_private_ca(&ca_path).expect("load client ca");
        let (addr, server_cert, acceptor) = bind_mutual_server(client_ca);
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept mutual session");
            stream.write_all(b"ok").expect("write greeting");
            stream.finish().expect("finish");
        });

        let client_auth = ClientAuth::from_pem_files(&cert_path, &key_path).expect("client auth");
        let connector = QuicConnector::with_trust_tuned_client_auth(
            QuicTrust::Pinned(server_cert),
            QuicTransportTuning::default(),
            Some(client_auth),
            None,
        )
        .expect("connector with client cert");
        let mut stream = connector
            .connect_server_first(addr, "localhost")
            .expect("a client cert anchored by the configured CA must be accepted");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).expect("read greeting");
        assert_eq!(
            &buf, b"ok",
            "the mutual-TLS session must carry stream bytes"
        );
        stream.close();
        server.join().expect("server thread");
    }

    /// A daemon requiring client auth refuses a client that presents no
    /// certificate. Encodes WHY: the security property of mutual TLS is that an
    /// anonymous client cannot connect; a verifier that allowed unauthenticated
    /// clients would pass the happy path yet fail here.
    #[test]
    fn mutual_tls_rejects_client_presenting_no_cert() {
        let (ca_pem, _cert_pem, _key_pem) = ca_and_client_identity();
        let dir = test_support::create_tempdir();
        let ca_path = dir.path().join("client-ca.pem");
        std::fs::write(&ca_path, &ca_pem).expect("write ca");

        let client_ca = load_private_ca(&ca_path).expect("load client ca");
        let (addr, server_cert, acceptor) = bind_mutual_server(client_ca);

        // No client auth: the default connect path, which presents no cert.
        let connector = QuicConnector::with_trust_tuned_client_auth(
            QuicTrust::Pinned(server_cert),
            QuicTransportTuning::default(),
            None,
            None,
        )
        .expect("connector without client cert");
        connector
            .connect_server_first(addr, "localhost")
            .expect_err("a client presenting no certificate must be refused");
        drop(acceptor);
    }

    /// A daemon requiring client auth refuses a client whose certificate is
    /// signed by an untrusted CA. This is the discriminating test: it fails if
    /// the client verifier is replaced with an accept-all one, because such a
    /// verifier would accept the off-CA certificate. Encodes WHY: `quic client
    /// ca file` is only meaningful if a cert it does NOT anchor is rejected.
    #[test]
    fn mutual_tls_rejects_client_signed_by_untrusted_ca() {
        let (trusted_ca_pem, _tc, _tk) = ca_and_client_identity();
        let (_untrusted_ca_pem, rogue_cert_pem, rogue_key_pem) = ca_and_client_identity();
        let dir = test_support::create_tempdir();
        let ca_path = dir.path().join("trusted-ca.pem");
        let cert_path = dir.path().join("rogue-cert.pem");
        let key_path = dir.path().join("rogue-key.pem");
        std::fs::write(&ca_path, &trusted_ca_pem).expect("write ca");
        std::fs::write(&cert_path, &rogue_cert_pem).expect("write cert");
        std::fs::write(&key_path, &rogue_key_pem).expect("write key");

        let client_ca = load_private_ca(&ca_path).expect("load client ca");
        let (addr, server_cert, acceptor) = bind_mutual_server(client_ca);

        let rogue_auth = ClientAuth::from_pem_files(&cert_path, &key_path).expect("rogue auth");
        let connector = QuicConnector::with_trust_tuned_client_auth(
            QuicTrust::Pinned(server_cert),
            QuicTransportTuning::default(),
            Some(rogue_auth),
            None,
        )
        .expect("connector with rogue client cert");
        connector
            .connect_server_first(addr, "localhost")
            .expect_err("a client cert signed by an untrusted CA must be refused");
        drop(acceptor);
    }

    /// Default off: a non-mutual acceptor (no `quic client ca file`) accepts a
    /// client that presents no certificate, exactly as before mutual TLS
    /// existed. Encodes WHY: enabling the feature must not change the plain QUIC
    /// path - with neither the daemon directive nor a client cert, the handshake
    /// is byte-identical to today's.
    #[test]
    fn plain_acceptor_unchanged_without_client_auth() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor =
            QuicAcceptor::from_socket_server_first(socket, &QuicServerIdentity::Ephemeral)
                .expect("bind plain acceptor");
        let addr = acceptor.local_addr().expect("local addr");
        let server_cert = acceptor.certificate().clone().into_owned();
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            stream.write_all(b"ok").expect("write");
            stream.finish().expect("finish");
        });

        let connector = QuicConnector::with_trust_tuned_client_auth(
            QuicTrust::Pinned(server_cert),
            QuicTransportTuning::default(),
            None,
            None,
        )
        .expect("plain connector");
        let mut stream = connector
            .connect_server_first(addr, "localhost")
            .expect("the plain path must accept a client without a certificate");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).expect("read greeting");
        assert_eq!(&buf, b"ok");
        stream.close();
        server.join().expect("server thread");
    }

    /// A connected pair as the daemon and its client build it: the server
    /// opened the stream and has sent `greeting`, which the client has read.
    fn greeted_pair(greeting: &[u8]) -> (QuicStream, QuicStream) {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor =
            QuicAcceptor::from_socket_server_first(socket, &QuicServerIdentity::Ephemeral)
                .expect("bind acceptor");
        let connector = QuicConnector::new(acceptor.certificate()).expect("connector");
        greet(&acceptor, &connector, greeting)
    }

    /// Dials `acceptor` with `connector`, sends `greeting` and reads it;
    /// returns the server's and the client's stream.
    fn greet(
        acceptor: &QuicAcceptor,
        connector: &QuicConnector,
        greeting: &[u8],
    ) -> (QuicStream, QuicStream) {
        let addr = acceptor.local_addr().expect("local addr");
        thread::scope(|scope| {
            let dial = scope.spawn(|| {
                let mut client = connector
                    .connect_server_first(addr, "localhost")
                    .expect("connect");
                let mut got = vec![0u8; greeting.len()];
                client.read_exact(&mut got).expect("read greeting");
                assert_eq!(got, greeting);
                client
            });
            let mut server = acceptor.accept().expect("accept");
            server.write_all(greeting).expect("write greeting");
            (server, dial.join().expect("client thread"))
        })
    }

    /// A stream without a connection, for states that oc-rsync itself never
    /// produces but another peer can.
    fn stream_in_state(state: State) -> QuicStream {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let (udp, waker) = udp::UdpIo::new(socket, 1472).expect("udp");
        let shared = Arc::new(Shared::new());
        *shared.lock() = state;
        let hub = Arc::new(Hub::new(waker, Role::Client, udp.gso_segments()));
        QuicStream {
            io: Arc::new(Io { shared, hub }),
        }
    }

    /// Blocks until the driver has recorded how the connection ended.
    fn wait_for_terminal(stream: &QuicStream) -> Terminal {
        let shared = &stream.io.shared;
        let mut st = shared.lock();
        loop {
            if let Some(terminal) = &st.terminal {
                return terminal.clone();
            }
            st = shared.wait(st);
        }
    }

    /// A peer that dies in the middle of its stream must not look finished:
    /// the reader would take half of the data for all of it. The error is the
    /// one a reset TCP connection gives, so the exit code is the same.
    #[test]
    fn a_stream_dropped_before_its_end_reads_as_a_reset() {
        let (server, mut client) = greeted_pair(b"half");
        drop(server);
        let error = client
            .read(&mut [0u8; 1])
            .expect_err("a cut stream is not an end of file");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(
            error.raw_os_error(),
            fast_io::connection_reset().raw_os_error(),
            "the report must read like that of a TCP connection"
        );
    }

    /// The peer tells a finished connection from a cut one by the close code.
    #[test]
    fn only_a_finished_stream_closes_with_code_zero() {
        let (mut server, mut client) = greeted_pair(b"all");
        server.finish().expect("finish");
        drop(server);
        assert_eq!(client.read(&mut [0u8; 1]).expect("end of file"), 0);
        assert!(matches!(wait_for_terminal(&client), Terminal::Closed));

        let (server, client) = greeted_pair(b"half");
        drop(server);
        assert!(matches!(wait_for_terminal(&client), Terminal::Error(_)));
    }

    /// A peer closes once its data is acknowledged, not once it is read. A
    /// slow reader must still get all of it: before, everything past the
    /// high-water mark was dropped with the connection.
    #[test]
    fn a_slow_reader_gets_everything_sent_before_the_close() {
        let (mut server, mut client) = greeted_pair(b"begin");
        let sent: Vec<u8> = (0..RECV_HIGH_WATER * 2 + 7).map(|i| i as u8).collect();
        server.write_all(&sent).expect("write");
        server.finish().expect("finish");
        server.close();
        {
            let shared = &client.io.shared;
            let mut st = shared.lock();
            while !st.drained {
                st = shared.wait(st);
            }
        }
        let mut got = Vec::new();
        client.read_to_end(&mut got).expect("read to the FIN");
        assert_eq!(got.len(), sent.len(), "the tail is lost");
        assert!(got == sent, "the bytes differ");
    }

    /// A signal must end a transfer that waits for the peer, and in the same
    /// way as over TCP: the reader sees end of file, the writer a broken pipe.
    #[test]
    fn an_interrupt_ends_blocked_reads_and_writes() {
        let (_server, client) = greeted_pair(b"x");
        let mut reader = client.try_clone();
        let read = thread::spawn(move || reader.read(&mut [0u8; 1]));
        client.interrupt();
        let read = read.join().expect("reader thread");
        assert_eq!(read.expect("end of file"), 0);

        // No driver takes anything from this full buffer.
        let full = State {
            send: vec![0u8; SEND_CAP].into(),
            ..State::default()
        };
        let stream = stream_in_state(full);
        let mut writer = stream.try_clone();
        let write = thread::spawn(move || writer.write(b"x"));
        stream.interrupt();
        let error = write
            .join()
            .expect("writer thread")
            .expect_err("nobody will read it");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    /// A server that does not read and its client, with small windows. The
    /// idle timeout is off, because it hides a wait without a limit.
    fn pair_with_a_silent_reader() -> (QuicStream, QuicStream) {
        let window = 64 * 1024u32;
        let mut transport = quinn_proto::TransportConfig::default();
        transport
            .max_idle_timeout(None)
            .stream_receive_window(window.into())
            .receive_window(window.into());
        let transport = Arc::new(transport);

        let mut setup =
            QuicServerSetup::server_first(&QuicServerIdentity::Ephemeral, None).expect("setup");
        let mut config = (*setup.config).clone();
        config.transport_config(Arc::clone(&transport));
        setup.config = Arc::new(config);
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor = QuicAcceptor::from_setup(socket, &setup).expect("bind acceptor");
        let mut connector = QuicConnector::new(acceptor.certificate()).expect("connector");
        connector.config.transport_config(transport);
        greet(&acceptor, &connector, b"x")
    }

    /// Moves the clock of `client` in steps of the stall limit until its
    /// connection is given up. A step in which stream data still goes out is no
    /// stall, so more than one may pass; a thousand means there is no limit.
    fn assert_given_up(client: &QuicStream) {
        for _ in 0..1000 {
            client.io.hub.advance_clock(FINISH_STALL_LIMIT);
            if client.io.shared.lock().terminal.is_some() {
                return;
            }
        }
        panic!("the wait for a peer that does not read has no limit");
    }

    /// The peer is alive and does not read, so neither the FIN is acknowledged
    /// nor the connection lost. The end of the stream must not wait forever.
    #[test]
    fn finishing_gives_up_on_a_peer_that_does_not_read() {
        let (_server, mut client) = pair_with_a_silent_reader();
        // More than the server's driver takes without a reader.
        client
            .write_all(&vec![0u8; RECV_HIGH_WATER + 1024 * 1024])
            .expect("write");
        // What `finish` sets before it waits.
        client.io.shared.lock().send_fin = true;
        assert_given_up(&client);
        let error = client.finish().expect_err("the peer did not take the data");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    }

    /// The same for a write that blocks after the session behind it is gone.
    #[test]
    fn a_write_gives_up_once_the_stall_is_limited() {
        let (_server, mut client) = pair_with_a_silent_reader();
        client
            .write_all(&vec![0u8; RECV_HIGH_WATER + 1024 * 1024])
            .expect("write");
        client.limit_stall(FINISH_STALL_LIMIT);
        assert_given_up(&client);
        let error = client
            .write(b"x")
            .expect_err("the peer did not take the data");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
    }

    /// A client that trusts `acceptor` and offers `names` in this order.
    fn connector_offering(acceptor: &QuicAcceptor, names: &[&[u8]]) -> QuicConnector {
        let mut roots = RootCertStore::empty();
        roots
            .add(acceptor.certificate().clone())
            .expect("add certificate");
        let mut crypto = rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        crypto.alpn_protocols = names.iter().map(|name| name.to_vec()).collect();
        let crypto = QuicClientConfig::try_from(crypto).expect("QUIC client crypto");
        QuicConnector {
            config: ClientConfig::new(Arc::new(crypto)),
            handshake_limit: HANDSHAKE_LIMIT,
        }
    }

    /// A later client may offer a new protocol name first and `rsync` second.
    /// This daemon must ignore the name it does not know and serve `rsync`
    /// (RFC 7301 section 3.2), or no later version could add one.
    #[test]
    fn a_daemon_ignores_protocol_names_it_does_not_know() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor =
            QuicAcceptor::from_socket_server_first(socket, &QuicServerIdentity::Ephemeral)
                .expect("bind acceptor");
        let later = connector_offering(&acceptor, &[b"later", ALPN_RSYNC]);
        greet(&acceptor, &later, b"hello");

        let addr = acceptor.local_addr().expect("local addr");
        connector_offering(&acceptor, &[b"later"])
            .connect_server_first(addr, "localhost")
            .expect_err("without a common name there is no connection");
    }

    /// The sessions of a killed daemon go on over TCP, and nobody new gets one.
    /// The listener must do the same, and end with the last of them.
    #[test]
    fn a_stopped_acceptor_serves_only_what_it_accepted() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor =
            QuicAcceptor::from_socket_server_first(socket, &QuicServerIdentity::Ephemeral)
                .expect("bind acceptor");
        let connector = QuicConnector::new(acceptor.certificate()).expect("connector");
        let (mut server, mut client) = greet(&acceptor, &connector, b"hello");
        acceptor.stop_accepting();
        assert!(!acceptor.is_accepting());

        let addr = acceptor.local_addr().expect("local addr");
        let error = connector
            .connect_server_first(addr, "localhost")
            .expect_err("the listener has stopped");
        assert_ne!(error.kind(), io::ErrorKind::TimedOut, "{error}");

        server.write_all(b"more").expect("write");
        let mut got = [0u8; 4];
        client.read_exact(&mut got).expect("read");
        assert_eq!(&got, b"more");

        drop(server);
        drop(client);
        acceptor.accept().expect_err("every connection has ended");
    }

    /// The other half: a later daemon may prefer a new name, and this client
    /// must reach it by `rsync`.
    #[test]
    fn a_client_reaches_a_daemon_that_prefers_another_name() {
        let (certificate, chain, key) = QuicServerIdentity::Ephemeral
            .materialize()
            .expect("identity");
        let mut crypto = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("server certificate");
        crypto.alpn_protocols = vec![b"later".to_vec(), ALPN_RSYNC.to_vec()];
        let crypto = QuicServerConfig::try_from(crypto).expect("QUIC server crypto");
        let setup = QuicServerSetup {
            certificate,
            config: Arc::new(ServerConfig::with_crypto(Arc::new(crypto))),
            opens_stream: true,
            retry: RetryPolicy::default(),
        };
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor = QuicAcceptor::from_setup(socket, &setup).expect("bind acceptor");
        let connector = QuicConnector::new(acceptor.certificate()).expect("connector");
        greet(&acceptor, &connector, b"hello");
    }

    /// rsync can say nothing for longer than any idle timeout, for example
    /// while it reads a large file. The connection must be there afterwards.
    /// The clock of both ends moves by almost an hour in steps shorter than
    /// the keep-alive interval.
    #[test]
    fn a_silent_connection_stays_up() {
        let (mut server, mut client) = greeted_pair(b"x");
        let step = tuning::KEEP_ALIVE_INTERVAL * 3 / 4;
        assert!(step * 200 > tuning::IDLE_LIMIT * 3);
        for _ in 0..200 {
            client.io.hub.advance_clock(step);
            server.io.hub.advance_clock(step);
        }
        for stream in [&client, &server] {
            let terminal = stream.io.shared.lock().terminal.clone();
            assert!(terminal.is_none(), "{terminal:?}");
        }
        server.write_all(b"done").expect("write");
        let mut got = [0u8; 4];
        client.read_exact(&mut got).expect("read");
        assert_eq!(&got, b"done");
    }

    /// The idle timeout is far too long for a peer that never answers.
    #[test]
    fn a_dial_without_an_answer_ends_at_the_handshake_limit() {
        let silent = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let addr = silent.local_addr().expect("local addr");
        let limit = Duration::from_secs(7);
        let certificate = QuicServerIdentity::Ephemeral
            .materialize()
            .expect("identity")
            .0;
        let io = QuicConnector::new(&certificate)
            .expect("connector")
            .with_handshake_limit(limit)
            .dial(addr, "localhost", false)
            .expect("dial");
        io.hub.advance_clock(limit);
        assert!(
            io.shared.lock().terminal.is_some(),
            "the handshake has no limit"
        );
        let error = wait_stream(&io).expect_err("nobody answered");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// `--timeout` over QUIC: a read and a write that wait end after the limit
    /// and say so by their kind, which gives exit code 30.
    #[test]
    fn io_timeout_ends_a_waiting_read_and_write() {
        let limit = Duration::from_secs(5);
        let waiting = || State {
            io_timeout: Some(limit),
            send: vec![0u8; SEND_CAP].into(),
            ..State::default()
        };
        let mut stream = stream_in_state(waiting());
        stream
            .io
            .hub
            .facade_skips_time
            .store(true, Ordering::Relaxed);
        let error = stream.read(&mut [0u8; 1]).expect_err("nothing arrives");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(stream.io.hub.clock_ahead() <= limit);

        let error = stream.write(b"x").expect_err("nothing leaves");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// WHY: after a stop of this process the driver may run later than the reader,
    /// so what has arrived is not there yet when the reader looks at the clock.
    /// It gets half of `--timeout` more, once. Then the peer is really silent.
    #[test]
    fn a_wait_that_a_stop_made_too_long_gives_the_driver_time() {
        let limit = Duration::from_secs(6);
        let stop = Duration::from_secs(20);
        let mut stream = stream_in_state(State {
            io_timeout: Some(limit),
            ..State::default()
        });
        let hub = Arc::clone(&stream.io.hub);
        hub.facade_skips_time.store(true, Ordering::Relaxed);
        *hub.facade_oversleeps.lock().expect("clock") = stop;
        let error = stream.read(&mut [0u8; 1]).expect_err("nothing arrives");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let waited = hub.clock_ahead();
        assert!(waited > limit + stop + limit / 3, "{waited:?}");
        assert!(waited <= limit + stop + limit / 2, "{waited:?}");
    }

    /// upstream: io.c:check_timeout() takes the later of the last input and
    /// the last output. A reader must not give up while a writer goes on.
    #[test]
    fn io_timeout_counts_from_the_last_move_in_either_direction() {
        let limit = Duration::from_secs(5);
        let mut stream = stream_in_state(State {
            io_timeout: Some(limit),
            ..State::default()
        });
        let hub = Arc::clone(&stream.io.hub);
        hub.facade_skips_time.store(true, Ordering::Relaxed);
        stream.io.shared.lock().last_io = Some(hub.now() + limit * 3);
        let error = stream.read(&mut [0u8; 1]).expect_err("nothing arrives");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            hub.clock_ahead() > limit * 3,
            "the reader gave up although the writer had moved data later"
        );

        // A read or write that moves data is what sets that time.
        let before = hub.now();
        stream.write_all(b"x").expect("write");
        assert!(stream.io.shared.lock().last_io >= Some(before));
    }

    /// Whatever a client may open is memory that it can fill before it has
    /// logged in. quinn exposes the settings only through `Debug`.
    #[test]
    fn the_daemon_allows_nothing_but_its_own_stream() {
        let daemon = QuicServerSetup::server_first(&QuicServerIdentity::Ephemeral, None)
            .expect("server setup");
        let text = format!("{:?}", daemon.config);
        assert!(text.contains("max_concurrent_bidi_streams: 0,"), "{text}");
        assert!(text.contains("max_concurrent_uni_streams: 0,"), "{text}");
        assert!(
            text.contains("datagram_receive_buffer_size: None,"),
            "{text}"
        );
        assert!(text.contains("migration: false,"), "{text}");
    }

    /// Drafts of QUIC would be parsed for clients that do not exist.
    #[test]
    fn the_endpoint_speaks_only_version_one() {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let (endpoint, _udp, _waker) = bind_endpoint(socket, None).expect("endpoint");
        let text = format!("{:?}", endpoint.config());
        assert!(text.contains("supported_versions: [1],"), "{text}");
    }

    /// Code 0 does not replace the FIN: a close frame resets every open
    /// stream (RFC 9000 section 10.2).
    #[test]
    fn a_close_with_code_zero_does_not_end_a_stream() {
        let closed = || State {
            terminal: Some(Terminal::Closed),
            ..State::default()
        };
        let error = stream_in_state(closed())
            .read(&mut [0u8; 1])
            .expect_err("no FIN arrived");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);

        let finished = State {
            recv_fin: true,
            ..closed()
        };
        let read = stream_in_state(finished).read(&mut [0u8; 1]);
        assert_eq!(read.expect("the FIN arrived"), 0);

        let error = stream_in_state(closed())
            .finish()
            .expect_err("the peer did not acknowledge the FIN");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    /// A peer that stops reading has not received the data, so finishing must
    /// not report success.
    #[test]
    fn finish_fails_on_a_stopped_stream() {
        let stopped = State {
            send_stopped: true,
            ..State::default()
        };
        let error = stream_in_state(stopped)
            .finish()
            .expect_err("the peer stopped the stream");
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    /// Runs one server-first exchange against a daemon-shaped acceptor with
    /// `retry`, returning whether the server saw the connection validated by a
    /// Retry. A completed exchange proves the client followed any Retry.
    fn server_saw_retry(retry: RetryPolicy) -> bool {
        let setup = QuicServerSetup::server_first(&QuicServerIdentity::Ephemeral, None)
            .expect("server setup")
            .with_admission(retry, IncomingLimits::default());
        let socket = UdpSocket::bind("127.0.0.1:0").expect("udp bind");
        let acceptor = QuicAcceptor::from_setup(socket, &setup).expect("bind acceptor");
        let addr = acceptor.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let mut stream = acceptor.accept().expect("accept");
            stream.write_all(b"ok").expect("write");
            stream.finish().expect("finish");
            stream.retry_validated()
        });
        let connector = QuicConnector::new(setup.certificate()).expect("connector");
        let mut stream = connector
            .connect_server_first(addr, "localhost")
            .expect("connect");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).expect("read");
        assert_eq!(&buf, b"ok");
        assert!(
            !stream.retry_validated(),
            "a dialled stream never reports Retry"
        );
        stream.close();
        server.join().expect("server thread")
    }

    /// `quic retry = always` must make the server Retry every new client, and
    /// the client must follow it to a working stream; `never` must not.
    #[test]
    fn retry_policy_decides_whether_the_server_sends_retry() {
        assert!(server_saw_retry(RetryPolicy::Always));
        assert!(!server_saw_retry(RetryPolicy::Never));
        assert!(
            !server_saw_retry(RetryPolicy::default()),
            "an idle endpoint is below the under-load threshold"
        );
    }

    /// The bounded incoming limits must reach the quinn `ServerConfig`, by
    /// default and when the daemon sizes them, replacing quinn's 65536-attempt
    /// and 100 MiB defaults. quinn exposes the fields only through `Debug`.
    #[test]
    fn incoming_limits_reach_the_server_config() {
        let default = QuicServerSetup::server_first(&QuicServerIdentity::Ephemeral, None)
            .expect("server setup");
        let text = format!("{:?}", default.config);
        assert!(text.contains("max_incoming: 128,"), "{text}");
        assert!(text.contains("incoming_buffer_size: 65536,"), "{text}");
        assert!(
            text.contains("incoming_buffer_size_total: 8388608"),
            "{text}"
        );
        assert!(text.contains("retry_token_lifetime: 15s"), "{text}");

        let sized = default.with_admission(
            RetryPolicy::Always,
            IncomingLimits::for_max_connections(std::num::NonZeroUsize::new(4)),
        );
        let text = format!("{:?}", sized.config);
        assert!(text.contains("max_incoming: 4,"), "{text}");
        assert!(
            text.contains("incoming_buffer_size_total: 262144"),
            "{text}"
        );
        assert_eq!(sized.retry, RetryPolicy::Always);
    }
}
