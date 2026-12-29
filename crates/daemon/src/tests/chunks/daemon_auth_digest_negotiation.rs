/// Spins up a one-shot daemon serving a single auth-protected module named
/// `protected` whose secrets file grants `alice:correctpassword`, and returns the
/// connected client socket plus the daemon thread handle.
///
/// The caller has already consumed nothing: the server greeting is still queued.
fn start_auth_digest_daemon(dir: &Path) -> (TcpStream, DaemonHandle) {
    let module_dir = dir.join("module");
    fs::create_dir_all(&module_dir).expect("module dir");
    let secrets_path = dir.join("secrets.txt");
    fs::write(&secrets_path, "alice:correctpassword\n").expect("write secrets");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secrets_path, PermissionsExt::from_mode(0o600))
            .expect("chmod secrets");
    }

    let config_path = dir.join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "[protected]\npath = {}\nauth users = alice\nsecrets file = {}\nuse chroot = false\n",
            module_dir.display(),
            secrets_path.display()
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
            OsString::from("--once"),
            OsString::from("--config"),
            config_path.as_os_str().to_os_string(),
        ])
        .build();

    start_daemon(config, port, held_listener)
}

/// Drives the handshake up to the point where the daemon has answered the
/// `protected` module request, returning that answer line.
///
/// `greeting` is the client's verbatim `@RSYNCD:` line including its digest list
/// (or lack of one).
fn negotiate_protected_module(
    stream: &mut TcpStream,
    reader: &mut BufReader<TcpStream>,
    greeting: &str,
) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).expect("server greeting");
    assert!(
        line.starts_with("@RSYNCD:"),
        "expected greeting, got: {line}"
    );

    stream
        .write_all(greeting.as_bytes())
        .expect("send client greeting");
    stream
        .write_all(b"protected\n")
        .expect("send module request");
    stream.flush().expect("flush handshake");

    line.clear();
    reader.read_line(&mut line).expect("daemon answer");
    line.trim_end().to_owned()
}

/// The digest the daemon negotiated must drive the challenge it sends *and* the
/// response it accepts. With `md5 sha512` offered, the server takes SHA-512 -
/// the name ranked best in its own table - so a client cannot downgrade the
/// exchange by listing a weak digest first. Measured against rsync 3.5.2, whose
/// daemon answers this greeting with an 86-character challenge.
///
/// upstream: compat.c:338-370 `parse_negotiate_str()` walks the client's list to
/// the server's own best preference. authenticate.c:164 (`gen_challenge()`) and
/// :188 (`generate_hash()`) both hash with `valid_auth_checksums.negotiated_nni`.
#[test]
fn daemon_auth_uses_its_strongest_mutually_supported_digest() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let (mut stream, handle) = start_auth_digest_daemon(dir.path());
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let answer = negotiate_protected_module(&mut stream, &mut reader, "@RSYNCD: 32.0 md5 sha512\n");
    let challenge = answer
        .strip_prefix("@RSYNCD: AUTHREQD ")
        .unwrap_or_else(|| panic!("expected auth challenge, got: {answer}"));

    // The challenge itself is SHA-512-sized, proving the daemon's strongest
    // mutual digest - not the client's first name - generated it.
    assert_eq!(
        challenge.len(),
        DaemonAuthDigest::Sha512.base64_len(),
        "challenge must come from SHA-512, not the client's first-listed MD5"
    );

    let response = core::auth::compute_daemon_auth_response(
        b"correctpassword",
        challenge,
        DaemonAuthDigest::Sha512,
    );
    stream
        .write_all(format!("alice {response}\n").as_bytes())
        .expect("send response");
    stream.flush().expect("flush response");

    let mut line = String::new();
    reader.read_line(&mut line).expect("auth verdict");
    assert_eq!(line.trim_end(), "@RSYNCD: OK");

    drop(reader);
    drop(stream);
    // Bounded join: an unconditional join() can wedge on Windows, where a
    // blocking accept on a re-bound listener may linger (see finish_daemon).
    if let Some(result) = finish_daemon(handle) {
        assert!(result.is_ok(), "daemon should exit cleanly: {result:?}");
    }
}

/// A client that negotiated a weak digest cannot present a response computed with
/// a different one, and vice versa. This is the downgrade case: before the digest
/// was pinned at negotiation the verifier inferred the algorithm from the
/// response *length*, so an 86-character SHA-512 response was checked as SHA-512
/// no matter what the greeting had negotiated - letting the client choose.
///
/// upstream: authenticate.c:188 `generate_hash()` only ever hashes with
/// `valid_auth_checksums.negotiated_nni`.
#[test]
fn daemon_auth_rejects_a_response_computed_with_a_non_negotiated_digest() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let (mut stream, handle) = start_auth_digest_daemon(dir.path());
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    // Offer SHA-512 first so it is what gets negotiated.
    let answer = negotiate_protected_module(&mut stream, &mut reader, "@RSYNCD: 32.0 sha512 md5\n");
    let challenge = answer
        .strip_prefix("@RSYNCD: AUTHREQD ")
        .unwrap_or_else(|| panic!("expected auth challenge, got: {answer}"));
    assert_eq!(challenge.len(), DaemonAuthDigest::Sha512.base64_len());

    // Answer with the correct password but the *wrong* (shorter) digest.
    let short_response = core::auth::compute_daemon_auth_response(
        b"correctpassword",
        challenge,
        DaemonAuthDigest::Md5,
    );
    assert_eq!(short_response.len(), DaemonAuthDigest::Md5.base64_len());
    stream
        .write_all(format!("alice {short_response}\n").as_bytes())
        .expect("send response");
    stream.flush().expect("flush response");

    let mut line = String::new();
    reader.read_line(&mut line).expect("auth verdict");
    assert_eq!(
        line.trim_end(),
        "@ERROR: auth failed on module protected",
        "a digest other than the negotiated one must never authenticate"
    );

    drop(reader);
    drop(stream);
    // Bounded join: an unconditional join() can wedge on Windows, where a
    // blocking accept on a re-bound listener may linger (see finish_daemon).
    if let Some(result) = finish_daemon(handle) {
        assert!(result.is_ok(), "daemon should exit cleanly: {result:?}");
    }
}

/// When the client's list names nothing this build implements, the daemon refuses
/// with upstream's exact wording - echoing its *own* list - and never sends a
/// challenge.
///
/// upstream: compat.c:907-911 - `@ERROR: your client does not support one of our
/// daemon-auth checksums: %s\n` followed by `exit_cleanup(RERR_UNSUPPORTED)`.
/// Verified against rsync 3.4.4, which answers exactly this line and exits 4.
#[test]
fn daemon_auth_refuses_a_client_with_no_mutual_digest() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let (mut stream, handle) = start_auth_digest_daemon(dir.path());
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let answer =
        negotiate_protected_module(&mut stream, &mut reader, "@RSYNCD: 32.0 sponge blake3\n");
    assert_eq!(
        answer,
        "@ERROR: your client does not support one of our daemon-auth checksums: \
         sha512 sha256 sha1 md5 md4"
    );

    // The refusal replaces the challenge: nothing else reaches the client.
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("eof after error");
    assert_eq!(
        read, 0,
        "no challenge may follow the refusal, got: {line:?}"
    );

    drop(reader);
    drop(stream);
    // Bounded join: an unconditional join() can wedge on Windows, where a
    // blocking accept on a re-bound listener may linger (see finish_daemon).
    if let Some(result) = finish_daemon(handle) {
        assert!(
            result.is_ok(),
            "the listener survives a refused client: {result:?}"
        );
    }
}

/// An unprotected module never negotiates, so a foreign digest list is harmless
/// there.
///
/// upstream: authenticate.c:379-382 - `if (!users || !*users) return "";` returns
/// before `negotiate_daemon_auth()` is ever called.
#[test]
fn daemon_skips_digest_negotiation_when_the_module_needs_no_auth() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let module_dir = dir.path().join("open");
    fs::create_dir_all(&module_dir).expect("module dir");
    let config_path = dir.path().join("rsyncd.conf");
    fs::write(
        &config_path,
        format!(
            "[open]\npath = {}\nuse chroot = false\n",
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
            OsString::from("--no-detach"),
            OsString::from("--once"),
            OsString::from("--config"),
            config_path.as_os_str().to_os_string(),
        ])
        .build();
    let (mut stream, handle) = start_daemon(config, port, held_listener);
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let mut line = String::new();
    reader.read_line(&mut line).expect("server greeting");
    stream
        .write_all(b"@RSYNCD: 32.0 sponge blake3\nopen\n")
        .expect("send greeting and module");
    stream.flush().expect("flush");

    line.clear();
    reader.read_line(&mut line).expect("daemon answer");
    assert_eq!(line.trim_end(), "@RSYNCD: OK");

    drop(reader);
    drop(stream);
    drop(handle);
}

/// A protocol > 31 greeting that carries no digest list at all is refused before
/// any module is looked up.
///
/// upstream: clientserver.c:255-267 - `daemon_auth_choices` is NULL and
/// `remote_protocol > 31`, so `exchange_protocols()` answers
/// `@ERROR: your client omitted the digest name list: %s` echoing the raw line and
/// returns -1. Verified against rsync 3.4.4.
#[test]
fn daemon_refuses_a_protocol_32_greeting_without_a_digest_list() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let (mut stream, handle) = start_auth_digest_daemon(dir.path());
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let mut line = String::new();
    reader.read_line(&mut line).expect("server greeting");

    stream
        .write_all(b"@RSYNCD: 32.0\n")
        .expect("send bare greeting");
    stream.flush().expect("flush greeting");

    line.clear();
    reader.read_line(&mut line).expect("refusal");
    assert_eq!(
        line.trim_end(),
        "@ERROR: your client omitted the digest name list: @RSYNCD: 32.0"
    );

    drop(reader);
    drop(stream);
    drop(handle);
}

/// Drives one daemon with a greeting advertising an EMPTY digest list and
/// asserts the refusal.
///
/// One daemon per call, mirroring the single-daemon sibling tests above: an
/// in-process `--once` daemon's accept-loop thread lingers after serving on
/// Windows (see `finish_daemon`), so a test that spawned two daemons in a loop
/// would race the second spawn against the first's detached thread. Splitting by
/// protocol level keeps every test to a single daemon.
fn assert_empty_digest_list_refused(greeting: &str) {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let (mut stream, handle) = start_auth_digest_daemon(dir.path());
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let answer = negotiate_protected_module(&mut stream, &mut reader, greeting);
    assert_eq!(
        answer,
        "@ERROR: your client does not support one of our daemon-auth checksums: \
         sha512 sha256 sha1 md5 md4",
        "an empty digest list must be refused, not treated as absent: {greeting:?}",
    );

    // No challenge may follow: upstream refuses before `gen_challenge()`.
    let mut line = String::new();
    let read = reader.read_line(&mut line).expect("eof after error");
    assert_eq!(
        read, 0,
        "no challenge may follow the refusal, got: {line:?}"
    );

    drop(reader);
    drop(stream);
    drop(handle);
}

/// A protocol-31 greeting whose only trailing byte is the separating space
/// advertises an EMPTY digest list, and upstream refuses it.
///
/// upstream: clientserver.c:255-259 - `daemon_auth_choices = strchr(buf + 9, ' ')`
/// finds that trailing space, so `strdup(daemon_auth_choices + 1)` is a
/// **non-NULL empty string**. `negotiate_daemon_auth()` therefore takes the
/// `if (daemon_auth_choices)` branch, never sets `md4_is_old`, and
/// `parse_negotiate_str()` returns 0 on the empty walk - so the daemon answers
/// `@ERROR: your client does not support one of our daemon-auth checksums: %s`
/// and calls `exit_cleanup(RERR_UNSUPPORTED)`.
///
/// Reading that empty list as *absent* instead sends the daemon down upstream's
/// no-list fallback, which always succeeds - authenticating a client upstream
/// turns away, off one extra byte on an otherwise valid greeting. Protocol 31
/// never had a digest-list presence requirement, so it reaches the checksum
/// refusal directly. Verified against rsync 3.4.4.
#[test]
fn daemon_auth_refuses_a_protocol_31_client_advertising_an_empty_digest_list() {
    assert_empty_digest_list_refused("@RSYNCD: 31.0 \n");
}

/// The protocol-32 companion: an empty list *satisfies* the `remote_protocol >
/// 31` presence gate (the space is there), so `exchange_protocols()` does not
/// refuse it early - it falls through to the same checksum refusal in
/// `negotiate_daemon_auth()`. Splitting it from the protocol-31 case keeps each
/// test to a single daemon; both refuse identically. Verified against rsync
/// 3.4.4.
#[test]
fn daemon_auth_refuses_a_protocol_32_client_advertising_an_empty_digest_list() {
    assert_empty_digest_list_refused("@RSYNCD: 32.0 \n");
}

/// The contrast case: a greeting with no space at all advertises no list, and
/// upstream's no-list fallback authenticates it.
///
/// upstream: compat.c:893-898 - `daemon_auth_choices` is NULL, so the substitute
/// `protocol_version >= 30 ? "md5" : "md4"` is negotiated instead. Protocol 31
/// is the newest version that can reach this: `remote_protocol > 31` without a
/// list is refused earlier by `exchange_protocols()`. Verified against rsync
/// 3.4.4, which answers `@RSYNCD: AUTHREQD <22-char challenge>` to
/// `@RSYNCD: 31.0`.
///
/// Pairing this with the empty-list test is the point: the two greetings differ
/// by one byte and must land on opposite verdicts.
#[test]
fn daemon_auth_falls_back_when_the_client_advertised_no_digest_list() {
    let _lock = ENV_LOCK.lock().expect("env lock");
    let _primary = EnvGuard::set(DAEMON_FALLBACK_ENV, OsStr::new("0"));
    let _secondary = EnvGuard::set(CLIENT_FALLBACK_ENV, OsStr::new("0"));

    let dir = tempdir().expect("config dir");
    let (mut stream, handle) = start_auth_digest_daemon(dir.path());
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));

    let answer = negotiate_protected_module(&mut stream, &mut reader, "@RSYNCD: 31.0\n");
    let challenge = answer
        .strip_prefix("@RSYNCD: AUTHREQD ")
        .unwrap_or_else(|| panic!("an absent digest list must fall back, got: {answer}"));
    assert_eq!(
        challenge.len(),
        DaemonAuthDigest::Md5.base64_len(),
        "the protocol-keyed substitute at 31 is md5"
    );

    drop(reader);
    drop(stream);
    drop(handle);
}

/// The single-session entry points (stdio, inetd) surface a session-fatal refusal
/// as the process exit status, the way upstream's forked child does.
///
/// upstream: compat.c:911 `exit_cleanup(RERR_UNSUPPORTED)`. Confirmed against
/// rsync 3.4.4 driven as `rsync --server --daemon`: it prints the refusal and
/// exits 4.
#[test]
fn single_session_exit_maps_a_refusal_to_upstream_exit_code_4() {
    let clean = single_session_exit(Ok(None), "stdio daemon session failed");
    assert!(clean.is_ok());

    let refused = single_session_exit(
        Ok(Some(SessionExit::Refused(
            UNSUPPORTED_AUTH_DIGEST_EXIT_CODE,
        ))),
        "stdio daemon session failed",
    );
    let error = refused.expect_err("a refusal must not report success");
    assert_eq!(error.exit_code(), ExitCode::Unsupported.as_i32());
    assert_eq!(error.exit_code(), 4);
}

/// A refusal prints its trailer; a transfer that ran exits with its status and
/// prints nothing, because upstream's trailer for it is queued behind the
/// final goodbye (log.c:1242-1243, :568-576) and no client reads it.
#[test]
fn single_session_exit_prints_a_trailer_only_for_a_refusal() {
    let refused = single_session_exit(
        Ok(Some(SessionExit::Refused(ExitCode::Syntax))),
        "stdio daemon session failed",
    )
    .expect_err("a refusal must not report success");
    assert!(refused.prints_trailer());
    assert_eq!(refused.exit_code(), 1);

    let transferred = single_session_exit(
        Ok(Some(SessionExit::Transferred(ExitCode::PartialTransfer))),
        "stdio daemon session failed",
    )
    .expect_err("a partial transfer must not report success");
    assert!(!transferred.prints_trailer());
    assert_eq!(transferred.exit_code(), 23);
}

/// A session that ended before any transfer, as upstream's `start_daemon()`
/// returning -1, exits 255 with nothing printed (main.c:2191,
/// socket.c:771-774).
#[test]
fn single_session_exit_maps_an_aborted_session_to_a_silent_255() {
    let aborted = single_session_exit(
        Ok(Some(SessionExit::Aborted)),
        "stdio daemon session failed",
    )
    .expect_err("an aborted session must not report success");
    assert!(!aborted.prints_trailer());
    assert_eq!(aborted.exit_code(), 255);
}

/// A refusal before the server arguments are parsed prints its FERROR cause
/// line, then the trailer with who_am_i()'s pre-fork `Receiver` role.
///
/// upstream: exclude.c:136, log.c:1220-1246, rsync.c who_am_i().
#[test]
fn single_session_exit_prints_the_cause_before_a_receiver_trailer() {
    let refused = single_session_exit(
        Ok(Some(SessionExit::RefusedWithCause {
            exit: ExitCode::Syntax,
            cause: "'!' rule has trailing characters: x".to_owned(),
        })),
        "stdio daemon session failed",
    )
    .expect_err("a refusal must not report success");
    assert!(refused.prints_trailer());
    assert_eq!(refused.exit_code(), 1);
    assert_eq!(
        refused.preamble(),
        Some("'!' rule has trailing characters: x")
    );
    let trailer = refused.message().to_string();
    assert!(
        trailer.contains("syntax or usage error (code 1)"),
        "{trailer}"
    );
    assert!(trailer.contains("[Receiver="), "{trailer}");
}
