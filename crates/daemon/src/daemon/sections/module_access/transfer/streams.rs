// Transfer stream setup, handshake result construction, and the
// run-server transfer-execution dispatch with per-transfer logging.
/// Transfer stream pair: separate read and write handles for the transfer engine.
///
/// For TCP connections, both sides are cloned `TcpStream` handles pointing at
/// the same socket. For stdio connections (remote-shell daemon mode), the reader
/// wraps stdin and the writer wraps stdout.
struct TransferStreams {
    read: Box<dyn Read + Send>,
    write: Box<dyn Write + Send>,
    /// Whether the write side supports TCP shutdown (false for stdio/pipes).
    supports_tcp_shutdown: bool,
    /// Stop handle for the daemon-TCP background drain thread (#503).
    ///
    /// Present only for the socket path, where `read` wraps a
    /// [`DrainingReader`] whose background thread continuously drains the
    /// peer's send buffer during the delta phase to prevent the full-duplex
    /// write-write deadlock. `None` for stdio/pipe transports, which read the
    /// socket directly and cannot wedge. The caller stops this handle after
    /// the transfer engine returns and before the goodbye drain reads the
    /// socket via another clone.
    drain_handle: Option<DrainHandle>,
}

/// Decides whether the #503 background delta-drain thread should be armed.
///
/// The drain thread is anti-deadlock machinery for the bidirectional delta
/// phase (design doc Approach C). That phase only occurs when the client
/// actually requested a transfer, which it does by sending a non-empty argument
/// list after `@RSYNCD: OK`. When the post-`OK` argument read returns an empty
/// list the peer dropped the socket without requesting a transfer, so no delta
/// data flows and there is nothing to deadlock. Such a connection must NOT arm
/// the drain: its background thread would block reading a half-closed socket
/// clone, which on Windows never unblocks and hangs the daemon worker.
///
/// #6297: the drain is additionally gated to Unix. On Windows the drain thread
/// parks in a blocking `recv()` on the cloned socket that `SO_RCVTIMEO` does not
/// interrupt, so `stop_and_join()` never returns and every daemon connection
/// wedges at teardown (all four daemon-negotiation tests time out on the Windows
/// feature-flag jobs, on every branch commit, but pass on master). The #503
/// deadlock is a Unix-specific full-socket-buffer wedge, so on non-Unix the
/// daemon uses the raw read clone - byte-identical to master, which passes these
/// tests - and never spawns the drain thread.
#[cfg(unix)]
fn should_arm_delta_drain(client_args: &[String]) -> bool {
    !client_args.is_empty()
}

#[cfg(not(unix))]
fn should_arm_delta_drain(_client_args: &[String]) -> bool {
    false
}

/// Sets up the transfer streams for the transfer engine.
///
/// For TCP connections, configures TCP_NODELAY and clones the stream to get
/// independent read/write handles. For stdio connections (remote-shell daemon
/// mode), opens fresh stdin/stdout handles since the original pair is consumed
/// by the BufReader.
///
/// `arm_drain` gates the #503 background delta-drain thread: it is spawned only
/// when a real transfer will run (the client sent a non-empty argument list).
/// A connection whose post-`OK` argument read hit EOF - the peer dropped the
/// socket without ever requesting a transfer - carries no bidirectional delta
/// data, so it cannot hit the write-write deadlock the drain thread guards
/// against. Arming the drain for such a connection would spawn a thread that
/// blocks reading a half-closed socket clone; on Windows that thread's `recv`
/// on a `try_clone`d socket handle does not observe the peer's close and never
/// unblocks, wedging `stop_and_join()` and hanging the daemon worker. Reading
/// the socket directly on this degenerate path is byte-identical to the
/// pre-#503 behaviour and returns EOF promptly on every platform.
///
/// Wraps a plaintext TCP write clone into the daemon-sender's byte sink.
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

/// `zero_copy_policy` opts the daemon-sender's socket write side into the
/// io_uring `IORING_OP_SEND_ZC` transport when the write side is a plaintext
/// TCP socket and the daemon was started with zero-copy on. The zero-copy writer
/// substitutes the socket write of the same framed buffer, so the wire bytes
/// are identical; only the syscall path changes. `Auto` and `Disabled` - and
/// every stdio transport, and any kernel or build without SEND_ZC - keep the
/// current `TcpStream` writer unchanged.
///
/// Returns the transfer streams on success, or sends an error and returns `None`.
/// `deadline` is the session's transfer-phase idle timeout (`io_progress.rs`),
/// present only when upstream's `check_timeout()` would check at all. When it is
/// present both halves of the socket stamp its clock - the drain reader on every
/// successful read, [`writer_marking_progress`] on every successful write - so
/// idleness is measured as upstream's `MAX(last_io_out, last_io_in)` rather than
/// from reads alone.
fn setup_transfer_streams(
    ctx: &mut ModuleRequestContext<'_>,
    arm_drain: bool,
    zero_copy_policy: fast_io::ZeroCopyPolicy,
    deadline: Option<TransferDeadline>,
) -> io::Result<Option<TransferStreams>> {
    let stream = ctx.reader.get_mut();
    stream.set_nodelay(true)?;

    if stream.is_stdio() {
        // For stdio mode, the DaemonStream wraps a StdioPair (stdin + stdout).
        // The BufReader has consumed it, but the transfer engine needs separate
        // read/write handles. We open fresh stdin/stdout handles here - the
        // buffered data from the BufReader is captured in HandshakeResult.buffered
        // and chained ahead of stdin by run_server_with_handshake.
        // upstream: start_daemon(STDIN_FILENO, STDOUT_FILENO) uses the same
        // fds for both handshake and transfer.
        let stdin = io::stdin();
        let stdout = io::stdout();
        return Ok(Some(TransferStreams {
            read: Box::new(stdin),
            write: Box::new(stdout),
            supports_tcp_shutdown: false,
            // Stdio/pipe transports have independent read/write pipe buffers
            // and a peer in a separate process, so they cannot hit the
            // single-socket write-write deadlock (#503). Read the pipe
            // directly - no drain thread.
            drain_handle: None,
        }));
    }

    // QUIC transport (oc extension): the QUIC front process relays the
    // connection over a Unix socketpair, so the session splits it exactly like
    // a TCP socket. The relay has the same single-socket write-write deadlock
    // (#503) as TCP - the front process stops reading QUIC while the socket is
    // full - so it takes the same drain thread. The goodbye drain and
    // half-close work on the relay too; only SO_LINGER, which needs a
    // `TcpStream`, is skipped.
    #[cfg(all(unix, feature = "quic"))]
    if let Some(relay) = stream.quic_relay_stream() {
        let (read_stream, write_stream) = match (relay.try_clone(), relay.try_clone()) {
            (Ok(read), Ok(write)) => (read, write),
            (Err(err), _) | (_, Err(err)) => {
                return Err(io::Error::other(format!(
                    "failed to clone relay stream: {err}"
                )));
            }
        };
        if !arm_drain {
            return Ok(Some(TransferStreams {
                read: Box::new(read_stream),
                write: Box::new(write_stream),
                supports_tcp_shutdown: true,
                drain_handle: None,
            }));
        }
        let writer = writer_marking_progress(Box::new(write_stream), deadline.as_ref());
        let (draining_reader, drain_handle) = DrainingReader::new(read_stream, deadline);
        return Ok(Some(TransferStreams {
            read: Box::new(draining_reader),
            write: writer,
            supports_tcp_shutdown: true,
            drain_handle: Some(drain_handle),
        }));
    }

    let tcp = stream
        .tcp_stream()
        .expect("non-stdio stream has tcp_stream");

    let read_stream = match tcp.try_clone() {
        Ok(s) => s,
        Err(err) => {
            let error = AtError::message(format!("failed to clone stream: {err}"));
            send_error(
                ctx.reader.get_mut(),
                ctx.limiter,
                &error,
                SessionExit::Aborted,
                ctx.session_exit_code,
            )?;
            return Ok(None);
        }
    };

    let write_stream = match tcp.try_clone() {
        Ok(s) => s,
        Err(err) => {
            return Err(io::Error::other(format!(
                "failed to clone write stream: {err}"
            )));
        }
    };

    // #503: wrap the read-clone fd in a `DrainingReader` so a background thread
    // continuously drains the peer's send buffer during the delta phase. This
    // is the daemon-TCP-only anti-deadlock mechanism (design doc Approach C):
    // it keeps the peer's writes flowing so neither direction wedges on a full
    // socket buffer. The wrapper is a transparent byte pipe, so every wire byte
    // and the multiplex framing are unchanged. The `DrainHandle` is stopped by
    // the orchestrator before the goodbye drain reads the socket via another
    // clone (`ctx.reader`'s `DaemonStream`, a separate fd).
    //
    // `DrainingReader::new` arms only a bounded read timeout on this clone (NOT
    // non-blocking mode): an idle socket returns `TimedOut` and the drain loop
    // polls the stop flag instead of parking in a blocking `read()`, so
    // `DrainHandle::stop()` joins the thread promptly on every platform. It must
    // NOT use non-blocking mode: `read_stream`/`write_stream` share one open
    // file description, so a non-blocking flag would leak onto the write clone
    // and truncate the sender's writes (code 23). A read timeout leaks only
    // `SO_RCVTIMEO`, harmless to the write-only clone; the drain thread clears it
    // on exit so the goodbye clone reads a normal blocking socket.
    //
    // Armed only for a real transfer (`arm_drain`, i.e. the client sent a
    // non-empty argument list). An empty-args connection - the peer requested a
    // module then dropped the socket without sending a transfer request - has no
    // delta phase to deadlock, so it reads the socket directly and returns EOF
    // promptly (see the fn-level doc for the Windows wedge this avoids).
    // No drain thread means no tick that could observe an idle socket, so the
    // deadline has no consumer on this path and the writer is left unwrapped
    // rather than stamping a clock nobody reads. Both branches that land here
    // are outside upstream's timeout concern: an empty-args connection never
    // enters the transfer phase at all, and the non-Unix daemon has never armed
    // the drain (see `should_arm_delta_drain`).
    if !arm_drain {
        return Ok(Some(TransferStreams {
            read: Box::new(read_stream),
            // Plaintext TCP write side: opt into SEND_ZC when the client sent
            // `--zero-copy`. `supports_tcp_shutdown` is true on every path that
            // reaches here, so the plaintext gate is already satisfied.
            write: daemon_socket_writer(write_stream, zero_copy_policy),
            supports_tcp_shutdown: true,
            drain_handle: None,
        }));
    }

    let writer = writer_marking_progress(
        daemon_socket_writer(write_stream, zero_copy_policy),
        deadline.as_ref(),
    );
    let (draining_reader, drain_handle) = DrainingReader::new(read_stream, deadline);

    Ok(Some(TransferStreams {
        read: Box::new(draining_reader),
        write: writer,
        supports_tcp_shutdown: true,
        drain_handle: Some(drain_handle),
    }))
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

/// Runs the daemon server body via the threaded
/// [`run_server_with_handshake_adopting`].
///
/// `daemon_log` carries the per-file FLOG sink for a module with
/// `transfer logging = yes`; `report` receives the fork marker and whether
/// the failure was logged. Every other hook stays `None` on the daemon path.
fn run_daemon_transfer(
    config: ServerConfig,
    handshake: HandshakeResult,
    streams: &mut TransferStreams,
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
    run_server_with_handshake_adopting(
        config,
        handshake,
        &mut *streams.read,
        &mut *streams.write,
        ServerTransferHooks {
            daemon_log,
            fork_point: Some(Arc::clone(&report.fork_point)),
            fatal_report: Some(&fatal_report),
            input_is_drained: streams.drain_handle.is_some(),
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

/// Executes the server transfer and logs the result.
///
/// When the module has `transfer_logging` enabled and a log sink is available,
/// a per-transfer log line is emitted using the module's configured format
/// string (or `DEFAULT_LOG_FORMAT` as fallback).
///
/// Returns the code the session exits with: `Ok` for a transfer that ran to
/// its end (0, or the RERR_* its I/O errors map to), `Err` for one a fatal
/// error stopped.
///
/// upstream: cleanup.c:232-237 maps the run's `io_error` and `got_xfer_error`
/// into the exit code; cleanup.c:244-245 has a daemon always call log_exit().
fn execute_transfer(
    ctx: &ModuleRequestContext<'_>,
    config: ServerConfig,
    handshake: HandshakeResult,
    streams: &mut TransferStreams,
    role: ServerRole,
    module: &ModuleRuntime,
    auth_user: Option<&str>,
) -> Result<i32, i32> {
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

    // Use standard buffered I/O for daemon socket communication.
    // io_uring SEND blocks in submit_and_wait() during bidirectional protocol
    // exchanges (NDX_DONE, stats, goodbye) when TCP backpressure occurs,
    // causing 10-second hangs. Standard I/O handles partial writes correctly,
    // matching upstream rsync's socket I/O model.
    let report = FatalReportState {
        module_root: config.connection.served_root.clone(),
        ..FatalReportState::default()
    };
    let result = run_daemon_transfer(
        config,
        handshake,
        streams,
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
            Err(code)
        }
    }
}

#[cfg(test)]
mod request_limit_tests {
    //! How far requests go ahead of the answers, with and without the drain
    //! thread.

    use std::num::NonZeroU32;
    use std::sync::mpsc;

    use core::server::{perform_handshake_with_max, run_server_with_handshake};

    use super::*;

    const FILES: usize = 64;
    /// At [`BLOCK`] bytes a block, one request has about 2.2 KB of checksums.
    const OLD_LEN: usize = 256 * 1024;
    const BLOCK: u32 = 700;

    /// Bytes written since the last read, and the most there were.
    #[derive(Default)]
    struct Ahead {
        now: AtomicUsize,
        most: AtomicUsize,
    }

    /// One end of a connection that holds any number of bytes, so that only the
    /// limit decides how much is written before a read.
    struct End {
        output: Option<mpsc::Sender<Vec<u8>>>,
        input: Option<mpsc::Receiver<Vec<u8>>>,
        rest: io::Cursor<Vec<u8>>,
        ahead: Arc<Ahead>,
    }

    impl Write for End {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                // An empty chunk would read as the end of the input.
                return Ok(0);
            }
            let output = self.output.as_ref().expect("the writing half");
            output
                .send(buf.to_vec())
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            let now = self.ahead.now.fetch_add(buf.len(), Ordering::Relaxed) + buf.len();
            self.ahead.most.fetch_max(now, Ordering::Relaxed);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for End {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.ahead.now.store(0, Ordering::Relaxed);
            let read = self.rest.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            let input = self.input.as_ref().expect("the reading half");
            // A closed channel is the end of the input.
            self.rest = io::Cursor::new(input.recv().unwrap_or_default());
            self.rest.read(buf)
        }
    }

    /// Two connected sides, each as its reading and its writing half.
    fn connection() -> [(End, End, Arc<Ahead>); 2] {
        let (to_second, from_first) = mpsc::channel();
        let (to_first, from_second) = mpsc::channel();
        [(from_second, to_second), (from_first, to_first)].map(|(input, output)| {
            let ahead = Arc::new(Ahead::default());
            let half = |output, input| End {
                output,
                input,
                rest: io::Cursor::default(),
                ahead: Arc::clone(&ahead),
            };
            let (read, write) = (half(None, Some(input)), half(Some(output), None));
            (read, write, ahead)
        })
    }

    /// Updates [`FILES`] files and returns the most bytes the receiving side
    /// wrote before it read again.
    fn most_requests_ahead(drain_handle: Option<DrainHandle>) -> usize {
        let dir = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        for path in [&src, &dst] {
            std::fs::create_dir(path).expect("create dir");
        }
        for n in 0..FILES {
            std::fs::write(src.join(format!("f{n:02}")), b"new").expect("new file");
            std::fs::write(dst.join(format!("f{n:02}")), vec![b'o'; OLD_LEN]).expect("old file");
        }
        let mut source = src.into_os_string();
        source.push("/");
        let config = |role, path| {
            ServerConfig::from_flag_string_and_args(role, "-rte.LsfxCIvu".to_owned(), vec![path])
                .expect("config")
        };
        let sender_config = config(ServerRole::Generator, source);
        let mut config = config(ServerRole::Receiver, dst.clone().into_os_string());
        config.connection.client_mode = true;
        config.block_size = NonZeroU32::new(BLOCK);

        let [(read, write, ahead), (mut sender_read, mut sender_write, _)] = connection();
        let sender = thread::spawn(move || {
            let handshake = perform_handshake_with_max(
                &mut sender_read,
                &mut sender_write,
                ProtocolVersion::V32,
            )?;
            run_server_with_handshake(
                sender_config,
                handshake,
                &mut sender_read,
                sender_write,
                None,
                None,
                None,
            )
        });
        let mut streams = TransferStreams {
            read: Box::new(read),
            write: Box::new(write),
            supports_tcp_shutdown: false,
            drain_handle,
        };
        let handshake = perform_handshake_with_max(
            &mut *streams.read,
            &mut *streams.write,
            ProtocolVersion::V32,
        )
        .expect("version exchange");
        run_daemon_transfer(
            config,
            handshake,
            &mut streams,
            None,
            None,
            &FatalReportState::default(),
        )
        .expect("the receiving side ends");
        drop(streams);
        sender.join().expect("sender").expect("the sender ends");
        for n in 0..FILES {
            let copied = std::fs::read(dst.join(format!("f{n:02}"))).expect("copy");
            assert_eq!(copied, b"new", "file {n}");
        }
        ahead.most.load(Ordering::Relaxed)
    }

    /// WHY: nobody reads while this side writes, so more than a waiting sender
    /// takes could stop both for good. A daemon over a remote shell and every
    /// daemon on Windows is in this case.
    #[test]
    fn without_the_drain_thread_few_requests_go_ahead() {
        let most = most_requests_ahead(None);
        assert!(most <= 40_000, "{most} bytes went ahead");
    }

    /// WHY: with the drain thread no write can stop, and a small limit would
    /// only make a push over a connection with a delay slower.
    #[cfg(unix)]
    #[test]
    fn with_the_drain_thread_all_requests_go_ahead() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let socket = TcpStream::connect(address).expect("connect");
        let (_reader, handle) = DrainingReader::new(socket, None);
        let most = most_requests_ahead(Some(handle));
        assert!(most > 100_000, "only {most} bytes went ahead");
    }
}

#[cfg(test)]
mod delta_drain_gate_tests {
    //! Gating tests for the #503 delta-drain thread (`should_arm_delta_drain`).

    use super::should_arm_delta_drain;

    #[test]
    fn empty_client_args_do_not_arm_the_drain() {
        // Regression (#503, Windows CI): a peer that requested a module then
        // dropped the socket sends an empty argument list. That connection has
        // no delta phase, so it must read the socket directly rather than spawn
        // a drain thread that hangs on a half-closed socket clone on Windows.
        assert!(
            !should_arm_delta_drain(&[]),
            "empty client args means no transfer requested: the drain must stay off"
        );
    }

    #[test]
    fn non_empty_client_args_arm_the_drain() {
        // A real transfer request (non-empty argv) can enter the bidirectional
        // delta phase, so on Unix the anti-deadlock drain thread must be armed.
        // On non-Unix (Windows) the drain is gated off entirely - its background
        // thread cannot be reliably stopped - so even a real transfer uses the
        // raw read clone (the master path).
        let args = vec!["--server".to_owned(), "--sender".to_owned()];
        #[cfg(unix)]
        assert!(
            should_arm_delta_drain(&args),
            "a real transfer request must arm the anti-deadlock drain on Unix"
        );
        #[cfg(not(unix))]
        assert!(
            !should_arm_delta_drain(&args),
            "the drain is gated off on non-Unix even for a real transfer"
        );
    }
}
