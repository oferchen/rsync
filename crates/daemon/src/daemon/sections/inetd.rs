// Inetd stdin detection for standalone daemon mode.
//
// upstream: clientserver.c:1810-1824 - `daemon_main()` checks
// `is_inetd_socket(STDIN_FILENO)` before entering the TCP accept loop. When
// stdin is a connected IP stream (inetd invocation, or `RSYNC_CONNECT_PROG`,
// whose `sock_exec()` hands the program a loopback TCP pair), the daemon
// serves a single session over stdin/stdout instead of binding a TCP listener.

/// Checks whether stdin is an inetd connection.
///
/// True only for a `SOCK_STREAM` socket whose peer is `AF_INET` or
/// `AF_INET6`. A launcher that gives the process a local socket for its own
/// I/O - an `AF_UNIX` socketpair, as an ADB shell without a PTY does - must
/// not select inetd mode: that daemon is meant to listen, and serving the
/// launcher's socket instead leaves the port unbound and logs the session as
/// `connect from UNKNOWN`. `socket2::SockAddr::as_socket()` yields an address
/// only for the two IP families, which is exactly upstream's family test.
///
/// On non-Unix platforms this always returns `false` since inetd-style
/// invocation does not apply.
///
/// upstream: clientserver.c:1761-1780 - `is_inetd_socket()`.
#[cfg(unix)]
fn is_stdin_socket() -> bool {
    is_inetd_socket(&io::stdin())
}

/// The inetd connection on stdin as a TCP stream of its own, so the session
/// reads and writes that socket rather than stdin and stdout.
#[cfg(unix)]
fn inherited_stdin_socket() -> io::Result<TcpStream> {
    use std::os::fd::AsFd;
    Ok(TcpStream::from(io::stdin().as_fd().try_clone_to_owned()?))
}

/// Without inetd support there is no inherited socket to adopt.
#[cfg(not(unix))]
fn inherited_stdin_socket() -> io::Result<TcpStream> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// The descriptor test behind [`is_stdin_socket`], for any descriptor.
#[cfg(unix)]
fn is_inetd_socket(fd: &impl std::os::fd::AsFd) -> bool {
    // socket2::SockRef::from() on Unix takes &impl AsFd, so this is entirely
    // safe (no unsafe block needed). A non-socket fails both
    // getsockopt(SO_TYPE) and getpeername with ENOTSOCK.
    let sock = socket2::SockRef::from(fd);
    if !sock
        .r#type()
        .is_ok_and(|kind| kind == socket2::Type::STREAM)
    {
        return false;
    }
    let Ok(peer) = sock.peer_addr() else {
        return false;
    };
    if peer.as_socket().is_some() {
        return true;
    }
    // upstream 3.5.2: clientserver.c:1783-1806 - socket activation may supply a
    // connected Unix stream whose local endpoint has a name (non-empty sun_path).
    if peer.is_unix() {
        return sock.local_addr().is_ok_and(|local| {
            local
                .as_pathname()
                .is_some_and(|p| !p.as_os_str().is_empty())
                || local.as_abstract_namespace().is_some()
        });
    }
    false
}

#[cfg(not(unix))]
fn is_stdin_socket() -> bool {
    false
}

/// Serves a single daemon session over stdin/stdout for inetd-style invocations.
///
/// This is the inetd equivalent of the TCP accept loop: the daemon reads and
/// writes the `@RSYNCD:` protocol over the inherited stdin/stdout file
/// descriptors, then exits. No TCP binding, signal registration, or
/// daemonization occurs.
///
/// upstream: clientserver.c:1812-1823 - when `is_inetd_socket(STDIN_FILENO)`
/// is true, `daemon_main()` redirects stdout/stderr to `/dev/null` and calls
/// `start_daemon(STDIN_FILENO, STDIN_FILENO)`.
fn serve_inetd_session(options: RuntimeOptions) -> Result<(), DaemonError> {
    #[cfg(unix)]
    SESSION_PROCESS.store(true, Ordering::Relaxed);
    // upstream: clientserver.c:1823 - start_daemon(STDIN_FILENO, STDIN_FILENO)
    // reads and writes the one inherited socket; stdout is not the client.
    let socket = inherited_stdin_socket().map_err(|err| {
        let code = ExitCode::SocketIo;
        DaemonError::with_code(
            code,
            rsync_error!(
                code.as_i32(),
                format!("failed to adopt the inherited stdin socket: {err}")
            )
            .with_role(Role::Daemon),
        )
    })?;
    // upstream: clientserver.c:1823 - the session socket is STDIN_FILENO.
    serve_socket_session(options, socket, 0, "inetd daemon session failed")
}

/// Serves one session on an already-connected socket, then returns.
///
/// The inetd path and a Windows daemon's per-connection session child both
/// end up here: each process serves exactly one connection after loading the
/// configuration itself, as upstream's `start_daemon()` does
/// (clientserver.c:1434).
fn serve_socket_session(
    options: RuntimeOptions,
    socket: TcpStream,
    fd: u64,
    failure_context: &str,
) -> Result<(), DaemonError> {
    let brand = options.brand;

    let RuntimeOptions {
        modules,
        motd_lines,
        bandwidth_limit,
        log_file,
        reverse_lookup,
        lock_file,
        daemon_timeout,
        proxy_protocol,
        proxy_protocol_hosts,
        unresolved_daemon_id,
        ..
    } = options;

    let (log_sink, log_fallback) = match log_file {
        Some(path) => match open_daemon_log_sink(&path, brand) {
            Ok(sink) => (Some(sink), None),
            Err(fallback) => (None, Some(fallback)),
        },
        None => (None, None),
    };
    if let Some(fallback) = &log_fallback {
        fallback.report();
    }

    // Inetd path serves one session in this process and exits, but the
    // hardening is still cheap insurance: PR_SET_NO_NEW_PRIVS prevents
    // any later setuid exec (e.g. a pre-xfer-exec hook configured on the
    // requested module) from regaining privileges, and the LSM audit line
    // makes the active kernel defenses visible to operators inspecting
    // inetd-style logs.
    apply_startup_hardening(log_sink.as_ref());

    // The lock file matters MORE here than on the accept loop, not less. This
    // process serves one session and exits, so there is no in-process counter
    // spanning concurrent inetd children - the `fcntl` byte-range lock is the
    // only mechanism that can enforce `max connections` across them.
    let (modules, _connection_limiter) = build_module_runtimes_with_lock_file(modules, lock_file)?;

    // Verify required Linux capabilities are present before serving the inetd
    // session. Mirrors the standalone path so per-module
    // `uid = root` modules fail loud at startup instead of producing a
    // confusing per-file `chown failed` mid-transfer. No-op on non-Linux.
    if let Err(reason) = preflight_required_capabilities(&modules) {
        return Err(DaemonError::new(
            FEATURE_UNAVAILABLE_EXIT_CODE,
            rsync_error!(
                FEATURE_UNAVAILABLE_EXIT_CODE,
                format!("oc-rsyncd: error: {reason}")
            )
            .with_role(Role::Daemon),
        ));
    }

    // upstream: clientserver.c:1823 - `start_daemon(STDIN_FILENO, STDIN_FILENO)`.
    // Under inetd, fd 0 IS the connected socket, so `client_addr()` skips the
    // environment arm entirely and `client_sockaddr()` reads the real peer via
    // `getpeername` (clientname.c:319-327). A fabricated address here would
    // evaluate every `hosts allow` / `hosts deny` rule against the wrong peer.
    let peer_addr = match socket.peer_addr() {
        Ok(addr) => addr,
        // upstream: clientname.c:323-326 - `getpeername` failure is fatal
        // (`exit_cleanup(RERR_SOCKETIO)`), never a fallback address. Serving a
        // session whose peer cannot be named would evaluate the ACL against
        // nothing.
        Err(err) => {
            #[cfg(unix)]
            if socket2::SockRef::from(&socket)
                .peer_addr()
                .is_ok_and(|peer| peer.is_unix())
            {
                SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0))
            } else {
                let code = ExitCode::SocketIo;
                return Err(DaemonError::with_code(
                    code,
                    rsync_error!(
                        code.as_i32(),
                        format!("getpeername on fd{fd} failed: {err}")
                    )
                    .with_role(Role::Daemon),
                ));
            }
            #[cfg(not(unix))]
            {
                let code = ExitCode::SocketIo;
                return Err(DaemonError::with_code(
                    code,
                    rsync_error!(
                        code.as_i32(),
                        format!("getpeername on fd{fd} failed: {err}")
                    )
                    .with_role(Role::Daemon),
                ));
            }
        }
    };
    let mut stream = DaemonStream::plain(socket);

    // upstream: clientserver.c:1452-1455 - the inetd child runs the same
    // `proxy protocol` gate as a forked listener child: start_daemon() is the
    // shared entry point (daemon_main() calls it for an inetd socket at :1759).
    let proxy_policy = ProxyProtocolPolicy::new(proxy_protocol, proxy_protocol_hosts);
    let peer_addr =
        match admit_proxy_protocol_peer(&mut stream, peer_addr, &proxy_policy, log_sink.as_ref()) {
            Ok(Some(addr)) => addr,
            // upstream: start_daemon() returns -1 and the process exits.
            Ok(None) => return Ok(()),
            Err(err) => {
                let code = ExitCode::SocketIo;
                return Err(DaemonError::with_code(
                    code,
                    rsync_error!(
                        code.as_i32(),
                        format!("failed to read PROXY protocol header: {err}")
                    )
                    .with_role(Role::Daemon),
                ));
            }
        };

    // upstream: clientname.c `client_name` forward-confirms the reverse-DNS
    // name unconditionally, so this pre-module log/registry name is confirmed
    // too. Per-module `forward lookup` still governs the access-control match
    // in `module_peer_hostname`.
    let peer_host = if reverse_lookup {
        lookup_peer_host(peer_addr.ip(), log_sink.as_ref())
    } else {
        None
    };

    if refuse_unresolved_daemon_id(unresolved_daemon_id.as_ref(), log_sink.as_ref()) {
        return single_session_exit(Ok(Some(SessionExit::Aborted)), failure_context);
    }

    let peer = PeerAddress::from_socket(peer_addr);
    if let Some(log) = log_sink.as_ref() {
        log_connection(
            log,
            peer_host_display(peer_host.as_deref(), reverse_lookup),
            &peer,
        );
    }

    let outcome = handle_legacy_session(
        stream,
        peer,
        LegacySessionParams {
            modules: &modules,
            motd_lines: &motd_lines,
            daemon_limit: bandwidth_limit,
            log_sink,
            peer_host,
            reverse_lookup,
            daemon_timeout,
        },
    );

    single_session_exit(outcome, failure_context)
}

#[cfg(test)]
mod inetd_tests {
    use super::*;

    /// Verifies that `is_stdin_socket()` returns `false` when run from a normal
    /// terminal or test harness (stdin is a pipe or pty, not a socket).
    #[test]
    fn stdin_is_not_socket_in_test_harness() {
        assert!(!is_stdin_socket());
    }

    /// A connected TCP stream is what inetd hands the daemon, so it must
    /// select the single-session path.
    #[cfg(unix)]
    #[test]
    fn connected_tcp_stream_is_an_inetd_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let client =
            std::net::TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        assert!(is_inetd_socket(&server));
        assert!(is_inetd_socket(&client));
    }

    /// A local socket on stdin (an ADB shell without a PTY) is the launcher's
    /// own I/O channel, not a client connection. Treating it as inetd leaves
    /// the daemon's port unbound and logs `connect from UNKNOWN`.
    /// upstream: clientserver.c:1775-1779 accepts only AF_INET/AF_INET6.
    #[cfg(unix)]
    #[test]
    fn unix_socketpair_is_not_an_inetd_socket() {
        let (ours, _peer) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        assert!(!is_inetd_socket(&ours));
    }

    /// An IP peer alone is not enough: inetd supplies a stream, and a
    /// connected datagram socket must not be served as one.
    /// upstream: clientserver.c:1771 `type != SOCK_STREAM`.
    #[cfg(unix)]
    #[test]
    fn connected_udp_socket_is_not_an_inetd_socket() {
        let a = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind a");
        let b = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind b");
        a.connect(b.local_addr().expect("addr")).expect("connect");
        assert!(!is_inetd_socket(&a));
    }

    /// An inetd session whose config names no such `daemon gid` or
    /// `daemon uid` ends before the greeting: the client receives nothing,
    /// the process exits 255 without a trailer, and the daemon log holds the
    /// refusal line and no `connect from` line.
    ///
    /// upstream: clientserver.c:1823 runs the inetd session through
    /// `start_daemon()`, whose clientserver.c:1506-1532 checks log `Invalid
    /// daemon gid: %s` / `Invalid daemon uid: %s` and return -1.
    #[cfg(unix)]
    #[test]
    fn an_inetd_session_refuses_an_unresolvable_daemon_id() {
        use std::io::{Read as _, Write as _};

        for (directive, expected) in [
            (
                "daemon uid = oc_no_such_user_zz",
                "Invalid daemon uid: oc_no_such_user_zz",
            ),
            (
                "daemon gid = oc_no_such_group_zz",
                "Invalid daemon gid: oc_no_such_group_zz",
            ),
        ] {
            let dir = tempfile::tempdir().expect("config dir");
            let log_path = dir.path().join("daemon.log");
            let config = dir.path().join("rsyncd.conf");
            std::fs::write(
                &config,
                format!(
                    "log file = {}\n{directive}\n[data]\npath = {}\n",
                    log_path.display(),
                    dir.path().display()
                ),
            )
            .expect("write config");
            let options = RuntimeOptions::parse(&[
                std::ffi::OsString::from("--config"),
                config.into_os_string(),
            ])
            .expect("an unresolvable daemon id must load");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let mut client = std::net::TcpStream::connect(listener.local_addr().expect("addr"))
                .expect("connect");
            client
                .write_all(b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\ndata\n")
                .expect("send client bytes");
            client
                .shutdown(std::net::Shutdown::Write)
                .expect("half-close the client");
            let (server, _) = listener.accept().expect("accept");

            let error = serve_socket_session(options, server, 0, "inetd daemon session failed")
                .expect_err("the session must not report success");

            assert_eq!(error.exit_code(), 255, "{expected}");
            assert!(!error.prints_trailer(), "{expected}");
            let mut received = Vec::new();
            let _ = client.read_to_end(&mut received);
            assert!(received.is_empty(), "{expected}: got {received:?}");
            let log = std::fs::read_to_string(&log_path).expect("read daemon log");
            assert_eq!(log.matches(expected).count(), 1, "log:\n{log}");
            assert!(!log.contains("connect from"), "log:\n{log}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn regular_file_is_not_an_inetd_socket() {
        let devnull = std::fs::File::open("/dev/null").expect("/dev/null");
        assert!(!is_inetd_socket(&devnull));
    }
}
