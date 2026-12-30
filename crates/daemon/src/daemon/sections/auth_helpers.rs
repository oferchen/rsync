fn log_connection(log: &SharedLogSink, host: &str, peer: &PeerAddress) {
    let text = format!("connect from {host} ({peer})");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

/// Resolves the peer's host name as `client_name()` does, logging why a lookup
/// fell back to `UNKNOWN`.
///
/// upstream: clientname.c:102-158 `client_name()` - every failure is an FLOG
/// line written before the `connect from` line that names the host.
fn lookup_peer_host(peer_ip: IpAddr, log: Option<&SharedLogSink>) -> Option<String> {
    match resolve_peer_hostname(peer_ip) {
        Ok(name) => Some(name),
        Err(failure) => {
            if let Some(log) = log {
                log_name_lookup_failure(log, &failure);
            }
            None
        }
    }
}

/// [`lookup_peer_host`] for a remote-shell peer, whose string may name no
/// address: a non-IP stdin, or an environment value `valid_ipaddr()` accepted
/// but `getaddrinfo` cannot read.
///
/// upstream: clientname.c:118-125 - `client_name()` parses the string with
/// `AI_NUMERICHOST` and logs `malformed address %s: %s` when that fails.
fn lookup_remote_peer_host(peer: &PeerAddress, log: Option<&SharedLogSink>) -> Option<String> {
    match peer.ip() {
        Some(ip) => lookup_peer_host(ip, log),
        None => {
            if let (Some(log), Some(failure)) = (log, malformed_peer_address(peer.text())) {
                log_name_lookup_failure(log, &failure);
            }
            None
        }
    }
}

/// Logs that fd 0 has no peer to read.
///
/// upstream: clientname.c:79-81 - `rsyserr(FLOG, errno, "getpeername on fd%d
/// failed", fd)`; a remote-shell daemon's `f_in` is fd 0. The role is
/// who_am_i() before the server arguments are parsed.
fn log_getpeername_failure(log: &SharedLogSink, error: &io::Error) {
    let text = logging::rsyserr_io("rsync", "Receiver", "getpeername on fd0 failed", error);
    log_message(log, &rsync_info!(text).with_role(Role::Daemon));
}

/// Logs that the `motd file` opened and could not be read.
///
/// upstream: clientserver.c `exchange_protocols()` - `rsyserr(FLOG, read_errno,
/// "failed to read motd file %s", motd)`
fn log_motd_read_failure(log: &SharedLogSink, path: &Path, error: &io::Error) {
    let what = format!("failed to read motd file {}", path.display());
    let text = logging::rsyserr_io("rsync", "Receiver", what, error);
    log_message(log, &rsync_info!(text).with_role(Role::Daemon));
}

/// Logs a failed peer name lookup in upstream's words, if upstream logs it.
fn log_name_lookup_failure(log: &SharedLogSink, failure: &NameLookupFailure) {
    if let Some(line) = failure.log_line() {
        log_message(log, &rsync_info!(line).with_role(Role::Daemon));
    }
}

pub(crate) fn log_list_request(log: &SharedLogSink, host: &str, peer: &PeerAddress) {
    // upstream: clientserver.c:1652 - `module-list request from %s (%s)`
    let text = format!("module-list request from {host} ({peer})");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

pub(crate) fn log_module_request(
    log: &SharedLogSink,
    host: &str,
    peer_ip: impl std::fmt::Display,
    module: &str,
) {
    // upstream: clientserver.c:827 - `rsync allowed access on module %s from %s (%s)`
    let text = format!("rsync allowed access on module {module} from {host} ({peer_ip})");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

/// Logs a refusal by the module's `max connections` cap.
///
/// upstream: clientserver.c:837-838 - `rprintf(FLOG, "max connections (%d)
/// reached\n", lp_max_connections(i))`. `limit` is the configured number, so a
/// module disabled with a negative value keeps its minus sign.
pub(crate) fn log_module_limit(log: &SharedLogSink, limit: i32) {
    let message = rsync_info!(format!("max connections ({limit}) reached")).with_role(Role::Daemon);
    log_message(log, &message);
}

/// Logs a failure to open the module's lock file.
///
/// upstream: clientserver.c:833-834 - `rsyserr(FLOG, errno, "failed to open
/// lock file %s", lp_lock_file(i))`. The role is who_am_i() before the server
/// arguments are parsed.
fn log_module_lock_error(log: &SharedLogSink, lock_file: &Path, error: &io::Error) {
    let text = logging::rsyserr_io(
        "rsync",
        "Receiver",
        format_args!("failed to open lock file {}", lock_file.display()),
        error,
    );
    log_message(log, &rsync_info!(text).with_role(Role::Daemon));
}

/// The refusal text upstream builds once and delivers to BOTH the peer and the
/// daemon log.
///
/// upstream: `options.c:1522-1536` `create_refuse_error()` fills `err_buf` with
/// `"The server is configured to refuse --<longName>\n"`, and the post-`@RSYNCD:
/// OK` failure branch at `clientserver.c:1299` reaches `option_error()`
/// (`options.c:974-985`), which emits that same buffer via
/// `rprintf(FERROR, RSYNC_NAME ": %s", err_buf)`. A daemon's `FERROR` lands in
/// the log file, so upstream has ONE string serving as both the peer's `@ERROR`
/// payload and the logged line.
///
/// This is a single owner for exactly that reason: oc previously formatted the
/// peer's text and the log's text independently, and they drifted - the peer
/// saw upstream's wording while the log carried an oc-invented
/// `refusing option '...' for module '...'` line that no upstream site emits.
///
/// upstream: options.c:1522-1536 `create_refuse_error()` appends ` (-X)` when
/// the refused row has a short name, e.g. `--compress (-z)`.
pub(crate) fn refused_option_message(refused: &str) -> String {
    match refused.strip_prefix("--").and_then(refused_short_letter) {
        Some(letter) => format!("The server is configured to refuse {refused} (-{letter})"),
        None => format!("The server is configured to refuse {refused}"),
    }
}

/// Logs a refused option in upstream's words.
///
/// upstream: `options.c:982` - `rprintf(FERROR, RSYNC_NAME ": %s", err_buf)`.
/// The logged line therefore carries the `rsync: ` prefix `option_error()` adds
/// and nothing more: upstream names no module, host or peer here, because the
/// connection is already identified by the line's pid stamp and by the
/// preceding `rsync allowed access on module %s from %s (%s)`
/// (`clientserver.c:827`), which oc emits faithfully.
///
/// The log CODE is deliberately left as it was. Upstream routes this at
/// `FERROR` while oc records it at info level; both reach the daemon log file,
/// which is the observable this mirrors, and re-coding it would change oc's
/// message routing for a reason this change has not measured.
fn log_module_refused_option(log: &SharedLogSink, refused: &str) {
    let text = format!("rsync: {}", refused_option_message(refused));
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

/// Logs a failure to read the client's argument vector.
///
/// upstream: `io.c:1611-1612` - `read_args()` reports the refusal where it
/// happens, e.g. `rprintf(FERROR, "too many daemon arguments\n")`, and a
/// daemon's `FERROR` reaches the log file. oc sent that refusal to the peer and
/// logged nothing at all, so an operator watching the log could not see why a
/// connection was cut - the guard fired invisibly.
///
/// The text is the error's own and is emitted bare: unlike `option_error()`
/// (`options.c:982`) upstream adds no `rsync: ` prefix at this site.
fn log_client_args_failure(log: &SharedLogSink, error: &io::Error) {
    let message = rsync_info!(error.to_string()).with_role(Role::Daemon);
    log_message(log, &message);
}

pub(crate) fn log_module_auth_failure(
    log: &SharedLogSink,
    host: &str,
    peer_ip: impl std::fmt::Display,
    module: &str,
    suffix: &str,
) {
    // upstream: `auth failed on module %s from %s (%s)` is the common prefix;
    // what follows differs by refusal. authenticate.c:395 / :402 / :418 append
    // `: %s` before a username is known, and :524 appends ` for %s: %s` once it
    // is. `AuthDenial::log_suffix` picks between those shapes, so this layer
    // just concatenates - one owner for the prefix, one for the tail.
    let text = format!("auth failed on module {module} from {host} ({peer_ip}){suffix}");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

/// Logs why a module that sets `use pam` is refused.
///
/// upstream: rsync 3.5.3 authenticate.c `auth_server()`, built without PAM.
fn log_module_needs_pam(log: &SharedLogSink, module: &str) {
    let text = format!("use pam requires PAM support in module {module}");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

pub(crate) fn log_module_denied(
    log: &SharedLogSink,
    host: &str,
    peer_ip: impl std::fmt::Display,
    module: &str,
) {
    // upstream: clientserver.c:814 - `rsync denied on module %s from %s (%s)`
    let text = format!("rsync denied on module {module} from {host} ({peer_ip})");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}

pub(crate) fn log_unknown_module(
    log: &SharedLogSink,
    host: &str,
    peer_ip: impl std::fmt::Display,
    module: &str,
) {
    // upstream: clientserver.c:1665 - `unknown module '%s' tried from %s (%s)`
    let text = format!("unknown module '{module}' tried from {host} ({peer_ip})");
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log, &message);
}
