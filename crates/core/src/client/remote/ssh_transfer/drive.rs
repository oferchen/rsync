//! Transfer drive and orchestration.
//!
//! Holds the public entry point ([`run_ssh_transfer`]) and the push/pull/proxy
//! drivers, including the connection-splitting transfer loop that runs the
//! server over the SSH pipes and reaps the remote child. This mirrors the flow
//! in upstream `main.c:do_cmd()` / `main.c:client_run()`.

use std::ffi::OsString;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[cfg(feature = "tracing")]
use tracing::instrument;

use engine::batch::BatchWriter;
use rsync_io::ssh::SshConnection;

use super::super::super::config::ClientConfig;
use super::super::super::error::{
    ClientError, invalid_argument_error, peer_error_exit_error, remote_exit_error,
};
use super::super::super::progress::ClientProgressObserver;
use super::super::super::summary::{ClientEvent, ClientSummary};
use super::super::batch_support::{BatchContext, build_batch_context, build_batch_recording};
use super::super::files_from_forwarding::read_local_files_from_for_forwarding;
use super::super::flags;
use super::super::implied_source::implied_source_args_for_pull;
use super::super::invocation::{RemoteRole, TransferSpec, determine_transfer_role};
use super::super::itemize_sink::ItemizeEventSink;
use super::super::operand_split::split_transfer_operands;
use super::super::reporting_side::{ReportingSide, local_failure_error};
use super::super::version_exchange::version_exchange_failure;
use super::connection::build_ssh_connection;
use super::exit_status::poll_cleanup_child_deferred;
use super::exit_status::{
    convert_server_stats_to_summary, finished_remote_shell_exit, own_exit_code, poll_cleanup_child,
};
use super::parse::{parse_remote_operands, parse_single_remote, remote_operand_source_paths};
use super::progress::ServerProgressAdapter;
use super::server_config::{build_server_config_for_generator, build_server_config_for_receiver};
use crate::exit_code::ExitCode;
use crate::message::Role;
use crate::server::{HandshakeResult, ServerConfig, ServerRole, TransferProgressCallback};

/// Maps the local client's server-infrastructure role to its trailer role.
///
/// upstream: who_am_i() (rsync.c:1074) - a client push runs under `am_sender`
/// (`[sender]`), a client pull is the pre-forked receiver (`[Receiver]`) until
/// the [`ReportingSide`] says it crossed the fork. The
/// client drives the server flow as a `ServerRole::Generator` on a push (local
/// sends) and as a `ServerRole::Receiver` on a pull (local receives), matching
/// the `is_sender = role == Generator` split used for batch recording.
pub(in crate::client::remote) const fn local_client_role(server_role: ServerRole) -> Role {
    match server_role {
        ServerRole::Generator => Role::Sender,
        ServerRole::Receiver => Role::PreForkReceiver,
    }
}

/// Ends the buffering of the version exchange: `handshake` takes what `reader`
/// has read ahead, and the transfer goes on with the bare connection.
fn end_version_exchange<R: Read>(handshake: &mut HandshakeResult, reader: BufReader<R>) -> R {
    handshake.buffered.extend_from_slice(reader.buffer());
    reader.into_inner()
}

/// Executes a transfer over SSH transport.
///
/// This is the main entry point for SSH-based remote transfers, mirroring
/// upstream `main.c:do_cmd()`. It:
/// 1. Determines push vs pull from operand positions
/// 2. Parses the remote operand
/// 3. Builds the remote rsync invocation (upstream: `options.c:server_options()`)
/// 4. Spawns an SSH connection (upstream: `main.c:do_cmd()`)
/// 5. Negotiates the protocol
/// 6. Executes the transfer using server infrastructure
///
/// # Arguments
///
/// * `config` - Client configuration with transfer options
/// * `observer` - Optional progress observer
///
/// # Returns
///
/// A summary of the transfer on success, or an error if any step fails.
///
/// # Errors
///
/// Returns error if:
/// - Remote operand parsing fails
/// - SSH connection fails
/// - Protocol negotiation fails
/// - Transfer execution fails
#[cfg_attr(
    feature = "tracing",
    instrument(skip(config, observer), name = "ssh_transfer")
)]
pub fn run_ssh_transfer(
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
        } => {
            let (invocation_args, ssh_host, ssh_user, ssh_port, stdin_args) =
                parse_single_remote(&remote_dest, config, RemoteRole::Sender)?;
            let connection = build_ssh_connection(
                ssh_user.as_deref(),
                &ssh_host,
                ssh_port,
                &invocation_args,
                config,
                &stdin_args,
            )?;
            run_push_transfer(config, connection, &local_sources, observer, batch_writer)
        }
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            // upstream: main.c:1775,1799 - each requested source path is
            // recorded as an implied include to validate the received flist.
            let implied_source_args = remote_operand_source_paths(&remote_sources)?;
            let (invocation_args, ssh_host, ssh_user, ssh_port, stdin_args) =
                parse_remote_operands(&remote_sources, config, RemoteRole::Receiver)?;
            let connection = build_ssh_connection(
                ssh_user.as_deref(),
                &ssh_host,
                ssh_port,
                &invocation_args,
                config,
                &stdin_args,
            )?;
            run_pull_transfer(
                config,
                connection,
                &[local_dest],
                &implied_source_args,
                observer,
                batch_writer,
            )
        }
    }
}

/// Executes a pull transfer (remote → local).
///
/// In a pull transfer, the local side acts as the receiver and the remote side
/// acts as the sender/generator. We reuse the server receiver infrastructure.
fn run_pull_transfer(
    config: &ClientConfig,
    connection: SshConnection,
    local_paths: &[OsString],
    source_paths: &[String],
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    // upstream: main.c:1548 - client_mode=true tells the server flow to send the
    // filter list after handshake + compat exchange (where recv_filter_list() is
    // called inside the server).
    let mut server_config = build_server_config_for_receiver(config, local_paths)?;
    server_config.connection.client_mode = true;
    server_config.connection.cvs_session = config.cvs_session().clone();
    server_config.connection.filter_rules =
        flags::build_wire_format_rules(config.filter_rules(), config.delete_excluded()).map_err(
            |e| invalid_argument_error(&format!("failed to build filter rules: {e}"), 12),
        )?;
    server_config.stop_at = config.stop_at();

    // upstream: main.c:1550-1553 - when pulling with --files-from pointing to a
    // local file or stdin, the receiver reads the file list locally and
    // forwards its bytes back to the remote sender via
    // `start_filesfrom_forwarding(filesfrom_fd)`. The remote sender consumes
    // the forwarded bytes through its protocol stream.
    // Unconverted names when --iconv changed the forwarded list.
    let local_files_from = if config
        .files_from()
        .resolve_for(false, config.from0())
        .stage_local_bytes
    {
        let data = read_local_files_from_for_forwarding(config)?;
        server_config.connection.files_from_data = Some(data.wire);
        data.local
    } else {
        None
    };

    // upstream: flist.c:1391 recv_file_entry() validates each received name
    // against these implied includes (CVE-2022-29154). Computed after staging
    // so a local --files-from folds each forwarded entry into the set.
    server_config.connection.implied_source_args = implied_source_args_for_pull(
        config,
        source_paths,
        local_files_from
            .as_deref()
            .or(server_config.connection.files_from_data.as_deref()),
    );

    let batch_ctx = batch_writer.map(|bw| build_batch_context(config, bw));

    let start = Instant::now();
    let mut adapter = observer.map(|obs| ServerProgressAdapter::new(obs, start));
    let progress: Option<&mut dyn TransferProgressCallback> = adapter
        .as_mut()
        .map(|a| a as &mut dyn TransferProgressCallback);
    // A custom `--out-format` makes the receiver buffer metadata events that the
    // CLI renders; otherwise the receiver prints its own default `-v`/`-i` output
    // to stdout and no events are collected.
    let (server_stats, negotiated_protocol, events) = run_server_over_ssh_connection(
        server_config,
        connection,
        progress,
        batch_ctx,
        config.render_out_format_locally(),
    )?;
    let elapsed = start.elapsed();

    let mut summary = convert_server_stats_to_summary(server_stats, elapsed);
    if !events.is_empty() {
        summary = summary.with_events(events);
    }
    summary.set_protocol_version(negotiated_protocol);
    Ok(summary)
}

/// Executes a push transfer (local → remote).
///
/// In a push transfer, the local side acts as the sender/generator and the
/// remote side acts as the receiver. We reuse the server generator infrastructure.
pub(super) fn run_push_transfer(
    config: &ClientConfig,
    connection: SshConnection,
    local_paths: &[OsString],
    observer: Option<&mut dyn ClientProgressObserver>,
    batch_writer: Option<Arc<Mutex<BatchWriter>>>,
) -> Result<ClientSummary, ClientError> {
    // upstream: client_mode=true ensures the filter list is sent after
    // handshake + compat exchange.
    let mut server_config = build_server_config_for_generator(config, local_paths)?;
    server_config.connection.client_mode = true;
    server_config.connection.cvs_session = config.cvs_session().clone();
    server_config.connection.filter_rules =
        flags::build_wire_format_rules(config.filter_rules(), config.delete_excluded()).map_err(
            |e| invalid_argument_error(&format!("failed to build filter rules: {e}"), 12),
        )?;
    server_config.stop_at = config.stop_at();

    let batch_ctx = batch_writer.map(|bw| build_batch_context(config, bw));

    let start = Instant::now();
    let mut adapter = observer.map(|obs| ServerProgressAdapter::new(obs, start));
    let progress: Option<&mut dyn TransferProgressCallback> = adapter
        .as_mut()
        .map(|a| a as &mut dyn TransferProgressCallback);
    let (server_stats, negotiated_protocol, events) = run_server_over_ssh_connection(
        server_config,
        connection,
        progress,
        batch_ctx,
        config.render_out_format_locally(),
    )?;
    let elapsed = start.elapsed();

    let mut summary = convert_server_stats_to_summary(server_stats, elapsed);
    // A custom `--out-format` collected per-file events for the CLI to render;
    // otherwise the sender already printed the default lines to stdout.
    if !events.is_empty() {
        summary = summary.with_events(events);
    }
    summary.set_protocol_version(negotiated_protocol);
    Ok(summary)
}

/// Runs server over an SSH connection using split read/write halves.
///
/// This uses `SshConnection::split` to obtain separate reader and writer handles,
/// avoiding the need for unsafe aliased mutable references.
///
/// When `batch_writer` is provided, the handshake is performed first, then the
/// batch header is written with negotiated protocol info, and the appropriate
/// I/O side is wrapped with a tee to record protocol bytes to the batch file.
///
/// upstream: `io.c:start_write_batch()` activates the tee after handshake,
/// recording either incoming (receiver) or outgoing (sender) protocol data.
///
/// After the transfer completes, the SSH child process is waited on and its exit
/// status is mapped to an rsync exit code. A non-zero status ends the run, as
/// [`crate::exit_code::finished_run_exit`] describes.
fn run_server_over_ssh_connection(
    config: ServerConfig,
    connection: SshConnection,
    progress: Option<&mut dyn crate::server::TransferProgressCallback>,
    batch_ctx: Option<BatchContext>,
    render_out_format_locally: bool,
) -> Result<(crate::server::ServerStats, u8, Vec<ClientEvent>), ClientError> {
    // upstream: io.c:898-899 reads got_kill_signal once the interrupted
    // poll returns; a multi-threaded client cannot rely on the signal
    // reaching the thread blocked on the wire, so the signal watcher shuts
    // the socketpair down instead (the daemon socket does the same,
    // module_list/connect/mod.rs register_shutdown_wake).
    let wire_shutdown = connection
        .wire_shutdown()
        .map_err(|e| invalid_argument_error(&format!("failed to split SSH connection: {e}"), 23))?;
    let (reader, mut writer, mut child_handle) = connection
        .split()
        .map_err(|e| invalid_argument_error(&format!("failed to split SSH connection: {e}"), 23))?;

    // upstream: io.c read_buf() uses 32KB read-ahead buffering. Without this,
    // each multiplex frame header (4 bytes) + payload triggers separate syscalls
    // on the SSH pipe.
    let mut reader = BufReader::with_capacity(32768, reader);

    // upstream: who_am_i() (rsync.c:1074) - the local client's role for any exit
    // diagnostic. Captured before `config` is consumed by the handshake so both
    // the handshake-failure and post-transfer child-exit paths can tag it.
    let local_role = local_client_role(config.role);

    let batch_recording = batch_ctx.as_ref().map(|ctx| {
        let is_sender = config.role == ServerRole::Generator;
        build_batch_recording(ctx, is_sender)
    });

    let mut handshake = match crate::server::perform_handshake_with_max(
        &mut reader,
        &mut writer,
        config.protocol,
    ) {
        Ok(h) => h,
        Err(e) => {
            // upstream: client_run() sets cleanup_child_pid before
            // setup_protocol() (main.c:1465-1477), so this exit polls the child
            // like any other: a status already available (a remote command
            // exiting 42, ssh failing with 255) outranks the handshake error.
            // Genuine ssh-transport diagnostics (auth failures, "connection
            // refused", "command not found") already reached the user: the
            // child inherits our stderr (upstream: pipe.c:68-83 piped_child()),
            // so the error built here carries only the exit status.
            let child_exit = poll_cleanup_child(child_handle);
            return Err(version_exchange_failure(&e, child_exit, local_role));
        }
    };

    // upstream: --contimeout - if watchdog already fired (timeout expired during
    // handshake), map to exit code 35 (RERR_CONTIMEOUT).
    if let Err(e) = child_handle.cancel_connect_watchdog() {
        return Err(invalid_argument_error(
            &format!("{e}"),
            crate::exit_code::ExitCode::ConnectionTimeout.as_i32(),
        ));
    }
    let negotiated_protocol = handshake.protocol.as_u8();
    let mut reader = end_version_exchange(&mut handshake, reader);

    // upstream: sender.c:699,872 log_item(FCLIENT) - on an SSH push the local
    // side is the sender (ServerRole::Generator) and prints each file's
    // client-visible line to its own stdout: the `-i` itemize row (built from
    // the iflags the remote receiver's generator writes over the wire,
    // generator.c:671-680) or, under plain `-v`, the bare `%n%L` name. The
    // remote generator never forwards either itself (log.c:1149 gates FCLIENT on
    // `!am_server`). A custom `--out-format` also wants the per-file rows even
    // without `-v`/`-i` so the client can render them; otherwise honor the plain
    // verbose/itemize gates (upstream: sender.c:555 `itemizing =
    // stdout_format_has_i`).
    //
    // On a pull the local side is the receiver, which prints its own default
    // `-v`/`-i` output to stdout and needs no callback - EXCEPT under a custom
    // `--out-format`, where it buffers metadata events the CLI renders, drained
    // into this callback after the receive loop (transfer/lib.rs receiver branch).
    // `-v` is not the gate: upstream logs names whenever NAME >= 1 sets
    // `stdout_format` (options.c:2993-2996), which `-P` does on its own.
    let wants_client_output = match config.role {
        ServerRole::Generator => {
            config.flags.info_flags.itemize
                || logging::info_gte(logging::InfoFlag::Name, 1)
                || render_out_format_locally
        }
        ServerRole::Receiver => render_out_format_locally,
    };
    let mut itemize_sink = ItemizeEventSink::new(render_out_format_locally);

    // upstream: io.c:305-307 whine_about_eof() names stats.total_read, the raw
    // bytes perform_io() read once buffered input started (io.c:1002).
    let bytes_read = Arc::new(AtomicU64::new(0));
    let fork_point = Arc::new(crate::server::ForkPoint::default());
    let wake_guard = wire_shutdown
        .and_then(|wire| crate::signal::register_io_waker(Arc::new(move || wire.shutdown())));
    let hooks = crate::server::ServerTransferHooks {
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
    };
    let transfer_result = reader.transport(&mut writer).and_then(|transport| {
        crate::server::run_server_over_transport(config, handshake, transport, hooks)
    });
    // The waker holds duplicates of the wire; release them before the
    // child is waited on, so closing our ends reaches it as end of file.
    drop(wake_guard);
    let side = ReportingSide::of(local_role, &fork_point);

    let stats = match transfer_result {
        Ok(stats) => stats,
        // upstream: cleanup.c:165-171 - a failed transfer ends in
        // _exit_cleanup(), which polls the child with WNOHANG and never waits.
        Err(transfer_error) => {
            let (child_exit, cleanup_guard) = poll_cleanup_child_deferred(child_handle);
            let cleanup_guard = cleanup_guard.map(|g| g.with_writer(writer));
            return Err(transfer_failure_error(
                transfer_error,
                child_exit,
                side,
                bytes_read.load(Ordering::Relaxed),
            )
            .with_cleanup_child(cleanup_guard));
        }
    };

    // Close the writer to signal EOF so the remote process can exit.
    drop(writer);

    let collected_events = itemize_sink.take_events();

    // upstream: main.c:1289/:1576 client_run() - a finished transfer waits for
    // the child (wait_process_with_flush()) and maps its status. The child
    // wrote its stderr straight to ours (see the handshake-failure path above),
    // so only the exit status is taken here.
    match finished_remote_shell_exit(child_handle.wait(), own_exit_code(&stats)) {
        None => Ok((stats, negotiated_protocol, collected_events)),
        // upstream: log.c:1220 log_exit() renders the winning child code
        // by its rerr_name tagged with the exiting process's role.
        Some(child_exit_code) => Err(remote_exit_error(child_exit_code, side.exit_role())),
    }
}

/// Resolves a failed transfer's final error from the local failure and the
/// remote-shell child's exit status.
pub(in crate::client::remote) fn transfer_failure_error(
    transfer_error: std::io::Error,
    child_exit_code: Option<ExitCode>,
    side: ReportingSide,
    bytes_received: u64,
) -> ClientError {
    // upstream: io.c:2069 - a received `MSG_ERROR_EXIT` ends in the
    // NORETURN `_exit_cleanup(val)`, so the peer's code IS the client's
    // exit code; upstream never reaches the child-status comparison
    // below on that path. Without this arm the abort surfaces as a
    // local `ConnectionAborted` and reports RERR_SOCKETIO (10) whatever
    // the server actually exited with.
    if let Some(code) = crate::server::remote_exit_code(&transfer_error) {
        return peer_error_exit_error(ExitCode::from_raw(code), side.exit_role());
    }
    if let Some(error) = crate::client::error::corrupt_fake_super_destination_error(&transfer_error)
    {
        return error;
    }
    local_failure_error(&transfer_error, child_exit_code, side, bytes_received, None)
}

#[cfg(test)]
mod version_exchange_tests {
    use super::*;

    /// WHY: the server may send more right behind its version. Bytes the buffer
    /// has read ahead and the transfer never sees shift everything after them.
    #[test]
    fn what_was_read_behind_the_version_reaches_the_transfer() {
        let sent = b"\x20\0\0\0more";
        let mut reader = BufReader::new(&sent[..]);
        let version = protocol::ProtocolVersion::V32;
        let mut handshake =
            crate::server::perform_handshake_with_max(&mut reader, &mut Vec::new(), version)
                .expect("version exchange");
        let rest = end_version_exchange(&mut handshake, reader);
        assert!(rest.is_empty(), "the buffer took everything");
        assert_eq!(handshake.buffered, b"more");
    }
}

#[cfg(test)]
mod transfer_failure_error_tests {
    use super::*;

    /// A client-side RERR_PROTOCOL abort keeps code 2 and its diagnostic even
    /// though the remote-shell child, seeing the pipes close, exits with the
    /// higher RERR_STREAMIO (12). Upstream's WNOHANG poll (cleanup.c:165-171)
    /// finds that child still running, so it reports 2 with the
    /// `filter rules are too modern for remote rsync.` text.
    #[test]
    fn local_protocol_abort_is_not_masked_by_the_child_eof() {
        let err = transfer_failure_error(
            protocol::protocol_violation("filter rules are too modern for remote rsync."),
            Some(ExitCode::StreamIo),
            ReportingSide::Sender,
            0,
        );
        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            err.cause_line(),
            Some("filter rules are too modern for remote rsync."),
            "{err}"
        );
        assert!(
            err.to_string()
                .starts_with("rsync error: protocol incompatibility (code 2) at "),
            "{err}"
        );
    }

    /// A rule refused out of a per-directory merge file keeps RERR_SYNTAX:
    /// upstream's text on its own line, then the code-1 trailer, though the
    /// child exits with the higher RERR_STREAMIO (exclude.c:133-137
    /// filter_rule_err()).
    #[test]
    fn local_syntax_abort_keeps_its_code_and_bare_text() {
        let err = transfer_failure_error(
            protocol::syntax_violation("unexpected end of filter rule: <rule from /a/.f>"),
            Some(ExitCode::StreamIo),
            ReportingSide::Sender,
            0,
        );
        assert_eq!(err.exit_code(), 1);
        assert_eq!(
            err.cause_line(),
            Some("unexpected end of filter rule: <rule from /a/.f>"),
            "{err}"
        );
        assert!(
            err.to_string()
                .starts_with("rsync error: syntax or usage error (code 1) at "),
            "{err}"
        );
        assert!(err.to_string().contains(" [sender="), "{err}");
    }

    /// A push sender refusing its own --checksum-choice keeps RERR_UNSUPPORTED
    /// and the refusal text: the remote receiver is still waiting for the file
    /// list, so upstream's WNOHANG poll (cleanup.c:165-171) never sees its
    /// later RERR_STREAMIO (checksum.c:637-639).
    #[test]
    fn local_refusal_keeps_its_code_over_the_child_eof() {
        let err = transfer_failure_error(
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Invalid checksum-choice for --checksum: none (0)",
            ),
            Some(ExitCode::StreamIo),
            ReportingSide::Sender,
            0,
        );
        assert_eq!(err.exit_code(), 4);
        assert_eq!(
            err.cause_line(),
            Some("Invalid checksum-choice for --checksum: none (0)")
        );
        assert!(
            err.to_string()
                .starts_with("rsync error: requested action not supported (code 4) at "),
            "{err}"
        );
    }

    /// Control: a failure of the stream itself means the peer went first, so
    /// its worse status wins (upstream: cleanup.c:169-170 takes the higher
    /// code).
    #[test]
    fn other_local_failures_still_take_the_worse_child_code() {
        let err = transfer_failure_error(
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe"),
            Some(ExitCode::StreamIo),
            ReportingSide::Sender,
            0,
        );
        assert_eq!(err.exit_code(), 12);
    }
}
