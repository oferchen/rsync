//! Daemon transfer orchestration.
//!
//! Coordinates daemon-based remote transfers (rsync:// URLs) by connecting to
//! rsync daemons, performing handshakes, and executing transfers using the
//! server infrastructure. This mirrors the flow in upstream
//! `clientserver.c:start_inband_exchange()` and
//! `clientserver.c:start_daemon_client()`.
//!
//! Split into submodules by responsibility:
//! - `connection` - connection establishment, authentication, early-input
//! - `orchestration` - argument building, transfer execution, server config
//!
//! # Upstream Reference
//!
//! - `clientserver.c:start_daemon_client()` - Daemon connection entry point
//! - `clientserver.c:start_inband_exchange()` - Module selection and auth
//! - `authenticate.c` - Challenge/response authentication
//! - `socket.c:open_socket_out()` - TCP connection establishment

mod connection;
mod orchestration;

pub(crate) use orchestration::{build_server_config_for_receiver, convert_server_stats_to_summary};

#[cfg(feature = "tracing")]
use tracing::instrument;

use std::io::BufReader;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use engine::batch::BatchWriter;

use super::super::DAEMON_SOCKET_TIMEOUT;
use super::super::config::ClientConfig;
use super::super::error::{
    ClientError, connection_timed_out_error, invalid_argument_error, remote_exit_error,
    socket_error,
};
#[cfg(feature = "quic")]
use super::super::module_list::Transport;
use super::super::module_list::{
    ConnectDeadlineReader, DaemonConnectTimeouts, DaemonStreamGuard, DaemonStreamReader,
    DaemonStreamWriter, ModuleListRequest, QuicDialParams, RshDaemonSpawn, open_daemon_stream,
    resolve_connect_timeout, spawn_rsh_daemon_stream,
};
use super::super::progress::ClientProgressObserver;
use super::super::summary::ClientSummary;
use super::batch_support::build_batch_context;
use super::hostspec::{is_daemon_operand, source_path};

/// `URL_PREFIX` from `rsync.h`.
const URL_PREFIX: &str = "rsync://";
use super::invocation::{RemoteRole, TransferSpec, determine_transfer_role_with_port};
use super::is_quic_url;
use super::operand_split::split_transfer_operands;
use super::ssh_transfer::finished_remote_shell_exit;
use crate::message::Role;

use connection::{DaemonTransferRequest, perform_daemon_handshake};
use orchestration::{run_pull_transfer, run_push_transfer, send_daemon_arguments};

/// Parses the transfer's daemon operand, in either the `rsync://` URL or the
/// `host::module` spelling.
///
/// Shared by the socket and the remote-shell daemon paths: upstream's
/// `check_for_hostspec()` sets `rsync_port` for both spellings, and whether a
/// remote shell is configured only decides how the connection is made
/// (main.c:1633 `daemon_connection = shell_cmd ? 1 : -1`) and, through
/// `ModuleListRequest::default_port`, the port an operand naming none takes.
fn parse_daemon_operand(
    config: &ClientConfig,
    over_remote_shell: bool,
) -> Result<DaemonTransferRequest, ClientError> {
    let daemon_operand = config
        .transfer_args()
        .iter()
        .find(|arg| {
            is_daemon_operand(arg)
                || (cfg!(feature = "quic") && is_quic_url(&arg.to_string_lossy()))
        })
        .ok_or_else(|| invalid_argument_error("no daemon URL or host::module operand found", 1))?;

    let daemon_operand_str = daemon_operand.to_string_lossy();
    let default_port = ModuleListRequest::default_port(config.daemon_port(), over_remote_shell);
    // upstream: options.c:3890 matches the URL prefix with strncasecmp().
    if daemon_operand_str
        .get(..URL_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(URL_PREFIX))
    {
        return DaemonTransferRequest::parse_rsync_url(daemon_operand, default_port);
    }
    // A `quic://` operand is dispatched to the QUIC parser under the feature;
    // without it only `host::module` targets come this far.
    #[cfg(feature = "quic")]
    if is_quic_url(&daemon_operand_str) {
        return DaemonTransferRequest::parse_quic_url(daemon_operand, default_port);
    }
    DaemonTransferRequest::parse_double_colon(daemon_operand, default_port)
}

/// The hostspec-stripped paths of a pull's second and later sources.
///
/// upstream: main.c:1778-1800 walks `remote_argv` from index 1 and keeps
/// each source's path (`remote_argv[i] = arg`); a push has one remote operand.
fn later_source_paths(
    spec: &TransferSpec,
    sources: &[std::ffi::OsString],
) -> Vec<std::ffi::OsString> {
    match spec {
        TransferSpec::Pull { .. } => sources
            .iter()
            .skip(1)
            .filter_map(|source| source_path(source))
            .collect(),
        TransferSpec::Push { .. } => Vec::new(),
    }
}

/// One implied include per requested source, in operand order.
///
/// upstream: main.c:1775 `add_implied_include(remote_argv[0])` and :1799
/// `add_implied_include(arg)` for each later source (CVE-2022-29154); the
/// receiver strips the module name (`is_daemon_connection`).
fn implied_source_args(request: &DaemonTransferRequest) -> Vec<String> {
    std::iter::once(format!(
        "{}/{}",
        request.module,
        request.path.to_string_lossy()
    ))
    .chain(
        request
            .extra_paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned()),
    )
    .collect()
}

/// Executes a transfer over daemon protocol (rsync://).
///
/// Entry point for daemon-based remote transfers, mirroring upstream
/// `clientserver.c:start_daemon_client()`:
/// 1. Parses the rsync:// URL or double-colon operand
/// 2. Connects to the daemon (upstream: `socket.c:open_socket_out()`)
/// 3. Performs the daemon handshake (upstream: `clientserver.c:start_inband_exchange()`)
/// 4. Sends arguments to daemon
/// 5. Determines role from operand positions
/// 6. Executes the transfer using server infrastructure
///
/// Supports `RSYNC_CONNECT_PROG` for piped connections (used by upstream
/// testsuite) and double-colon syntax (`host::module/path`).
#[cfg_attr(
    feature = "tracing",
    instrument(skip(config, observer), name = "daemon_transfer")
)]
pub fn run_daemon_transfer(
    config: &ClientConfig,
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    let args = config.transfer_args();

    // upstream: main.c:1616-1617 - a remote source with a single operand sets
    // `argc = 0` ("no dest arg") rather than erroring, and options.c:2771-2772
    // has already inferred list-only from the operand count.
    let fallback_dest = std::ffi::OsString::from(".");
    let (sources, destination) = split_transfer_operands(args, config, &fallback_dest)?;

    let transfer_spec =
        determine_transfer_role_with_port(sources, destination, config.daemon_port())?;
    let role = transfer_spec.role();
    // Carry local operands as `OsString` so a non-UTF-8 local dest/source path
    // (e.g. a 0xFF-named directory) round-trips byte-faithfully; upstream
    // (clientserver.c) carries daemon operand paths as raw char* end-to-end.
    let local_paths: Vec<std::ffi::OsString> = match &transfer_spec {
        TransferSpec::Push { local_sources, .. } => local_sources.clone(),
        TransferSpec::Pull { local_dest, .. } => vec![local_dest.clone()],
    };

    #[cfg_attr(not(feature = "quic"), allow(unused_mut))]
    let mut request = parse_daemon_operand(config, false)?;
    request.extra_paths = later_source_paths(&transfer_spec, sources);

    // The `--quic` modifier upgrades an ordinary `rsync://` / `host::` target to
    // QUIC; a `quic://` target already carries the transport, so this is
    // idempotent (QUIC-8c). Hard failure with no TCP fallback happens at the
    // connect-selection point (`open_daemon_stream`), never here.
    #[cfg(feature = "quic")]
    if config.daemon_transport() == Transport::Quic {
        request = request.with_transport(Transport::Quic);
    }

    // upstream: socket.c:430-433 - open_socket_out() bounds connect(2) only when
    // --contimeout is set; --timeout never bounds the connect phase.
    let connect_duration = resolve_connect_timeout(config.connect_timeout());
    let handshake_io_timeout = config.timeout().effective(DAEMON_SOCKET_TIMEOUT);
    // QUIC trust inputs (`--quic-ca`); inert/empty when the transport is TCP or
    // the `quic` feature is off.
    let quic_dial = QuicDialParams {
        #[cfg(feature = "quic")]
        ca: config.quic_ca().map(std::path::Path::to_path_buf),
        #[cfg(feature = "quic")]
        cert: config.quic_cert().map(std::path::Path::to_path_buf),
        #[cfg(feature = "quic")]
        key: config.quic_key().map(std::path::Path::to_path_buf),
        #[cfg(feature = "quic")]
        cc: config.quic_cc(),
        #[cfg(feature = "quic")]
        window: config.quic_window(),
        #[cfg(feature = "quic")]
        cipher: config.quic_cipher(),
    };
    let stream = open_daemon_stream(
        &request.address,
        DaemonConnectTimeouts {
            connect: connect_duration,
            io: handshake_io_timeout,
        },
        config.address_mode(),
        config.connect_program(),
        config
            .bind_address()
            .map(super::super::config::BindAddress::socket),
        config.tcp_fastopen(),
        config.sockopts(),
        &quic_dial,
        // upstream: who_am_i() before any fork - a push client is the sender,
        // a pulling one the lone Receiver.
        match &transfer_spec {
            TransferSpec::Push { .. } => crate::message::Role::Sender,
            TransferSpec::Pull { .. } => crate::message::Role::PreForkReceiver,
        },
    )?;

    let mut niceness = *config.niceness();
    niceness.apply_local(crate::niceness::ProcessRole::Client);

    // upstream: socket.c:435 - set_socket_options(s, sockopts) is applied
    // pre-connect inside open_daemon_stream, before start_daemon_client()'s
    // handshake. Only applies to TCP connections, not connect programs (that
    // gate lives inside connect_direct/connect_via_proxy).

    // Deviation from upstream: oc-only post-connect TCP tuning
    // (TCP_NOTSENT_LOWAT, TCP_QUICKACK, SO_MAX_PACING_RATE). TFO is applied
    // pre-connect in `open_daemon_stream`. These only affect kernel socket
    // state, never wire bytes.
    if let Some(tcp) = stream.as_tcp_stream() {
        // Mirror `--bwlimit` as a kernel pacing hint (saturating to the
        // SO_MAX_PACING_RATE u32 field); the userspace limiter stays
        // authoritative.
        let pacing = config
            .bandwidth_limit()
            .map(|limit| u32::try_from(limit.bytes_per_second().get()).unwrap_or(u32::MAX));
        crate::client::module_list::tcp_perf::apply_client_tcp_perf_options(
            tcp,
            config.tcp_fastopen(),
            pacing,
        );
    }

    // upstream: io.c:235 check_timeout() - io_timeout bounds all transfer I/O.
    // Configure TCP_NODELAY and transfer-phase timeouts before splitting.
    // For TCP, settings apply to both halves (shared underlying socket).
    // For connect programs, this is a no-op.
    let transfer_timeout = config
        .timeout()
        .as_seconds()
        .map(|s| std::time::Duration::from_secs(s.get()));
    stream
        .configure_transfer_options(true, transfer_timeout)
        .map_err(|e| socket_error("configure transfer options on", "daemon socket", e))?;

    // Split the stream into read/write halves for the handshake. The line-based
    // @RSYNCD protocol needs a BufReader on the read side while simultaneously
    // writing responses on the write side.
    let (reader_half, mut writer_half, guard) = stream
        .split()
        .map_err(|e| socket_error("split daemon stream for", "handshake", e))?;
    let mut buf_reader = BufReader::new(reader_half);

    let output_motd = !config.no_motd();
    let protocol = perform_daemon_handshake(
        &mut buf_reader,
        &mut writer_half,
        &request,
        output_motd,
        config.early_input(),
        config.protocol_version(),
        config.password_override(),
    )?;

    // For pull (we receive), the daemon is the sender, so is_sender=true.
    // For push (we send), the daemon is the receiver, so is_sender=false.
    let daemon_is_sender = matches!(role, RemoteRole::Receiver);
    send_daemon_arguments(
        &mut writer_half,
        config,
        &request,
        protocol,
        daemon_is_sender,
    )?;

    let batch_ctx = batch_writer.map(|bw| build_batch_context(config, bw));

    // Extract any bytes the BufReader buffered beyond the last handshake line.
    // These bytes are the start of the binary transfer protocol and must be
    // chained ahead of the reader in the transfer functions.
    let buffered = buf_reader.buffer().to_vec();
    let mut reader_half = buf_reader.into_inner();

    // Protocol is already negotiated via @RSYNCD text exchange (not binary 4-byte).
    // upstream: compat.c:608 setup_protocol() - the binary version exchange
    // runs only while remote_protocol == 0, so it is skipped here.
    // upstream: main.c:1775 add_implied_include() - record the requested daemon
    // source (module/path)
    // as an implied include for the receiver-side flist validation
    // (CVE-2022-29154); is_daemon_connection strips the module on the receiver.
    // The implied-include filter (CVE-2022-29154) is a `String`-typed
    // subsystem, so take an explicit lossy view of the byte-preserving operand
    // path here.
    let implied_source_args = implied_source_args(&request);
    let outcome = match role {
        RemoteRole::Receiver => run_pull_transfer(
            config,
            &mut reader_half,
            &mut writer_half,
            &local_paths,
            &implied_source_args,
            protocol,
            batch_ctx,
            buffered,
            observer,
        ),
        RemoteRole::Sender => run_push_transfer(
            config,
            &mut reader_half,
            &mut writer_half,
            &local_paths,
            protocol,
            batch_ctx,
            buffered,
            observer,
        ),
    };
    // upstream: socket.c:1117 sock_exec() keeps no pid for a connect program,
    // so client_run() never reads its exit status (main.c:1526, :1570).
    let _ = close_then_reap(reader_half, writer_half, guard);
    outcome
}

/// Tears the transport down in the order the peer needs after a transfer.
///
/// Both stream halves are closed BEFORE the guard is finished, so a connect
/// program child sees EOF and exits on its own; only then is it reaped. The
/// child is never signalled - it may still have work to do after the last
/// transfer byte, and a daemon reached through `RSYNC_CONNECT_PROG` runs its
/// `post-xfer exec` hook exactly there.
///
/// upstream: socket.c:1117 `sock_exec()` forks the connect program and never
/// signals it; the child ends when the socket closes.
fn close_then_reap(
    reader: DaemonStreamReader,
    writer: DaemonStreamWriter,
    guard: DaemonStreamGuard,
) -> Option<std::io::Result<std::process::ExitStatus>> {
    drop(writer);
    drop(reader);
    guard.finish()
}

/// Folds the remote shell's exit status into a finished transfer's result, the
/// way the plain remote-shell transfer does ([`finished_remote_shell_exit`]).
///
/// A non-zero status is reported with the role of the exiting client process:
/// the sender on a push, the generator on a pull.
fn fold_remote_shell_exit(
    summary: ClientSummary,
    wait: Option<std::io::Result<std::process::ExitStatus>>,
    role: RemoteRole,
) -> Result<ClientSummary, ClientError> {
    let own = summary.io_error_exit_code();
    let Some(remote) = wait.and_then(|wait| finished_remote_shell_exit(wait, own)) else {
        return Ok(summary);
    };
    let exiting = match role {
        RemoteRole::Sender => Role::Sender,
        RemoteRole::Receiver => Role::Generator,
    };
    Err(remote_exit_error(remote, exiting))
}

/// Executes a daemon transfer tunneled over a remote shell (SSH with `::` syntax).
///
/// Mirrors upstream `main.c:1857-1862`: when `-e`/`--rsh` is active with a
/// double-colon operand, `do_cmd()` spawns the remote shell with
/// `rsync --server --daemon .` as the remote command (main.c:642-650), then
/// `start_inband_exchange()` speaks the `@RSYNCD:` daemon protocol over the
/// shell's stdio pipes.
///
/// This avoids opening a direct TCP connection to the rsync daemon port -
/// instead the daemon runs on the remote end as a child of the SSH session,
/// communicating via stdin/stdout.
#[cfg_attr(
    feature = "tracing",
    instrument(skip(config, observer), name = "daemon_over_remote_shell")
)]
pub fn run_daemon_over_remote_shell(
    config: &ClientConfig,
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    let args = config.transfer_args();

    // upstream: main.c:1616-1617 - a remote source with a single operand sets
    // `argc = 0` ("no dest arg") rather than erroring, and options.c:2771-2772
    // has already inferred list-only from the operand count.
    let fallback_dest = std::ffi::OsString::from(".");
    let (sources, destination) = split_transfer_operands(args, config, &fallback_dest)?;

    let transfer_spec =
        determine_transfer_role_with_port(sources, destination, config.daemon_port())?;
    let role = transfer_spec.role();
    // Carry local operands as `OsString` so a non-UTF-8 local dest/source path
    // (e.g. a 0xFF-named directory) round-trips byte-faithfully; upstream
    // (clientserver.c) carries daemon operand paths as raw char* end-to-end.
    let local_paths: Vec<std::ffi::OsString> = match &transfer_spec {
        TransferSpec::Push { local_sources, .. } => local_sources.clone(),
        TransferSpec::Pull { local_dest, .. } => vec![local_dest.clone()],
    };

    // upstream: main.c:1844 - a daemon-over-remote-shell connection carries the
    // port to the child as RSYNC_PORT rather than dialling it.
    let mut request = parse_daemon_operand(config, true)?;
    request.extra_paths = later_source_paths(&transfer_spec, sources);

    // upstream: main.c:642-650 - when daemon_connection > 0, the remote
    // command is `rsync_path --server --daemon .` with no server_options().
    let shell_args = config
        .daemon_remote_shell()
        .ok_or_else(|| invalid_argument_error("daemon-over-remote-shell requires -e/--rsh", 1))?;

    // upstream: main.c:1849-1855 - `--contimeout` bounds spawning the helper,
    // its own connect and the daemon greeting as one phase, the way the socket
    // path bounds connect().
    let connect_deadline = config
        .connect_timeout()
        .as_seconds()
        .map(|secs| Instant::now() + Duration::from_secs(secs.get()));

    // Shared with the module-listing path so `-e PROG host::` behaves
    // identically whether listing modules or transferring files.
    let stream = spawn_rsh_daemon_stream(RshDaemonSpawn {
        shell_args,
        host: request.address.host(),
        username: request.username.as_deref(),
        port: request.address.port(),
        rsync_path: config.rsync_path(),
        bind_address: config.bind_address().map(|addr| addr.socket().ip()),
        jump_hosts: config.jump_hosts(),
        connect_timeout: config.connect_timeout().effective(Duration::from_secs(30)),
        address_mode: config.address_mode(),
    })?;

    let transfer_timeout = config
        .timeout()
        .as_seconds()
        .map(|s| Duration::from_secs(s.get()));
    stream
        .configure_transfer_options(true, transfer_timeout)
        .map_err(|e| socket_error("configure transfer options on", "remote shell stream", e))?;

    let (reader_half, mut writer_half, guard) = stream
        .split()
        .map_err(|e| socket_error("split remote shell stream for", "handshake", e))?;
    let mut buf_reader = BufReader::new(ConnectDeadlineReader::new(reader_half, connect_deadline));

    let output_motd = !config.no_motd();
    let protocol = perform_daemon_handshake(
        &mut buf_reader,
        &mut writer_half,
        &request,
        output_motd,
        config.early_input(),
        config.protocol_version(),
        config.password_override(),
    )
    .map_err(|error| {
        // upstream: io.c:175-179 - the deadline outranks whatever the
        // interrupted read would have reported.
        if buf_reader.get_ref().expired() {
            connection_timed_out_error()
        } else {
            error
        }
    })?;

    let daemon_is_sender = matches!(role, RemoteRole::Receiver);
    send_daemon_arguments(
        &mut writer_half,
        config,
        &request,
        protocol,
        daemon_is_sender,
    )?;

    let batch_ctx = batch_writer.map(|bw| build_batch_context(config, bw));

    let buffered = buf_reader.buffer().to_vec();
    // upstream: main.c:1864 - `set_client_connect_timeout(0)` once the
    // in-band exchange is done; the transfer itself is not bounded by it.
    let mut reader_half = buf_reader.into_inner().into_inner();

    // upstream: main.c:1775 add_implied_include() - record the requested daemon
    // source (module/path)
    // as an implied include for the receiver-side flist validation
    // (CVE-2022-29154); is_daemon_connection strips the module on the receiver.
    // The implied-include filter (CVE-2022-29154) is a `String`-typed
    // subsystem, so take an explicit lossy view of the byte-preserving operand
    // path here.
    let implied_source_args = implied_source_args(&request);
    let outcome = match role {
        RemoteRole::Receiver => run_pull_transfer(
            config,
            &mut reader_half,
            &mut writer_half,
            &local_paths,
            &implied_source_args,
            protocol,
            batch_ctx,
            buffered,
            observer,
        ),
        RemoteRole::Sender => run_push_transfer(
            config,
            &mut reader_half,
            &mut writer_half,
            &local_paths,
            protocol,
            batch_ctx,
            buffered,
            observer,
        ),
    };
    let wait = close_then_reap(reader_half, writer_half, guard);
    fold_remote_shell_exit(outcome?, wait, role)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use filters::{ImpliedIncludeOptions, ImpliedIncludes};

    use super::super::implied_source::implied_source_args_for_pull;
    use super::super::invocation::determine_transfer_role_with_port;
    use super::{
        DaemonTransferRequest, implied_source_args, later_source_paths, parse_daemon_operand,
    };
    use crate::client::config::ClientConfig;
    use crate::client::module_list::DaemonAddress;

    /// The implied includes a pull of `sources` records, built the way the
    /// daemon pull builds them, and the receiver's verdict for a name.
    ///
    /// upstream: main.c:1775 and :1799 `add_implied_include(arg,
    /// daemon_connection)` once per source; flist.c:1385-1392 rejects any
    /// received name none of them covers (CVE-2022-29154).
    fn implied_for(sources: &[&str]) -> ImpliedIncludes {
        let sources: Vec<OsString> = sources.iter().map(OsString::from).collect();
        let spec = determine_transfer_role_with_port(&sources, &OsString::from("dst/"), None)
            .expect("one pull");
        let request = DaemonTransferRequest {
            address: DaemonAddress::new("h".to_owned(), 873),
            module: "mod".to_owned(),
            path: "I".into(),
            username: None,
            extra_paths: later_source_paths(&spec, &sources),
        };
        let recorded = implied_source_args_for_pull(
            &ClientConfig::default(),
            &implied_source_args(&request),
            None,
        );
        assert_eq!(recorded, [b"mod/I".to_vec(), b"mod/J".to_vec()]);
        let opts = ImpliedIncludeOptions {
            skip_daemon_module: true,
            ..Default::default()
        };
        ImpliedIncludes::from_args(opts, recorded).expect("compile implied includes")
    }

    /// upstream: options.c:3890 compares the prefix with `strncasecmp()`.
    #[test]
    fn a_daemon_url_is_found_in_any_case_of_its_scheme() {
        for scheme in ["rsync", "RSYNC", "Rsync"] {
            let url = format!("{scheme}://h:9/m/x");
            for operands in [[url.as_str(), "local"], ["local", url.as_str()]] {
                let config = ClientConfig::builder().transfer_args(operands).build();
                let request = parse_daemon_operand(&config, false).expect("a daemon operand");
                assert_eq!(request.address.port(), 9, "{operands:?}");
                assert_eq!(request.module, "m", "{operands:?}");
                assert_eq!(request.path, "x", "{operands:?}");
            }
        }
    }

    #[test]
    fn a_name_no_source_named_is_still_rejected() {
        let implied = implied_for(&["rsync://h/mod/I", "rsync://h/mod/J"]);
        assert!(implied.covers(Path::new("I"), false));
        assert!(implied.covers(Path::new("J"), false));
        assert!(!implied.covers(Path::new("K"), false));
        assert!(!implied.covers(Path::new("d/K"), false));
    }
}
