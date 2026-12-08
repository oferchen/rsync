/// Connection lines written before the module is set up go to the daemon's
/// own log, not to the module's `log file`: rsync 3.5.2 reopens its log for
/// the module only after the access check, the slot claim, authentication,
/// the uid/gid and path checks and the daemon filter parse. A refused peer
/// therefore never reaches the module log, and that log is not even created.
///
/// upstream: clientserver.c:777-791 the access lines, :813-817 auth_server(),
/// then :960 `log_init(1)`; log.c:193-229 reopens to `lp_log_file(module_id)`.
#[test]
fn run_daemon_logs_refusals_before_the_module_log_is_opened() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));
    let dir = tempdir().expect("config dir");
    let module_dir = dir.path().join("module");
    fs::create_dir_all(&module_dir).expect("module dir");
    let secrets_path = dir.path().join("secrets.txt");
    fs::write(&secrets_path, "alice:correctpassword\n").expect("write secrets");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secrets_path, PermissionsExt::from_mode(0o600))
            .expect("chmod secrets");
    }
    let daemon_log = dir.path().join("daemon.log");
    let denied_log = dir.path().join("denied.log");
    let protected_log = dir.path().join("protected.log");
    let open_log = dir.path().join("open.log");
    let config_path = dir.path().join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "log file = {daemon}\nuse chroot = false\n\
             [denied]\npath = {module}\nhosts deny = 127.0.0.1\nlog file = {denied}\n\
             [protected]\npath = {module}\nauth users = alice\nsecrets file = {secrets}\n\
             log file = {protected}\n\
             [open]\npath = {module}\nlog file = {open}\n",
            daemon = daemon_log.display(),
            module = module_dir.display(),
            denied = denied_log.display(),
            secrets = secrets_path.display(),
            protected = protected_log.display(),
            open = open_log.display(),
        ),
    )
    .expect("write config");

    let session = |module: &str, credentials: Option<&[u8]>| -> String {
        let (port, held_listener) = allocate_test_port();
        let config = DaemonConfig::builder()
            .disable_default_paths()
            .arguments([
                OsString::from("--port"),
                OsString::from(port.to_string()),
                OsString::from("--once"),
                OsString::from("--config"),
                config_path.as_os_str().to_os_string(),
            ])
            .build();
        let (mut stream, handle) = start_daemon(config, port, held_listener);
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("greeting");
        stream
            .write_all(b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\n")
            .expect("send handshake response");
        stream
            .write_all(format!("{module}\n").as_bytes())
            .expect("send module request");
        stream.flush().expect("flush module request");
        line.clear();
        reader.read_line(&mut line).expect("module reply");
        if let Some(credentials) = credentials {
            assert!(line.starts_with("@RSYNCD: AUTHREQD "), "{line}");
            stream.write_all(credentials).expect("send credentials");
            stream.flush().expect("flush credentials");
            line.clear();
            reader.read_line(&mut line).expect("auth reply");
        }
        drop(reader);
        drop(stream);
        let _ = handle.join().expect("daemon thread");
        line.trim_end().to_owned()
    };

    let denied = session("denied", None);
    assert!(
        denied.starts_with("@ERROR: access denied to denied from "),
        "{denied}"
    );
    assert_eq!(
        session("protected", Some(b"alice d3JvbmdwYXNzd29yZGRpZ2VzdA\n")),
        "@ERROR: auth failed on module protected"
    );
    assert_eq!(session("open", None), "@RSYNCD: OK");

    let log = fs::read_to_string(&daemon_log).expect("read daemon log");
    for expected in [
        "rsync denied on module denied from ",
        "rsync allowed access on module protected from ",
        "auth failed on module protected from ",
        "rsync allowed access on module open from ",
    ] {
        assert!(
            log.contains(expected),
            "missing {expected:?} in the daemon log:\n{log}"
        );
    }
    assert!(
        !denied_log.exists(),
        "a peer refused by hosts deny must not open the module log"
    );
    assert!(
        !protected_log.exists(),
        "a peer that fails authentication must not open the module log"
    );
    let open = fs::read_to_string(&open_log)
        .expect("an accepted session reopens its log to the module's log file");
    assert!(
        !open.contains("rsync allowed access"),
        "the access line precedes the reopen:\n{open}"
    );
}
