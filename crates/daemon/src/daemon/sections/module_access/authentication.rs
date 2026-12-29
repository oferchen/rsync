// Challenge-response authentication for protected modules.
//
// Implements the daemon side of the rsync AUTHREQD handshake: the server
// generates a random challenge, sends it to the client, reads back the
// username + hashed response, and verifies against the secrets file.
//
// upstream: authenticate.c - `auth_server()` generates the challenge and
// verifies the client response. compat.c:858 - selects MD5 (protocol >= 30)
// or MD4 (protocol < 30) for the challenge digest.

/// Result of a module authentication attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
enum AuthenticationStatus {
    /// Authentication was successful, carrying the authenticated username and
    /// the per-user access-level override parsed from the `auth users` entry
    /// (`name:ro` / `name:rw`; `Default` when the entry has no such suffix).
    Granted {
        /// The authenticated username.
        username: String,
        /// Per-user access-level override applied to the session's `read only`.
        access_level: UserAccessLevel,
    },
    /// Authentication was denied; the variant says why.
    Denied(AuthDenial),
    /// No digest the client offered is implemented here, so the exchange cannot
    /// start. The refusal line has already been written and no challenge was
    /// sent.
    ///
    /// upstream: compat.c:880-884 - `negotiate_daemon_auth()` writes
    /// `@ERROR: your client does not support one of our daemon-auth checksums`
    /// and calls `exit_cleanup(RERR_UNSUPPORTED)` before `auth_server()` ever
    /// reaches `gen_challenge()`.
    DigestUnsupported,
}

/// Why a module authentication attempt was denied.
///
/// Upstream appends the specific reason to its
/// `auth failed on module %s from %s (%s)` FLOG line. Carrying it in the result
/// is what lets the emission point - which owns the log sink, unlike this layer -
/// reproduce that suffix instead of logging the bare prefix.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AuthDenial {
    /// The response line could not be read or holds no space separator.
    ///
    /// upstream: authenticate.c:334-339 - no username exists yet, so the line
    /// ends in `: invalid challenge response` without a ` for %s` clause.
    InvalidChallengeResponse,
    /// `check_secret()` refused the offered username.
    ///
    /// upstream: authenticate.c:412, :428 - its return is the reason.
    Secret {
        user: String,
        refusal: SecretRefusal,
    },
    /// An `auth users` rule refused the offered username.
    ///
    /// upstream: authenticate.c:428 logs these as
    /// `auth failed on module %s from %s (%s) for %s: %s`, and the reason is
    /// the discriminator an operator needs - see [`AuthUserRule`].
    UserRule { user: String, rule: AuthUserRule },
    /// `auth digest = NAME` names a digest this build does not support.
    ///
    /// upstream: authenticate.c:311-317 - the `floor_rank < 0` arm.
    DigestFloorUnsupported { configured: String },
    /// The negotiated digest is weaker than the module's `auth digest` floor.
    ///
    /// upstream: authenticate.c:319-327 - the `got_rank > floor_rank` arm.
    DigestTooWeak {
        negotiated: DaemonAuthDigest,
        floor: String,
    },
}

/// Which `auth users` rule outcome refused the username.
///
/// A closed set, not free text: these are the reasons upstream can report from
/// the rule scan, and conflating the first two is the exact failure the
/// upstream test guards against - "no matching rule" is what a rule list that
/// parsed to nothing produces, so an operator seeing it knows the policy never
/// matched, while "denied by rule" means the policy matched and did its job.
///
/// upstream: authenticate.c:406-409.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuthUserRule {
    /// No `auth users` entry matched the offered username.
    ///
    /// upstream: authenticate.c:407 - `if (!tok) err = "no matching rule";`
    NoMatchingRule,
    /// A matching entry carried the `:deny` modifier.
    ///
    /// upstream: authenticate.c:409 - `else if (opt_ch == 'd') err = "denied by
    /// rule";`
    DeniedByRule,
    /// The system account's name is spelled differently from the username.
    ///
    /// upstream: rsync 3.5.3 authenticate.c:463.
    NameDiffers,
    /// The groups of a real account could not be read.
    ///
    /// upstream: rsync 3.5.3 uidlist.c `getallgroups_for_user()`.
    GroupLookupFailed,
}

impl From<&metadata::id_lookup::UserGroupsError> for AuthUserRule {
    fn from(error: &metadata::id_lookup::UserGroupsError) -> Self {
        match error {
            metadata::id_lookup::UserGroupsError::NameDiffers => Self::NameDiffers,
            metadata::id_lookup::UserGroupsError::Lookup(_) => Self::GroupLookupFailed,
        }
    }
}

impl AuthUserRule {
    /// upstream's literal reason text for this outcome.
    const fn reason(self) -> &'static str {
        match self {
            Self::NoMatchingRule => "no matching rule",
            Self::DeniedByRule => "denied by rule",
            Self::NameDiffers => "username differs from system account name",
            Self::GroupLookupFailed => "getgrouplist failed",
        }
    }
}

/// Why `check_secret()` refused a username.
///
/// upstream: authenticate.c:131-215 - the five strings it can return.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SecretRefusal {
    /// No `secrets file` is set, or it cannot be opened (authenticate.c:150-158).
    NoSecretsFile,
    /// The file fails the `strict modes` checks (authenticate.c:162-177).
    IgnoringSecretsFile,
    /// The username starts with `#`, so it could only match a comment
    /// (authenticate.c:179-183).
    InvalidUsername,
    /// No line names the user or the authorizing group (authenticate.c:186).
    SecretNotFound,
    /// A line names the user or group but its digest differs (authenticate.c:207).
    PasswordMismatch,
}

impl SecretRefusal {
    /// upstream's literal reason text for this outcome.
    const fn reason(self) -> &'static str {
        match self {
            Self::NoSecretsFile => "no secrets file",
            Self::IgnoringSecretsFile => "ignoring secrets file",
            Self::InvalidUsername => "invalid username",
            Self::SecretNotFound => "secret not found",
            Self::PasswordMismatch => "password mismatch",
        }
    }
}

impl AuthDenial {
    /// The text upstream appends after `auth failed on module %s from %s (%s)`.
    ///
    /// Returns the WHOLE suffix rather than just a reason, because upstream has
    /// two shapes: `: %s` before a username is known (authenticate.c:313, :320,
    /// :336) and ` for %s: %s` once it is (:428). Handing the emitter a
    /// ready-made suffix keeps that choice here, next to the variants that
    /// determine it.
    pub(crate) fn log_suffix(&self) -> String {
        match self {
            Self::InvalidChallengeResponse => ": invalid challenge response".to_owned(),
            Self::Secret { user, refusal } => format!(" for {user}: {}", refusal.reason()),
            Self::UserRule { user, rule } => format!(" for {user}: {}", rule.reason()),
            Self::DigestFloorUnsupported { configured } => format!(
                ": the configured 'auth digest = {configured}' is not a supported digest on this build"
            ),
            Self::DigestTooWeak { negotiated, floor } => format!(
                ": negotiated auth digest {} is weaker than the required 'auth digest = {floor}'",
                negotiated.name()
            ),
        }
    }
}

/// Applies the module's `auth digest` floor to the digest just negotiated.
///
/// `Ok(())` when no floor is configured or the negotiated digest meets it;
/// `Err` when the connection must be refused.
///
/// upstream: authenticate.c:302-327. Two properties of that placement are
/// load-bearing and mirrored by the caller:
///
/// - it runs *after* `negotiate_daemon_auth()`, so the floor is applied to what
///   was actually negotiated - including the md5/md4 fallback a peer that sends
///   no digest list lands on, which is the downgrade being defended against;
/// - it runs *before* `gen_challenge()`, so a refused peer never receives a
///   challenge it could take away and brute-force offline against a weak digest.
///
/// Rank ordering is upstream's: lower rank is stronger, so a *higher* rank than
/// the floor is too weak.
pub(crate) fn enforce_auth_digest_floor(
    configured_floor: Option<&str>,
    negotiated: DaemonAuthDigest,
) -> Result<(), AuthDenial> {
    let Some(floor) = configured_floor else {
        return Ok(());
    };
    let Some(floor_digest) = daemon_auth_digest_by_name(floor) else {
        return Err(AuthDenial::DigestFloorUnsupported {
            configured: floor.to_owned(),
        });
    };
    if negotiated.strength_rank() > floor_digest.strength_rank() {
        return Err(AuthDenial::DigestTooWeak {
            negotiated,
            floor: floor.to_owned(),
        });
    }
    Ok(())
}

/// Resolves the session's effective `read only` flag after authentication.
///
/// A user listed in `auth users` may carry an access-level suffix that
/// overrides the module's `read only` setting for that session:
///
/// - `name:ro` forces read-only (client pushes are refused).
/// - `name:rw` forces writable (pushes are allowed even on a `read only` module).
/// - no suffix leaves the module's own `read only` in force.
///
/// `name:deny` is handled earlier by refusing authentication outright, so it
/// never reaches this function.
///
/// upstream: authenticate.c:335-338 - `if (opt_ch=='r') read_only=1; else if
/// (opt_ch=='w') read_only=0;`, applied to the `read_only` global that
/// `rsync_module()` seeds from `lp_read_only(module_id)` (clientserver.c:760).
fn access_effective_read_only(module_read_only: bool, access: UserAccessLevel) -> bool {
    match access {
        UserAccessLevel::ReadOnly => true,
        UserAccessLevel::ReadWrite => false,
        UserAccessLevel::Default | UserAccessLevel::Deny => module_read_only,
    }
}

/// Performs challenge-response authentication for a protected module.
///
/// This implements the rsync daemon authentication protocol:
/// 1. Sends a base64-encoded challenge to the client
/// 2. Reads the client's response containing username and digest
/// 3. Verifies the digest against the module's secrets file
///
/// `client_digests` is the digest name list the client advertised in its
/// `@RSYNCD:` greeting; it fixes the single algorithm used for both the challenge
/// and the verification. An advertised-but-empty list refuses the client -
/// upstream keeps `strdup("")` non-NULL and so never reaches its no-list
/// substitute (compat.c:857-862).
///
/// upstream: authenticate.c:235 - `auth_server()` calls
/// `negotiate_daemon_auth(f_out, 0)` *before* `gen_challenge()`, so a client with
/// no acceptable digest is refused without ever receiving a challenge.
///
/// Returns `Granted` if authentication succeeded, `Denied` on bad credentials, or
/// `DigestUnsupported` when negotiation found no mutual algorithm.
fn perform_module_authentication(
    reader: &mut BufReader<DaemonStream>,
    limiter: &mut Option<BandwidthLimiter>,
    module: &ModuleDefinition,
    peer_addr: &str,
    messages: &LegacyMessageCache,
    protocol_version: Option<ProtocolVersion>,
    client_digests: AdvertisedDigests<'_>,
    log_sink: Option<&SharedLogSink>,
) -> io::Result<AuthenticationStatus> {
    // upstream: authenticate.c:69 `gen_challenge` and :90 `generate_hash` both
    // call `sum_init(valid_auth_checksums.negotiated_nni, 0)`, so one negotiated
    // digest drives both halves. Deriving it from the response instead would let
    // the client choose which algorithm it is checked against.
    let digest = match negotiate_server_daemon_digest(
        client_digests,
        protocol_version.map_or(
            ProtocolVersion::NEWEST.as_u8(),
            protocol::ProtocolVersion::as_u8,
        ),
    ) {
        Ok(digest) => digest,
        Err(_) => {
            return Ok(AuthenticationStatus::DigestUnsupported);
        }
    };

    // upstream: authenticate.c:302-327 - the floor sits here, after the digest
    // is negotiated and before any challenge is generated.
    if let Err(denial) = enforce_auth_digest_floor(module.auth_digest.as_deref(), digest) {
        return Ok(AuthenticationStatus::Denied(denial));
    }

    let challenge = ChallengeGenerator::generate(peer_addr, digest);
    if !challenge.kernel_random
        && let Some(log) = log_sink
    {
        log_raw_line(log, KERNEL_RNG_UNAVAILABLE_WARNING.as_bytes());
    }
    let challenge = challenge.text;
    {
        let stream = reader.get_mut();
        messages.write(
            stream,
            limiter,
            LegacyDaemonMessage::AuthRequired {
                challenge: Some(&challenge),
            },
        )?;
        stream.flush()?;
    }

    // upstream: clientserver.c:810-812 - once the module is known, its own
    // `timeout` policy tightens the absolute deadline while the claimed slot
    // awaits authentication:
    //
    //     read_only = lp_read_only(i);
    //     set_daemon_handshake_timeout(daemon_handshake_timeout(i));
    //     auth_user = auth_server(f_in, f_out, i, host, addr, "@RSYNCD: AUTHREQD ");
    //
    // The bound exists because an ANONYMOUS peer can hold a max-connections
    // slot open indefinitely by never answering the challenge. Upstream arms it
    // before `auth_server()` rather than at the read, but its own comment at
    // :1147 records that "this deadline is checked only in the read path", so
    // arming immediately before the read is the same bound - and it keeps the
    // challenge write, which is local work, off the clock.
    //
    // ⚠ The deadline must be consulted per READ SYSCALL, not per line: a peer
    // trickling one byte at a time keeps a per-line `SO_RCVTIMEO` alive
    // forever. `DeadlineBufRead` owns that placement.
    let deadline_socket = reader
        .get_ref()
        .tcp_stream()
        .and_then(|stream| stream.try_clone().ok());
    let deadline = HandshakeDeadline::armed(handshake_timeout(module.timeout));
    // upstream: authenticate.c:288,339 - the response is read into
    // `char line[BIGPATHBUFLEN]`.
    let response_line = read_bounded_line(
        &mut DeadlineBufRead::new(reader, deadline_socket.as_ref(), &deadline),
        protocol::secluded_args::BIGPATHBUFLEN,
    );

    // upstream: clientserver.c:823 - `set_daemon_handshake_timeout(0)` disarms
    // before the post-xfer parent and pre-xfer/name-converter children are
    // forked, so local setup never inherits an armed deadline. oc's analogue is
    // clearing the socket timeout the clamp left on the fd.
    if let Some(socket) = deadline_socket.as_ref() {
        let _ = socket.set_read_timeout(None);
    }

    let response = match response_line {
        Ok(Some(line)) => line,
        Ok(None) => {
            return Ok(AuthenticationStatus::Denied(
                AuthDenial::InvalidChallengeResponse,
            ));
        }
        // upstream: io.c:154-161 - an elapsed deadline exits `RERR_TIMEOUT`; the
        // read error is only the messenger, so the deadline decides.
        Err(_) if deadline.expired() => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                handshake_timeout_message("rsyncd"),
            ));
        }
        Err(error) => return Err(error),
    };

    // upstream: authenticate.c:334-339 - a line without a space is refused
    // before any username exists. An empty name or digest is not: it goes on
    // to the rule scan and check_secret() like any other.
    if !response.contains(' ') {
        return Ok(AuthenticationStatus::Denied(
            AuthDenial::InvalidChallengeResponse,
        ));
    }

    // Parse `<user> <response>` via the shared protocol helper - the exact
    // inverse of the client's `send_daemon_auth_credentials` emit.
    let (username, response_digest) = parse_daemon_auth_response(&response);

    let auth_match = match module.get_auth_user(username) {
        Ok(Some(matched)) => matched,
        // upstream: rsync 3.5.3 authenticate.c:462-471 - `err` is set and the
        // scan ends, so check_secret() never runs.
        Err(error) => {
            return Ok(AuthenticationStatus::Denied(AuthDenial::UserRule {
                user: username.to_owned(),
                rule: AuthUserRule::from(&error),
            }));
        }
        Ok(None) => {
            // upstream: authenticate.c:407 - the rule scan ended with no token,
            // so `err = "no matching rule"`.
            return Ok(AuthenticationStatus::Denied(AuthDenial::UserRule {
                user: username.to_owned(),
                rule: AuthUserRule::NoMatchingRule,
            }));
        }
    };
    let auth_user = auth_match.user;
    // upstream: authenticate.c:406-412 - a matching `:deny` rule refuses with
    // "denied by rule" before check_secret() runs, so the secret is never
    // consulted for a denied user.
    if auth_user.access_level == UserAccessLevel::Deny {
        return Ok(AuthenticationStatus::Denied(AuthDenial::UserRule {
            user: username.to_owned(),
            rule: AuthUserRule::DeniedByRule,
        }));
    }

    // upstream: authenticate.c:313 - check_secret() receives the group name only
    // when the client was authorized via a matching `@group` token in
    // `auth users` (`group_match >= 0 ? auth_uid_groups[group_match] : NULL`).
    // A plain-username authorization passes NULL, so `@group:` secret lines
    // never match. This is the concrete resolved group name (e.g. the
    // `administrators` that a `@admin*` token matched), not the token itself,
    // because upstream keys the `@group:` secrets lookup off the real group.
    let auth_group = auth_match.group.as_deref();

    if let Err(refusal) = verify_secret_response(
        module,
        username,
        auth_group,
        &challenge,
        response_digest,
        digest,
        log_sink,
    ) {
        return Ok(AuthenticationStatus::Denied(AuthDenial::Secret {
            user: username.to_owned(),
            refusal,
        }));
    }

    // upstream: authenticate.c:335-338 - the `:ro` / `:rw` suffix travels back
    // to rsync_module() via the `read_only` global; carry the parsed access
    // level so the caller can apply it to the session's effective `read only`.
    Ok(AuthenticationStatus::Granted {
        username: username.to_owned(),
        access_level: auth_user.access_level,
    })
}

/// Verifies a client's authentication response against the secrets file.
///
/// Reads the module's secrets file line by line, mirroring upstream
/// `check_secret()`. A line whose key starts with `@` is matched against the
/// group `auth users` used to authorize the client (`group`, `None` when the
/// client was authorized by a plain-username token); every other line is
/// matched against `username`. This lets a shared `@group:secret` entry
/// authenticate any member of that group, as upstream does.
///
/// First-name-match wins: on the first line whose key matches but whose digest
/// mismatches, that key is retired so later duplicate entries for the same key
/// cannot override the denial. User and group keys are retired independently,
/// exactly as upstream nulls the individual `user`/`group` pointer.
///
/// When the module has `strict_modes` enabled (the default), the secrets file
/// permissions are validated before reading: the file must not be accessible by
/// "other" users.
///
/// upstream: authenticate.c:93-162 - `check_secret()` matches `@group`/user
/// keys, enforces `lp_strict_modes(module)` by rejecting files with
/// `(st.st_mode & 06) != 0`, and on a password mismatch sets `*ptr = NULL`
/// ("Don't look for name again").
///
/// `digest` is the algorithm fixed by `negotiate_server_daemon_digest`; the same
/// one that produced the challenge, exactly as upstream reuses
/// `valid_auth_checksums.negotiated_nni` for both.
///
/// Returns `Ok(())` if a matching key's digest matches, otherwise the reason
/// `check_secret()` would return.
///
/// upstream: check_secret() never aborts the connection - every refusal is an
/// auth failure, and the client still receives `@ERROR: auth failed on module
/// X` - so no refusal here is an `io::Error`.
fn verify_secret_response(
    module: &ModuleDefinition,
    username: &str,
    group: Option<&str>,
    challenge: &str,
    response: &str,
    digest: DaemonAuthDigest,
    log_sink: Option<&SharedLogSink>,
) -> Result<(), SecretRefusal> {
    let secrets_path = module
        .secrets_file
        .as_ref()
        .ok_or(SecretRefusal::NoSecretsFile)?;

    // upstream: authenticate.c:152 opens the secrets file through
    // `open_no_attacker_symlinks()`. Without the walk, a symlink planted at any
    // component redirects the daemon's privileged read - and because the
    // strict-modes `fstat` below inspects the *target* inode, a link to a
    // root-owned 0600 file passes the mode check while feeding an
    // attacker-chosen file to the password comparison. A failed open is
    // "no secrets file" (authenticate.c:150-158), checked before strict modes.
    let contents = crate::daemon::operator_file::read_to_string(secrets_path)
        .map_err(|_| SecretRefusal::NoSecretsFile)?;

    // upstream: authenticate.c:162-177 - a strict-modes violation
    // (other-accessible secrets, or non-root ownership when running as root)
    // sets `ok = 0` and returns "ignoring secrets file".
    if module.strict_modes
        && let Err(error) = check_secrets_file_permissions(secrets_path)
    {
        // upstream: authenticate.c:162-172 - the rule that failed is logged
        // with rprintf(FLOG) as is; an fstat() failure with rsyserr().
        if let Some(log) = log_sink {
            let text = match error.raw_os_error() {
                Some(_) => logging::rsyserr_io(
                    "rsync",
                    "Receiver",
                    format_args!("fstat({})", secrets_path.display()),
                    &error,
                ),
                None => error.to_string(),
            };
            log_message(log, &rsync_info!(text).with_role(Role::Daemon));
        }
        return Err(SecretRefusal::IgnoringSecretsFile);
    }

    // upstream: authenticate.c:179-183 - a name starting with `#` could only
    // match a comment line.
    if username.starts_with('#') {
        return Err(SecretRefusal::InvalidUsername);
    }

    // upstream: authenticate.c:186 - the reason until a key-matching line is
    // found.
    let mut refusal = SecretRefusal::SecretNotFound;

    // upstream: authenticate.c:134 `while ((user || group) && ...)` - each key
    // is retired once it mismatches, so scanning stops when neither a user nor
    // a group line can still match.
    let mut user_active = true;
    let mut group_active = group.is_some();

    for raw_line in contents.lines() {
        if !user_active && !group_active {
            break;
        }

        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // upstream: authenticate.c:138-145 - an `@`-prefixed key selects the
        // group pointer (skipping the `@`); every other key selects the user.
        let (active, expected, entry) = match line.strip_prefix('@') {
            Some(rest) => (&mut group_active, group, rest),
            None => (&mut user_active, Some(username), line),
        };

        if !*active {
            continue;
        }

        let Some((key, secret)) = entry.split_once(':') else {
            continue;
        };
        if Some(key) != expected {
            continue;
        }

        // upstream: authenticate.c:151-156 - the first key-matching line decides
        // the outcome; a digest match authenticates, a mismatch retires the key
        // (`*ptr = NULL`) so later duplicates cannot flip the denial.
        if verify_daemon_auth_response(secret.as_bytes(), challenge, response, digest) {
            return Ok(());
        }
        refusal = SecretRefusal::PasswordMismatch;
        *active = false;
    }

    Err(refusal)
}

/// Checks that a secrets file has appropriately restrictive permissions.
///
/// Delegates to `platform::secrets::check_secrets_file_permissions()`.
///
/// upstream: authenticate.c - permission checks for secrets files.
fn check_secrets_file_permissions(path: &Path) -> io::Result<()> {
    platform::secrets::check_secrets_file_permissions(&crate::posix_path::resolve_daemon_path(
        path,
    )?)
}
