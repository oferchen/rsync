//! High-level SSH connection establishment for the embedded transport.
//!
//! Provides `connect_and_exec` which handles the full lifecycle: DNS resolution,
//! TCP connect, authentication, channel open, and command execution. Returns
//! synchronous `Read`/`Write` handles suitable for the rsync protocol layer.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::mpsc::error::TrySendError;

use super::algorithms::{AlgorithmList, fill_default_lists, negotiable, offered};
use super::auth::authenticate;
use super::cipher;
use super::config::SshConfig;
use super::error::SshError;
use super::handler::{HostKeyOptions, SshClientHandler};
use super::link::{
    Input, InputReceiver, InputSender, LinkWaker, Refused, UnreadInput, input_queue,
};
use super::proxy::{ProxyDial, expand_proxy_tokens, spawn_proxy_command};
use super::resolve::resolve_host;
use super::sync_bridge::{ChunkPool, DEFAULT_CHANNEL_CAPACITY, drain_into};

/// SSH extended-data type for a channel's stderr stream.
///
/// `SSH_EXTENDED_DATA_STDERR` per RFC 4254 section 5.2 - the only
/// extended-data type OpenSSH and russh emit. The remote command's stderr
/// (here the peer `rsync --server`) arrives on the channel as extended data
/// tagged with this code, distinct from the multiplexed protocol stream that
/// rides ordinary `Data`.
const SSH_EXTENDED_DATA_STDERR: u32 = 1;

/// Bounded budget for the SSH goodbye phase.
///
/// After the local side drops its writer half, the remote channel must
/// signal EOF (and the bridge task that drives `russh::Channel::wait()`
/// must drain and exit) within this window. The value is chosen as a
/// compromise between two failure modes:
///
/// - **Too small**: a slow but healthy network roundtrip during shutdown
///   would surface as a spurious goodbye-phase error.
/// - **Too large**: a real deadlock (the class fixed in PR #4154 / the
///   v0.6.1 200x SSH push regression) would again present as a multi-
///   minute hang instead of a typed error.
///
/// 30 seconds is comfortably above any healthy SSH channel teardown and
/// well below the operator-visible patience threshold, so a deadlock is
/// surfaced as `SshError::GoodbyePhaseTimeout` long before it shows up
/// as a wall-clock cliff.
pub const SSH_GOODBYE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the bridge keeps the channel open after the session starts
/// shutting down (the remote sent EOF, or the local writer half was dropped)
/// to collect the remote command's `exit-status` or `exit-signal`.
///
/// OpenSSH reports the exit status after its EOF, so the bridge cannot stop
/// at EOF and still learn how the remote command ended. Half of
/// [`SSH_GOODBYE_TIMEOUT`] keeps a server that never closes the channel from
/// turning a finished transfer into a goodbye-phase timeout: the bridge gives
/// up first and the exit status is simply unknown.
const EXIT_STATUS_GRACE: Duration = Duration::from_secs(SSH_GOODBYE_TIMEOUT.as_secs() / 2);

/// How the remote command ended, as reported by the SSH server.
///
/// The embedded transport has no child process to `waitpid()`, so this is its
/// equivalent of the subprocess transport's child exit status: the
/// `exit-status` or `exit-signal` channel request (RFC 4254 section 6.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteExit {
    /// The remote command exited normally with this status.
    Status(u32),
    /// The remote command was killed by a signal.
    Signal {
        /// Whether the server reported a core dump.
        core_dumped: bool,
    },
}

/// Synchronous reader wrapping data received from the SSH channel.
///
/// Receives channel data chunks via the input queue (see [`UnreadInput`]) and
/// presents them through `std::io::Read`. Each chunk is the `Bytes` russh decoded,
/// moved across the queue without a copy; partial reads keep the unread tail
/// for the next call.
///
/// `Read` waits and serves the version exchange. The transfer reads through a
/// [`ChannelTransport`](super::ChannelTransport).
pub struct ChannelReader {
    input: InputReceiver,
    /// Unread tail of the current chunk; empty when the next read must
    /// receive a fresh chunk.
    pending: Bytes,
    /// How long `Read` waits for the server.
    read_timeout: Option<Duration>,
    /// Receives the remote command's exit report once the bridge finishes.
    exit_rx: std::sync::mpsc::Receiver<Option<RemoteExit>>,
}

impl ChannelReader {
    fn new(input: InputReceiver, exit_rx: std::sync::mpsc::Receiver<Option<RemoteExit>>) -> Self {
        Self {
            input,
            pending: Bytes::new(),
            read_timeout: None,
            exit_rx,
        }
    }
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(n) = self.try_read(buf) {
                return Ok(n);
            }
            match self.wait(true, || false, self.read_timeout) {
                Ok(true) => {}
                Ok(false) => return Err(std::io::ErrorKind::TimedOut.into()),
                Err(_) if fast_io::signal::shutdown_requested() => {
                    return Err(fast_io::signal::shutdown_error());
                }
                Err(_) => {}
            }
        }
    }
}

impl ChannelReader {
    /// Limits each wait of `Read` to `timeout`; it then fails with
    /// [`std::io::ErrorKind::TimedOut`].
    ///
    /// upstream: io.c `safe_read()` checks `--timeout` before buffered input starts.
    pub const fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    /// A handle that ends a wait of this connection from another thread.
    #[must_use]
    pub fn waker(&self) -> LinkWaker {
        self.input.waker()
    }

    /// Reads what has arrived: `None` when there is nothing yet, 0 at the end.
    pub(super) fn try_read(&mut self, buf: &mut [u8]) -> Option<usize> {
        while self.pending.is_empty() {
            match self.input.try_take() {
                Input::Packet(data) => self.pending = data,
                Input::Pending => return None,
                Input::End => return Some(0),
            }
        }
        Some(drain_into(&mut self.pending, buf))
    }

    /// Waits as [`InputReceiver::wait`] does. The unread tail counts as input.
    pub(super) fn wait(
        &self,
        input: bool,
        room: impl Fn() -> bool,
        budget: Option<Duration>,
    ) -> std::io::Result<bool> {
        if input && !self.pending.is_empty() {
            return Ok(true);
        }
        self.input.wait(input, room, budget)
    }

    /// Waits for the remote SSH channel to signal EOF within
    /// [`SSH_GOODBYE_TIMEOUT`].
    ///
    /// Intended to be called after the local writer half has been dropped
    /// (the rsync protocol stream is complete) to enforce a bounded budget
    /// on the SSH session-shutdown handshake. Any chunks that arrive
    /// during the wait are discarded, because protocol-level reads are
    /// already finished by the caller.
    ///
    /// # Returns
    ///
    /// - `Ok(())` when the underlying bridge task exits cleanly (the
    ///   sender drop is observed as the end of the input).
    /// - `Err(SshError::GoodbyePhaseTimeout)` when the budget elapses
    ///   without the bridge having exited, signalling a deadlock on the
    ///   remote channel close.
    ///
    /// # Determinism
    ///
    /// The implementation tracks elapsed time against [`Instant::now`]
    /// rather than against each single wait, so a sequence of
    /// short-lived chunks before the remote stalls still surfaces as a
    /// timeout error within the configured budget.
    ///
    /// # Errors
    ///
    /// Returns `SshError::GoodbyePhaseTimeout` when EOF does not arrive within `budget`.
    pub fn wait_for_eof_with_timeout(&mut self, budget: Duration) -> Result<(), SshError> {
        let deadline = Instant::now() + budget;
        loop {
            let now = Instant::now();
            let remaining = if now >= deadline {
                Duration::ZERO
            } else {
                deadline - now
            };
            match self.input.take(remaining) {
                Input::Packet(_) => {}
                Input::End => return Ok(()),
                Input::Pending => {
                    return Err(SshError::GoodbyePhaseTimeout { elapsed: budget });
                }
            }
        }
    }

    /// The reason when the bridge ended the connection because the server passed
    /// the limit of [`UnreadInput::KeepUpTo`]. Reads and writes then only find a
    /// closed stream.
    #[must_use]
    pub fn limit_error(&self) -> Option<std::io::Error> {
        self.input.limit_error()
    }

    /// Waits up to `budget` for the bridge to report how the remote command
    /// ended.
    ///
    /// Call after [`Self::wait_for_eof_with_timeout`]. Returns `None` when the
    /// server sent neither `exit-status` nor `exit-signal` before the channel
    /// closed or the bridge's exit-status grace period (half of
    /// [`SSH_GOODBYE_TIMEOUT`]) ran out, when the bridge thread is gone, or
    /// when `budget` elapses first. Because the bridge gives up after its grace
    /// period, a budget of [`SSH_GOODBYE_TIMEOUT`] never expires before it
    /// reports.
    ///
    /// upstream: `main.c:220` `wait_process_with_flush()` reaps the ssh child;
    /// this is the embedded transport's equivalent.
    #[must_use]
    pub fn wait_for_remote_exit(&mut self, budget: Duration) -> Option<RemoteExit> {
        self.exit_rx.recv_timeout(budget).ok().flatten()
    }
}

/// Synchronous writer forwarding data to the SSH channel.
///
/// Sends data to the async channel-forwarding task via a tokio mpsc channel.
/// `blocking_send` bridges the sync/async boundary. Each write is copied once
/// into a pooled buffer that returns to the writer's `ChunkPool` after russh
/// has packetised it, so steady-state writes do not allocate.
pub struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    pool: ChunkPool,
}

impl ChannelWriter {
    fn new(tx: tokio::sync::mpsc::Sender<Bytes>) -> Self {
        let pool = ChunkPool::new(tx.max_capacity());
        Self { tx, pool }
    }

    /// Hands `buf` to the bridge as one chunk; `None` while it takes no more.
    pub(super) fn try_write(&self, buf: &[u8]) -> std::io::Result<Option<usize>> {
        match self.tx.try_reserve() {
            Ok(permit) => {
                permit.send(self.pool.chunk(buf));
                Ok(Some(buf.len()))
            }
            Err(TrySendError::Full(())) => Ok(None),
            Err(error) => Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, error)),
        }
    }

    /// Whether [`Self::try_write`] would do something: take a chunk, or fail.
    pub(super) fn has_room(&self) -> bool {
        self.tx.capacity() > 0 || self.tx.is_closed()
    }
}

impl std::io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tx
            .blocking_send(self.pool.chunk(buf))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::BrokenPipe, e))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Makes the transfer look again when the bridge thread has ended, however it did.
struct EndOfBridge(LinkWaker);

impl Drop for EndOfBridge {
    fn drop(&mut self) {
        self.0.look_again();
    }
}

/// Connects to a remote host via embedded SSH, authenticates, and executes
/// a remote command. Returns synchronous `Read`/`Write` handles for the
/// command's stdin/stdout.
///
/// This is the main entry point for the embedded SSH transport. The caller
/// provides a fully configured `SshConfig` (with any CLI overrides applied)
/// and the remote command string. The function:
///
/// 1. Spawns a dedicated bridge thread with its own tokio runtime
/// 2. On that thread: resolves the host via DNS, establishes the SSH connection,
///    authenticates, opens a session channel, and executes the remote command
/// 3. Runs the async-to-sync bridge loop on that thread, forwarding channel
///    data to/from sync mpsc handles
/// 4. Returns synchronous `Read`/`Write` handles to the caller
///
/// The bridge thread keeps the tokio runtime alive for the entire duration
/// of the SSH session. It exits naturally when the channel closes (EOF from
/// the remote side or writer half dropped by the caller).
///
/// # Arguments
///
/// * `ssh_config` - SSH connection parameters
/// * `remote_command` - Shell command to execute on the remote host
/// * `stdin_data` - Optional data to send over stdin immediately after exec
///   (used for secluded-args delivery)
/// * `unread_input` - What to do with input that is not read yet
///
/// # Errors
///
/// Returns `SshError` for DNS resolution, connection, authentication,
/// or channel errors.
pub fn connect_and_exec(
    ssh_config: &SshConfig,
    remote_command: &str,
    stdin_data: Option<&[u8]>,
    unread_input: UnreadInput,
) -> Result<(ChannelReader, ChannelWriter), SshError> {
    let (input_tx, input_rx) = input_queue(unread_input);
    let end_of_bridge = EndOfBridge(input_tx.waker());
    let (write_tx, write_rx) = tokio::sync::mpsc::channel::<Bytes>(DEFAULT_CHANNEL_CAPACITY);
    let (setup_tx, setup_rx) = std::sync::mpsc::sync_channel::<Result<(), SshError>>(1);
    let (exit_tx, exit_rx) = std::sync::mpsc::sync_channel::<Option<RemoteExit>>(1);

    let ssh_config = ssh_config.clone();
    let remote_command = remote_command.to_owned();
    let stdin_data = stdin_data.map(<[u8]>::to_vec);

    std::thread::Builder::new()
        .name("ssh-bridge".to_owned())
        .spawn(move || {
            // Dropped behind the bridge's end of the output queue, which a blocked
            // write then finds closed.
            let _end_of_bridge = end_of_bridge;
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = setup_tx.send(Err(SshError::Io(std::io::Error::other(format!(
                        "async runtime: {e}"
                    )))));
                    return;
                }
            };

            rt.block_on(bridge_main(
                &ssh_config,
                &remote_command,
                stdin_data.as_deref(),
                input_tx,
                write_rx,
                setup_tx,
                exit_tx,
            ));
        })
        .map_err(SshError::Io)?;

    setup_rx.recv().map_err(|_| {
        SshError::Io(std::io::Error::other(
            "SSH bridge thread terminated during setup",
        ))
    })??;

    Ok((
        ChannelReader::new(input_rx, exit_rx),
        ChannelWriter::new(write_tx),
    ))
}

/// Forwards one SSH extended-data chunk to the local process stderr when it is
/// the remote command's stderr stream ([`SSH_EXTENDED_DATA_STDERR`]).
///
/// The peer `rsync --server` writes the diagnostics it does not frame into the
/// multiplexed protocol stream - notably the `--append-verify` phase-1 `failed
/// verification` warning, which upstream routes to fd2 (`log.c:610` maps
/// `FWARNING` to stderr) rather than sending a `MSG_WARNING` - to its stderr,
/// which arrives on the channel as extended data. Forwarding the stderr stream
/// verbatim mirrors the subprocess transport, whose ssh child inherits our
/// fd2 (upstream: pipe.c:68-83 `piped_child()`), so a push over the embedded transport surfaces remote warnings identically.
///
/// Returns `true` when the chunk was the stderr stream (and was written),
/// `false` for any other extended-data type, which has no rsync meaning and is
/// ignored exactly as ssh ignores it.
fn forward_remote_stderr(
    ext: u32,
    data: &[u8],
    out: &mut dyn std::io::Write,
) -> std::io::Result<bool> {
    if ext != SSH_EXTENDED_DATA_STDERR {
        return Ok(false);
    }
    out.write_all(data)?;
    out.flush()?;
    Ok(true)
}

/// Runs the full SSH lifecycle on the bridge thread: setup, then bridge loop.
///
/// Signals setup completion (or failure) via `setup_tx`, then runs the
/// bridge loop which keeps the tokio runtime alive until the channel closes,
/// and finally reports how the remote command ended through `exit_tx`.
async fn bridge_main(
    ssh_config: &SshConfig,
    remote_command: &str,
    stdin_data: Option<&[u8]>,
    input: InputSender,
    write_rx: tokio::sync::mpsc::Receiver<Bytes>,
    setup_tx: std::sync::mpsc::SyncSender<Result<(), SshError>>,
    exit_tx: std::sync::mpsc::SyncSender<Option<RemoteExit>>,
) {
    let (channel, handle, channel_id) =
        match ssh_setup(ssh_config, remote_command, stdin_data).await {
            Ok(result) => result,
            Err(e) => {
                let _ = setup_tx.send(Err(e));
                return;
            }
        };

    if setup_tx.send(Ok(())).is_err() {
        return;
    }

    let remote_exit = bridge_loop(
        channel,
        &handle,
        channel_id,
        input,
        write_rx,
        &mut std::io::stderr(),
    )
    .await;
    let _ = exit_tx.send(remote_exit);
}

/// Pumps channel traffic until the channel closes and returns how the remote
/// command ended.
///
/// Both directions run side by side. russh takes no output while the server has
/// closed its window, and reads nothing more, a new window included, once 100
/// packets wait here. So this must go on taking input while output waits. It never
/// waits for the transfer: on a pull it leaves packets to russh while the input
/// queue is full.
///
/// Remote EOF ends the protocol stream at once (`input` is dropped, so the
/// reader sees EOF exactly as before), but the loop keeps reading: OpenSSH
/// sends `exit-status` after its EOF. A dropped local writer sends our EOF and
/// likewise keeps reading. Once either side has shut down, the loop stops at
/// the close from the server or after [`EXIT_STATUS_GRACE`], whichever comes
/// first. Remote stderr (extended data) goes to `stderr` unchanged.
async fn bridge_loop(
    channel: russh::Channel<russh::client::Msg>,
    handle: &russh::client::Handle<SshClientHandler>,
    channel_id: russh::ChannelId,
    input: InputSender,
    mut write_rx: tokio::sync::mpsc::Receiver<Bytes>,
    stderr: &mut dyn std::io::Write,
) -> Option<RemoteExit> {
    let (mut incoming, outgoing) = channel.split();
    let waker = input.waker();
    // Ends with whether the session took everything.
    let sending = async move {
        while let Some(data) = write_rx.recv().await {
            waker.look_again();
            if handle.data(channel_id, data).await.is_err() {
                return false;
            }
        }
        let _ = outgoing.eof().await;
        true
    };
    tokio::pin!(sending);
    let mut input = Some(input);
    let mut writes_open = true;
    let mut remote_exit = None;
    let mut shutdown_deadline: Option<tokio::time::Instant> = None;
    loop {
        let grace_expired = async {
            match shutdown_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        let has_room = input.as_ref().is_none_or(InputSender::has_room);
        let room_again = async {
            match &input {
                Some(input) if !has_room => input.taken().await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            () = room_again => {}
            msg = incoming.wait(), if has_room => {
                match msg {
                    Some(russh::ChannelMsg::Data { data }) => {
                        match input.as_ref().map_or(Ok(()), |input| input.put(data)) {
                            Ok(()) => {}
                            Err(Refused::NoReader) => {
                                input = None;
                                start_shutdown(&mut shutdown_deadline);
                            }
                            Err(Refused::LimitPassed) => break,
                        }
                    }
                    Some(russh::ChannelMsg::ExtendedData { data, ext }) => {
                        // The remote command's stderr, not the multiplexed
                        // protocol stream. Forward it to the local process
                        // stderr in real time so a push over the embedded
                        // transport surfaces remote diagnostics identically to
                        // the subprocess transport and native ssh - see
                        // `forward_remote_stderr`.
                        let _ = forward_remote_stderr(ext, &data, stderr);
                    }
                    Some(russh::ChannelMsg::ExitStatus { exit_status }) => {
                        remote_exit = Some(RemoteExit::Status(exit_status));
                    }
                    Some(russh::ChannelMsg::ExitSignal { core_dumped, .. }) => {
                        remote_exit = Some(RemoteExit::Signal { core_dumped });
                    }
                    Some(russh::ChannelMsg::Eof) => {
                        input = None;
                        start_shutdown(&mut shutdown_deadline);
                    }
                    Some(russh::ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
            all_sent = &mut sending, if writes_open => {
                if !all_sent {
                    break;
                }
                writes_open = false;
                start_shutdown(&mut shutdown_deadline);
            }
            () = grace_expired => break,
        }
    }
    remote_exit
}

/// Arms the exit-status grace deadline on the first shutdown signal.
fn start_shutdown(deadline: &mut Option<tokio::time::Instant>) {
    deadline.get_or_insert_with(|| tokio::time::Instant::now() + EXIT_STATUS_GRACE);
}

/// SSH channel window size tuned for rsync bulk transfers.
///
/// 16 MB is large enough to keep the pipeline full across a 100 Mbps link
/// with 100 ms RTT (bandwidth-delay product = 1.25 MB), while staying well
/// below the 2 GB SSH protocol limit. Larger windows reduce flow-control
/// stalls during file-list and delta-data phases.
const SSH_WINDOW_SIZE: u32 = 16 * 1024 * 1024;

/// Maximum SSH packet payload size.
///
/// 64 KB matches OpenSSH's default `MaxPacketSize` and reduces per-packet
/// framing overhead compared to russh's default 32 KB.
const SSH_MAX_PACKET_SIZE: u32 = 64 * 1024;

/// KEX preference order for rsync transfers.
///
/// Curve25519 first for speed, then DH-G14 and DH-GEX as fallbacks for
/// legacy servers. Omits post-quantum (ML-KEM) and large DH groups (15-18)
/// which add latency without benefit for typical rsync use cases.
/// upstream: OpenSSH 9.x defaults to curve25519-sha256 first.
const FAST_KEX_ORDER: &[russh::kex::Name] = &[
    russh::kex::CURVE25519,
    russh::kex::CURVE25519_PRE_RFC_8731,
    russh::kex::DH_G14_SHA256,
    russh::kex::DH_GEX_SHA256,
    russh::kex::EXTENSION_SUPPORT_AS_CLIENT,
    russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
];

/// Builds a `russh::client::Config` tuned for rsync transfers.
///
/// Key optimizations over `Config::default()`:
///
/// - **`nodelay: true`** - disables Nagle's algorithm so SSH handshake
///   roundtrips (KEX, auth, channel open, exec) are not delayed by TCP
///   coalescing. Upstream OpenSSH sets `TCP_NODELAY` by default.
/// - **Curve25519 KEX first** - prefers the fast `curve25519-sha256` key
///   exchange over the post-quantum `mlkem768x25519-sha256` hybrid,
///   avoiding the extra CPU and bandwidth cost of ML-KEM encapsulation
///   when post-quantum security is not required.
/// - **Hardware-aware cipher selection** - applies the preference list
///   from `SshConfig.ciphers` (or the hardware-detected defaults from
///   `cipher::default_ciphers()`) to prefer AES-GCM on CPUs with AES-NI
///   and ChaCha20-Poly1305 on others.
/// - **Larger window and packet sizes** - reduces flow-control stalls
///   and per-packet framing overhead for bulk data transfer.
/// - **Keepalive forwarding** - propagates the user-configured keepalive
///   interval and max count from `SshConfig`.
///
/// An ssh_config `Ciphers`, `MACs`, `KexAlgorithms` or `HostKeyAlgorithms`
/// list is composed against the defaults above and fails the connection
/// when nothing in it can be negotiated; `RekeyLimit` replaces russh's
/// re-key bounds. Host-key algorithms are reordered by known_hosts later,
/// in [`ssh_setup`].
fn build_client_config(ssh_config: &SshConfig) -> Result<russh::client::Config, SshError> {
    let defaults = russh::Preferred::DEFAULT;
    // An explicit cipher list replaces the ssh_config spec outright.
    let [cipher_fill, mac_fill, kex_fill] = fill_default_lists([
        ssh_config
            .cipher_spec
            .as_deref()
            .filter(|_| ssh_config.ciphers.is_none()),
        ssh_config.mac_spec.as_deref(),
        ssh_config.kex_spec.as_deref(),
    ]);
    let (kex_base, kex_extensions) = FAST_KEX_ORDER.split_at(FAST_KEX_ORDER.len() - 2);
    let kex = match offered(AlgorithmList::Kex, kex_fill, &joined(kex_base), |name| {
        russh::kex::Name::try_from(name).ok()
    })? {
        None => Cow::Borrowed(FAST_KEX_ORDER),
        Some(mut names) => {
            // The client always advertises these two markers after its
            // own list (openssh/kex.c:103-108).
            names.extend_from_slice(kex_extensions);
            Cow::Owned(names)
        }
    };
    // Cipher preference: the explicit list wins, then an ssh_config spec,
    // then the hardware-detected defaults.
    let cipher_list = match &ssh_config.ciphers {
        Some(names) => resolve_cipher_names(names),
        None => offered(
            AlgorithmList::Ciphers,
            cipher_fill,
            &cipher::default_ciphers().join(","),
            |name| russh::cipher::Name::try_from(name).ok(),
        )?
        .unwrap_or_else(|| resolve_cipher_names(&cipher::default_ciphers())),
    };
    let mac = offered(
        AlgorithmList::Macs,
        mac_fill,
        &joined(&defaults.mac),
        |name| russh::mac::Name::try_from(name).ok(),
    )?
    .map_or_else(|| defaults.mac.clone(), Cow::Owned);
    let key = match ssh_config.host_key_spec.as_deref() {
        None => defaults.key.clone(),
        Some(spec) => {
            let base = defaults
                .key
                .iter()
                .map(russh::keys::Algorithm::as_str)
                .collect::<Vec<_>>()
                .join(",");
            Cow::Owned(negotiable(AlgorithmList::HostKey, spec, &base, |name| {
                russh::keys::Algorithm::new(name)
                    .ok()
                    .filter(|alg| defaults.key.contains(alg))
            })?)
        }
    };
    let preferred = russh::Preferred {
        kex,
        cipher: Cow::Owned(cipher_list),
        mac,
        key,
        ..defaults
    };

    Ok(russh::client::Config {
        // Disable Nagle's algorithm for low-latency handshake roundtrips.
        // upstream: OpenSSH sets TCP_NODELAY unconditionally (sshconnect.c).
        nodelay: true,
        window_size: SSH_WINDOW_SIZE,
        maximum_packet_size: SSH_MAX_PACKET_SIZE,
        preferred,
        keepalive_interval: ssh_config.keepalive_interval,
        keepalive_max: ssh_config.keepalive_max_count as usize,
        limits: rekey_limits(ssh_config.rekey_limit, ssh_config.rekey_interval),
        ..Default::default()
    })
}
/// Joins russh algorithm names into an OpenSSH comma list.
fn joined<T: AsRef<str>>(names: &[T]) -> String {
    names
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(",")
}
/// The time limit that stands for "no time-based re-key": tokio's own
/// ceiling for a sleep (`tokio::time::sleep` clamps to 30 years), so neither
/// russh's elapsed-time comparison nor its re-key timer can overflow.
const NO_REKEY_INTERVAL: Duration = Duration::from_hours(262800);

/// Maps `RekeyLimit` onto russh's re-key bounds.
///
/// A byte limit of `0` (`default`) or one russh cannot hold keeps russh's
/// 1 GiB ceiling, the largest it accepts (`russh::Limits::new`); upstream's
/// cipher-derived limit is higher (openssh/packet.c:1033-1043), a documented
/// deviation. Upstream re-keys on time only when an interval above `0` is set
/// (openssh/packet.c:1075-1076), so an absent or zero interval means
/// [`NO_REKEY_INTERVAL`] rather than russh's own hourly default.
fn rekey_limits(limit: Option<i64>, interval: Option<u32>) -> russh::Limits {
    let defaults = russh::Limits::default();
    let bytes = limit
        .and_then(|bytes| usize::try_from(bytes).ok())
        .filter(|&bytes| bytes != 0)
        .map_or(defaults.rekey_write_limit, |bytes| {
            bytes.min(defaults.rekey_write_limit)
        });
    let time = match interval {
        None | Some(0) => NO_REKEY_INTERVAL,
        Some(secs) => Duration::from_secs(u64::from(secs)),
    };
    russh::Limits::new(bytes, bytes, time)
}

/// Maps cipher name strings to `russh::cipher::Name` constants.
///
/// Unknown names are silently dropped - russh would reject them during
/// negotiation anyway. If all names are unknown, falls back to russh's
/// built-in cipher order.
fn resolve_cipher_names(names: &[String]) -> Vec<russh::cipher::Name> {
    let mut resolved: Vec<russh::cipher::Name> = names
        .iter()
        .filter_map(|name| match name.as_str() {
            "chacha20-poly1305@openssh.com" => Some(russh::cipher::CHACHA20_POLY1305),
            "aes128-gcm@openssh.com" => Some(russh::cipher::AES_128_GCM),
            "aes256-gcm@openssh.com" => Some(russh::cipher::AES_256_GCM),
            "aes128-ctr" => Some(russh::cipher::AES_128_CTR),
            "aes192-ctr" => Some(russh::cipher::AES_192_CTR),
            "aes256-ctr" => Some(russh::cipher::AES_256_CTR),
            _ => None,
        })
        .collect();

    if resolved.is_empty() {
        // Fallback to russh defaults if all names were unrecognized.
        resolved = russh::Preferred::DEFAULT.cipher.to_vec();
    }
    resolved
}

/// Resolves the host-key verification inputs from an [`SshConfig`].
///
/// The check order is the `UserKnownHostsFile` list followed by the
/// `GlobalKnownHostsFile` list; when no `UserKnownHostsFile` was configured
/// the single default file stands in for the user list. New keys are learned
/// into the first user file (or the default), unless `UserKnownHostsFile none`
/// disabled the user list, which disables learning too. `resolved_ip` is the
/// dialled server address, consulted as a second identity only when
/// `CheckHostIP` is enabled.
fn build_host_key_options(cfg: &SshConfig, resolved_ip: Option<String>) -> HostKeyOptions {
    // `HostKeyAlias` replaces the hostname for lookup and storage.
    let lookup_name = cfg
        .host_key_alias
        .clone()
        .unwrap_or_else(|| cfg.host.clone());

    let global = cfg
        .global_known_hosts_files
        .iter()
        .cloned()
        .map(Some)
        .collect::<Vec<Option<PathBuf>>>();

    let (check_sources, learn_target) = if let Some(user) = &cfg.user_known_hosts_files {
        let mut sources: Vec<Option<PathBuf>> = user.iter().cloned().map(Some).collect();
        sources.extend(global);
        // Learn into the first user file, or disable learning when the
        // user list is empty (an explicit `none`).
        let learn = user.first().map(|first| Some(first.clone()));
        (sources, learn)
    } else {
        let mut sources = vec![cfg.known_hosts_file.clone()];
        sources.extend(global);
        (sources, Some(cfg.known_hosts_file.clone()))
    };

    HostKeyOptions {
        strict_host_key_checking: cfg.strict_host_key_checking,
        check_sources,
        learn_target,
        hash_known_hosts: cfg.hash_known_hosts,
        lookup_name,
        host: cfg.host.clone(),
        port: cfg.port,
        server_ip: if cfg.check_host_ip { resolved_ip } else { None },
        revoked_host_keys: cfg.revoked_host_keys.clone(),
    }
}

/// The peer upstream names for a connection that is not a socket, such as a
/// `ProxyCommand` pipe (openssh/packet.c:528-529).
const PROXY_REMOTE_ID: &str = "UNKNOWN port 65535";

/// `ETIMEDOUT`, the errno upstream's `timeout_connect()` reports when the
/// `ConnectTimeout` deadline passes (openssh/misc.c:378 `waitfd()`).
const ETIMEDOUT: Option<i32> = if cfg!(any(target_os = "linux", target_os = "android")) {
    Some(110)
} else if cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)) {
    Some(60)
} else if cfg!(windows) {
    // WSAETIMEDOUT
    Some(10060)
} else {
    None
};

/// The error a dial that outlived its deadline reports.
fn connect_timed_out() -> std::io::Error {
    ETIMEDOUT.map_or_else(
        || std::io::Error::from(std::io::ErrorKind::TimedOut),
        std::io::Error::from_raw_os_error,
    )
}

/// Opens the TCP connection, reporting a failure the way upstream's
/// `ssh_connect_direct()` does (openssh/sshconnect.c:525-526).
async fn dial(
    host: &str,
    addr: std::net::SocketAddr,
    deadline: tokio::time::Instant,
    nodelay: bool,
) -> Result<tokio::net::TcpStream, SshError> {
    let stream = tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(addr))
        .await
        .unwrap_or_else(|_| Err(connect_timed_out()))
        .map_err(|error| SshError::ConnectFailed {
            host: host.to_owned(),
            port: addr.port(),
            reason: logging::upstream_strerror(&error),
        })?;
    // russh's own `connect` applies the same option before the handshake.
    if nodelay && let Err(error) = stream.set_nodelay(true) {
        logging::debug_log!(Io, 1, "set_nodelay() failed: {}", error);
    }
    Ok(stream)
}

/// Runs the SSH handshake under the rest of the `ConnectTimeout` budget,
/// reporting a stalled or closed peer the way upstream's packet layer does.
///
/// Upstream bounds only the banner wait (openssh/kex.c:1296-1306); the
/// deadline here also covers key exchange, so any expiry reads as the
/// banner timeout.
async fn handshake(
    deadline: tokio::time::Instant,
    remote: &str,
    connect: impl std::future::Future<
        Output = Result<russh::client::Handle<SshClientHandler>, SshError>,
    >,
) -> Result<russh::client::Handle<SshClientHandler>, SshError> {
    match tokio::time::timeout_at(deadline, connect).await {
        Err(_) => Err(SshError::BannerTimeout {
            remote: remote.to_owned(),
        }),
        Ok(Err(SshError::Connect(russh::Error::Disconnect))) => Err(SshError::ConnectionClosed {
            remote: remote.to_owned(),
        }),
        Ok(result) => result,
    }
}

/// Performs SSH connection setup: DNS resolution, connect, auth, channel
/// open, exec, and optional initial stdin data delivery.
async fn ssh_setup(
    ssh_config: &SshConfig,
    remote_command: &str,
    stdin_data: Option<&[u8]>,
) -> Result<
    (
        russh::Channel<russh::client::Msg>,
        russh::client::Handle<SshClientHandler>,
        russh::ChannelId,
    ),
    SshError,
> {
    let mut client_config = build_client_config(ssh_config)?;
    // upstream prefers the host-key types known_hosts records unless the
    // user gave an explicit list (openssh/sshconnect2.c:233-251).
    if ssh_config
        .host_key_spec
        .as_deref()
        .is_none_or(|spec| spec.starts_with(['+', '-']))
    {
        client_config.preferred.key = Cow::Owned(
            build_host_key_options(ssh_config, None)
                .order_host_key_algorithms(&client_config.preferred.key),
        );
    }
    let client_config = Arc::new(client_config);

    // Direct dial versus a `ProxyCommand`/`ProxyJump` stream is the single
    // point the connect path branches on; everything after the handle is
    // identical. upstream makes the same split at openssh/sshconnect.c:1300
    // `ssh_connect` (direct) versus :222 `ssh_proxy_connect`. The handler is
    // built per branch because `CheckHostIP` needs the resolved server IP,
    // which only the direct dial has - upstream also skips the IP check when
    // connecting through a proxy (openssh/sshconnect.c:1447-1452).
    let mut handle = match ProxyDial::from_config(ssh_config)? {
        ProxyDial::Direct => {
            let addrs =
                resolve_host(&ssh_config.host, ssh_config.port, ssh_config.ip_preference).await?;
            let addr = addrs
                .into_iter()
                .next()
                .ok_or_else(|| SshError::DnsResolution {
                    host: ssh_config.host.clone(),
                    preference: "any".to_owned(),
                })?;
            let handler = SshClientHandler::with_options(build_host_key_options(
                ssh_config,
                Some(addr.ip().to_string()),
            ));
            // One `ConnectTimeout` budget covers the dial and the banner,
            // as upstream's `timeout_ms` does (openssh/sshconnect.c:503-505,
            // :1607).
            let deadline = tokio::time::Instant::now() + ssh_config.connect_timeout;
            let stream = dial(&ssh_config.host, addr, deadline, client_config.nodelay).await?;
            let remote = format!("{} port {}", addr.ip(), addr.port());
            handshake(
                deadline,
                &remote,
                russh::client::connect_stream(client_config, stream, handler),
            )
            .await?
        }
        ProxyDial::Command(template) => {
            let handler = SshClientHandler::with_options(build_host_key_options(ssh_config, None));
            // Expand the dial-time token set (`%h %k %n %p %r`) against the
            // final target, then run the command and speak SSH over its
            // stdio (russh `connect_stream`), mirroring upstream's
            // `ssh_proxy_connect` (openssh/sshconnect.c:89-107). The typed
            // alias falls back to the connect host when no ssh_config load
            // recorded one - exact, because without a load no `Hostname`
            // rewrite can have happened.
            let command = expand_proxy_tokens(
                &template,
                &ssh_config.host,
                ssh_config.host_alias.as_deref().unwrap_or(&ssh_config.host),
                ssh_config.host_key_alias.as_deref(),
                ssh_config.port,
                ssh_config.username.as_deref(),
            )?;
            let stream = spawn_proxy_command(&command)?;
            let deadline = tokio::time::Instant::now() + ssh_config.connect_timeout;
            handshake(
                deadline,
                PROXY_REMOTE_ID,
                russh::client::connect_stream(client_config, stream, handler),
            )
            .await?
        }
    };

    authenticate(&mut handle, ssh_config).await?;

    let channel = handle
        .channel_open_session()
        .await
        .map_err(SshError::Connect)?;

    channel
        .exec(true, remote_command)
        .await
        .map_err(SshError::Connect)?;

    let channel_id = channel.id();

    if let Some(data) = stdin_data {
        handle.data(channel_id, data.to_vec()).await.map_err(|_| {
            SshError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "channel closed during initial stdin delivery",
            ))
        })?;
    }

    Ok((channel, handle, channel_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// The bridge's end of the queue, and a reader whose bridge never reports an
    /// exit, for the stream-only tests.
    fn queue_and_reader() -> (InputSender, ChannelReader) {
        let (sender, receiver) = input_queue(UnreadInput::Wait);
        let reader = ChannelReader::new(receiver, std::sync::mpsc::sync_channel(1).1);
        (sender, reader)
    }

    /// The remote command's stderr stream (`SSH_EXTENDED_DATA_STDERR`) must be
    /// forwarded to the local stderr verbatim: this is the byte the embedded
    /// (russh) push transport dropped, so upstream's `--append-verify` phase-1
    /// `failed verification` warning never reached the operator while the
    /// subprocess ssh transport surfaced it (`log.c:610` routes `FWARNING` to
    /// fd2). Pins that parity at the routing boundary that carries the warning.
    #[test]
    fn forward_remote_stderr_writes_stderr_stream_verbatim() {
        let warning =
            b"WARNING: payload.bin failed verification -- update retained (will try again).\n";
        let mut sink = Vec::new();
        let wrote = forward_remote_stderr(SSH_EXTENDED_DATA_STDERR, warning, &mut sink).unwrap();
        assert!(wrote, "the stderr stream must be forwarded");
        assert_eq!(
            sink, warning,
            "remote stderr bytes must be forwarded unescaped and unaltered"
        );
    }

    /// Non-stderr extended-data types carry no rsync diagnostic; forwarding them
    /// to the operator's error stream would inject unrelated bytes, so they are
    /// ignored exactly as ssh ignores them. Guards against a fix that forwards
    /// every extended-data type indiscriminately.
    #[test]
    fn forward_remote_stderr_ignores_non_stderr_types() {
        let mut sink = Vec::new();
        let wrote =
            forward_remote_stderr(SSH_EXTENDED_DATA_STDERR + 1, b"junk", &mut sink).unwrap();
        assert!(
            !wrote,
            "a non-stderr extended-data type must not be forwarded"
        );
        assert!(
            sink.is_empty(),
            "nothing must be written for non-stderr types"
        );
    }

    #[test]
    fn channel_reader_eof_on_closed_channel() {
        let (sender, mut reader) = queue_and_reader();
        drop(sender);
        let mut buf = [0u8; 64];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn channel_reader_reads_full_chunk() {
        let (tx, mut reader) = queue_and_reader();
        tx.put(Bytes::from_static(b"hello")).unwrap();
        drop(tx);

        let mut buf = [0u8; 64];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
    }

    #[test]
    fn channel_reader_partial_read_buffers_remainder() {
        let (tx, mut reader) = queue_and_reader();
        tx.put(Bytes::from_static(b"hello world")).unwrap();
        drop(tx);

        let mut buf = [0u8; 5];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf[..n], b"hello");

        let mut buf2 = [0u8; 64];
        let n2 = reader.read(&mut buf2).unwrap();
        assert_eq!(&buf2[..n2], b" world");
    }

    /// A held-open bridge sender (the deadlock surface guarded by
    /// `SSH_GOODBYE_TIMEOUT`) surfaces as `GoodbyePhaseTimeout` within
    /// the configured budget, not as an unbounded hang.
    ///
    /// The budget is intentionally tiny (50 ms) so the test stays fast,
    /// and the upper bound is generous (2 s) so it stays deterministic on
    /// loaded CI runners. Using the budget as an upper bound rather than
    /// requiring wall-clock equality keeps the test from flaking under
    /// scheduling jitter.
    #[test]
    fn wait_for_eof_times_out_when_bridge_stalls() {
        let (tx, mut reader) = queue_and_reader();

        let budget = Duration::from_millis(50);
        let start = Instant::now();
        let result = reader.wait_for_eof_with_timeout(budget);
        let elapsed = start.elapsed();

        // Keep the sender alive past the call so the receiver can never
        // observe a Disconnected error - this is the simulated deadlock.
        drop(tx);

        match result {
            Err(SshError::GoodbyePhaseTimeout { elapsed: reported }) => {
                assert_eq!(reported, budget);
            }
            other => panic!("expected GoodbyePhaseTimeout, got {other:?}"),
        }

        assert!(
            elapsed >= budget,
            "returned before budget elapsed: {elapsed:?} < {budget:?}",
        );
    }

    /// Dropping the bridge sender models the healthy goodbye-phase path:
    /// the russh bridge task exits, the sender is dropped, and the
    /// receiver observes channel disconnect. The bounded wait helper
    /// must return `Ok(())` promptly.
    #[test]
    fn wait_for_eof_returns_ok_on_clean_drop() {
        let (tx, mut reader) = queue_and_reader();
        drop(tx);

        // An hour-long budget: waiting it out instead of returning on the
        // disconnect would hang the test.
        let result = reader.wait_for_eof_with_timeout(Duration::from_secs(3600));

        assert!(result.is_ok(), "expected Ok, got {result:?}");
    }

    /// Chunks delivered before the remote stalls are discarded - the
    /// helper is only concerned with bounding the wait for channel
    /// disconnect, not with surfacing late protocol data. A budget that
    /// outlives the in-flight chunks still trips the timeout because the
    /// sender is never dropped.
    #[test]
    fn wait_for_eof_drains_pending_chunks_then_times_out() {
        let (tx, mut reader) = queue_and_reader();
        tx.put(Bytes::from_static(b"stale")).unwrap();
        tx.put(Bytes::from_static(b"goodbye-bytes")).unwrap();

        let budget = Duration::from_millis(75);
        let result = reader.wait_for_eof_with_timeout(budget);
        drop(tx);

        assert!(matches!(result, Err(SshError::GoodbyePhaseTimeout { .. })));
    }

    #[test]
    fn channel_writer_broken_pipe_on_closed_receiver() {
        // Create the channel outside any runtime - ChannelWriter::write uses
        // blocking_send which cannot be called from within a tokio runtime.
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(1);
        drop(rx);

        let mut writer = ChannelWriter::new(tx);
        let result = std::io::Write::write(&mut writer, b"data");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// Each write ships as its own chunk, byte-exact and in order, and once
    /// russh drops a chunk the next write reuses its buffer rather than
    /// allocating a fresh one per write.
    #[test]
    fn channel_writer_ships_writes_in_order_and_recycles_buffers() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        let mut writer = ChannelWriter::new(tx);

        std::io::Write::write_all(&mut writer, b"first").unwrap();
        std::io::Write::write_all(&mut writer, b"second").unwrap();
        let first = rx.blocking_recv().unwrap();
        let second = rx.blocking_recv().unwrap();
        assert_eq!(&first[..], b"first");
        assert_eq!(&second[..], b"second");
        let first_ptr = first.as_ptr();
        drop(first);

        // Observe the pool itself: comparing the next chunk's address alone
        // would also pass if the allocator happened to hand back the same
        // freed block.
        let parked = writer.pool.take();
        assert_eq!(
            parked.as_ptr(),
            first_ptr,
            "dropped chunk must return to the pool"
        );
        assert!(
            parked.is_empty(),
            "a recycled buffer carries no stale bytes"
        );
        drop(writer.pool.wrap(parked));

        std::io::Write::write_all(&mut writer, b"third").unwrap();
        let third = rx.blocking_recv().unwrap();
        assert_eq!(&third[..], b"third");
        assert_eq!(third.as_ptr(), first_ptr, "the next write reuses it");
        assert_eq!(&second[..], b"second", "a live chunk must stay intact");
    }

    // Tests for optimized client config construction.

    #[test]
    fn build_client_config_enables_nodelay() {
        let ssh_config = SshConfig::default();
        let config = build_client_config(&ssh_config).expect("config builds");
        assert!(config.nodelay, "TCP_NODELAY must be enabled");
    }

    #[test]
    fn build_client_config_uses_tuned_window_size() {
        let ssh_config = SshConfig::default();
        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(config.window_size, SSH_WINDOW_SIZE);
        assert!(
            config.window_size > 2_097_152,
            "window should exceed the 2 MB default"
        );
    }

    #[test]
    fn build_client_config_uses_tuned_packet_size() {
        let ssh_config = SshConfig::default();
        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(config.maximum_packet_size, SSH_MAX_PACKET_SIZE);
    }

    #[test]
    fn build_client_config_prefers_curve25519_kex() {
        let ssh_config = SshConfig::default();
        let config = build_client_config(&ssh_config).expect("config builds");
        let kex_names: Vec<&str> = config
            .preferred
            .kex
            .iter()
            .map(std::convert::AsRef::as_ref)
            .collect();
        assert_eq!(
            kex_names[0], "curve25519-sha256",
            "curve25519-sha256 must be first KEX preference"
        );
    }

    #[test]
    fn build_client_config_excludes_post_quantum_kex() {
        let ssh_config = SshConfig::default();
        let config = build_client_config(&ssh_config).expect("config builds");
        assert!(
            !config
                .preferred
                .kex
                .iter()
                .any(|name| name.as_ref() == "mlkem768x25519-sha256"),
            "post-quantum KEX should not be in the fast-path preference list"
        );
    }

    #[test]
    fn build_client_config_forwards_keepalive() {
        let ssh_config = SshConfig {
            keepalive_interval: Some(Duration::from_secs(15)),
            keepalive_max_count: 5,
            ..SshConfig::default()
        };

        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(config.keepalive_interval, Some(Duration::from_secs(15)));
        assert_eq!(config.keepalive_max, 5);
    }

    #[test]
    fn build_client_config_no_keepalive_when_disabled() {
        let ssh_config = SshConfig {
            keepalive_interval: None,
            ..SshConfig::default()
        };

        let config = build_client_config(&ssh_config).expect("config builds");
        assert!(config.keepalive_interval.is_none());
    }

    #[test]
    fn build_client_config_applies_user_ciphers() {
        let ssh_config = SshConfig {
            ciphers: Some(vec![
                "aes256-gcm@openssh.com".to_owned(),
                "chacha20-poly1305@openssh.com".to_owned(),
            ]),
            ..SshConfig::default()
        };

        let config = build_client_config(&ssh_config).expect("config builds");
        let cipher_names: Vec<&str> = config
            .preferred
            .cipher
            .iter()
            .map(std::convert::AsRef::as_ref)
            .collect();
        assert_eq!(cipher_names.len(), 2);
        assert_eq!(cipher_names[0], "aes256-gcm@openssh.com");
        assert_eq!(cipher_names[1], "chacha20-poly1305@openssh.com");
    }

    #[test]
    fn build_client_config_uses_hardware_detected_ciphers_by_default() {
        let ssh_config = SshConfig::default();
        let config = build_client_config(&ssh_config).expect("config builds");
        let cipher_names: Vec<&str> = config
            .preferred
            .cipher
            .iter()
            .map(std::convert::AsRef::as_ref)
            .collect();

        // Should contain the three ciphers from cipher::default_ciphers().
        assert_eq!(cipher_names.len(), 3);
        assert!(cipher_names.contains(&"chacha20-poly1305@openssh.com"));
        assert!(cipher_names.contains(&"aes128-gcm@openssh.com"));
        assert!(cipher_names.contains(&"aes256-gcm@openssh.com"));
    }

    fn names<T: AsRef<str>>(list: &[T]) -> Vec<&str> {
        list.iter().map(AsRef::as_ref).collect()
    }

    /// An ssh_config list composes against the transport's own defaults:
    /// `+` appends to them, `-` removes from them and a bare list replaces
    /// them, and the key exchange keeps its two client markers last
    /// (openssh/kex.c:103-108).
    #[test]
    fn build_client_config_composes_ssh_config_lists() {
        let ssh_config = SshConfig {
            cipher_spec: Some("aes256-ctr,aes128-ctr".to_owned()),
            mac_spec: Some("-hmac-sha2-512*".to_owned()),
            kex_spec: Some("+ecdh-sha2-nistp256".to_owned()),
            host_key_spec: Some("ssh-ed25519".to_owned()),
            ..SshConfig::default()
        };
        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(
            names(&config.preferred.cipher),
            ["aes256-ctr", "aes128-ctr"]
        );
        assert_eq!(
            names(&config.preferred.mac),
            ["hmac-sha2-256-etm@openssh.com", "hmac-sha2-256"]
        );
        let kex = names(&config.preferred.kex);
        assert_eq!(
            kex,
            [
                "curve25519-sha256",
                "curve25519-sha256@libssh.org",
                "diffie-hellman-group14-sha256",
                "diffie-hellman-group-exchange-sha256",
                "ecdh-sha2-nistp256",
                "ext-info-c",
                "kex-strict-c-v00@openssh.com",
            ]
        );
        assert_eq!(
            config.preferred.key.as_ref(),
            [russh::keys::Algorithm::Ed25519]
        );
    }

    /// Names OpenSSH knows but the transport cannot negotiate are left
    /// out; a list with nothing left fails the connection instead of
    /// sending an empty proposal.
    #[test]
    fn build_client_config_drops_unsupported_names_and_refuses_an_empty_list() {
        let ssh_config = SshConfig {
            mac_spec: Some("umac-64@openssh.com,hmac-sha1".to_owned()),
            host_key_spec: Some("ssh-ed25519*".to_owned()),
            ..SshConfig::default()
        };
        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(names(&config.preferred.mac), ["hmac-sha1"]);
        assert_eq!(
            config.preferred.key.as_ref(),
            [russh::keys::Algorithm::Ed25519]
        );

        let ssh_config = SshConfig {
            kex_spec: Some("sntrup761x25519-sha512".to_owned()),
            ..SshConfig::default()
        };
        let err = build_client_config(&ssh_config).expect_err("nothing negotiable");
        assert_eq!(
            err.to_string(),
            "KexAlgorithms 'sntrup761x25519-sha512': no algorithm the embedded ssh transport supports"
        );
        let ssh_config = SshConfig {
            host_key_spec: Some("!ssh-rsa".to_owned()),
            ..SshConfig::default()
        };
        let err = build_client_config(&ssh_config).expect_err("negated pattern");
        assert_eq!(
            err.to_string(),
            "ssh_kex2: kex_assemble_namelist: invalid argument"
        );
    }

    /// A `Ciphers` list that fails to assemble falls back to the
    /// transport's ciphers, and a later `MACs` list is offered as written,
    /// unassembled (openssh/readconf.c:2794, :2987-2997, openssh/kex.c:117-124);
    /// a `+` list offered as written names no MAC, so it is refused.
    #[test]
    fn a_failed_cipher_assembly_falls_back_and_leaves_later_lists_as_written() {
        let _ = drained_warnings();
        let config = build_client_config(&SshConfig {
            cipher_spec: Some("^aes128-ctr,,!aes256-ctr".to_owned()),
            mac_spec: Some("hmac-sha2-256".to_owned()),
            kex_spec: Some("curve25519-sha256".to_owned()),
            ..SshConfig::default()
        })
        .expect("a failed assembly is not fatal");
        assert_eq!(
            config.preferred.cipher.as_ref(),
            resolve_cipher_names(&cipher::default_ciphers())
        );
        assert_eq!(config.preferred.mac.as_ref(), [russh::mac::HMAC_SHA256]);
        assert_eq!(config.preferred.kex.first(), Some(&russh::kex::CURVE25519));
        assert_eq!(
            drained_warnings(),
            ["fill_default_options: ciphers: invalid argument"]
        );

        let err = build_client_config(&SshConfig {
            cipher_spec: Some("^aes128-ctr,,!aes256-ctr".to_owned()),
            mac_spec: Some("+hmac-sha1".to_owned()),
            ..SshConfig::default()
        })
        .expect_err("the unassembled list names nothing");
        assert_eq!(
            err.to_string(),
            "MACs '+hmac-sha1': no algorithm the embedded ssh transport supports"
        );
    }

    /// The warnings this thread emitted since the last drain.
    fn drained_warnings() -> Vec<String> {
        logging::drain_events()
            .into_iter()
            .filter_map(|event| match event {
                logging::DiagnosticEvent::Info {
                    code: logging::LogCode::Warning,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    /// A `-` list removes from the transport's own hardware-tuned cipher
    /// order, whichever order this CPU gets (user decision 2026-11-04).
    #[test]
    fn a_minus_list_removes_from_the_tuned_cipher_order() {
        let ssh_config = SshConfig {
            cipher_spec: Some("-aes128-gcm@openssh.com".to_owned()),
            ..SshConfig::default()
        };
        let config = build_client_config(&ssh_config).expect("config builds");
        let expected: Vec<String> = cipher::default_ciphers()
            .into_iter()
            .filter(|name| name != "aes128-gcm@openssh.com")
            .collect();
        assert_eq!(names(&config.preferred.cipher), expected);
    }

    /// A mixed list keeps the names the transport negotiates and warns once
    /// per name it drops (user decision 2026-11-04).
    #[test]
    fn a_mixed_mac_list_keeps_working_and_warns_per_dropped_name() {
        let _ = drained_warnings();
        let ssh_config = SshConfig {
            mac_spec: Some("umac-64@openssh.com,hmac-sha2-256,umac-128-etm@openssh.com".to_owned()),
            ..SshConfig::default()
        };
        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(names(&config.preferred.mac), ["hmac-sha2-256"]);
        assert_eq!(
            drained_warnings(),
            [
                "MACs: dropping umac-64@openssh.com, which the embedded ssh transport cannot negotiate",
                "MACs: dropping umac-128-etm@openssh.com, which the embedded ssh transport cannot negotiate",
            ]
        );
    }

    /// The explicit cipher list outranks an ssh_config `Ciphers` line.
    #[test]
    fn build_client_config_explicit_ciphers_beat_the_config_spec() {
        let ssh_config = SshConfig {
            ciphers: Some(vec!["aes128-ctr".to_owned()]),
            cipher_spec: Some("aes256-ctr".to_owned()),
            ..SshConfig::default()
        };
        let config = build_client_config(&ssh_config).expect("config builds");
        assert_eq!(names(&config.preferred.cipher), ["aes128-ctr"]);
    }

    /// `RekeyLimit` onto russh's bounds: a size is capped at russh's 1 GiB
    /// ceiling and `0` keeps the ceiling; an absent or zero interval turns
    /// time-based re-keying off, as upstream has none by default.
    #[test]
    fn rekey_limits_map_rekeylimit() {
        let defaults = russh::Limits::default();
        let limits = rekey_limits(Some(4096), Some(90));
        assert_eq!(limits.rekey_write_limit, 4096);
        assert_eq!(limits.rekey_read_limit, 4096);
        assert_eq!(limits.rekey_time_limit, Duration::from_secs(90));
        let limits = rekey_limits(Some(4 << 30), Some(0));
        assert_eq!(limits.rekey_write_limit, defaults.rekey_write_limit);
        assert_eq!(limits.rekey_time_limit, NO_REKEY_INTERVAL);
        let limits = rekey_limits(Some(0), None);
        assert_eq!(limits.rekey_write_limit, defaults.rekey_write_limit);
        assert_eq!(limits.rekey_time_limit, NO_REKEY_INTERVAL);
        assert_eq!(rekey_limits(None, None).rekey_time_limit, NO_REKEY_INTERVAL);
        let config = build_client_config(&SshConfig {
            rekey_limit: Some(1 << 20),
            ..SshConfig::default()
        })
        .expect("config builds");
        assert_eq!(config.limits.rekey_write_limit, 1 << 20);
    }

    #[test]
    fn resolve_cipher_names_maps_known_ciphers() {
        let names = vec![
            "aes128-gcm@openssh.com".to_owned(),
            "chacha20-poly1305@openssh.com".to_owned(),
            "aes256-ctr".to_owned(),
        ];
        let resolved = resolve_cipher_names(&names);
        assert_eq!(resolved.len(), 3);
        assert_eq!(resolved[0].as_ref(), "aes128-gcm@openssh.com");
        assert_eq!(resolved[1].as_ref(), "chacha20-poly1305@openssh.com");
        assert_eq!(resolved[2].as_ref(), "aes256-ctr");
    }

    #[test]
    fn resolve_cipher_names_drops_unknown_names() {
        let names = vec![
            "aes128-gcm@openssh.com".to_owned(),
            "totally-made-up-cipher".to_owned(),
        ];
        let resolved = resolve_cipher_names(&names);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].as_ref(), "aes128-gcm@openssh.com");
    }

    #[test]
    fn resolve_cipher_names_falls_back_on_all_unknown() {
        let names = vec!["unknown-cipher".to_owned()];
        let resolved = resolve_cipher_names(&names);
        // Falls back to russh defaults - should not be empty.
        assert!(!resolved.is_empty());
    }

    #[test]
    fn resolve_cipher_names_empty_input_falls_back() {
        let names: Vec<String> = Vec::new();
        let resolved = resolve_cipher_names(&names);
        assert!(
            !resolved.is_empty(),
            "empty input should fall back to defaults"
        );
    }
}

#[cfg(test)]
mod remote_exit_tests {
    use super::*;
    use crate::ssh::embedded::PUSH_UNREAD_LIMIT;
    use russh::server::Server as _;
    use std::io::{Read, Write};
    use tokio::net::TcpListener;

    /// How the mock server ends the remote command after `exec`.
    #[derive(Clone, Default)]
    struct Script {
        /// How many packets of [`PACKET_LEN`] bytes it sends at once.
        packets: usize,
        /// How many bytes it reads before the command ends.
        reads: usize,
        /// Bytes written to the remote stderr stream before the command ends.
        stderr: Vec<u8>,
        /// The exit report, sent after EOF as OpenSSH does.
        exit: Option<RemoteExit>,
    }

    const PACKET_LEN: usize = 1024;

    #[derive(Clone)]
    struct ScriptedServer {
        script: Script,
    }

    struct ScriptedHandler {
        script: Script,
        /// Bytes read so far.
        read: usize,
    }

    impl ScriptedHandler {
        /// Ends the remote command, unless it has more to read.
        fn end_when_done(
            &self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> Result<(), russh::Error> {
            if self.read < self.script.reads {
                return Ok(());
            }
            // OpenSSH sends EOF before the exit report, so a client that stops
            // reading at EOF never learns how the command ended.
            session.eof(channel)?;
            match self.script.exit {
                Some(RemoteExit::Status(code)) => session.exit_status_request(channel, code)?,
                Some(RemoteExit::Signal { core_dumped }) => session.exit_signal_request(
                    channel,
                    russh::Sig::KILL,
                    core_dumped,
                    "killed",
                    "",
                )?,
                None => {}
            }
            session.close(channel)
        }
    }

    impl russh::server::Handler for ScriptedHandler {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            if !self.script.stderr.is_empty() {
                session.extended_data(
                    channel,
                    SSH_EXTENDED_DATA_STDERR,
                    self.script.stderr.clone(),
                )?;
            }
            for _ in 0..self.script.packets {
                session.data(channel, vec![b'm'; PACKET_LEN])?;
            }
            self.end_when_done(channel, session)
        }

        async fn data(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            let was_done = self.read >= self.script.reads;
            self.read += data.len();
            if was_done {
                return Ok(());
            }
            self.end_when_done(channel, session)
        }
    }

    impl russh::server::Server for ScriptedServer {
        type Handler = ScriptedHandler;
        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            ScriptedHandler {
                script: self.script.clone(),
                read: 0,
            }
        }
    }

    /// Starts the scripted server on an ephemeral port with a fresh host key.
    async fn start_server(script: Script) -> u16 {
        start_server_with_keys(script, vec![host_key(russh::keys::Algorithm::Ed25519)]).await
    }

    /// A fresh host key of type `alg`.
    fn host_key(alg: russh::keys::Algorithm) -> russh::keys::PrivateKey {
        russh::keys::PrivateKey::random(&mut rand::rng(), alg).expect("keygen")
    }

    /// [`start_server`] offering every key in `keys`.
    async fn start_server_with_keys(script: Script, keys: Vec<russh::keys::PrivateKey>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("local_addr").port();
        let config = Arc::new(russh::server::Config {
            keys,
            ..Default::default()
        });
        let mut server = ScriptedServer { script };
        tokio::spawn(async move {
            let _ = server.run_on_socket(config, &listener).await;
        });
        port
    }

    /// A client for the scripted server. Each server mints a fresh host key
    /// on an ephemeral port, so the key is learned into a known_hosts file
    /// inside `dir`: the default would be the user's `~/.ssh/known_hosts`,
    /// where a reused port meets an older key and fails with
    /// `HostKeyMismatch`.
    fn client_config(port: u16, dir: &std::path::Path) -> SshConfig {
        SshConfig {
            host: "127.0.0.1".to_owned(),
            port,
            username: Some("testuser".to_owned()),
            password: Some("pw".to_owned()),
            identity_files: Vec::new(),
            use_agent: false,
            connect_timeout: Duration::from_secs(5),
            strict_host_key_checking: super::super::types::StrictHostKeyChecking::No,
            known_hosts_file: Some(dir.join("known_hosts")),
            ..SshConfig::default()
        }
    }

    /// Runs the bridge loop against the scripted server with the local writer
    /// still open, so the remote side drives the shutdown, and returns the exit
    /// report plus everything forwarded to stderr.
    async fn run_bridge(script: Script) -> (Option<RemoteExit>, Vec<u8>) {
        run_bridge_with(script, |_| {}).await
    }

    /// [`run_bridge`] with the client config adjusted by `tweak` first.
    async fn run_bridge_with(
        script: Script,
        tweak: impl FnOnce(&mut SshConfig),
    ) -> (Option<RemoteExit>, Vec<u8>) {
        let port = start_server(script).await;
        let dir = test_support::create_tempdir();
        let mut config = client_config(port, dir.path());
        tweak(&mut config);
        let (channel, handle, channel_id) = ssh_setup(&config, "rsync --server", None)
            .await
            .expect("ssh setup");
        let (input, _unread) = input_queue(UnreadInput::Wait);
        let (_write_tx, write_rx) = tokio::sync::mpsc::channel::<Bytes>(8);
        let mut stderr = Vec::new();
        let exit = tokio::time::timeout(
            SSH_GOODBYE_TIMEOUT,
            bridge_loop(channel, &handle, channel_id, input, write_rx, &mut stderr),
        )
        .await
        .expect("the bridge must finish once the server closes the channel");
        (exit, stderr)
    }

    /// upstream: main.c:248 - a remote rsync exiting 23 (RERR_PARTIAL) is
    /// reported verbatim; the status arrives after EOF, so this also pins that
    /// the bridge keeps reading past EOF.
    #[tokio::test]
    async fn exit_status_after_eof_is_recorded() {
        let (exit, _) = run_bridge(Script {
            exit: Some(RemoteExit::Status(23)),
            ..Script::default()
        })
        .await;
        assert_eq!(exit, Some(RemoteExit::Status(23)));
    }

    /// With no time-based re-key - `RekeyLimit` without an interval, or with
    /// `0` - a whole session runs under [`NO_REKEY_INTERVAL`]: russh arms its
    /// re-key timer from it once authenticated and compares elapsed time
    /// against it, and neither may overflow or panic.
    #[tokio::test]
    async fn a_session_without_a_rekey_interval_runs_to_completion() {
        for interval in [None, Some(0)] {
            let (exit, _) = run_bridge_with(
                Script {
                    exit: Some(RemoteExit::Status(0)),
                    ..Script::default()
                },
                |config| {
                    config.rekey_limit = Some(1 << 20);
                    config.rekey_interval = interval;
                },
            )
            .await;
            assert_eq!(exit, Some(RemoteExit::Status(0)), "interval {interval:?}");
        }
    }

    /// The scripted server's key is learned into the test's own known_hosts
    /// file, so these tests never read or write the user's
    /// `~/.ssh/known_hosts` (task 590).
    #[tokio::test]
    async fn the_server_key_is_learned_into_the_test_known_hosts() {
        let port = start_server(Script {
            exit: Some(RemoteExit::Status(0)),
            ..Script::default()
        })
        .await;
        let dir = test_support::create_tempdir();
        let config = client_config(port, dir.path());
        assert_ne!(
            config.known_hosts_file,
            SshConfig::default().known_hosts_file
        );
        let (_channel, _handle, _id) = ssh_setup(&config, "rsync --server", None)
            .await
            .expect("ssh setup");
        let learned = std::fs::read_to_string(dir.path().join("known_hosts"))
            .expect("the key was learned into the test file");
        assert!(
            learned.contains(&format!("[127.0.0.1]:{port} ")),
            "known_hosts holds {learned:?}"
        );
    }

    /// The server offers ed25519 and ECDSA keys, and known_hosts records only
    /// the ECDSA one. With no `HostKeyAlgorithms`, or a `+`/`-` list, the
    /// client prefers the recorded type and verifies under
    /// `StrictHostKeyChecking yes`; an explicit list is offered as written,
    /// so ed25519 is negotiated and the host is unknown
    /// (openssh/sshconnect2.c:233-251).
    #[tokio::test]
    async fn known_hosts_key_types_lead_the_host_key_offer() {
        let ecdsa = host_key(russh::keys::Algorithm::Ecdsa {
            curve: russh::keys::EcdsaCurve::NistP256,
        });
        let recorded = ecdsa.public_key().clone();
        let keys = vec![host_key(russh::keys::Algorithm::Ed25519), ecdsa];
        for (spec, verifies) in [
            (None, true),
            (Some("+ssh-rsa"), true),
            (Some("-rsa-sha2-256"), true),
            (Some("ssh-ed25519,ecdsa-sha2-nistp256"), false),
        ] {
            let port = start_server_with_keys(
                Script {
                    exit: Some(RemoteExit::Status(0)),
                    ..Script::default()
                },
                keys.clone(),
            )
            .await;
            let dir = test_support::create_tempdir();
            let known = dir.path().join("known_hosts");
            russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", port, &recorded, &known)
                .expect("record the ECDSA key");
            let mut config = client_config(port, dir.path());
            config.strict_host_key_checking = super::super::types::StrictHostKeyChecking::Yes;
            config.host_key_spec = spec.map(str::to_owned);
            let outcome = ssh_setup(&config, "rsync --server", None).await;
            assert_eq!(outcome.is_ok(), verifies, "{spec:?}");
        }
    }

    /// A remote shell that cannot find `rsync` exits 127 (RERR_CMD_NOTFOUND).
    #[tokio::test]
    async fn command_not_found_status_is_recorded() {
        let (exit, _) = run_bridge(Script {
            stderr: b"sh: rsync: command not found\n".to_vec(),
            exit: Some(RemoteExit::Status(127)),
            ..Script::default()
        })
        .await;
        assert_eq!(exit, Some(RemoteExit::Status(127)));
    }

    /// upstream: main.c:237-246 - a command killed by a signal is reported as
    /// such, with its core-dump flag.
    #[tokio::test]
    async fn exit_signal_is_recorded_with_core_dump_flag() {
        let (exit, _) = run_bridge(Script {
            exit: Some(RemoteExit::Signal { core_dumped: true }),
            ..Script::default()
        })
        .await;
        assert_eq!(exit, Some(RemoteExit::Signal { core_dumped: true }));
    }

    /// A server that closes without an exit report leaves it unknown, so the
    /// caller keeps judging the run by the local transfer alone.
    #[tokio::test]
    async fn close_without_exit_report_reports_none() {
        let (exit, _) = run_bridge(Script {
            exit: None,
            ..Script::default()
        })
        .await;
        assert_eq!(exit, None);
    }

    /// Remote stderr reaches the local stderr byte for byte, including bytes
    /// that are not valid UTF-8, as upstream's inherited fd 2 passes them.
    #[tokio::test]
    async fn remote_stderr_is_forwarded_byte_exact() {
        let bytes = b"rsync: \xff\xfe bad name\npartial line".to_vec();
        let (_, stderr) = run_bridge(Script {
            stderr: bytes.clone(),
            exit: Some(RemoteExit::Status(0)),
            ..Script::default()
        })
        .await;
        assert_eq!(stderr, bytes);
    }

    /// The public path: a caller that drops its writer, drains to EOF and then
    /// asks for the exit report gets the remote status.
    #[test]
    fn connect_and_exec_hands_the_exit_report_to_the_reader() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let port = rt.block_on(start_server(Script {
            exit: Some(RemoteExit::Status(23)),
            ..Script::default()
        }));
        let dir = test_support::create_tempdir();
        let (mut reader, writer) = connect(port, dir.path(), UnreadInput::Wait);
        drop(writer);
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).expect("read to EOF");
        reader
            .wait_for_eof_with_timeout(SSH_GOODBYE_TIMEOUT)
            .expect("goodbye phase");
        assert_eq!(
            reader.wait_for_remote_exit(SSH_GOODBYE_TIMEOUT),
            Some(RemoteExit::Status(23))
        );
    }

    /// [`connect_and_exec`] against the scripted server on `port`.
    fn connect(
        port: u16,
        dir: &std::path::Path,
        unread_input: UnreadInput,
    ) -> (ChannelReader, ChannelWriter) {
        let config = client_config(port, dir);
        connect_and_exec(&config, "rsync --server", None, unread_input).expect("connect")
    }

    /// Runs `client` on a thread of its own, connected to a server that follows
    /// `script`. A client that is blocked for good fails the test, as it could not
    /// be stopped otherwise.
    fn with_client<T: Send + 'static>(
        script: Script,
        unread_input: UnreadInput,
        client: impl FnOnce(ChannelReader, ChannelWriter) -> T + Send + 'static,
    ) -> T {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let port = rt.block_on(start_server(script));
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = test_support::create_tempdir();
            let (reader, writer) = connect(port, dir.path(), unread_input);
            let _ = done.send(client(reader, writer));
        });
        outcome
            .recv_timeout(SSH_GOODBYE_TIMEOUT)
            .expect("the client neither finished nor failed")
    }

    /// WHY: a push reads nothing while it waits for its file data to leave. What the
    /// server sends meanwhile, the lines of --delete -v for example, must not stop
    /// that data: with 64 unread packets the bridge once stopped both directions,
    /// and russh does the same with 100.
    #[test]
    fn a_push_sends_its_data_while_many_packets_are_unread() {
        let script = Script {
            packets: 1_000,
            reads: 8 << 20,
            exit: Some(RemoteExit::Status(0)),
            ..Script::default()
        };
        let (sent, unread) = (script.reads, script.packets * PACKET_LEN);
        let unread_input = UnreadInput::KeepUpTo(PUSH_UNREAD_LIMIT);
        let (received, exit) = with_client(script, unread_input, move |mut reader, mut writer| {
            for _ in 0..sent / PACKET_LEN {
                writer.write_all(&[0; PACKET_LEN]).expect("the file data");
            }
            drop(writer);
            let mut messages = Vec::new();
            reader.read_to_end(&mut messages).expect("the messages");
            (
                messages.len(),
                reader.wait_for_remote_exit(SSH_GOODBYE_TIMEOUT),
            )
        });
        assert_eq!(received, unread);
        assert_eq!(exit, Some(RemoteExit::Status(0)));
    }

    /// WHY: a server that sends without end must neither use up the memory nor leave
    /// the push waiting, and the user must learn why it ended.
    #[test]
    fn a_push_ends_when_the_server_passes_the_limit() {
        let script = Script {
            packets: 1_000,
            reads: usize::MAX,
            ..Script::default()
        };
        let unread_input = UnreadInput::KeepUpTo(100 * PACKET_LEN);
        let (written, reason) = with_client(script, unread_input, |reader, mut writer| {
            let written = (0..64 << 10).try_for_each(|_| writer.write_all(&[0; PACKET_LEN]));
            (written, reader.limit_error())
        });
        assert!(written.is_err(), "the connection has ended");
        let reason = reason.expect("the limit is the reason");
        assert_eq!(reason.kind(), std::io::ErrorKind::InvalidData);
    }

    /// WHY: --timeout counts from the last byte in either direction, and a wait for
    /// the version of a silent server must end as well.
    #[test]
    fn a_read_from_a_silent_server_ends_after_its_timeout() {
        let silent = Script {
            reads: usize::MAX,
            ..Script::default()
        };
        let error = with_client(silent, UnreadInput::Wait, |mut reader, _writer| {
            reader.set_read_timeout(Some(Duration::from_millis(1)));
            reader.read(&mut [0; 4]).expect_err("nothing arrives")
        });
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    /// WHY: on a pull the queue has a bound, and a receiver that writes its requests
    /// may not read for a while. Its requests must leave all the same, or the server
    /// has nothing to answer. The bridge may take no more than fits meanwhile: that
    /// is what keeps whole files out of the memory when the disk is slow.
    #[test]
    fn a_pull_sends_while_its_input_queue_is_full() {
        let script = Script {
            packets: DEFAULT_CHANNEL_CAPACITY + 50,
            reads: 8 << 20,
            exit: Some(RemoteExit::Status(0)),
            ..Script::default()
        };
        let (sent, unread) = (script.reads, script.packets * PACKET_LEN);
        let received = with_client(script, UnreadInput::Wait, move |mut reader, mut writer| {
            for _ in 0..sent / PACKET_LEN {
                writer.write_all(&[0; PACKET_LEN]).expect("the requests");
            }
            let mut data = Vec::new();
            reader.read_to_end(&mut data).expect("the file data");
            data.len()
        });
        assert_eq!(received, unread);
    }

    /// WHY: the transfer drives both directions from one thread. Whatever is ready
    /// must end its wait, or one full direction would stop the other for good.
    #[test]
    fn a_transport_moves_both_directions_at_once() {
        use fast_io::transport::Transport;

        let script = Script {
            packets: 2_000,
            reads: 8 << 20,
            exit: Some(RemoteExit::Status(0)),
            ..Script::default()
        };
        let (mut to_send, expected) = (script.reads, script.packets * PACKET_LEN);
        let received = with_client(script, UnreadInput::Wait, move |mut reader, mut writer| {
            let mut transport = super::super::ChannelTransport::new(&mut reader, &mut writer);
            let mut received = 0;
            let mut buf = [0; 4 * PACKET_LEN];
            loop {
                let ready = transport.wait(true, to_send > 0, None).expect("a wait");
                if ready.writable
                    && let Some(n) = transport.try_write(&[0; PACKET_LEN]).expect("a write")
                {
                    to_send -= n;
                }
                match transport.try_read(&mut buf).expect("a read") {
                    Some(0) => return received,
                    Some(n) => received += n,
                    None => assert!(!ready.readable, "a wait reported input"),
                }
            }
        });
        assert_eq!(received, expected);
    }
}
