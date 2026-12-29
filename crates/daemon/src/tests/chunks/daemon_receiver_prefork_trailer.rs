/// A push the module refuses in setup_protocol() is logged with the trailer
/// of the lone `Receiver`, the one process a receiving module is until
/// do_recv() forks.
///
/// upstream: compat.c:706-714 - `--fuzzy requires protocol 29 or higher` and
/// `exit_cleanup(RERR_PROTOCOL)`, reached from start_server()'s
/// setup_protocol() (main.c:1422) long before the fork (main.c:1141), so
/// who_am_i() answers `Receiver` (rsync.c:1081). A 3.5.2 daemon logs, for a
/// `--fuzzy --protocol=28` push:
///
/// ```text
/// --fuzzy requires protocol 29 or higher (negotiated 28).
/// rsync error: protocol incompatibility (code 2) at compat.c(697) [Receiver=3.5.2]
/// ```
///
/// oc logged the trailer as `[generator=...]`.
#[cfg(unix)]
#[test]
fn daemon_receiver_refused_before_the_fork_logs_a_receiver_trailer() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let module_dir = dir.path().join("module");
    fs::create_dir_all(&module_dir).expect("module dir");
    let log_path = dir.path().join("rsyncd.log");
    let config_path = dir.path().join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "log file = {}\n[mod]\npath = {}\nuse chroot = false\nread only = false\n",
            log_path.display(),
            module_dir.display()
        ),
    )
    .expect("write config");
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
        .write_all(b"@RSYNCD: 28.0\nmod\n")
        .expect("send module request");
    stream.flush().expect("flush module request");
    line.clear();
    reader.read_line(&mut line).expect("module acknowledgement");
    assert_eq!(line, "@RSYNCD: OK\n");

    // upstream: clientserver.c:284-285, io.c:1594 read_args() - below
    // protocol 30 the arguments are newline-terminated and an empty line ends
    // them. `--fuzzy` travels as the `y` of the short option string
    // (options.c:3380-3381 server_options()).
    stream
        .write_all(b"--server\n-ry\n.\nmod/\n\n")
        .expect("send server arguments");
    stream.flush().expect("flush server arguments");
    let mut rest = Vec::new();
    let _ = reader.read_to_end(&mut rest);
    drop(reader);
    drop(stream);
    let _ = finish_daemon(handle);

    let log = fs::read_to_string(&log_path).expect("read daemon log");
    let messages: Vec<&str> = log
        .lines()
        .map(|entry| entry.split_once("] ").map_or(entry, |(_, body)| body))
        .collect();
    let cause = messages
        .iter()
        .position(|message| *message == "--fuzzy requires protocol 29 or higher (negotiated 28).")
        .unwrap_or_else(|| panic!("no bare cause line in {messages:?}"));
    let trailer = messages
        .get(cause + 1)
        .unwrap_or_else(|| panic!("no trailer after the cause: {messages:?}"));
    assert!(
        trailer.contains("protocol incompatibility (code 2) at ")
            && trailer.ends_with(&format!("[Receiver={}]", env!("CARGO_PKG_VERSION"))),
        "expected the protocol trailer tagged [Receiver=...], got {trailer:?}"
    );
}
