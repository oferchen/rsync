// Resolution of daemon module directives that depend on the selected module:
// the `charset =` iconv converter and the `incoming`/`outgoing chmod` specs.
/// Resolves the daemon module's `charset =` directive into a
/// [`FilenameConverter`] that mirrors upstream rsync's iconv setup.
///
/// Upstream `clientserver.c:rsync_module()` (lines 759-764) sets `iconv_opt = lp_charset(i)` and
/// calls `setup_iconv()` whenever the value is non-empty. `setup_iconv()`
/// (`rsync.c:88-148`) then opens two iconv handles:
///
/// - `ic_send = iconv_open(UTF8, charset)` - convert local-charset bytes to
///   UTF-8 wire bytes when sending file lists.
/// - `ic_recv = iconv_open(charset, UTF8)` - convert UTF-8 wire bytes back
///   to the local charset when receiving file lists.
///
/// When the directive includes a comma (`charset = LOCAL,REMOTE`), this uses
/// the segment after the comma, as upstream's `am_server` branch does
/// (`rsync.c:118-123`). When no comma is present, the
/// whole value is the charset. The literal value `.` and the empty string
/// both resolve to the locale default per `rsync.c:125-126`.
///
/// Our [`FilenameConverter`] models the same direction pair: `local_to_remote`
/// matches `ic_send` (local -> wire UTF-8), and `remote_to_local` matches
/// `ic_recv` (wire UTF-8 -> local). Therefore a daemon-side converter is
/// built with the daemon's local charset on the local side and the literal
/// `"UTF-8"` on the remote (wire) side.
///
/// Returns `Ok(None)` when the directive is absent or empty.
///
/// # Errors
///
/// Returns upstream's `iconv_open("UTF-8", "<charset>") failed` line when the
/// charset cannot be opened (`rsync.c:131-135`). The caller must end the
/// session: a client that sent `--iconv` numbers its files in unsorted order
/// (options.c:2232-2236), so serving it without a converter stores contents
/// under other files' names.
///
/// # Upstream Reference
///
/// - `clientserver.c:759-764` - `iconv_opt = lp_charset(i); setup_iconv();`
/// - `rsync.c:88-148` - `setup_iconv()` opens `ic_send` and `ic_recv`.
/// - `daemon-parm.txt:21` - `charset` module parameter.
fn resolve_module_charset_converter(
    charset: Option<&str>,
) -> Result<Option<FilenameConverter>, String> {
    let raw = charset.unwrap_or_default().trim();
    if raw.is_empty() {
        return Ok(None);
    }

    // upstream: rsync.c:118-123 - on the server side, the segment after the
    // comma is the effective local charset; the segment before the comma
    // describes the peer's local charset and is irrelevant to the daemon.
    let local_part = match raw.split_once(',') {
        Some((_, remote)) => remote.trim(),
        None => raw,
    };

    // upstream: rsync.c:125-126 - empty or "." means "use locale default".
    // Our converter treats UTF-8 as the locale default, matching
    // `converter_from_locale`.
    if local_part.is_empty() || local_part == "." {
        return Ok(Some(FilenameConverter::identity()));
    }

    FilenameConverter::new(local_part, "UTF-8")
        .map(Some)
        .map_err(|_| format!(r#"iconv_open("UTF-8", "{local_part}") failed"#))
}

/// Long options that take a value, which a client may send as the next arg.
///
/// upstream: options.c:639-879 `long_options[]`, the `POPT_ARG_STRING` and
/// `POPT_ARG_INT` rows.
const VALUE_OPTIONS: &[&str] = &[
    "address",
    "backup-dir",
    "block-size",
    "bwlimit",
    "cc",
    "checksum-choice",
    "checksum-seed",
    "chmod",
    "chown",
    "compare-dest",
    "compress-choice",
    "compress-level",
    "compress-threads",
    "config",
    "confine-root",
    "contimeout",
    "copy-as",
    "copy-dest",
    "debug",
    "dparam",
    "early-input",
    "exclude",
    "exclude-from",
    "files-from",
    "filter",
    "groupmap",
    "iconv",
    "include",
    "include-from",
    "info",
    "link-dest",
    "log-file",
    "log-file-format",
    "log-format",
    "max-alloc",
    "max-delete",
    "max-size",
    "min-size",
    "modify-window",
    "nice",
    "only-write-batch",
    "out-format",
    "outbuf",
    "partial-dir",
    "password-file",
    "port",
    "protocol",
    "read-batch",
    "remote-option",
    "rsh",
    "rsync-path",
    "skip-compress",
    "sockopts",
    "stderr",
    "stop-after",
    "stop-at",
    "suffix",
    "temp-dir",
    "time-limit",
    "timeout",
    "usermap",
    "write-batch",
    "zc",
    "zl",
    "zt",
];

/// Short options that take a value: the rest of their bundle, or the next arg.
///
/// upstream: options.c:639-879 `long_options[]`, the same rows' short names.
const SHORT_VALUE_OPTIONS: &[char] = &['@', 'B', 'M', 'T', 'e', 'f'];

/// Reports whether a bundle of short options leaves its value to the next arg.
fn bundle_takes_next_arg(bundle: &str) -> bool {
    bundle
        .split_once(SHORT_VALUE_OPTIONS)
        .is_some_and(|(_, value)| value.is_empty())
}

/// Reports whether the client asked for filename conversion: the last of
/// `--iconv` and `--no-iconv` in its option args wins.
///
/// upstream: options.c:843-844 and :1831-1835 - `--iconv=SPEC` stores
/// `iconv_opt` and `--no-iconv` clears it; clientserver.c:1280 tests the result.
///
/// The value of another option is never read as an option, even when it looks
/// like one (`--backup-dir --no-iconv`). `--` and the `.` before the paths end
/// the options.
fn client_requests_iconv(client_args: &[String]) -> bool {
    let mut requested = false;
    let mut args = client_args
        .iter()
        .take_while(|arg| *arg != "--" && *arg != ".");
    while let Some(arg) = args.next() {
        let Some(option) = arg.strip_prefix("--") else {
            if arg.strip_prefix('-').is_some_and(bundle_takes_next_arg) {
                args.next();
            }
            continue;
        };
        let (name, joined) = match option.split_once('=') {
            Some((name, _)) => (name, true),
            None => (option, false),
        };
        match name {
            "iconv" => requested = true,
            // upstream: popt refuses a value here (POPT_ARG_NONE).
            "no-iconv" if !joined => requested = false,
            _ => {}
        }
        if !joined && VALUE_OPTIONS.contains(&name) {
            args.next();
        }
    }
    requested
}

/// Parses the daemon chmod directive for the direction this session uses.
///
/// Returns the upstream log line when the spec does not parse; the caller logs
/// it and serves the session with no daemon chmod.
///
/// # Upstream Reference
///
/// - `chmod.c:parse_chmod()` - canonical chmod-spec grammar
/// - `clientserver.c:1291-1304` - the sender reads only `outgoing chmod`, the
///   receiver only `incoming chmod`; a bad spec logs `Invalid "<dir>ing chmod"
///   directive: <spec>` and `start_server()` still runs
fn daemon_chmod_for_session(
    module: &ModuleRuntime,
    sender: bool,
) -> Result<Option<metadata::ChmodModifiers>, String> {
    let (directive, spec) = if sender {
        ("outgoing chmod", module.outgoing_chmod.as_deref())
    } else {
        ("incoming chmod", module.incoming_chmod.as_deref())
    };
    parse_one_chmod_spec(directive, spec).map_err(|_| {
        format!(
            "Invalid \"{directive}\" directive: {}",
            spec.unwrap_or_default()
        )
    })
}

fn parse_one_chmod_spec(
    directive: &'static str,
    spec: Option<&str>,
) -> Result<Option<metadata::ChmodModifiers>, String> {
    match spec {
        Some(text) => metadata::ChmodModifiers::parse(text)
            .map(Some)
            .map_err(|err| format!("invalid '{directive}' directive '{text}': {err}")),
        None => Ok(None),
    }
}
