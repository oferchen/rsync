use super::*;

#[cfg(all(unix, feature = "quic"))]
use rsync_io::quic::QuicTransportTuning;

/// Strips the upstream `%Y/%m/%d %H:%M:%S [pid] ` log-file prefix
/// (upstream: log.c:179 logit()) so body assertions see the rendered text.
fn log_body(contents: &str) -> &str {
    contents.split_once("] ").map_or(contents, |(_, body)| body)
}

#[test]
fn format_connection_status_zero_connections() {
    assert_eq!(format_connection_status(0), "Idle; waiting for connections");
}

#[test]
fn format_connection_status_one_connection() {
    assert_eq!(format_connection_status(1), "Serving 1 connection");
}

#[test]
fn format_connection_status_multiple_connections() {
    assert_eq!(format_connection_status(5), "Serving 5 connections");
}

#[test]
fn normalize_peer_address_preserves_ipv4() {
    let addr: SocketAddr = "192.168.1.1:8873".parse().unwrap();
    assert_eq!(normalize_peer_address(addr), addr);
}

#[test]
fn normalize_peer_address_preserves_pure_ipv6() {
    let addr: SocketAddr = "[2001:db8::1]:8873".parse().unwrap();
    assert_eq!(normalize_peer_address(addr), addr);
}

#[test]
fn normalize_peer_address_converts_ipv4_mapped() {
    use std::net::{Ipv6Addr, SocketAddrV6};
    // IPv4-mapped IPv6: ::ffff:127.0.0.1
    let v6 = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001);
    let addr = SocketAddr::V6(SocketAddrV6::new(v6, 8873, 0, 0));
    let normalized = normalize_peer_address(addr);
    assert_eq!(normalized.to_string(), "127.0.0.1:8873");
}

#[test]
fn is_connection_closed_error_broken_pipe() {
    assert!(is_connection_closed_error(io::ErrorKind::BrokenPipe));
}

#[test]
fn is_connection_closed_error_connection_reset() {
    assert!(is_connection_closed_error(io::ErrorKind::ConnectionReset));
}

#[test]
fn is_connection_closed_error_connection_aborted() {
    assert!(is_connection_closed_error(io::ErrorKind::ConnectionAborted));
}

#[test]
fn is_connection_closed_error_other_errors_false() {
    assert!(!is_connection_closed_error(io::ErrorKind::NotFound));
    assert!(!is_connection_closed_error(io::ErrorKind::PermissionDenied));
    assert!(!is_connection_closed_error(io::ErrorKind::TimedOut));
}

#[test]
fn connection_counter_starts_at_zero() {
    let counter = ConnectionCounter::new();
    assert_eq!(counter.active(), 0);
}

#[test]
fn connection_counter_default_starts_at_zero() {
    let counter = ConnectionCounter::default();
    assert_eq!(counter.active(), 0);
}

#[test]
fn connection_counter_increments_on_acquire() {
    let counter = ConnectionCounter::new();
    let _guard = counter.acquire();
    assert_eq!(counter.active(), 1);
}

#[test]
fn connection_counter_decrements_on_guard_drop() {
    let counter = ConnectionCounter::new();
    let guard = counter.acquire();
    assert_eq!(counter.active(), 1);
    drop(guard);
    assert_eq!(counter.active(), 0);
}

#[test]
fn connection_counter_tracks_multiple_connections() {
    let counter = ConnectionCounter::new();
    let g1 = counter.acquire();
    let g2 = counter.acquire();
    let g3 = counter.acquire();
    assert_eq!(counter.active(), 3);

    drop(g2);
    assert_eq!(counter.active(), 2);

    drop(g1);
    assert_eq!(counter.active(), 1);

    drop(g3);
    assert_eq!(counter.active(), 0);
}

#[test]
fn connection_counter_clone_shares_state() {
    let counter = ConnectionCounter::new();
    let cloned = counter.clone();

    let _guard = counter.acquire();
    assert_eq!(cloned.active(), 1);

    let _guard2 = cloned.acquire();
    assert_eq!(counter.active(), 2);
}

#[test]
fn connection_counter_concurrent_access() {
    let counter = ConnectionCounter::new();
    let mut handles = vec![];

    for _ in 0..10 {
        let cloned = counter.clone();
        let handle = thread::spawn(move || {
            let guards: Vec<_> = (0..100).map(|_| cloned.acquire()).collect();
            assert!(cloned.active() >= 100);
            drop(guards);
        });
        handles.push(handle);
    }

    for handle in handles {
        handle.join().unwrap();
    }

    assert_eq!(counter.active(), 0);
}

#[test]
fn connection_guard_debug_format() {
    let counter = ConnectionCounter::new();
    let guard = counter.acquire();
    let debug = format!("{guard:?}");
    assert!(debug.contains("ConnectionGuard"));
}

#[test]
fn connection_counter_debug_format() {
    let counter = ConnectionCounter::new();
    let debug = format!("{counter:?}");
    assert!(debug.contains("ConnectionCounter"));
}

#[test]
fn describe_panic_payload_extracts_string_message() {
    let payload = std::panic::catch_unwind(|| {
        panic!("handler exploded: {}", "bad input");
    })
    .unwrap_err();
    let description = describe_panic_payload(payload);
    assert!(
        description.contains("handler exploded"),
        "expected String payload to be extracted, got: {description}"
    );
}

#[test]
fn describe_panic_payload_extracts_str_message() {
    let payload = std::panic::catch_unwind(|| {
        panic!("static str panic");
    })
    .unwrap_err();
    let description = describe_panic_payload(payload);
    assert_eq!(description, "static str panic");
}

#[test]
fn describe_panic_payload_handles_non_string_payload() {
    let payload = std::panic::catch_unwind(|| {
        std::panic::panic_any(42u32);
    })
    .unwrap_err();
    let description = describe_panic_payload(payload);
    assert_eq!(description, "unknown panic payload");
}

/// Reporting must be total: every outcome the platform's backing can produce
/// has to render without panicking, because the accept loop calls this on a
/// path that must never fail.
#[test]
fn every_session_outcome_reports_without_propagating() {
    report_worker_outcome(SessionOutcome::Ok, None);
    #[cfg(unix)]
    {
        report_worker_outcome(SessionOutcome::EndedWithStatus(SOCKET_IO_EXIT_CODE), None);
        report_worker_outcome(
            SessionOutcome::Died("session child killed by signal 9".to_owned()),
            None,
        );
    }
    #[cfg(not(unix))]
    {
        report_worker_outcome(
            SessionOutcome::Failed(
                Some("127.0.0.1:12345".parse().unwrap()),
                io::Error::new(io::ErrorKind::BrokenPipe, "connection closed"),
            ),
            None,
        );
        report_worker_outcome(
            SessionOutcome::Died("simulated handler crash".to_owned()),
            None,
        );
    }
}

/// The classification the parent's whole view of a session rests on: a clean
/// exit is success, any other status is the child having already said why, and
/// a fatal signal is a crash the parent must name itself.
///
/// upstream: `socket.c:688` reaps with a NULL status pointer, so it draws no
/// distinction at all; oc reports session outcomes and therefore must.
#[cfg(unix)]
#[test]
fn a_child_end_is_classified_by_how_the_process_ended() {
    use platform::session_fork::ChildEnd;

    assert!(matches!(
        SessionOutcome::from_child_end(ChildEnd::Exited(0)),
        SessionOutcome::Ok
    ));
    assert!(matches!(
        SessionOutcome::from_child_end(ChildEnd::Exited(SOCKET_IO_EXIT_CODE)),
        SessionOutcome::EndedWithStatus(status) if status == SOCKET_IO_EXIT_CODE
    ));
    assert!(matches!(
        SessionOutcome::from_child_end(ChildEnd::Signalled(libc::SIGKILL)),
        SessionOutcome::Died(_)
    ));
}

/// A forked TCP session whose client closes before sending a request line
/// ends with the status upstream's child passes to `_exit()`: 255, from
/// `start_daemon()` returning -1 (clientserver.c:229-233, :1633-1634;
/// socket.c:771-774). The client half-closes before the session starts, so
/// the daemon's greeting still has a reader and its next read is EOF.
#[cfg(unix)]
#[test]
fn a_forked_session_ended_before_its_request_line_exits_255() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let addr = listener.local_addr().expect("local addr");
    let client = TcpStream::connect(addr).expect("connect");
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("half-close the client");
    let (server, peer) = listener.accept().expect("accept");
    let context = ConnectionContext::new(
        Arc::new(Vec::new()),
        Arc::new(Motd::default()),
        None,
        Arc::from(""),
        None,
        false,
        ProxyProtocolPolicy::Disabled,
        None,
        None,
    );

    let status = serve_forked_session(&context, DaemonStream::plain(server), peer, peer);

    assert_eq!(status, 255);
    assert!(matches!(
        SessionOutcome::from_child_end(platform::session_fork::ChildEnd::Exited(status)),
        SessionOutcome::EndedWithStatus(255)
    ));
    drop(client);
}

/// A forked TCP session that refuses its client before any transfer ends with
/// the status upstream's child passes to `_exit()` (socket.c:771-774): 255
/// where `start_daemon()` returns -1 after its `@ERROR` line
/// (clientserver.c:236-267, :1638-1641, :1655-1666), and `RERR_STREAMIO` (12)
/// where the client closes inside the `#early_input=` payload
/// (clientserver.c:1643, io.c:305-309). The client sends its bytes and
/// half-closes before the session starts, so nothing waits on timing.
#[cfg(unix)]
#[test]
fn a_forked_session_that_refuses_its_client_exits_like_upstream() {
    use std::io::Write as _;

    const GREETING: &str = "@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\n";
    let cells: [(String, i32); 7] = [
        ("hello\n".to_owned(), 255),
        ("@RSYNCD: 32.0\n".to_owned(), 255),
        (format!("{GREETING}#foo\n"), 255),
        (format!("{GREETING}nosuch\n"), 255),
        (format!("{GREETING}@RSYNCD: EXIT\n"), 255),
        (format!("{GREETING}#early_input=0\n"), 255),
        (format!("{GREETING}#early_input=10\nabc"), 12),
    ];
    for (input, expected) in cells {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(input.as_bytes())
            .expect("send client bytes");
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("half-close the client");
        let (server, peer) = listener.accept().expect("accept");
        let context = ConnectionContext::new(
            Arc::new(Vec::new()),
            Arc::new(Motd::default()),
            None,
            Arc::from(""),
            None,
            false,
            ProxyProtocolPolicy::Disabled,
            None,
            None,
        );

        let status = serve_forked_session(&context, DaemonStream::plain(server), peer, peer);

        assert_eq!(status, expected, "client sent {input:?}");
        assert!(
            matches!(
                SessionOutcome::from_child_end(platform::session_fork::ChildEnd::Exited(status)),
                SessionOutcome::EndedWithStatus(code) if code == expected
            ),
            "client sent {input:?}"
        );
        drop(client);
    }
}

/// A session whose daemon has an unresolvable `daemon gid` or `daemon uid`
/// closes before the greeting: the client receives nothing, the requested
/// module is never looked at, the child exits 255 and the daemon log holds
/// only the refusal line - no `connect from` line.
///
/// upstream: clientserver.c:1593-1619 `start_daemon()` logs `Invalid daemon
/// gid: %s` / `Invalid daemon uid: %s` (FLOG) and returns -1 before the
/// `connect from` line and `exchange_protocols()`; socket.c:771-774 passes
/// the -1 to `_exit()`.
#[cfg(unix)]
#[test]
fn a_forked_session_refuses_an_unresolvable_daemon_id_before_the_greeting() {
    use std::io::{Read as _, Write as _};

    let cells = [
        (
            UnresolvedId::Gid("oc_no_such_group_zz".to_owned()),
            "Invalid daemon gid: oc_no_such_group_zz",
        ),
        (
            UnresolvedId::Uid("oc_no_such_user_zz".to_owned()),
            "Invalid daemon uid: oc_no_such_user_zz",
        ),
    ];
    for (unresolved, expected) in cells {
        let log_dir = tempfile::tempdir().expect("log dir");
        let log_path = log_dir.path().join("daemon.log");
        let log_sink = open_daemon_log_sink(&log_path, Brand::Oc).expect("open log");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");
        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .write_all(b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\nnopath\n")
            .expect("send client bytes");
        client
            .shutdown(std::net::Shutdown::Write)
            .expect("half-close the client");
        let (server, peer) = listener.accept().expect("accept");
        let module = ModuleRuntime::new(
            ModuleDefinition {
                name: "nopath".to_owned(),
                ..Default::default()
            },
            None,
        );
        let context = ConnectionContext::new(
            Arc::new(vec![module]),
            Arc::new(Motd::default()),
            Some(log_sink),
            Arc::from(""),
            None,
            false,
            ProxyProtocolPolicy::Disabled,
            None,
            Some(unresolved),
        );

        let status = serve_forked_session(&context, DaemonStream::plain(server), peer, peer);
        drop(context);

        let mut received = Vec::new();
        let _ = client.read_to_end(&mut received);
        assert!(
            received.is_empty(),
            "{expected}: the client must get no greeting, got {:?}",
            String::from_utf8_lossy(&received)
        );
        assert_eq!(status, 255, "{expected}");
        let log = std::fs::read_to_string(&log_path).expect("read daemon log");
        let lines: Vec<&str> = log.lines().map(log_body).collect();
        assert_eq!(lines, [expected], "daemon log:\n{log}");
    }
}

/// A forked TCP session that refuses the requested module ends with the status
/// upstream's child passes to `_exit()`: `rsync_module()` returns -1 after its
/// `@ERROR` line (clientserver.c:921 for a module without a path), which
/// `start_daemon()` returns and socket.c:771-774 exits with.
#[cfg(unix)]
#[test]
fn a_forked_session_that_refuses_a_module_exits_255() {
    use std::io::Write as _;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let addr = listener.local_addr().expect("local addr");
    let mut client = TcpStream::connect(addr).expect("connect");
    client
        .write_all(b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\nnopath\n")
        .expect("send client bytes");
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("half-close the client");
    let (server, peer) = listener.accept().expect("accept");
    let module = ModuleRuntime::new(
        ModuleDefinition {
            name: "nopath".to_owned(),
            ..Default::default()
        },
        None,
    );
    let context = ConnectionContext::new(
        Arc::new(vec![module]),
        Arc::new(Motd::default()),
        None,
        Arc::from(""),
        None,
        false,
        ProxyProtocolPolicy::Disabled,
        None,
        None,
    );

    let status = serve_forked_session(&context, DaemonStream::plain(server), peer, peer);

    assert_eq!(status, 255);
    let mut reply = String::new();
    std::io::Read::read_to_string(&mut client, &mut reply).expect("read the daemon's reply");
    assert!(reply.ends_with("@ERROR: no path setting.\n"), "{reply:?}");
}

/// Builds a worker for a session that has ALREADY ENDED, and does not return
/// until that is true.
///
/// The proof matters more than the fixture. On Unix a session is a forked
/// child, so "ended" has to mean *reapable*: a single-shot reap assertion is
/// only meaningful if `try_reap` is guaranteed to collect this child on its
/// first call.
///
/// An inherited pipe closed at `_exit` looks like that guarantee and is not.
/// The kernel closes the child's descriptors before it makes the child
/// reapable, so EOF can arrive inside a window where `try_reap` still
/// correctly reports the session as running - measured at 15% of runs on a
/// loaded 4-core host. `await_child_end` waits for the state the reap
/// actually consumes, and `WNOWAIT` leaves the status for it to collect.
#[cfg(unix)]
fn ended_session_worker(counter: &ConnectionCounter, exit_code: i32) -> SessionWorker {
    // Acquired before the fork, exactly as production does: the guard is
    // parent-owned, and the child's inherited copy dies unrun with `_exit`.
    let slot = counter.acquire();
    let worker = match platform::session_fork::fork_session().expect("fork failed") {
        platform::session_fork::ForkSide::Child => platform::session_fork::exit_child(exit_code),
        platform::session_fork::ForkSide::Parent { child_pid } => SessionWorker {
            backing: SessionBacking { child_pid },
            _slot: slot,
        },
    };
    platform::session_fork::await_child_end(worker.backing.child_pid)
        .expect("await the child becoming reapable");
    worker
}

/// Non-Unix counterpart: a thread that has finished. Same contract - the
/// session is over by the time this returns.
#[cfg(not(unix))]
fn ended_session_worker(counter: &ConnectionCounter, exit_code: i32) -> SessionWorker {
    let slot = counter.acquire();
    let handle = thread::spawn(move || -> WorkerResult {
        if exit_code == 0 {
            Ok(())
        } else {
            Err((
                Some("127.0.0.1:12345".parse().unwrap()),
                io::Error::new(io::ErrorKind::BrokenPipe, "session failure"),
            ))
        }
    });
    while !handle.is_finished() {
        thread::yield_now();
    }
    SessionWorker {
        backing: SessionBacking::Thread(Some(handle)),
        _slot: slot,
    }
}

/// Reaps until the worklist empties, failing rather than hanging if it never
/// does.
///
/// A reap that never collects an ended session would otherwise stall the suite
/// instead of reporting - a mutation that hangs is not a lethal mutation.
fn reap_until_empty(workers: &mut Vec<SessionWorker>) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !workers.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "an ended session was never reaped"
        );
        reap_finished_workers(workers, None);
        thread::yield_now();
    }
}

/// The classification this fix rests on: a worker carries the outcome of one
/// session, so no error it can hold is fatal to the listener. Reaping a
/// worklist of session failures must drain it and hand nothing back the accept
/// loop could act on.
///
/// upstream: socket.c:688 `waitpid(-1, NULL, WNOHANG)` - the parent reaps the
/// per-connection child with a NULL status pointer and never inspects the
/// session's outcome at all.
#[test]
fn reap_finished_workers_drains_session_failures_without_a_fatal_channel() {
    let counter = ConnectionCounter::new();
    let mut workers: Vec<SessionWorker> = Vec::new();
    // Four distinct failure statuses. `reap_finished_workers` returns `()`, so
    // the type system already forbids a fatal channel; what this pins is that
    // none of them stops the drain.
    for exit_code in [1, SOCKET_IO_EXIT_CODE, 23, 30] {
        workers.push(ended_session_worker(&counter, exit_code));
    }

    reap_until_empty(&mut workers);

    assert!(
        workers.is_empty(),
        "every finished worker must be reaped regardless of how its session ended"
    );
    assert_eq!(
        counter.active(),
        0,
        "draining the worklist must release every slot it held"
    );
}

/// A finished worker keeps its `max connections` slot until the accept loop
/// reaps it, and the reap is what releases it.
///
/// Both halves matter. The slot guard is parent-owned so that a forked child
/// cannot carry the only copy away with it (see `SessionWorker`); the price is
/// that a session ending mid-`poll` no longer frees its slot at that moment.
/// Nothing else releases it, which is why `handle_accepted_connection` reaps
/// immediately before consulting the cap rather than relying on the reap at
/// the top of the iteration.
#[test]
fn a_finished_worker_holds_its_slot_until_reaped() {
    let counter = ConnectionCounter::new();
    // `ended_session_worker` does not return until the session is really over,
    // so this assertion is about a FINISHED worker, not a racing one.
    let mut workers = vec![ended_session_worker(&counter, 0)];
    assert_eq!(
        counter.active(),
        1,
        "the session ended, but its slot belongs to the parent until the reap",
    );
    reap_until_empty(&mut workers);
    assert_eq!(
        counter.active(),
        0,
        "reaping a finished worker must release the slot it was holding",
    );
}

/// `serve_session` wraps the handler in `catch_unwind` so a faulting
/// connection cannot tear the process down. On Unix that process is the forked
/// child, elsewhere it is the worker thread - either way the panic must be
/// described rather than propagated.
#[test]
fn catch_unwind_isolates_panic_and_returns_ok() {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        panic!("connection handler for test panicked");
    }));
    let payload = result.expect_err("the closure panics, so this must be Err");
    let description = describe_panic_payload(payload);
    assert!(
        description.contains("connection handler for test panicked"),
        "panic message should be preserved: {description}"
    );
}

#[test]
fn log_progress_summary_without_log_sink() {
    log_progress_summary(None, 3, 10, SystemTime::now());
}

#[test]
fn log_progress_summary_zero_active() {
    log_progress_summary(None, 0, 0, SystemTime::now());
}

#[test]
fn log_progress_summary_with_uptime() {
    let past = SystemTime::now() - Duration::from_secs(90);
    log_progress_summary(None, 2, 5, past);
}

#[test]
fn graceful_exit_flag_stops_accept_loop_independently() {
    let flags = SignalFlags {
        reload_config: Arc::new(AtomicBool::new(false)),
        shutdown: Arc::new(AtomicBool::new(false)),
        graceful_exit: Arc::new(AtomicBool::new(true)),
        progress_dump: Arc::new(AtomicBool::new(false)),
    };
    assert!(
        flags.graceful_exit.load(Ordering::Relaxed),
        "graceful_exit should be set"
    );
    assert!(
        !flags.shutdown.load(Ordering::Relaxed),
        "shutdown must remain unset when only graceful_exit is triggered"
    );
}

#[test]
fn progress_dump_flag_is_consumed() {
    let flags = SignalFlags {
        reload_config: Arc::new(AtomicBool::new(false)),
        shutdown: Arc::new(AtomicBool::new(false)),
        graceful_exit: Arc::new(AtomicBool::new(false)),
        progress_dump: Arc::new(AtomicBool::new(true)),
    };
    let was_set = flags.progress_dump.swap(false, Ordering::Relaxed);
    assert!(was_set, "progress_dump should have been set");
    assert!(
        !flags.progress_dump.load(Ordering::Relaxed),
        "progress_dump must be cleared after swap"
    );
}

#[test]
fn reload_config_with_no_config_path_is_noop() {
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut motd: Arc<Motd> = Arc::new(Motd::default());
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        None,
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );

    assert!(modules.is_empty());
    assert_eq!(*motd, Motd::default());
}

#[test]
fn reload_config_with_missing_file_keeps_old_config() {
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let old_module = ModuleRuntime::new(
        ModuleDefinition {
            name: "old".to_owned(),
            path: PathBuf::from("/old"),
            ..Default::default()
        },
        None,
    );
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(vec![old_module]);
    let mut old_motd = Motd::default();
    old_motd.set_file(Some(PathBuf::from("/old/motd")));
    let mut motd = Arc::new(old_motd.clone());
    let notifier = systemd::ServiceNotifier::new();

    let missing = PathBuf::from("/nonexistent/rsyncd.conf");
    reload_daemon_config(
        Some(&missing),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );

    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].definition.name, "old");
    assert_eq!(*motd, old_motd);
}

#[cfg(unix)]
#[test]
fn reload_config_replaces_modules_and_motd() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let conf_path = dir.path().join("rsyncd.conf");
    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "motd file = {}", dir.path().join("motd.txt").display()).unwrap();
        writeln!(f, "[alpha]").unwrap();
        writeln!(f, "path = /alpha").unwrap();
    }

    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut old_motd = Motd::default();
    old_motd.set_file(Some(PathBuf::from("/old/motd")));
    old_motd.append_line("from the command line");
    let mut motd = Arc::new(old_motd);
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );

    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].definition.name, "alpha");
    assert_eq!(modules[0].definition.path, PathBuf::from("/alpha"));
    // The config names the file; the line of the command line stays.
    let mut expected = Motd::default();
    expected.set_file(Some(dir.path().join("motd.txt")));
    expected.append_line("from the command line");
    assert_eq!(*motd, expected);
}

#[cfg(unix)]
#[test]
fn reload_config_keeps_the_global_limiter_for_modules_without_a_lock_file() {
    use std::io::Write;

    // A reload must not lift `max connections`: a reloaded module without its
    // own `lock file` shares the daemon-wide limiter, exactly as at startup.
    let dir = tempfile::tempdir().unwrap();
    let conf_path = dir.path().join("rsyncd.conf");
    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[limited]").unwrap();
        writeln!(f, "path = /limited").unwrap();
        writeln!(f, "max connections = 1").unwrap();
    }

    let global = Arc::new(ConnectionLimiter::open(dir.path().join("rsyncd.lock")));
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut motd: Arc<Motd> = Arc::new(Motd::default());
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        Some(&conf_path),
        &[],
        Some(&global),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );

    assert_eq!(modules.len(), 1);
    let limiter = modules[0]
        .connection_limiter
        .as_ref()
        .expect("a reloaded module keeps the global limiter");
    assert!(Arc::ptr_eq(limiter, &global));
}

#[cfg(unix)]
#[test]
fn reload_config_existing_connections_keep_old_config() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let conf_path = dir.path().join("rsyncd.conf");
    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[original]").unwrap();
        writeln!(f, "path = /original").unwrap();
    }

    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut motd: Arc<Motd> = Arc::new(Motd::default());
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].definition.name, "original");

    let old_modules = Arc::clone(&modules);

    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[updated]").unwrap();
        writeln!(f, "path = /updated").unwrap();
    }
    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );

    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].definition.name, "updated");

    assert_eq!(old_modules.len(), 1);
    assert_eq!(old_modules[0].definition.name, "original");
}

#[cfg(unix)]
#[test]
fn reload_config_with_invalid_syntax_keeps_old_config() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let conf_path = dir.path().join("rsyncd.conf");

    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[valid]").unwrap();
        writeln!(f, "path = /valid").unwrap();
    }

    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut motd: Arc<Motd> = Arc::new(Motd::default());
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].definition.name, "valid");

    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[broken").unwrap();
    }

    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Auto,
    );

    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0].definition.name, "valid");
}

#[cfg(unix)]
#[test]
fn reload_config_sighup_flag_triggers_reload() {
    let flags = SignalFlags {
        reload_config: Arc::new(AtomicBool::new(false)),
        shutdown: Arc::new(AtomicBool::new(false)),
        graceful_exit: Arc::new(AtomicBool::new(false)),
        progress_dump: Arc::new(AtomicBool::new(false)),
    };

    flags.reload_config.store(true, Ordering::Relaxed);

    assert!(flags.reload_config.swap(false, Ordering::Relaxed));
    assert!(!flags.reload_config.swap(false, Ordering::Relaxed));
}

/// upstream: clientserver.c:1626 - `start_daemon()` unconditionally enables
/// SO_KEEPALIVE on the freshly accepted client socket, independent of any
/// `socket options` config. This matters because idle daemon connections that
/// traverse NAT or stateful firewalls are silently dropped without keepalive
/// probes, so the option must be set even when the operator configured no
/// `socket options` at all. Accept a real loopback connection (the same path
/// the accept engines feed) and assert keepalive is on with an empty option
/// set - proving the enablement is unconditional and not a side effect of
/// parsing a `SO_KEEPALIVE` directive.
/// The daemon's socket options follow upstream's set_socket_options(): exact
/// option names, `IP_TOS` is not one of them, a value that an option cannot
/// take is reported, and nothing is fatal - the valid option still reaches the
/// socket.
///
/// upstream: rsync 3.5.3 socket.c set_socket_options() - the
/// `socket_options[]` table and its `strcmp()` lookup.
#[cfg(unix)]
#[test]
fn daemon_socket_options_follow_upstream_names_and_warnings() {
    let log_dir = tempfile::tempdir().expect("log dir");
    let log_path = log_dir.path().join("daemon.log");
    let log_sink: Option<SharedLogSink> =
        Some(open_daemon_log_sink(&log_path, Brand::Oc).expect("open log"));
    let socket =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).expect("socket");

    apply_daemon_socket_options(
        &socket,
        "tcp_nodelay IP_TOS=16,IPTOS_LOWDELAY=5\tSO_KEEPALIVE=yes SO_SNDBUF=65536",
        log_sink.as_ref(),
    );

    assert!(socket.send_buffer_size().expect("query send buffer") >= 65536);
    drop(log_sink);
    let contents = std::fs::read_to_string(&log_path).expect("read log");
    for expected in [
        "Unknown socket option tcp_nodelay",
        "Unknown socket option IP_TOS",
        "Socket option IPTOS_LOWDELAY does not take a value",
        "Invalid integer value for socket option SO_KEEPALIVE",
    ] {
        assert!(
            contents.contains(expected),
            "missing {expected:?} in: {contents}"
        );
    }
}
#[test]
fn enable_accepted_stream_keepalive_is_unconditional() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let _client = TcpStream::connect(addr).expect("connect");
    let (accepted, _peer) = listener.accept().expect("accept");

    let sock = socket2::SockRef::from(&accepted);
    assert!(
        !sock.keepalive().expect("query keepalive"),
        "a freshly accepted socket must start without keepalive so the test \
         proves the helper is what enables it",
    );

    enable_accepted_stream_keepalive(&accepted, None);

    assert!(
        socket2::SockRef::from(&accepted)
            .keepalive()
            .expect("query keepalive"),
        "SO_KEEPALIVE must be enabled unconditionally on the accepted socket",
    );
}

/// Builds an [`AcceptLoopState`] suitable for unit tests that exercise
/// admission control without spinning up a full daemon.
///
/// All borrowed fields point into long-lived storage owned by the caller,
/// so the test must keep `signal_flags`, `config_path`, `limiter`, `log`
/// and `notifier` alive for the duration of the borrow.
fn test_accept_loop_state<'a>(
    signal_flags: &'a SignalFlags,
    config_path: Option<&'a Path>,
    limiter: Option<&'a Arc<ConnectionLimiter>>,
    log_sink: Option<&'a SharedLogSink>,
    notifier: &'a systemd::ServiceNotifier,
    counter: ConnectionCounter,
    max_connections: Option<usize>,
) -> AcceptLoopState<'a> {
    AcceptLoopState {
        #[cfg(windows)]
        session_spawn: None,
        signal_flags,
        workers: Vec::new(),
        served: 0,
        active_connections: 0,
        connection_counter: counter,
        start_time: SystemTime::now(),
        max_sessions: None,
        max_connections,
        config_path,
        log_file_format: None,
        zero_copy_policy: fast_io::ZeroCopyPolicy::Auto,
        dparams: &[],
        connection_limiter: limiter,
        modules: Arc::new(Vec::new()),
        motd: Arc::new(Motd::default()),
        log_sink,
        notifier,
        bandwidth_limit: None,
        reverse_lookup: false,
        proxy_policy: ProxyProtocolPolicy::Disabled,
        daemon_timeout: None,
        unresolved_daemon_id: None,
        // No accept engine here, so no listeners to shed - matching the
        // production state before `build_accept_engine` hands them over.
        #[cfg(unix)]
        listener_fds: Vec::new(),
    }
}

/// Reads the first line emitted by the daemon refusal.
///
/// `@ERROR:` lines are newline-terminated, so we read until `\n` and trim
/// the terminator before comparison.
fn read_error_line(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let mut buf = Vec::with_capacity(96);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).expect("read refusal payload");
        if n == 0 {
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
    }
    String::from_utf8(buf).expect("UTF-8 refusal payload")
}

fn no_op_signal_flags() -> SignalFlags {
    SignalFlags {
        reload_config: Arc::new(AtomicBool::new(false)),
        shutdown: Arc::new(AtomicBool::new(false)),
        graceful_exit: Arc::new(AtomicBool::new(false)),
        progress_dump: Arc::new(AtomicBool::new(false)),
    }
}

#[test]
fn refuse_if_at_capacity_admits_when_no_cap_configured() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let client_handle = thread::spawn(move || TcpStream::connect(local).expect("connect"));
    let (server_stream, peer) = listener.accept().expect("accept");
    let _client = client_handle.join().expect("client connect");
    let mut server_stream = DaemonStream::plain(server_stream);

    let flags = no_op_signal_flags();
    let config_path: Option<PathBuf> = None;
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let log_sink: Option<SharedLogSink> = None;
    let notifier = systemd::ServiceNotifier::new();
    let counter = ConnectionCounter::new();
    // Acquire two guards; with no cap configured the helper still admits.
    let _g1 = counter.acquire();
    let _g2 = counter.acquire();
    let state = test_accept_loop_state(
        &flags,
        config_path.as_deref(),
        limiter.as_ref(),
        log_sink.as_ref(),
        &notifier,
        counter,
        None,
    );

    assert!(!refuse_if_at_capacity(&mut server_stream, peer, &state));
}

#[test]
fn accept_loop_refuses_when_at_capacity() {
    // Simulate max_connections = 2. Two guards are already held by
    // existing workers, so a third connection must be refused with the
    // upstream-compatible `@ERROR: max connections (2) reached -- try
    // again later` line, after which the accept loop is expected to
    // keep running.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let client_handle =
        thread::spawn(move || TcpStream::connect(local).expect("connect third client"));
    let (server_stream, peer) = listener.accept().expect("accept third client");
    let mut client_stream = client_handle.join().expect("client connect");
    let mut server_stream = DaemonStream::plain(server_stream);

    let flags = no_op_signal_flags();
    let config_path: Option<PathBuf> = None;
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let log_sink: Option<SharedLogSink> = None;
    let notifier = systemd::ServiceNotifier::new();
    let counter = ConnectionCounter::new();
    // Two active workers already hold guards.
    let _g1 = counter.acquire();
    let _g2 = counter.acquire();
    assert_eq!(counter.active(), 2);

    let state = test_accept_loop_state(
        &flags,
        config_path.as_deref(),
        limiter.as_ref(),
        log_sink.as_ref(),
        &notifier,
        counter.clone(),
        Some(2),
    );

    assert!(refuse_if_at_capacity(&mut server_stream, peer, &state));

    // The client must observe the exact upstream wording before EOF.
    let line = read_error_line(&mut client_stream);
    assert_eq!(
        line, "@ERROR: max connections (2) reached -- try again later",
        "refusal payload must mirror upstream clientserver.c:793"
    );

    // The accept loop is expected to keep running: dropping the server
    // stream is what closes the refused socket, and the counter is
    // untouched (no guard acquired for the refused peer).
    drop(server_stream);
    assert_eq!(counter.active(), 2);
}

#[test]
fn refuse_if_at_capacity_emits_structured_warning() {
    // Operators need a stable, structured warning line whenever the
    // global `--max-connections` cap rejects a connection; assert that
    // `refuse_if_at_capacity` writes a single record with the
    // `which=global`, `peer=`, `cap=` and `current=` fields named.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let client_handle =
        thread::spawn(move || TcpStream::connect(local).expect("connect refused client"));
    let (server_stream, peer) = listener.accept().expect("accept refused client");
    let _client = client_handle.join().expect("client connect");
    let mut server_stream = DaemonStream::plain(server_stream);

    let log_dir = tempfile::tempdir().expect("log dir");
    let log_path = log_dir.path().join("daemon.log");
    let log_sink: Option<SharedLogSink> =
        Some(open_daemon_log_sink(&log_path, Brand::Oc).expect("open log"));

    let flags = no_op_signal_flags();
    let config_path: Option<PathBuf> = None;
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let notifier = systemd::ServiceNotifier::new();
    let counter = ConnectionCounter::new();
    let _g1 = counter.acquire();
    let _g2 = counter.acquire();
    assert_eq!(counter.active(), 2);

    let state = test_accept_loop_state(
        &flags,
        config_path.as_deref(),
        limiter.as_ref(),
        log_sink.as_ref(),
        &notifier,
        counter,
        Some(2),
    );

    assert!(refuse_if_at_capacity(&mut server_stream, peer, &state));
    drop(server_stream);

    // Drop the sink so the underlying file is flushed before we read it.
    drop(log_sink);

    let contents = std::fs::read_to_string(&log_path).expect("read log");
    assert!(
        log_body(&contents).starts_with("oc-rsync warning:"),
        "expected warning level, got: {contents}"
    );
    assert!(
        contents.contains("max-connections cap reached"),
        "missing structured prefix: {contents}"
    );
    assert!(
        contents.contains("which=global"),
        "missing which=global field: {contents}"
    );
    assert!(
        contents.contains(&format!("peer={peer}")),
        "missing peer= field: {contents}"
    );
    assert!(contents.contains("cap=2"), "missing cap= field: {contents}");
    assert!(
        contents.contains("current=2"),
        "missing current= field: {contents}"
    );
}

#[test]
fn accept_loop_recovers_after_disconnect() {
    // Same setup as `accept_loop_refuses_when_at_capacity`, but after
    // releasing one of the two active guards a new connection must be
    // admitted instead of refused.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let client_handle =
        thread::spawn(move || TcpStream::connect(local).expect("connect after drain"));
    let (server_stream, peer) = listener.accept().expect("accept after drain");
    let _client = client_handle.join().expect("client connect");
    let mut server_stream = DaemonStream::plain(server_stream);

    let flags = no_op_signal_flags();
    let config_path: Option<PathBuf> = None;
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let log_sink: Option<SharedLogSink> = None;
    let notifier = systemd::ServiceNotifier::new();
    let counter = ConnectionCounter::new();
    let g1 = counter.acquire();
    let _g2 = counter.acquire();
    assert_eq!(counter.active(), 2);

    let state = test_accept_loop_state(
        &flags,
        config_path.as_deref(),
        limiter.as_ref(),
        log_sink.as_ref(),
        &notifier,
        counter.clone(),
        Some(2),
    );

    // Drop one worker's guard - simulating a finished session.
    drop(g1);
    assert_eq!(counter.active(), 1);

    // Admission must now proceed (return value `false`) and the helper
    // must not write a refusal line to the socket.
    assert!(!refuse_if_at_capacity(&mut server_stream, peer, &state));
}

/// Admission reaps first, so a session that ended while the loop was blocked
/// in `poll` does not hold its `max connections` slot against the next client.
///
/// The slot guard is parent-owned (see `SessionWorker`), which means a
/// finished worker keeps its slot until some reap runs. The reap at the top of
/// the accept iteration happens BEFORE the blocking poll, so without the reap
/// inside `handle_accepted_connection` the cap would be read against a slot
/// whose session has already ended.
///
/// `state.served` is what discriminates: the refusal arm returns before
/// incrementing it, and both arms return `false`.
///
/// Admission forks a real session, so the body runs in a forked server: the
/// fork then comes from a single-threaded process, as the daemon's does, and
/// the client connects without a thread because the listen backlog completes
/// the handshake before `accept`.
#[test]
fn admission_reaps_before_consulting_the_connection_cap() {
    use test_support::forked_server::ForkedServer;

    let server = ForkedServer::spawn(admit_with_an_ended_session_holding_the_cap);
    assert!(matches!(server.join(), Ok(Ok(()))));
}

fn admit_with_an_ended_session_holding_the_cap() -> test_support::forked_server::RunResult {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let client = TcpStream::connect(listener.local_addr().expect("local addr")).expect("connect");
    let (server_stream, peer) = listener.accept().expect("accept");

    let flags = no_op_signal_flags();
    let config_path: Option<PathBuf> = None;
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let log_sink: Option<SharedLogSink> = None;
    let notifier = systemd::ServiceNotifier::new();
    let counter = ConnectionCounter::new();
    let mut state = test_accept_loop_state(
        &flags,
        config_path.as_deref(),
        limiter.as_ref(),
        log_sink.as_ref(),
        &notifier,
        counter.clone(),
        Some(1),
    );

    // One worker whose session has already ended, still holding the only slot.
    state.workers.push(ended_session_worker(&counter, 0));
    assert_eq!(
        counter.active(),
        1,
        "fixture must start at the cap, or the admission below proves nothing",
    );

    handle_accepted_connection(server_stream, peer, &mut state);

    assert_eq!(
        state.served, 1,
        "the finished worker's slot must be reaped before the cap is read, so \
         this connection is admitted rather than refused",
    );

    // The admitted session runs in a child forked from this server, so
    // it holds a duplicate of `client`; closing ours would not reach it.
    // shutdown(2) acts on the socket itself, so the session reads EOF and
    // ends, and reaping it keeps it from outliving the test.
    client
        .shutdown(std::net::Shutdown::Both)
        .expect("end the admitted session");
    drain_workers(&mut state.workers, None);
    Ok(())
}

#[test]
fn default_listen_backlog_matches_upstream() {
    // upstream: daemon-parm.txt:12 declares `INTEGER listen_backlog 5` and
    // socket.c:717 passes `lp_listen_backlog()` to listen(2). The absent-
    // directive default must match upstream's 5 so a drop-in daemon presents
    // the same accept-queue depth; operators raise it via `listen backlog`.
    assert_eq!(DEFAULT_LISTEN_BACKLOG, 5);
}

#[test]
fn warn_per_family_bind_failure_labels_ipv6() {
    // The dual-stack startup must surface per-family failure with the
    // correct address-family label so operators investigating partial
    // listener reachability can identify which family degraded. This
    // mirrors upstream socket.c:626-628's `(address-family %d)` diagnostic.
    let addr: SocketAddr = "[::]:8873".parse().unwrap();
    let error = io::Error::new(io::ErrorKind::AddrNotAvailable, "test failure");

    // Helper takes no log sink so it emits via eprintln! - this exercises
    // the formatting path without requiring a SharedLogSink fixture.
    warn_per_family_bind_failure(None, addr, &error);
}

#[test]
fn warn_per_family_bind_failure_labels_ipv4() {
    // IPv4 counterpart of the IPv6 label test. Both arms of the dual-stack
    // loop must produce identifiable diagnostics when their bind fails so
    // dual-stack startup with a degraded family is auditable.
    let addr: SocketAddr = "0.0.0.0:8873".parse().unwrap();
    let error = io::Error::new(io::ErrorKind::AddrInUse, "test failure");

    warn_per_family_bind_failure(None, addr, &error);
}

#[test]
fn bind_listeners_per_family_falls_back_when_first_family_unreachable() {
    // Regression for UTS-DD-daemon-exit10: GitHub Actions Linux runners have
    // IPv6 disabled or unroutable on loopback. The daemon's dual-stack
    // default used to bind only `[::]:port` and silently swallowed the
    // per-family failure, producing an opaque exit 10 when an IPv4-only
    // client connected. This test simulates that environment by listing an
    // unreachable address first (TEST-NET-1 192.0.2.1 - RFC 5737 reserves
    // 192.0.2.0/24 for documentation and routers drop it, so `bind(2)`
    // returns `EADDRNOTAVAIL`) and a loopback address second. The helper
    // must produce a working listener on the loopback family rather than
    // failing the whole startup.
    //
    // upstream: socket.c:561-659 open_socket_in() iterates
    // every getaddrinfo result and only fails when zero sockets bound.
    let unreachable = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    let reachable = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let bind_addresses = vec![unreachable, reachable];

    let (listeners, bound_addresses) = bind_listeners_per_family(
        &bind_addresses,
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    )
    .expect("at least one family must bind");

    assert_eq!(listeners.len(), 1, "only the reachable family should bind");
    assert_eq!(bound_addresses.len(), 1);
    assert!(
        bound_addresses[0].ip() == reachable,
        "fallback listener must be on the reachable address, got {}",
        bound_addresses[0]
    );
    assert!(
        bound_addresses[0].port() != 0,
        "kernel must assign an ephemeral port for the bound listener"
    );
}

#[test]
fn bind_listeners_per_family_applies_socket_options_before_listen() {
    // upstream: socket.c:608-611 - set_socket_options(s, sockopts) runs before
    // bind(2)/listen(2), so options that shape the SYN-ACK (e.g.
    // SO_SNDBUF/SO_RCVBUF window scaling) take effect from the very first
    // connection. Prior to this fix the daemon applied `socket options =` /
    // `--sockopts` only after the listener was already bound and listening
    // (a caller-side post-bind pass), which is a no-op for the handshake.
    // This proves the option reaches the listener through
    // `bind_listeners_per_family` itself, exercising the pre-bind apply path.
    let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let socket_options = "SO_SNDBUF=131072";

    let (listeners, _bound_addresses) = bind_listeners_per_family(
        &[loopback],
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        socket_options,
        None,
    )
    .expect("loopback bind must succeed");

    assert_eq!(listeners.len(), 1);
    let reported = socket2::SockRef::from(&listeners[0])
        .send_buffer_size()
        .expect("query send buffer size");
    assert!(
        reported >= 131_072,
        "SO_SNDBUF=131072 must be applied to the listener before it starts \
         serving, got {reported}"
    );
}

// Runs on every platform: Windows refuses the second bind only because the
// listener does not set SO_REUSEADDR there (bind_with_backlog).
#[test]
fn default_single_listener_refuses_a_second_bind_on_the_same_port() {
    // upstream: socket.c:606-607 - open_socket_in() sets SO_REUSEADDR only, never
    // SO_REUSEPORT, so a second bind on the same in-use port is refused with
    // EADDRINUSE rather than co-binding. This is what makes concurrent daemon
    // tests safe from cross-connection load-balancing.
    let reachable = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

    // Bind the first default listener on an ephemeral port and learn it; the
    // listener holds the port so there is no reserve/rebind window.
    let (first, first_addrs) = bind_listeners_per_family(
        &[reachable],
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    )
    .expect("first default bind must succeed");
    assert_eq!(first.len(), 1);
    let port = first_addrs[0].port();
    assert!(port != 0);

    // A second bind on that same, in-use port must be refused - no
    // SO_REUSEPORT co-bind.
    let second = bind_listeners_per_family(
        &[reachable],
        port,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    );
    assert!(
        second.is_err(),
        "a second default-daemon bind on an in-use port must fail (SO_REUSEADDR only), got Ok"
    );
}

#[test]
fn bind_listeners_per_family_fails_only_when_all_families_unreachable() {
    // Companion to the fallback test: confirm the helper surfaces an error
    // when no family in the input list can bind. Both addresses here are
    // TEST-NET-1 documentation prefixes (RFC 5737) which the kernel cannot
    // assign to a local socket, so every bind attempt returns
    // `EADDRNOTAVAIL`. Matches upstream socket.c:651-657 which returns NULL
    // ("unable to bind any inbound sockets") only when the per-family loop
    // produced zero usable sockets.
    let bind_addresses = vec![
        IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)),
        IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2)),
    ];

    let err = bind_listeners_per_family(
        &bind_addresses,
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    )
    .expect_err("no family should bind");

    // The error returned must be the underlying bind failure (typically
    // AddrNotAvailable). Callers map this to a DaemonError via bind_error()
    // with exit code 10 (socket I/O), matching upstream's exit semantics.
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::AddrNotAvailable | io::ErrorKind::PermissionDenied
        ),
        "expected AddrNotAvailable or PermissionDenied, got {:?}: {err}",
        err.kind()
    );
}

#[test]
fn bind_listeners_per_family_falls_back_from_ipv6_to_ipv4() {
    // The default dual-stack listener attempts IPv6 first then IPv4. On
    // GitHub Actions Linux runners the IPv6 stack is partially configured
    // so `bind(2)` to a non-link-local IPv6 address returns
    // `EADDRNOTAVAIL`. This test simulates that environment with a
    // synthetic getaddrinfo-style result list: an unreachable IPv6
    // documentation address (RFC 3849 2001:db8::/32, which the kernel
    // cannot bind to a local socket) is followed by IPv4 loopback. The
    // helper must surface the IPv6 failure as a warning, continue to
    // IPv4, and produce a working IPv4 listener instead of failing the
    // whole daemon startup.
    //
    // upstream: socket.c:561-659 open_socket_in() iterates
    // every getaddrinfo result, accumulates per-family errors via
    // `errmsgs[ecnt++]`, and only fails when zero sockets bound.
    let unreachable_v6 = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1));
    let reachable_v4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let bind_addresses = vec![unreachable_v6, reachable_v4];

    let (listeners, bound_addresses) = bind_listeners_per_family(
        &bind_addresses,
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    )
    .expect("IPv4 fallback must bind when IPv6 is unreachable");

    assert_eq!(
        listeners.len(),
        1,
        "only the reachable IPv4 family should bind"
    );
    assert_eq!(bound_addresses.len(), 1);
    assert!(
        bound_addresses[0].is_ipv4(),
        "fallback listener must be on IPv4, got {}",
        bound_addresses[0]
    );
    assert!(
        bound_addresses[0].ip() == reachable_v4,
        "fallback listener must be on IPv4 loopback, got {}",
        bound_addresses[0]
    );
    assert!(
        bound_addresses[0].port() != 0,
        "kernel must assign an ephemeral port for the bound listener"
    );
}

/// Binds the listeners a daemon started with `args` would bind, in process.
///
/// Runs the daemon's own path - `RuntimeOptions` parsing, then
/// `resolve_bind_addresses`, then `bind_listeners_per_family` - at port 0, so
/// each family binds a port the kernel chooses and no daemon or readiness wait
/// is involved. `env` stands in for `OC_RSYNC_DAEMON_ADDRESS_FAMILY`.
///
/// upstream: socket.c:561-659 `open_socket_in()` binds every getaddrinfo
/// result for the requested family hint and fails only when none bound.
fn listeners_for(
    args: &[&str],
    env: Option<AddressFamilyOverride>,
) -> Vec<(std::net::TcpListener, SocketAddr)> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let options = RuntimeOptions::parse(&args).expect("daemon arguments parse");
    let bind_addresses = resolve_bind_addresses(
        options.bind_address,
        options.bind_address_overridden,
        options.address_family,
        options.dual_stack,
        env,
    );
    let (listeners, bound) = bind_listeners_per_family(
        &bind_addresses,
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    )
    .expect("at least one family binds");
    listeners.into_iter().zip(bound).collect()
}

/// Whether an IPv4 loopback client reaches one of `listeners`.
fn serves_ipv4_client(listeners: &[(std::net::TcpListener, SocketAddr)]) -> bool {
    listeners.iter().any(|(_, addr)| {
        std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, addr.port())).is_ok()
    })
}

fn ipv6_loopback_available() -> bool {
    std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).is_ok()
}

#[test]
fn default_daemon_listener_serves_an_ipv4_client() {
    // No family flag and no override: both families are attempted, IPv6
    // first, and whichever binds, an IPv4 client is served.
    let listeners = listeners_for(&[], None);
    assert!(
        serves_ipv4_client(&listeners),
        "no listener serves IPv4: {listeners:?}"
    );
}

#[test]
fn ipv4_override_binds_only_ipv4() {
    let listeners = listeners_for(&[], Some(AddressFamilyOverride::Ipv4));
    assert!(
        listeners.iter().all(|(_, addr)| addr.is_ipv4()),
        "the IPv4 override must bind IPv4 only: {listeners:?}"
    );
    assert!(serves_ipv4_client(&listeners), "{listeners:?}");
}

#[test]
fn both_override_binds_both_families() {
    if !ipv6_loopback_available() {
        eprintln!("skipping: no IPv6 loopback, so only one family can bind");
        return;
    }
    let listeners = listeners_for(&[], Some(AddressFamilyOverride::Both));
    assert!(
        listeners.iter().any(|(_, addr)| addr.is_ipv6()),
        "{listeners:?}"
    );
    assert!(
        listeners.iter().any(|(_, addr)| addr.is_ipv4()),
        "{listeners:?}"
    );
    assert!(serves_ipv4_client(&listeners), "{listeners:?}");
}

#[test]
fn both_family_flags_bind_both_families() {
    if !ipv6_loopback_available() {
        eprintln!("skipping: no IPv6 loopback, so only one family can bind");
        return;
    }
    let listeners = listeners_for(&["--ipv4", "--ipv6"], None);
    assert!(
        listeners.iter().any(|(_, addr)| addr.is_ipv6()),
        "{listeners:?}"
    );
    assert!(
        listeners.iter().any(|(_, addr)| addr.is_ipv4()),
        "{listeners:?}"
    );
    assert!(serves_ipv4_client(&listeners), "{listeners:?}");
}

#[test]
fn ipv6_flag_binds_only_ipv6() {
    if !ipv6_loopback_available() {
        eprintln!("skipping: no IPv6 loopback");
        return;
    }
    let listeners = listeners_for(&["--ipv6"], None);
    assert!(
        listeners.iter().all(|(_, addr)| addr.is_ipv6()),
        "--ipv6 must bind IPv6 only: {listeners:?}"
    );
    let (_, addr) = &listeners[0];
    std::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, addr.port()))
        .expect("an IPv6 client reaches the --ipv6 listener");
}

#[test]
fn bind_listeners_per_family_single_family_propagates_error() {
    // When only one address is provided (no dual-stack), the helper must
    // propagate the bind failure immediately - there is no other family to
    // fall back to. This matches the non-dual-stack branch in the loop and
    // ensures explicit `--address` configurations still surface the bind
    // failure verbatim to the operator.
    let bind_addresses = vec![IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1))];

    let err = bind_listeners_per_family(
        &bind_addresses,
        0,
        DEFAULT_LISTEN_BACKLOG,
        TcpFastOpenMode::Off,
        "",
        None,
    )
    .expect_err("the single configured address must fail to bind");

    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::AddrNotAvailable | io::ErrorKind::PermissionDenied
        ),
        "expected AddrNotAvailable or PermissionDenied, got {:?}: {err}",
        err.kind()
    );
}

#[test]
fn parse_address_family_env_accepts_ipv4_variants() {
    // The runtime override accepts a few common spellings so operators
    // do not have to memorise the exact token. Case is normalised before
    // matching.
    for value in ["ipv4", "IPv4", "v4", "4", "INET", " ipv4 "] {
        assert_eq!(
            parse_address_family_env(value),
            Some(AddressFamilyOverride::Ipv4),
            "value {value:?} must map to Ipv4"
        );
    }
}

#[test]
fn parse_address_family_env_accepts_ipv6_variants() {
    for value in ["ipv6", "IPv6", "v6", "6", "INET6"] {
        assert_eq!(
            parse_address_family_env(value),
            Some(AddressFamilyOverride::Ipv6),
            "value {value:?} must map to Ipv6"
        );
    }
}

#[test]
fn parse_address_family_env_accepts_both_variants() {
    for value in ["both", "BOTH", "dual", "dualstack", "dual-stack"] {
        assert_eq!(
            parse_address_family_env(value),
            Some(AddressFamilyOverride::Both),
            "value {value:?} must map to Both"
        );
    }
}

#[test]
fn parse_address_family_env_rejects_unknown() {
    // Unknown values must fall through to `None` so the daemon falls
    // back to the compile-time default instead of refusing to start on
    // an operator typo.
    for value in ["", " ", "ipv7", "any", "auto", "1"] {
        assert_eq!(
            parse_address_family_env(value),
            None,
            "value {value:?} must not map to a family"
        );
    }
}

// Shorthands for the wildcard addresses `resolve_bind_addresses` returns.
const V4_ANY: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
const V6_ANY: IpAddr = IpAddr::V6(Ipv6Addr::UNSPECIFIED);

#[test]
fn resolve_bind_addresses_honours_explicit_override() {
    // An explicit `address =` / `--address` binds exactly that one address,
    // regardless of family flags, dual-stack, or the env override.
    let ipv4: IpAddr = "192.0.2.7".parse().unwrap();
    assert_eq!(
        resolve_bind_addresses(ipv4, true, None, false, None),
        vec![ipv4],
        "explicit IPv4 override must bind that single address"
    );
    let ipv6: IpAddr = "2001:db8::1".parse().unwrap();
    assert_eq!(
        resolve_bind_addresses(ipv6, true, None, false, None),
        vec![ipv6],
        "explicit IPv6 override must bind that single address"
    );
}

#[test]
fn resolve_bind_addresses_maps_env_override() {
    // The `OC_RSYNC_DAEMON_ADDRESS_FAMILY` override selects the family list;
    // `Both` yields IPv6 first, then IPv4.
    assert_eq!(
        resolve_bind_addresses(
            V4_ANY,
            false,
            None,
            false,
            Some(AddressFamilyOverride::Ipv4)
        ),
        vec![V4_ANY],
        "env Ipv4 must bind a single IPv4 wildcard"
    );
    assert_eq!(
        resolve_bind_addresses(
            V4_ANY,
            false,
            None,
            false,
            Some(AddressFamilyOverride::Ipv6)
        ),
        vec![V6_ANY],
        "env Ipv6 must bind a single IPv6 wildcard"
    );
    assert_eq!(
        resolve_bind_addresses(
            V4_ANY,
            false,
            None,
            false,
            Some(AddressFamilyOverride::Both)
        ),
        vec![V6_ANY, V4_ANY],
        "env Both must bind IPv6 first, then IPv4"
    );
}

#[test]
fn resolve_bind_addresses_dual_stack_binds_both_ipv6_first() {
    assert_eq!(
        resolve_bind_addresses(V4_ANY, false, None, true, None),
        vec![V6_ANY, V4_ANY],
        "dual-stack must bind IPv6 first, then IPv4"
    );
}

#[test]
fn resolve_bind_addresses_selects_family_flag() {
    assert_eq!(
        resolve_bind_addresses(V4_ANY, false, Some(AddressFamily::Ipv4), false, None),
        vec![V4_ANY],
        "--ipv4 must bind a single IPv4 wildcard"
    );
    assert_eq!(
        resolve_bind_addresses(V4_ANY, false, Some(AddressFamily::Ipv6), false, None),
        vec![V6_ANY],
        "--ipv6 must bind a single IPv6 wildcard"
    );
    assert_eq!(
        resolve_bind_addresses(V4_ANY, false, None, false, None),
        vec![V6_ANY, V4_ANY],
        "default (no flag) must bind dual-stack, IPv6 first"
    );
}

#[test]
fn resolve_bind_addresses_precedence() {
    // Override wins over env, dual_stack, and family flag.
    let explicit: IpAddr = "198.51.100.9".parse().unwrap();
    assert_eq!(
        resolve_bind_addresses(
            explicit,
            true,
            Some(AddressFamily::Ipv6),
            true,
            Some(AddressFamilyOverride::Both)
        ),
        vec![explicit],
        "explicit override must win over env, dual_stack, and family"
    );
    // Env wins over dual_stack and family flag.
    assert_eq!(
        resolve_bind_addresses(
            V4_ANY,
            false,
            Some(AddressFamily::Ipv6),
            true,
            Some(AddressFamilyOverride::Ipv4)
        ),
        vec![V4_ANY],
        "env override must win over dual_stack and family flag"
    );
    // Dual-stack wins over the family flag.
    assert_eq!(
        resolve_bind_addresses(V4_ANY, false, Some(AddressFamily::Ipv4), true, None),
        vec![V6_ANY, V4_ANY],
        "dual_stack must win over the family flag"
    );
}

#[test]
fn poll_accept_engine_poll_idle_when_no_connection() {
    // A quiet daemon must yield control rather than error: the bounded
    // readiness wait times out, which the engine maps to AcceptOutcome::Idle
    // so the accept loop can re-check signal flags.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine = PollAcceptEngine::new(vec![listener], &[local], None).expect("engine");

    assert!(
        matches!(engine.poll().expect("poll"), AcceptOutcome::Idle),
        "poll with no pending connection must yield Idle"
    );
}

#[test]
#[cfg(unix)]
fn poll_ready_times_out_on_idle_listener() {
    // With no pending connection the readiness wait must report an empty
    // ready set after its bounded timeout - the signal-check path.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut ready = vec![0];
    poll_ready(
        &[(listener, local)],
        None,
        Some(Duration::from_millis(10)),
        &mut ready,
    )
    .expect("poll(2)");
    assert!(
        ready.is_empty(),
        "an idle listener must time out with no listener reported ready"
    );
}

#[test]
#[cfg(unix)]
fn poll_ready_wakes_on_connection_while_parked() {
    // The park must wake on real readiness: with no timeout at all, only the
    // client's connection can end the wait. A sleep-then-probe implementation
    // (the pre-fix busy-poll shape, or the non-unix stub) never returns.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");

    let client = thread::spawn(move || TcpStream::connect(local).expect("connect"));
    let mut ready = Vec::new();
    poll_ready(&[(listener, local)], None, None, &mut ready).expect("poll(2)");

    assert_eq!(
        ready,
        vec![0],
        "a pending connection must report its listener ready"
    );
    let _ = client.join();
}

#[test]
fn poll_accept_engine_accepts_queued_connection_on_first_poll() {
    // Promptness contract, count-based: with a connection already queued on
    // the listen backlog, the very FIRST poll() must return Connection - no
    // Idle iterations, no polling-interval delay before the accept happens.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");

    let _client = TcpStream::connect(local).expect("connect");
    // Let the kernel finish the loopback handshake and queue the connection.
    thread::sleep(Duration::from_millis(20));

    let mut engine = PollAcceptEngine::new(vec![listener], &[local], None).expect("engine");
    assert!(
        matches!(
            engine.poll().expect("poll"),
            AcceptOutcome::Connection(_, _)
        ),
        "a queued connection must be delivered on the first poll"
    );
}

#[test]
fn accept_loop_stops_after_shutdown_signal_while_parked() {
    // A shutdown flag raised while the engine is parked in its readiness wait
    // must still stop the accept loop: the park is bounded by the signal-check
    // interval, after which check_signals_and_maintain observes the flag and
    // breaks. Event-based: the scoped join only completes if the loop exits
    // (a wedged loop hangs the test until the harness timeout kills it).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");

    let flags = no_op_signal_flags();
    let shutdown = Arc::clone(&flags.shutdown);
    let config_path: Option<PathBuf> = None;
    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let log_sink: Option<SharedLogSink> = None;
    let notifier = systemd::ServiceNotifier::new();

    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let mut engine = PollAcceptEngine::new(vec![listener], &[local], None).expect("engine");
            let mut state = test_accept_loop_state(
                &flags,
                config_path.as_deref(),
                limiter.as_ref(),
                log_sink.as_ref(),
                &notifier,
                ConnectionCounter::new(),
                None,
            );
            run_accept_loop(&mut engine, &mut state)
        });

        // Give the loop time to enter the parked readiness wait, then raise
        // the flag. The sleep only steers WHICH code path is parked when the
        // flag lands; the assertion does not depend on it.
        thread::sleep(Duration::from_millis(20));
        shutdown.store(true, Ordering::Relaxed);

        let result = handle.join().expect("accept loop thread");
        assert!(
            result.is_ok(),
            "shutdown while parked must stop the loop cleanly"
        );
    });
}

#[test]
fn poll_accept_engine_serves_every_listener_without_spawning_a_thread() {
    // The fork prerequisite, asserted directly. `platform::session_fork` states
    // that callers must fork from a single-threaded accept path: fork(2)
    // duplicates only the calling thread, so a child of a multithreaded parent
    // can inherit an allocator lock held by a thread that does not exist in the
    // child and deadlock on its first allocation. A dual-stack daemon is the
    // shape that previously spawned one acceptor thread per listener, so it is
    // the shape that must stay single-threaded.
    //
    // Two loopback listeners stand in for the dual-stack pair; the engine is
    // family-agnostic and some CI sandboxes lack IPv6. Serving a connection
    // from EACH is what makes the thread count meaningful - a count taken over
    // an engine that never accepted anything would pass vacuously.
    let first = TcpListener::bind("127.0.0.1:0").expect("bind first");
    let second = TcpListener::bind("127.0.0.1:0").expect("bind second");
    let addrs = [
        first.local_addr().expect("first addr"),
        second.local_addr().expect("second addr"),
    ];

    let before = live_thread_count();
    let mut engine = PollAcceptEngine::new(vec![first, second], &addrs, None).expect("engine");

    for addr in addrs {
        let _client = TcpStream::connect(addr).expect("connect");
        let accepted = poll_until_connection(&mut engine);
        assert_eq!(
            accepted, addr,
            "the connection must be accepted on the listener it was made to"
        );
    }

    assert_eq!(
        live_thread_count(),
        before,
        "the accept path must not spawn a thread: session_fork requires a \
         single-threaded parent"
    );

    engine.shutdown();
}

/// Polls until the engine yields a connection, returning the local address of
/// the listener it arrived on. Idle polls are expected - the kernel may not
/// have completed the loopback handshake when the first poll runs.
fn poll_until_connection(engine: &mut PollAcceptEngine) -> SocketAddr {
    for _ in 0..100 {
        match engine.poll().expect("poll") {
            AcceptOutcome::Connection(stream, _) => {
                return stream.local_addr().expect("accepted local addr");
            }
            AcceptOutcome::Idle => continue,
            #[cfg(all(unix, feature = "quic"))]
            AcceptOutcome::Relayed(..) => unreachable!("no QUIC front was configured"),
        }
    }
    panic!("engine never delivered the pending connection");
}

/// Number of threads alive in this process, or `None` where the platform
/// offers no cheap answer.
///
/// Linux exposes it as the entry count of `/proc/self/task`. Elsewhere the
/// count is reported as zero on both sides of the comparison, which keeps the
/// assertion above compiling and honest: it pins nothing rather than pretending
/// to pin something.
fn live_thread_count() -> usize {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc/self/task").map_or(0, std::iter::Iterator::count)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

#[test]
fn poll_accept_engine_poll_returns_connection_with_blocking_reset() {
    // poll() must return Connection for an accepted client, and the accepted
    // socket must be reset to BLOCKING mode. On BSD-derived kernels (macOS) the
    // accepted socket inherits the listener's O_NONBLOCK; without the engine's
    // set_nonblocking(false) reset, the blocking read below would fail with
    // WouldBlock instead of waiting for the delayed client bytes. The 100ms
    // write delay guarantees the data is not yet available when read_exact is
    // called, so this discriminates blocking vs non-blocking on that host.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine = PollAcceptEngine::new(vec![listener], &[local], None).expect("engine");

    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect(local).expect("connect");
        thread::sleep(Duration::from_millis(100));
        stream.write_all(b"hi").expect("client write");
        // Hold the connection open until the server has read the bytes.
        thread::sleep(Duration::from_millis(50));
    });

    let mut accepted = None;
    for _ in 0..40 {
        match engine.poll().expect("poll") {
            AcceptOutcome::Connection(stream, peer) => {
                accepted = Some((stream, peer));
                break;
            }
            AcceptOutcome::Idle => continue,
            #[cfg(all(unix, feature = "quic"))]
            AcceptOutcome::Relayed(..) => unreachable!("no QUIC front was configured"),
        }
    }

    let (mut stream, peer) = accepted.expect("a client connection was accepted");
    assert!(peer.ip().is_loopback(), "peer must be loopback, got {peer}");

    // Blocking read of the delayed client bytes: succeeds only if the accepted
    // socket is in blocking mode. No read timeout is set, since that would mask
    // the very non-blocking-vs-blocking distinction under test.
    let mut buf = [0u8; 2];
    stream
        .read_exact(&mut buf)
        .expect("blocking read of client bytes (accepted socket must be blocking)");
    assert_eq!(&buf, b"hi");

    let _ = client.join();
}

#[test]
#[cfg(unix)]
fn poll_accept_engine_poll_survives_transient_accept_error() {
    // Regression: a transient per-connection accept(2) failure (EMFILE under a
    // descriptor shortage, or ECONNABORTED when a client resets during the
    // accept window) must NOT tear the daemon down. Upstream socket.c:757
    // `if (fd < 0) continue;` ignores every accept failure and keeps serving.
    // Before the fix, SingleListenerEngine::poll escalated such errors to a
    // fatal DaemonError, so one aborted connection under a burst killed the
    // whole daemon - the concurrency soak bench saw mass connection-refused
    // pulls and a peak RSS of 0 (the daemon had already exited).
    //
    // Force a real EMFILE: queue a pending connection, exhaust the process
    // descriptor table so accept(2) cannot allocate a socket, then poll once.
    // The fixed engine maps the error to a non-fatal Ok; the pre-fix engine
    // returned Err and the accept loop exited.
    use std::fs::File;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine = PollAcceptEngine::new(vec![listener], &[local], None).expect("engine");

    // Queue a connection so the next accept(2) has work to extract.
    let _client = TcpStream::connect(local).expect("connect");
    // Let the kernel finish the loopback handshake and queue the connection.
    thread::sleep(Duration::from_millis(20));

    // Exhaust the descriptor table so accept(2) fails with EMFILE. The first
    // File::open error is the exhaustion signal (EMFILE/ENFILE); the bound is
    // a runaway guard only.
    let mut hogs: Vec<File> = Vec::new();
    while hogs.len() < 200_000 {
        match File::open("/dev/null") {
            Ok(file) => hogs.push(file),
            Err(_) => break,
        }
    }
    assert!(
        !hogs.is_empty(),
        "test precondition: at least one descriptor opened before exhaustion"
    );

    // accept(2) now fails with EMFILE because a connection is pending but no
    // descriptor can be allocated. The fix returns Ok (non-fatal); a fatal
    // Err here would mean the daemon exits on a transient accept error.
    let outcome = engine.poll();

    // Release the descriptors before asserting so failure reporting has fds.
    drop(hogs);

    assert!(
        outcome.is_ok(),
        "a transient accept(2) error (EMFILE) must be non-fatal - the daemon \
         must keep serving instead of exiting"
    );
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_poll_idle_when_no_connection() {
    // A quiet daemon must yield Idle (not error, not busy-spin): the kevent
    // wait returns empty after its bounded timeout so the accept loop can
    // re-check signal flags. Also exercises the real kqueue registration path.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine = KqueueAcceptEngine::new(
        vec![listener],
        &[local],
        None,
        Some(KqueueAcceptEngine::WAIT_TIMEOUT),
    )
    .expect("kqueue engine");

    let start = std::time::Instant::now();
    assert!(
        matches!(engine.poll().expect("poll"), AcceptOutcome::Idle),
        "poll with no pending connection must yield Idle"
    );
    // The wait must actually block for roughly the signal-check interval rather
    // than spin: this is the anti-busy-wait guarantee.
    assert!(
        start.elapsed() >= Duration::from_millis(80),
        "kevent wait must park for ~100ms, not busy-spin"
    );
    engine.shutdown();
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_poll_returns_connection_with_blocking_reset() {
    // The kqueue engine must accept a real client via EVFILT_READ readiness and
    // return it as a BLOCKING stream. On macOS the accepted socket inherits the
    // listener's O_NONBLOCK; without the engine's set_nonblocking(false) reset,
    // the delayed blocking read below would fail with WouldBlock. The 100ms
    // write delay guarantees the data is not yet available at read_exact time,
    // so this discriminates blocking vs non-blocking.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine = KqueueAcceptEngine::new(
        vec![listener],
        &[local],
        None,
        Some(KqueueAcceptEngine::WAIT_TIMEOUT),
    )
    .expect("kqueue engine");

    let client = thread::spawn(move || {
        let mut stream = TcpStream::connect(local).expect("connect");
        thread::sleep(Duration::from_millis(100));
        stream.write_all(b"hi").expect("client write");
        thread::sleep(Duration::from_millis(50));
    });

    let mut accepted = None;
    for _ in 0..40 {
        match engine.poll().expect("poll") {
            AcceptOutcome::Connection(stream, peer) => {
                accepted = Some((stream, peer));
                break;
            }
            AcceptOutcome::Idle => continue,
            #[cfg(all(unix, feature = "quic"))]
            AcceptOutcome::Relayed(..) => unreachable!("no QUIC front was configured"),
        }
    }

    let (mut stream, peer) = accepted.expect("a client connection was accepted via kqueue");
    assert!(peer.ip().is_loopback(), "peer must be loopback, got {peer}");

    // Blocking read of the delayed client bytes: succeeds only if the accepted
    // socket is in blocking mode. No read timeout is set so a non-blocking
    // socket would surface as an error here.
    let mut buf = [0u8; 2];
    stream
        .read_exact(&mut buf)
        .expect("blocking read of client bytes (accepted socket must be blocking)");
    assert_eq!(&buf, b"hi");

    engine.shutdown();
    let _ = client.join();
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_level_triggered_backlog_is_not_stranded() {
    // Level-triggered readiness must re-surface a queued backlog on successive
    // polls even though the engine takes only ONE connection per poll. Connect
    // three clients up front, then verify the engine hands back all three
    // distinct connections across successive polls (none stranded behind a
    // consumed edge - the failure mode an EV_CLEAR registration would cause).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");

    let mut clients = Vec::new();
    for _ in 0..3 {
        clients.push(TcpStream::connect(local).expect("connect"));
    }
    // Give the kernel a moment to enqueue all three on the listen backlog.
    thread::sleep(Duration::from_millis(50));

    let mut engine = KqueueAcceptEngine::new(
        vec![listener],
        &[local],
        None,
        Some(KqueueAcceptEngine::WAIT_TIMEOUT),
    )
    .expect("kqueue engine");

    let mut accepted = 0;
    for _ in 0..40 {
        match engine.poll().expect("poll") {
            AcceptOutcome::Connection(_, peer) => {
                assert!(peer.ip().is_loopback());
                accepted += 1;
                if accepted == 3 {
                    break;
                }
            }
            AcceptOutcome::Idle => continue,
            #[cfg(all(unix, feature = "quic"))]
            AcceptOutcome::Relayed(..) => unreachable!("no QUIC front was configured"),
        }
    }
    assert_eq!(
        accepted, 3,
        "all queued connections must be delivered, not stranded"
    );

    engine.shutdown();
    drop(clients);
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_needs_one_poll_per_queued_connection() {
    // Admission-lockstep invariant: the engine must NOT drain and buffer a
    // ready backlog inside a single poll. The shared accept loop reaps finished
    // worker threads (dropping their connection guards) once per iteration,
    // immediately before it polls; if one poll returned several connections
    // their admissions would run back-to-back with no intervening reap. Yielding
    // one connection per poll keeps the `max connections` accounting in lockstep
    // with the loop's reap cadence, matching the single-listener engine.
    //
    // This is observable: with three clients queued up front, delivering all
    // three requires (at least) three separate `poll()` calls that each return a
    // `Connection`. A drain-and-buffer engine would satisfy the 2nd and 3rd from
    // an internal queue without a fresh readiness wait; this test asserts the
    // externally-visible contract that each connection costs its own poll.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");

    let mut clients = Vec::new();
    for _ in 0..3 {
        clients.push(TcpStream::connect(local).expect("connect"));
    }
    thread::sleep(Duration::from_millis(50));

    let mut engine = KqueueAcceptEngine::new(
        vec![listener],
        &[local],
        None,
        Some(KqueueAcceptEngine::WAIT_TIMEOUT),
    )
    .expect("kqueue engine");

    // Count how many polls returned a Connection. Each poll returns at most one
    // (the engine returns on the first successful accept), so three queued
    // clients require three connection-returning polls.
    let mut connection_polls = 0;
    for _ in 0..40 {
        match engine.poll().expect("poll") {
            AcceptOutcome::Connection(_, peer) => {
                assert!(peer.ip().is_loopback());
                connection_polls += 1;
                if connection_polls == 3 {
                    break;
                }
            }
            AcceptOutcome::Idle => continue,
            #[cfg(all(unix, feature = "quic"))]
            AcceptOutcome::Relayed(..) => unreachable!("no QUIC front was configured"),
        }
    }

    assert_eq!(
        connection_polls, 3,
        "each queued connection must be delivered by its own poll so admission \
         stays in lockstep with per-iteration worker reaping"
    );

    engine.shutdown();
    drop(clients);
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_shutdown_is_idempotent() {
    // shutdown() must be safe to call more than once (the accept loop calls it
    // on exit, and error paths may call it too). A second call finds the
    // listeners already cleared and must not panic.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine = KqueueAcceptEngine::new(
        vec![listener],
        &[local],
        None,
        Some(KqueueAcceptEngine::WAIT_TIMEOUT),
    )
    .expect("kqueue engine");

    engine.shutdown();
    engine.shutdown();
    // Polling after shutdown has no listeners; wait over an empty kqueue simply
    // times out to Idle without error.
    assert!(matches!(engine.poll().expect("poll"), AcceptOutcome::Idle));
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_delivers_queued_connection_on_readiness() {
    // The whole point of the readiness engine: a connection already queued on
    // the listen backlog is delivered by an `EVFILT_READ` wake on the very
    // first poll, never reported as `Idle`.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");

    let client = TcpStream::connect(local).expect("connect");

    // No wait bound: only `EVFILT_READ` readiness can end the first poll, so
    // it must deliver the connection rather than report `Idle`.
    let mut engine =
        KqueueAcceptEngine::new(vec![listener], &[local], None, None).expect("kqueue engine");
    let outcome = engine.poll().expect("poll");

    assert!(
        matches!(outcome, AcceptOutcome::Connection(_, _)),
        "an already-queued connection must be delivered on the first poll"
    );

    engine.shutdown();
    drop(client);
}

#[cfg(all(target_os = "macos", feature = "macos-kqueue"))]
#[test]
fn kqueue_engine_keeps_serving_after_a_failed_accept_or_wait() {
    // upstream: socket.c:747-758 `start_accept_loop()` continues past both a
    // failed poll(2) and a failed accept(2). Before the fix the kqueue engine
    // returned either failure as a fatal DaemonError, so a client that reset
    // before accept took it (ECONNABORTED) ended the daemon and every queued
    // client was reset or refused. The failures are injected through the
    // engine's own classification seams; the follow-up poll proves the
    // listener still serves.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let local = listener.local_addr().expect("local addr");
    let mut engine =
        KqueueAcceptEngine::new(vec![listener], &[local], None, None).expect("kqueue engine");

    let aborted = io::Error::from(io::ErrorKind::ConnectionAborted);
    assert!(
        engine.accepted(local, Err(aborted)).is_none(),
        "ECONNABORTED drops that one connection and nothing else"
    );
    let failed_wait = io::Error::from(io::ErrorKind::OutOfMemory);
    assert!(
        matches!(engine.serve_events(Err(failed_wait)), AcceptOutcome::Idle),
        "a failed kevent(2) wait is transient, like upstream's failed poll(2)"
    );

    let client = TcpStream::connect(local).expect("connect");
    // No wait bound: only readiness can end this poll.
    assert!(
        matches!(
            engine.poll().expect("poll"),
            AcceptOutcome::Connection(_, _)
        ),
        "the listener must keep serving after both failures"
    );

    engine.shutdown();
    drop(client);
}

// QUIC/UDP listener binding (QUIC-6c). The datagram sibling of the TCP
// `bind_listeners_per_family` pipeline: it reuses `resolve_bind_addresses` and
// mirrors the per-family tolerance. These tests pin dual-stack binding, the
// IPv6->IPv4 fallback, single-family error propagation, the effective-port
// wiring, and the identity mapping. Unix-only, feature-gated - the module they
// exercise only compiles under `cfg(all(unix, feature = "quic"))`.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn quic_server_identity_maps_operator_cert_to_pem_files() {
    // The daemon presents only the operator-configured cert/key pair; there is
    // no ephemeral variant to map (that fallback was dropped 2026-09-18).
    let cert = std::path::PathBuf::from("/etc/oc-rsync/quic/server.pem");
    let key = std::path::PathBuf::from("/etc/oc-rsync/quic/server.key");
    assert_eq!(
        quic_server_identity(&QuicIdentity {
            cert: cert.clone(),
            key: key.clone(),
            client_ca: None,
        }),
        rsync_io::quic::QuicServerIdentity::PemFiles { cert, key },
    );
}

#[cfg(all(unix, feature = "quic"))]
#[test]
fn bind_quic_listeners_binds_dual_stack_loopback() {
    // The same resolved dual-stack list TCP uses (IPv6 first, IPv4 second)
    // yields one QUIC socket per family. Loopback addresses on port 0
    // keep the test hermetic - no privileged port, no shared-port race.
    let bind_addresses = vec![
        IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    ];

    let sockets =
        bind_quic_sockets_per_family(&resolve_quic_bind_addresses(None, &bind_addresses), 0, None)
            .expect("dual-stack QUIC bind");

    assert_eq!(sockets.len(), 2, "both families must bind a QUIC socket");
    let bound: Vec<SocketAddr> = sockets
        .iter()
        .map(|s| s.local_addr().expect("local addr"))
        .collect();
    assert!(bound[0].is_ipv6(), "first socket must be IPv6");
    assert!(bound[1].is_ipv4(), "second socket must be IPv4");
    assert!(
        bound.iter().all(|a| a.port() != 0),
        "the kernel must assign an ephemeral UDP port to each socket"
    );
}

#[cfg(all(unix, feature = "quic"))]
#[test]
fn bind_quic_listeners_falls_back_from_ipv6_to_ipv4() {
    // Mirror the TCP per-family tolerance: an unreachable IPv6 documentation
    // address (RFC 3849 2001:db8::/32) fails to bind, the helper warns and
    // continues, and the reachable IPv4 loopback still produces a working
    // acceptor instead of failing the whole daemon.
    let unreachable_v6 = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1));
    let reachable_v4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    let bind_addresses = vec![unreachable_v6, reachable_v4];

    let sockets =
        bind_quic_sockets_per_family(&resolve_quic_bind_addresses(None, &bind_addresses), 0, None)
            .expect("IPv4 fallback must bind when IPv6 is unreachable");

    assert_eq!(sockets.len(), 1, "only the reachable IPv4 family binds");
    let bound = sockets[0].local_addr().expect("local addr");
    assert!(bound.is_ipv4(), "fallback socket must be IPv4, got {bound}");
}

#[cfg(all(unix, feature = "quic"))]
#[test]
fn bind_quic_listeners_single_family_propagates_error() {
    // With only one configured address there is no family to fall back to, so a
    // bind failure propagates verbatim - matching the TCP path and the
    // non-dual-stack branch of the loop.
    let bind_addresses = vec![IpAddr::V6(std::net::Ipv6Addr::new(
        0x2001, 0x0db8, 0, 0, 0, 0, 0, 1,
    ))];

    bind_quic_sockets_per_family(&resolve_quic_bind_addresses(None, &bind_addresses), 0, None)
        .expect_err("the single unreachable address must fail the QUIC bind");
}

/// The default dual-stack wildcard the TCP listener resolves when nothing
/// overrides it.
#[cfg(all(unix, feature = "quic"))]
fn default_dual_stack() -> Vec<IpAddr> {
    resolve_bind_addresses(DEFAULT_BIND_ADDRESS, false, None, false, None)
}

#[cfg(all(unix, feature = "quic"))]
#[test]
fn quic_bind_addresses_unset_follow_the_dual_stack_tcp_set() {
    // Without `quic address` the QUIC listener stays dual-stack like TCP and
    // keeps the per-family fallback.
    let tcp = default_dual_stack();
    assert_eq!(
        tcp,
        vec![
            IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        ]
    );
    assert_eq!(
        resolve_quic_bind_addresses(None, &tcp),
        QuicBindPlan {
            addresses: tcp.clone(),
            tolerate_family_failure: true,
        }
    );
}

#[cfg(all(unix, feature = "quic"))]
#[test]
fn quic_bind_addresses_set_replace_the_tcp_set_exactly() {
    // `quic address` wins over the TCP addresses, keeps its own order, and
    // every entry must bind, even a dual-stack pair.
    let loopback = [
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
    ];
    assert_eq!(
        resolve_quic_bind_addresses(Some(&loopback), &default_dual_stack()),
        QuicBindPlan {
            addresses: loopback.to_vec(),
            tolerate_family_failure: false,
        }
    );
}

#[cfg(all(unix, feature = "quic"))]
#[test]
fn quic_bind_explicit_address_that_fails_is_fatal_and_named() {
    // An operator-named address that cannot bind stops the daemon instead of
    // being skipped, and the error names that address. The same pair without
    // `quic address` would fall back (see the test above).
    let unreachable_v6 = IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1));
    let explicit = [IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), unreachable_v6];
    let plan = resolve_quic_bind_addresses(Some(&explicit), &default_dual_stack());
    let (failed, _error) = bind_quic_sockets_per_family(&plan, 0, None)
        .expect_err("an explicit address that cannot bind must be fatal");
    assert_eq!(failed.ip(), unreachable_v6);
}

/// The shared, transport-agnostic per-connection context used by the parity
/// test below. An empty module table is sufficient: the `@RSYNCD:` greeting is
/// emitted before any module is selected, and using the SAME context on both
/// transports makes any greeting difference attributable to the transport
/// wiring rather than to configuration.
#[cfg(all(unix, feature = "quic"))]
fn quic_parity_context() -> ConnectionContext {
    ConnectionContext::new(
        Arc::new(Vec::new()),
        Arc::new(Motd::default()),
        None,
        Arc::from(""),
        None,
        false,
        ProxyProtocolPolicy::Disabled,
        None,
        None,
    )
}

/// Wraps DER bytes in a base64 PEM block (the workspace builds `rcgen` without
/// its `pem` feature, so the fixture encodes the block itself).
#[cfg(all(unix, feature = "quic"))]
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

/// Generates a self-signed cert/key pair and writes it as operator PEM files
/// under `dir`, returning the two paths. The test plays the operator's role:
/// the daemon presents an operator-configured identity, never a generated one.
#[cfg(all(unix, feature = "quic"))]
fn write_operator_quic_cert(dir: &std::path::Path) -> (PathBuf, PathBuf) {
    let issued =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).expect("generate cert");
    let cert_path = dir.join("quic-cert.pem");
    let key_path = dir.join("quic-key.pem");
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
    (cert_path, key_path)
}

/// Reads one newline-terminated line (the `@RSYNCD:` greeting) from `reader`.
#[cfg(all(unix, feature = "quic"))]
fn read_first_line(mut reader: impl std::io::Read) -> Vec<u8> {
    let mut line = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    line
}

/// A relayed QUIC session reaches the `@RSYNCD:` greeting byte-for-byte
/// identically to the TCP session, proving the QUIC front's relay hands the
/// session core a plain byte stream it serves exactly like TCP.
///
/// Both arms drive the private `serve_session` core over the SAME
/// [`ConnectionContext`]; the QUIC arm goes through the production hand-off -
/// `hand_off_quic_stream` sends the relay socket over an fd channel and the
/// daemon side decodes the record and serves the received socket. The fork of
/// the front process itself is left out so the test stays in one process.
/// Non-vacuity: the TCP arm asserts the bytes
/// are the real `@RSYNCD:` banner (a broken wiring yields EOF, an empty line, so
/// the parity `assert_eq!` alone could pass vacuously on two empty reads - the
/// banner and non-empty checks close that). The `recv_timeout` guard turns a
/// server-first deadlock (the daemon speaks first, but a QUIC bidi stream is
/// opened by the client) into a loud failure instead of a hung suite.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn quic_session_reaches_rsyncd_greeting_parity_with_tcp() {
    use rsync_io::quic::{QuicAcceptor, QuicConnector, QuicServerIdentity};

    // The daemon has no ephemeral fallback, so the acceptor is stood up from an
    // operator-configured cert/key pair - exactly what `quic cert file` /
    // `quic key file` yield in production. Generating the pair here makes the
    // test the operator, not the daemon.
    let cert_dir = tempfile::tempdir().expect("cert dir");
    let (cert_path, key_path) = write_operator_quic_cert(cert_dir.path());
    let server_identity = QuicServerIdentity::PemFiles {
        cert: cert_path,
        key: key_path,
    };

    // TCP arm: drive serve_session over a loopback TcpStream and capture the
    // greeting the daemon writes first.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
    let tcp_addr = listener.local_addr().expect("tcp addr");
    let tcp_ctx = quic_parity_context();
    let tcp_server = thread::spawn(move || {
        let (server, peer) = listener.accept().expect("accept tcp");
        let _ = tcp_ctx.serve_session(DaemonStream::plain(server), peer);
    });
    let mut tcp_client = TcpStream::connect(tcp_addr).expect("connect tcp");
    tcp_client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("tcp read timeout");
    let tcp_greeting = read_first_line(&mut tcp_client);
    drop(tcp_client);
    let _ = tcp_server.join();

    assert!(
        tcp_greeting.starts_with(b"@RSYNCD:"),
        "TCP greeting must be the @RSYNCD banner, got {:?}",
        String::from_utf8_lossy(&tcp_greeting),
    );

    // QUIC arm: the SAME serve_session core, reached through the relay the
    // QUIC front process hands over.
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("udp bind");
    // Server-speaks-first, exactly as the front process builds it: the acceptor
    // opens the stream and the daemon writes the greeting before the client
    // sends anything.
    let acceptor =
        QuicAcceptor::from_socket_server_first(socket, &server_identity).expect("quic acceptor");
    let quic_addr = acceptor.local_addr().expect("quic addr");
    let server_cert = acceptor.certificate().clone().into_owned();
    let (daemon_end, front_end) = platform::fd_pass::fd_channel_pair().expect("fd channel");
    let front = thread::spawn(move || {
        let stream = acceptor.accept().expect("quic accept");
        let record = platform::fd_pass::RelayRecord {
            peer: stream.peer_addr().expect("quic peer"),
            local: acceptor.local_addr().expect("quic local"),
            client_identity: None,
        };
        hand_off_quic_stream(stream, &record, &front_end).expect("hand off");
        // Keep the acceptor, and so the endpoint driver, alive until the
        // session is done with the connection.
        acceptor
    });
    let quic_ctx = quic_parity_context();
    let quic_server = thread::spawn(move || {
        let mut record = [0u8; platform::fd_pass::MAX_RECORD];
        let (len, fds) = daemon_end
            .recv(&mut record)
            .expect("relay recv")
            .expect("relay record");
        let peer = platform::fd_pass::RelayRecord::decode(&record[..len])
            .expect("relay record")
            .peer;
        let relay = crate::quic_relay::QuicRelay::from_fds(fds);
        let _ = quic_ctx.serve_session(DaemonStream::quic_relay(relay), peer);
    });

    let connector = QuicConnector::pinned(server_cert).expect("connector");
    // Server-speaks-first: the client accepts the daemon-opened stream and reads
    // the greeting, mirroring how the core client dials the daemon.
    let mut quic_stream = connector
        .connect_server_first(quic_addr, "localhost")
        .expect("quic connect");

    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let greeting = read_first_line(&mut quic_stream);
        let _ = tx.send(greeting);
        quic_stream.close();
    });
    let quic_greeting = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("the QUIC daemon must write its @RSYNCD greeting; accept()->serve_session must not deadlock");
    let _ = reader.join();
    let _ = quic_server.join();
    drop(front.join());

    assert!(
        !quic_greeting.is_empty(),
        "the QUIC session produced no greeting - the accept->serve_session wiring is broken",
    );
    assert_eq!(
        quic_greeting, tcp_greeting,
        "the QUIC greeting must match the TCP greeting byte-for-byte (transport-agnostic session core)",
    );
}

/// A QUIC client and the session's end of its connection, joined by the relay
/// that the front process runs. The client has read the session's greeting.
#[cfg(all(unix, feature = "quic"))]
struct RelayedConnection {
    client: QuicStream,
    session: crate::quic_relay::QuicRelay,
    /// Keeps the server endpoint alive.
    _acceptor: QuicAcceptor,
}

/// A QUIC client that waits for the line `hello`, and the server's stream.
#[cfg(all(unix, feature = "quic"))]
fn waiting_quic_client() -> (QuicAcceptor, QuicStream, thread::JoinHandle<QuicStream>) {
    waiting_quic_client_with(QuicTransportTuning::default())
}

#[cfg(all(unix, feature = "quic"))]
fn waiting_quic_client_with(
    tuning: QuicTransportTuning,
) -> (QuicAcceptor, QuicStream, thread::JoinHandle<QuicStream>) {
    use rsync_io::quic::{QuicConnector, QuicServerIdentity, QuicTrust};

    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("udp bind");
    let acceptor = QuicAcceptor::from_socket_server_first(socket, &QuicServerIdentity::Ephemeral)
        .expect("quic acceptor");
    let addr = acceptor.local_addr().expect("quic addr");
    let trust = QuicTrust::Pinned(acceptor.certificate().clone().into_owned());
    let connector = QuicConnector::with_trust_tuned(trust, tuning).expect("connector");
    let dial = thread::spawn(move || {
        let mut client = connector
            .connect_server_first(addr, "localhost")
            .expect("connect");
        assert_eq!(read_first_line(&mut client), b"hello\n");
        client
    });

    let stream = acceptor.accept().expect("accept");
    (acceptor, stream, dial)
}

/// The record the front process sends for `stream`.
#[cfg(all(unix, feature = "quic"))]
fn relay_record(acceptor: &QuicAcceptor, stream: &QuicStream) -> platform::fd_pass::RelayRecord {
    platform::fd_pass::RelayRecord {
        peer: stream.peer_addr().expect("peer"),
        local: acceptor.local_addr().expect("quic addr"),
        client_identity: None,
    }
}

#[cfg(all(unix, feature = "quic"))]
fn relayed_connection() -> RelayedConnection {
    let (acceptor, stream, dial) = waiting_quic_client();
    let record = relay_record(&acceptor, &stream);
    let (daemon_end, front_end) = platform::fd_pass::fd_channel_pair().expect("fd channel");
    hand_off_quic_stream(stream, &record, &front_end).expect("hand off");
    let mut buf = [0u8; platform::fd_pass::MAX_RECORD];
    let (_, fds) = daemon_end
        .recv(&mut buf)
        .expect("receive")
        .expect("one record");
    let mut session = crate::quic_relay::QuicRelay::from_fds(fds);
    session.write_all(b"hello\n").expect("greeting");
    RelayedConnection {
        client: dial.join().expect("client thread"),
        session,
        _acceptor: acceptor,
    }
}

/// The session holds the `max connections` slot. A client that says nothing
/// after its session has ended must not keep threads and buffers in the front
/// process, where nobody counts them.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn a_relay_ends_with_its_session() {
    let (_acceptor, stream, dial) = waiting_quic_client();
    let (front, mut session) = crate::quic_relay::relay_pair().expect("relay pair");
    let (ended, relay_end) = std::sync::mpsc::channel();
    thread::spawn(move || {
        relay_quic_stream(stream, &front, FINISH_STALL_LIMIT);
        let _ = ended.send(());
    });
    session.write_all(b"hello\n").expect("greeting");
    let mut silent_client = dial.join().expect("client thread");
    drop(session);
    // The time only ends a failing run: without the fix nothing ever comes,
    // because nobody but the client could end the relay.
    relay_end
        .recv_timeout(Duration::from_secs(60))
        .expect("the relay must end without the client");
    // The client still learns that the session finished.
    let read = silent_client.read(&mut [0u8; 1]);
    assert_eq!(read.expect("end of file"), 0);
}

/// A daemon that stops waits for its relays, so a client that is there but
/// takes no data must not hold them for longer than the limit. The limit is
/// zero here, so the test waits for no time to pass.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn a_stopped_listener_gives_up_a_client_that_takes_no_data() {
    let tuning = QuicTransportTuning {
        window: Some(64 * 1024),
        ..QuicTransportTuning::default()
    };
    let (acceptor, stream, dial) = waiting_quic_client_with(tuning);
    let (front, mut session) = crate::quic_relay::relay_pair().expect("relay pair");
    let (ended, relay_end) = std::sync::mpsc::channel();
    thread::spawn(move || {
        relay_quic_stream(stream, &front, Duration::ZERO);
        let _ = ended.send(());
    });
    session.write_all(b"hello\n").expect("greeting");
    let mut client = dial.join().expect("client thread");
    // More than a client takes that does not read: 4 MiB and its window. The
    // rest fits into the send buffer, so the session itself never waits.
    session
        .write_all(&vec![0u8; 5 * 1024 * 1024])
        .expect("output");
    acceptor.stop_accepting();
    drop(session);
    // The time only ends a failing run: without the limit nothing ever comes.
    relay_end
        .recv_timeout(Duration::from_secs(60))
        .expect("the relay must give up the client");
    acceptor
        .accept()
        .expect_err("the listener ends with its last connection");
    // The client must not take the part that it got for the whole.
    let error = io::copy(&mut client, &mut io::sink()).expect_err("a cut connection");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

/// A connection that nobody will serve must end. Its client would wait for a
/// greeting that never comes.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn a_connection_ends_when_the_parent_is_gone() {
    let (acceptor, mut stream, dial) = waiting_quic_client();
    stream.write_all(b"hello\n").expect("greeting");
    let mut client = dial.join().expect("client thread");
    let record = relay_record(&acceptor, &stream);
    let (daemon_end, front_end) = platform::fd_pass::fd_channel_pair().expect("fd channel");
    drop(daemon_end);
    hand_off_quic_stream(stream, &record, &front_end).expect_err("no parent");
    let error = client.read(&mut [0u8; 1]).expect_err("a cut connection");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

/// The session must tell an upload that ended from one that was cut, as it
/// does over TCP: end of file against a reset.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn a_relayed_session_learns_how_the_client_ended() {
    let RelayedConnection {
        mut client,
        mut session,
        _acceptor,
    } = relayed_connection();
    client.write_all(b"all").expect("write");
    client.finish().expect("finish");
    let mut got = Vec::new();
    session.read_to_end(&mut got).expect("a finished stream");
    assert_eq!(got, b"all");

    let RelayedConnection {
        mut client,
        mut session,
        _acceptor,
    } = relayed_connection();
    client.write_all(b"half").expect("write");
    let mut got = [0u8; 4];
    session
        .read_exact(&mut got)
        .expect("the bytes before the cut");
    assert_eq!(&got, b"half");
    client.abort();
    let error = session.read(&mut got).expect_err("a cut stream");
    assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
}

/// The client must tell the end of a session from its loss. Linux resets a
/// socket whose owner ends with unread input; that is a lost session.
#[cfg(all(unix, feature = "quic"))]
#[test]
fn a_client_learns_how_the_relayed_session_ended() {
    let RelayedConnection {
        mut client,
        session,
        _acceptor,
    } = relayed_connection();
    drop(session);
    assert_eq!(client.read(&mut [0u8; 1]).expect("end of file"), 0);

    #[cfg(target_os = "linux")]
    {
        let RelayedConnection {
            mut client,
            mut session,
            _acceptor,
        } = relayed_connection();
        client.write_all(b"xy").expect("write");
        // Both bytes travel in one frame, so one stays unread.
        session.read_exact(&mut [0u8; 1]).expect("the first byte");
        drop(session);
        let error = client.read(&mut [0u8; 1]).expect_err("a lost session");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }
}

/// A SIGHUP re-reads only the config file, but `--log-file-format` came from
/// the command line and must survive the reload.
///
/// upstream: the forked daemon keeps `logfile_format` (options.c:939) across
/// config re-reads, and clientserver.c:863 consults it before the module's
/// `log format` for every new session.
#[cfg(unix)]
#[test]
fn reload_config_reapplies_the_log_file_format_override() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let conf_path = dir.path().join("rsyncd.conf");
    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[alpha]").unwrap();
        writeln!(f, "path = /alpha").unwrap();
        writeln!(f, "log format = %f").unwrap();
    }

    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut motd: Arc<Motd> = Arc::new(Motd::default());
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        Some("%i %n"),
        fast_io::ZeroCopyPolicy::Auto,
    );

    let definition = &modules[0].definition;
    assert!(definition.transfer_logging);
    assert_eq!(definition.log_format.as_deref(), Some("%i %n"));
}

/// The daemon-wide zero-copy policy comes from the command line or the
/// environment at startup, never from rsyncd.conf, so a SIGHUP reload must
/// carry it onto the freshly parsed modules or an opted-in daemon would
/// silently fall back to plain sends after the first reload.
#[cfg(unix)]
#[test]
fn reload_config_reapplies_the_zero_copy_policy() {
    use std::io::Write;

    let dir = tempfile::tempdir().unwrap();
    let conf_path = dir.path().join("rsyncd.conf");
    {
        let mut f = fs::File::create(&conf_path).unwrap();
        writeln!(f, "[alpha]").unwrap();
        writeln!(f, "path = {}", dir.path().display()).unwrap();
    }

    let limiter: Option<Arc<ConnectionLimiter>> = None;
    let mut modules: Arc<Vec<ModuleRuntime>> = Arc::new(Vec::new());
    let mut motd: Arc<Motd> = Arc::new(Motd::default());
    let notifier = systemd::ServiceNotifier::new();

    reload_daemon_config(
        Some(&conf_path),
        &[],
        limiter.as_ref(),
        &mut modules,
        &mut motd,
        None,
        &notifier,
        None,
        fast_io::ZeroCopyPolicy::Enabled,
    );

    assert_eq!(
        modules[0].definition.zero_copy_policy,
        fast_io::ZeroCopyPolicy::Enabled
    );
}

/// A daemon process with only its accept thread forks sessions without
/// tripping the single-thread check.
#[cfg(unix)]
#[test]
fn the_session_fork_check_passes_on_a_single_threaded_process() {
    use test_support::forked_server::ForkedServer;

    let server = ForkedServer::spawn(|| {
        debug_assert_single_threaded();
        Ok(())
    });
    assert_eq!(server.join(), Ok(Ok(())));
}

/// A thread started beside the accept loop breaks the fork precondition, and
/// the check says so before the fork rather than leaving a session to inherit
/// a lock its owner will never release.
#[cfg(all(debug_assertions, any(target_os = "linux", target_vendor = "apple")))]
#[test]
fn the_session_fork_check_trips_once_a_second_thread_runs() {
    use test_support::forked_server::ForkedServer;

    let crash = ForkedServer::spawn(|| {
        let (_keep, wait) = std::sync::mpsc::channel::<()>();
        let _worker = thread::spawn(move || {
            let _ = wait.recv();
        });
        debug_assert_single_threaded();
        Ok(())
    })
    .join()
    .expect_err("a second thread must trip the check");
    assert!(crash.0.contains("multithreaded process"), "{crash}");
}
