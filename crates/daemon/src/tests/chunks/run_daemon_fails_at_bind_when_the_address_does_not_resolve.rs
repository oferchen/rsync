/// An `address` that does not resolve is not a config error: rsync 3.5.2
/// stores the string, starts, and fails only when the listener binds, with
/// the getaddrinfo line and exit 10. `.invalid` never resolves (RFC 6761).
///
/// upstream: loadparm.c - `address` is P_STRING, stored as written;
/// socket.c:574-578 open_socket_in() - `rprintf(FERROR, RSYNC_NAME
/// ": getaddrinfo: bind address %s: %s\n", ...)`; socket.c:707
/// start_accept_loop() - `exit_cleanup(RERR_SOCKETIO)`.
#[test]
fn run_daemon_fails_at_bind_when_the_address_does_not_resolve() {
    let dir = tempdir().expect("tempdir");
    let config_path = dir.path().join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "address = bogus.invalid\nuse chroot = no\n[m]\npath = {}\n",
            dir.path().display()
        ),
    )
    .expect("write config");

    for arguments in [
        vec![
            OsString::from("--config"),
            config_path.clone().into_os_string(),
        ],
        vec![
            OsString::from("--config"),
            config_path.into_os_string(),
            OsString::from("--address"),
            OsString::from("bogus.invalid"),
        ],
    ] {
        // Each start brings its own flags: Windows installs its console
        // handler once per process, so a second start could not register.
        let config = DaemonConfig::builder()
            .disable_default_paths()
            .arguments(arguments)
            .signal_flags(platform::signal::SignalFlags::new())
            .build();
        let error = run_daemon(config).expect_err("an unresolvable address fails at bind");
        let message = error.message().to_string();
        assert_eq!(error.exit_code(), 10, "RERR_SOCKETIO: {message}");
        assert!(
            message.contains("getaddrinfo: bind address bogus.invalid: "),
            "{message}"
        );
        // The cause is gai_strerror() text alone, as upstream prints it.
        assert!(!message.contains("failed to lookup"), "{message}");
    }
}

/// The async accept path holds the same failure until it binds.
#[cfg(all(unix, feature = "async-daemon"))]
#[test]
fn run_async_daemon_fails_at_bind_when_the_address_does_not_resolve() {
    if platform::privilege::is_effective_root() {
        eprintln!("skipping: a root async daemon refuses to start");
        return;
    }
    let dir = tempdir().expect("tempdir");
    let config_path = dir.path().join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "address = bogus.invalid\nuse chroot = no\n[m]\npath = {}\n",
            dir.path().display()
        ),
    )
    .expect("write config");
    let config = DaemonConfig::builder()
        .disable_default_paths()
        .arguments([OsString::from("--config"), config_path.into_os_string()])
        .build();
    let error = crate::run_async_daemon(config).expect_err("an unresolvable address fails at bind");
    let message = error.message().to_string();
    assert_eq!(error.exit_code(), 10, "RERR_SOCKETIO: {message}");
    assert!(
        message.contains("getaddrinfo: bind address bogus.invalid: "),
        "{message}"
    );
    // The cause is gai_strerror() text alone, as upstream prints it.
    assert!(!message.contains("failed to lookup"), "{message}");
}
