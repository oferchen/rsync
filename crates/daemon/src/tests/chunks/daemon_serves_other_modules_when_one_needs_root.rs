/// One module whose user the daemon cannot take on does not stop the others: the
/// daemon starts, refuses that module when a client selects it, and serves the
/// rest. It used to exit before it listened.
///
/// A test process with root may take on uid 0, so there `z` is served as well.
///
/// upstream: clientserver.c:1163-1169 rsync_module() calls setuid() per
/// connection and answers `@ERROR: setuid failed`.
#[cfg(unix)]
#[test]
fn daemon_serves_other_modules_when_one_needs_root() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let module_dir = dir.path().join("module");
    fs::create_dir(&module_dir).expect("module dir");
    let log_path = dir.path().join("log");
    let config_path = dir.path().join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "use chroot = no\nlog file = {log}\n\
             [m]\npath = {path}\nuid = {own}\n\
             [z]\npath = {path}\nuid = 0\n",
            log = log_path.display(),
            path = module_dir.display(),
            own = platform::privilege::effective_uid(),
        ),
    )
    .expect("write config");

    let (port, held_listener) = allocate_test_port();
    let config = DaemonConfig::builder()
        .disable_default_paths()
        .arguments([
            OsString::from("--port"),
            OsString::from(port.to_string()),
            OsString::from("--no-detach"),
            OsString::from("--max-sessions"),
            OsString::from("2"),
            OsString::from("--config"),
            config_path.into_os_string(),
        ])
        .build();
    let (first, handle) = start_daemon(config, port, held_listener);

    let answer = |mut stream: TcpStream, module: &str| {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut line = String::new();
        reader.read_line(&mut line).expect("greeting");
        write!(stream, "@RSYNCD: 32.0 md5\n{module}\n").expect("request");
        line.clear();
        reader.read_line(&mut line).expect("answer");
        line
    };
    let is_root = platform::privilege::is_effective_root();
    let refused = if is_root {
        "@RSYNCD: OK\n"
    } else {
        "@ERROR: setuid failed\n"
    };
    assert_eq!(answer(first, "z"), refused);
    let second = TcpStream::connect(("127.0.0.1", port)).expect("second connection");
    assert_eq!(answer(second, "m"), "@RSYNCD: OK\n");

    #[cfg(target_os = "linux")]
    {
        let log = fs::read_to_string(&log_path).expect("read log");
        assert_eq!(log.contains("module 'z' has uid = 0"), !is_root, "{log}");
        assert!(!log.contains("module 'm' has uid = 0"), "{log}");
    }
    let _ = finish_daemon(handle);
}
