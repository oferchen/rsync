// Wire-level reading of the client argument list sent after `@RSYNCD: OK`,
// including the two-phase secluded-args protocol and backslash-unescaping.
/// Reverses `safe_arg()`'s backslash escaping of an option arg, in place.
///
/// Walks the string from left to right collapsing every `\X` sequence into
/// `X` (where `X` is any non-NUL character). A trailing lone backslash is
/// preserved verbatim, matching upstream's `if (*f == '\\' && f[1])` guard.
///
/// This is the receive-side counterpart to upstream's `options.c:safe_arg()`
/// client-side escaper. Under non-protect_args daemon mode, upstream rsync
/// 3.4.4 began calling this on every option arg in `read_args()` so that
/// shell metacharacters such as `*`, `?`, `;` round-trip through the wire
/// regardless of remote-shell behaviour.
///
/// # Upstream Reference
///
/// - `io.c:1313-1332` - `unbackslash_arg(char *s)` in rsync 3.4.4.
fn unbackslash_arg(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 1;
        }
        out.push(bytes[i]);
        i += 1;
    }
    // upstream: `unbackslash_arg` operates on a C string in place; we walk
    // the original UTF-8 bytes and only drop ASCII backslashes that precede
    // another byte, so the result remains valid UTF-8 whenever the input was.
    String::from_utf8(out)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

/// Merges secluded-args phase 1 (cmdline) and phase 2 (stdin) arg lists.
///
/// In secluded-args mode upstream rsync splits the daemon argv at the
/// `NULL` it injects at `options.c:2755`. Phase 1 (read from the cmdline,
/// `clientserver.c:395-407`) carries the args that precede that NULL:
/// `--server`, `--sender`, the compact flag string built by `argstr`
/// (`options.c:2629-2741`), and `--iconv=...` if any. Phase 2 (read from
/// stdin via `send_protected_args`, `rsync.c:283-320`) carries every arg
/// that follows, beginning with the synthetic `"rsync"` arg0
/// (`rsync.c:295`) and ending with the `.` separator plus the positional
/// paths.
///
/// Upstream feeds each phase through `parse_arguments()` in turn
/// (`clientserver.c:1079, 1085`) so the popt globals carry the union
/// forward. We do not maintain popt globals, so the equivalent is to
/// concatenate the two phases and re-run our single-pass option parser
/// on the result. Without the prepend, the daemon never sees the compact
/// flag string or `--sender` from phase 1, and the wildcard `--groupmap`
/// value never reaches the receiver alongside `-z` / `-r` / `-l`,
/// breaking the `daemon-groupmap-wild` test under secluded-args mode
/// (upstream issue #829).
///
/// The synthetic `"rsync"` arg0 from phase 2 is dropped before the merge
/// so the daemon's parser does not treat it as a positional path.
///
/// Words that phase 2 repeats are dropped from phase 1, see
/// [`first_list_end`].
///
/// # Upstream Reference
///
/// - `clientserver.c:1059-1086` - two-phase `read_args()` + `parse_arguments()`
/// - `options.c:2623-2755` - `server_options()` placement of `--server`,
///   `--sender`, `argstr`, and the secluded-args NULL split point
/// - `rsync.c:283-320` - `send_protected_args()` rewrites the NULL slot
///   with `"rsync"` and streams the rest as NUL-separated bytes
fn merge_secluded_args(mut phase1: Vec<String>, mut phase2: Vec<String>) -> Vec<String> {
    if phase2.first().is_some_and(|a| a == "rsync") {
        phase2.remove(0);
    }
    phase1.truncate(first_list_end(&phase1));
    let mut merged = Vec::with_capacity(phase1.len() + phase2.len());
    merged.extend(phase1);
    merged.extend(phase2);
    merged
}

/// Where the words begin that a client with `-s` sends in both phases.
///
/// Below protocol 30 phase 1 is the client's complete list, with the NULL
/// printed as `(null)`, and phase 2 repeats what follows the NULL
/// (clientserver.c:443-458). Upstream takes the paths from phase 2 only
/// (clientserver.c:1165-1170); a second `.` would name the whole module. The
/// first `.` ends the list where a client prints the NULL in another way.
fn first_list_end(phase1: &[String]) -> usize {
    let repeated = phase1.iter().position(|arg| arg == "(null)" || arg == ".");
    repeated.unwrap_or(phase1.len())
}

/// Applies [`unbackslash_arg`] to every option arg that precedes the `.`
/// CWD marker, mirroring upstream `io.c:1369-1392`'s split between option
/// and file args. File args after the dot are left verbatim because upstream
/// dispatches them through `glob_expand()` rather than `unbackslash_arg()`.
fn unescape_phase1_option_args(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut past_dot = false;
    for arg in args {
        if past_dot {
            out.push(arg);
        } else {
            let is_dot = arg == ".";
            out.push(unbackslash_arg(&arg));
            if is_dot {
                past_dot = true;
            }
        }
    }
    out
}

/// Reads client arguments sent after module approval.
///
/// After the daemon sends "@RSYNCD: OK", the client sends its command-line
/// arguments (e.g., "--server", "-r", "-a", "."). This mirrors upstream's
/// `read_args()` function in io.c:1310.
///
/// For protocol >= 30: arguments are null-byte terminated
/// For protocol < 30: arguments are newline terminated
/// An empty argument marks the end of the list.
///
/// The argument count is bounded by
/// [`protocol::secluded_args::MAX_DAEMON_ARGS`]. Upstream applies that ceiling
/// inside this same loop (`io.c:1502-1505`) under `if (mod_name && ...)`, and
/// every caller of this function is serving a module, so the bound is
/// unconditional here. Without it a client can make the daemon accumulate an
/// unbounded argument vector before a single argument is parsed.
fn read_client_arguments<R: BufRead>(
    reader: &mut R,
    protocol: Option<ProtocolVersion>,
) -> io::Result<Vec<String>> {
    let use_nulls = protocol.is_some_and(|p| p.as_u8() >= 30);
    let mut arguments = Vec::new();

    loop {
        // upstream: io.c:1509 - checked per read line, before the argument is
        // appended, so the peer is cut off while it is still sending rather
        // than after the whole vector is resident.
        if arguments.len() >= protocol::secluded_args::MAX_DAEMON_ARGS - 1 {
            return Err(protocol::secluded_args::too_many_daemon_arguments());
        }

        let terminator = if use_nulls { b'\0' } else { b'\n' };
        let Some(mut buf) = read_capped_arg(reader, terminator)? else {
            break;
        };
        if !use_nulls {
            while buf.last() == Some(&b'\r') {
                buf.pop();
            }
        }
        if buf.is_empty() {
            break;
        }
        arguments.push(String::from_utf8_lossy(&buf).into_owned());
    }

    Ok(arguments)
}

/// Reads one client argument up to `terminator`, keeping at most
/// `BIGPATHBUFLEN - 1` bytes of it.
///
/// upstream: `io.c:1437-1448` `read_line()` - every byte up to the terminator
/// is consumed, but only `bufsiz - 1` are stored (`if (s < eob) *s++ = ch`), and
/// the daemon's buffer is `BIGPATHBUFLEN` (`clientserver.c:743`). An oversized
/// argument is truncated rather than refused, and the reader stays aligned on
/// the next one. Returns `None` at EOF before any byte, like `read_until`.
fn read_capped_arg<R: BufRead>(reader: &mut R, terminator: u8) -> io::Result<Option<Vec<u8>>> {
    let cap = protocol::secluded_args::BIGPATHBUFLEN - 1;
    let mut arg = Vec::new();
    let mut read_any = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return Ok(read_any.then_some(arg));
        }
        read_any = true;
        let end = available.iter().position(|&byte| byte == terminator);
        let body = &available[..end.unwrap_or(available.len())];
        let room = cap - arg.len();
        arg.extend_from_slice(&body[..body.len().min(room)]);
        let consumed = end.map_or(available.len(), |at| at + 1);
        reader.consume(consumed);
        if end.is_some() {
            return Ok(Some(arg));
        }
    }
}

/// Checks whether phase-1 args contain the secluded-args (`-s`) flag.
///
/// Upstream rsync uses `popt` which handles both standalone `-s` and bundled
/// short options like `-logDtprs`. We must detect both forms since protocol
/// 28/29 clients (rsync 3.0.x, 3.1.x) commonly bundle `-s` into compact
/// flag strings.
///
/// The `-e` option consumes the rest of the string as its parameter (the
/// capability string, e.g. `.iLsfxCIvu`). Characters after `e` must NOT be
/// treated as flags - the `s` in `sfxCIvu` is SYMLINK_ICONV, not secluded-args.
///
/// upstream: options.c:807 - `{secluded-args, 's', POPT_ARG_VAL, &protect_args, 1}`
fn has_secluded_args_flag(args: &[String]) -> bool {
    args.iter().any(|a| {
        if a == "-s" || a == "--protect-args" || a == "--secluded-args" {
            return true;
        }
        // Check for `-s` bundled in compact flag strings like `-logDtprs`.
        // A compact flag string starts with `-` but not `--`, and contains
        // single-character flags. Stop scanning at `e` since `-e` consumes
        // the remainder as its parameter (the capability string).
        // upstream: options.c uses popt which knows `-e` takes an argument.
        if let Some(rest) = a.strip_prefix('-')
            && !rest.starts_with('-')
            && rest.len() > 1
        {
            for ch in rest.chars() {
                if ch == 'e' {
                    // `-e` consumes the rest as its argument
                    return false;
                }
                if ch == 's' {
                    return true;
                }
            }
        }
        false
    })
}

/// Ends the session after a failed argv read, telling only the daemon log.
///
/// upstream: the argv is read before `am_server` is set (clientserver.c:1158
/// vs :1197), so `read_args()`'s FERROR diagnostics are logged and never sent
/// (log.c:331), and the child exits: `RERR_TIMEOUT` for an elapsed handshake
/// deadline (io.c:160-163), `RERR_PROTOCOL` for `too many daemon arguments`
/// (io.c:1504-1505). Nothing may be written raw here anyway: the peer has
/// switched to multiplexed input at `@RSYNCD: OK`. Measured on 3.5.1: an
/// oversized argv gets no reply at all.
fn abandon_client_args(
    ctx: &mut ModuleRequestContext<'_>,
    error: &io::Error,
    deadline: &HandshakeDeadline,
) {
    let timed_out = deadline.expired();
    if let Some(log) = ctx.log_sink {
        if timed_out {
            let message =
                rsync_error!(30, handshake_timeout_message("rsyncd")).with_role(Role::Daemon);
            log_message(log, &message);
        } else {
            log_client_args_failure(log, error);
        }
    }
    if timed_out {
        *ctx.session_exit_code = Some(SessionExit::Refused(ExitCode::Timeout));
    }
}

/// The arguments of a client.
struct ClientArguments {
    /// The options and paths that the session obeys.
    words: Vec<String>,
    /// Where the last list that the client sent begins in `words`.
    last_list: usize,
    /// The complete first list of a client that used `-s`, for the hooks.
    early: Vec<String>,
    /// Whether the first list asked for `--iconv`, which alone decides how files
    /// are numbered (options.c:2232-2237); the second one can only change the
    /// conversion.
    unsorted_flist: bool,
}

/// Reads and logs client arguments, handling the two-phase secluded-args
/// protocol when the client sends `--protect-args` / `-s`.
///
/// Phase 1: read the standard null/newline-terminated argument list.
/// If phase-1 args contain `-s`, proceed to phase 2.
/// Phase 2: read the full argument list via `recv_secluded_args()`.
///
/// Returns the client arguments on success, or `None` once a failed read has
/// been logged.
///
/// # Upstream Reference
///
/// - `clientserver.c:1073-1087` - two-phase `read_args()` for protect_args
fn read_and_log_client_args(
    ctx: &mut ModuleRequestContext<'_>,
    negotiated_protocol: Option<ProtocolVersion>,
    module_timeout: Option<NonZeroU64>,
) -> io::Result<Option<ClientArguments>> {
    // upstream: clientserver.c:1153-1155 - the module's own `timeout` bounds the
    // argv read, armed ONCE before `@RSYNCD: OK` and spanning BOTH `read_args()`
    // calls, then disarmed at :1169:
    //
    //     set_daemon_handshake_timeout(daemon_handshake_timeout(module_id));
    //     io_printf(f_out, "@RSYNCD: OK\n");
    //     ...
    //     set_daemon_handshake_timeout(0);
    //
    // One deadline across both phases, not one per phase: a peer that trickles
    // phase 1 and then trickles phase 2 must not get the budget twice.
    let deadline_socket = ctx
        .reader
        .get_ref()
        .tcp_stream()
        .and_then(|stream| stream.try_clone().ok());
    let deadline = HandshakeDeadline::armed(handshake_timeout(module_timeout));

    let phase1_args = match read_client_arguments(
        &mut DeadlineBufRead::new(ctx.reader, deadline_socket.as_ref(), &deadline),
        negotiated_protocol,
    ) {
        Ok(args) => args,
        Err(err) => {
            abandon_client_args(ctx, &err, &deadline);
            return Ok(None);
        }
    };
    let unsorted_flist = client_requests_iconv(&phase1_args);

    // Detect secluded-args flag in phase-1 args.
    // upstream: clientserver.c:1084 - if (protect_args && ret)
    // upstream: options.c:807 - `-s` is a short option for `--secluded-args`
    // Protocol 28/29 clients may bundle `-s` into compact flag strings like `-logDtprs`.
    let has_secluded = has_secluded_args_flag(&phase1_args);

    let (words, last_list, early) = if has_secluded {
        // Phase 2: read the real args via secluded-args wire format.
        // upstream: clientserver.c:1086-1089 - read_args with rl_nulls=1.
        //
        // The two phases carry disjoint slices of the original argv:
        // - Phase 1 (cmdline): `--server`, `--sender`, the compact flag
        //   string (`-slogDtprIzxe.iLsfxCIvu`), and `--iconv=...` if any.
        //   These appear before the `NULL` upstream inserts at
        //   `options.c:2755` and must reach the daemon's option parser
        //   or the negotiated compact flags (`-r`, `-l`, `-z`, ...) and
        //   the role marker `--sender` are silently dropped.
        // - Phase 2 (stdin): every long-form option emitted after that
        //   NULL (`--list-only`, `--log-format`, `--usermap`, `--groupmap`,
        //   ...), the `.` separator, and the positional paths.
        //
        // Upstream feeds each phase through `parse_arguments()` in turn
        // (`clientserver.c:1079, 1085`) so the popt globals carry the
        // union forward. We mirror that by concatenating phase 1 ahead
        // of phase 2 so a single pass over the merged list sees both the
        // compact flag string and the long options that fix the
        // `daemon-groupmap-wild` test (`--groupmap=*:GID`).
        //
        // Phase 2 args are emitted verbatim by upstream `safe_arg()` -
        // the `if (!protect_args ...)` guard at `options.c:2560` skips
        // the WILD_CHARS escape when `protect_args` is set - so no
        // `unbackslash_arg()` pass is needed on either phase.
        match protocol::secluded_args::recv_secluded_args(
            &mut DeadlineBufRead::new(ctx.reader, deadline_socket.as_ref(), &deadline),
            None,
            Some(protocol::secluded_args::MAX_DAEMON_ARGS),
            Some(protocol::secluded_args::BIGPATHBUFLEN),
        ) {
            Ok(full_args) => {
                let words = merge_secluded_args(phase1_args.clone(), full_args);
                (words, first_list_end(&phase1_args), phase1_args)
            }
            Err(err) => {
                abandon_client_args(ctx, &err, &deadline);
                return Ok(None);
            }
        }
    } else {
        // upstream: clientserver.c:1077 - first `read_args()` call passes
        // `unescape=1` so option args that the client escaped with
        // `safe_arg()` are restored before parsing. File args after the `.`
        // separator are NOT unescaped here because upstream funnels them
        // through `glob_expand()` which handles shell metacharacters itself.
        (unescape_phase1_option_args(phase1_args), 0, Vec::new())
    };

    // upstream: clientserver.c:1173 - `set_daemon_handshake_timeout(0)` once the
    // argv is in hand. The handshake is over at this point and the transfer
    // itself is governed by the negotiated `--timeout`, not by this bound, so
    // leaving the clamp on the fd would silently cap every later read.
    if let Some(socket) = deadline_socket.as_ref() {
        let _ = socket.set_read_timeout(None);
    }

    // upstream emits no line here: the one per-request line it writes is the
    // `rsync {on|to} <request> from ...` of `clientserver.c:1207-1220`, which
    // runs later, once the argv is parsed and the hooks have fired. See
    // `log_daemon_request`.

    Ok(Some(ClientArguments {
        words,
        last_list,
        early,
        unsorted_flist,
    }))
}
