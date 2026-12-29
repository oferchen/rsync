//! Embedded SSH transfer orchestration using the russh library.
//!
//! Provides a pure-Rust alternative to spawning the system `ssh` binary for
//! `ssh://` URL transfers. Feature-gated behind `embedded-ssh`. The module
//! reuses the same server infrastructure as the system SSH path - only the
//! connection establishment differs.
//!
//! # Architecture
//!
//! 1. Parse the `ssh://` URL via `SshConfig::from_url()`
//! 2. Apply CLI overrides from `EmbeddedSshOptions`
//! 3. Resolve the host, connect, and authenticate using russh
//! 4. Open a channel and exec the remote `rsync --server` command
//! 5. Wrap the channel's async I/O in synchronous `Read`/`Write` adapters
//! 6. Hand off to `crate::server` for protocol negotiation and transfer
//!
//! # Upstream Reference
//!
//! - `main.c:do_cmd()` - SSH fork/exec and pipe setup (replaced by russh)
//! - `main.c:client_run()` - Role dispatch after SSH connection

use std::ffi::{OsStr, OsString};
use std::io::BufReader;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "tracing")]
use tracing::instrument;

use engine::batch::BatchWriter;
use rsync_io::ssh::embedded::{ChannelTransport, PUSH_UNREAD_LIMIT, SshConfig, UnreadInput};

use super::super::config::ClientConfig;
#[allow(unused_imports)] // REASON: used in tests
use super::super::config::EmbeddedSshOptions;
use super::super::error::{
    ClientError, invalid_argument_error, remote_exit_error, remote_shell_failed_error,
};
use super::super::progress::ClientProgressObserver;
use super::super::summary::ClientSummary;
use super::batch_support::{build_batch_context, build_batch_recording};
use super::flags;
use super::implied_source::implied_source_args_for_pull;
use super::invocation::{
    RemoteInvocationBuilder, RemoteOperands, RemoteRole, TransferSpec, determine_transfer_role,
};
use super::itemize_sink::ItemizeEventSink;
use super::operand_split::split_transfer_operands;
use super::reporting_side::{ReportingSide, local_failure_error};
use super::ssh_transfer::{
    convert_server_stats_to_summary, local_client_role, map_remote_exit, transfer_failure_error,
};
use super::version_exchange::version_exchange_failure;
use crate::exit_code::{ExitCode, finished_run_exit};
use crate::server::{ServerConfig, ServerRole, TransferProgressCallback, TransferProgressEvent};

/// Executes a transfer over the embedded SSH transport.
///
/// Entry point for `ssh://` URL transfers when the `embedded-ssh` feature is
/// enabled. Mirrors `run_ssh_transfer` but replaces the system SSH binary
/// with the russh-based pure-Rust transport.
///
/// # Arguments
///
/// * `config` - Client configuration with transfer options
/// * `observer` - Optional progress observer
/// * `batch_writer` - Optional batch recording writer
///
/// # Errors
///
/// Returns error if:
/// - URL parsing fails
/// - DNS resolution fails
/// - SSH connection or authentication fails
/// - Remote command execution fails
/// - Protocol negotiation fails
/// - Transfer execution fails
#[cfg_attr(
    feature = "tracing",
    instrument(skip(config, observer), name = "embedded_ssh_transfer")
)]
pub fn run_embedded_ssh_transfer(
    config: &ClientConfig,
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    let args = config.transfer_args();
    // upstream: main.c:1615-1617 - a remote source with a single operand sets
    // `argc = 0` ("no dest arg") rather than erroring, and options.c:2771-2772
    // has already inferred list-only from the operand count.
    let fallback_dest = std::ffi::OsString::from(".");
    let (sources, destination) = split_transfer_operands(args, config, &fallback_dest)?;

    let transfer_spec = determine_transfer_role(sources, destination)?;

    match transfer_spec {
        TransferSpec::Push {
            local_sources,
            remote_dest,
        } => run_embedded_push(config, &remote_dest, &local_sources, observer, batch_writer),
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => run_embedded_pull(config, &remote_sources, &local_dest, observer, batch_writer),
    }
}

/// Executes a push transfer (local -> remote) via embedded SSH.
fn run_embedded_push(
    config: &ClientConfig,
    remote_dest: &OsStr,
    local_sources: &[OsString],
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    // The embedded transport only handles `ssh://` operands (see the dispatch
    // in `run/mod.rs`), whose URL grammar is ASCII/percent-encoded, so the
    // lossy view is exact here. Raw-byte remote paths ride the `host:path`
    // subprocess path (`ssh_transfer`) instead.
    let (ssh_config, remote_path) = parse_ssh_url(&remote_dest.to_string_lossy(), config)?;
    let invocation_builder = RemoteInvocationBuilder::new(config, RemoteRole::Sender);
    let secluded = invocation_builder.build_secluded(&[OsStr::new(&remote_path)]);

    let mut server_config = build_server_config_for_generator(config, local_sources)?;
    server_config.connection.client_mode = true;
    server_config.connection.io_timeout = io_timeout_secs(config);
    server_config.connection.cvs_session = config.cvs_session().clone();
    server_config.connection.filter_rules =
        flags::build_wire_format_rules(config.filter_rules(), config.delete_excluded()).map_err(
            |e| invalid_argument_error(&format!("failed to build filter rules: {e}"), 12),
        )?;
    server_config.stop_at = config.stop_at();

    let batch_ctx = batch_writer.map(|bw| build_batch_context(config, bw));

    run_transfer_over_embedded_ssh(
        ssh_config,
        &secluded.command_line_args,
        &secluded.stdin_args,
        server_config,
        config.render_out_format_locally(),
        observer,
        batch_ctx,
    )
}

/// Executes a pull transfer (remote -> local) via embedded SSH.
fn run_embedded_pull(
    config: &ClientConfig,
    remote_sources: &RemoteOperands,
    local_dest: &OsStr,
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    let (ssh_config, paths) = parse_remote_operands_urls(remote_sources, config)?;
    let path_refs: Vec<&OsStr> = paths.iter().map(OsStr::new).collect();
    let invocation_builder = RemoteInvocationBuilder::new(config, RemoteRole::Receiver);
    let secluded = invocation_builder.build_secluded(&path_refs);

    let mut server_config = build_server_config_for_receiver(config, &[local_dest.to_owned()])?;
    server_config.connection.client_mode = true;
    server_config.connection.io_timeout = io_timeout_secs(config);
    server_config.connection.cvs_session = config.cvs_session().clone();
    server_config.connection.filter_rules =
        flags::build_wire_format_rules(config.filter_rules(), config.delete_excluded()).map_err(
            |e| invalid_argument_error(&format!("failed to build filter rules: {e}"), 12),
        )?;
    server_config.stop_at = config.stop_at();

    // upstream: main.c:1550-1553 - pull with a local --files-from forwards the
    // file's bytes back to the remote sender via the protocol stream.
    // Unconverted names when --iconv changed the forwarded list.
    let local_files_from = if config
        .files_from()
        .resolve_for(false, config.from0())
        .stage_local_bytes
    {
        let data =
            crate::client::remote::files_from_forwarding::read_local_files_from_for_forwarding(
                config,
            )?;
        server_config.connection.files_from_data = Some(data.wire);
        data.local
    } else {
        None
    };

    // upstream: main.c:1775,1799 / io.c:531,568 / flist.c:1391 - record each
    // requested source path (or each local --files-from entry) as an implied
    // include so the receiver rejects any unrequested name (CVE-2022-29154).
    server_config.connection.implied_source_args = implied_source_args_for_pull(
        config,
        &paths,
        local_files_from
            .as_deref()
            .or(server_config.connection.files_from_data.as_deref()),
    );

    let batch_ctx = batch_writer.map(|bw| build_batch_context(config, bw));

    run_transfer_over_embedded_ssh(
        ssh_config,
        &secluded.command_line_args,
        &secluded.stdin_args,
        server_config,
        config.render_out_format_locally(),
        observer,
        batch_ctx,
    )
}

/// What becomes of input that this side has not read yet: messages and requests on
/// a push, file data on a pull.
const fn unread_input(role: ServerRole) -> UnreadInput {
    match role {
        ServerRole::Generator => UnreadInput::KeepUpTo(PUSH_UNREAD_LIMIT),
        ServerRole::Receiver => UnreadInput::Wait,
    }
}

/// `--timeout` in seconds, `None` without one.
fn io_timeout_secs(config: &ClientConfig) -> Option<u32> {
    let secs = config.timeout().as_seconds()?.get();
    Some(u32::try_from(secs).unwrap_or(u32::MAX))
}

/// Parses an `ssh://` URL and applies CLI overrides from `EmbeddedSshOptions`.
fn parse_ssh_url(url: &str, config: &ClientConfig) -> Result<(SshConfig, String), ClientError> {
    let (mut ssh_config, remote_path) = SshConfig::from_url(url)
        .map_err(|e| invalid_argument_error(&format!("invalid ssh:// URL: {e}"), 1))?;

    apply_cli_overrides(&mut ssh_config, config)?;

    Ok((ssh_config, remote_path))
}

/// Parses remote operands (all `ssh://` URLs) and returns a single `SshConfig`.
fn parse_remote_operands_urls(
    operands: &RemoteOperands,
    config: &ClientConfig,
) -> Result<(SshConfig, Vec<String>), ClientError> {
    match operands {
        RemoteOperands::Single(url) => {
            let (ssh_config, path) = parse_ssh_url(&url.to_string_lossy(), config)?;
            Ok((ssh_config, vec![path]))
        }
        RemoteOperands::Multiple(urls) => {
            let mut ssh_config = None;
            let mut paths = Vec::with_capacity(urls.len());

            for url in urls {
                let (cfg, path) = parse_ssh_url(&url.to_string_lossy(), config)?;
                if let Some(ref existing) = ssh_config {
                    let existing: &SshConfig = existing;
                    if cfg.host != existing.host
                        || cfg.port != existing.port
                        || cfg.username != existing.username
                    {
                        return Err(invalid_argument_error(
                            "all ssh:// sources must use the same host, port, and user",
                            1,
                        ));
                    }
                } else {
                    ssh_config = Some(cfg);
                }
                paths.push(path);
            }

            Ok((ssh_config.expect("at least one URL in Multiple"), paths))
        }
    }
}

/// Applies CLI `--ssh-*` overrides and `--contimeout` fallback to an `SshConfig`.
///
/// `--ssh-connect-timeout` takes precedence over `--contimeout`. When neither
/// is set, `SshConfig`'s default (30s) is preserved. When `--contimeout` is
/// explicitly disabled (value 0), the connect timeout is set to zero, mirroring
/// how the subprocess SSH path handles `TransferTimeout::Disabled`.
///
/// upstream: options.c - `--contimeout` is forwarded as SSH's `-o ConnectTimeout`.
fn apply_cli_overrides(
    ssh_config: &mut SshConfig,
    config: &ClientConfig,
) -> Result<(), ClientError> {
    let mut ssh_connect_timeout_set = false;

    if let Some(opts) = config.embedded_ssh_config() {
        if !opts.ciphers.is_empty() {
            ssh_config.ciphers = Some(opts.ciphers.clone());
        }

        if let Some(timeout_secs) = opts.connect_timeout_secs {
            ssh_config.connect_timeout = Duration::from_secs(timeout_secs);
            ssh_connect_timeout_set = true;
        }

        if let Some(keepalive_secs) = opts.keepalive_interval_secs {
            ssh_config.keepalive_interval = if keepalive_secs == 0 {
                None
            } else {
                Some(Duration::from_secs(keepalive_secs))
            };
        }

        if !opts.identity_files.is_empty() {
            ssh_config.identity_files.clone_from(&opts.identity_files);
        }

        if opts.no_agent {
            ssh_config.use_agent = false;
        }

        if let Some(ref policy) = opts.strict_host_key_checking {
            use rsync_io::ssh::embedded::StrictHostKeyChecking;
            // An unrecognised value is refused rather than silently becoming
            // `ask`. Upstream reports `unsupported option` and counts a bad
            // option, terminating the run (readconf.c:1270-1275, :2611-2613);
            // exit 1 is its RERR_SYNTAX. Falling back to `ask` would swap the
            // operator's requested policy for a MORE interactive one, which in
            // an unattended transfer means a prompt nobody can answer.
            ssh_config.strict_host_key_checking =
                StrictHostKeyChecking::parse(policy).map_err(|unknown| {
                    invalid_argument_error(
                        &format!(
                            "unsupported --ssh-strict-host-key-checking value \"{}\"; expected one of {}",
                            unknown.0,
                            StrictHostKeyChecking::ACCEPTED_VALUES.join(", "),
                        ),
                        1,
                    )
                })?;
        }

        if opts.prefer_ipv6 {
            use rsync_io::ssh::embedded::IpPreference;
            ssh_config.ip_preference = IpPreference::PreferV6;
        }

        if let Some(port) = opts.port {
            ssh_config.port = port;
        }
    }

    // Apply --contimeout as fallback when --ssh-connect-timeout was not set.
    // This mirrors the subprocess SSH path (ssh_transfer.rs) where
    // config.connect_timeout().effective(30s) drives -o ConnectTimeout.
    if !ssh_connect_timeout_set {
        if let Some(duration) = config
            .connect_timeout()
            .effective(ssh_config.connect_timeout)
        {
            ssh_config.connect_timeout = duration;
        } else {
            // TransferTimeout::Disabled (--contimeout=0) - disable connect timeout.
            ssh_config.connect_timeout = Duration::ZERO;
        }
    }

    Ok(())
}

/// Connects, authenticates, and runs a transfer over the embedded SSH transport.
///
/// Delegates to `rsync_io::ssh::embedded::connect_and_exec` for the connection
/// lifecycle, then hands the sync I/O handles to the server infrastructure for
/// protocol negotiation and transfer execution.
fn run_transfer_over_embedded_ssh(
    ssh_config: SshConfig,
    invocation_args: &[OsString],
    stdin_args: &[OsString],
    server_config: ServerConfig,
    render_out_format_locally: bool,
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_ctx: Option<super::batch_support::BatchContext>,
) -> Result<ClientSummary, ClientError> {
    let remote_command = build_remote_command(invocation_args);

    let stdin_data = if stdin_args.is_empty() {
        None
    } else {
        let mut data = Vec::new();
        for arg in stdin_args {
            // as_encoded_bytes is the raw filesystem bytes on Unix (a no-op
            // conversion) so a non-UTF-8 remote path ships verbatim.
            data.extend_from_slice(arg.as_encoded_bytes());
            data.push(0);
        }
        data.push(0);
        Some(data)
    };

    let (reader, mut writer) = rsync_io::ssh::embedded::connect_and_exec(
        &ssh_config,
        &remote_command,
        stdin_data.as_deref(),
        unread_input(server_config.role),
    )
    // upstream: ssh prints its own diagnostic and exits 255, and the client
    // then fails as over any remote shell that died before the protocol
    // started (cleanup.c:165-171).
    .map_err(|e| {
        remote_shell_failed_error(
            e.ssh_stderr(),
            ExitCode::from_raw(255),
            local_client_role(server_config.role),
        )
    })?;

    let waker = reader.waker();
    let _wake_guard = crate::signal::register_io_waker(Arc::new(move || waker.interrupt()));
    let io_timeout = server_config.connection.io_timeout.map(u64::from);

    // upstream: io.c read_buf() uses 32KB read-ahead buffering.
    let mut reader = BufReader::with_capacity(32768, reader);
    let read_timeout = io_timeout.map(Duration::from_secs);
    reader.get_mut().set_read_timeout(read_timeout);

    let start = Instant::now();
    let batch_recording = batch_ctx.as_ref().map(|ctx| {
        let is_sender = server_config.role == ServerRole::Generator;
        build_batch_recording(ctx, is_sender)
    });

    // upstream: who_am_i() (rsync.c:1074) tags the final error with the local
    // role, as the subprocess transport does.
    let local_role = local_client_role(server_config.role);
    let mut handshake =
        crate::server::perform_handshake_with_max(&mut reader, &mut writer, server_config.protocol)
            .map_err(|e| version_exchange_failure(&e, None, local_role, io_timeout))?;
    let negotiated_protocol = handshake.protocol.as_u8();
    // The transfer has its own input buffer; what this one still holds comes
    // first.
    handshake.buffered.extend_from_slice(reader.buffer());
    let mut channel_reader = reader.into_inner();
    // upstream: options.c parse_arguments() - `set_io_timeout(io_timeout)`. The
    // transfer checks the timeout and sends keepalives.
    handshake.io_timeout = io_timeout;

    let mut adapter = observer.map(|obs| ServerProgressAdapter::new(obs, start));
    let progress: Option<&mut dyn TransferProgressCallback> = adapter
        .as_mut()
        .map(|a| a as &mut dyn TransferProgressCallback);
    // Mirror the subprocess-ssh transport (`ssh_transfer::drive`) so the embedded
    // russh client surfaces the same client-visible rows. On a push the local
    // side is the sender (Generator) and prints each file's `-v`/`-i`/out-format
    // line itself (upstream: sender.c:699,872 log_item(FCLIENT)); on a pull the
    // receiver prints its own default `-v`/`-i` output but, under a custom
    // `--out-format`, buffers metadata events the CLI renders. Without this sink
    // the russh transport dropped every itemize/out-format row.
    let wants_client_output = match server_config.role {
        ServerRole::Generator => {
            // upstream logs names whenever NAME >= 1 sets `stdout_format`
            // (options.c:2993-2996), which `-P` does without `-v`.
            server_config.flags.info_flags.itemize
                || logging::info_gte(logging::InfoFlag::Name, 1)
                || render_out_format_locally
        }
        ServerRole::Receiver => render_out_format_locally,
    };
    let mut itemize_sink = ItemizeEventSink::new(render_out_format_locally);
    // upstream: io.c:305-307 whine_about_eof() names stats.total_read, the raw
    // bytes read once buffered input started (io.c:1002).
    let bytes_read = Arc::new(AtomicU64::new(0));
    let fork_point = Arc::new(crate::server::ForkPoint::default());

    let transfer_result = crate::server::run_server_over_transport(
        server_config,
        handshake,
        Box::new(ChannelTransport::new(&mut channel_reader, &mut writer)),
        crate::server::ServerTransferHooks {
            progress,
            batch: batch_recording,
            itemize: if wants_client_output {
                Some(&mut itemize_sink as &mut dyn crate::server::ItemizeCallback)
            } else {
                None
            },
            bytes_read: Some(Arc::clone(&bytes_read)),
            fork_point: Some(Arc::clone(&fork_point)),
            ..Default::default()
        },
    );
    let side = ReportingSide::of(local_role, &fork_point);

    // Goodbye phase: drop the writer to signal EOF to the russh bridge
    // task, then bound how long we wait for the remote to ack the close.
    // A stalled remote channel here is the v0.6.1 200x-slowdown class of
    // regression - SSR-4 turns it into a typed timeout rather than a
    // multi-minute hang. The goodbye guard only fires when the underlying
    // transfer succeeded; a failed transfer carries the more informative
    // diagnostic and should not be masked by a shutdown-phase error.
    drop(writer);
    let collected_events = itemize_sink.take_events();
    // A bridge that ended the connection itself knows the reason; the transfer
    // only met a closed stream.
    let transfer_result =
        transfer_result.map_err(|error| channel_reader.limit_error().unwrap_or(error));
    // A server that has just been silent for the whole --timeout is not waited for
    // again. upstream: cleanup.c _exit_cleanup() polls the child and never waits.
    let timed_out = matches!(
        &transfer_result,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut
    );
    let goodbye_budget = if timed_out {
        Duration::ZERO
    } else {
        rsync_io::ssh::embedded::SSH_GOODBYE_TIMEOUT
    };
    let goodbye_outcome = channel_reader.wait_for_eof_with_timeout(goodbye_budget);
    // upstream: main.c:220-248 wait_process_with_flush() reaps the ssh child;
    // here the server's exit report stands in for its status. After a goodbye
    // timeout the bridge may still be stuck, so its report is not awaited.
    let remote_exit = if goodbye_outcome.is_ok() {
        channel_reader
            .wait_for_remote_exit(rsync_io::ssh::embedded::SSH_GOODBYE_TIMEOUT)
            .map(map_remote_exit)
    } else {
        None
    };
    let elapsed = start.elapsed();

    resolve_embedded_outcome(
        transfer_result.map(|stats| {
            let mut summary = convert_server_stats_to_summary(stats, elapsed);
            if !collected_events.is_empty() {
                summary = summary.with_events(collected_events);
            }
            summary.set_protocol_version(negotiated_protocol);
            summary
        }),
        goodbye_outcome,
        remote_exit,
        side,
        bytes_read.load(Ordering::Relaxed),
        io_timeout,
    )
}

/// Combines the local transfer result, the goodbye phase and the remote exit
/// report into the run's final outcome.
///
/// upstream: main.c client_run() returns the child's status and cleanup.c
/// _exit_cleanup() exits with it, so a remote rsync that fails also fails a run
/// whose local half succeeded ([`finished_run_exit`]). With no exit
/// report (`remote_exit == None`) the run is judged by the local result alone,
/// as before the report was read.
fn resolve_embedded_outcome(
    transfer: std::io::Result<ClientSummary>,
    goodbye: Result<(), rsync_io::ssh::embedded::SshError>,
    remote_exit: Option<ExitCode>,
    side: ReportingSide,
    bytes_received: u64,
    io_timeout: Option<u64>,
) -> Result<ClientSummary, ClientError> {
    match transfer {
        Ok(summary) => match goodbye {
            Ok(()) => {
                let own = summary.io_error_exit_code();
                match remote_exit.and_then(|remote| finished_run_exit(remote, own)) {
                    Some(code) => Err(remote_exit_error(code, side.exit_role())),
                    None => Ok(summary),
                }
            }
            Err(e) => Err(invalid_argument_error(
                &format!("embedded SSH goodbye phase failed: {e}"),
                ExitCode::Timeout.as_i32(),
            )),
        },
        // Same worst-wins resolution as the subprocess transport.
        Err(e) => match remote_exit {
            Some(code) => Err(transfer_failure_error(
                e,
                Some(code),
                side,
                bytes_received,
                io_timeout,
            )),
            None => Err(local_failure_error(&e, None, side, bytes_received, io_timeout)),
        },
    }
}

/// Builds the remote command string from invocation arguments.
fn build_remote_command(args: &[OsString]) -> String {
    args.iter()
        .map(|a| shell_escape(a.to_string_lossy().as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shell-escapes a string for safe inclusion in a remote command.
fn shell_escape(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./=".contains(c))
    {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Adapts a [`ClientProgressObserver`] to [`TransferProgressCallback`].
///
/// Identical to the adapter in `ssh_transfer.rs` - duplicated to keep
/// module independence while both converge on the same server infrastructure.
struct ServerProgressAdapter<'a> {
    observer: &'a mut dyn ClientProgressObserver,
    start: Instant,
    overall_transferred: u64,
}

impl<'a> ServerProgressAdapter<'a> {
    fn new(observer: &'a mut dyn ClientProgressObserver, start: Instant) -> Self {
        Self {
            observer,
            start,
            overall_transferred: 0,
        }
    }
}

impl TransferProgressCallback for ServerProgressAdapter<'_> {
    fn on_file_transferred(&mut self, event: &TransferProgressEvent<'_>) {
        use std::path::Path;
        use std::sync::Arc;

        self.overall_transferred += event.file_bytes;

        let client_event = super::super::summary::ClientEvent::from_progress(
            event.path,
            event.file_bytes,
            event.total_file_bytes,
            self.start.elapsed(),
            Arc::from(Path::new("")),
        );

        let update = super::super::progress::ClientProgressUpdate::from_transfer_event(
            client_event,
            event.files_done,
            event.files_remaining,
            event.total_files,
            event.total_file_bytes,
            self.overall_transferred,
            self.start.elapsed(),
            event.flist_eof,
        );

        self.observer.on_progress(&update);
    }
}

/// Builds server configuration for receiver role (pull transfer).
fn build_server_config_for_receiver(
    config: &ClientConfig,
    local_paths: &[OsString],
) -> Result<ServerConfig, ClientError> {
    let flag_string = flags::build_server_flag_string(config);
    let args: Vec<OsString> = local_paths.to_vec();

    let mut server_config =
        ServerConfig::from_flag_string_and_args(ServerRole::Receiver, flag_string, args)
            .map_err(|e| invalid_argument_error(&format!("invalid server config: {e}"), 1))?;

    server_config.flags.numeric_ids = crate::server::NumericIds::from_client(config.numeric_ids());
    server_config.flags.delete = config.delete_mode().is_enabled() || config.delete_excluded();
    server_config.file_selection.size_only = config.size_only();
    // upstream: options.c:3654-3692 - the alt-dest args (--compare-dest,
    // --copy-dest, --link-dest) live inside the `if (am_sender)` server_options
    // block, so on a pull they are never sent over the wire to the remote
    // sender; the local client IS the receiver and applies them itself in
    // try_dests_reg() (generator.c:1388). Carry them onto the local receiver
    // config here so the receiver hard-links / copies / skips unchanged files
    // against the reference dirs. Without this the russh pull transferred every
    // file whole, while the daemon pull hard-linked.
    server_config.reference_directories = config.reference_directories().to_vec();
    // upstream: backup.c:make_backup() runs on the receiver, invoked from
    // generator.c/receiver.c. `make_backups` rides in the compact flag string as
    // 'b' (options.c:3360-3361), so flags.backup is already set here; but
    // --backup-dir / --suffix are long-form values finalized in the local popt
    // parse (options.c:2918-2960) and never delivered onto the receiver config.
    // On a pull the local client IS the receiver, so carry backup_dir/backup_suffix
    // here - otherwise effective_backup_suffix() falls back to "~" and the backup
    // lands beside the file instead of in --backup-dir (local/daemon pulls kept
    // them and behaved correctly).
    server_config.backup_dir = config.backup_directory().map(std::path::Path::to_path_buf);
    server_config.backup_suffix = config
        .backup_suffix()
        .map(|s| s.to_string_lossy().into_owned());
    // upstream: --chmod is parsed into `chmod_modes` (options.c:2185) and is
    // never placed in server_options, so it is never forwarded to the remote
    // sender. On a pull the local client IS the receiver and applies the
    // modifiers itself as it reads each incoming flist entry (flist.c:1244-1245
    // recv_file_entry() -> tweak_mode()). Carry them onto the local receiver
    // config here; without this the russh (ssh://) pull left every regular file
    // at its source mode while local copies applied --chmod correctly.
    server_config.chmod = config.chmod().cloned();
    // upstream: options.c:3745-3746 - `--mkpath` is forwarded to the remote only
    // inside the `if (am_sender)` server_options block, so on a pull it never
    // rides the wire; the local client IS the receiver and creates the dest-arg
    // path chain itself in get_local_name() (main.c:791 make_path under mkpath).
    // Carry it onto the local receiver config here. Without this the russh
    // (ssh://) pull to a missing deep destination failed with "failed to create
    // destination root ... No such file or directory" while local copies honored
    // --mkpath.
    server_config.flags.mkpath = config.mkpath();
    // upstream: build_server_flag_string no longer packs the compact 'P' letter,
    // and 'D' now tracks devices only, so carry keep_partial and specials onto
    // the local half here (mirrors --partial / --specials|--no-specials which the
    // wire generator emits long-form).
    server_config.flags.partial = config.partial();
    server_config.flags.devices = config.preserve_devices();
    server_config.flags.specials = config.preserve_specials();
    server_config.flags.drop_devices = config.drop_devices();
    // upstream flist.c:flist_sort_and_clean prunes empty dirs on the receiver
    // (prune_empty_dirs && !am_sender); on a pull the local client IS the receiver,
    // and -m is never sent over the wire (options.c gates it on am_sender), so the
    // flag must be carried onto the local receiver config here.
    server_config.flags.prune_empty_dirs = config.prune_empty_dirs();
    // upstream generator.c:2165 never creates a directory absent at the
    // destination under --existing (ignore_non_existing); on a pull the local
    // client IS the receiver and --existing is a long-form-only flag absent from
    // the compact letter string, so carry it onto the local receiver config here.
    server_config.file_selection.existing_only = config.existing_only();
    // upstream generator.c:2198 skips any file already present at the destination
    // under --ignore-existing (`if (ignore_existing > 0 && statret == 0)` early
    // goto cleanup). options.c:3662-3663 forwards --ignore-existing to the remote
    // only inside the `if (am_sender)` server_options block, so on a pull it is
    // never sent over the wire; the local client IS the receiver and applies it
    // itself. Carry it onto the local receiver config here, mirroring
    // existing_only above. Without this the ssh:// pull re-transferred and
    // overwrote existing destination files instead of skipping them.
    server_config.file_selection.ignore_existing = config.ignore_existing();
    // upstream: options.c:3674-3677 forwards --temp-dir to the remote only inside
    // the `if (am_sender)` server_options block, so on a pull it is never sent
    // over the wire; the local client IS the receiver and stages the temp file
    // itself (receiver.c:434 open_tmpfile() honours tmpdir). Carry it onto the
    // local receiver config here - without this the ssh:// pull staged the temp
    // file in the destination directory, ignoring --temp-dir.
    server_config.temp_dir = config.temp_directory().map(std::path::Path::to_path_buf);
    // upstream rsync.c:745 adds ATTRS_SKIP_MTIME for `omit_dir_times && S_ISDIR`,
    // and generator.c:3279 gates need_retouch_dir_times on !omit_dir_times.
    // options.c:3376-3377 packs the compact 'O' into server_options only when
    // am_sender, so on a pull -O never rides the wire; the local client IS the
    // receiver and must apply it itself. Carry it onto the local receiver config
    // here - without this the ssh:// pull set directory mtimes from the source.
    server_config.flags.omit_dir_times = config.omit_dir_times();
    // upstream: options.c:2771-2772 / generator.c:2020 - a single source operand with
    // no destination implies list-only. On a pull the local client IS the
    // receiver and `list_only` is a long-form-only concern absent from the
    // compact letter string, so carry it onto the local receiver config here.
    // Mirrors the subprocess-ssh and daemon receiver builders; without it the
    // single-operand ssh:// pull renders the flist AND writes files.
    server_config.flags.list_only = config.list_only();
    // upstream: options.c:839 / receiver.c:887,1462-1495 - --delay-updates is a
    // plain receiver-side option (no am_sender gate) that stages updates into
    // the partial dir and renames them in the phase-2 sweep. options.c:3622-3628
    // forwards it to the remote only on a push; on a pull the local client IS the
    // receiver and the flag never rides the wire, so carry it here. Mirrors the
    // subprocess-ssh and daemon receiver builders; without it the ssh:// pull
    // updates files in place, defeating --delay-updates.
    server_config.write.delay_updates = config.delay_updates();
    server_config.write.delay_symlinks = config.delay_symlinks();
    // upstream: options.c:3656-3657 - `if (am_sender) { if (usermap) ... }`
    // forwards --usermap to the remote only on a push. On a pull the local
    // client IS the receiver and applies the uid name-map itself as it reads
    // the incoming id list (receiver/file_list/id_lists.rs). Carry it onto the
    // local receiver config here; without this the ssh:// pull silently ignored
    // --usermap while local and daemon pulls remapped ownership.
    server_config.user_mapping = config.user_mapping().cloned();
    // upstream: options.c:3659-3660 - `if (am_sender) { if (groupmap) ... }`
    // is the gid counterpart of --usermap above; same pull rationale.
    server_config.group_mapping = config.group_mapping().cloned();
    // upstream: options.c:3679-3680 - `if (am_sender && do_fsync) --fsync`.
    // --fsync is applied by the receiver, which fsync()s each committed file
    // (syscall.c do_fsync), so on a pull the local client IS the receiver and
    // must carry the flag; it rides the wire only on a push. The daemon pull
    // already sets this in apply_common_daemon_config; both ssh builders dropped
    // it, so the ssh:// pull never fsync'd its writes.
    server_config.write.fsync = config.fsync();
    // upstream: options.c:3728-3729 - `if (write_devices && am_sender)
    // --write-devices`. --write-devices makes the receiver write file content
    // in-place into an existing device node (receiver.c: write_devices &&
    // IS_DEVICE), so on a pull the local client IS the receiver and must carry
    // it; it rides the wire only on a push.
    server_config.write.write_devices = config.write_devices();
    // upstream: options.c:3371-3373 - `if (am_sender) { if (keep_dirlinks)
    // argstr[x++] = 'K'; }`. -K makes the receiver follow a symlink-to-dir at
    // the destination instead of clobbering it (receiver/directory/creation.rs),
    // so on a pull the local client IS the receiver and must carry the flag; the
    // compact 'K' letter is emitted only when the local side is the sender.
    server_config.flags.keep_dirlinks = config.keep_dirlinks();
    // upstream: options.c:3380-3384 - `if (am_sender) { if (fuzzy_basis) {
    // argstr[x++] = 'y'; ... } }`. -y/--fuzzy lets the receiver pick a similar
    // basis file for the delta, so on a pull the local client IS the receiver
    // and must carry the fuzzy level; the compact 'y' letter is emitted only
    // when the local side is the sender.
    server_config.flags.fuzzy_level = config.fuzzy_level();
    // upstream: options.c:3378-3379 - `if (am_sender) { ... if (omit_link_times)
    // argstr[x++] = 'J'; }`. -J/--omit-link-times skips a received symlink's
    // mtime (rsync.c:746 adds ATTRS_SKIP_MTIME for `omit_link_times &&
    // S_ISLNK`), so on a pull the local client IS the receiver and must carry
    // the flag; the compact 'J' letter is emitted only when the local side is
    // the sender. Without this the embedded-ssh pull set symlink mtimes from the
    // source while the local copy executor honoured -J.
    server_config.flags.omit_link_times = config.omit_link_times();
    // upstream: options.c:3422-3423 - `else if (preserve_executability &&
    // am_sender) argstr[x++] = 'E';`. -E/--executability copies the source
    // executability bits when perms are not otherwise preserved
    // (rsync.c:477), so on a pull the local client IS the receiver and must
    // carry the flag; the compact 'E' letter is emitted only when the local
    // side is the sender. Without this the embedded-ssh pull left files at their
    // existing mode while the local copy executor honoured -E.
    server_config.flags.preserve_executability = config.preserve_executability();

    // A custom `--out-format` makes the local receiver buffer a metadata event
    // per logged entry (instead of writing its own itemize string) so the client
    // can render the template - mirrors
    // `ssh_transfer::build_server_config_for_receiver` (InfoFlags::out_format_active).
    // `run_transfer_over_embedded_ssh` drains and renders these events; without
    // this the ssh:// pull dropped every custom `--out-format` row.
    server_config.flags.info_flags.out_format_active = config.render_out_format_locally();
    // upstream stdout_format_has_i - gates the receiver's `created directory`
    // notice on a dest-creating pull; true under `-i` or a `%i`-bearing custom
    // `--out-format`, false for a `%i`-less template.
    server_config.flags.info_flags.out_format_forwards_i = config.out_format_forwards_i();
    flags::apply_only_write_batch_for_receiver(config, &mut server_config);
    flags::apply_common_server_flags(config, &mut server_config);
    Ok(server_config)
}

/// Builds server configuration for generator role (push transfer).
///
/// Mirrors `ssh_transfer::build_server_config_for_generator`: the sender wires
/// `--files-from` so the file list is built from the requested entry list, not
/// from a recursive walk of the source operand.
fn build_server_config_for_generator(
    config: &ClientConfig,
    local_paths: &[OsString],
) -> Result<ServerConfig, ClientError> {
    let flag_string = flags::build_server_flag_string(config);
    let args: Vec<OsString> = local_paths.to_vec();

    let mut server_config =
        ServerConfig::from_flag_string_and_args(ServerRole::Generator, flag_string, args)
            .map_err(|e| invalid_argument_error(&format!("invalid server config: {e}"), 1))?;

    // upstream: io.c:1022-1050 / main.c:1176 - on a push the local client IS the
    // sender, so it paces its own outbound socket writes. Carry the parsed
    // `--bwlimit` rate onto the in-process generator config; the remote
    // receiver ignores its forwarded copy (main.c:1176).
    server_config.connection.bwlimit = config
        .bandwidth_limit()
        .map(super::super::config::BandwidthLimit::into_components);

    server_config.flags.numeric_ids = crate::server::NumericIds::from_client(config.numeric_ids());
    server_config.flags.delete = config.delete_mode().is_enabled() || config.delete_excluded();
    server_config.file_selection.size_only = config.size_only();
    // upstream: build_server_flag_string no longer packs the compact 'P' letter,
    // and 'D' now tracks devices only, so carry keep_partial and specials onto
    // the local half here (mirrors --partial / --specials|--no-specials which the
    // wire generator emits long-form).
    server_config.flags.partial = config.partial();
    server_config.flags.devices = config.preserve_devices();
    server_config.flags.specials = config.preserve_specials();
    server_config.flags.drop_devices = config.drop_devices();
    // upstream: --chmod is parsed into `chmod_modes` (options.c:2185) and is
    // never placed in server_options, so it is never forwarded to the remote
    // receiver. On a push the local client IS the sender and applies the
    // modifiers itself as it builds each outgoing flist entry (flist.c:2039-2040
    // send_file_name() -> tweak_mode()). Carry them onto the local generator
    // config here; without this the ssh push left every file at its source mode
    // while local copies and pulls applied --chmod correctly.
    server_config.chmod = config.chmod().cloned();

    // upstream: options.c:3140-3185 / main.c:1505-1506 - the local sender
    // resolves a single files-from fd: a local file (Stdin/LocalFile, or a
    // localhost:path hostspec opened locally) or the wire fd when the list is
    // hosted on the remote receiver (RemoteFile reads `--files-from=-`).
    let plan = config.files_from().resolve_for(true, config.from0());
    if let Some(path) = plan.sender_files_from_path {
        server_config.file_selection.files_from_path = Some(path);
        server_config.file_selection.files_from_stdin = plan.sender_reads_stdin;
        server_config.file_selection.from0 = plan.sender_from0;
    }
    // A custom `--out-format` makes the local sender emit an itemize row per
    // logged entry so the client can render the template - mirrors
    // `ssh_transfer::build_server_config_for_generator` (InfoFlags::out_format_active).
    server_config.flags.info_flags.out_format_active = config.render_out_format_locally();
    flags::apply_only_write_batch_for_sender(config, &mut server_config);

    flags::apply_common_server_flags(config, &mut server_config);
    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded (russh) pull receiver must carry the alt-dest reference
    /// directories onto its ServerConfig, exactly like the subprocess ssh and
    /// daemon receiver builders. On a pull the args are never forwarded to the
    /// remote sender (upstream options.c:3654-3692 gates them on am_sender), so
    /// the local receiver applies them itself in try_dests_reg()
    /// (generator.c:1388). Regression guard for the `ssh://` pull that hard-linked
    /// nothing because reference_directories was empty.
    #[test]
    fn embedded_receiver_config_propagates_reference_directories() {
        use crate::client::config::ReferenceDirectoryKind;

        let config = ClientConfig::builder()
            .compare_destination("/tmp/compare")
            .link_destination("/prev")
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.reference_directories.len(), 2);
        assert_eq!(
            server_config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Compare
        );
        assert_eq!(
            server_config.reference_directories[1].kind(),
            ReferenceDirectoryKind::Link
        );
        assert_eq!(
            server_config.reference_directories[1]
                .path()
                .to_str()
                .unwrap(),
            "/prev"
        );
    }

    /// The embedded (russh) pull receiver must carry --backup-dir / --suffix onto
    /// its ServerConfig. `make_backups` rides in the compact 'b' letter so
    /// flags.backup is set, but the backup directory and suffix are long-form
    /// values (upstream options.c:2918-2960) the local receiver applies itself in
    /// backup.c:make_backup(). Regression guard for the `ssh://` pull that wrote a
    /// "~" backup beside the file instead of into --backup-dir.
    #[test]
    fn embedded_receiver_config_propagates_backup_dir_and_suffix() {
        let config = ClientConfig::builder()
            .backup(true)
            .backup_directory(Some("/bak"))
            .backup_suffix(Some(".old"))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.backup);
        assert_eq!(
            server_config.backup_dir.as_deref(),
            Some(std::path::Path::new("/bak"))
        );
        assert_eq!(server_config.backup_suffix.as_deref(), Some(".old"));
    }

    /// Without --backup the receiver config carries no backup directory or suffix,
    /// so the backup path stays disabled.
    #[test]
    fn embedded_receiver_config_without_backup_has_no_backup_dir() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.backup);
        assert!(server_config.backup_dir.is_none());
        assert!(server_config.backup_suffix.is_none());
    }

    /// The embedded (russh) pull receiver must carry --ignore-existing onto its
    /// ServerConfig. Upstream generator.c:2198 skips existing dest files, and
    /// options.c:3662-3663 forwards the flag to the remote only when am_sender, so
    /// on a pull it never rides the wire. Regression guard for the `ssh://` pull
    /// that overwrote an existing destination file instead of skipping it.
    #[test]
    fn embedded_receiver_config_propagates_ignore_existing() {
        let config = ClientConfig::builder().ignore_existing(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.file_selection.ignore_existing);
    }

    /// Without --ignore-existing the receiver config leaves the flag clear.
    #[test]
    fn embedded_receiver_config_without_ignore_existing_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.file_selection.ignore_existing);
    }

    /// The embedded (russh) pull receiver must carry `--chmod` onto its
    /// ServerConfig. `--chmod` is never forwarded to the remote sender (upstream
    /// options.c:2185 parses it into `chmod_modes`, absent from server_options),
    /// so on a pull the local client IS the receiver and applies it itself
    /// (flist.c:1244-1245). Regression guard for the `ssh://` pull that left every
    /// regular file at its source mode instead of applying `--chmod`.
    #[test]
    fn embedded_receiver_config_propagates_chmod() {
        let modifiers = ::metadata::ChmodModifiers::parse("D2755,F640").expect("parse chmod spec");
        let config = ClientConfig::builder()
            .chmod(Some(modifiers.clone()))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.chmod.as_ref(), Some(&modifiers));
    }

    /// Without `--chmod` the embedded receiver config carries no chmod modifiers,
    /// so the destination mode is preserved exactly as sent.
    #[test]
    fn embedded_receiver_config_without_chmod_has_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.chmod.is_none());
    }

    /// A custom `--out-format` makes the embedded (russh) pull receiver buffer a
    /// metadata event per logged entry so the client renders the template,
    /// instead of writing its own itemize string - parity with
    /// `ssh_transfer::build_server_config_for_receiver`. Regression guard for the
    /// `ssh://` pull that dropped every custom `--out-format` row because the
    /// receiver never set `out_format_active` (so nothing was buffered) while the
    /// local render path suppressed the default output.
    #[test]
    fn embedded_receiver_config_propagates_out_format_active() {
        let config = ClientConfig::builder()
            .render_out_format_locally(true)
            .out_format_forwards_i(true)
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();
        assert!(server_config.flags.info_flags.out_format_active);
        assert!(server_config.flags.info_flags.out_format_forwards_i);
    }

    /// Without a custom `--out-format` the embedded receiver leaves
    /// `out_format_active` clear, so the receiver writes its own default
    /// `-v`/`-i` output directly.
    #[test]
    fn embedded_receiver_config_without_out_format_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();
        assert!(!server_config.flags.info_flags.out_format_active);
        assert!(!server_config.flags.info_flags.out_format_forwards_i);
    }

    /// A custom `--out-format` makes the embedded (russh) push sender emit an
    /// itemize row per logged entry so the client renders the template - parity
    /// with `ssh_transfer::build_server_config_for_generator`. Regression guard
    /// for the `ssh://` push that dropped every custom `--out-format` row.
    // WHY: --parallel-delta-scan never goes on the wire, so a push only scans
    // in parallel if this transport's in-process sender config carries it.
    // The remote-shell path once dropped it silently while the daemon and
    // embedded-ssh paths kept it.
    #[test]
    fn embedded_ssh_push_sender_config_carries_parallel_delta_scan() {
        let config = ClientConfig::builder().parallel_delta_scan(true).build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("src")]).unwrap();
        assert!(server_config.flags.parallel_delta_scan);
    }

    #[test]
    fn embedded_generator_config_propagates_out_format_active() {
        let config = ClientConfig::builder()
            .render_out_format_locally(true)
            .build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("src")]).unwrap();
        assert!(server_config.flags.info_flags.out_format_active);
    }

    /// Without a custom `--out-format` the embedded generator leaves
    /// `out_format_active` clear.
    #[test]
    fn embedded_generator_config_without_out_format_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("src")]).unwrap();
        assert!(!server_config.flags.info_flags.out_format_active);
    }

    /// The embedded (russh) pull receiver must carry `list_only` onto its
    /// ServerConfig for parity with the subprocess-ssh and daemon receiver
    /// builders. Upstream options.c:2771-2772 / generator.c:2020 - a single source
    /// operand with no destination implies list-only; it is a long-form-only
    /// concern the local receiver applies itself. Regression guard for the
    /// `ssh://` single-operand pull that rendered the flist AND wrote files.
    #[test]
    fn embedded_receiver_config_propagates_list_only() {
        let config = ClientConfig::builder().list_only(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.list_only);
    }

    /// The embedded (russh) pull receiver must carry `--delay-updates` onto its
    /// ServerConfig for parity with the subprocess-ssh and daemon receiver
    /// builders. Upstream options.c:839 / receiver.c:887 - a plain receiver-side
    /// option that stages updates and renames them in the phase-2 sweep; on a
    /// pull it never rides the wire. Regression guard for the `ssh://` pull that
    /// updated files in place, defeating --delay-updates.
    #[test]
    fn embedded_receiver_config_propagates_delay_updates() {
        let config = ClientConfig::builder().delay_updates(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.write.delay_updates);
    }

    /// The embedded (russh) pull receiver must carry --usermap onto its
    /// ServerConfig. Upstream options.c:3656-3657 forwards --usermap to the
    /// remote only when am_sender, so on a pull the local receiver applies the
    /// uid name-map itself (receiver/file_list/id_lists.rs).
    #[cfg(unix)]
    #[test]
    fn embedded_receiver_config_propagates_usermap() {
        let mapping = ::metadata::UserMapping::parse("*:5678").expect("parse usermap");
        let config = ClientConfig::builder()
            .user_mapping(Some(mapping.clone()))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.user_mapping.as_ref(), Some(&mapping));
    }

    /// The gid counterpart of --usermap (upstream options.c:3659-3660).
    #[cfg(unix)]
    #[test]
    fn embedded_receiver_config_propagates_groupmap() {
        let mapping = ::metadata::GroupMapping::parse("*:1234").expect("parse groupmap");
        let config = ClientConfig::builder()
            .group_mapping(Some(mapping.clone()))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.group_mapping.as_ref(), Some(&mapping));
    }

    /// The embedded (russh) pull receiver must carry --fsync onto its
    /// ServerConfig. Upstream options.c:3679-3680 forwards it to the remote only
    /// when am_sender, so on a pull the local receiver fsync()s its writes.
    #[test]
    fn embedded_receiver_config_propagates_fsync() {
        let config = ClientConfig::builder().fsync(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.write.fsync);
    }

    /// The embedded (russh) pull receiver must carry --write-devices onto its
    /// ServerConfig. Upstream options.c:3728-3729 forwards it to the remote only
    /// when am_sender.
    #[test]
    fn embedded_receiver_config_propagates_write_devices() {
        let config = ClientConfig::builder().write_devices(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.write.write_devices);
    }

    /// The embedded (russh) pull receiver must carry -K onto its ServerConfig.
    /// Upstream options.c:3371-3373 packs the compact 'K' only when am_sender.
    #[test]
    fn embedded_receiver_config_propagates_keep_dirlinks() {
        let config = ClientConfig::builder().keep_dirlinks(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.keep_dirlinks);
    }

    /// The embedded (russh) pull receiver must carry the fuzzy level onto its
    /// ServerConfig. Upstream options.c:3380-3384 packs the compact 'y' only
    /// when am_sender.
    #[test]
    fn embedded_receiver_config_propagates_fuzzy_level() {
        let config = ClientConfig::builder().fuzzy_level(2).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(server_config.flags.fuzzy_level, 2);
    }

    /// The embedded (russh) pull receiver must carry --temp-dir onto its
    /// ServerConfig. Upstream receiver.c:434 open_tmpfile() honours tmpdir, and
    /// options.c:3674-3677 forwards the flag to the remote only when am_sender,
    /// so on a pull it never rides the wire. Regression guard for the `ssh://`
    /// pull that staged temps in the destination directory.
    #[test]
    fn embedded_receiver_config_propagates_temp_dir() {
        let config = ClientConfig::builder()
            .temp_directory(Some("/var/tmp/rsync"))
            .build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert_eq!(
            server_config.temp_dir.as_deref(),
            Some(std::path::Path::new("/var/tmp/rsync"))
        );
    }

    /// Without --temp-dir the receiver config leaves temp_dir unset.
    #[test]
    fn embedded_receiver_config_without_temp_dir_stays_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.temp_dir.is_none());
    }

    /// The embedded (russh) pull receiver must carry --omit-dir-times onto its
    /// ServerConfig. Upstream rsync.c:745 skips a directory's mtime and
    /// generator.c:3279 gates the retouch pass; options.c:3376-3377 packs the
    /// compact 'O' only when am_sender, so on a pull it never rides the wire.
    /// Regression guard for the `ssh://` pull that set directory mtimes from the
    /// source.
    #[test]
    fn embedded_receiver_config_propagates_omit_dir_times() {
        let config = ClientConfig::builder().omit_dir_times(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.omit_dir_times);
    }

    /// Without --omit-dir-times the receiver config leaves the flag clear.
    #[test]
    fn embedded_receiver_config_without_omit_dir_times_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.omit_dir_times);
    }

    /// On an embedded-ssh pull the local client IS the receiver and applies
    /// --omit-link-times itself (upstream rsync.c:746). options.c:3378-3379
    /// packs the compact 'J' only when am_sender, so on a pull it must be
    /// carried onto the receiver config.
    #[test]
    fn embedded_receiver_config_propagates_omit_link_times() {
        let config = ClientConfig::builder().omit_link_times(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.omit_link_times);
    }

    /// Without --omit-link-times the receiver config leaves the flag clear.
    #[test]
    fn embedded_receiver_config_without_omit_link_times_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.omit_link_times);
    }

    /// On an embedded-ssh pull the local client IS the receiver and applies -E
    /// itself (upstream rsync.c:477). options.c:3422-3423 packs the compact
    /// 'E' only when am_sender, so on a pull it must be carried onto the
    /// receiver config.
    #[test]
    fn embedded_receiver_config_propagates_preserve_executability() {
        let config = ClientConfig::builder().executability(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.preserve_executability);
    }

    /// Without -E the receiver config leaves the flag clear.
    #[test]
    fn embedded_receiver_config_without_preserve_executability_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.preserve_executability);
    }

    /// The embedded (russh) pull receiver must carry `--mkpath` onto its
    /// ServerConfig. `--mkpath` is never forwarded to the remote sender (upstream
    /// options.c:3745-3746 gates it on am_sender), so on a pull the local client
    /// IS the receiver and creates the dest-arg path chain itself (main.c:791).
    /// Regression guard for the `ssh://` pull that failed against a missing deep
    /// destination while local copies honored `--mkpath`.
    #[test]
    fn embedded_receiver_config_propagates_mkpath() {
        let config = ClientConfig::builder().mkpath(true).build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(server_config.flags.mkpath);
    }

    /// Without `--mkpath` the embedded receiver config leaves the flag clear, so
    /// a missing destination parent stays a fatal error, matching upstream.
    #[test]
    fn embedded_receiver_config_without_mkpath_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.mkpath);
    }

    /// Without any of the receiver-only options the embedded receiver config
    /// leaves them clear, so a normal `ssh://` pull is unaffected.
    #[test]
    fn embedded_receiver_config_without_receiver_only_flags_stays_clear() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_receiver(&config, &[OsString::from("dest")]).unwrap();

        assert!(!server_config.flags.list_only);
        assert!(!server_config.write.delay_updates);
        assert!(!server_config.write.fsync);
        assert!(!server_config.write.write_devices);
        assert!(!server_config.flags.keep_dirlinks);
        assert_eq!(server_config.flags.fuzzy_level, 0);
        assert!(server_config.user_mapping.is_none());
        assert!(server_config.group_mapping.is_none());
    }

    /// On an `ssh://` (russh) push the local client IS the sender and applies
    /// `--chmod` itself as it builds each outgoing flist entry (upstream
    /// flist.c:2039-2040 send_file_name() -> tweak_mode()). `--chmod` is never
    /// forwarded to the remote receiver, so the generator config must carry the
    /// parsed modifiers. Regression guard for the embedded-ssh push that left
    /// every file at its source mode while local copies and pulls applied it.
    #[test]
    fn embedded_generator_config_propagates_chmod() {
        let modifiers = ::metadata::ChmodModifiers::parse("D2755,F640").expect("parse chmod spec");
        let config = ClientConfig::builder()
            .chmod(Some(modifiers.clone()))
            .build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("/tmp/source")]).unwrap();

        assert_eq!(server_config.chmod.as_ref(), Some(&modifiers));
    }

    /// Without `--chmod` the embedded generator config carries no chmod
    /// modifiers, so the source mode travels unchanged.
    #[test]
    fn embedded_generator_config_without_chmod_has_none() {
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_generator(&config, &[OsString::from("/tmp/source")]).unwrap();

        assert!(server_config.chmod.is_none());
    }

    #[test]
    fn shell_escape_simple_string() {
        assert_eq!(shell_escape("rsync"), "rsync");
        assert_eq!(shell_escape("--server"), "--server");
        assert_eq!(shell_escape("."), ".");
    }

    #[test]
    fn shell_escape_string_with_spaces() {
        assert_eq!(shell_escape("path with spaces"), "'path with spaces'");
    }

    #[test]
    fn shell_escape_string_with_quotes() {
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
    }

    #[test]
    fn build_remote_command_joins_args() {
        let args = vec![
            OsString::from("rsync"),
            OsString::from("--server"),
            OsString::from("--sender"),
            OsString::from("."),
            OsString::from("/path/to/data"),
        ];
        let cmd = build_remote_command(&args);
        assert_eq!(cmd, "rsync --server --sender . /path/to/data");
    }

    #[test]
    fn build_remote_command_escapes_special_chars() {
        let args = vec![OsString::from("rsync"), OsString::from("path with space")];
        let cmd = build_remote_command(&args);
        assert!(cmd.contains("'path with space'"));
    }

    #[test]
    fn apply_cli_overrides_ciphers() {
        let mut ssh_config = SshConfig::default();
        ssh_config.host("example.com");

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                ciphers: vec!["aes256-ctr".to_owned()],
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(ssh_config.ciphers, Some(vec!["aes256-ctr".to_owned()]));
    }

    #[test]
    fn apply_cli_overrides_timeout() {
        let mut ssh_config = SshConfig::default();

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                connect_timeout_secs: Some(10),
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(ssh_config.connect_timeout, Duration::from_secs(10));
    }

    #[test]
    fn apply_cli_overrides_disable_keepalive() {
        let mut ssh_config = SshConfig::default();
        assert!(ssh_config.keepalive_interval.is_some());

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                keepalive_interval_secs: Some(0),
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert!(ssh_config.keepalive_interval.is_none());
    }

    #[test]
    fn apply_cli_overrides_no_agent() {
        let mut ssh_config = SshConfig::default();
        assert!(ssh_config.use_agent);

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                no_agent: true,
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert!(!ssh_config.use_agent);
    }

    #[test]
    fn apply_cli_overrides_strict_host_key_yes() {
        let mut ssh_config = SshConfig::default();

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                strict_host_key_checking: Some("yes".to_owned()),
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(
            ssh_config.strict_host_key_checking,
            rsync_io::ssh::embedded::StrictHostKeyChecking::Yes,
        );
    }

    /// Every value upstream accepts survives the CLI override, `accept-new`
    /// included. It previously fell through to `Ask`, which turns an
    /// unattended transfer into a prompt nobody can answer.
    #[test]
    fn apply_cli_overrides_carries_every_accepted_strict_host_key_value() {
        use rsync_io::ssh::embedded::StrictHostKeyChecking as Policy;

        for (spelling, expected) in [
            ("yes", Policy::Yes),
            ("true", Policy::Yes),
            ("no", Policy::No),
            ("false", Policy::No),
            ("off", Policy::No),
            ("ask", Policy::Ask),
            ("accept-new", Policy::AcceptNew),
            ("ACCEPT-NEW", Policy::AcceptNew),
        ] {
            let mut ssh_config = SshConfig::default();
            let config = ClientConfig::builder()
                .embedded_ssh_config(Some(EmbeddedSshOptions {
                    strict_host_key_checking: Some(spelling.to_owned()),
                    ..Default::default()
                }))
                .build();

            apply_cli_overrides(&mut ssh_config, &config)
                .unwrap_or_else(|e| panic!("{spelling} rejected: {e}"));
            assert_eq!(
                ssh_config.strict_host_key_checking, expected,
                "value {spelling}"
            );
        }
    }

    /// An unrecognised value is a REJECTION carrying a diagnostic, not a
    /// silent downgrade to `ask`. The message must name the offending value
    /// so the operator can see which spelling was wrong.
    #[test]
    fn apply_cli_overrides_rejects_an_unknown_strict_host_key_value() {
        let mut ssh_config = SshConfig::default();
        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                strict_host_key_checking: Some("accept_new".to_owned()),
                ..Default::default()
            }))
            .build();

        let err = apply_cli_overrides(&mut ssh_config, &config)
            .expect_err("an unknown policy must be refused");
        let rendered = err.to_string();
        assert!(
            rendered.contains("accept_new"),
            "diagnostic must name the rejected value: {rendered}"
        );
        assert!(
            rendered.contains("accept-new"),
            "diagnostic must list the accepted values: {rendered}"
        );
        // The policy is left at its default rather than being downgraded.
        assert_eq!(
            ssh_config.strict_host_key_checking,
            rsync_io::ssh::embedded::StrictHostKeyChecking::Ask,
        );
    }

    #[test]
    fn apply_cli_overrides_port() {
        let mut ssh_config = SshConfig::default();

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                port: Some(2222),
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(ssh_config.port, 2222);
    }

    #[test]
    fn apply_cli_overrides_identity_files() {
        let mut ssh_config = SshConfig::default();
        let original_count = ssh_config.identity_files.len();
        assert!(original_count > 0);

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                identity_files: vec![std::path::PathBuf::from("/custom/key")],
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(ssh_config.identity_files.len(), 1);
        assert_eq!(
            ssh_config.identity_files[0],
            std::path::PathBuf::from("/custom/key")
        );
    }

    #[test]
    fn apply_cli_overrides_ipv6() {
        let mut ssh_config = SshConfig::default();

        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                prefer_ipv6: true,
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(
            ssh_config.ip_preference,
            rsync_io::ssh::embedded::IpPreference::PreferV6,
        );
    }

    #[test]
    fn apply_cli_overrides_none_is_noop() {
        let mut ssh_config = SshConfig::default();
        let original_port = ssh_config.port;
        let original_timeout = ssh_config.connect_timeout;

        let config = ClientConfig::builder().build();
        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");

        assert_eq!(ssh_config.port, original_port);
        assert_eq!(ssh_config.connect_timeout, original_timeout);
    }

    #[test]
    fn parse_ssh_url_basic() {
        let config = ClientConfig::builder().build();
        let (ssh_config, path) = parse_ssh_url("ssh://user@host/~/data", &config).unwrap();
        assert_eq!(ssh_config.host, "host");
        assert_eq!(ssh_config.username.as_deref(), Some("user"));
        assert_eq!(path, "~/data");
    }

    #[test]
    fn parse_ssh_url_invalid_scheme() {
        let config = ClientConfig::builder().build();
        let result = parse_ssh_url("http://host/path", &config);
        assert!(result.is_err());
    }

    #[test]
    fn parse_ssh_url_with_port() {
        let config = ClientConfig::builder().build();
        let (ssh_config, _) = parse_ssh_url("ssh://host:2222/path", &config).unwrap();
        assert_eq!(ssh_config.port, 2222);
    }

    #[test]
    fn parse_ssh_url_cli_port_overrides_url() {
        let config = ClientConfig::builder()
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                port: Some(3333),
                ..Default::default()
            }))
            .build();
        let (ssh_config, _) = parse_ssh_url("ssh://host:2222/path", &config).unwrap();
        assert_eq!(ssh_config.port, 3333);
    }

    #[test]
    fn parse_remote_operands_single() {
        let config = ClientConfig::builder().build();
        let operands = RemoteOperands::Single(OsString::from("ssh://user@host/~/data"));
        let (ssh_config, paths) = parse_remote_operands_urls(&operands, &config).unwrap();
        assert_eq!(ssh_config.host, "host");
        assert_eq!(paths, vec!["~/data"]);
    }

    #[test]
    fn parse_remote_operands_multiple_same_host() {
        let config = ClientConfig::builder().build();
        let operands = RemoteOperands::Multiple(vec![
            OsString::from("ssh://user@host/~/file1"),
            OsString::from("ssh://user@host/~/file2"),
        ]);
        let (ssh_config, paths) = parse_remote_operands_urls(&operands, &config).unwrap();
        assert_eq!(ssh_config.host, "host");
        assert_eq!(paths, vec!["~/file1", "~/file2"]);
    }

    #[test]
    fn parse_remote_operands_multiple_different_hosts_fails() {
        let config = ClientConfig::builder().build();
        let operands = RemoteOperands::Multiple(vec![
            OsString::from("ssh://user@host1/~/file1"),
            OsString::from("ssh://user@host2/~/file2"),
        ]);
        let result = parse_remote_operands_urls(&operands, &config);
        assert!(result.is_err());
    }

    #[test]
    fn run_embedded_ssh_transfer_rejects_insufficient_args() {
        let config = ClientConfig::builder()
            .transfer_args(vec!["ssh://host/path"])
            .build();
        let result = run_embedded_ssh_transfer(&config, None, None);
        assert!(result.is_err());
    }

    #[test]
    fn contimeout_applied_as_fallback_when_no_ssh_connect_timeout() {
        use super::super::super::TransferTimeout;
        use std::num::NonZeroU64;

        let mut ssh_config = SshConfig::default();
        let config = ClientConfig::builder()
            .connect_timeout(TransferTimeout::Seconds(NonZeroU64::new(15).unwrap()))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(ssh_config.connect_timeout, Duration::from_secs(15));
    }

    #[test]
    fn ssh_connect_timeout_takes_precedence_over_contimeout() {
        use super::super::super::TransferTimeout;
        use std::num::NonZeroU64;

        let mut ssh_config = SshConfig::default();
        let config = ClientConfig::builder()
            .connect_timeout(TransferTimeout::Seconds(NonZeroU64::new(60).unwrap()))
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                connect_timeout_secs: Some(10),
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(
            ssh_config.connect_timeout,
            Duration::from_secs(10),
            "--ssh-connect-timeout should take precedence over --contimeout"
        );
    }

    #[test]
    fn contimeout_disabled_sets_zero_timeout() {
        use super::super::super::TransferTimeout;

        let mut ssh_config = SshConfig::default();
        let original_timeout = ssh_config.connect_timeout;
        assert_ne!(
            original_timeout,
            Duration::ZERO,
            "precondition: default is non-zero"
        );

        let config = ClientConfig::builder()
            .connect_timeout(TransferTimeout::Disabled)
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(
            ssh_config.connect_timeout,
            Duration::ZERO,
            "--contimeout=0 should disable the connect timeout"
        );
    }

    #[test]
    fn contimeout_default_preserves_ssh_config_default() {
        use super::super::super::TransferTimeout;

        let mut ssh_config = SshConfig::default();
        let original_timeout = ssh_config.connect_timeout;

        let config = ClientConfig::builder()
            .connect_timeout(TransferTimeout::Default)
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert_eq!(
            ssh_config.connect_timeout, original_timeout,
            "default --contimeout should preserve SshConfig's default timeout"
        );
    }

    #[test]
    fn contimeout_with_embedded_ssh_config_but_no_ssh_timeout() {
        use super::super::super::TransferTimeout;
        use std::num::NonZeroU64;

        let mut ssh_config = SshConfig::default();
        let config = ClientConfig::builder()
            .connect_timeout(TransferTimeout::Seconds(NonZeroU64::new(25).unwrap()))
            .embedded_ssh_config(Some(EmbeddedSshOptions {
                no_agent: true,
                ..Default::default()
            }))
            .build();

        apply_cli_overrides(&mut ssh_config, &config).expect("overrides apply");
        assert!(!ssh_config.use_agent, "--ssh-no-agent should still apply");
        assert_eq!(
            ssh_config.connect_timeout,
            Duration::from_secs(25),
            "--contimeout should apply when --ssh-connect-timeout is not set"
        );
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    use rsync_io::ssh::embedded::RemoteExit;

    fn ok_summary() -> std::io::Result<ClientSummary> {
        Ok(ClientSummary::default())
    }

    fn resolve(
        transfer: std::io::Result<ClientSummary>,
        remote: Option<RemoteExit>,
    ) -> Result<ClientSummary, ClientError> {
        resolve_embedded_outcome(
            transfer,
            Ok(()),
            remote.map(map_remote_exit),
            ReportingSide::Sender,
            0,
            None,
        )
    }

    /// WHY: with a disk slower than the network, a pull that keeps what it has not
    /// read would hold whole files in memory, up to the limit of a push.
    #[test]
    fn only_a_push_keeps_unread_input() {
        assert!(matches!(unread_input(ServerRole::Receiver), UnreadInput::Wait));
        assert!(matches!(
            unread_input(ServerRole::Generator),
            UnreadInput::KeepUpTo(PUSH_UNREAD_LIMIT)
        ));
    }

    /// upstream: main.c:1576-1584 - a remote rsync exiting 23 fails the run
    /// with 23 even though the local half succeeded.
    #[test]
    fn remote_partial_transfer_fails_a_clean_local_run() {
        let err = resolve(ok_summary(), Some(RemoteExit::Status(23))).unwrap_err();
        assert_eq!(err.exit_code(), 23);
    }

    /// The remote side lost a source file (24) and this side could not write
    /// another (23): 24 would hide the file that is missing. A shell that
    /// failed keeps its own code.
    ///
    /// upstream: cleanup.c check_vanished_status()
    #[test]
    fn a_remote_24_does_not_hide_a_local_partial_transfer() {
        let resolve_partial = |remote: u32| {
            let mut summary = ClientSummary::default();
            summary.set_io_error_exit_code(23);
            resolve(Ok(summary), Some(RemoteExit::Status(remote)))
                .unwrap_err()
                .exit_code()
        };
        assert_eq!(resolve_partial(24), 23);
        assert_eq!(resolve_partial(255), 255);
        let vanished = resolve(ok_summary(), Some(RemoteExit::Status(24))).unwrap_err();
        assert_eq!(vanished.exit_code(), 24);
        assert!(
            vanished.to_string().starts_with("rsync warning: "),
            "{vanished}"
        );
    }

    /// A remote shell that cannot find rsync exits 127 (RERR_CMD_NOTFOUND).
    #[test]
    fn remote_command_not_found_is_reported_as_127() {
        let err = resolve(ok_summary(), Some(RemoteExit::Status(127))).unwrap_err();
        assert_eq!(err.exit_code(), 127);
    }

    /// upstream: main.c:237-246 - a signal maps to RERR_TERMINATED (16), or to
    /// RERR_CRASHED (15) with a core dump.
    #[test]
    fn remote_signal_maps_to_terminated_or_crashed() {
        let killed = resolve(
            ok_summary(),
            Some(RemoteExit::Signal { core_dumped: false }),
        )
        .unwrap_err();
        assert_eq!(killed.exit_code(), ExitCode::Terminated.as_i32());
        let crashed =
            resolve(ok_summary(), Some(RemoteExit::Signal { core_dumped: true })).unwrap_err();
        assert_eq!(crashed.exit_code(), ExitCode::Crashed.as_i32());
    }

    /// A clean remote exit leaves a local failure's own code in place.
    #[test]
    fn local_failure_wins_over_a_clean_remote_exit() {
        let local = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let expected = ExitCode::from_io_error(&local).as_i32();
        assert_ne!(expected, 0);
        let err = resolve(Err(local), Some(RemoteExit::Status(0))).unwrap_err();
        assert_eq!(err.exit_code(), expected);
    }

    /// upstream: cleanup.c:165-171 - a remote status worse than the local
    /// failure wins.
    #[test]
    fn worse_remote_status_wins_over_a_local_failure() {
        let local = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe");
        assert!(ExitCode::from_io_error(&local).as_i32() < 23);
        let err = resolve(Err(local), Some(RemoteExit::Status(23))).unwrap_err();
        assert_eq!(err.exit_code(), 23);
    }

    /// With no exit report the run is judged by the local result alone.
    #[test]
    fn missing_exit_report_keeps_the_local_result() {
        assert!(resolve(ok_summary(), None).is_ok());
        assert!(resolve(ok_summary(), Some(RemoteExit::Status(0))).is_ok());
    }
}
