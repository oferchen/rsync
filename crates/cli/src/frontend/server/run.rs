//! Server mode execution - orchestrates argument parsing and server startup.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Write};

use core::branding::Brand;
use core::message::{ProcessPhase, Role};
use core::rsync_error;
use engine::local_copy::{ReferenceDirectory, ReferenceDirectoryKind};
use logging_sink::MessageSink;

use super::argv_filters::{server_argv_filter_rules, write_filter_refusal};
use super::flags::{
    ArgvRefusal, detect_secluded_args_flag, normalize_server_argv, parse_server_long_flags,
    refused_server_option,
};
use super::parse::{
    parse_server_checksum_seed, parse_server_flag_string_and_args, parse_server_size_limit,
    parse_server_stop_after, parse_server_stop_at,
};
use crate::frontend::arguments::{
    StopOption, backup_dir_dot_prefix_len, empty_backup_suffix_error, parse_popt_int,
};
use crate::frontend::execution::{SYNTAX_ERROR, exit_trailer, parse_max_delete_argument};

/// Resolves the Landlock allowlist root for a receiver's destination operand.
///
/// The root must be the **directory the receiver writes into**, never the
/// operand itself. Upstream builds every temp name inside the destination's own
/// directory - `get_tmpname()` (upstream: receiver.c:343) splits `fname` at its
/// last `/` and prefixes the temp basename there - so that directory is always
/// required, whether or not the destination file already exists.
///
/// Canonicalising the operand alone is not enough: when it names an **existing
/// regular file** `canonicalize()` succeeds on the file, and Landlock's
/// `PathBeneath` rule over a regular file grants that one file and nothing else.
/// The receiver's `mkstemp` of a sibling temp then fails with `EACCES`. Taking
/// the parent in that case makes an existing destination behave like one that
/// does not exist yet, which already resolved to the parent.
/// The directories a relative `--*-dest`, `--backup-dir` or `--partial-dir`
/// may be anchored on, each with upstream's `dry_run > 1` flag.
///
/// The receiver anchors those on `curr_dir` (main.c:955-968), which
/// `get_local_name()` fixes only once the file list says what arrives
/// (main.c:773-912): the destination itself, or its parent for a single file.
/// The Landlock ruleset goes in before that, so it covers every anchor the
/// destination still admits. A missing destination is anchored as a dry run's
/// is, so `../alt` names the sibling without the directory existing yet.
fn landlock_anchors(dest: &std::path::Path) -> Vec<(std::path::PathBuf, bool)> {
    let trailing_slash = dest
        .as_os_str()
        .to_string_lossy()
        .ends_with(std::path::is_separator);
    let mut anchors = Vec::with_capacity(2);
    if dest.is_dir() {
        anchors.push((dest.to_path_buf(), false));
        return anchors;
    }
    if !dest.exists() {
        anchors.push((dest.to_path_buf(), true));
    }
    if !trailing_slash && let Some(parent) = dest.parent() {
        anchors.push((parent.to_path_buf(), false));
    }
    anchors
}

/// Canonical forms of `path` anchored on each of `anchors`.
fn anchored_candidates(
    path: &std::path::Path,
    anchors: &[(std::path::PathBuf, bool)],
) -> Vec<std::path::PathBuf> {
    let reference = ReferenceDirectory::new(ReferenceDirectoryKind::Compare, path);
    anchors
        .iter()
        .map(|(anchor, pending)| reference.anchored_at(anchor, *pending).path)
        .collect()
}

/// The `--*-dest` directories the `--server` receiver may open, as
/// (read-only roots, link-source roots).
///
/// upstream: generator.c:1388 `try_dests_reg()` - the receiver opens a basis
/// in a `--compare-dest` / `--copy-dest` dir or copies from it
/// (`copy_altdest_file()`), and hard-links out of a `--link-dest` dir. A basis
/// that resolves to nothing gets no rule: the receiver cannot open it either,
/// and `check_alt_basis_dirs()` warns about it once the destination is entered.
fn alt_basis_roots(
    references: &[ReferenceDirectory],
    anchors: &[(std::path::PathBuf, bool)],
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let (links, reads): (Vec<_>, Vec<_>) = references
        .iter()
        .partition(|reference| reference.kind == ReferenceDirectoryKind::Link);
    let canonical = |set: Vec<&ReferenceDirectory>| -> Vec<std::path::PathBuf> {
        set.into_iter()
            .flat_map(|reference| anchored_candidates(&reference.path, anchors))
            .filter_map(|candidate| candidate.canonicalize().ok())
            .collect()
    };
    (canonical(reads), canonical(links))
}

/// The write rule for a staging directory the receiver may create later.
///
/// upstream creates `--backup-dir` (backup.c:412 `do_mkdir_at()` in
/// `make_bak_dir()`) and `--partial-dir` on first use, and only stats them at
/// startup (main.c:1094-1112). A Landlock rule needs an existing inode, so a
/// directory that is not there yet is covered through its nearest existing
/// ancestor: the sandbox is wider for that run, and the behaviour stays
/// upstream's (user decision 2026-11-03: never pre-create the directory,
/// which upstream would not). An existing directory gets an exact rule. The
/// widening is oc-only, so it is reported only through `--debug=landlock`,
/// never on a channel upstream's output would show. The filesystem root is
/// never granted that way - that would be no sandbox at all.
fn staging_write_root(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let existing = path.ancestors().find(|ancestor| ancestor.exists())?;
    let canonical = existing.canonicalize().ok()?;
    canonical.parent()?;
    if existing != path {
        logging::debug_log!(
            Landlock,
            1,
            "landlock: {} does not exist yet; granting write on its nearest existing ancestor {}",
            path.display(),
            canonical.display()
        );
    }
    Some(canonical)
}

fn landlock_root_for_dest(dest: &std::path::Path) -> Option<std::path::PathBuf> {
    dest.canonicalize()
        .ok()
        .and_then(|canonical| {
            if canonical.is_dir() {
                Some(canonical)
            } else {
                canonical.parent().map(std::path::Path::to_path_buf)
            }
        })
        .or_else(|| dest.parent().and_then(|parent| parent.canonicalize().ok()))
}

/// Surfaces the outcome of the `--server` receiver's Landlock install through
/// the existing logging funnel; the transfer continues in every case.
///
/// Landlock is oc-only defence-in-depth (upstream rsync has no counterpart),
/// so there is no upstream message to mirror - but the routing rides the
/// funnel every other diagnostic uses. The classes, and why each sits at its
/// gate (degrade gracefully but visibly; aborting the transfer was rejected):
///
/// - **Genuine install failure** (`Error`, and `Enforced(NotEnforced)`, which
///   is an install the kernel accepted and then applied nothing of): a
///   defence layer silently vanished on a host that advertised it, so it is a
///   [`logging::warn_log!`] - upstream's `FWARNING` class, dispatched by
///   `rwrite()` (upstream: log.c:610) at every verbosity, exactly like the
///   receiver's lost-anchor warning
///   (`transfer/src/receiver/transfer/setup/sandbox.rs`).
/// - **Availability degradation** (`Enforced(PartiallyEnforced)`): the normal
///   state on 5.13-6.6 kernels, where BestEffort drops the rights the ABI
///   lacks. Warning on every transfer would be noise, so it is
///   [`logging::debug_log!`] at `Landlock` 1, the oc-only category whose
///   decision level `-vvv` implies alongside RECV (`debug_verbosity[3]`,
///   upstream: options.c:273).
/// - **Availability race** (`Unavailable` after a positive [`is_supported`]
///   probe - the stub never gets here because its probe returns `false`):
///   anomalous like a failed install, warned like one; matches the daemon
///   site's arm in `daemon/src/daemon/sections/module_access/transfer/sandbox.rs`.
/// - **Success** (`Enforced(FullyEnforced)`): debug at the same `Landlock` 1
///   gate, so `--debug=landlock` can tell "engaged" from "skipped" without
///   adding noise to any `-v` level.
///
/// Whenever the ruleset was enforced, `Landlock` 2 (`--debug=landlock2`)
/// adds the detail: every allowlisted path, every path that is only
/// `readable` and, for a partial enforcement, the rights this kernel's ABI
/// dropped.
///
/// [`is_supported`]: fast_io::landlock::is_supported
fn surface_landlock_outcome(
    outcome: &fast_io::landlock::LandlockOutcome,
    root: &std::path::Path,
    allowed: &[&std::path::Path],
    readable: &[&std::path::Path],
) {
    use fast_io::landlock::{EnforcementStatus, LandlockOutcome};
    let root_count = allowed.len();

    match outcome {
        LandlockOutcome::Enforced(EnforcementStatus::FullyEnforced) => {
            logging::debug_log!(
                Landlock,
                1,
                "landlock: fully enforced over {root_count} root(s)"
            );
            trace_landlock_allowlist(allowed, readable);
        }
        LandlockOutcome::Enforced(EnforcementStatus::PartiallyEnforced) => {
            trace_landlock_allowlist(allowed, readable);
            if let Some(dropped) = fast_io::landlock::best_effort_fs_downgrade() {
                logging::debug_log!(
                    Landlock,
                    2,
                    "landlock: rights dropped by this ABI: {dropped}"
                );
            }
            logging::debug_log!(
                Landlock,
                1,
                "landlock: partially enforced over {root_count} root(s) - this kernel's Landlock ABI lacks some requested rights; SEC-1 *at* helpers back the rest"
            );
        }
        LandlockOutcome::Enforced(EnforcementStatus::NotEnforced) => {
            logging::warn_log!(
                "landlock: ruleset accepted but NOT enforced for root {}; continuing with SEC-1 *at* helpers as the sole defense",
                root.display()
            );
        }
        LandlockOutcome::Unavailable => {
            logging::warn_log!(
                "landlock: probe positive but the kernel reported it unavailable; continuing with SEC-1 *at* helpers as the sole defense"
            );
        }
        LandlockOutcome::Error(err) => {
            logging::warn_log!(
                "landlock: setup failed for root {}: {err}; continuing with SEC-1 *at* helpers as the sole defense",
                root.display()
            );
        }
    }
}

/// Traces every path the Landlock ruleset admits, at `Landlock` 2
/// (`--debug=landlock2`): the detail behind the level-1 decision line. The
/// paths that are only `readable` get a line of their own, if there are any.
fn trace_landlock_allowlist(allowed: &[&std::path::Path], readable: &[&std::path::Path]) {
    if logging::debug_gte(logging::DebugFlag::Landlock, 2) {
        let render = |paths: &[&std::path::Path]| {
            let rendered: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            rendered.join(", ")
        };
        logging::debug_log!(Landlock, 2, "landlock: allowlist: {}", render(allowed));
        if !readable.is_empty() {
            logging::debug_log!(Landlock, 2, "landlock: read-only: {}", render(readable));
        }
    }
}

/// Converts the client's forwarded `--timeout=N` into this server process's
/// effective I/O timeout in seconds, or `None` for "no timeout".
///
/// upstream: `options.c:3523-3527` - `server_options()` emits `--timeout=%d` from the
/// client's `io_timeout`, and the server's own `parse_arguments()` over the
/// received argv ends in `set_io_timeout(io_timeout)` (`options.c:2991`), so a
/// client `--timeout` arms the server process too.
///
/// A non-positive or unparsable value is "no timeout": upstream parses
/// `--timeout` as a plain `int`, and `io.c:1380-1385` `set_io_timeout()` clamps
/// a negative to `0`, which every timeout check short-circuits on.
pub(super) fn forwarded_io_timeout(raw: Option<&str>) -> Option<u32> {
    raw.and_then(|value| value.parse::<i64>().ok())
        .and_then(|secs| u32::try_from(secs).ok())
        .filter(|secs| *secs > 0)
}

/// Runs the native server implementation when `--server` is requested.
pub(crate) fn run_server_mode<Out, Err>(
    args: &[OsString],
    stdout: &mut Out,
    stderr: &mut Err,
) -> i32
where
    Out: Write,
    Err: Write,
{
    // Route through the session-level driver facade
    // (`core::session::run_server_fds`), which runs the threaded server body.
    use core::server::{ServerConfig, ServerRole, ServerStats};

    let program_brand =
        super::super::detect_program_name(args.first().map(OsString::as_os_str)).brand();

    // Force inherited stdio to blocking mode before any read/write hits the
    // multiplex-frame writer. Pipes from a parent rsync process are nominally
    // blocking, but a parent that left `O_NONBLOCK` set would surface as
    // `Resource temporarily unavailable (os error 11)` from `write_all_retry`
    // and abort the transfer with no recovery path. Best-effort: log on
    // failure but continue, mirroring upstream's tolerance for fcntl edge
    // cases. upstream: io.c::writefd_unbuffered relies on blocking stdio.
    if let Err(e) = fast_io::force_blocking_stdio() {
        write_server_error(
            stderr,
            program_brand,
            format!("failed to set stdio blocking mode: {e}"),
        );
    }

    let normalized = match normalize_server_argv(args) {
        Ok(normalized) => normalized,
        Err(refusal) => {
            write_argv_refusal(stderr, program_brand, &refusal);
            return 1;
        }
    };
    let args = normalized.as_slice();

    // Detect secluded-args mode: `-s` flag appears as a standalone argument
    // after --server. upstream: options.c:3349-3350 - protect_args in server mode.
    let secluded_args = detect_secluded_args_flag(args);

    // upstream: main.c:1418-1419 - the server reads and writes descriptors 0
    // and 1 directly, through perform_io(). Unbuffered handles keep every byte
    // the client sends for the transport core, so nothing is stranded in a
    // std buffer.
    let stdio = match ServerStdio::open() {
        Ok(stdio) => stdio,
        Err(e) => {
            write_server_error(
                stderr,
                program_brand,
                format!("failed to open the server's stdio: {e}"),
            );
            return 1;
        }
    };
    let mut stdin = &stdio.stdin;

    // When secluded-args is active, the client splits its argv: the
    // server-options head (--server, --sender, the packed compact flag
    // string with the capability suffix, and --iconv when configured)
    // travels on the command line, while everything else (the remaining
    // long-form options, the `.` separator, and the path arguments)
    // streams over stdin as NUL-delimited bytes terminated by an empty
    // string. Keep the command-line argv tail and append the stdin
    // payload, skipping the synthetic "rsync" arg0 the wire prepends.
    //
    // upstream: main.c::read_args() merges cmdline args with stdin args
    // under --protect-args / secluded-args. rsync.c:301
    // send_protected_args() rewrites args[i] to "rsync" at the NULL
    // split inserted by options.c:3474-3475; io.c:1588 read_args() then
    // re-runs parse_arguments() on the server side.
    let effective_args: Vec<OsString>;
    let effective_slice: &[OsString] = if secluded_args {
        // `None` for the argument ceiling is deliberate and matches upstream:
        // `read_args()` applies MAX_DAEMON_ARGS only under `if (mod_name &&
        // ...)` (`io.c:1611`), and this is the rsh/server path, where
        // `mod_name` is NULL. The peer here is whoever already got a shell,
        // so the daemon's anti-amplification bound does not apply.
        match protocol::secluded_args::recv_secluded_args(&mut stdin, None, None, None) {
            // upstream: main.c:2173-2186 - the received list replaces argv,
            // and a list with nothing after its arg0 leaves no operands, so
            // the server prints its usage and exits RERR_SYNTAX instead of
            // starting a transfer on a stream it has already read from.
            Ok(received_args) if received_args.len() < 2 => {
                let _ = stderr.write_all(
                    super::super::help::help_text(super::super::detect_program_name(
                        args.first().map(OsString::as_os_str),
                    ))
                    .as_bytes(),
                );
                let trailer = exit_trailer(SYNTAX_ERROR, Role::Server);
                let mut sink = MessageSink::with_brand(&mut *stderr, program_brand);
                if super::super::write_message(&trailer, &mut sink).is_err() {
                    let _ = writeln!(sink.writer_mut(), "{trailer}");
                }
                return 1;
            }
            Ok(received_args) => {
                // Discard the synthetic "rsync" arg0 from the wire and
                // prepend the command-line tail so the server-options
                // head (flag string + long flags) is in effective_args.
                let mut received_iter = received_args.into_iter();
                let _arg0 = received_iter.next();
                let merged: Vec<OsString> = args
                    .iter()
                    .cloned()
                    .chain(received_iter.map(OsString::from))
                    .collect();
                // upstream: main.c:2176-2177 - the received list goes through
                // the same popt pass as the command line.
                effective_args = match normalize_server_argv(&merged) {
                    Ok(mut normalized) => {
                        normalized.remove(0);
                        normalized
                    }
                    Err(refusal) => {
                        write_argv_refusal(stderr, program_brand, &refusal);
                        return 1;
                    }
                };
                &effective_args
            }
            Err(e) => {
                write_server_error(
                    stderr,
                    program_brand,
                    format!("failed to read secluded args: {e}"),
                );
                return 1;
            }
        }
    } else {
        &args[1..]
    };

    // upstream: popt refuses an unknown long option (options.c:2379-2382) and
    // main.c:2126-2129 exits RERR_SYNTAX before any transfer state exists.
    if let Some(refusal) = refused_server_option(effective_slice) {
        write_argv_refusal(stderr, program_brand, &refusal);
        return 1;
    }
    let long_flags = parse_server_long_flags(effective_slice);

    let (flag_string, positional_args) = parse_server_flag_string_and_args(effective_slice);

    // upstream: main.c server_sender check - default to Receiver when neither
    // --sender nor --receiver is specified.
    let role = if long_flags.is_sender {
        ServerRole::Generator
    } else {
        ServerRole::Receiver
    };

    let mut config =
        match ServerConfig::from_flag_string_and_args(role, flag_string, positional_args) {
            Ok(cfg) => cfg,
            Err(e) => {
                write_server_error(
                    stderr,
                    program_brand,
                    format!("invalid server arguments: {e}"),
                );
                return 1;
            }
        };

    // upstream: main.c:1433 - "keep_dirlinks = 0; /* Must be disabled on the
    // sender. */". keep-dirlinks is a receiver-only feature (it follows a
    // destination dir-symlink); the sender reads the source, never the
    // destination, so force it off whenever this process is the sender
    // (Generator role). The client still forwards `-K` so the peer receiver
    // honours it; only the sender's own copy is cleared.
    if role == ServerRole::Generator {
        config.flags.keep_dirlinks = false;
    }

    // `--parallel-delta` never crosses the wire (an upstream server would
    // reject it), so a remote-shell server's sender takes the switch from its
    // own environment instead; a receiver has no scan to switch.
    if role == ServerRole::Generator {
        config.flags.parallel_delta_scan = super::parallel_delta_env::parallel_delta_scan_enabled();
    }

    // Apply value-bearing flags, returning parse errors to the client.
    // upstream: server_options() sends these as `--flag=value` (options.c:3321).
    if let Err(code) = apply_value_flags(&mut config, &long_flags, stderr, program_brand) {
        return code;
    }

    // upstream: options.c:561 set_output_verbosity() - the packed `-v` count maps to
    // info/debug levels via info_verbosity[] (options.c:280) before any
    // explicit --info override is layered on. Without this, the server thread's
    // thread-local verbosity stays at the zero default, so `-vv` never raises
    // info.name to 2 and the itemize line for an unchanged entry
    // (INFO_GTE(NAME, 2), generator.c:671-672) is suppressed - exactly the
    // gap that fails the upstream `itemize` test under SSH `--server` mode,
    // where `-vv` arrives as packed `v` letters rather than `--info=name2`.
    // A count of 0 still applies row 0, which sets NONREG to 1, so the
    // receiver's `skipping non-regular file` line (generator.c:2553-2558)
    // prints at default verbosity as it does from a 3.5.2 server.
    logging::init(logging::VerbosityConfig::from_verbose_level(
        config.flags.verbose_level,
    ));
    // upstream: log.c:613-615 - a quiet server drops FINFO before framing it.
    logging::set_quiet(config.flags.quiet);

    // upstream: options.c parse_output_words - server-side info parsing
    // silently ignores unknown tokens so a newer client can forward names
    // this build has not learned yet. The well-formed empty/level errors
    // still surface so malformed input is not swallowed entirely. Applied
    // after the verbose-derived base so an explicit `--info` overrides it,
    // matching upstream's verbose-then-info ordering.
    if !long_flags.info.is_empty() {
        match super::super::execution::parse_info_flags_server(&long_flags.info) {
            Ok(settings) => {
                // Apply resolved info levels to the thread-local config so
                // info_log! callsites on the server side respect the client's
                // --info settings.
                settings.apply_to_thread_local();
            }
            Err(message) => {
                write_server_error(stderr, program_brand, message.text().to_owned());
                return 1;
            }
        }
    }

    // upstream: options.c:2211 / 512 - a client never forwards `--debug`
    // (options.c:3694-3698 sends `--info` only), so these words arrive only
    // through `-M--debug=X`; the server parses them with the same live parser
    // as a user `--debug` arg.
    // Unknown tokens are silently ignored because `am_server` (options.c:512),
    // so a newer client can forward categories this build has not learned yet
    // without aborting the transfer. `help_requested` cannot arise from a real
    // client (`help` exits client-side before the argv is built) and is
    // ignored here, matching the `--info` arm above.
    if !long_flags.debug.is_empty() {
        match super::super::execution::parse_debug_flags_server(&long_flags.debug) {
            Ok(settings) => {
                // Apply resolved debug levels to the thread-local config so
                // debug_log! callsites on the server side honour the client's
                // --debug settings.
                settings.apply_to_thread_local();
            }
            Err(message) => {
                write_server_error(stderr, program_brand, message.text().to_owned());
                return 1;
            }
        }
    }

    if !long_flags.nice_specs.is_empty() {
        let mut niceness = core::niceness::PriorityOptions::default();
        for spec in &long_flags.nice_specs {
            match spec {
                Some(val) => {
                    if niceness.parse_into(val).is_err() {
                        write_server_error(
                            stderr,
                            program_brand,
                            format!("Invalid argument passed to --nice ({val})"),
                        );
                        return 1;
                    }
                }
                None => niceness.reset(),
            }
        }
        niceness.apply_local(core::niceness::ProcessRole::Server);
    }

    // Boolean and move-only flags applied after value parsing releases its borrow.
    config.deletion.ignore_errors = long_flags.ignore_errors;
    config.write.fsync = long_flags.fsync;
    config.write.io_uring_policy = long_flags.io_uring_policy;
    // oc-only: this server's own flag beats OC_RSYNC_ZERO_COPY, which beats
    // the default (off). Never taken from the client.
    config.write.zero_copy_policy = fast_io::server_zero_copy_policy(long_flags.zero_copy_policy);
    config.write.write_devices = long_flags.write_devices;
    // upstream: options.c:3218-3219 - server always trusts sender (am_server implies trust)
    config.trust_sender = true;
    config.qsort = long_flags.qsort;
    config.file_selection.files_from_path = long_flags.files_from;
    // upstream: options.c:2862-2879 - a restricted-directory wrapper appends
    // `--confine-root=DIR` to the server argv, and the server honours it for
    // every path it resolves. The daemon arm is handled where the root is READ
    // (`GeneratorContext::source_open`), which prefers the module directory, so
    // a peer-supplied value cannot widen a module even if one arrives here.
    config.connection.confine_root = long_flags.confine_root.map(std::path::PathBuf::from);
    config.connection.io_timeout = forwarded_io_timeout(long_flags.timeout.as_deref());
    // Publish the same root for the operator-path ownership walk. Upstream has
    // one `confine_root` global that both `confinement_root()` (for the walk)
    // and the sender's own opens read; oc keeps the transfer-config copy above
    // and the walk's session copy, so the value has to reach both or the walk
    // measures against nothing. A dir-merge rule arrives over the protocol
    // rather than in the argv the wrapper validated, so this is the path that
    // bounds `:-s ../outside-secret`.
    //
    // `--server --daemon` is dispatched before this function (`frontend::mod`),
    // so this arm is never a daemon - which is why it may honour a root that
    // came in on a peer-supplied argv. A daemon publishes its module root
    // instead (`install_daemon_session`), matching upstream's
    // `am_daemon ? module_dir : confine_root`.
    //
    // `--insecure-links` reaches a server only through the operator's own
    // `--rsync-path`; absent, the opt-out stays off, upstream's default
    // (`options.c:144`).
    //
    // upstream: options.c:2871-2876 - the opt-out short-circuits the walk that
    // enforces `--confine-root`, so the pair is refused rather than silently
    // meaning no confinement.
    if long_flags.insecure_links && config.connection.confine_root.is_some() {
        write_server_error(
            stderr,
            program_brand,
            "--insecure-links cannot be combined with --confine-root",
        );
        return 1;
    }
    fast_io::confinement::install_local_session(
        fast_io::confinement::LocalInsecureLinks::from_local_flag(long_flags.insecure_links),
        config.connection.confine_root.clone(),
    );
    config.file_selection.from0 = long_flags.from0;
    // upstream: options.c:1879-1915 - filter options on the server's own argv
    // join `filter_list` ahead of the rules received from the client.
    match server_argv_filter_rules(effective_slice, long_flags.from0) {
        Ok(rules) => config.argv_filter_rules = rules,
        Err(message) => return write_filter_refusal(stderr, program_brand, &message),
    }
    config.write.inplace = long_flags.inplace;
    // upstream: options.c:3031-3041 - append mode implies inplace. The promotion
    // is applied once for every role by `ServerConfig::apply_append_implies_inplace`
    // on entry to the server body, so only the append flags need forwarding here.
    // append_verify (append_mode == 2) folds the on-disk prefix into the
    // whole-file checksum (receiver.c:556, match.c:469). Mirrors the daemon
    // long-form parser.
    config.flags.append = long_flags.append;
    config.flags.append_verify = long_flags.append_verify;
    // upstream: receiver.c:518 - a server receiver that was passed --preallocate
    // fallocate()s each destination file to its eventual length before writing.
    config.flags.preallocate = long_flags.preallocate;
    // upstream: options.c:3646-3647 - `--safe-links` arrives as a bare long
    // flag. Only the receiving side consumes it (generator.c:2391); the sender
    // transmits every symlink. Mirrors the daemon long-form parser
    // (long_form_args.rs).
    config.flags.safe_links = long_flags.safe_links;
    // upstream: options.c:3638-3639 - `--copy-unsafe-links` arrives as a bare
    // long flag. A server sender dereferences every symlink whose target is
    // absolute or escapes the tree (flist.c:514); the receiver clears it
    // (main.c:1082) and oc's receiver never reads it.
    config.flags.copy_unsafe_links = long_flags.copy_unsafe_links;
    apply_fake_super(&mut config, long_flags.fake_super);
    config.super_mode = long_flags.super_mode;
    config.file_selection.size_only = long_flags.size_only;
    // upstream: options.c:3563-3564 - `--open-noatime` forwarded to the sender so
    // it opens source files with O_NOATIME (do_open), leaving atime untouched.
    config.write.open_noatime = long_flags.open_noatime;
    // upstream: options.c:3432-3435 - `--delete-missing-args` (missing_args == 2)
    // and `--ignore-missing-args` (missing_args == 1) govern how a vanished
    // top-level source arg is handled when building the file list. Mirrors the
    // daemon long-form parser (long_form_args.rs).
    config.file_selection.delete_missing_args = long_flags.delete_missing_args;
    config.file_selection.ignore_missing_args = long_flags.ignore_missing_args;
    // upstream: options.c:3457 - bare --partial (no compact 'P' letter) tells the
    // receiver to keep interrupted temp files. OR with the compact value so a
    // legacy client that still packs 'P' is not clobbered.
    if long_flags.partial {
        config.flags.partial = true;
    }
    // upstream: options.c:3313-3318 - --specials / --no-specials override the
    // specials bit that the compact 'D' letter set to preserve_devices's value.
    if let Some(specials) = long_flags.specials {
        config.flags.specials = specials;
    }
    if let Some(devices) = long_flags.devices {
        config.flags.devices = devices;
    }
    // upstream: options.c:732-733 - a remote-shell server munges symlinks
    // only when told to; flist.c:518-521 and :1540-1543 apply it.
    if let Some(munge) = long_flags.munge_symlinks {
        config.munge_symlinks = munge;
    }
    // upstream: flist.c:1244-1245 / :2039-2040 - each `--chmod` value joins
    // `chmod_modes`, tweaking every received or sent entry's mode.
    for spec in &long_flags.chmod {
        if let Ok(modifiers) = ::metadata::ChmodModifiers::parse(spec) {
            match config.chmod.as_mut() {
                Some(chmod) => chmod.extend(modifiers),
                None => config.chmod = Some(modifiers),
            }
        }
    }
    config.no_inc_recurse = long_flags.no_inc_recurse;
    // upstream: options.c:67 keeps `drop_devices` in its own variable, and
    // `generator.c:2475` gates creation on `!drop_devices && (...)`. It is not
    // in a last-one-wins relationship with `-D` / `--specials`: it beats them
    // unconditionally, whatever their order in argv. A restricted wrapper
    // relies on exactly that - `support/rrsync:616-635` appends `--drop-D` and
    // deliberately does NOT strip the client's `-D`, because `--no-D` would
    // also reframe the file list's rdev fields.
    if let Some(drop_devices) = long_flags.drop_devices {
        config.flags.drop_devices = drop_devices;
    }
    config.file_selection.ignore_existing = long_flags.ignore_existing;
    config.file_selection.existing_only = long_flags.existing_only;
    // upstream: options.c:3725-3726 / flist.c:3081-3084 - `--no-implied-dirs` is
    // forwarded to the sender on a pull. As the server-side sender this process
    // must omit the implied parent dirs from the flist at protocol < 30; at
    // protocol >= 30 they are always sent (flist.c:2857-2858).
    config.flags.no_implied_dirs = long_flags.no_implied_dirs;
    // upstream: options.c:663 / 3482-3483 - `--no-r` clears `recurse` via the
    // server popt table. The client emits it under `-d --delete` so the remote
    // can delete with `-d` sans `-r`. It overrides the compact `r` letter that
    // `ParsedServerFlags::parse` set, so apply it only when forwarded.
    if long_flags.no_recurse {
        config.flags.recursive = false;
    }
    // upstream: options.c:801 / 3707-3708 - `--no-W` clears `whole_file` so
    // `--inplace --sparse` streams a delta. Overrides the compact `W` letter.
    if long_flags.no_whole_file {
        config.flags.whole_file = false;
    }
    // upstream: options.c:3443-3444 / 3721-3722 - relative mode arrives as the
    // compact `R` letter (already parsed into config.flags.relative) or as the
    // long `--no-relative`. Apply the long form when present so an explicit
    // `--no-relative` (which the peer sends without the `R` letter) forces
    // non-relative mode and the sender flattens --files-from entries.
    if let Some(relative) = long_flags.relative {
        config.flags.relative = relative;
    }
    config.flags.numeric_ids = core::server::NumericIds::from_client(long_flags.numeric_ids);
    config.flags.delete = long_flags.delete;
    // upstream: generator.c:2963 - `delete_mode || force_delete` is one decision
    // with two terms, so the receiver needs both. Without this the DEL_RECURSE
    // arm was unreachable on the wire path.
    config.flags.force = long_flags.force;
    // upstream: generator.c:173 - --delete-after / --delete-delay both defer the
    // goodbye del-stats emission.
    config.deletion.late_delete = long_flags.late_delete;
    // upstream: generator.c:3451-3452 - only --delete-after defers the delete
    // *decision* to after the transfer, so the per-directory `.rsync-filter`
    // merge files it just received protect matching destination entries at delete
    // time. --delete-delay decides during the walk and only defers the unlink.
    config.deletion.delete_after = long_flags.delete_after;
    // upstream: compat.c:179-181 - set_allow_inc_recurse() keys on delete_before.
    config.deletion.delete_before = long_flags.delete_before;
    // upstream: exclude.c:1966-1967 / :1995-1996 - both ends compute
    // `receiver_wants_list` from the same four inputs, so a server that reads
    // `delete_excluded` as false while the client reads it as true will try to
    // read a filter list the client never sent, consuming the file list as a
    // rule length. Below protocol 29 that is the whole difference.
    config.deletion.delete_excluded = long_flags.delete_excluded;
    // upstream: options.c:3731-3734 - `--remove-source-files` is forwarded
    // long-form when the client requested sender-side removal. The flag is
    // consumed by the sender's `successful_send()` after each transferred
    // file is acknowledged.
    config.flags.remove_source_files = long_flags.remove_source_files;
    config.flags.remove_sent_files = long_flags.remove_sent_files;
    // upstream: options.c:3736-3737 / flist.c:1859 - `--copy-devices` is forwarded to
    // the remote sender on a pull. As the server-side sender, this process must
    // convert each block/char device into a regular file and stream its bytes.
    config.flags.copy_devices = long_flags.copy_devices;
    // upstream: options.c:3745-3746 - `--mkpath` is forwarded long-form to the
    // server receiver on a push. The receiver gates dest-arg path creation on
    // this flag: without it, a missing ancestor chain is an error
    // (`main.c:871` single `do_mkdir`); with it, the whole chain is created
    // (`main.c:791` `make_path`).
    config.flags.mkpath = long_flags.mkpath;
    // upstream: options.c:3477-3478 / generator.c:2016 - `--list-only` forwarded
    // by the client tells the server to render the flist without writing to the
    // destination (`TransferFlags::skip_dest_writes`).
    config.flags.list_only = long_flags.list_only;
    // upstream: options.c:3512-3515, log.c:626 - where this server's error and
    // warning lines go; resolved against the protocol once it is known.
    config.connection.msgs2stderr = long_flags.msgs2stderr;
    // upstream: options.c:3586-3587 / main.c:2163-2164 - a push sender forwards
    // `--only-write-batch=X`; on the receiver, `write_batch < 0` forces
    // `dry_run = 1` (no destination writes) while `do_xfers` stays 1 so the
    // generator still sends real block checksums. The client records the batch
    // locally and streams no delta data over the wire (sender.c:557), so the
    // receiver runs the dedicated only-write-batch loop: send sum heads, read
    // the bare NDX+attrs echo, write nothing to the destination. Only the
    // receiver role ever sees this flag - server_options() emits it inside the
    // am_sender block, so a pull sender-server never receives it.
    if long_flags.only_write_batch && role == ServerRole::Receiver {
        config.flags.only_write_batch = true;
        config.flags.dry_run = true;
    }
    // upstream: options.c:2510-2513 - do_stats sets info_levels[INFO_STATS] >= 2.
    // oc's generator also keys its goodbye NDX_DEL_STATS on this flag; upstream
    // gates that on `delete_mode || force_delete || read_batch` instead
    // (generator.c:3412, 3463).
    config.do_stats = long_flags.stats;
    config.reference_directories = long_flags.reference_directories;
    // upstream: options.c:3541-3543 - server_options() emits `--suffix=SUFFIX`
    // (safe_arg) when the backup suffix differs from the default. The server's
    // backup path honours it via effective_backup_suffix().
    if let Some(suffix) = &long_flags.backup_suffix {
        config.backup_suffix = Some(suffix.clone());
    }
    // upstream: options.c:3535-3539 - `--backup-dir` then `safe_arg("", backup_dir)`.
    // The receiver must place backups UNDER this directory; without it `-b`
    // silently degrades to in-place suffix backups, which is a different
    // on-disk layout, not a cosmetic difference.
    // upstream: options.c:2930-2943 - the server strips the dir as the client
    // does, and drops one that names the destination itself.
    let backup_dir_given = long_flags.backup_dir.is_some();
    config.backup_dir = long_flags
        .backup_dir
        .as_deref()
        .map(|dir| &dir[backup_dir_dot_prefix_len(dir.as_bytes())..])
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from);
    // upstream: options.c:2918-2919,2952-2956 - without a usable backup dir the
    // suffix ("" by default once --backup-dir was given) must be non-empty.
    // Only a server sender is exempt (`!am_server || !am_sender`).
    if config.backup_dir.is_none()
        && role != ServerRole::Generator
        && long_flags
            .backup_suffix
            .as_deref()
            .map_or(backup_dir_given, str::is_empty)
    {
        write_server_error(
            stderr,
            program_brand,
            empty_backup_suffix_error(backup_dir_given),
        );
        return 1;
    }
    // upstream: options.c:3674-3677 - `--temp-dir` then `safe_arg("", tmpdir)`. Shares
    // the same decode site as `--backup-dir`, so it shared the same defect.
    if let Some(dir) = &long_flags.temp_dir {
        config.temp_dir = Some(std::path::PathBuf::from(dir));
    }
    // upstream: options.c:3656-3657 / 3659-3660 - `--usermap=SPEC` / `--groupmap=SPEC`
    // are emitted in the am_sender block so the server receiver maps ownership.
    // A malformed spec leaves the field unset (mirroring the daemon path,
    // module_access/client_args/long_form_args.rs, and upstream's fall-through
    // to default id-mapping) rather than aborting the session.
    if let Some(spec) = &long_flags.usermap
        && let Ok(mapping) = ::metadata::UserMapping::parse(spec)
    {
        config.user_mapping = Some(mapping);
    }
    if let Some(spec) = &long_flags.groupmap
        && let Ok(mapping) = ::metadata::GroupMapping::parse(spec)
    {
        config.group_mapping = Some(mapping);
    }
    // upstream: options.c:3595-3596 - `--skip-compress=LIST` is forwarded to the
    // server sender, but token.c:232 set_compression()'s per-file suffix lookup
    // is compiled out under `#if 0` ("No compression algorithms currently allow
    // mid-stream changing of the level."). So a negotiated codec frames EVERY
    // file (token.c:1067 send_token() dispatches on the global do_compression);
    // the suffix list never switches framing per file. Applying it here would
    // emit plain tokens for a skip-matched file and desync the client-receiver's
    // session-level codec reader. The arg is accepted for compatibility but has
    // no per-file wire effect.
    // upstream: options.c:3622-3626 - `--partial-dir DIR` forwarded by the
    // sender. The server-side receiver moves interrupted temp files into this
    // directory and looks for resume basis files there. Without applying this
    // value, transfers that pin `--protocol=28` (where the client cannot
    // forward `partial_dir` in the compat flag string) leave the receiver
    // with no partial-dir at all - in that case the receiver's normal commit
    // path runs, which is what the regression test
    // `symlink-dirlink-basis.py` exercises through `lsh.sh`.
    //
    // upstream: options.c:3083-3087 - the end-of-parse normalisation sits
    // OUTSIDE the `!am_server` guard at :3079, so the server applies it to the
    // value the peer sent exactly as the client applies it to its own. Taking
    // the peer's spelling verbatim let `--partial-dir=.` through, and a
    // relative partial dir is re-anchored per file at `dirname(dest)`, so `.`
    // would make the staging target the destination file itself.
    if let Some(dir) = &long_flags.partial_dir {
        config.partial_dir =
            crate::frontend::partial_dir::normalize_partial_dir(std::path::Path::new(dir));
        config.has_partial_dir = config.partial_dir.is_some();
    }
    // upstream: options.c:3627-3628 - `--delay-updates` rides alongside
    // `--partial-dir` whenever both are active.
    if long_flags.delay_updates {
        config.write.delay_updates = true;
    }
    if long_flags.delay_symlinks {
        config.write.delay_symlinks = true;
    }

    if let Some(fmt) = &long_flags.log_format {
        config.flags.info_flags.log_format = true;
        apply_log_format_itemize(fmt, &mut config.flags.info_flags);
    }
    config.deletion.suppress_msg_deleted = !config.flags.info_flags.reports_deletions();

    // upstream: rsync.c:93 setup_iconv() - server opens iconv against the
    // wire's UTF-8 charset using the local-side spec forwarded by the client
    // (options.c:3463-3471). Without this wiring the receiver/generator skip
    // the iconv hook and write/read raw bytes verbatim, breaking transfers
    // with --iconv=LOCAL,REMOTE where the on-disk filenames differ between
    // the two sides.
    if let Some(spec) = &long_flags.iconv {
        use core::client::IconvSetting;
        match IconvSetting::parse(spec) {
            Ok(setting) => {
                // upstream: rsync.c:136-140 - a charset that cannot be opened
                // ends the server with RERR_UNSUPPORTED before it reads the
                // file list. The client already numbers its files in unsorted
                // order (options.c:2516-2520), so serving it without a
                // converter stores contents under other files' names.
                if let Err(refusal) = setting.validate_server_charsets() {
                    let code = core::exit_code::ExitCode::Unsupported;
                    let who = Role::who_am_i(true, long_flags.is_sender, ProcessPhase::BeforeFork);
                    let _ = logging::escape::write_terminal_line(stderr, &refusal);
                    write_exit_trailer(stderr, program_brand, who, code);
                    return code.as_i32();
                }
                config.connection.iconv = setting.resolve_converter();
            }
            Err(e) => {
                write_server_error(
                    stderr,
                    program_brand,
                    format!("invalid --iconv value '{spec}': {e}"),
                );
                return 1;
            }
        }
    }
    // upstream: options.c:2516-2521 - the command line alone decides how files
    // are numbered; the args read off stdin can only change the conversion.
    if secluded_args {
        let first_pass = parse_server_long_flags(&args[1..]);
        config.connection.unsorted_flist = Some(first_pass.iconv.is_some());
    }
    // upstream: main.c:2173-2175 - a server that saw `-s` reads its args off
    // stdin with protect_args set, which compat.c:836 then consults.
    config.connection.protect_args = secluded_args;

    // upstream: options.c:3548-3553 - `--compress-choice`, `--new-compress`, and
    // `--old-compress` carry the explicit codec when the negotiated algorithm is
    // not the default CPRES_ZLIB. Without forwarding it into `ServerConfig`, the
    // SSH server path skips compression entirely (handshake.client_args is None
    // in SSH mode), so the receiver tries to decode upstream's compressed token
    // stream as plain tokens and eventually misaligns onto a multiplex frame
    // boundary.
    if let Some(name) = &long_flags.compress_choice {
        // upstream: compat.c:228 get_nni_by_name() - the lookup is case-insensitive.
        match protocol::CompressionAlgorithm::parse(&name.to_ascii_lowercase()) {
            Ok(algo) => config.connection.compress_choice = Some(algo),
            Err(e) => {
                write_server_error(
                    stderr,
                    program_brand,
                    format!("invalid compression algorithm '{name}': {e}"),
                );
                return 1;
            }
        }
    }
    // upstream: options.c:831-832 - `--compress-threads` sizes the sender's
    // compression worker pool.
    if let Some(threads) = &long_flags.compress_threads {
        match super::super::execution::parse_compress_threads(std::ffi::OsStr::new(threads)) {
            Ok(threads) => config.connection.compression_threads = threads,
            Err(msg) => {
                write_server_error(stderr, program_brand, msg.text().to_owned());
                return 1;
            }
        }
    }

    // upstream: options.c:3485-3489 - the client forwards its raw, unclamped
    // `do_compression_level`; token.c:55 init_compression_level() clamps it
    // only once the codec is known.
    if let Some(value) = &long_flags.compression_level {
        match value.trim().parse::<i32>() {
            Ok(level) => {
                config.connection.compression_level =
                    Some(compress::zlib::CompressionLevel::from_signed(level));
            }
            Err(e) => {
                write_server_error(
                    stderr,
                    program_brand,
                    format!("invalid compression level '{value}': {e}"),
                );
                return 1;
            }
        }
    }

    // Deviation from upstream (oc-only hardening): engage the Landlock allowlist
    // on the receiver-side `--server` path before any token-loop work. The lsh.sh-style invocation
    // exercises upstream `chdir-symlink-race` and `bare-do-open-symlink-race`
    // tests that swap a destination subdir for a symlink pointing outside the
    // requested root; without a kernel-enforced ruleset the receiver follows
    // the symlink and chmod's a file outside the destination tree. We confine
    // the calling thread to the (already-canonicalised, pre-flight-mkdir'd)
    // destination root so any subsequent path-based syscall that escapes the
    // tree gets EACCES from the kernel.
    //
    // Apply only when the receiver actually has a destination root to confine
    // to: the sender role and stat-only invocations have no write target, and
    // engaging an empty allowlist would deny their reads. Landlock is
    // defence-in-depth here: every outcome degrades gracefully to the
    // confined *at* helpers, but a failed or weakened install is surfaced through
    // `surface_landlock_outcome` rather than silently dropped or (as an
    // earlier revision did) escalated into a hard refusal - the abort arm
    // was explicitly rejected in favour of degrade-visibly.
    if role == ServerRole::Receiver
        && let Some(dest) = config.args.last()
    {
        let dest_path = std::path::PathBuf::from(dest);
        if let Some(root) = landlock_root_for_dest(&dest_path) {
            use fast_io::landlock::{is_supported, restrict_to_paths};
            if !is_supported() {
                // AVAILABILITY, not failure: pre-5.13 kernels, a build
                // without the `landlock` feature, and every non-Linux
                // target land here. It is the normal state on those
                // hosts, so a warning would be noise - debug only, at
                // the level `--debug=landlock` reaches.
                logging::debug_log!(
                    Landlock,
                    1,
                    "landlock: unavailable on this kernel or build; SEC-1 *at* helpers remain the sole defense"
                );
            } else {
                let canonical_root = root.clone();
                let mut allowed = vec![root];

                // A remote files-from path (upstream
                // `options.c:3713-3714` -> server gets `--files-from <path>`)
                // sits outside the destination tree. The receiver
                // opens it in `forward_files_from_to_sender` to push
                // filenames back to the sender; the landlock allowlist
                // must include the file's parent or the open fails
                // with EACCES (observed as the
                // "Permission denied (os error 13)" branch when the
                // receiver reached the new forwarder).
                if let Some(path) = config.file_selection.files_from_path.as_deref()
                    && path != "-"
                {
                    let p = std::path::PathBuf::from(path);
                    if let Some(canon) = p
                        .canonicalize()
                        .ok()
                        .or_else(|| p.parent().and_then(|d| d.canonicalize().ok()))
                    {
                        allowed.push(canon);
                    }
                }

                // upstream: receiver.c:434 open_tmpfile() - an
                // operator `--temp-dir` may sit outside the destination,
                // even on another filesystem, and the receiver creates,
                // copies and unlinks its temp files there. Without it in
                // the allowlist every mkstemp fails EACCES. The path is
                // resolved the way the receiver resolves it: as given,
                // relative to the working directory.
                if let Some(canon) = config
                    .temp_dir
                    .as_deref()
                    .and_then(|dir| dir.canonicalize().ok())
                {
                    allowed.push(canon);
                }

                // upstream: syscall.c:158-163 symlink_optout_allowed() - with
                // --keep-dirlinks a change behind a destination symlink that
                // leaves the destination is refused unless --insecure-links
                // is given too, but the directory is listed in both cases
                // (--delete, delete.c). A target that may not be listed would
                // be an I/O error, and that stops the later deletions. So the
                // targets are writable with the opt-out and readable without
                // it. The rule for the destination covers those inside it.
                // Symlinks that appear during the transfer get no rule.
                let mut dirlink_reads = Vec::new();
                if config.flags.keep_dirlinks {
                    let mut targets = Vec::new();
                    collect_keep_dirlink_targets(&canonical_root, &mut targets);
                    if long_flags.insecure_links {
                        allowed.extend(targets);
                    } else {
                        targets.retain(|target| !target.starts_with(&canonical_root));
                        dirlink_reads = targets;
                    }
                }

                // upstream: backup.c:319-420 and receiver.c:867-914 - a
                // --backup-dir or absolute --partial-dir may sit outside
                // the destination; the receiver renames files into it and
                // creates it on first use, so it needs write rights.
                let anchors = landlock_anchors(&dest_path);
                let staging = config
                    .backup_dir
                    .iter()
                    .map(std::path::PathBuf::from)
                    .chain(
                        config
                            .partial_dir
                            .iter()
                            .filter(|p| p.is_absolute())
                            .cloned(),
                    );
                for dir in staging {
                    allowed.extend(
                        anchored_candidates(&dir, &anchors)
                            .iter()
                            .filter_map(|candidate| staging_write_root(candidate)),
                    );
                }

                let (mut readable, link_sources) =
                    alt_basis_roots(&config.reference_directories, &anchors);
                readable.append(&mut dirlink_reads);
                let allowed_refs: Vec<&std::path::Path> =
                    allowed.iter().map(std::path::PathBuf::as_path).collect();
                let readable_refs: Vec<&std::path::Path> =
                    readable.iter().map(std::path::PathBuf::as_path).collect();
                let link_source_refs: Vec<&std::path::Path> = link_sources
                    .iter()
                    .map(std::path::PathBuf::as_path)
                    .collect();
                let outcome = restrict_to_paths(&allowed_refs, &readable_refs, &link_source_refs);
                surface_landlock_outcome(&outcome, &canonical_root, &allowed_refs, &readable_refs);
            }
        }
    }

    // upstream: main.c:1453 `start_server()` ends in `exit_cleanup(0)`,
    // which on a clean exit just runs `close_all()` + `exit()`. The kernel
    // closes the inherited stdio descriptors as the process tears down, and
    // the peer (whether upstream rsync over SSH, lsh.sh, or `--rsh=fake_rsh`)
    // observes EOF on its read side without any half-close dance in our
    // userspace. `handle_goodbye()` (receiver/transfer/phases.rs:145 +
    // generator/transfer/goodbye.rs:47) has already exchanged NDX_DONE in
    // both directions before `run_server_fds` returns, so the protocol
    // handshake is complete; the only thing left is for the process to exit
    // and let the kernel close FDs.
    //
    // The previous flush + `shutdown_stdio_write` + `drain_stdin_until_eof`
    // sequence deadlocked under lsh.sh: shutdown(SHUT_WR) is ENOTSOCK on
    // pipes, the dup2(/dev/null) fallback only closes our copy of the pipe
    // FD (lsh.sh, the parent shell, still holds an inherited copy), so the
    // peer never sees EOF and the drain loops forever. Match upstream and
    // let process exit do the work.
    //
    // upstream: cleanup.c:304 `_exit_cleanup()` exits with the `RERR_*` the
    // failing site handed `exit_cleanup()`, never a flat 1. oc carries one
    // `io::Error` up instead of a per-site code, so the class is recovered with
    // the same mapping the client applies to its own local failures. The peer
    // learns the code from the `MSG_ERROR_EXIT` the transfer body already sent
    // (transfer::announce_error_exit); this is the process status the remote
    // shell reports on top of it.
    // upstream: main.c:1141 do_recv() - a server receiver forks into
    // receiver and generator once the file list is in.
    let fork_point = std::sync::Arc::new(core::server::ForkPoint::default());
    // upstream: log.c:626-636 - with `msgs2stderr` clear (protocol 28 and
    // older, compat.c:661-662) the fatal report is queued for the client, not
    // written here; the transfer calls this hook only in that case.
    let report_framed = std::sync::atomic::AtomicBool::new(false);
    let fatal_report = |error: &std::io::Error, _code: i32| {
        report_framed.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut report = Vec::new();
        let signalled = core::signal::shutdown_reason().is_some();
        report_server_failure(
            &mut report,
            program_brand,
            core::exit_code::server_who(role, &fork_point, error),
            error,
            signalled,
            false,
        );
        report
            .split_inclusive(|&byte| byte == b'\n')
            .map(<[u8]>::to_vec)
            .collect()
    };
    let give_up = {
        let fork_point = std::sync::Arc::clone(&fork_point);
        move |error: io::Error| end_without_transfer(program_brand, role, &fork_point, &error)
    };
    // The protocol stream is descriptor 1 itself, not the caller's handle.
    let _ = stdout;
    let outcome = core::session::run_server_fds(
        config,
        stdio.stdin,
        stdio.stdout,
        None,
        Some(std::sync::Arc::clone(&fork_point)),
        Some(&fatal_report),
        Box::new(give_up),
    );
    match outcome {
        // upstream: cleanup.c:229-237 - a clean finish still exits with the
        // code the accumulated io_error bits select (23/24/25).
        Ok(stats) => {
            let (io_error, got_xfer_error) = match stats {
                ServerStats::Receiver(s) => (s.io_error, s.got_xfer_error),
                ServerStats::Generator(s) => (s.io_error, s.got_xfer_error),
            };
            core::exit_code::io_error_exit_code(io_error, got_xfer_error).unwrap_or(0)
        }
        Err(e) => {
            // upstream: io.c:2069 - an exit the peer asked for with
            // MSG_ERROR_EXIT re-enters _exit_cleanup() with a negative line, so
            // log_exit() prints nothing (cleanup.c:242-247) and the process
            // leaves with the peer's code.
            if let Some(code) = core::server::remote_exit_code(&e) {
                return code;
            }
            let signalled = core::signal::shutdown_reason().is_some();
            let report_framed = report_framed.load(std::sync::atomic::Ordering::Relaxed);
            // A signal exits with RERR_SIGNAL first (io.c:619-624), which is
            // announced. The report goes to stderr only when the generator's
            // messages are not framed (log.c:626).
            if !signalled
                && let Some(generator_read) = read_until_receiver_ended(role, &fork_point, &e)
            {
                if !report_framed {
                    for line in
                        core::exit_code::generator_eof_report_lines(generator_read, program_brand)
                    {
                        let _ = stderr.write_all(&line);
                    }
                }
                return core::exit_code::ExitCode::StreamIo.as_i32();
            }
            // upstream: rsync.c:1074-1082 who_am_i() - a receiving server is the
            // lone `Receiver` until do_recv() forks (main.c:1141).
            let who = core::exit_code::server_who(role, &fork_point, &e);
            if report_framed {
                return report_server_failure(
                    &mut std::io::sink(),
                    program_brand,
                    who,
                    &e,
                    signalled,
                    false,
                );
            }
            report_server_failure(stderr, program_brand, who, &e, signalled, false)
        }
    }
}

/// How much the generator of a forked server has read, if `error` ends its receiver
/// without a word. The generator then reports the end of the error pipe.
///
/// upstream: cleanup.c _exit_cleanup() - a receiver that dies with one of the
/// unannounced codes flushes none of its queued messages; io.c whine_about_eof().
/// A timeout is not one of them: io.c check_timeout() returns early in the receiver,
/// so it is the generator that times out, and it exits with its own code.
fn read_until_receiver_ended(
    role: core::server::ServerRole,
    fork_point: &core::server::ForkPoint,
    error: &io::Error,
) -> Option<u64> {
    use core::exit_code::ExitCode;

    let code = core::exit_code::cause_line_exit_code(error)
        .unwrap_or_else(|| ExitCode::from_io_error(error));
    let silent = role == core::server::ServerRole::Receiver
        && code != ExitCode::Timeout
        && core::exit_code::receiver_exit_is_unannounced(code);
    fork_point.total_read_at_fork().filter(|_| silent)
}

/// Ends the process with `error` while the transfer is stuck in a call that cannot
/// be cancelled. As with a second signal, the temporary files are finished first.
fn end_without_transfer(
    brand: Brand,
    role: core::server::ServerRole,
    fork_point: &core::server::ForkPoint,
    error: &io::Error,
) {
    core::signal::CleanupManager::global().finalize_partials();
    let who = core::exit_code::server_who(role, fork_point, error);
    let signalled = core::signal::shutdown_reason().is_some();
    let mut report = Vec::new();
    let code = report_server_failure(&mut report, brand, who, error, signalled, false);
    write_within(report, io::stderr(), std::time::Duration::from_secs(1));
    std::process::exit(code)
}

/// Writes `report` to `sink`, but waits no longer than `limit` for it. A client that
/// takes nothing from standard output may take nothing from standard error either.
fn write_within(
    report: Vec<u8>,
    mut sink: impl Write + Send + 'static,
    limit: std::time::Duration,
) {
    let (done, written) = std::sync::mpsc::channel();
    // Without the thread the report is lost, and the wait ends at once.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = sink.write_all(&report);
        let _ = done.send(());
    });
    let _ = written.recv_timeout(limit);
}

/// Reports the failure that ended a server transfer and returns the exit code.
///
/// A pending signal wins over whatever error the transfer was unwinding with:
/// upstream's handle_kill_signal() calls exit_cleanup(RERR_SIGNAL) itself, so
/// log_exit() prints the bare trailer and no cause line, even when the code
/// path it interrupted had one to print.
///
/// upstream: io.c:619-624 handle_kill_signal(), log.c:1220-1246 log_exit()
fn report_server_failure<Err: Write>(
    stderr: &mut Err,
    brand: Brand,
    who: Role,
    error: &std::io::Error,
    signalled: bool,
    cause_reported: bool,
) -> i32 {
    if signalled {
        let code = core::exit_code::ExitCode::Signal;
        write_exit_trailer(stderr, brand, who, code);
        return code.as_i32();
    }
    if let Some(code) = core::exit_code::cause_line_exit_code(error) {
        if !cause_reported {
            write_fatal_cause(stderr, brand, who, error, code);
        }
        return code.as_i32();
    }
    let exit_code = core::exit_code::ExitCode::from_io_error(error);
    // upstream: receiver.c:690-692 and the other RERR_FILEIO sites of
    // the receive path print their own line first; log_exit() then
    // prints only the code's description (cleanup.c:269), under the role of
    // the process that hit it: 3.5.2 ends a failed write with
    // `error in file IO (code 11) at receiver.c(660) [receiver=3.5.2]`.
    if matches!(
        core::server::temp_guard::CommitDisposition::of(error),
        core::server::temp_guard::CommitDisposition::Abort(_)
    ) {
        write_exit_trailer(stderr, brand, who, exit_code);
    } else {
        let text = format!("server error: {error}");
        write_server_error_with_code(stderr, brand, exit_code, text);
    }
    exit_code.as_i32()
}

/// Prints log_exit()'s trailer for `code` alone, naming the process that hit it.
///
/// upstream: log.c:1220-1246 log_exit()
fn write_exit_trailer<Err: Write>(
    stderr: &mut Err,
    brand: Brand,
    role: Role,
    code: core::exit_code::ExitCode,
) {
    let trailer = rsync_error!(code.as_i32(), "{}", code.description())
        .with_role(role)
        .with_brand(brand);
    if let Ok(line) = trailer.to_line_bytes() {
        let _ = stderr.write_all(&line);
    }
}

/// Derives upstream's `stdout_format_has_i` from the `--log-format` the client
/// forwarded, and records it on `info`.
///
/// `%i` sets `has_i = 1` (itemize significant items); `%I` sets `has_i = 2`, the
/// `-ii` level that also itemizes unchanged entries - the client forwards
/// `--log-format=%i%I` for `-ii`, so a server that sees `%I` must emit those
/// rows too.
///
/// Both `InfoFlags::itemize` and `InfoFlags::out_format_forwards_i` come out
/// of this one parse because upstream has one variable. The distinction in oc is
/// only about who set it - a client's own `--out-format` versus a forwarded
/// `--log-format` - and every reader of upstream's `stdout_format_has_i` must
/// see the same answer either way. The readers are the generator's itemize
/// decision (generator.c:671-672), the receiver's `created directory` notice
/// (main.c:883, which a server receiver reaches through main.c:1362) and its
/// `failed verification` warning (receiver.c:1530); the latter two were silent
/// on a server under a client's `-i` while `out_format_forwards_i` stayed unset.
///
/// # Upstream Reference
///
/// - `options.c:2967-2971` - the server's `--log-format` parse sets
///   `stdout_format_has_i`.
/// - `options.c:3500-3503` - `server_options()` forwards `%i%I` for `-ii`.
fn apply_log_format_itemize(fmt: &str, info: &mut core::server::InfoFlags) {
    if fmt.contains("%i") || fmt.contains("%I") {
        info.itemize = true;
        info.out_format_forwards_i = true;
    }
    if fmt.contains("%I") {
        info.itemize_unchanged = true;
    }
}

/// Collects the canonical directory targets of pre-existing destination
/// symlink-to-directory entries for the Landlock rules of a receiver that runs
/// with `--keep-dirlinks`: writable with `--insecure-links`, readable without.
///
/// Walks the real directory structure beneath `root` without descending into
/// symlinks (avoiding loops); each symlink whose target resolves to a directory
/// contributes its canonical path. The walk is bounded in depth and total
/// entries so a hostile or pathological destination tree cannot stall receiver
/// startup.
fn collect_keep_dirlink_targets(root: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    const MAX_DEPTH: usize = 32;
    const MAX_ENTRIES: usize = 100_000;

    let mut seen: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
    let mut stack: Vec<(std::path::PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                return;
            }
            let path = entry.path();
            // Classify without following the symlink so loops are impossible.
            let Ok(lst) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if lst.file_type().is_symlink() {
                // A symlink that resolves to a directory is a kept dirlink;
                // allowlist its canonical target so writes through it succeed.
                if let Ok(canon) = std::fs::canonicalize(&path)
                    && std::fs::metadata(&canon).is_ok_and(|m| m.file_type().is_dir())
                    && seen.insert(canon.clone())
                {
                    out.push(canon);
                }
            } else if lst.file_type().is_dir() {
                stack.push((path, depth + 1));
            }
        }
    }
}

/// Applies `--fake-super` to the server config.
///
/// upstream: options.c:705 `{"fake-super", 0, POPT_ARG_VAL, &am_root, -1, 0,
/// 0}` - the option sets `am_root = -1` on whichever side was given it and is
/// never sent over the wire ("only affects the side where the option is used",
/// rsync.1). `server_options()` therefore never emits it, and a server sees it
/// only because the operator put it on the server command line:
/// `--rsync-path='rsync --fake-super'`, or a wrapper's rsync-path shim.
///
/// It matters for both roles: a receiver records ownership and rdev into the
/// `user.rsync.%stat` xattr instead of the inode (rsync.c `set_file_attrs()`),
/// and a sender reads that xattr back so an unprivileged tree still presents
/// devices and specials in the file list.
///
/// `None` (the flag absent) leaves the value alone, so a daemon module's
/// `fake super = yes` (clientserver.c:1238) is never cleared by a server
/// argv that simply did not mention it.
pub(super) fn apply_fake_super(config: &mut core::server::ServerConfig, fake_super: Option<bool>) {
    if let Some(fake_super) = fake_super {
        config.fake_super = fake_super;
    }
}

/// Applies value-bearing flags to the server config, returning early on parse errors.
fn apply_value_flags<Err: Write>(
    config: &mut core::server::ServerConfig,
    long_flags: &super::flags::ServerLongFlags,
    stderr: &mut Err,
    brand: Brand,
) -> Result<(), i32> {
    if let Some(seed_str) = &long_flags.checksum_seed {
        match parse_server_checksum_seed(seed_str) {
            Ok(seed) => config.checksum_seed = Some(seed),
            Err(msg) => {
                write_server_error(stderr, brand, msg);
                return Err(1);
            }
        }
    }

    // upstream: options.c:2379-2383 - a bad popt value is reported as
    // "on remote machine: <option>: <popt error>" and exits RERR_SYNTAX.
    if let Some(value) = &long_flags.protocol {
        match parse_popt_int(value) {
            Ok(version) => config.protocol_arg = Some(version),
            Err(reason) => {
                write_server_error(
                    stderr,
                    brand,
                    format!("on remote machine: --protocol={value}: {reason}"),
                );
                return Err(1);
            }
        }
    }

    if let Some(algo_str) = &long_flags.checksum_choice {
        // upstream: checksum.c:214-223 parse_checksum_choice() - the spec splits
        // on its first `,` into the transfer sum and the whole-file sum, and
        // checksum.c:154-159 resolves an empty or `auto` transfer name to md5.
        let transfer = algo_str.split(',').next().unwrap_or(algo_str);
        let parsed = if transfer.is_empty() || transfer.eq_ignore_ascii_case("auto") {
            Ok(protocol::ChecksumAlgorithm::MD5)
        } else {
            protocol::ChecksumAlgorithm::parse(transfer)
        }
        .and_then(|transfer| {
            protocol::ChecksumAlgorithm::parse_file_choice(algo_str).map(|file| (transfer, file))
        });
        match parsed {
            Ok((transfer, file)) => {
                config.checksum_choice = Some(transfer);
                config.file_checksum_choice = file;
            }
            Err(e) => {
                write_server_error(stderr, brand, format!("invalid --checksum-choice: {e}"));
                return Err(1);
            }
        }
    }

    // upstream: options.c:3517-3518 - the client re-emits `-B%u` to the server,
    // and options.c:2076-2086 parses it back into the same `block_size` global
    // the client used. Without this the server receiver's generator silently
    // fell back to the square-root heuristic, so every `--block-size` transfer
    // over the wire produced a different block signature and a different
    // matched/literal split than upstream.
    if let Some(size_str) = &long_flags.block_size {
        match core::server::config::parse_block_size_arg(size_str, config.protocol) {
            Ok(size) => config.block_size = size,
            Err(msg) => {
                write_server_error(stderr, brand, msg);
                return Err(1);
            }
        }
    }

    if let Some(size_str) = &long_flags.min_size {
        match parse_server_size_limit(size_str, "--min-size") {
            Ok(size) => config.file_selection.min_file_size = Some(size),
            Err(msg) => {
                write_server_error(stderr, brand, msg);
                return Err(1);
            }
        }
    }

    if let Some(size_str) = &long_flags.max_size {
        match parse_server_size_limit(size_str, "--max-size") {
            Ok(size) => config.file_selection.max_file_size = Some(size),
            Err(msg) => {
                write_server_error(stderr, brand, msg);
                return Err(1);
            }
        }
    }

    // upstream: options.c:3609-3614 - server_options() forwards `--modify-window=NUM`.
    // The receiver's quick-check honours it via same_time() so files within
    // the window are not needlessly re-transferred over the network.
    if let Some(window_str) = &long_flags.modify_window {
        match super::super::execution::parse_modify_window_argument(std::ffi::OsStr::new(
            window_str,
        )) {
            Ok(window) => {
                config.file_selection.modify_window = ::metadata::ModifyWindow::from_secs(window);
            }
            Err(msg) => {
                write_server_error(stderr, brand, msg.text().to_owned());
                return Err(1);
            }
        }
    }

    // upstream: options.c:2395-2406 - the server runs the same `parse_arguments`
    // max-alloc block as the client, so a peer-forwarded `--max-alloc` is parsed
    // and applied to the local allocator, and a forwarded zero resolves to this
    // side's own ceiling instead of disabling it.
    if let Some(alloc_str) = &long_flags.max_alloc {
        match super::super::execution::parse_max_alloc_argument(std::ffi::OsStr::new(alloc_str)) {
            Ok(limit) => {
                if let Ok(limit_usize) = usize::try_from(limit) {
                    // upstream: options.c:2400-2407 - the server rewrites its own
                    // `max_alloc` global from the forwarded `--max-alloc`, which
                    // bounds the xattr datum decoders on the receive path
                    // (util2.c:75).
                    protocol::set_max_alloc(limit_usize);
                    let cfg = engine::local_copy::GlobalBufferPoolConfig {
                        byte_budget: Some(limit_usize),
                        ..engine::local_copy::GlobalBufferPoolConfig::default()
                    };
                    let _ = engine::local_copy::init_global_buffer_pool(cfg);
                }
            }
            Err(message) => {
                // `text()` not `to_string()`: the latter is the fully rendered
                // client diagnostic, which `write_server_error` would then wrap
                // in a second "rsync error: ... (code N)" envelope. Every sibling
                // branch here passes the bare text.
                write_server_error(stderr, brand, message.text().to_owned());
                return Err(1);
            }
        }
    }

    // upstream: options.c:2320-2350 - each value is validated where it
    // appears and assigns `stop_at_utime`, so the last valid one wins.
    for option in &long_flags.stop_options {
        let parsed = match option {
            StopOption::At(when) => parse_server_stop_at(&when.to_string_lossy()),
            StopOption::After(mins) => parse_server_stop_after(&mins.to_string_lossy()),
        };
        match parsed {
            Ok(deadline) => config.stop_at = Some(deadline),
            Err(msg) => {
                write_server_error(stderr, brand, msg);
                return Err(1);
            }
        }
    }

    // upstream: options.c:3562-3566 - a client asked for `--max-delete=0`
    // forwards `--max-delete=-1`, and options.c:2759-2762 clamps any negative
    // value back to 0 ("no deletions") on the receiving side.
    if let Some(max_del_str) = &long_flags.max_delete {
        match parse_max_delete_argument(OsStr::new(max_del_str)) {
            Ok(limit) => config.deletion.max_delete = Some(limit),
            Err(_) => {
                write_server_error(
                    stderr,
                    brand,
                    format!("invalid --max-delete value '{max_del_str}'"),
                );
                return Err(1);
            }
        }
    }

    // upstream: options.c:3530 - the client forwards `--bwlimit=%d` (whole KiB)
    // to the server. It paces its own outbound writes in either role
    // (io.c:1022-1023, 1049-1050): file data as the sender, requests and block
    // checksums as the receiving side. Parse with the `--bwlimit` KiB default suffix
    // (options.c:2118) and carry the rate onto the connection so the transfer
    // body installs the limiter.
    if let Some(bwlimit_str) = &long_flags.bwlimit {
        match bandwidth::parse_bandwidth_limit(bwlimit_str) {
            Ok(components) => {
                if components.rate().is_some() {
                    config.connection.bwlimit = Some(components);
                }
            }
            Err(e) => {
                write_server_error(stderr, brand, format!("invalid --bwlimit: {e}"));
                return Err(1);
            }
        }
    }

    if let Some(depth_str) = &long_flags.io_uring_depth {
        match depth_str.parse::<u32>() {
            Ok(parsed) => match fast_io::validate_io_uring_depth(parsed) {
                Ok(depth) => config.write.io_uring_depth = Some(depth),
                Err(e) => {
                    write_server_error(
                        stderr,
                        brand,
                        format!("invalid --io-uring-depth value '{depth_str}': {e}"),
                    );
                    return Err(1);
                }
            },
            Err(_) => {
                write_server_error(
                    stderr,
                    brand,
                    format!("invalid --io-uring-depth value '{depth_str}'"),
                );
                return Err(1);
            }
        }
    }

    Ok(())
}

/// Prints a refused server argv as 3.5.1 does: option_error()'s line, then
/// the RERR_SYNTAX trailer.
///
/// upstream: options.c:982 `rprintf(FERROR, RSYNC_NAME ": %s", err_buf)`, then
/// main.c:2128 `exit_cleanup(RERR_SYNTAX)`. The trailer's role is `client`
/// until `--server` has been parsed, because am_server is set by that option,
/// and `am_starting_up` is still set either way (rsync.c:1076-1077).
///
/// The server writes this before multiplexing starts, so log.c:691 escapes it
/// through filtered_fwrite(.., !allow_8bit_chars, ..): a control byte in the
/// refused token prints as `\#ooo`.
fn write_argv_refusal<Err: Write>(stderr: &mut Err, brand: Brand, refusal: &ArgvRefusal) {
    let _ = logging::escape::write_terminal_line(
        stderr,
        &format!("{}: {}", brand.client_program_name(), refusal.text),
    );
    let role = Role::who_am_i(refusal.after_server, false, ProcessPhase::StartingUp);
    let trailer = exit_trailer(SYNTAX_ERROR, role);
    let mut sink = MessageSink::with_brand(&mut *stderr, brand);
    if super::super::write_message(&trailer, &mut sink).is_err() {
        let _ = writeln!(sink.writer_mut(), "{trailer}");
    }
}

fn write_server_error<Err: Write>(stderr: &mut Err, brand: Brand, text: impl fmt::Display) {
    write_server_error_with_code(stderr, brand, core::exit_code::ExitCode::Syntax, text);
}

/// Prints a fatal failure as upstream's remote-shell server does: the cause on
/// its own line on stderr, then log_exit()'s trailer for `code` naming the
/// process that hit it.
///
/// upstream: log.c:626 rwrite() keeps an FERROR on stderr under
/// `msgs2stderr == 2`, log.c:1220-1246 log_exit()
fn write_fatal_cause<Err: Write>(
    stderr: &mut Err,
    brand: Brand,
    role: Role,
    cause: &std::io::Error,
    code: core::exit_code::ExitCode,
) {
    // upstream: log.c:691 escapes the cause line, which names a path.
    for line in core::exit_code::fatal_report_lines(cause, code, role, brand) {
        let line = line.strip_suffix(b"\n").unwrap_or(&line);
        let _ = logging::escape::write_terminal_line_bytes(stderr, line);
    }
}

/// Renders a server-side `rsync error:` trailer carrying an explicit `RERR_*`.
///
/// upstream: log.c:1220 `log_exit()` prints the code the process is exiting with,
/// so a transfer-body failure must not be labelled `(code 1)` while the process
/// leaves with a different status.
fn write_server_error_with_code<Err: Write>(
    stderr: &mut Err,
    brand: Brand,
    code: core::exit_code::ExitCode,
    text: impl fmt::Display,
) {
    let mut sink = MessageSink::with_brand(stderr, brand);
    // upstream: log.c:691 - the cause can echo an option value.
    sink.set_terminal_escaping(true);
    let mut message = rsync_error!(code.as_i32(), "{}", text);
    message = message.with_role(Role::Server);
    if super::super::write_message(&message, &mut sink).is_err() {
        let _ = writeln!(sink.writer_mut(), "{text}");
    }
}

#[cfg(test)]
mod failure_report_tests {
    use super::*;

    /// WHY: this report is written when nothing else can end the process. If a full
    /// pipe could hold it up, `--timeout` would hang after all.
    #[test]
    fn a_report_that_nobody_takes_does_not_hold_the_process_up() {
        struct Full(std::sync::mpsc::Receiver<()>);
        impl Write for Full {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let _ = self.0.recv();
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (_never_read, full) = std::sync::mpsc::channel();
        let limit = std::time::Duration::from_millis(1);
        write_within(b"report".to_vec(), Full(full), limit);
    }

    /// WHY: a user who set `--timeout` looks for exit 30. After the fork point the
    /// server reported every timeout as a closed connection, exit 12.
    ///
    /// upstream: io.c check_timeout() leaves the timeout to the generator.
    #[test]
    fn a_timeout_after_the_fork_is_not_a_closed_connection() {
        use core::server::{ForkPoint, ServerRole};

        let fork_point = ForkPoint::default();
        let ended = |role, kind: io::ErrorKind| {
            read_until_receiver_ended(role, &fork_point, &kind.into())
        };
        let closed = io::ErrorKind::ConnectionReset;
        assert_eq!(ended(ServerRole::Receiver, closed), None, "one process");
        fork_point.mark(7);
        assert_eq!(ended(ServerRole::Receiver, closed), Some(7));
        assert_eq!(ended(ServerRole::Receiver, io::ErrorKind::TimedOut), None);
        assert_eq!(ended(ServerRole::Generator, closed), None);
    }

    /// A signal that arrives while a failure with its own cause line is
    /// unwinding reports the signal alone: handle_kill_signal() exits with
    /// RERR_SIGNAL before the interrupted site prints anything.
    ///
    /// upstream: io.c:619-624, log.c:1220-1246
    #[test]
    fn a_signal_reports_only_its_trailer_over_a_pending_cause() {
        let pending = protocol::malloc_failure("[receiver] exceeded --max-alloc=1048576 setting");

        let mut unsignalled = Vec::new();
        let code = report_server_failure(
            &mut unsignalled,
            Brand::Upstream,
            Role::Generator,
            &pending,
            false,
            false,
        );
        let unsignalled = String::from_utf8(unsignalled).expect("utf-8");
        assert_eq!(code, 22);
        assert!(
            unsignalled.starts_with("[receiver] exceeded --max-alloc"),
            "the fixture's failure prints a cause line of its own:\n{unsignalled}"
        );

        let mut signalled = Vec::new();
        let code = report_server_failure(
            &mut signalled,
            Brand::Upstream,
            Role::Generator,
            &pending,
            true,
            false,
        );
        let signalled = String::from_utf8(signalled).expect("utf-8");
        assert_eq!(code, 20);
        assert_eq!(signalled.lines().count(), 1, "{signalled}");
        assert!(
            signalled.starts_with("rsync error: received SIGINT, SIGTERM, or SIGHUP (code 20) at "),
            "{signalled}"
        );
        assert!(signalled.contains("[generator="), "{signalled}");
    }

    /// A server's protocol refusal is its bare line, then log_exit()'s
    /// RERR_PROTOCOL trailer, and the process exits 2.
    ///
    /// upstream: rsync.c:444-447, log.c:1220-1246
    #[test]
    fn a_protocol_refusal_prints_its_bare_line_then_the_code_2_trailer() {
        let refusal = protocol::protocol_violation(
            "received request to transfer non-regular file: 1 [sender]",
        );
        let mut stderr = Vec::new();
        let code = report_server_failure(
            &mut stderr,
            Brand::Upstream,
            Role::Sender,
            &refusal,
            false,
            false,
        );
        let stderr = String::from_utf8(stderr).expect("utf-8");
        assert_eq!(code, 2);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 2, "{stderr}");
        assert_eq!(
            lines[0],
            "received request to transfer non-regular file: 1 [sender]"
        );
        assert!(
            lines[1].starts_with("rsync error: protocol incompatibility (code 2) at "),
            "{stderr}"
        );
    }

    /// A server refuses an unknown option before multiplexing, so its line
    /// goes to stderr through log.c:691 filtered_fwrite(): rsync 3.5.2 prints
    /// `rsync: on remote machine: --bo\#001gus: unknown option`.
    #[test]
    fn an_argv_refusal_escapes_a_control_byte_in_the_token() {
        let refusal = ArgvRefusal {
            text: "on remote machine: --bo\u{1}gus: unknown option".to_owned(),
            after_server: true,
        };
        let mut stderr = Vec::new();
        write_argv_refusal(&mut stderr, Brand::Upstream, &refusal);
        let stderr = String::from_utf8(stderr).expect("utf-8");
        assert_eq!(
            stderr.lines().next(),
            Some("rsync: on remote machine: --bo\\#001gus: unknown option"),
            "{stderr:?}"
        );
        assert_eq!(stderr.lines().count(), 2, "{stderr:?}");
    }

    /// A server's own error cause can echo an option value; log.c:691
    /// escapes it on the server's stderr like any other line.
    #[test]
    fn a_server_error_escapes_a_control_byte_in_its_cause() {
        let mut stderr = Vec::new();
        write_server_error(
            &mut stderr,
            Brand::Upstream,
            "--min-size=1\u{1}k is invalid",
        );
        let stderr = String::from_utf8(stderr).expect("utf-8");
        assert!(!stderr.contains('\u{1}'), "{stderr:?}");
        assert!(
            stderr.contains("--min-size=1\\#001k is invalid"),
            "{stderr:?}"
        );
    }

    /// A fatal cause line is one rprintf(), escaped on the server's stderr by
    /// log.c:691; its trailer keeps its own line.
    #[test]
    fn a_fatal_cause_escapes_a_control_byte() {
        let refusal = protocol::protocol_violation(
            "received request to transfer non-regular file: \u{1} [sender]",
        );
        let mut stderr = Vec::new();
        let code = report_server_failure(
            &mut stderr,
            Brand::Upstream,
            Role::Sender,
            &refusal,
            false,
            false,
        );
        let stderr = String::from_utf8(stderr).expect("utf-8");
        assert_eq!(code, 2);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 2, "{stderr:?}");
        assert_eq!(
            lines[0],
            "received request to transfer non-regular file: \\#001 [sender]"
        );
    }
}

#[cfg(test)]
mod log_format_itemize_tests {
    use super::apply_log_format_itemize;
    use core::server::InfoFlags;

    fn derive(fmt: &str) -> InfoFlags {
        let mut info = InfoFlags::default();
        apply_log_format_itemize(fmt, &mut info);
        info
    }

    /// A forwarded `%i` is upstream's `stdout_format_has_i = 1`, and every
    /// reader of that variable must see it - not only the generator's itemize
    /// decision. The receiver's `created directory` notice (main.c:883) and
    /// its `failed verification` warning (receiver.c:1530) both read it through
    /// `out_format_forwards_i`, and were silent on a server under a client's
    /// `-i` while only `itemize` was set.
    #[test]
    fn percent_i_sets_both_readers_of_stdout_format_has_i() {
        let info = derive("%i %n%L");
        assert!(info.itemize, "%i must drive generator itemize output");
        assert!(
            info.out_format_forwards_i,
            "%i is stdout_format_has_i: the receiver's gates must see it too"
        );
        assert!(
            !info.itemize_unchanged,
            "one %i is has_i == 1, not the -ii level"
        );
    }

    /// `-ii` forwards `%i%I`; the extra `%I` is `has_i > 1`, which additionally
    /// itemizes unchanged entries.
    ///
    /// upstream: options.c:3500-3503 `server_options()`, generator.c:671-672.
    #[test]
    fn percent_i_uppercase_adds_the_unchanged_level() {
        let info = derive("%i%I");
        assert!(info.itemize);
        assert!(info.out_format_forwards_i);
        assert!(info.itemize_unchanged);
    }

    /// A format with no `%i`/`%I` leaves `stdout_format_has_i` at 0, so an
    /// `--out-format` that drops `%i` suppresses the gates even under `-i` -
    /// the divergence `out_format_forwards_i` exists to capture.
    #[test]
    fn a_format_without_i_leaves_every_flag_clear() {
        assert_eq!(derive("%n%L"), InfoFlags::default());
    }
}

#[cfg(test)]
mod landlock_root_tests {
    use std::fs;

    use super::landlock_root_for_dest;

    /// The receiver's `mkstemp` targets the destination's own directory, so the
    /// allowlist root must be a directory in every shape the operand can take.
    /// The existing-file row is the regression: `canonicalize()` succeeds on the
    /// file, and a Landlock rule over a regular file grants that file alone, so
    /// returning the operand there denies the sibling temp with `EACCES`.
    #[test]
    fn root_is_the_written_directory_for_every_operand_shape() {
        let scratch = test_support::create_tempdir();
        let dir = scratch.path().join("dest");
        fs::create_dir(&dir).unwrap();
        let existing_file = dir.join("f.bin");
        fs::write(&existing_file, b"basis").unwrap();
        let absent = dir.join("not-yet.bin");

        let canonical_dir = fs::canonicalize(&dir).unwrap();

        assert_eq!(
            landlock_root_for_dest(&dir).as_ref(),
            Some(&canonical_dir),
            "a directory operand is its own root"
        );
        assert_eq!(
            landlock_root_for_dest(&existing_file).as_ref(),
            Some(&canonical_dir),
            "an existing destination file must resolve to its parent directory"
        );
        assert_eq!(
            landlock_root_for_dest(&absent).as_ref(),
            Some(&canonical_dir),
            "a not-yet-created destination keeps resolving to its parent"
        );
    }
}

#[cfg(all(test, unix))]
mod keep_dirlink_target_tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::collect_keep_dirlink_targets;

    /// A destination symlink resolving to a directory contributes its canonical
    /// target so the Landlock rules can cover it; a symlink-to-file and a plain
    /// directory contribute nothing.
    #[test]
    fn collects_only_symlink_to_dir_targets() {
        let scratch = test_support::create_tempdir();
        let root = scratch.path().join("dest");
        fs::create_dir(&root).unwrap();

        // A symlink-to-directory whose target lives outside the dest root.
        let outside = scratch.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, root.join("dlink")).unwrap();

        // A symlink-to-file (not a dirlink) and a plain directory: neither is a
        // kept dirlink target.
        let file = scratch.path().join("f.txt");
        fs::write(&file, b"x").unwrap();
        symlink(&file, root.join("flink")).unwrap();
        fs::create_dir(root.join("realdir")).unwrap();

        let mut out = Vec::new();
        collect_keep_dirlink_targets(&root, &mut out);

        let canon_outside = fs::canonicalize(&outside).unwrap();
        assert!(
            out.contains(&canon_outside),
            "the symlink-to-directory target must be allowlisted: {out:?}"
        );
        assert_eq!(
            out.len(),
            1,
            "only the symlink-to-directory contributes a target: {out:?}"
        );
    }

    /// A nested symlink-to-directory (below the root) is also collected, since
    /// upstream follows kept dirlinks at any depth.
    #[test]
    fn collects_nested_symlink_to_dir_targets() {
        let scratch = test_support::create_tempdir();
        let root = scratch.path().join("dest");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let outside = scratch.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, sub.join("dlink")).unwrap();

        let mut out = Vec::new();
        collect_keep_dirlink_targets(&root, &mut out);

        let canon_outside = fs::canonicalize(&outside).unwrap();
        assert!(
            out.contains(&canon_outside),
            "a nested kept-dirlink target must be allowlisted: {out:?}"
        );
    }
}

// A failed Landlock install degrades gracefully but VISIBLY. Each
// class below asserts its message at the intended gate AND its absence below
// it, by exact event count rather than substring presence - a `contains()`
// over a joined log cannot tell one emission from two, and cannot prove the
// below-gate arm emitted nothing at all.
//
// Soundness: `logging` state is thread-local and nextest runs one process per
// test, so each test's `init` + `drain_events` cannot observe a sibling.
#[cfg(test)]
mod landlock_surfacing_tests {
    use std::io;
    use std::path::Path;

    /// A staging dir that exists gets an exact rule; a missing one is covered
    /// through its nearest existing ancestor, and the widening is named on
    /// `--debug=landlock` only.
    #[test]
    fn a_missing_staging_dir_is_granted_through_its_nearest_ancestor_and_logged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().canonicalize().expect("canonical tempdir");
        let existing = base.join("bak");
        std::fs::create_dir(&existing).expect("mkdir bak");

        init(VerbosityConfig::default());
        logging::apply_debug_flag("landlock").expect("debug token parses");
        drain_events();
        assert_eq!(super::staging_write_root(&existing), Some(existing.clone()));
        assert_eq!(
            count_landlock_debug(&drain_events(), 1, "nearest existing ancestor"),
            0
        );

        let missing = base.join("missing/deeper");
        assert_eq!(super::staging_write_root(&missing), Some(base.clone()));
        let events = drain_events();
        assert_eq!(
            count_landlock_debug(&events, 1, &base.display().to_string()),
            1
        );

        init(VerbosityConfig::from_verbose_level(1));
        drain_events();
        assert_eq!(super::staging_write_root(&missing), Some(base));
        assert_eq!(
            count_landlock_debug(&drain_events(), 1, "nearest existing ancestor"),
            0,
            "plain -v must stay byte-identical to 3.5.1"
        );
    }

    #[test]
    fn the_filesystem_root_is_never_granted_for_a_missing_staging_dir() {
        let missing = Path::new("/oc-rsync-no-such-staging-dir/backups");
        assert!(!missing.exists());
        assert_eq!(super::staging_write_root(missing), None);
    }

    use fast_io::landlock::{EnforcementStatus, LandlockOutcome};
    use logging::{DebugFlag, DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    use super::surface_landlock_outcome;

    fn landlock_events(verbose_level: u8, outcome: &LandlockOutcome) -> Vec<DiagnosticEvent> {
        init(VerbosityConfig::from_verbose_level(verbose_level));
        drain_events();
        surface_landlock_outcome(
            outcome,
            Path::new("/srv/dest"),
            &[Path::new("/srv/dest")],
            &[Path::new("/srv/basis")],
        );
        drain_events()
    }
    fn landlock_events_with(token: &str, outcome: &LandlockOutcome) -> Vec<DiagnosticEvent> {
        init(VerbosityConfig::default());
        logging::apply_debug_flag(token).expect("debug token parses");
        drain_events();
        surface_landlock_outcome(
            outcome,
            Path::new("/srv/dest"),
            &[Path::new("/srv/dest")],
            &[Path::new("/srv/basis")],
        );
        drain_events()
    }

    fn count_warnings(events: &[DiagnosticEvent], needle: &str) -> usize {
        events
            .iter()
            .filter(|event| match event {
                DiagnosticEvent::Info { code, message, .. } => {
                    *code == LogCode::Warning && message.contains(needle)
                }
                DiagnosticEvent::Debug { .. } | DiagnosticEvent::Bytes { .. } => false,
            })
            .count()
    }

    fn count_landlock_debug(events: &[DiagnosticEvent], at: u8, needle: &str) -> usize {
        events
            .iter()
            .filter(|event| match event {
                DiagnosticEvent::Debug {
                    flag,
                    level,
                    message,
                    ..
                } => *flag == DebugFlag::Landlock && *level == at && message.contains(needle),
                DiagnosticEvent::Info { .. } | DiagnosticEvent::Bytes { .. } => false,
            })
            .count()
    }

    /// ERROR class: a genuine install failure is a warning, and a warning is
    /// not verbosity-gated - it must appear exactly once at verbosity 0, the
    /// level the pre-fix abort arm never let the operator see anything at.
    #[test]
    fn a_failed_install_warns_once_at_zero_verbosity() {
        let outcome = LandlockOutcome::Error(io::Error::other("planted failure"));
        let events = landlock_events(0, &outcome);

        assert_eq!(
            count_warnings(&events, "landlock: setup failed for root /srv/dest"),
            1,
            "a failed Landlock install must warn exactly once, got: {events:?}"
        );
        assert_eq!(
            events.len(),
            1,
            "the failure arm must emit nothing besides its warning: {events:?}"
        );
    }

    /// ERROR class, sibling producer: a ruleset the kernel accepted but did
    /// not enforce is a vanished defence layer, warned like a failed install.
    #[test]
    fn a_not_enforced_ruleset_warns_once_at_zero_verbosity() {
        let outcome = LandlockOutcome::Enforced(EnforcementStatus::NotEnforced);
        let events = landlock_events(0, &outcome);

        assert_eq!(
            count_warnings(&events, "NOT enforced for root /srv/dest"),
            1,
            "an unenforced ruleset must warn exactly once, got: {events:?}"
        );
    }

    /// ERROR-adjacent: `Unavailable` here means the probe said yes and the
    /// install then said no - an anomaly, not the normal old-kernel state
    /// (which never reaches the install; see the `!is_supported()` arm).
    #[test]
    fn an_unavailable_race_warns_once_at_zero_verbosity() {
        let events = landlock_events(0, &LandlockOutcome::Unavailable);

        assert_eq!(
            count_warnings(&events, "probe positive"),
            1,
            "the probe/install race must warn exactly once, got: {events:?}"
        );
    }

    /// AVAILABILITY class: partial enforcement is the expected state on a
    /// 5.13-6.6 kernel, so it must be silent below the debug gate and appear
    /// exactly once at it (`-vvv` sets RECV to 1; `-vv` does not).
    #[test]
    fn partial_enforcement_is_debug_gated() {
        let outcome = LandlockOutcome::Enforced(EnforcementStatus::PartiallyEnforced);

        let below = landlock_events(5, &outcome);
        assert!(
            below.is_empty(),
            "partial enforcement is availability, not failure - no -v count \
             may print it, got: {below:?}"
        );

        let at_gate = landlock_events_with("landlock", &outcome);
        assert_eq!(
            count_landlock_debug(&at_gate, 1, "partially enforced over 1 root(s)"),
            1,
            "partial enforcement must surface exactly once under --debug=landlock, \
             got: {at_gate:?}"
        );
        assert_eq!(
            count_warnings(&at_gate, "landlock"),
            0,
            "partial enforcement must never escalate to a warning: {at_gate:?}"
        );
    }

    /// Success control: full enforcement warns nowhere and rides the same
    /// debug gate, so the warning assertions above cannot be satisfied by an
    /// unconditional emitter.
    #[test]
    fn full_enforcement_never_warns_and_is_debug_gated() {
        let outcome = LandlockOutcome::Enforced(EnforcementStatus::FullyEnforced);

        let below = landlock_events(5, &outcome);
        assert!(
            below.is_empty(),
            "no -v count may print an oc-only line 3.5.2 lacks, got: {below:?}"
        );

        let at_gate = landlock_events_with("landlock", &outcome);
        assert_eq!(
            count_landlock_debug(&at_gate, 1, "fully enforced over 1 root(s)"),
            1,
            "success must be visible under --debug=landlock so 'engaged' and \
             'skipped' are distinguishable, got: {at_gate:?}"
        );
        assert_eq!(
            count_warnings(&at_gate, "landlock"),
            0,
            "success must never warn: {at_gate:?}"
        );
    }
    /// The decision line is reachable without any `-v`: `--debug=landlock`
    /// alone shows it, and level 1 stops short of the allowlist detail.
    #[test]
    fn debug_landlock_shows_the_decision_but_not_the_detail() {
        let outcome = LandlockOutcome::Enforced(EnforcementStatus::FullyEnforced);
        let events = landlock_events_with("landlock", &outcome);
        assert_eq!(
            count_landlock_debug(&events, 1, "fully enforced over 1 root(s)"),
            1,
            "{events:?}"
        );
        assert_eq!(
            count_landlock_debug(&events, 2, "allowlist"),
            0,
            "{events:?}"
        );
        let seccomp_only = landlock_events_with("seccomp2", &outcome);
        assert!(
            seccomp_only.is_empty(),
            "seccomp must not enable landlock: {seccomp_only:?}"
        );
    }
    /// The allowlist detail is level 2 only: `--debug=landlock2` shows it,
    /// `--debug=landlock` does not, and the `sandbox` umbrella reaches it too.
    #[test]
    fn the_allowlist_detail_appears_only_at_level_two() {
        let outcome = LandlockOutcome::Enforced(EnforcementStatus::FullyEnforced);
        let at_one = landlock_events_with("landlock", &outcome);
        assert_eq!(
            count_landlock_debug(&at_one, 2, "allowlist"),
            0,
            "{at_one:?}"
        );
        for token in ["landlock2", "sandbox2"] {
            let events = landlock_events_with(token, &outcome);
            assert_eq!(
                count_landlock_debug(&events, 2, "landlock: allowlist: /srv/dest"),
                1,
                "{token}: {events:?}"
            );
            assert_eq!(
                count_landlock_debug(&events, 2, "landlock: read-only: /srv/basis"),
                1,
                "{token}: {events:?}"
            );
        }
    }
    /// Level 0 is silent for every non-failure outcome.
    #[test]
    fn landlock_level_zero_is_silent() {
        for outcome in [
            LandlockOutcome::Enforced(EnforcementStatus::FullyEnforced),
            LandlockOutcome::Enforced(EnforcementStatus::PartiallyEnforced),
        ] {
            let events = landlock_events(0, &outcome);
            assert!(events.is_empty(), "{events:?}");
        }
    }
}

/// Unbuffered handles on the server's descriptors 0 and 1.
struct ServerStdio {
    stdin: std::fs::File,
    stdout: std::fs::File,
}

impl ServerStdio {
    #[cfg(unix)]
    fn open() -> io::Result<Self> {
        use std::os::fd::AsFd;
        Ok(Self {
            stdin: io::stdin().as_fd().try_clone_to_owned()?.into(),
            stdout: io::stdout().as_fd().try_clone_to_owned()?.into(),
        })
    }

    #[cfg(windows)]
    fn open() -> io::Result<Self> {
        use std::os::windows::io::AsHandle;
        Ok(Self {
            stdin: io::stdin().as_handle().try_clone_to_owned()?.into(),
            stdout: io::stdout().as_handle().try_clone_to_owned()?.into(),
        })
    }
}
