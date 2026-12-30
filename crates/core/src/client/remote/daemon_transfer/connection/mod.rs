//! Daemon connection establishment and authentication.
//!
//! Handles the rsync daemon handshake protocol: greeting exchange, module
//! selection, MOTD output, authentication (AUTHREQD), and early-input
//! forwarding. Mirrors upstream `clientserver.c:start_inband_exchange()`.

use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

use protocol::ProtocolVersion;
use protocol::nstr::{trace_daemon_auth_negotiated, trace_daemon_greeting_auth_list};
use protocol::{
    EARLY_INPUT_CMD, EARLY_INPUT_MAX_SIZE, advertised_digests_in_greeting, missing_greeting_token,
};

use crate::auth::{compute_daemon_auth_response, negotiate_client_daemon_digest};

use super::super::super::error::{
    ClientError, daemon_auth_negotiation_error, daemon_error, socket_error,
};
#[cfg(feature = "quic")]
use super::super::super::module_list::Transport;
use super::super::super::module_list::{DaemonAddress, load_daemon_password};
use super::super::super::{CLIENT_SERVER_PROTOCOL_EXIT_CODE, PROTOCOL_INCOMPATIBLE_EXIT_CODE};
use crate::client::error::invalid_argument_error;
use crate::client::remote::hostspec::{double_colon_split, operand_bytes};

/// Parsed daemon transfer request containing connection and path details.
#[derive(Clone, Debug)]
pub(crate) struct DaemonTransferRequest {
    pub(crate) address: DaemonAddress,
    pub(crate) module: String,
    /// The requested path within the module, carried as an `OsString` so a
    /// non-UTF-8 operand byte (e.g. a 0xFF in a filename) survives verbatim to
    /// the secluded-args wire. upstream carries daemon operand paths as raw
    /// `char*` end-to-end (clientserver.c).
    pub(crate) path: OsString,
    pub(crate) username: Option<String>,
    /// The paths of every later source of a pull, each with its hostspec
    /// stripped, in operand order.
    ///
    /// upstream: main.c:1796-1798 keeps `remote_argv[i] = arg` for each one
    /// and clientserver.c:388-426 sends them all after the first operand.
    pub(crate) extra_paths: Vec<OsString>,
}

impl DaemonTransferRequest {
    /// Parses an rsync:// URL into a transfer request.
    ///
    /// Format: `rsync://[user@]host[:port]/module/path`. `default_port` applies
    /// when the authority names no port; see `ModuleListRequest::default_port`.
    pub(crate) fn parse_rsync_url(url: &OsStr, default_port: u16) -> Result<Self, ClientError> {
        // The scheme is ASCII, so detect it on the lossy view; the operand's
        // path bytes are preserved by slicing the raw `OsStr` past the prefix
        // rather than routing them through the lossy `String`.
        let lossy = url.to_string_lossy();
        // upstream: options.c:3890 matches URL_PREFIX with strncasecmp().
        let scheme = lossy.get(.."rsync://".len());
        if !scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("rsync://")) {
            return Err(invalid_argument_error(
                &format!("not an rsync:// URL: {lossy}"),
                1,
            ));
        }
        let rest = os_str_drop_prefix(url, "rsync://".len());
        Self::from_url_authority(&rest, &lossy, "rsync", default_port)
    }

    /// Parses a quic:// URL into a transfer request, tagging the address with
    /// the QUIC transport (oc extension, `quic` feature only).
    ///
    /// Format: `quic://[user@]host[:port]/module/path`. The grammar is
    /// identical to `rsync://`; only the selected transport differs (QUIC-8b).
    #[cfg(feature = "quic")]
    pub(crate) fn parse_quic_url(url: &OsStr, default_port: u16) -> Result<Self, ClientError> {
        let lossy = url.to_string_lossy();
        if !super::super::is_quic_url(&lossy) {
            return Err(invalid_argument_error(
                &format!("not a quic:// URL: {lossy}"),
                1,
            ));
        }
        let rest = os_str_drop_prefix(url, "quic://".len());
        Ok(
            Self::from_url_authority(&rest, &lossy, "quic", default_port)?
                .with_transport(Transport::Quic),
        )
    }

    /// Parses the shared daemon-URL body (`[user@]host[:port]/module/path`)
    /// after the scheme prefix has been stripped. `scheme` names the origin
    /// scheme for the "must specify a module" diagnostic.
    fn from_url_authority(
        rest: &OsStr,
        url: &str,
        scheme: &str,
        default_port: u16,
    ) -> Result<Self, ClientError> {
        use super::super::super::module_list::parse_host_port;

        // `[user@]host[:port]` is the ASCII structural head; the `module[/path]`
        // tail keeps its raw bytes so a non-UTF-8 path survives to the wire.
        let (host_port, module_path) = split_operand_head(rest, b"/")
            .unwrap_or_else(|| (rest.to_string_lossy().into_owned(), OsString::new()));

        let target = parse_host_port(&host_port, default_port)?;

        let (module, path) = split_module_path(&module_path);

        if module.is_empty() {
            return Err(invalid_argument_error(
                &format!("{scheme}:// URL must specify a module: {url}"),
                1,
            ));
        }

        Ok(Self {
            address: target.address,
            module,
            path,
            username: target.username,
            extra_paths: Vec::new(),
        })
    }

    /// Returns this request with its daemon address re-tagged to the given
    /// transport, used by the `--quic` modifier to upgrade a `rsync://` /
    /// `host::` target to QUIC (QUIC-8c).
    #[cfg(feature = "quic")]
    #[must_use]
    pub(crate) fn with_transport(mut self, transport: Transport) -> Self {
        self.address = self.address.with_transport(transport);
        self
    }

    /// Parses a double-colon daemon operand into a transfer request.
    ///
    /// Format: `[user@]host::module[/path]`. `default_port` applies when the
    /// host names no port; see `ModuleListRequest::default_port`.
    ///
    /// upstream: `options.c:3885` `check_for_hostspec()` - `host::module` is
    /// equivalent to `rsync://host/module`.
    pub(crate) fn parse_double_colon(
        operand: &OsStr,
        default_port: u16,
    ) -> Result<Self, ClientError> {
        use super::super::super::module_list::parse_host_port;

        // upstream: options.c:3905 - the host ends where `parse_hostspec()`
        // stops, which skips the `[...]` of an IPv6 literal, so the `::` inside
        // `[::1]::mod` is not the separator. The `module[/path]` tail keeps its
        // raw bytes so a non-UTF-8 path survives to the wire.
        let (host_end, path_start) = double_colon_split(operand).ok_or_else(|| {
            invalid_argument_error(
                &format!("not a daemon operand: {}", operand.to_string_lossy()),
                1,
            )
        })?;
        let host_part = String::from_utf8_lossy(&operand_bytes(operand)[..host_end]);
        let target = parse_host_port(&host_part, default_port)?;
        let module_path = os_str_drop_prefix(operand, path_start);

        let (module, path) = split_module_path(&module_path);

        Ok(Self {
            address: target.address,
            module,
            path,
            username: target.username,
            extra_paths: Vec::new(),
        })
    }
}

/// Drops the first `n` bytes (a confirmed ASCII scheme prefix, or a hostspec
/// ending in `::`) from an operand, preserving the remaining raw bytes.
///
/// Because the prefix ends in ASCII, `n` lands on a character boundary on every
/// target; the tail keeps its verbatim filesystem bytes on Unix (a non-UTF-8
/// operand byte survives) and its exact WTF-8 on other targets, whose operands
/// originate from Unicode argv.
fn os_str_drop_prefix(operand: &OsStr, n: usize) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        OsString::from_vec(operand.as_bytes()[n..].to_vec())
    }
    #[cfg(not(unix))]
    {
        OsString::from(operand.to_string_lossy()[n..].to_owned())
    }
}

/// Splits an operand at the first occurrence of the ASCII delimiter `delim`,
/// returning the head as a lossy `String` and the tail as a byte-preserving
/// `OsString`.
///
/// The head (`[user@]host[:port]`) is ASCII by the daemon-operand grammar and
/// feeds `parse_host_port` (a `&str` API). The tail (`module[/path]`) may hold
/// a non-UTF-8 filename that rsync carries as raw `char*`; keeping it as raw
/// bytes lets a byte such as 0xFF reach the secluded-args wire verbatim.
/// `delim` is ASCII, so a byte-level search never lands inside a multibyte (or
/// WTF-8) sequence. Returns `None` when the delimiter is absent.
fn split_operand_head(operand: &OsStr, delim: &[u8]) -> Option<(String, OsString)> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = operand.as_bytes();
        let pos = bytes.windows(delim.len()).position(|w| w == delim)?;
        let head = String::from_utf8_lossy(&bytes[..pos]).into_owned();
        let tail = OsString::from_vec(bytes[pos + delim.len()..].to_vec());
        Some((head, tail))
    }
    #[cfg(not(unix))]
    {
        // `delim` is ASCII and non-Unix operands come from Unicode argv, so the
        // lossy view round-trips exactly.
        let lossy = operand.to_string_lossy();
        let delim_str = std::str::from_utf8(delim).expect("split delimiter is ASCII");
        let pos = lossy.find(delim_str)?;
        let head = lossy[..pos].to_owned();
        let tail = OsString::from(lossy[pos + delim_str.len()..].to_owned());
        Some((head, tail))
    }
}

/// Splits a `module[/path]` operand tail at the first `/`.
///
/// The module name comes back as a lossy `String` - daemon module names are
/// ASCII per the config grammar and the module travels as a text handshake
/// line - while the path keeps its raw bytes so a non-UTF-8 filename survives
/// to the wire. A tail with no `/` is all module and an empty path.
fn split_module_path(module_path: &OsStr) -> (String, OsString) {
    split_operand_head(module_path, b"/")
        .unwrap_or_else(|| (module_path.to_string_lossy().into_owned(), OsString::new()))
}

/// Parses the protocol version from an `@RSYNCD` greeting line.
///
/// Format: `@RSYNCD: XX.Y [digest_list]`
///
/// upstream: `clientserver.c:236` `exchange_protocols()` -
/// `sscanf(buf, "@RSYNCD: %d.%d", ...)`
fn parse_protocol_from_greeting(greeting: &str) -> Result<u32, ClientError> {
    let rest = greeting.get(9..).ok_or_else(|| {
        daemon_error(
            format!("malformed greeting: {greeting}"),
            CLIENT_SERVER_PROTOCOL_EXIT_CODE,
        )
    })?;

    let version_str = rest
        .split(|c: char| c == '.' || c.is_whitespace())
        .next()
        .ok_or_else(|| {
            daemon_error(
                format!("no version in greeting: {greeting}"),
                CLIENT_SERVER_PROTOCOL_EXIT_CODE,
            )
        })?;

    let version_num: u32 = version_str.parse().map_err(|_| {
        daemon_error(
            format!("invalid version number in greeting: {greeting}"),
            CLIENT_SERVER_PROTOCOL_EXIT_CODE,
        )
    })?;

    // upstream: clientserver.c:236 exchange_protocols() only parses the number.
    // The [MIN, MAX] window is applied after `@RSYNCD: OK`, in
    // `perform_daemon_handshake`, where upstream's setup_protocol() checks it.
    Ok(version_num)
}

/// Resolves the username the client sends in its `@RSYNCD` auth response.
///
/// Two upstream stages, in order:
///
/// ```c
/// /* clientserver.c:316-319, start_inband_exchange() */
/// if (!user)
///     user = getenv("USER");
/// if (!user)
///     user = getenv("LOGNAME");
/// /* authenticate.c:542-543, auth_client() */
/// if (!user || !*user)
///     user = "nobody";
/// ```
///
/// Three details are load-bearing and were each wrong before:
///
/// * the second variable is `LOGNAME`, not `USERNAME` - `USERNAME` is a Windows
///   convention upstream never consults, so a peer that sets only `USERNAME`
///   must still authenticate as `nobody`;
/// * the final fallback is `nobody`, not `rsync`;
/// * the env chain stops at the first variable that is **set**, even when its
///   value is empty. `USER=""` with `LOGNAME=bob` therefore yields `nobody`,
///   not `bob` - `getenv` returns a non-NULL empty string, so `if (!user)`
///   is false and only `auth_client`'s `!*user` catches it. `env::var` mirrors
///   this exactly: `Ok("")` when set-empty, `Err` only when absent.
///
/// An explicitly requested username (`rsync://user@host/mod`) skips the
/// environment entirely, and an explicitly empty one still degrades to
/// `nobody`, because upstream applies the emptiness check inside `auth_client`
/// regardless of where the name came from.
fn daemon_auth_username(requested: Option<&str>) -> String {
    resolve_auth_username(
        requested,
        std::env::var("USER").ok().as_deref(),
        std::env::var("LOGNAME").ok().as_deref(),
    )
}

/// The decision half of [`daemon_auth_username`], with the environment passed
/// in so it is testable without mutating process-global state.
pub(crate) fn resolve_auth_username(
    requested: Option<&str>,
    user_env: Option<&str>,
    logname_env: Option<&str>,
) -> String {
    let resolved = requested.or(user_env).or(logname_env);
    match resolved {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "nobody".to_owned(),
    }
}

/// Echoes a daemon `@ERROR` line to stderr and constructs the matching
/// client error.
///
/// Mirrors upstream `clientserver.c:463` - `rprintf(FERROR, "%s\n", line)` -
/// which prints the raw `@ERROR` line verbatim to stderr before returning
/// the fatal error to the caller. External tools (and the upstream
/// testsuite/tests/daemon/daemon-chroot-acl.py GHSA-rjfm-3w2m-jf4f regression
/// among them) match on the `@ERROR` prefix in the client's stderr to
/// confirm the daemon's deny path fired; suppressing the verbatim echo
/// makes those checks fail-OPEN even though the daemon correctly denied
/// the connection.
///
/// The payload is also threaded into a structured `ClientError` so the
/// existing diagnostic envelope (exit code, role, source location) is
/// preserved.
#[cold]
fn handle_daemon_at_error(line: &str) -> ClientError {
    eprintln!("{line}");
    daemon_error(
        line.strip_prefix("@ERROR: ").unwrap_or(line),
        CLIENT_SERVER_PROTOCOL_EXIT_CODE,
    )
}

/// Performs the rsync daemon handshake protocol.
///
/// Follows upstream `clientserver.c:start_inband_exchange()`:
/// 1. Read daemon greeting (`@RSYNCD: XX.Y`)
/// 2. Send client greeting (`@RSYNCD: XX.Y`)
/// 3. Send early input, if any, then the module name
/// 4. Read response lines (MOTD, `@RSYNCD: OK` / `@RSYNCD: AUTHREQD` / `@ERROR`)
///
/// Returns the negotiated protocol version.
///
/// When `output_motd` is true, MOTD lines are printed to stdout, mirroring
/// upstream rsync's `output_motd` global variable.
///
/// Deviation from upstream: `exchange_protocols()` writes the client greeting
/// before reading the daemon's (clientserver.c:197, 230); this reads first.
/// Upstream exits 0 on `@RSYNCD: EXIT` (clientserver.c:454-460); this returns
/// an error.
pub(crate) fn perform_daemon_handshake<R: std::io::Read, W: Write>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    request: &DaemonTransferRequest,
    output_motd: bool,
    early_input: Option<&Path>,
    protocol_override: Option<ProtocolVersion>,
    password_override: Option<&[u8]>,
) -> Result<ProtocolVersion, ClientError> {
    let mut greeting = String::new();
    reader.read_line(&mut greeting).map_err(|e| {
        socket_error(
            "read daemon greeting from",
            request.address.socket_addr_display(),
            e,
        )
    })?;

    if !greeting.starts_with("@RSYNCD:") {
        return Err(daemon_error(
            format!("unexpected daemon greeting: {greeting}"),
            CLIENT_SERVER_PROTOCOL_EXIT_CODE,
        ));
    }

    // upstream: clientserver.c:236 exchange_protocols() - sscanf(buf, "@RSYNCD: %d.%d", ...)
    let remote_raw = parse_protocol_from_greeting(&greeting)?;

    // upstream: clientserver.c:244-267 (exchange_protocols, am_client == 1) - a
    // server greeting that omits the subprotocol value (protocol >= 30) or the
    // digest name list (protocol > 31) is fatal. Upstream prints
    // `rsync: the server omitted the <token>: <buf>` to stderr and aborts with
    // RERR_STARTCLIENT. The shared gate mirrors the daemon's `am_client == 0`
    // check so both roles enforce identical thresholds.
    if let Some(missing) = missing_greeting_token(&greeting) {
        return Err(daemon_error(
            format!(
                "the server omitted the {}: {}",
                missing.description(),
                greeting.trim_end_matches(['\r', '\n'])
            ),
            CLIENT_SERVER_PROTOCOL_EXIT_CODE,
        ));
    }

    // upstream: clientserver.c:255-260 - `daemon_auth_choices` is whatever
    // follows the first space past the `"@RSYNCD: "` head, empty string
    // included. The shared helper owns that rule so the presence gate above and
    // this list can never disagree.
    let advertised_digests = advertised_digests_in_greeting(&greeting);

    // upstream: compat.c:880-881 - `am_client && DEBUG_GTE(NSTR, 2)` emits
    // "Client auth list (on client): <list>" with the client's OWN default
    // list (compat.c:876). Deviation from upstream: this echoes the list the
    // server advertised instead.
    if let Some(list) = advertised_digests.names() {
        trace_daemon_greeting_auth_list(list);
    }

    // upstream: compat.c:869-878 output_daemon_greeting() - the greeting
    // carries our supported auth digests.
    let our_version = protocol_override.unwrap_or(ProtocolVersion::NEWEST);
    let client_version = format!(
        "@RSYNCD: {}.0 sha512 sha256 sha1 md5 md4\n",
        our_version.as_u8()
    );
    writer.write_all(client_version.as_bytes()).map_err(|e| {
        socket_error(
            "send client version to",
            request.address.socket_addr_display(),
            e,
        )
    })?;
    writer
        .flush()
        .map_err(|e| socket_error("flush to", request.address.socket_addr_display(), e))?;

    // upstream: clientserver.c:326-376 - sends `#early_input=<len>\n` followed by
    // the raw file contents before the module name.
    if let Some(path) = early_input {
        send_early_input(writer, path, request)?;
    }

    // upstream: clientserver.c:433 - module name is sent BEFORE waiting for @RSYNCD: OK
    let module_request = format!("{}\n", request.module);
    writer.write_all(module_request.as_bytes()).map_err(|e| {
        socket_error(
            "send module request to",
            request.address.socket_addr_display(),
            e,
        )
    })?;
    writer
        .flush()
        .map_err(|e| socket_error("flush to", request.address.socket_addr_display(), e))?;

    // upstream: clientserver.c:439-474 - loop until @RSYNCD: OK, @ERROR, or
    // @RSYNCD: EXIT. Other lines are MOTD output.
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).map_err(|e| {
            socket_error(
                "read response from",
                request.address.socket_addr_display(),
                e,
            )
        })?;

        // upstream: clientserver.c:440-444 - `read_line_old()` returns 0 (false)
        // when the daemon closes the control socket without a proper terminator,
        // and rsync fails with "didn't get server startup line". A 0-byte read is
        // EOF: without this guard `trim()` yields an empty string that matches no
        // branch below, so the loop would spin forever printing blank MOTD lines.
        if bytes == 0 {
            return Err(daemon_error(
                "connection unexpectedly closed by daemon: didn't get server startup line",
                CLIENT_SERVER_PROTOCOL_EXIT_CODE,
            ));
        }

        let trimmed = line.trim();

        if let Some(challenge) = trimmed.strip_prefix("@RSYNCD: AUTHREQD ") {
            let secret = password_override
                .map(<[u8]>::to_vec)
                .or_else(load_daemon_password)
                .ok_or_else(|| {
                    daemon_error(
                        "daemon requires authentication but no password source available \
                         (use --password-command, --password-file, or RSYNC_PASSWORD)",
                        CLIENT_SERVER_PROTOCOL_EXIT_CODE,
                    )
                })?;

            let username = daemon_auth_username(request.username.as_deref());

            // upstream: authenticate.c:544 `auth_client()` negotiates only
            // after the daemon asked for credentials. An absent list falls back
            // to the protocol-keyed default (compat.c:893-898); a list that
            // names nothing we implement - the empty list included - aborts
            // with RERR_UNSUPPORTED rather than falling back (compat.c:389-411
            // recv_negotiate_str()).
            // compat.c:896 keys the default on protocol_version, which
            // exchange_protocols() has already lowered to MIN(ours, peer).
            let session_protocol = our_version
                .as_u8()
                .min(u8::try_from(remote_raw).unwrap_or(u8::MAX));
            let digest = negotiate_client_daemon_digest(advertised_digests, session_protocol)
                .map_err(|_| {
                    daemon_auth_negotiation_error(advertised_digests.names().unwrap_or_default())
                })?;

            // upstream: compat.c:902-905 - `DEBUG_GTE(NSTR, 1)` emits
            // "Client negotiated auth: <name>" after the strongest mutual
            // digest is selected.
            trace_daemon_auth_negotiated(digest.name());

            // Send auth credentials via the writer (not through BufReader).
            let digest_response = compute_daemon_auth_response(&secret, challenge, digest);
            let auth_line = format!("{username} {digest_response}\n");
            writer.write_all(auth_line.as_bytes()).map_err(|e| {
                socket_error(
                    "send auth credentials to",
                    request.address.socket_addr_display(),
                    e,
                )
            })?;
            writer
                .flush()
                .map_err(|e| socket_error("flush to", request.address.socket_addr_display(), e))?;

            continue;
        }

        if trimmed == "@RSYNCD: OK" {
            break;
        }

        if trimmed == "@RSYNCD: EXIT" {
            return Err(daemon_error(
                "daemon closed connection",
                CLIENT_SERVER_PROTOCOL_EXIT_CODE,
            ));
        }

        if trimmed.starts_with("@ERROR") {
            return Err(handle_daemon_at_error(trimmed));
        }

        // upstream: clientserver.c:472-473 rprintf(FINFO, "%s\n", line) - MOTD
        // output, dropped under --quiet by log.c:613-614.
        if output_motd && !logging::finfo_suppressed() {
            println!("{trimmed}");
        }
    }

    // upstream: compat.c:627-631 setup_protocol() - only now, after
    // `@RSYNCD: OK`, is a daemon outside [MIN_PROTOCOL_VERSION,
    // MAX_PROTOCOL_VERSION] refused, with the shell-clean text and
    // RERR_PROTOCOL. One above ours but within MAX (40, rsync.h:152) clamps to
    // NEWEST, as clientserver.c:269-270 keeps our version. The floor is 28, not
    // MIN_PROTOCOL_VERSION (20): see the deviation note in protocol's
    // `version` module.
    let remote_protocol = ProtocolVersion::from_peer_advertisement(remote_raw)
        .map_err(|e| daemon_error(e.to_string(), PROTOCOL_INCOMPATIBLE_EXIT_CODE))?;

    // upstream: clientserver.c:269-282 exchange_protocols() - negotiate to the
    // minimum of our and the daemon's version (sub-protocols are 0 in releases).
    let negotiated = if our_version.as_u8() < remote_protocol.as_u8() {
        our_version
    } else {
        remote_protocol
    };

    Ok(negotiated)
}

/// Reads the file of `--early-input`.
///
/// A file longer than [`EARLY_INPUT_MAX_SIZE`] is refused, as is one that ends
/// before the length it had when it was opened: the daemon's `early exec`
/// program must not work with a part of it.
///
/// The path is operator-supplied and may transit attacker-writable parents, so
/// it is opened through `operator_file`.
///
/// upstream: clientserver.c `start_inband_exchange()`
pub(crate) fn read_early_input_file(path: &Path) -> Result<Vec<u8>, ClientError> {
    let open_error = |error: io::Error| {
        early_input_errno(format_args!("failed to open {}", path.display()), &error)
    };
    let file = crate::client::remote::operator_file::open_read(path).map_err(open_error)?;
    let size = file.metadata().map_err(open_error)?.len();
    if size > EARLY_INPUT_MAX_SIZE as u64 {
        return Err(early_input_error(format!(
            "{} is > {EARLY_INPUT_MAX_SIZE} bytes.",
            path.display()
        )));
    }
    read_early_input(file, size, path)
}

/// Reads the `size` bytes of the file. An interrupted read goes on, as in
/// upstream's `fread_retry()`.
fn read_early_input(file: impl Read, size: u64, path: &Path) -> Result<Vec<u8>, ClientError> {
    let mut data = Vec::new();
    let read = file.take(size).read_to_end(&mut data).map_err(|error| {
        early_input_errno(
            format_args!("failed to read early-input file {}", path.display()),
            &error,
        )
    })?;
    if (read as u64) < size {
        return Err(early_input_error(format!(
            "Early EOF in {}",
            path.display()
        )));
    }
    Ok(data)
}

fn early_input_errno(what: std::fmt::Arguments<'_>, error: &io::Error) -> ClientError {
    early_input_error(format!("{what}: {}", logging::upstream_errno_text(error)))
}

fn early_input_error(text: String) -> ClientError {
    daemon_error(text, CLIENT_SERVER_PROTOCOL_EXIT_CODE)
}

/// Sends the early-input file to the daemon before the module name.
///
/// The data is sent as `#early_input=<len>\n` followed by the raw file bytes.
/// The daemon receives this before the module name (clientserver.c:1639-1645)
/// and writes it to the `early exec` command's stdin (clientserver.c:1040,
/// 668-669).
///
/// upstream: clientserver.c:326-376 - `start_inband_exchange()` sends the early
/// input after `exchange_protocols()` and before the module name.
fn send_early_input<W: Write>(
    writer: &mut W,
    path: &Path,
    request: &DaemonTransferRequest,
) -> Result<(), ClientError> {
    let data = read_early_input_file(path)?;

    if data.is_empty() {
        return Ok(());
    }

    let header = format!("{EARLY_INPUT_CMD}{}\n", data.len());
    writer.write_all(header.as_bytes()).map_err(|e| {
        socket_error(
            "send early-input header to",
            request.address.socket_addr_display(),
            e,
        )
    })?;

    writer.write_all(&data).map_err(|e| {
        socket_error(
            "send early-input data to",
            request.address.socket_addr_display(),
            e,
        )
    })?;

    Ok(())
}

#[cfg(test)]
mod tests;
