/// Runs a daemon with `motd` as its `motd file` for `sessions` clients.
#[cfg(unix)]
fn start_daemon_with_motd_file(
    dir: &Path,
    motd: &Path,
    sessions: usize,
) -> (u16, TcpStream, DaemonHandle) {
    let config_path = dir.join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "motd file = {}\nlog file = {}\n[docs]\npath = {}\nuse chroot = no\n",
            motd.display(),
            dir.join("log").display(),
            dir.display()
        ),
    )
    .expect("write config");

    let (port, held_listener) = allocate_test_port();
    let config = DaemonConfig::builder()
        .disable_default_paths()
        .arguments([
            OsString::from("--port"),
            OsString::from(port.to_string()),
            OsString::from("--config"),
            config_path.into_os_string(),
            OsString::from("--max-sessions"),
            OsString::from(sessions.to_string()),
        ])
        .build();
    let (stream, handle) = start_daemon(config, port, held_listener);
    (port, stream, handle)
}

/// Lists the modules and returns the bytes that came after the greeting.
#[cfg(unix)]
fn listing_after_greeting(mut stream: TcpStream) -> Vec<u8> {
    send_client_greeting(&mut stream);
    stream.write_all(b"#list\n").expect("send list request");
    let mut reader = BufReader::new(stream);
    let mut greeting = String::new();
    reader.read_line(&mut greeting).expect("greeting");
    assert_eq!(greeting, legacy_daemon_greeting());
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).expect("read the listing");
    rest
}

/// A running daemon sends the message as it is now, byte for byte, and one that
/// was removed is no error: rsync opens the file for each connection.
#[cfg(unix)]
#[test]
fn run_daemon_reads_the_motd_file_per_connection() {
    const LISTING: &[u8] = b"docs           \t\n@RSYNCD: EXIT\n";
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("temp dir");
    let motd = dir.path().join("motd");
    fs::write(&motd, b"caf\xe9\r\nno end").expect("write motd");
    let (port, stream, handle) = start_daemon_with_motd_file(dir.path(), &motd, 3);
    assert_eq!(
        listing_after_greeting(stream),
        [b"caf\xe9\r\nno end\n".as_slice(), LISTING].concat()
    );

    fs::write(&motd, "changed\n").expect("change motd");
    assert_eq!(
        listing_after_greeting(connect_client(port)),
        [b"changed\n\n".as_slice(), LISTING].concat()
    );

    fs::remove_file(&motd).expect("remove motd");
    assert_eq!(
        listing_after_greeting(connect_client(port)),
        [b"\n".as_slice(), LISTING].concat()
    );

    let result = handle.join().expect("daemon thread");
    assert!(result.is_ok(), "{result:?}");
}

/// The administrator must learn of a message that cannot be read, and a client
/// must not take a session without it for a complete one: rsync logs the error
/// and ends the connection. A directory opens and cannot be read.
#[cfg(unix)]
#[test]
fn run_daemon_ends_the_connection_when_the_motd_cannot_be_read() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("temp dir");
    let motd = dir.path().join("motd");
    fs::create_dir(&motd).expect("motd as a directory");
    let (_port, stream, handle) = start_daemon_with_motd_file(dir.path(), &motd, 1);

    // Nothing is sent, so that the close cannot reset the connection before the
    // greeting is read.
    let mut answer = String::new();
    BufReader::new(stream)
        .read_to_string(&mut answer)
        .expect("read until the daemon closes");
    assert_eq!(answer, legacy_daemon_greeting());

    let result = handle.join().expect("daemon thread");
    assert!(result.is_ok(), "{result:?}");
    let log = fs::read_to_string(dir.path().join("log")).expect("read log");
    let expected = format!(
        "rsync: [Receiver] failed to read motd file {}: Is a directory (21)",
        motd.display()
    );
    assert!(
        log.lines().any(|line| line.ends_with(&expected)),
        "{expected:?} is not in the log: {log:?}"
    );
}
