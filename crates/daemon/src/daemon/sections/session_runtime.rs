/// Immutable parameters shared across session handlers.
///
/// Carries the daemon-wide configuration (module table, MOTD, bandwidth
/// limits, log sink) that every connection handler needs. Passed by
/// reference from the accept loop to per-connection threads.
struct SessionParams<'a> {
    modules: &'a [ModuleRuntime],
    motd: &'a Motd,
    daemon_limit: Option<NonZeroU64>,
    log_sink: Option<SharedLogSink>,
    reverse_lookup: bool,
    proxy_policy: ProxyProtocolPolicy,
    /// Daemon-wide `timeout`, bounding the pre-module handshake phase.
    ///
    /// upstream: clientserver.c:1535 arms the handshake deadline from
    /// `daemon_handshake_timeout(-1)`, i.e. `lp_timeout(-1)` - the GLOBAL
    /// value, read before any module is selected. `None` is upstream's
    /// `timeout <= 0`, which takes the built-in `DAEMON_HANDSHAKE_TIMEOUT`.
    daemon_timeout: Option<NonZeroU64>,
    /// The `daemon gid` / `daemon uid` value that did not resolve; see
    /// `refuse_unresolved_daemon_id`.
    unresolved_daemon_id: Option<&'a UnresolvedId>,
}

/// Parameters for the legacy `@RSYNCD:` session handler.
///
/// Extends [`SessionParams`] with the resolved peer hostname, which is
/// computed once in the top-level session handler and reused across the
/// greeting, module lookup, and authentication phases.
///
/// upstream: clientserver.c - the daemon resolves the peer hostname via
/// reverse DNS before entering the module request loop.
struct LegacySessionParams<'a> {
    modules: &'a [ModuleRuntime],
    motd: &'a Motd,
    daemon_limit: Option<NonZeroU64>,
    log_sink: Option<SharedLogSink>,
    peer_host: Option<String>,
    reverse_lookup: bool,
    /// Daemon-wide `timeout`, bounding the pre-module handshake phase.
    ///
    /// upstream: clientserver.c:1535 arms the handshake deadline from
    /// `daemon_handshake_timeout(-1)`, i.e. `lp_timeout(-1)` - the GLOBAL
    /// value, read before any module is selected. `None` is upstream's
    /// `timeout <= 0`, which takes the built-in `DAEMON_HANDSHAKE_TIMEOUT`.
    daemon_timeout: Option<NonZeroU64>,
}

/// Handles a single daemon connection from accept to completion.
///
/// Resolves the peer hostname (if reverse lookup is enabled), reads the
/// optional PROXY protocol header, and dispatches to the legacy `@RSYNCD:`
/// session handler. The function is the per-thread entry point called from
/// the accept loop with `catch_unwind` crash isolation.
///
/// upstream: clientserver.c - `start_daemon()` forks a child per connection;
/// each child calls `rsync_module()` which performs the full session lifecycle.
#[cfg_attr(feature = "tracing", instrument(skip(stream, params), fields(peer = %peer_addr), name = "session_handler"))]
fn handle_session(
    stream: DaemonStream,
    peer_addr: SocketAddr,
    params: SessionParams<'_>,
) -> io::Result<Option<SessionExit>> {
    let SessionParams {
        modules,
        motd,
        daemon_limit,
        log_sink,
        reverse_lookup,
        proxy_policy,
        daemon_timeout,
        unresolved_daemon_id,
    } = params;

    // rsync daemon protocol is ALWAYS the legacy @RSYNCD protocol.
    // Attempting to detect session style creates a deadlock: detect_session_style()
    // peeks at the socket waiting for client data, but the client is waiting for
    // the server to send the @RSYNCD greeting first!
    // Always use Legacy mode for daemon connections.
    let style = SessionStyle::Legacy;
    // The `@RSYNCD:` greeting exchange is bounded by upstream's handshake
    // deadline - see `handshake_deadline` for the contract and its citations.
    //
    // ⚠ This block previously asserted the opposite ("deliberately left
    // untimed, matching upstream") on the strength of io_timeout staying 0
    // until a module is selected (options.c:107). That reading was accurate
    // against the 3.4.4 pin and is FALSE at 3.5.0: `grep -c daemon_handshake`
    // over io.c and clientserver.c gives 0 at 3.4.4 and 6 at each 3.5.0 file.
    // The io_timeout premise is still true and simply does not carry the
    // conclusion - 3.5.0's deadline is a SEPARATE mechanism from io_timeout.
    //
    // The regression that block recorded is real and is why the SHAPE matters:
    // arming a short per-read timeout here tore down connections whose peer was
    // momentarily CPU-starved, and dropping the socket with the client's unread
    // request still buffered sent an RST surfacing as "Connection reset by
    // peer". Upstream's mechanism does not do that - it is a 60s ABSOLUTE bound
    // on the whole phase, which a starved peer clears by orders of magnitude,
    // and on expiry it DIAGNOSES and exits RERR_TIMEOUT rather than dropping
    // the socket mutely. A per-read idle timeout would re-introduce exactly the
    // regression above AND be defeated by a client that trickles one byte at a
    // time, which is the shape the upstream cell probes.
    //
    // The per-module `timeout` directive still governs the data phase via
    // apply_module_timeout once the module is known.

    let mut stream = stream;
    let Some(peer_addr) =
        admit_proxy_protocol_peer(&mut stream, peer_addr, &proxy_policy, log_sink.as_ref())?
    else {
        return Ok(None);
    };

    // upstream: clientname.c `client_name` forward-confirms the reverse-DNS
    // name unconditionally; per-module `forward lookup` still governs the
    // access-control match in `module_peer_hostname`.
    let peer_host = if reverse_lookup {
        lookup_peer_host(peer_addr.ip(), log_sink.as_ref())
    } else {
        None
    };
    if refuse_unresolved_daemon_id(unresolved_daemon_id, log_sink.as_ref()) {
        return Ok(Some(SessionExit::Aborted));
    }
    let peer = PeerAddress::from_socket(peer_addr);
    if let Some(log) = log_sink.as_ref() {
        log_connection(
            log,
            peer_host_display(peer_host.as_deref(), reverse_lookup),
            &peer,
        );
    }

    match style {
        SessionStyle::Binary => handle_binary_session(stream, log_sink).map(|()| None),
        SessionStyle::Legacy => {
            // upstream: clientserver.c - the per-connection child owns its own
            // `exit_cleanup()`, so the code is the child's exit status and never
            // reaches the listening parent's accept loop (cleanup.c:285).
            handle_legacy_session(
                stream,
                peer,
                LegacySessionParams {
                    modules,
                    motd,
                    daemon_limit,
                    log_sink,
                    peer_host,
                    reverse_lookup,
                    daemon_timeout,
                },
            )
        }
    }
}

/// Logs why a connection is refused when `daemon gid` or `daemon uid` names
/// no group or user, and returns `true` when the caller must close it.
///
/// The refusal goes to the daemon log only; the client gets no greeting.
///
/// upstream: clientserver.c:1593-1619 `start_daemon()` - after the PROXY
/// header and the reverse lookup, before the `connect from` line, a failed
/// `group_to_gid()` or `user_to_uid()` logs the line below (FLOG) and returns
/// -1, which closes the connection with nothing sent.
fn refuse_unresolved_daemon_id(
    unresolved: Option<&UnresolvedId>,
    log_sink: Option<&SharedLogSink>,
) -> bool {
    let Some(unresolved) = unresolved else {
        return false;
    };
    if let Some(log) = log_sink {
        let text = match unresolved {
            UnresolvedId::Gid(name) => format!("Invalid daemon gid: {name}"),
            UnresolvedId::Uid(name) => format!("Invalid daemon uid: {name}"),
        };
        log_message(log, &rsync_info!(text).with_role(Role::Daemon));
    }
    true
}

/// Applies the `proxy protocol` gate and reads the PROXY header when trusted.
///
/// Returns the address the session treats as its peer - the proxied client
/// for a trusted proxy, the socket peer when the directive is off - or `None`
/// when the direct peer is not a trusted proxy and the connection must close
/// with nothing sent.
///
/// upstream: clientserver.c:1537-1542 - `start_daemon()` runs this for every
/// daemon session, the inetd one included, before any rsync protocol data:
///
/// ```c
/// if (lp_proxy_protocol()) {
///         if (!proxy_peer_allowed(f_in) || !read_proxy_protocol_header(f_in))
///                 return -1;
/// }
/// ```
///
/// The gate is the security property, not a nicety. A PROXY header names the
/// address the daemon then treats as the peer - it feeds `hosts allow` /
/// `hosts deny`, `%h`, and every log line - so believing one from an arbitrary
/// direct connection lets that connection choose its own source address.
/// Upstream fail-closes: an unset trusted-proxy list rejects everyone
/// (access.c:388-389).
fn admit_proxy_protocol_peer(
    stream: &mut DaemonStream,
    peer_addr: SocketAddr,
    proxy_policy: &ProxyProtocolPolicy,
    log_sink: Option<&SharedLogSink>,
) -> io::Result<Option<SocketAddr>> {
    match proxy_policy.decide(peer_addr.ip()) {
        ProxyHeaderDecision::NotRequired => Ok(Some(peer_addr)),
        ProxyHeaderDecision::Untrusted => {
            // upstream: clientserver.c:1475 - a plain FLOG line, `rprintf(FLOG,
            // "proxy protocol rejected from untrusted peer %s (%s)\n", host,
            // addr)`. The 3.5.0 `proxy-protocol-trusted-peer` cell greps the
            // daemon log for it.
            if let Some(log) = log_sink {
                // upstream: clientserver.c:1457 - `host` starts as the
                // UNDETERMINED sentinel, and with forward DNS off
                // (access.c:390) nothing ever replaces it, so the rejection
                // line names UNDETERMINED regardless of `reverse lookup` - no
                // lookup has run this early in the connection.
                let host = module_state::UNDETERMINED_HOSTNAME;
                let text = format!(
                    "proxy protocol rejected from untrusted peer {host} ({})",
                    peer_addr.ip()
                );
                log_message(log, &rsync_info!(text).with_role(Role::Daemon));
            }
            Ok(None)
        }
        ProxyHeaderDecision::Trusted => match parse_proxy_header(stream) {
            Ok(Some(proxied_addr)) => Ok(Some(proxied_addr)),
            Ok(None) => Ok(Some(peer_addr)),
            Err(error) => {
                if let Some(log) = log_sink {
                    let text =
                        format!("failed to read PROXY protocol header from {peer_addr}: {error}");
                    let message = rsync_warning!(text).with_role(Role::Daemon);
                    log_message(log, &message);
                }
                Err(error)
            }
        },
    }
}

/// Peeks at the first bytes from the client to determine the session style.
///
/// Currently unused because daemon connections always use the legacy protocol -
/// the server must send the `@RSYNCD:` greeting first, creating a deadlock if
/// we wait for client data to determine the style.
#[allow(dead_code)] // REASON: prepared for binary negotiation path; daemon always uses legacy
fn detect_session_style(stream: &TcpStream, fallback_available: bool) -> io::Result<SessionStyle> {
    stream.set_nonblocking(true)?;
    let mut peek_buf = [0u8; LEGACY_DAEMON_PREFIX_LEN];
    let decision = match stream.peek(&mut peek_buf) {
        Ok(0) => Ok(SessionStyle::Legacy),
        Ok(_) => {
            if peek_buf[0] == b'@' {
                Ok(SessionStyle::Legacy)
            } else {
                Ok(SessionStyle::Binary)
            }
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock && fallback_available => {
            Ok(SessionStyle::Binary)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(SessionStyle::Legacy),
        Err(error) => Err(error),
    };
    let restore_result = stream.set_nonblocking(false);
    match (decision, restore_result) {
        (Ok(style), Ok(())) => Ok(style),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Err(primary), Err(restore)) => Err(io::Error::new(
            primary.kind(),
            format!("{primary}; also failed to restore blocking mode: {restore}"),
        )),
    }
}

/// Discriminates between the two wire-level negotiation styles.
///
/// The legacy style uses line-oriented `@RSYNCD:` text messages for the
/// greeting and module selection phases. The binary style uses 4-byte
/// little-endian integers for the initial version exchange, as used by
/// the multiplex I/O layer in protocol versions 28+.
///
/// In daemon mode the protocol is always legacy - the server sends the
/// `@RSYNCD:` greeting first and the client responds in kind.
///
/// upstream: clientserver.c - daemon connections always use the legacy
/// `@RSYNCD:` greeting protocol.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionStyle {
    /// Line-oriented `@RSYNCD:` text protocol.
    Legacy,
    /// Binary 4-byte LE version exchange followed by multiplex frames.
    #[allow(dead_code)] // REASON: prepared for binary negotiation path
    Binary,
}

/// How a daemon session ended when it ended with a non-zero status.
///
/// Upstream's per-connection child ends in `exit_cleanup()`, whose
/// `log_exit()` trailer goes through `rwrite()` (log.c:1242-1243, :546-594).
/// A refusal is reported before the multiplexed stream starts, so an rsh-run
/// daemon's trailer reaches its stderr. A transfer that ran has already sent
/// its own diagnostics to the peer, and the trailer it ends with is queued
/// behind the final goodbye where nothing reads it: the client never sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SessionExit {
    /// The session was refused or aborted before any transfer ran.
    Refused(ExitCode),
    /// The session was refused before the server arguments were parsed, after
    /// an FERROR `cause` line. Both the cause and the trailer reach an
    /// rsh-run daemon's stderr, and the trailer carries who_am_i()'s
    /// pre-fork `Receiver` role.
    ///
    /// upstream: exclude.c:136 rprintf(FERROR), then exit_cleanup() and
    /// log_exit() (log.c:1220-1246); rsync.c who_am_i().
    RefusedWithCause { exit: ExitCode, cause: String },
    /// The session was refused and has already written its cause and trailer
    /// where they belong, so the exit prints nothing more.
    Reported(ExitCode),
    /// The transfer ran and finished with this status.
    Transferred(ExitCode),
    /// The session ended before any transfer the way upstream's
    /// `start_daemon()` does when it returns -1. `main()` returns that value,
    /// or a TCP child passes it to `_exit()`, so the process exits 255 and
    /// prints nothing.
    ///
    /// upstream: clientserver.c:229-233, :1633-1634 (read_line_old() EOF),
    /// main.c:2191 `return start_daemon(...)`, clientserver.c:1909 (inetd),
    /// socket.c:771-774 `_exit(ret)`.
    Aborted,
}

impl SessionExit {
    /// The status the session's process exits with.
    pub(crate) const fn code(&self) -> ExitCode {
        match self {
            Self::Refused(code)
            | Self::RefusedWithCause { exit: code, .. }
            | Self::Reported(code)
            | Self::Transferred(code) => *code,
            Self::Aborted => ExitCode::from_raw(MODULE_ABORT_EXIT_CODE),
        }
    }
}

/// Maps the outcome of a single-session daemon run onto a process exit status.
///
/// The stdio and inetd entry points serve exactly one connection, so the process
/// plays the role of upstream's per-connection child: a session-fatal refusal
/// becomes the exit status, exactly as `exit_cleanup()` ends that child. An I/O
/// failure keeps the existing socket-IO code and `{context}: {error}` wording.
pub(crate) fn single_session_exit(
    outcome: io::Result<Option<SessionExit>>,
    context: &str,
) -> Result<(), DaemonError> {
    match outcome {
        Ok(None) => Ok(()),
        Ok(Some(SessionExit::Refused(exit))) => {
            let code = exit.as_i32();
            Err(DaemonError::new(
                code,
                rsync_error!(code, exit.description()).with_role(Role::Daemon),
            ))
        }
        Ok(Some(SessionExit::RefusedWithCause { exit, cause })) => {
            let code = exit.as_i32();
            Err(DaemonError::new(
                code,
                rsync_error!(code, exit.description()).with_role(Role::PreForkReceiver),
            )
            .with_preamble(cause))
        }
        Ok(Some(SessionExit::Reported(exit) | SessionExit::Transferred(exit))) => {
            Err(DaemonError::exit_status(exit))
        }
        Ok(Some(aborted @ SessionExit::Aborted)) => Err(DaemonError::exit_status(aborted.code())),
        Err(error) => Err(DaemonError::new(
            SOCKET_IO_EXIT_CODE,
            rsync_error!(SOCKET_IO_EXIT_CODE, format!("{context}: {error}"))
                .with_role(Role::Daemon),
        )),
    }
}

/// Takes the FSM's teardown edge as the session handler returns, forwarding
/// `exit_code` unchanged.
///
/// The edge is total, since a connection can be torn down from any lifecycle
/// state, so there is no error to propagate and none for a caller to discard.
/// Nothing reads the state once the handler returns, so what is worth
/// recording is the invariant rather than the value: a handler must not reach
/// a second teardown after already closing.
fn end_session(state: ConnectionState, exit_code: Option<SessionExit>) -> Option<SessionExit> {
    debug_assert!(
        !state.is_terminal(),
        "daemon session torn down twice, from {state:?}"
    );
    let _closed: ConnectionState = state.close();
    exit_code
}

/// Runs the legacy `@RSYNCD:` session protocol for a single connection.
///
/// Sends the greeting with the protocol version and supported digest list,
/// reads the client's version response and module request, then dispatches
/// to either `#list` handling or module-specific access control and transfer.
///
/// upstream: clientserver.c - the daemon greeting/response sequence is:
/// 1. Server sends `@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\n`
/// 2. Client responds with `@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\n`
/// 3. Client sends module name (or `#list`)
///
/// Returns `Some(code)` when the session ended the way upstream's per-connection
/// child ends on `exit_cleanup()` (currently only compat.c:911's
/// `RERR_UNSUPPORTED` auth-digest refusal). Upstream forks per connection, so the
/// listening parent is unaffected; only the single-session entry points (stdio,
/// inetd) turn the code into a process exit status.
#[cfg_attr(feature = "tracing", instrument(skip(stream, params), fields(peer = %peer), name = "legacy_session"))]
fn handle_legacy_session(
    stream: DaemonStream,
    peer: PeerAddress,
    params: LegacySessionParams<'_>,
) -> io::Result<Option<SessionExit>> {
    let LegacySessionParams {
        modules,
        motd,
        daemon_limit,
        log_sink,
        peer_host,
        reverse_lookup,
        daemon_timeout,
    } = params;
    let mut reader = BufReader::new(stream);
    // DIS-4.a R3: borrow the process-wide cache instead of rebuilding the
    // `@RSYNCD: OK\n` / `@RSYNCD: EXIT\n` boxes per accepted connection.
    let messages = LegacyMessageCache::shared();

    // FSM: connection starts in Greeting - the server is about to send the
    // @RSYNCD: greeting and wait for the client's version response.
    let mut conn_state = ConnectionState::Greeting;

    // DIS-4.a R2: write the cached newest-protocol greeting bytes directly,
    // skipping the per-accept `format!`/`push_str` chain.
    // upstream: clientserver.c:493 output_daemon_greeting
    // upstream: io.c write_buf() - everything before the transfer is written
    // directly; `--bwlimit` paces what io_start_buffering_out() buffers.
    reader
        .get_mut()
        .write_all(cached_legacy_daemon_greeting())?;

    // upstream: clientserver.c exchange_protocols() - immediately after the
    // greeting the daemon dumps the MOTD file verbatim and appends a single
    // trailing newline (write_sbuf(f_out, "\n")), before reading the client's
    // version/module request. A read error goes to the log and ends the
    // connection. The MOTD precedes every response, including an @ERROR refusal
    // for an unknown module.
    match motd.send(|bytes| reader.get_mut().write_all(bytes)) {
        Ok(()) => {}
        Err(MotdError::Send(error)) => return Err(error),
        Err(MotdError::Read { path, error }) => {
            if let Some(log) = log_sink.as_ref() {
                log_motd_read_failure(log, &path, &error);
            }
            return Ok(end_session(conn_state, Some(SessionExit::Aborted)));
        }
    }

    let mut request = None;
    let mut negotiated_protocol = None;
    let mut unsupported_peer_protocol = None;
    let mut client_digests: Option<String> = None;
    let mut session_exit_code: Option<SessionExit> = None;
    let mut early_input_data: Option<Vec<u8>> = None;

    // upstream: clientserver.c:1535 - `set_daemon_handshake_timeout(
    // daemon_handshake_timeout(-1))` is armed before ANY peer input is read,
    // from the DAEMON-WIDE `timeout` (module -1). No module has been selected
    // here, and a module's own value can only shorten a LATER phase, so the
    // global value is the only correct input to this arm.
    let deadline = HandshakeDeadline::armed(handshake_timeout(daemon_timeout));
    // A second descriptor onto the same socket, so the deadline can clamp
    // SO_RCVTIMEO without aliasing the reader's borrow. `None` for stdio, where
    // there is no socket to clamp and the deadline's own expiry arm is the
    // whole bound.
    let deadline_socket = reader
        .get_ref()
        .tcp_stream()
        .and_then(|stream| stream.try_clone().ok());

    // TCP_QUICKACK is one-shot; re-arm before each handshake read so every
    // round's ACK stays immediate across the multi-line greeting exchange.
    // upstream: clientserver.c:1508,1520,1635 - every pre-module line is read
    // into `char line[1024]`.
    while let Some(line) = match read_bounded_line(
        &mut DeadlineBufRead::new(&mut reader, deadline_socket.as_ref(), &deadline),
        HANDSHAKE_LINE_BUFSIZ,
    ) {
        Ok(line) => line,
        // upstream: io.c:160-167 - the deadline is consulted at the wait, and an
        // elapsed one DIAGNOSES then exits RERR_TIMEOUT. The read error itself
        // is only the messenger: both the guard's own refusal and SO_RCVTIMEO
        // surface as TimedOut, so the deadline - not the errno - decides.
        Err(error) if deadline.expired() => {
            if let Some(log) = log_sink.as_ref() {
                let message =
                    rsync_error!(30, handshake_timeout_message("rsyncd")).with_role(Role::Daemon);
                log_message(log, &message);
            }
            let _ = error;
            // FSM: -> Closing on the expired handshake deadline.
            return Ok(end_session(
                conn_state,
                Some(SessionExit::Refused(ExitCode::Timeout)),
            ));
        }
        Err(error) => return Err(error),
    } {
        // upstream: clientserver.c:196-240 exchange_protocols() (am_client == 0) -
        // the daemon validates the client's version greeting before proceeding,
        // refusing a line that is not a banner at all, or one that omits the
        // subprotocol value (protocol >= 30) or the digest name list
        // (protocol > 31). `reject_malformed_client_greeting` owns which of those
        // applies; the refusal is a fatal pre-OK @ERROR line, after which the
        // client returns and the socket closes.
        if negotiated_protocol.is_none()
            && let Some(error) = reject_malformed_client_greeting(&line)
        {
            reader.get_mut().write_all(error.line().as_bytes())?;
            reader.get_mut().write_all(b"\n")?;
            reader.get_mut().flush()?;
            // FSM: -> Closing after the fatal @ERROR refusal.
            // upstream: clientserver.c:236-267 - every greeting refusal in
            // exchange_protocols() returns -1, which start_daemon() passes on
            // (clientserver.c:1629-1630), so the process exits 255.
            return Ok(end_session(conn_state, Some(SessionExit::Aborted)));
        }
        match parse_legacy_daemon_message(&line) {
            // upstream: clientserver.c:1631-1635 start_daemon() - the version
            // line is read exactly once, by exchange_protocols(); the very next
            // read_line_old() is the request line whatever it contains. A
            // second `@RSYNCD:` banner is therefore a module name, not a
            // re-greeting, and falls through to the unknown-module refusal.
            // Taking the Greeting -> ModuleSelect edge again instead would fail
            // the FSM's ordering check, and a session error is fatal to the
            // whole listener (workers.rs join_worker), so a peer could end the
            // daemon with two greeting lines.
            Ok(LegacyDaemonMessage::Version(version)) if negotiated_protocol.is_none() => {
                // upstream: clientserver.c:226-230 exchange_protocols() -
                // `daemon_auth_choices = strchr(buf + 9, ' ')` keeps the client's
                // digest name list for negotiate_daemon_auth(). The Version
                // variant carries only the version, so re-parse the raw line for
                // the rest of it. `None` here is upstream's NULL and `Some("")`
                // its non-NULL empty `strdup`; the two negotiate differently, so
                // the empty case must survive the round trip through `String`.
                client_digests =
                    parse_legacy_daemon_greeting_details(&line)
                        .ok()
                        .and_then(|greeting| {
                            greeting.advertised_digests().names().map(ToOwned::to_owned)
                        });
                // Record the negotiated protocol version but do NOT send @RSYNCD: OK here.
                // The OK is only sent after the module is selected and approved, not after
                // the version exchange. Sending OK here causes the client to misinterpret
                // subsequent protocol messages.
                negotiated_protocol = Some(version);
                // FSM: Greeting -> ModuleSelect - version exchange complete,
                // now waiting for the client to request a module name.
                conn_state = conn_state
                    .transition(ConnectionState::ModuleSelect)
                    .map_err(transition_error)?;
                continue;
            }
            // upstream: clientserver.c:236 exchange_protocols() only sscanf's the
            // client's number; a version outside [MIN_PROTOCOL_VERSION,
            // MAX_PROTOCOL_VERSION] is still the greeting, never a module name.
            // setup_protocol() refuses it after `@RSYNCD: OK` (compat.c:627-631),
            // so the session runs at the nearest supported version until then:
            // ours for a newer peer (clientserver.c:269-270), the floor for an
            // older one, which keeps upstream's newline-separated argv below 30.
            Err(NegotiationError::UnsupportedVersion(raw)) if negotiated_protocol.is_none() => {
                client_digests = advertised_digests_in_greeting(&line)
                    .names()
                    .map(|names| names.trim().to_owned());
                negotiated_protocol = Some(if raw > u32::from(ProtocolVersion::NEWEST.as_u8()) {
                    ProtocolVersion::NEWEST
                } else {
                    ProtocolVersion::OLDEST
                });
                unsupported_peer_protocol = Some(raw);
                conn_state = conn_state
                    .transition(ConnectionState::ModuleSelect)
                    .map_err(transition_error)?;
                continue;
            }
            // A banner arriving after the version exchange is the request line.
            // So is any other `@RSYNCD: ...` payload, `@RSYNCD: OPTION ...`
            // included: upstream has no client-to-daemon option line, and
            // `start_daemon` reads exactly one request line after the greeting
            // (clientserver.c:1638-1671), so it answers `@ERROR: Unknown module
            // '@RSYNCD: OPTION ...'`. Module parameters come only from the
            // operator's config and the daemon's own `--dparam`
            // (loadparm.c:685 set_dparams()), never from the peer.
            //
            // `@RSYNCD: EXIT` is no exception: start_daemon() has no case for
            // it, so it reaches lp_number() like any other name and is answered
            // `@ERROR: Unknown module '@RSYNCD: EXIT'` (clientserver.c:1661-1666).
            Ok(
                LegacyDaemonMessage::Version(_)
                | LegacyDaemonMessage::Other(_)
                | LegacyDaemonMessage::Exit,
            ) => {}
            Ok(
                LegacyDaemonMessage::Ok
                | LegacyDaemonMessage::Capabilities { .. }
                | LegacyDaemonMessage::AuthRequired { .. }
                | LegacyDaemonMessage::AuthChallenge { .. },
            ) => {
                request = Some(line);
                break;
            }
            Err(_) => {}
        }

        // upstream: clientserver.c:1636-1647 - only the first request line may
        // be `#early_input=<len>`: the daemon reads <len> raw bytes and then
        // exactly one more line, which is the request whatever it holds. A
        // second `#early_input=` is therefore an unknown `#` command.
        if early_input_data.is_none() {
            match early_input_length(&line) {
                EarlyInputLength::Absent => {}
                EarlyInputLength::Invalid => {
                    reader
                        .get_mut()
                        .write_all(b"@ERROR: invalid early_input length\n")?;
                    reader.get_mut().flush()?;
                    // FSM: -> Closing after the fatal @ERROR refusal.
                    // upstream: clientserver.c:1648-1651 `return -1`.
                    return Ok(end_session(conn_state, Some(SessionExit::Aborted)));
                }
                EarlyInputLength::Valid(len) => {
                    let mut data = vec![0u8; len];
                    // upstream: the payload is read under the same handshake
                    // deadline as the lines around it (clientserver.c:1642
                    // read_buf -> io.c safe_read).
                    match DeadlineBufRead::new(&mut reader, deadline_socket.as_ref(), &deadline)
                        .read_exact(&mut data)
                    {
                        Ok(()) => {}
                        Err(_) if deadline.expired() => {
                            if let Some(log) = log_sink.as_ref() {
                                let message = rsync_error!(30, handshake_timeout_message("rsyncd"))
                                    .with_role(Role::Daemon);
                                log_message(log, &message);
                            }
                            return Ok(end_session(
                                conn_state,
                                Some(SessionExit::Refused(ExitCode::Timeout)),
                            ));
                        }
                        // upstream: clientserver.c:1643 `read_buf()` - EOF
                        // inside the payload reaches whine_about_eof()
                        // (io.c:305-309), which prints this line and calls
                        // `exit_cleanup(RERR_STREAMIO)`. `stats.total_read`
                        // is still 0: the lines read so far came through
                        // read_line_old(), which does not count.
                        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                            let cause = EARLY_INPUT_EOF_MESSAGE.to_owned();
                            if let Some(log) = log_sink.as_ref() {
                                log_message(
                                    log,
                                    &rsync_info!(cause.clone()).with_role(Role::Daemon),
                                );
                                log_message(
                                    log,
                                    &rsync_error!(
                                        ExitCode::StreamIo.as_i32(),
                                        ExitCode::StreamIo.description()
                                    )
                                    .with_role(Role::PreForkReceiver),
                                );
                            }
                            return Ok(end_session(
                                conn_state,
                                Some(SessionExit::RefusedWithCause {
                                    exit: ExitCode::StreamIo,
                                    cause,
                                }),
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                    early_input_data = Some(data);
                    continue;
                }
            }
        }

        request = Some(line);
        break;
    }

    // upstream: clientserver.c:859, 1209 - `set_daemon_handshake_timeout(0)`
    // DISARMS the deadline once the peer-driven phase ends, so local setup,
    // operator hooks and the transfer itself are never measured against it.
    // oc's analogue is clearing the socket timeout the clamp left behind: the
    // deadline object goes out of scope here, but `SO_RCVTIMEO` would persist
    // on the fd and bound every later read. The descriptor is closed here too:
    // a process forked for a hook closes only the session's own.
    if let Some(socket) = deadline_socket {
        let _ = socket.set_read_timeout(None);
    }

    // upstream: clientserver.c:229-233, :1633-1634 - a failed `read_line_old()`
    // (EOF, or a line that overflows the buffer) before the greeting or the
    // request line returns -1 before any reply, so a session that never
    // produced a request line gets no listing and exits 255.
    let Some(request) = request else {
        // FSM: -> Closing without a request line.
        return Ok(end_session(conn_state, Some(SessionExit::Aborted)));
    };

    if request.is_empty() || request == "#list" {
        // upstream: clientserver.c:1513 - `if (!*line || strcmp(line,
        // "#list") == 0) { send_listing(); }` - both an empty module
        // name (the client connected with `rsync rsync://host/`) and an
        // explicit `#list` request fall through to the module listing.
        // The #list handler does NOT send @RSYNCD: CAP before the
        // listing; capabilities are only sent after module selection
        // during the transfer handshake.
        if let Some(log) = log_sink.as_ref() {
            log_list_request(
                log,
                peer_host_display(peer_host.as_deref(), reverse_lookup),
                &peer,
            );
        }
        respond_with_module_list(reader.get_mut(), modules, messages)?;
    } else if request.starts_with('#') {
        // upstream: clientserver.c:1520-1524 - `if (*line == '#') { io_printf(
        // f_out, "@ERROR: Unknown command '%s'\n", line); return -1; }`. A
        // `#`-prefixed request that is neither `#list` (handled above) nor the
        // already-consumed `#early_input=` command is a command the daemon does
        // not recognize. It is rejected with the unknown-command error - keeping
        // the raw line including the leading `#` - which is distinct from the
        // unknown-module response reserved for a bad module name. The client
        // treats `@ERROR` as fatal and closes without reading further.
        let error = AtError::UnknownCommand(sanitize_module_identifier(&request).into_owned());
        // upstream: clientserver.c:1668 `return -1`.
        send_error(
            reader.get_mut(),
            &error,
            SessionExit::Aborted,
            &mut session_exit_code,
        )?;
    } else {
        respond_with_module_request(
            &mut reader,
            daemon_limit,
            modules,
            &request,
            &peer,
            peer_host.as_deref(),
            log_sink.as_ref(),
            reverse_lookup,
            messages,
            negotiated_protocol,
            unsupported_peer_protocol,
            AdvertisedDigests::from(client_digests.as_deref()),
            &mut session_exit_code,
            early_input_data,
            conn_state,
        )?;
    }

    // FSM: -> Closing. Every branch above has finished with the client: the
    // module list was sent, the unknown command was refused, or the module
    // request ran to completion.
    Ok(end_session(conn_state, session_exit_code))
}

/// What the daemon prints when its client closes inside the `#early_input=`
/// payload.
///
/// upstream: io.c:305-307 whine_about_eof() - `RSYNC_NAME ": connection
/// unexpectedly closed (%s bytes received so far) [%s]\n"` with
/// `stats.total_read` 0 and `who_am_i()` still `Receiver`.
const EARLY_INPUT_EOF_MESSAGE: &str =
    "rsync: connection unexpectedly closed (0 bytes received so far) [Receiver]";

/// What a request line says about `#early_input=`.
#[derive(Debug, PartialEq, Eq)]
enum EarlyInputLength {
    /// The line is not an `#early_input=` command.
    Absent,
    /// The command's length is outside `1..=EARLY_INPUT_MAX_SIZE`.
    Invalid,
    /// The command announces this many raw bytes.
    Valid(usize),
}

/// Parses an `#early_input=<len>` command line.
///
/// The length is read as C `strtol(.., 10)` reads it: leading whitespace, an
/// optional sign, then the digits, ignoring any tail; no digits reads as 0.
///
/// upstream: clientserver.c:1636-1640 - `early_input_len = strtol(...)`, then
/// `<= 0 || > BIGPATHBUFLEN` is refused with `@ERROR: invalid early_input
/// length`.
fn early_input_length(line: &str) -> EarlyInputLength {
    let Some(rest) = line.strip_prefix(EARLY_INPUT_CMD) else {
        return EarlyInputLength::Absent;
    };
    let rest = rest.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match rest.as_bytes().first() {
        Some(b'-') => (true, &rest[1..]),
        Some(b'+') => (false, &rest[1..]),
        _ => (false, rest),
    };
    let end = digits
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(digits.len());
    // Any value past the bound is refused, so saturating keeps the verdict.
    let magnitude = digits[..end].bytes().fold(0usize, |acc, b| {
        acc.saturating_mul(10).saturating_add(usize::from(b - b'0'))
    });
    if negative || magnitude == 0 || magnitude > EARLY_INPUT_MAX_SIZE {
        EarlyInputLength::Invalid
    } else {
        EarlyInputLength::Valid(magnitude)
    }
}

fn handle_binary_session(
    mut stream: DaemonStream,
    log_sink: Option<SharedLogSink>,
) -> io::Result<()> {
    let mut client_bytes = [0u8; 4];
    stream.read_exact(&mut client_bytes)?;
    // upstream: io.c read_int() uses IVAL which is little-endian
    let client_raw = u32::from_le_bytes(client_bytes);
    ProtocolVersion::from_peer_advertisement(client_raw).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "binary negotiation protocol identifier outside supported range",
        )
    })?;

    // upstream: io.c write_int() uses SIVAL which is little-endian
    let server_bytes = u32::from(ProtocolVersion::NEWEST.as_u8()).to_le_bytes();
    stream.write_all(&server_bytes)?;
    stream.flush()?;

    let mut frames = Vec::new();
    MessageFrame::new(
        MessageCode::Error,
        HANDSHAKE_ERROR_PAYLOAD.as_bytes().to_vec(),
    )?
    .encode_into_writer(&mut frames)?;
    // upstream: io.c:send_msg_int — SIVAL is little-endian
    let exit_code = u32::try_from(FEATURE_UNAVAILABLE_EXIT_CODE).unwrap_or_default();
    MessageFrame::new(MessageCode::ErrorExit, exit_code.to_le_bytes().to_vec())?
        .encode_into_writer(&mut frames)?;
    stream.write_all(&frames)?;
    stream.flush()?;

    if let Some(log) = log_sink.as_ref() {
        let message =
            rsync_info!("binary negotiation forwarded error frames").with_role(Role::Daemon);
        log_message(log, &message);
    }

    Ok(())
}

#[cfg(test)]
mod session_runtime_tests {
    use super::*;

    #[test]
    fn session_style_eq_legacy() {
        assert_eq!(SessionStyle::Legacy, SessionStyle::Legacy);
    }

    #[test]
    fn session_style_eq_binary() {
        assert_eq!(SessionStyle::Binary, SessionStyle::Binary);
    }

    #[test]
    fn session_style_ne() {
        assert_ne!(SessionStyle::Legacy, SessionStyle::Binary);
    }

    #[test]
    fn session_style_clone() {
        let style = SessionStyle::Legacy;
        let cloned = style;
        assert_eq!(style, cloned);
    }

    #[test]
    fn session_style_debug() {
        let style = SessionStyle::Legacy;
        let debug = format!("{style:?}");
        assert!(debug.contains("Legacy"));
    }

    #[test]
    fn session_params_fields() {
        let modules: Vec<ModuleRuntime> = vec![];
        let motd = Motd::default();
        let params = SessionParams {
            modules: &modules,
            motd: &motd,
            daemon_limit: None,
            log_sink: None,
            reverse_lookup: false,
            proxy_policy: ProxyProtocolPolicy::Disabled,
            daemon_timeout: None,
            unresolved_daemon_id: None,
        };
        assert!(params.modules.is_empty());
        assert_eq!(*params.motd, Motd::default());
        assert!(params.daemon_limit.is_none());
        assert!(!params.reverse_lookup);
        assert!(matches!(params.proxy_policy, ProxyProtocolPolicy::Disabled));
    }

    #[test]
    fn session_params_with_limits() {
        let modules: Vec<ModuleRuntime> = vec![];
        let motd = Motd::default();
        let limit = NonZeroU64::new(1000);
        let params = SessionParams {
            modules: &modules,
            motd: &motd,
            daemon_limit: limit,
            log_sink: None,
            reverse_lookup: true,
            proxy_policy: ProxyProtocolPolicy::Disabled,
            daemon_timeout: None,
            unresolved_daemon_id: None,
        };
        assert_eq!(params.daemon_limit, NonZeroU64::new(1000));
        assert!(params.reverse_lookup);
    }

    #[test]
    fn legacy_session_params_fields() {
        let modules: Vec<ModuleRuntime> = vec![];
        let motd = Motd::default();
        let params = LegacySessionParams {
            modules: &modules,
            motd: &motd,
            daemon_limit: None,
            log_sink: None,
            peer_host: None,
            reverse_lookup: false,
            daemon_timeout: None,
        };
        assert!(params.modules.is_empty());
        assert!(params.peer_host.is_none());
    }

    #[test]
    fn legacy_session_params_with_host() {
        let modules: Vec<ModuleRuntime> = vec![];
        let motd = Motd::default();
        let params = LegacySessionParams {
            modules: &modules,
            motd: &motd,
            daemon_limit: None,
            log_sink: None,
            peer_host: Some("example.com".to_owned()),
            reverse_lookup: true,
            daemon_timeout: None,
        };
        assert_eq!(params.peer_host.as_deref(), Some("example.com"));
        assert!(params.reverse_lookup);
    }

    /// Runs one session over captured streams against a daemon limited to
    /// 1 KiB/s and returns what the client received.
    fn limited_session(motd: &Motd, request: &str) -> String {
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().expect("capture").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let input = format!("@RSYNCD: 32.0 sha512 md5\n{request}\n");
        let stream = DaemonStream::stdio(crate::daemon_stream::StdioPair::new(
            Box::new(io::Cursor::new(input.into_bytes())),
            Box::new(Capture(Arc::clone(&sent))),
        ));
        let params = LegacySessionParams {
            modules: &[],
            motd,
            daemon_limit: NonZeroU64::new(1024),
            log_sink: None,
            peer_host: None,
            reverse_lookup: false,
            daemon_timeout: None,
        };
        let peer = PeerAddress::from_socket(SocketAddr::from(([127, 0, 0, 1], 1)));
        handle_legacy_session(stream, peer, params).expect("the session ends");
        let sent = sent.lock().expect("capture");
        String::from_utf8(sent.clone()).expect("the session is text")
    }

    /// A daemon's `--bwlimit` is for transfers. The greeting, the motd, the
    /// module list and a refusal go out at once: a long motd must not keep a
    /// client waiting for seconds before it can even send its request.
    ///
    /// upstream: io.c write_buf() writes directly until
    /// io_start_buffering_out() has been called, which happens when the
    /// transfer starts; only perform_io() calls sleep_for_bwlimit().
    #[test]
    fn the_texts_before_a_transfer_are_not_paced() {
        let mut pauses = ::core::bandwidth::recorded_sleep_session();
        pauses.clear();
        let line = "m".repeat(2048);
        let mut motd = Motd::default();
        motd.append_line(&line);

        let listing = limited_session(&motd, "#list");
        assert!(listing.contains(&line), "{listing}");
        assert!(listing.ends_with("@RSYNCD: EXIT\n"), "{listing}");
        let refusal = limited_session(&motd, "nosuchmodule");
        assert!(refusal.contains("@ERROR: Unknown module"), "{refusal}");

        assert!(pauses.take().is_empty(), "the daemon paused");
    }

    #[test]
    fn early_input_length_reads_a_valid_command() {
        assert_eq!(
            early_input_length("#early_input=11"),
            EarlyInputLength::Valid(11)
        );
        assert_eq!(
            early_input_length(&format!("#early_input={EARLY_INPUT_MAX_SIZE}")),
            EarlyInputLength::Valid(EARLY_INPUT_MAX_SIZE)
        );
    }

    #[test]
    fn early_input_length_ignores_other_lines() {
        assert_eq!(early_input_length("mymodule"), EarlyInputLength::Absent);
        assert_eq!(early_input_length(""), EarlyInputLength::Absent);
        assert_eq!(early_input_length("#list"), EarlyInputLength::Absent);
    }

    /// upstream: clientserver.c:1637-1640 - `strtol` reads a numeric prefix, so
    /// a trailing tail is ignored, and anything that is not a positive length
    /// within `BIGPATHBUFLEN` is refused.
    #[test]
    fn early_input_length_follows_strtol() {
        assert_eq!(
            early_input_length("#early_input= +12abc"),
            EarlyInputLength::Valid(12)
        );
        for invalid in [
            "#early_input=0".to_owned(),
            "#early_input=-5".to_owned(),
            "#early_input=abc".to_owned(),
            "#early_input=".to_owned(),
            format!("#early_input={}", EARLY_INPUT_MAX_SIZE + 1),
            "#early_input=99999999999999999999999".to_owned(),
        ] {
            assert_eq!(
                early_input_length(&invalid),
                EarlyInputLength::Invalid,
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn early_input_cmd_constant_matches_upstream() {
        assert_eq!(EARLY_INPUT_CMD, "#early_input=");
    }

    #[test]
    fn early_input_max_size_is_5k() {
        assert_eq!(EARLY_INPUT_MAX_SIZE, 5120);
    }

    #[test]
    fn fsm_greeting_to_module_select() {
        let state = ConnectionState::Greeting;
        let state = state.transition(ConnectionState::ModuleSelect).unwrap();
        assert_eq!(state, ConnectionState::ModuleSelect);
    }

    #[test]
    fn fsm_module_select_to_closing_on_list() {
        let state = ConnectionState::ModuleSelect;
        let state = state.close();
        assert!(state.is_terminal());
    }

    #[test]
    fn fsm_full_lifecycle_without_auth() {
        let mut state = ConnectionState::Greeting;
        state = state.transition(ConnectionState::ModuleSelect).unwrap();
        state = state.transition(ConnectionState::Transferring).unwrap();
        state = state.close();
        assert!(state.is_terminal());
    }

    #[test]
    fn fsm_full_lifecycle_with_auth() {
        let mut state = ConnectionState::Greeting;
        state = state.transition(ConnectionState::ModuleSelect).unwrap();
        state = state.transition(ConnectionState::Authenticating).unwrap();
        state = state.transition(ConnectionState::Transferring).unwrap();
        state = state.close();
        assert!(state.is_terminal());
    }

    #[test]
    fn fsm_early_close_from_module_select() {
        let mut state = ConnectionState::Greeting;
        state = state.transition(ConnectionState::ModuleSelect).unwrap();
        state = state.close();
        assert!(state.is_terminal());
    }

    #[test]
    fn fsm_auth_failure_transitions_to_closing() {
        let mut state = ConnectionState::Greeting;
        state = state.transition(ConnectionState::ModuleSelect).unwrap();
        state = state.transition(ConnectionState::Authenticating).unwrap();
        state = state.close();
        assert!(state.is_terminal());
    }

    #[test]
    fn fsm_skip_auth_to_transfer() {
        let mut state = ConnectionState::Greeting;
        state = state.transition(ConnectionState::ModuleSelect).unwrap();
        // When no auth required, skip Authenticating and go to Transferring.
        state = state.transition(ConnectionState::Transferring).unwrap();
        assert_eq!(state, ConnectionState::Transferring);
    }

    #[test]
    fn fsm_invalid_greeting_to_transferring() {
        let state = ConnectionState::Greeting;
        let result = state.transition(ConnectionState::Transferring);
        assert!(result.is_err());
    }

    /// Teardown is not a progression, so the handler cannot reach `Closing`
    /// through `transition` at all - `end_session` owns the edge.
    #[test]
    fn fsm_closing_is_not_a_transition_target() {
        let state = ConnectionState::ModuleSelect;
        assert!(state.transition(ConnectionState::Closing).is_err());
    }

    /// `end_session` forwards the session exit code untouched: the teardown
    /// edge must not swallow the code the caller has to surface as the process
    /// exit status in the stdio and inetd modes.
    #[test]
    fn end_session_forwards_exit_code() {
        assert_eq!(end_session(ConnectionState::ModuleSelect, None), None);
        assert_eq!(
            end_session(
                ConnectionState::Authenticating,
                Some(SessionExit::Refused(UNSUPPORTED_AUTH_DIGEST_EXIT_CODE))
            ),
            Some(SessionExit::Refused(UNSUPPORTED_AUTH_DIGEST_EXIT_CODE))
        );
    }

    #[test]
    fn transition_error_produces_invalid_data() {
        let err = InvalidTransition {
            from: ConnectionState::Greeting,
            to: ConnectionState::Transferring,
        };
        let io_err = transition_error(err);
        assert_eq!(io_err.kind(), io::ErrorKind::InvalidData);
        assert!(io_err.to_string().contains("Greeting"));
        assert!(io_err.to_string().contains("Transferring"));
    }
}
