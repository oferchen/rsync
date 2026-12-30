// Module request handling - context, error responses, and main entry point.
//
// When the client sends a module name (anything other than `#list`), the
// daemon looks up the module definition, checks host-based access control,
// acquires a connection slot, authenticates the user (if required), reads
// client arguments, and delegates to the transfer engine.
//
// upstream: `clientserver.c` - `rsync_module()` is the dispatcher that handles
// module lookup, access control, authentication, and transfer setup.

/// Maps an [`InvalidTransition`] to an [`io::Error`] for protocol-level reporting.
fn transition_error(err: InvalidTransition) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

/// Context for module request handling, passed to helper functions.
///
/// Bundles the connection state (reader, bandwidth limiter, peer address)
/// with the module request metadata so helper functions receive a single
/// context parameter instead of many individual arguments.
struct ModuleRequestContext<'a> {
    reader: &'a mut BufReader<DaemonStream>,
    limiter: &'a mut Option<BandwidthLimiter>,
    peer: &'a PeerAddress,
    session_peer_host: Option<&'a str>,
    module_peer_host: Option<&'a str>,
    /// Whether a reverse lookup was in scope for this session (global default
    /// OR the module override), which selects between upstream's two
    /// no-name sentinels. upstream: clientserver.c:808 `lp_reverse_lookup(i)`.
    reverse_lookup: bool,
    request: &'a str,
    log_sink: Option<&'a SharedLogSink>,
    /// Holds the sink reopened to the module's `log file`, so `log_sink` can
    /// borrow it for the rest of the request once the module is set up.
    module_log: &'a OnceCell<SharedLogSink>,
    messages: &'a LegacyMessageCache,
    /// Early-input data sent by the client before the module name.
    ///
    /// upstream: clientserver.c:668-669 `write_pre_exec_args()` - the daemon
    /// writes `early_input` to the stdin of the `early exec` command
    /// (`exec_type == 1`).
    early_input_data: Option<Vec<u8>>,
    /// Digest name list the client advertised in its `@RSYNCD:` greeting.
    ///
    /// upstream: clientserver.c:255-260 - `exchange_protocols()` stores it in the
    /// `daemon_auth_choices` global, which `negotiate_daemon_auth()` consumes at
    /// authentication time (compat.c:893-894). An advertised-but-empty list is a
    /// different state from no list at all, so the distinction is carried in the
    /// type rather than in an `Option<&str>`.
    client_digests: AdvertisedDigests<'a>,
    /// The client's greeting protocol when it lies outside the supported window,
    /// refused at the setup_protocol point after `@RSYNCD: OK`.
    ///
    /// upstream: clientserver.c:236 stores `remote_protocol` unchecked;
    /// compat.c:627-631 rejects it once the module request has been accepted.
    unsupported_peer_protocol: Option<u32>,
    /// The converter of the module's `charset`, opened when the module was
    /// selected and used only when the client sends `--iconv`.
    charset: Option<FilenameConverter>,
    /// Set when the session must end the way upstream's forked child would
    /// `exit_cleanup()`, carrying that exit code.
    ///
    /// The listening parent is never torn down by it: only the single-session
    /// modes (stdio, inetd), where the process *is* the connection, surface it as
    /// the process exit status.
    session_exit_code: &'a mut Option<SessionExit>,
    /// The expanded `post-xfer exec` command, set once the module reaches
    /// upstream's post-xfer fork point (clientserver.c:1007). Every later abort
    /// runs it; an abort before that point does not.
    post_xfer_command: Option<String>,
    /// Typed FSM state tracking the connection lifecycle phase.
    ///
    /// Every phase transition goes through `ConnectionState::transition()`,
    /// which rejects invalid progressions. The field is the single source of
    /// truth for which protocol phase the connection is in.
    conn_state: ConnectionState,
}

impl ModuleRequestContext<'_> {
    /// Switches this connection's log to the module's `log file`.
    ///
    /// upstream: clientserver.c:996 `log_init(1)` runs after the access check,
    /// authentication, the uid/gid and path checks and the daemon filter parse,
    /// so every line before it, refusals included, stays in the daemon's log.
    /// log.c:285-321 reopens only when the name differs; a module without its
    /// own `log file` keeps the startup sink.
    fn reopen_module_log(&mut self, module: &ModuleDefinition) {
        if let Some(sink) = reopen_module_log_sink(module, self.log_sink) {
            let slot = self.module_log;
            self.log_sink = Some(slot.get_or_init(|| sink));
        }
    }

    /// Returns the peer host string that every log escape, daemon log line and
    /// `RSYNC_HOST_NAME` renders, in upstream's shape: the resolved name, else
    /// `UNKNOWN` when a lookup was attempted, else `UNDETERMINED`.
    ///
    /// The module-level name wins over the session-level one because upstream
    /// re-resolves per module when the session left the host undetermined
    /// (clientserver.c:808-809).
    fn host_display(&self) -> &str {
        peer_host_display(
            self.module_peer_host.or(self.session_peer_host),
            self.reverse_lookup,
        )
    }
}

/// Which refusal wrote the error, selecting how long the daemon holds the
/// connection open before closing it.
///
/// The pause is load-bearing, not cosmetic. Closing a socket that still holds
/// unread peer bytes makes the kernel discard the pending send queue and answer
/// with RST, so the error just written never arrives: the client reports
/// `Connection reset by peer` and the refusal looks like it never happened.
/// Whether the peer's next write landed before the close decides it, which is
/// why the symptom is intermittent.
///
/// Two upstream sites stack, and each arm below names the ones that apply:
/// - `cleanup.c:284-285` - every server exiting non-zero sleeps 100 ms before
///   `close_all()`.
/// - `clientserver.c:1311` - a post-`@RSYNCD: OK` error waits a further 400 ms
///   before `exit_cleanup(RERR_UNSUPPORTED)`, because the client must also
///   drain the multiplexed frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefusalPhase {
    /// Refused before `@RSYNCD: OK`; the client is still reading raw text and
    /// reaches upstream's exit linger by returning -1 out of `rsync_module()`.
    PreHandshake,
    /// Refused after `@RSYNCD: OK`; upstream stacks
    /// [`Self::POST_HANDSHAKE_EXTRA`] on top of the server-exit wait.
    PostHandshake,
}

impl RefusalPhase {
    /// upstream: `cleanup.c:284-285` - `if (am_server && exit_code) msleep(100)`.
    const SERVER_EXIT: Duration = Duration::from_millis(100);
    /// upstream: `clientserver.c:1311` - `msleep(400)` before `exit_cleanup()`.
    const POST_HANDSHAKE_EXTRA: Duration = Duration::from_millis(400);

    const fn linger(self) -> Duration {
        match self {
            Self::PreHandshake => Self::SERVER_EXIT,
            Self::PostHandshake => Self::SERVER_EXIT.saturating_add(Self::POST_HANDSHAKE_EXTRA),
        }
    }
}

/// Holds a refused connection open long enough for the peer to read the error
/// the daemon just wrote. See [`RefusalPhase`] for why the wait exists and
/// which upstream sites set each duration.
fn linger_before_close(phase: RefusalPhase) {
    thread::sleep(phase.linger());
}

/// Sends a fatal `@ERROR:` refusal line to the client and closes the session.
///
/// Writes exactly `<payload>\n` and nothing more. Upstream never follows an
/// `@ERROR:` line with `@RSYNCD: EXIT`: the client treats `@ERROR` as fatal
/// and returns immediately without reading further
/// (upstream: clientserver.c:462-466 - `strncmp(line, "@ERROR", 6) == 0` ->
/// `return -1`), so the server just emits the line and lets the socket close.
/// Only the successful module-listing path emits `@RSYNCD: EXIT`.
///
/// This is the pre-handshake form: the daemon has not yet emitted
/// `@RSYNCD: OK` so the client still reads raw `@RSYNCD:`-style text.
/// After OK is sent the client switches its input to the multiplex stream
/// and any further raw bytes are mis-parsed as multiplex frame headers
/// (e.g. the 'T' of "The server..." surfaces as `unexpected tag 77`).
/// Use [`send_multiplexed_error_and_exit`] once OK has been written.
///
/// The refusal and the status the session ends with are one decision:
/// `exit` is recorded in `session_exit` here, so no refusal can be written
/// without one. upstream: every `io_printf(f_out, "@ERROR: ...")` in
/// `rsync_module()` is followed by `return -1` (clientserver.c:823, :842,
/// :853, :878, :900, :921, :1048, :1091, :1100, :1141-1170), which
/// `start_daemon()` and `main()` pass on as exit 255
/// ([`SessionExit::Aborted`]), or by `exit_cleanup()` with its own code
/// (clientserver.c:1120).
fn send_error(
    stream: &mut DaemonStream,
    limiter: &mut Option<BandwidthLimiter>,
    error: &AtError,
    exit: SessionExit,
    session_exit: &mut Option<SessionExit>,
) -> io::Result<()> {
    *session_exit = Some(exit);
    write_limited(stream, limiter, error.line().as_bytes())?;
    write_limited(stream, limiter, b"\n")?;
    stream.flush()?;
    linger_before_close(RefusalPhase::PreHandshake);
    Ok(())
}

/// Sends a fatal error to the client through the multiplex stream and
/// terminates the session.
///
/// upstream: clientserver.c:1271-1310 - once `io_start_multiplex_out()`
/// has run (which happens after the `@RSYNCD: OK` exchange) the daemon
/// emits errors via `rwrite(FERROR, ...)`, encoded as a `MSG_ERROR_XFER`
/// frame, followed by `MSG_ERROR_EXIT` to synchronize the error exit.
/// Raw `@ERROR: ...\n` text written here would be decoded by the client's
/// `read_a_msg()` as a multiplex frame header and surface as
/// "unexpected tag 77" (the byte 'T' from "The server is configured ..."
/// minus `MPLEX_BASE = 7`).
///
/// A multi-line `payload` goes out one line per frame, as upstream's
/// `rwrite()` loop does (clientserver.c:1301-1307): a client prints a control
/// byte inside one message escaped, so a newline must end a frame.
///
/// This is the listening daemon's half of [`refuse_post_handshake`]; a daemon
/// run over a remote shell reports on its own stderr instead.
fn send_multiplexed_error_and_exit(
    stream: &mut DaemonStream,
    limiter: &mut Option<BandwidthLimiter>,
    payload: &str,
    exit_code: i32,
    session_exit: &mut Option<SessionExit>,
) -> io::Result<()> {
    // upstream: clientserver.c:1312 exit_cleanup(RERR_UNSUPPORTED) and
    // main.c:1313 exit_cleanup(RERR_SYNTAX) - the code sent to the peer is
    // also the status the server exits with.
    *session_exit = Some(SessionExit::Refused(ExitCode::from_raw(exit_code)));
    let mut buffer = Vec::new();
    for line in payload.split('\n') {
        let mut frame_bytes = line.as_bytes().to_vec();
        frame_bytes.push(b'\n');
        MessageFrame::new(MessageCode::ErrorXfer, frame_bytes)?.encode_into_writer(&mut buffer)?;
    }
    // upstream: io.c:1269 send_msg_int() - little-endian 4-byte exit code.
    MessageFrame::new(MessageCode::ErrorExit, exit_code.to_le_bytes().to_vec())?
        .encode_into_writer(&mut buffer)?;
    write_limited(stream, limiter, &buffer)?;
    stream.flush()?;
    linger_before_close(RefusalPhase::PostHandshake);
    Ok(())
}

/// Sends an access denied response to the client and closes the session.
///
/// When the module has `list = false`, the daemon hides the module's existence
/// by sending `@ERROR: Unknown module` instead of the real access denied
/// message. This prevents unauthenticated clients from probing which hidden
/// modules exist.
///
/// upstream: clientserver.c:813-823 - when `!lp_list(i)`, sends
/// `@ERROR: Unknown module '%s'`; otherwise sends
/// `@ERROR: access denied to %s from %s (%s)`.
fn deny_module(
    stream: &mut DaemonStream,
    module: &ModuleDefinition,
    peer: &PeerAddress,
    host: &str,
    limiter: &mut Option<BandwidthLimiter>,
    session_exit: &mut Option<SessionExit>,
) -> io::Result<()> {
    let module_display = sanitize_module_identifier(&module.name);
    let error = if !module.listable {
        // upstream: clientserver.c:816-817 - hide module existence for non-listable modules.
        AtError::UnknownModule(module_display.into_owned())
    } else {
        AtError::AccessDenied {
            module: module_display.into_owned(),
            host: host.to_owned(),
            addr: peer.to_string(),
        }
    };
    send_error(stream, limiter, &error, SessionExit::Aborted, session_exit)
}

/// Sends the "@RSYNCD: OK" acknowledgment to the client.
///
/// This confirms that the module request was accepted and the client
/// may proceed with sending its arguments.
fn send_daemon_ok(
    stream: &mut DaemonStream,
    limiter: &mut Option<BandwidthLimiter>,
    messages: &LegacyMessageCache,
) -> io::Result<()> {
    messages.write_ok(stream, limiter)?;
    stream.flush()
}

/// Handles max connections exceeded for a module.
///
/// Logs the refusal and sends the peer upstream's error. `limit` is the
/// configured number rendered verbatim, so a module disabled with a negative
/// `max connections` keeps its minus sign, matching upstream's `%d` in
/// clientserver.c:837-840.
fn handle_max_connections_exceeded(
    ctx: &mut ModuleRequestContext<'_>,
    limit: i32,
) -> io::Result<()> {
    if let Some(log) = ctx.log_sink {
        log_module_limit(log, limit);
    }
    send_error(
        ctx.reader.get_mut(),
        ctx.limiter,
        &AtError::MaxConnections {
            limit: i64::from(limit),
        },
        SessionExit::Aborted,
        ctx.session_exit_code,
    )?;
    Ok(())
}

/// Handles lock file errors when acquiring a module connection.
///
/// Sends an error message and logs the lock failure. `lock_file` is the file
/// the claim opened; an I/O failure only arises when one is configured.
fn handle_lock_error(
    ctx: &mut ModuleRequestContext<'_>,
    lock_file: Option<&Path>,
    error: &io::Error,
) -> io::Result<()> {
    if let (Some(log), Some(lock_file)) = (ctx.log_sink, lock_file) {
        log_module_lock_error(log, lock_file, error);
    }
    send_error(
        ctx.reader.get_mut(),
        ctx.limiter,
        &AtError::ModuleLockError,
        SessionExit::Aborted,
        ctx.session_exit_code,
    )?;
    Ok(())
}

/// Handles refused options for a module after `@RSYNCD: OK` has been emitted.
///
/// upstream: clientserver.c:1192-1313 - once the daemon has acknowledged the
/// module, errors detected after `read_args()` (including refused options
/// matched against the real argv in `parse_arguments()`) must be delivered
/// through the multiplexed stream. Upstream funnels them through the very
/// same code path that wraps any other post-OK error: `setup_protocol()`
/// finishes the protocol negotiation that the client also runs, then
/// `io_start_multiplex_out()` flips the writer to framed mode, and finally
/// `rwrite(FERROR, ...)` emits the message as a `MSG_ERROR_XFER` frame
/// followed by `MSG_ERROR_EXIT`.
///
/// Skipping the post-OK protocol-setup writes left the client reading the
/// raw error-frame bytes as the unidirectional compat-flags varint and the
/// checksum seed. The framing then resynchronised partway into our
/// `MSG_ERROR_XFER` payload, decoding the first body byte as a fresh
/// multiplex tag. With `@ERROR: ...` payloads that lands on the letter `A`
/// (ASCII 65) once the header bytes have been consumed, surfacing as
/// `unexpected tag 72` (65 + `MPLEX_BASE`) on the receiver. Raw
/// `@ERROR: ...\n` text would similarly produce `unexpected tag 77` (the
/// byte `T` from "The server ..." minus `MPLEX_BASE = 7`).
///
/// The `MSG_ERROR_EXIT` payload carries `RERR_UNSUPPORTED`, not
/// `RERR_SYNTAX`. upstream: clientserver.c:1299-1313 - the single post-OK
/// fatal branch (`if (!ret || err_msg)`) covers both a refused option and a
/// failed `pre-xfer exec`, and it ends in `exit_cleanup(RERR_UNSUPPORTED)`
/// at clientserver.c:1312. That is the code the peer observes; the sibling
/// read-only/write-only rejection is a different decision made later in
/// `do_server_recv()`/`do_server_sender()` and keeps `RERR_SYNTAX`.
fn handle_refused_option_post_handshake(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleDefinition,
    refused: &str,
    protocol_version: Option<ProtocolVersion>,
    client_args: &[String],
) -> io::Result<()> {
    if let Some(log) = ctx.log_sink {
        log_module_refused_option(log, refused);
    }
    // upstream: options.c:982 option_error() - `rprintf(FERROR, RSYNC_NAME
    // ": %s", err_buf)`; over the multiplexed stream there is no `@ERROR:`.
    let text = format!("rsync: {}", refused_option_message(refused));
    refuse_post_handshake(
        ctx,
        PostOkRefusal {
            cause: &text,
            exit_code: RERR_UNSUPPORTED_EXIT_CODE,
            point: RefusalPoint::Arguments,
        },
        protocol_version,
        client_args,
        args_parsed_before_refusal(module, client_args),
    )
}

/// Rejects a post-`@RSYNCD: OK` access-mode violation - a push to a
/// `read only` module or a pull from a `write only` module - through the
/// multiplexed error path.
///
/// upstream: main.c:1311-1315 `do_server_recv()` rejects a read-only push
/// with `rprintf(FERROR, "ERROR: module is read only\n")` then
/// `exit_cleanup(RERR_SYNTAX)`; main.c:1019-1022 `do_server_sender()` rejects a
/// write-only pull the same way. Both fire after `setup_protocol()` and
/// `io_start_multiplex_out()`, so the message travels as a `MSG_ERROR_XFER`
/// frame followed by `MSG_ERROR_EXIT`. Emitting the raw text with
/// [`send_error`] instead desynchronises the client's multiplex decoder: the client reads the plaintext line as a 4-byte frame
/// header and aborts with `invalid multi-message 102 (code 12)` rather than
/// the clean `ERROR: module is read only` + exit 1 upstream produces.
fn handle_access_denied_post_handshake(
    ctx: &mut ModuleRequestContext<'_>,
    payload: &str,
    protocol_version: Option<ProtocolVersion>,
    client_args: &[String],
) -> io::Result<()> {
    refuse_post_handshake(
        ctx,
        PostOkRefusal {
            cause: payload,
            exit_code: RERR_SYNTAX_EXIT_CODE,
            point: RefusalPoint::Transfer,
        },
        protocol_version,
        client_args,
        client_args,
    )
}

/// Rejects a post-`@RSYNCD: OK` client-argument parse failure through the
/// multiplexed error path.
///
/// upstream: clientserver.c:1299-1312 - when `parse_arguments()` returns 0 (or
/// leaves a deferred `err_msg`), `rsync_module()` runs `option_error()`, which
/// emits the parser's own `err_buf` text over `FERROR`
/// (options.c:982 `rprintf(FERROR, RSYNC_NAME ": %s", err_buf)`), and then
/// `exit_cleanup(RERR_UNSUPPORTED)`. Both writes happen *after* the
/// `setup_protocol()` + `io_start_multiplex_out()` pair at
/// clientserver.c:1271-1297, which upstream performs precisely so "we can get
/// the error back to the client".
///
/// Delivering this rejection with [`send_error`] instead put raw `@ERROR:`
/// text on a stream the client had already switched to multiplex input,
/// leaving it to decode the plaintext as a frame header: the daemon's
/// diagnostic was replaced on the client by
/// `unknown multiplexed message code 38` (the `-` of `--max-size` at the tag
/// position, minus `MPLEX_BASE = 7`), so the operator never learned which
/// option was rejected.
fn handle_client_arg_rejection_post_handshake(
    ctx: &mut ModuleRequestContext<'_>,
    payload: &str,
    protocol_version: Option<ProtocolVersion>,
    client_args: &[String],
) -> io::Result<()> {
    refuse_post_handshake(
        ctx,
        PostOkRefusal {
            cause: payload,
            exit_code: RERR_UNSUPPORTED_EXIT_CODE,
            point: RefusalPoint::Arguments,
        },
        protocol_version,
        client_args,
        client_args,
    )
}

/// Mirrors the prefix of upstream's `setup_protocol(f_out, f_in)` that the
/// daemon writes before turning on `io_start_multiplex_out()` for an error
/// it needs to deliver after `@RSYNCD: OK`.
///
/// upstream: clientserver.c:1271-1297 - when `read_args()` succeeds but
/// `parse_arguments()` rejects an option (or any other post-OK fatal path),
/// the daemon still has to finish the protocol setup that the client also
/// runs unconditionally. Without it the client decodes the daemon's first
/// error-frame bytes as the compat-flags varint and the checksum seed,
/// then resynchronises somewhere inside the error payload and rejects
/// whatever ASCII byte landed at the tag position.
///
/// In the daemon flow the post-`OK` protocol setup at protocol >= 30 is
/// effectively unidirectional: the server writes compat flags and the
/// checksum seed, and the client reads them silently before activating
/// `io_start_multiplex_in()`. The bidirectional capability-string
/// negotiation that lives at `compat.c:544-574` only fires when the
/// negotiator decides to advertise variable-strings; for the refused-
/// options abort path we never reach the transfer so we mirror upstream's
/// shortest viable prefix - compat flags plus the checksum seed - and
/// leave the negotiated-string exchange off the wire. That matches what
/// the client expects from `setup_protocol` before it switches to
/// multiplex input, keeping the framing aligned with upstream rsync.
fn finalize_post_ok_protocol_for_error(
    ctx: &mut ModuleRequestContext<'_>,
    protocol_version: Option<ProtocolVersion>,
    client_args: &[String],
) -> io::Result<()> {
    let protocol = match protocol_version {
        Some(p) => p,
        None => return Ok(()),
    };
    let stream = ctx.reader.get_mut();
    if protocol.uses_binary_negotiation() {
        // upstream: compat.c:770-775 - server writes compat_flags as a
        // varint (or as a single byte when the client advertised the
        // pre-release `V` capability). Parse the client's `-e` capability
        // string out of the post-OK argv so the advertised flags match the
        // peer's capability bits exactly.
        let client_info = parse_client_capability_info(client_args);
        let compat_flags = build_default_post_ok_compat_flags(&client_info);
        if has_pre_release_capability(&client_info, 'V') {
            // upstream: compat.c:770-773 - pre-release 'V' clients encode
            // the compat-flags byte directly rather than as a varint.
            // The flags we advertise here intentionally omit
            // `VARINT_FLIST_FLAGS`, even though upstream would have OR'd
            // it in, so the client's `do_negotiated_strings` stays clear
            // and skips the bidirectional vstring exchange we have no
            // peer for on the abort path.
            write_limited(stream, ctx.limiter, &[compat_flags.bits() as u8])?;
        } else {
            let mut buf = Vec::with_capacity(2);
            protocol::write_varint(&mut buf, compat_flags.bits() as i32)?;
            write_limited(stream, ctx.limiter, &buf)?;
        }
    }
    // upstream: compat.c:848-850 - server writes a 4-byte little-endian
    // checksum seed regardless of protocol version. The value is unused
    // because we abort before any transfer, but the slot has to be filled
    // so the client's matching `read_int()` consumes the same bytes
    // upstream would have written.
    let mut seed_buf = Vec::with_capacity(4);
    protocol::write_int(&mut seed_buf, 0)?;
    write_limited(stream, ctx.limiter, &seed_buf)?;
    stream.flush()
}

/// Extracts the `-e<info>` capability string the client emitted in its
/// post-OK argv, matching upstream `compat.c:168-184`'s `client_info`.
///
/// The capability characters live after the literal `.` separator in
/// arguments such as `-vlogDtprez.iLsfxCIvu` or `-e.LsfxCIvu`. When the
/// client sent no `-e` payload, return an empty string so the compat
/// builder falls back to the defaults.
fn parse_client_capability_info(client_args: &[String]) -> String {
    for arg in client_args {
        if let Some(rest) = arg.strip_prefix('-') {
            if rest.starts_with('-') {
                continue;
            }
            if let Some(dot_pos) = rest.find('.') {
                let before_dot = &rest[..dot_pos];
                if before_dot.ends_with('e') || before_dot.is_empty() {
                    return rest[dot_pos + 1..].to_owned();
                }
            }
        }
    }
    String::new()
}

/// Reports whether the client's capability string contains the pre-release
/// `V` letter that upstream uses to gate the single-byte compat-flags
/// encoding.
///
/// Matches upstream `compat.c:770` - `strchr(client_info, 'V') != NULL`.
fn has_pre_release_capability(client_info: &str, letter: char) -> bool {
    client_info.contains(letter)
}

/// Builds the compat flags the daemon advertises when aborting a post-`OK`
/// session, restricted to the subset that does *not* trigger upstream's
/// variable-string negotiation step.
///
/// upstream: compat.c:545-575 - `negotiate_the_strings()` is gated on
/// `do_negotiated_strings`, which the client only sets when the server's
/// compat flags carry `CF_VARINT_FLIST_FLAGS`. Refused-options aborts
/// never reach the file-list phase, so we deliberately *do not* advertise
/// `VARINT_FLIST_FLAGS` here even when the client's capability string
/// would otherwise enable it. Skipping the flag keeps the client out of
/// `recv_negotiate_str()` / `read_vstring()` reads that our writer would
/// never satisfy.
///
/// The remaining flags are the platform-default subset upstream picks up
/// from `compat.c:749-765` for any session that completes `setup_protocol()`
/// without engaging in vstring negotiation: safe flist handling, the
/// xattr-optimisation guard, the inplace partial-dir hint, ID-0 names,
/// the corrected checksum-seed ordering, and incremental recursion only
/// when the client advertised `i`. Anything beyond this prefix is
/// unobservable because the connection terminates before file-list
/// exchange begins.
fn build_default_post_ok_compat_flags(client_info: &str) -> protocol::CompatibilityFlags {
    let mut flags = protocol::CompatibilityFlags::CHECKSUM_SEED_FIX
        | protocol::CompatibilityFlags::SAFE_FILE_LIST
        | protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION
        | protocol::CompatibilityFlags::INPLACE_PARTIAL_DIR
        | protocol::CompatibilityFlags::ID0_NAMES;
    #[cfg(unix)]
    {
        flags |= protocol::CompatibilityFlags::SYMLINK_TIMES;
    }
    if client_info.contains('i') {
        flags |= protocol::CompatibilityFlags::INC_RECURSE;
    }
    flags
}

/// Handles module authentication flow with FSM transition enforcement.
///
/// On success returns `Some((username, access_level))` where `username` is the
/// authenticated user (or `None` when auth was not required) and `access_level`
/// is the per-user `auth users` override applied to the session's `read only`.
/// Returns `Ok(None)` if authentication failed or was denied.
///
/// FSM transitions:
/// - When auth is required: ModuleSelect -> Authenticating -> (on grant) stays
///   until caller transitions to Transferring.
/// - When auth is not required: no Authenticating transition (skipped).
fn handle_authentication(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleDefinition,
    protocol_version: Option<ProtocolVersion>,
) -> io::Result<Option<(Option<String>, UserAccessLevel)>> {
    // upstream: rsync 3.5.3 authenticate.c `auth_server()` - checked before
    // `auth users`, so a module that lets anyone in is refused too.
    if module.use_pam {
        if let Some(log) = ctx.log_sink {
            log_module_needs_pam(log, &module.name);
        }
        return refuse_login(ctx, module);
    }

    if !module.requires_authentication() {
        // `@RSYNCD: OK` is deferred to the caller: upstream emits it only after
        // chroot + privilege drop succeed (clientserver.c:1192), so those
        // failures stay raw pre-OK lines instead of desyncing the client.
        // upstream: authenticate.c:379-380 - an empty/absent `auth users` list
        // lets anyone in with no access-level override, so `read only` stays.
        return Ok(Some((None, UserAccessLevel::Default)));
    }

    // FSM: ModuleSelect -> Authenticating - module requires auth, challenge sent.
    ctx.conn_state = ctx
        .conn_state
        .transition(ConnectionState::Authenticating)
        .map_err(transition_error)?;

    match perform_module_authentication(
        ctx.reader,
        ctx.limiter,
        module,
        ctx.peer.text(),
        ctx.messages,
        protocol_version,
        ctx.client_digests,
        ctx.log_sink,
    )? {
        AuthenticationStatus::DigestUnsupported => {
            // upstream: compat.c:907-911 - `exit_cleanup(RERR_UNSUPPORTED)` right
            // after the refusal line, with no challenge and no auth-failure log.
            let error = AtError::UnsupportedAuthDigest {
                digests: supported_daemon_digest_list(),
            };
            send_error(
                ctx.reader.get_mut(),
                ctx.limiter,
                &error,
                SessionExit::Refused(UNSUPPORTED_AUTH_DIGEST_EXIT_CODE),
                ctx.session_exit_code,
            )?;
            ctx.conn_state = ctx.conn_state.close();
            Ok(None)
        }
        AuthenticationStatus::Denied(denial) => {
            // upstream: authenticate.c:524 writes the FLOG auth-failure line
            // from inside auth_server(); only after it returns NULL does
            // rsync_module() emit `@ERROR: auth failed on module %s`
            // (clientserver.c:852). The log must therefore be on disk BEFORE
            // the peer can observe the refusal - a client that reads the error
            // and immediately inspects the daemon log has to find the reason
            // already there. Authentication deliberately does not write the
            // error itself, so this arm owns both halves in upstream's order.
            if let Some(log) = ctx.log_sink {
                log_module_auth_failure(
                    log,
                    ctx.host_display(),
                    ctx.peer,
                    ctx.request,
                    &denial.log_suffix(),
                );
            }
            refuse_login(ctx, module)
        }
        AuthenticationStatus::Granted {
            username,
            access_level,
        } => {
            // upstream: authenticate.c auth_server() logs nothing on success -
            // the granted access is observable via the earlier "rsync allowed
            // access on module" line (clientserver.c:826-829), so no auth-success
            // line is emitted here.
            // `@RSYNCD: OK` is deferred to the caller (see the no-auth path
            // above): it is emitted only after chroot + privilege drop succeed.
            Ok(Some((Some(username), access_level)))
        }
    }
}

/// Tells the client that its login failed and closes the connection.
///
/// upstream: clientserver.c:848 `rsync_module()`.
fn refuse_login(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleDefinition,
) -> io::Result<Option<(Option<String>, UserAccessLevel)>> {
    let error = AtError::AuthFailed {
        module: sanitize_module_identifier(&module.name).into_owned(),
    };
    send_error(
        ctx.reader.get_mut(),
        ctx.limiter,
        &error,
        SessionExit::Aborted,
        ctx.session_exit_code,
    )?;
    // FSM: -> Closing on auth failure (session ends).
    ctx.conn_state = ctx.conn_state.close();
    Ok(None)
}

/// Handles an unknown module request.
///
/// Sends an error message and logs the event.
fn handle_unknown_module(
    stream: &mut DaemonStream,
    limiter: &mut Option<BandwidthLimiter>,
    request: &str,
    peer: &PeerAddress,
    session_peer_host: Option<&str>,
    reverse_lookup: bool,
    log_sink: Option<&SharedLogSink>,
    session_exit: &mut Option<SessionExit>,
) -> io::Result<()> {
    let error = AtError::UnknownModule(sanitize_module_identifier(request).into_owned());

    if let Some(log) = log_sink {
        log_unknown_module(
            log,
            peer_host_display(session_peer_host, reverse_lookup),
            peer,
            request,
        );
    }

    // upstream: clientserver.c:1661-1666 - an unknown module is answered and
    // start_daemon() returns -1.
    send_error(stream, limiter, &error, SessionExit::Aborted, session_exit)
}

/// Handles a denied module access.
///
/// Sends an access denied error and logs the event.
fn handle_module_denied(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleDefinition,
) -> io::Result<()> {
    let host = ctx.host_display().to_owned();
    if let Some(log) = ctx.log_sink {
        log_module_denied(log, &host, ctx.peer, ctx.request);
    }
    deny_module(
        ctx.reader.get_mut(),
        module,
        ctx.peer,
        &host,
        ctx.limiter,
        ctx.session_exit_code,
    )
}

/// Ends a session whose module setup failed the way upstream's
/// `exit_cleanup()` does before the server arguments have been parsed: the
/// cause and the trailer go to the daemon's log, and nothing to the client.
///
/// upstream: log.c:1220-1246 log_exit(). who_am_i() is still Receiver.
fn refuse_before_reply(
    log_sink: Option<&SharedLogSink>,
    session_exit_code: &mut Option<SessionExit>,
    exit: ExitCode,
    cause: String,
) {
    if let Some(log) = log_sink {
        log_message(log, &rsync_info!(cause.clone()).with_role(Role::Daemon));
        log_message(
            log,
            &rsync_error!(exit.as_i32(), exit.description()).with_role(Role::PreForkReceiver),
        );
    }
    *session_exit_code = Some(SessionExit::RefusedWithCause { exit, cause });
}

/// Handles a client's module access request.
///
/// This is the main entry point for processing a module request. It performs:
/// 1. Module lookup and access permission verification
/// 2. Bandwidth limit application from module configuration
/// 3. Connection acquisition with max-connections enforcement
/// 4. Authentication (if the module requires it)
/// 5. Protocol setup and transfer execution
///
/// Returns an I/O error if the connection fails, otherwise `Ok(())`.
#[allow(clippy::too_many_arguments)]
fn respond_with_module_request(
    reader: &mut BufReader<DaemonStream>,
    limiter: &mut Option<BandwidthLimiter>,
    modules: &[ModuleRuntime],
    request: &str,
    peer: &PeerAddress,
    session_peer_host: Option<&str>,
    log_sink: Option<&SharedLogSink>,
    reverse_lookup: bool,
    messages: &LegacyMessageCache,
    negotiated_protocol: Option<ProtocolVersion>,
    unsupported_peer_protocol: Option<u32>,
    client_digests: AdvertisedDigests<'_>,
    session_exit_code: &mut Option<SessionExit>,
    early_input_data: Option<Vec<u8>>,
    conn_state: ConnectionState,
) -> io::Result<()> {
    let Some(module) = modules.iter().find(|module| module.name == request) else {
        return handle_unknown_module(
            reader.get_mut(),
            limiter,
            request,
            peer,
            session_peer_host,
            reverse_lookup,
            log_sink,
            session_exit_code,
        );
    };

    let mut hostname_cache = None;
    // upstream: clientserver.c:1622 resolves the host when `lp_reverse_lookup(-1)`
    // (the global default = `reverse_lookup`) is set, then rsync_module (:808-809)
    // resolves it per-module when `lp_reverse_lookup(i)` is set. The effective
    // per-module value is therefore the global default OR the module override.
    let module_reverse_lookup = reverse_lookup || module.reverse_lookup;
    if let Some(addr) = peer.socket_addr() {
        module_peer_hostname(module, &mut hostname_cache, addr, module_reverse_lookup);
    }
    // upstream: clientname.c:106-107 caches the session's lookup, so only a
    // module that turns `reverse lookup` on by itself makes `client_name()`
    // run, and log a failure, here.
    if let (false, Some(log), Some(Err(failure))) = (reverse_lookup, log_sink, &hostname_cache) {
        log_name_lookup_failure(log, failure);
    }
    let module_peer_host = hostname_cache
        .as_ref()
        .and_then(|resolved| resolved.as_deref().ok());

    // upstream: clientserver.c:797/810-811 - RSYNC_MODULE_NAME, RSYNC_HOST_NAME
    // and RSYNC_HOST_ADDR are set before the access check reads `hosts allow`.
    let peer_host_addr = peer.to_string();
    let peer_host_name = peer_host_display(
        module_peer_host.or(session_peer_host),
        module_reverse_lookup,
    );
    let selected_vars = HookVariables {
        module_name: Some(&module.name),
        host_name: Some(peer_host_name),
        host_addr: Some(&peer_host_addr),
        ..HookVariables::default()
    };
    let selected_module = {
        let mut definition = module.definition.clone();
        expand_selected_module_vars(&mut definition, &selected_vars);
        // upstream: clientserver.c:831 `claim_connection(lp_lock_file(i), ...)`
        // opens the expanded name, so a `lock file` that names a connection
        // variable gets a limiter of its own.
        let limiter = if definition.lock_file == module.definition.lock_file {
            module.connection_limiter.clone()
        } else {
            definition
                .lock_file
                .clone()
                .map(|path| Arc::new(ConnectionLimiter::open(path)))
        };
        ModuleRuntime::new(definition, limiter)
    };
    let module = &selected_module;

    // upstream: clientserver.c:799-804 - rsync_module() opens the module's
    // charset first, before the access check and long before the chroot, which
    // would hide the C library's charset files. One that cannot be opened ends
    // the session with nothing sent, whether or not the client wants --iconv.
    let charset = match resolve_module_charset_converter(module.charset.as_deref()) {
        Ok(converter) => converter,
        Err(refusal) => {
            refuse_before_reply(
                log_sink,
                session_exit_code,
                ExitCode::Unsupported,
                refusal.to_string(),
            );
            return Ok(());
        }
    };

    let module_log = OnceCell::new();
    let mut ctx = ModuleRequestContext {
        reader,
        limiter,
        peer,
        session_peer_host,
        module_peer_host,
        reverse_lookup: module_reverse_lookup,
        request,
        log_sink,
        module_log: &module_log,
        messages,
        early_input_data,
        client_digests,
        unsupported_peer_protocol,
        charset,
        session_exit_code,
        post_xfer_command: None,
        conn_state,
    };

    // upstream: clientserver.c:813 `allow_access(addr, &host, i)` is handed the
    // same never-empty host string the log lines use, sentinels included - so a
    // `hosts allow = UNKNOWN` line works as clientname.c:95-97 documents.
    let access_host = PeerHost::new(module_peer_host, module_reverse_lookup);
    if !module.permits_peer(peer, access_host) {
        return handle_module_denied(&mut ctx, module);
    }

    process_approved_module(&mut ctx, module, &selected_vars, negotiated_protocol)
}
