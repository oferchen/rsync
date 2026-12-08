/// A `daemon uid` or `daemon gid` that names no user or group does not stop
/// the daemon at load. It starts, keeps the listener's privileges and refuses
/// every connection before the greeting, logging why to the daemon log only:
/// no `connect from` line, no module selected, no module log opened. The gid
/// is checked first, so with both unresolved only the gid line is logged.
///
/// upstream: clientserver.c:1506-1532 `start_daemon()` resolves both per
/// connection, after the listener is up, and returns -1 on `Invalid daemon
/// gid: %s` / `Invalid daemon uid: %s` before `connect from` and
/// `exchange_protocols()`.
#[cfg(unix)]
#[test]
fn run_daemon_refuses_every_connection_on_an_unresolvable_daemon_id() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));
    let cases = [
        (
            "daemon uid = oc_no_such_user_zz\n",
            "Invalid daemon uid: oc_no_such_user_zz",
        ),
        (
            "daemon gid = oc_no_such_group_zz\n",
            "Invalid daemon gid: oc_no_such_group_zz",
        ),
        (
            "daemon uid = oc_no_such_user_zz\ndaemon gid = oc_no_such_group_zz\n",
            "Invalid daemon gid: oc_no_such_group_zz",
        ),
    ];
    for (directives, expected) in cases {
        let dir = tempdir().expect("config dir");
        let module_dir = dir.path().join("module");
        fs::create_dir_all(&module_dir).expect("module dir");
        let daemon_log = dir.path().join("daemon.log");
        let module_log = dir.path().join("module.log");
        let config_path = dir.path().join("rsyncd.conf");
        fs::write(
            &config_path,
            format!(
                "log file = {daemon}\nuse chroot = false\n{directives}\
                 [data]\npath = {module}\nlog file = {module_log}\n",
                daemon = daemon_log.display(),
                module = module_dir.display(),
                module_log = module_log.display(),
            ),
        )
        .expect("write config");

        let (port, held_listener) = allocate_test_port();
        let config = DaemonConfig::builder()
            .disable_default_paths()
            .arguments([
                OsString::from("--port"),
                OsString::from(port.to_string()),
                OsString::from("--max-sessions"),
                OsString::from("2"),
                OsString::from("--config"),
                config_path.as_os_str().to_os_string(),
            ])
            .build();
        let (first, handle) = start_daemon(config, port, held_listener);
        let second = connect_client(port);
        for mut stream in [first, second] {
            // The daemon closes without reading, so this write may already
            // meet the reset; only the absence of a greeting matters.
            let _ = stream.write_all(b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\ndata\n");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            assert!(
                line.is_empty(),
                "{expected}: a refused connection must close before the greeting, got {line:?}"
            );
        }
        handle
            .join()
            .expect("daemon thread")
            .expect("the daemon starts and keeps serving");

        let log = fs::read_to_string(&daemon_log).expect("read daemon log");
        assert_eq!(
            log.matches(expected).count(),
            2,
            "one refusal per connection:\n{log}"
        );
        assert!(
            !log.contains("Invalid daemon uid") || expected.contains("uid"),
            "the gid is checked first:\n{log}"
        );
        assert!(
            !log.contains("connect from"),
            "the refusal precedes the connect line:\n{log}"
        );
        assert!(
            !module_log.exists(),
            "a refused connection never reaches the module"
        );
    }
}
