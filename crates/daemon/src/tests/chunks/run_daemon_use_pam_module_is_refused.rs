/// A module that asks for the PAM account check must not be served without it.
/// This daemon has no PAM support, so it refuses the module and says why in
/// its log. The module here has no `auth users`, which would let anyone in:
/// the refusal must come first.
///
/// upstream: rsync 3.5.3 authenticate.c `auth_server()`, built without PAM.
#[test]
fn run_daemon_refuses_a_module_that_needs_pam() {
    for config in [
        "[data]\nuse pam = yes\n",
        "use pam = yes\n[data]\n",
        "use pam = yes\n[data]\nuse pam = yes\n",
    ] {
        let (reply, log) = request_module_with_config(config);
        assert_eq!(reply, "@ERROR: auth failed on module data", "{config:?}");
        assert!(
            log.contains("use pam requires PAM support in module data"),
            "{config:?}: the log must name the cause:\n{log}"
        );
    }
}

/// The check is per module: `no` in the module wins over the global value.
#[test]
fn run_daemon_serves_a_module_that_turns_pam_off() {
    for config in ["[data]\n", "use pam = yes\n[data]\nuse pam = no\n"] {
        let (reply, log) = request_module_with_config(config);
        assert_eq!(reply, "@RSYNCD: OK", "{config:?}");
        assert!(!log.contains("use pam"), "{config:?}:\n{log}");
    }
}

/// Runs a one-connection daemon and returns its answer to a request for
/// `data`, with the text of its log. `config` ends inside the module section.
fn request_module_with_config(config: &str) -> (String, String) {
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
            "log file = {}\n{config}path = {}\nuse chroot = false\n",
            log_path.display(),
            module_dir.display()
        ),
    )
    .expect("write config");
    let (port, held_listener) = allocate_test_port();
    let daemon = DaemonConfig::builder()
        .disable_default_paths()
        .arguments([
            OsString::from("--port"),
            OsString::from(port.to_string()),
            OsString::from("--once"),
            OsString::from("--config"),
            config_path.as_os_str().to_os_string(),
        ])
        .build();
    let (mut stream, handle) = start_daemon(daemon, port, held_listener);
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut line = String::new();
    reader.read_line(&mut line).expect("greeting");
    stream
        .write_all(b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\ndata\n")
        .expect("send module request");
    stream.flush().expect("flush module request");
    line.clear();
    reader.read_line(&mut line).expect("module answer");
    let reply = line.trim_end().to_owned();
    drop(reader);
    drop(stream);
    let _ = handle.join().expect("daemon thread");
    let log = fs::read_to_string(&log_path).expect("read daemon log");
    (reply, log)
}
