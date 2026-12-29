// Transfer stream setup, handshake result construction, and the
// run-server transfer-execution dispatch with per-transfer logging.
/// The session's connection as the transfer uses it.
struct TransferStreams {
    transport: Box<dyn fast_io::transport::Transport>,
    /// Whether the write side supports TCP shutdown (false for stdio/pipes).
    supports_tcp_shutdown: bool,
}

/// Wraps a plaintext TCP write clone into the daemon-sender's byte sink.
///
/// The writer blocks, so on Unix only a sender that may use SEND_ZC takes it; see
/// [`session_transport`].
///
/// When `zero_copy_policy` permits SEND_ZC on Unix - which
/// [`fast_io::send_zc_policy_permits`] answers - the socket fd is handed to
/// [`fast_io::socket_writer_from_fd_zero_copy`], which returns an io_uring
/// writer when SEND_ZC can run and otherwise a plain fd writer. In the plain
/// case the `TcpStream` writer is kept instead, so a kernel without the opcode
/// (or without io_uring) takes exactly the pre-SEND_ZC path. The `TcpStream` is
/// kept alive alongside an io_uring writer (the factory borrows the fd but does
/// not take ownership), so the fd stays valid for the transfer's lifetime.
///
/// Only `Enabled`, from the daemon's own `--zero-copy` or
/// `OC_RSYNC_ZERO_COPY=on`, reaches the factory. `Disabled` and the default
/// `Auto` keep the `TcpStream` writer: SEND_ZC is compiled in by default but
/// runtime opt-in, since default-on measured +44% wall time on a 2 GiB daemon
/// pull. On non-Unix there is no raw-fd path at all.
#[cfg(unix)]
fn daemon_socket_writer(
    write_stream: TcpStream,
    zero_copy_policy: fast_io::ZeroCopyPolicy,
) -> Box<dyn Write + Send> {
    use std::os::unix::io::AsRawFd;

    if !fast_io::send_zc_policy_permits(zero_copy_policy) {
        return Box::new(write_stream);
    }

    // 64 KiB matches the `MultiplexWriter` frame buffer; the factory only uses
    // it to size the fallback writer's internal buffer. The fd is borrowed, not
    // owned, so `write_stream` is moved into the sink to keep it valid.
    let fd = write_stream.as_raw_fd();
    match fast_io::socket_writer_from_fd_zero_copy(fd, 64 * 1024, zero_copy_policy) {
        // The factory degraded to a plain fd writer: the stock `TcpStream`
        // writer does the same job, so keep the unchanged default path.
        Ok(fast_io::IoUringOrStdSocketWriter::Std(_)) | Err(_) => Box::new(write_stream),
        Ok(zc) => Box::new(ZeroCopyTcpWriter {
            writer: zc,
            _socket: write_stream,
        }),
    }
}

/// Non-Unix: no raw-fd zero-copy path; keep the current `TcpStream` writer.
#[cfg(not(unix))]
fn daemon_socket_writer(
    write_stream: TcpStream,
    _zero_copy_policy: fast_io::ZeroCopyPolicy,
) -> Box<dyn Write + Send> {
    Box::new(write_stream)
}

/// Pairs the zero-copy socket writer with the `TcpStream` whose fd it borrows.
///
/// `fast_io::socket_writer_from_fd_zero_copy` does not take ownership of the fd,
/// so the `TcpStream` must outlive the writer. Holding both here ties their
/// lifetimes together: dropping this struct drops the writer first, then closes
/// the socket. Every `Write` call delegates to the inner zero-copy writer, so
/// the framed bytes are unchanged.
#[cfg(unix)]
struct ZeroCopyTcpWriter {
    writer: fast_io::IoUringOrStdSocketWriter,
    _socket: TcpStream,
}

#[cfg(unix)]
impl Write for ZeroCopyTcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// Sets up the connection for the transfer engine, or sends an error and returns
/// `None`.
fn setup_transfer_streams(
    ctx: &mut ModuleRequestContext<'_>,
    role: ServerRole,
    zero_copy_policy: fast_io::ZeroCopyPolicy,
) -> io::Result<Option<TransferStreams>> {
    let stream = ctx.reader.get_mut();
    stream.set_nodelay(true)?;
    match session_transport(stream, role, zero_copy_policy) {
        Ok(transport) => Ok(Some(TransferStreams {
            transport,
            supports_tcp_shutdown: !stream.is_stdio(),
        })),
        Err(err) => {
            let error = AtError::message(format!("failed to clone stream: {err}"));
            send_error(stream, &error, SessionExit::Aborted, ctx.session_exit_code)?;
            Ok(None)
        }
    }
}

/// The transport over another handle of the session's socket.
///
/// Both directions of a socket are polled together: the session takes the
/// client's data while it waits to write, and no more of it than fits into one
/// fixed buffer. What a slow disk cannot take yet stays with the client.
///
/// The handles of a socket share its blocking mode, so a writer that must block
/// cannot be paired with polled reads. A sender that may use `SEND_ZC` therefore
/// blocks in both directions; the client reads all the time, so its writes end.
/// A stdio session (a daemon started over a remote shell) blocks as well: std
/// may hold bytes of its standard input that a poll does not see.
///
/// upstream: io.c `perform_io()`, main.c start_server() `set_nonblocking()`
#[cfg(unix)]
fn session_transport(
    stream: &DaemonStream,
    role: ServerRole,
    zero_copy_policy: fast_io::ZeroCopyPolicy,
) -> io::Result<Box<dyn fast_io::transport::Transport>> {
    use fast_io::transport::{BlockingStreams, FdTransport};

    if stream.is_stdio() {
        return Ok(Box::new(BlockingStreams::new(io::stdin(), io::stdout())));
    }
    // The QUIC front process relays the connection over a Unix socketpair.
    #[cfg(feature = "quic")]
    if let Some(relay) = stream.quic_relay_stream() {
        return Ok(Box::new(FdTransport::socket(relay.try_clone()?)?));
    }
    let tcp = stream
        .tcp_stream()
        .expect("non-stdio stream has tcp_stream");
    if role == ServerRole::Generator && fast_io::send_zc_policy_permits(zero_copy_policy) {
        return Ok(Box::new(BlockingStreams::new(
            tcp.try_clone()?,
            daemon_socket_writer(tcp.try_clone()?, zero_copy_policy),
        )));
    }
    Ok(Box::new(FdTransport::socket(tcp.try_clone()?)?))
}

/// On Windows every connection blocks.
#[cfg(not(unix))]
fn session_transport(
    stream: &DaemonStream,
    _role: ServerRole,
    zero_copy_policy: fast_io::ZeroCopyPolicy,
) -> io::Result<Box<dyn fast_io::transport::Transport>> {
    use fast_io::transport::BlockingStreams;

    if stream.is_stdio() {
        return Ok(Box::new(BlockingStreams::new(io::stdin(), io::stdout())));
    }
    let tcp = stream
        .tcp_stream()
        .expect("non-stdio stream has tcp_stream");
    Ok(Box::new(BlockingStreams::new(
        tcp.try_clone()?,
        daemon_socket_writer(tcp.try_clone()?, zero_copy_policy),
    )))
}

/// Builds the handshake result for the transfer.
fn build_handshake_result(
    reader: &BufReader<DaemonStream>,
    negotiated_protocol: Option<ProtocolVersion>,
    client_args: Vec<String>,
    io_timeout: Option<NonZeroU64>,
) -> HandshakeResult {
    let final_protocol = negotiated_protocol.unwrap_or(ProtocolVersion::V30);
    let buffered_data = reader.buffer().to_vec();

    HandshakeResult {
        protocol: final_protocol,
        buffered: buffered_data,
        compat_exchanged: false,
        client_args: Some(client_args),
        // upstream: clientserver.c:1333-1334 - the reconciled minimum of the
        // client's forwarded `--timeout` and the module's `timeout` directive,
        // which is what `main.c:1430` then advertises as `MSG_IO_TIMEOUT`.
        io_timeout: io_timeout.map(NonZeroU64::get),
        negotiated_algorithms: None,
        compat_flags: None,
        checksum_seed: 0,
    }
}

/// What a daemon transfer records for the report of a failure that ends it.
#[derive(Default)]
struct FatalReportState {
    /// Set once the transfer itself has logged the cause and trailer.
    logged: AtomicBool,
    /// Marked when a receiving module crosses upstream's receiver/generator
    /// fork, which decides the process the trailer names.
    /// upstream: main.c:1141 do_recv()
    fork_point: Arc<core::server::ForkPoint>,
    /// The root of the served module, which no reported name may show.
    module_root: Option<core::server::ServedRoot>,
}

/// Runs the daemon server body over `transport`.
///
/// `daemon_log` carries the per-file FLOG sink for a module with
/// `transfer logging = yes`; `report` receives the fork marker and whether
/// the failure was logged. Every other hook stays `None` on the daemon path.
fn run_daemon_transfer(
    config: ServerConfig,
    handshake: HandshakeResult,
    transport: Box<dyn fast_io::transport::Transport>,
    daemon_log: Option<DaemonLog>,
    log_sink: Option<&SharedLogSink>,
    report: &FatalReportState,
) -> ServerResult {
    // upstream: clientserver.c:1218 - a socket daemon clears `msgs2stderr`, so
    // its fatal cause and log_exit() trailer travel to the client as MSG_ERROR
    // frames. The brand is the daemon binary's own, from argv[0].
    let role = config.role;
    // upstream: log.c:586-598 - rwrite() hands a daemon's message to logit()
    // before it frames it for the peer, so the log keeps the cause and trailer
    // even when the client exits on the first frame and its remote shell
    // takes this process down with it (cleanup.c:221-222 kill_all()).
    let fatal_report = move |error: &io::Error, code: i32| {
        let lines = fatal_lines(error, code, role, report);
        if let Some(log) = log_sink {
            log_fatal_lines(log, &lines);
            report.logged.store(true, Ordering::Relaxed);
        }
        lines
    };
    run_server_over_transport(
        config,
        handshake,
        transport,
        ServerTransferHooks {
            daemon_log,
            fork_point: Some(Arc::clone(&report.fork_point)),
            fatal_report: Some(&fatal_report),
            ..ServerTransferHooks::default()
        },
    )
}

/// Writes a fatal report's lines to the daemon log, each without its newline.
fn log_fatal_lines(log: &SharedLogSink, lines: &[Vec<u8>]) {
    for line in lines {
        log_raw_line(log, line.strip_suffix(b"\n").unwrap_or(line));
    }
}

/// The lines a daemon server reports for a transfer that `error` ended with
/// `code`: the cause, when upstream prints one, then the `rsync error:` trailer.
///
/// The trailer names the process upstream's `who_am_i()` would: a receiver is
/// the lone `Receiver` until the fork point is marked, and after it the
/// generator, the process upstream's fatal stat and %stat errors come from,
/// or the receiver child for its own commit failures. The brand is the daemon
/// binary's own, from argv[0].
///
/// A per-directory filter file is named relative to the module.
///
/// upstream: rsync.c:1074-1082 who_am_i(), main.c:1141 do_recv()
fn fatal_lines(
    error: &io::Error,
    code: i32,
    role: ServerRole,
    report: &FatalReportState,
) -> Vec<Vec<u8>> {
    let brand = branding::detect_brand(std::env::args_os().next().as_deref());
    let role = core::exit_code::server_who(role, &report.fork_point, error);
    let code = core::exit_code::ExitCode::from_raw(code);
    let in_module = filters::PerDirMergeStop::of(error).map(|stop| {
        let root = report.module_root.as_ref();
        stop.relative_to(&root.map_or_else(Vec::new, |root| vec![root.path(), root.canonical()]))
    });
    let error = in_module.as_ref().unwrap_or(error);
    core::exit_code::fatal_report_lines(error, code, role, brand)
}

/// Renders one per-file daemon transfer-log line into the module's `log format`.
///
/// This is the daemon's own `log_item(FLOG)` write (upstream `log.c:1146-1154`),
/// invoked once per processed entry by the transfer engine, in flist-index
/// order, before the transfer ends. The `%i` string is pre-rendered with the correct
/// direction glyph by the sending/receiving context; here the row's per-file
/// fields fill the module format alongside the constant connection fields.
/// A deletion row is upstream's `log_delete()` write instead (log.c:1207-1211).
struct DaemonFileLogWriter {
    log: SharedLogSink,
    fmt: String,
    /// upstream `logfile_format_has_o_or_i` (clientserver.c:867): whether a
    /// deletion renders through `fmt` or through the fixed `deleting %n`.
    fmt_has_o_or_i: bool,
    operation: TransferOperation,
    hostname: String,
    remote_addr: String,
    module_name: String,
    module_path: String,
    username: String,
    pid: u32,
}

impl DaemonFileLog for DaemonFileLogWriter {
    fn on_entry(&self, row: &DaemonLogRow) {
        // upstream: log.c:1207-1211 log_delete() falls back to "deleting %n" when
        // the format has neither %o nor %i; log.c:1151 log_item() writes no row
        // for an empty format.
        let (fmt, operation) = if row.deleted {
            let fmt = if self.fmt_has_o_or_i {
                self.fmt.as_str()
            } else {
                "deleting %n"
            };
            (fmt, TransferOperation::Delete)
        } else if self.fmt.is_empty() {
            return;
        } else {
            (self.fmt.as_str(), self.operation)
        };
        // upstream: log.c:975 `%t` renders timestring(time(NULL)) at the moment
        // the line is written; per-file lines flush right after the transfer.
        let timestamp = logging_sink::logfile::format_log_timestamp(SystemTime::now());
        let filename = row.name.to_string_lossy();
        let file_type = row.mode & 0o170_000;
        // upstream: log.c `case 'n'` appends `/` to a directory's name.
        let name = if file_type == 0o040_000 {
            format!("{filename}/")
        } else {
            filename.to_string()
        };
        // upstream: log.c `case 'L'` - the `hlink` argument wins; otherwise a
        // symlink shows its stored target.
        let hardlink = row.hardlink_target.as_deref().map(String::from_utf8_lossy);
        let symlink = row
            .symlink_target
            .as_deref()
            .filter(|_| file_type == 0o120_000)
            .map(std::path::Path::to_string_lossy);
        let link = match (&hardlink, &symlink) {
            (Some(target), _) => Some((" => ", target.as_ref())),
            (None, Some(target)) => Some((" -> ", target.as_ref())),
            (None, None) => None,
        };
        let path = log_fname(&row.dir.to_string_lossy(), &filename);
        let mtime = format_log_mtime(row.mtime);
        let permissions = permission_bits(row.mode);
        let log_ctx = LogFormatContext {
            operation,
            hostname: &self.hostname,
            remote_addr: &self.remote_addr,
            module_name: &self.module_name,
            username: &self.username,
            filename: &path,
            file_length: row.size,
            pid: self.pid,
            module_path: &self.module_path,
            timestamp: &timestamp,
            bytes_transferred: row.bytes_transferred,
            bytes_checksumed: row.bytes_checksummed,
            itemize_string: &row.itemize,
            name: &name,
            link,
            uid: row.uid,
            gid: row.gid,
            mtime: &mtime,
            permissions: &permissions,
            checksum: &row.checksum,
        };
        log_transfer(fmt, &log_ctx, &self.log);
    }

    fn on_message(&self, line: &[u8]) {
        // upstream: log.c:202 - logit() writes the message bytes behind the log
        // file's own timestamp and pid prefix.
        log_raw_line(&self.log, line);
    }
}

/// A transfer that a fatal error stopped.
#[derive(Clone, Copy)]
struct FailedTransfer {
    /// The code the session exits with.
    code: i32,
    /// Whether the client's data must still be read.
    /// [`core::server::receiver_reads_on`] decides it.
    reads_on: bool,
}

/// Executes the server transfer and logs the result.
///
/// When the module has `transfer_logging` enabled and a log sink is available,
/// a per-transfer log line is emitted using the module's configured format
/// string (or `DEFAULT_LOG_FORMAT` as fallback).
///
/// Returns the code the session exits with if the transfer ran to its end: 0,
/// or the RERR_* its I/O errors map to.
///
/// upstream: cleanup.c:232-237 maps the run's `io_error` and `got_xfer_error`
/// into the exit code; cleanup.c:244-245 has a daemon always call log_exit().
fn execute_transfer(
    ctx: &ModuleRequestContext<'_>,
    config: ServerConfig,
    handshake: HandshakeResult,
    transport: Box<dyn fast_io::transport::Transport>,
    role: ServerRole,
    module: &ModuleRuntime,
    auth_user: Option<&str>,
) -> Result<i32, FailedTransfer> {
    if let Some(log) = ctx.log_sink {
        // upstream: the daemon sender announces the walk with the FLOG-only
        // `building file list` (flist.c:2848) and the daemon receiver mirrors
        // it with `receiving file list` (flist.c:3226); both land in the
        // daemon log via rwrite()'s am_daemon branch (log.c:588-599).
        let banner = match role {
            ServerRole::Generator => "building file list",
            ServerRole::Receiver => "receiving file list",
        };
        log_message(log, &rsync_info!(banner).with_role(Role::Daemon));
    }

    // upstream: clientserver.c:863-866 - a module with `transfer logging = yes`
    // makes the daemon write one `log_item(FLOG)` line per processed file. Build
    // the per-file sink so the transfer engine can render each entry into the
    // module's `log format`; `%i` renders on the daemon path whenever the format
    // carries it, since `logfile_format_has_i` is set from the module format
    // independently of the client's `-i`.
    //
    // The writer exists whenever the daemon has a log sink, because upstream's
    // rwrite() (log.c:588) logs every diagnostic on `am_daemon` whether or not
    // the module has `transfer logging`; the per-file rows stay gated on it.
    let transfer_format = transfer_log_format(module);
    let daemon_log = ctx.log_sink.map(|log| {
        let fmt = transfer_format.unwrap_or_default();
        let operation = match role {
            ServerRole::Generator => TransferOperation::Send,
            ServerRole::Receiver => TransferOperation::Recv,
        };
        let writer = DaemonFileLogWriter {
            log: Arc::clone(log),
            fmt: fmt.to_string(),
            fmt_has_o_or_i: log_format_has(fmt, 'i') || log_format_has(fmt, 'o'),
            operation,
            hostname: ctx.host_display().to_string(),
            remote_addr: ctx.peer.to_string(),
            module_name: ctx.request.to_string(),
            module_path: fast_io::plain_path(&module.path).display().to_string(),
            // upstream: log.c `case 'u': n = auth_user;` - the name that passed
            // auth_server(), empty for an anonymous module.
            username: auth_user.unwrap_or_default().to_owned(),
            pid: std::process::id(),
        };
        DaemonLog {
            transfer_logging: transfer_format.is_some(),
            format_has_i: log_format_has(fmt, 'i'),
            log: SharedDaemonLog::new(writer),
        }
    });

    let report = FatalReportState {
        module_root: config.connection.served_root.clone(),
        ..FatalReportState::default()
    };
    let protocol = handshake.protocol.as_u8();
    let result = run_daemon_transfer(
        config,
        handshake,
        transport,
        daemon_log,
        ctx.log_sink,
        &report,
    );

    // Diagnostics emitted while the transfer ran go to the daemon log.
    //
    // upstream: log.c:586-598 `else if (am_daemon || logfile_name)` calls
    // `logit()` for EVERY code that reaches it, not for `FLOG` alone - `FLOG`
    // is merely the code that `return`s afterwards instead of also reaching
    // the stream switch. So a daemon that raises `FERROR` mid-session logs it
    // too, and a drain that took only `FLOG` would discard it: the message
    // would exist, be correct, and never be delivered.
    //
    // This runs after `run_daemon_transfer` returns, so anything the receiver
    // pipeline already framed to the peer through `drain_events_for_peer` is
    // gone from the buffer by now and cannot be logged twice. That ordering
    // also states the residual honestly: upstream's `rwrite()` reaches
    // `logit()` and then the `am_server` frame, feeding BOTH sinks, whereas a
    // drain removes - so on the receiver role an `FERROR` reaches the peer
    // instead of the log. Widening here can only add deliveries, never move
    // one.
    if let Some(log) = ctx.log_sink {
        log_pending_diagnostics(log);
    }

    match result {
        Ok(server_stats) => {
            let (io_error, got_xfer_error) = match &server_stats {
                ServerStats::Generator(stats) => (stats.io_error, stats.got_xfer_error),
                ServerStats::Receiver(stats) => (stats.io_error, stats.got_xfer_error),
            };
            let code = core::exit_code::io_error_exit_code(io_error, got_xfer_error).unwrap_or(0);
            // upstream: log.c:1224 - only the sender's totals are whole before
            // the run ends, so a receiver logs them only for a clean exit. The
            // end-of-run exit_cleanup(0) sets `am_server = 2`, which keeps a
            // nonzero code's trailer out of the log (cleanup.c:140-141,
            // log.c:1230).
            if let Some(log) = ctx.log_sink
                && (code == 0 || role == ServerRole::Generator)
            {
                // The per-file transfer-log lines are written by the transfer
                // engine's daemon-log hook (see `DaemonFileLogWriter`), one row
                // per processed entry in flist-index order - mirroring upstream's
                // per-file `log_item(FLOG)` (receiver.c:1424 / sender.c:884).
                // Only the totals trailer is emitted here.
                //
                // upstream: cleanup.c:243-247 - `am_daemon` always runs
                // log_exit(), whose FLOG totals trailer
                // `sent %s bytes  received %s bytes  total size %s`
                // (log.c:1225, plain `big_num()` digits) closes every
                // daemon transfer in the log.
                let (sent, received, total_size) = match &server_stats {
                    ServerStats::Generator(stats) => {
                        (stats.bytes_sent, stats.bytes_read, stats.total_size)
                    }
                    ServerStats::Receiver(stats) => (
                        stats.bytes_sent,
                        stats.bytes_received,
                        stats.total_source_bytes,
                    ),
                };
                let text = format!(
                    "sent {sent} bytes  received {received} bytes  total size {total_size}"
                );
                log_message(log, &rsync_info!(text).with_role(Role::Daemon));
            }
            Ok(code)
        }
        Err(err) => {
            // upstream: cleanup.c:129-134 - the session exits with the peer's
            // MSG_ERROR_EXIT value (io.c:2069) or its own RERR_*, and a
            // daemon logit()s the cause and the log_exit() trailer it reports
            // (log.c:586-598, log.c:1230-1246).
            let code = core::server::remote_exit_code(&err)
                .unwrap_or_else(|| core::server::error::rerr_for_io_error(&err));
            if let Some(log) = ctx.log_sink
                && code != 0
                && !report.logged.load(Ordering::Relaxed)
            {
                log_fatal_lines(log, &fatal_lines(&err, code, role, &report));
            }
            Err(FailedTransfer {
                code,
                reads_on: core::server::receiver_reads_on(&err, &report.fork_point, protocol),
            })
        }
    }
}
