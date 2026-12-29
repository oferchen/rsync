//! Top-level [`parse_args`] entry point.
//!
//! Translates `clap` matches into the strongly-typed [`ParsedArgs`] struct by
//! orchestrating the focused flag, value, coercion, and copy-on-write helpers
//! in the sibling modules.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use compress::algorithm::CompressionAlgorithm;

use crate::frontend::ProgramName;
use crate::frontend::arguments::popt_error::{
    first_unsupported_option, option_error, parse_popt_port, popt_error, popt_numbers,
    unsupported_option_error,
};
use crate::frontend::arguments::short_options::{
    expand_short_options, hoist_options_before_operands,
};
use crate::frontend::command_builder::clap_command;
use crate::frontend::execution::{
    extract_operands, parse_checksum_seed_argument, parse_compress_level_argument,
};
use crate::frontend::filter_rules::{FilterOrderToken, build_filter_order};
use crate::frontend::progress::{NameOutputLevel, ProgressSetting, StderrMode};
use core::client::{
    AddressMode, DeleteMode, HumanReadableMode, StrongChecksumChoice, TcpFastOpenMode,
};
use core::server::server_argv::{ArgvRefusal, PlatformOption, UNSUPPORTED_OPTIONS};
use engine::operand::operand_is_remote;

use super::coerce::{parse_checksum_threads, parse_thread_count};
use super::cow::{last_occurrence, parse_reflink_mode, resolve_cow_policy};
use super::flags::{
    am_root_flags, apply_last_wins_pairs, archive_aware_flag, device_class_flag, leveled_flag_pair,
    stop_options_in_order, tri_state_flag_negative_first, tri_state_flag_positive_first,
};
use super::values::{empty_backup_suffix_error, join_os_values, strip_backup_dir_dot_prefix};
use super::{
    BandwidthArgument, ParsedArgs, detect_program_name, env_iconv_default, env_max_alloc_default,
    resolve_arg_protection,
};

/// Maximum number of alt-dest directories rsync accepts across `--compare-dest`,
/// `--copy-dest`, and `--link-dest` combined.
///
/// The three options share a single `basis_dir[]` array, so the cap is on their
/// combined total. A separate conflict rule (upstream: options.c:1889-1895)
/// forbids mixing the types, so in practice the array only ever holds one
/// type. upstream: rsync.h:204 `#define MAX_BASIS_DIRS 20`.
const MAX_BASIS_DIRS: usize = 20;

/// Maximum length of a `--write-batch`/`--only-write-batch`/`--read-batch`
/// file name. upstream: options.c:232 `#define MAX_BATCH_NAME_LEN 256`
/// ("Must be less than MAXPATHLEN-13"). A longer name is rejected by
/// `parse_arguments()` with `RERR_SYNTAX` (1). All three batch options write
/// the same upstream `batch_name` variable, so the cap applies to whichever
/// one is present.
pub(super) const MAX_BATCH_NAME_LEN: usize = 256;

/// The command-line position of the last occurrence of option `id`.
fn last_index(matches: &clap::ArgMatches, id: &str) -> Option<usize> {
    matches.indices_of(id).and_then(Iterator::max)
}

/// The place of the last of the flags `ids` on the command line. A flag that is
/// not given has a default value with an index of its own, which does not count.
fn last_given(matches: &clap::ArgMatches, ids: &[&str]) -> Option<usize> {
    ids.iter()
        .filter(|id| matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine))
        .filter_map(|id| last_index(matches, id))
        .max()
}

/// Applies upstream's two alt-dest rules in command-line order: the three
/// options may not be mixed, and together they name at most
/// [`MAX_BASIS_DIRS`] directories.
///
/// upstream: options.c:1889-1903 runs both checks on every alt-dest arg as it
/// is parsed, the type check first. The first arg fixes the type that
/// `alt_dest_opt(0)` reports; an arg of another type is refused naming itself
/// and then that type, and the arg that would push the shared `basis_dir[]`
/// array past `MAX_BASIS_DIRS` is refused naming that type. Both exit
/// `RERR_SYNTAX` (1) through option_error() (options.c:933), which prints
/// them behind the program name.
fn check_basis_dirs(matches: &clap::ArgMatches, program: &str) -> Result<(), clap::Error> {
    const ALT_DEST: [(&str, &str); 3] = [
        ("compare-dest", "--compare-dest"),
        ("copy-dest", "--copy-dest"),
        ("link-dest", "--link-dest"),
    ];

    let mut seen: Vec<(usize, &str)> = ALT_DEST
        .iter()
        .flat_map(|(id, label)| {
            matches
                .indices_of(id)
                .into_iter()
                .flatten()
                .map(move |index| (index, *label))
        })
        .collect();
    seen.sort_unstable();

    let Some(&(_, first)) = seen.first() else {
        return Ok(());
    };
    for (count, &(_, wanted)) in seen.iter().enumerate() {
        if wanted != first {
            return Err(option_error(
                program,
                clap::error::ErrorKind::ArgumentConflict,
                format_args!("ERROR: the {wanted} option conflicts with the {first} option"),
            ));
        }
        if count >= MAX_BASIS_DIRS {
            return Err(option_error(
                program,
                clap::error::ErrorKind::TooManyValues,
                format_args!("ERROR: at most {MAX_BASIS_DIRS} {first} args may be specified"),
            ));
        }
    }
    Ok(())
}

/// Rejects `--quic`/`--quic-ca` on a build without the QUIC transport with an
/// actionable diagnostic (exit 1) instead of silently ignoring them.
///
/// The flags are registered in every build (hidden from help when the `quic`
/// feature is absent) so they are recognised here and rejected with a clear
/// remedy, rather than falling through to a bare "unknown option '--quic'".
///
/// oc-specific: upstream rsync has no `--quic` modifier.
#[cfg(not(feature = "quic"))]
fn check_quic_feature(matches: &clap::ArgMatches) -> Result<(), clap::Error> {
    let quic_requested = matches.get_flag("quic")
        || matches.get_one::<OsString>("quic-ca").is_some()
        || matches.get_one::<OsString>("quic-cert").is_some()
        || matches.get_one::<OsString>("quic-key").is_some()
        || matches.get_one::<String>("quic-cc").is_some()
        || matches.get_one::<OsString>("quic-window").is_some()
        || matches.get_one::<String>("quic-cipher").is_some();
    if !quic_requested {
        return Ok(());
    }

    Err(clap::Error::raw(
        clap::error::ErrorKind::UnknownArgument,
        "--quic requires the QUIC transport, which is not compiled into this \
         build (rebuild with the 'quic' feature). For the daemon protocol over \
         TCP, use an rsync:// or host::module target instead.\n",
    ))
}

/// Parses the `--quic-window` value (bytes, optional `K`/`M`/`G` suffix) into a
/// byte count, failing loudly on garbage, overflow, or a non-UTF-8 value.
///
/// Reuses the workspace size parser (`bandwidth::parse_size_arg`) so the suffix
/// grammar matches `--max-size`/`--bwlimit`, rather than introducing a second
/// parser.
#[cfg(feature = "quic")]
fn parse_quic_window(value: &std::ffi::OsStr) -> Result<u64, clap::Error> {
    let invalid = || {
        clap::Error::raw(
            clap::error::ErrorKind::ValueValidation,
            "--quic-window expects a byte count with an optional K, M, or G suffix\n",
        )
    };
    let text = value.to_str().ok_or_else(invalid)?;
    let parsed = bandwidth::parse_size_arg(text, b'b').map_err(|_| invalid())?;
    u64::try_from(parsed.bytes).map_err(|_| {
        clap::Error::raw(
            clap::error::ErrorKind::ValueValidation,
            "--quic-window value is too large\n",
        )
    })
}

/// Long options upstream's `long_daemon_options[]` accepts, and whether each
/// takes a value.
///
/// upstream: options.c:878-901.
const DAEMON_LONG_OPTIONS: &[(&str, bool)] = &[
    ("address", true),
    ("bwlimit", true),
    ("config", true),
    ("daemon", false),
    ("dparam", true),
    ("ipv4", false),
    ("ipv6", false),
    ("detach", false),
    ("no-detach", false),
    ("log-file", true),
    ("log-file-format", true),
    ("port", true),
    ("sockopts", true),
    ("protocol", true),
    ("server", false),
    ("temp-dir", true),
    ("verbose", false),
    ("no-verbose", false),
    ("no-v", false),
    ("help", false),
];

/// Client options that switch upstream's parser into daemon-option parsing.
///
/// upstream: options.c:870-874 - each maps to `OPT_DAEMON`.
const DAEMON_TRIGGERS: &[&str] = &["config", "daemon", "dparam", "detach", "no-detach"];

/// Refuses a client command line that names a daemon option, as upstream's
/// option parser does.
///
/// upstream: options.c:1556-1623 - a daemon option in the client table
/// (`OPT_DAEMON`) re-parses the WHOLE argv with `long_daemon_options[]`. The
/// first option that table lacks ends the parse with `rsync: <option>:
/// unknown option (in daemon mode)`, a `--dparam`/`-M` value without `=`
/// with "--dparam value is missing an '='", both in argv order and followed by
/// the usage hint. After the loop set_dparams(1) refuses a name that is not a
/// daemon parameter (`Unknown parameter "<name>"`, no hint), and a command
/// line without `--daemon` then ends in "Daemon option(s) used without
/// --daemon.". Each is `RERR_SYNTAX`. A command line with `--daemon` is left to
/// the daemon's own parser.
fn check_daemon_option_argv(args: &[OsString], program_name: &str) -> Result<(), clap::Error> {
    let hint = |first: String| {
        clap::Error::raw(
            clap::error::ErrorKind::ValueValidation,
            format!(
                "{first}\n(Type \"{program_name} --daemon --help\" for assistance with daemon mode.)\n"
            ),
        )
    };
    let options = args
        .iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != "--")
        .map(|arg| arg.to_string_lossy());
    let triggered = options.clone().any(|arg| {
        arg.strip_prefix("--")
            .map(|name| name.split_once('=').map_or(name, |(n, _)| n))
            .is_some_and(|name| DAEMON_TRIGGERS.contains(&name))
    });
    if !triggered || options.clone().any(|arg| arg == "--daemon") {
        return Ok(());
    }

    let mut dparams = Vec::new();
    let mut tokens = options;
    while let Some(token) = tokens.next() {
        let value = if let Some(long) = token.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (long, None),
            };
            match DAEMON_LONG_OPTIONS.iter().find(|(known, _)| *known == name) {
                Some((_, true)) => {
                    let value = inline.or_else(|| tokens.next().map(std::borrow::Cow::into_owned));
                    value.filter(|_| name == "dparam")
                }
                Some((_, false)) if inline.is_none() => None,
                _ => {
                    return Err(hint(format!(
                        "rsync: {token}: unknown option (in daemon mode)"
                    )));
                }
            }
        } else if let Some(short) = token.strip_prefix('-').filter(|s| !s.is_empty()) {
            match short.as_bytes()[0] {
                b'M' | b'T' => {
                    let rest = &short[1..];
                    let value = if rest.is_empty() {
                        tokens.next().map(std::borrow::Cow::into_owned)
                    } else {
                        Some(rest.to_owned())
                    };
                    value.filter(|_| short.starts_with('M'))
                }
                _ if short
                    .bytes()
                    .all(|b| matches!(b, b'v' | b'4' | b'6' | b'h')) =>
                {
                    None
                }
                _ => {
                    return Err(hint(format!(
                        "rsync: {token}: unknown option (in daemon mode)"
                    )));
                }
            }
        } else {
            continue;
        };
        if let Some(value) = value {
            if !value.contains('=') {
                return Err(hint(format!("--dparam value is missing an '=': {value}")));
            }
            dparams.push(value);
        }
    }

    if let Some(name) = dparams
        .iter()
        .filter_map(|value| value.split_once('=').map(|(name, _)| name))
        .find(|name| !daemon::is_daemon_parameter(name))
    {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::ValueValidation,
            format!("Unknown parameter \"{name}\"\n"),
        ));
    }
    Err(hint("Daemon option(s) used without --daemon.".to_owned()))
}

/// Rejects a `-M` / `--remote-option` value that does not begin with a dash.
///
/// upstream: options.c `case 'M'` - `if (*arg != '-') { ... "Remote option
/// must start with a dash: %s" ... goto cleanup; }`. The guard is
/// unconditional and sits in the argument parser, so it fires before rsync
/// knows whether the transfer is local or remote and, in particular, before
/// any connection is attempted. Without it a bad value survives parsing and
/// the first sign of trouble is whatever the transport reports - oc used to
/// dial the daemon and surface a connection error instead of the real cause.
///
/// The dash is tested on the raw bytes rather than a lossy string so a
/// non-UTF-8 value is judged by what the user actually passed. An empty value
/// has no first byte and is rejected, matching upstream, where `*arg` reads
/// the NUL terminator.
fn check_remote_option_dashes(
    remote_options: &[OsString],
    program: &str,
) -> Result<(), clap::Error> {
    for option in remote_options {
        if option.as_encoded_bytes().first() != Some(&b'-') {
            return Err(option_error(
                program,
                clap::error::ErrorKind::ValueValidation,
                format_args!(
                    "Remote option must start with a dash: {}",
                    option.to_string_lossy()
                ),
            ));
        }
    }
    Ok(())
}

/// Splices `-M` / `--remote-option` values into the option stream of a local
/// transfer, returning the argv to re-parse, or `None` when the fold does not
/// apply.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/options.c:1805-1813` - each `-M` value is accumulated into
///   `remote_options[]`.
/// - `rsync-3.5.2/options.c:3251-3258` - `server_options()` appends that whole
///   array to the argv of the server the client starts.
///
/// A local copy is NOT an exception there: `do_cmd()` still forks a server
/// child (`local_child` -> `child_main` -> `start_server`), so the child parses
/// the `-M` values with the same option table as every other argument.
/// Upstream has no local-transfer refusal for `-M` - the only "remote
/// connections" string in the whole C tree is an unrelated comment in
/// `socket.c`.
///
/// oc has no server child on a local copy: one process performs the whole
/// transfer, and the options `-M` carries (`--fake-super` and friends) already
/// act on the receiving side there. Re-parsing argv with each value spliced in
/// therefore reproduces upstream's semantics through the SAME option table,
/// which is exactly what upstream's child re-parse gets for free - and it
/// avoids a hand-maintained per-option mapping that would silently omit
/// whatever it failed to list.
///
/// The values are appended after the untouched argv, mirroring upstream's
/// append order: `server_options()` serializes every local option first and
/// only then copies `remote_options[]` (options.c:3185-3192), so in the child
/// a `-M` payload that repeats a local option is parsed LAST and wins under
/// popt's last-wins rule. [`check_remote_option_dashes`] has already
/// guaranteed each value begins with `-`, so none can be mistaken for an
/// operand once the re-parse hoists options ahead of the operands.
///
/// The transfer is judged local from clap's own operand split rather than a
/// hand-rolled scan of the raw argv, so this cannot disagree with the option
/// vs operand boundary the rest of the parse used.
fn local_remote_option_argv(
    matches: &clap::ArgMatches,
    args: &[OsString],
) -> Option<Vec<OsString>> {
    let remote_options: Vec<OsString> = matches
        .get_many::<OsString>("remote-option")?
        .cloned()
        .collect();
    if remote_options.is_empty() {
        return None;
    }
    let mut operands = matches.get_many::<OsString>("args")?.peekable();
    operands.peek()?;
    if operands.any(|operand| operand_is_remote(operand)) {
        return None;
    }
    let mut folded = Vec::with_capacity(args.len() + remote_options.len());
    folded.extend_from_slice(args);
    folded.extend(remote_options);
    Some(folded)
}

/// Returns the positional tokens clap left over, unknown options included.
fn leftover_tokens(matches: &clap::ArgMatches) -> Vec<OsString> {
    matches
        .get_many::<OsString>("args")
        .map_or_default(|tokens| tokens.cloned().collect())
}

/// Returns the first unknown option that only the `-M` fold introduced.
///
/// upstream: the client refuses an unknown option of its own before it forks
/// (main.c:1913), and only the local server child parses `remote_options[]`
/// (pipe.c:143-148). So a direct unknown option keeps the client refusal, and
/// the child's refusal applies to the leftover tokens the re-parse added.
fn refused_local_remote_option(direct: &[OsString], folded: &[OsString]) -> Option<ArgvRefusal> {
    if extract_operands(direct.to_vec()).is_err() {
        return None;
    }
    let mut unmatched = direct.to_vec();
    let mut added = Vec::new();
    for token in folded {
        match unmatched.iter().position(|seen| seen == token) {
            Some(index) => {
                unmatched.swap_remove(index);
            }
            None => added.push(token.clone()),
        }
    }
    extract_operands(added).err().map(|unsupported| {
        let option = unsupported.into_option();
        ArgvRefusal::popt(&option.to_string_lossy(), "unknown option", true)
    })
}

/// The option `clap` parsed that this platform cannot honour.
///
/// The walk in popt's order refuses such an option first; this covers a
/// command line on which that walk gave up. `--help` ends upstream's parse
/// before a later option counts, and an unknown option is refused in its own
/// right.
fn given_unsupported_option(matches: &clap::ArgMatches) -> Option<&'static PlatformOption> {
    if matches.get_flag("help") || extract_operands(leftover_tokens(matches)).is_err() {
        return None;
    }
    UNSUPPORTED_OPTIONS
        .iter()
        .find(|option| matches.get_flag(option.long))
}

/// Relaxes clap's duplicate-occurrence error to popt's last-wins rule.
///
/// upstream: popt has no "used multiple times" diagnostic - each occurrence
/// simply re-runs its `parse_arguments()` case (options.c:1508 `while ((opt =
/// poptGetNextOpt(pc)) != -1)`), so a plainly repeated option (`--X --X`)
/// resolves to the last value. The server child a local transfer forks
/// likewise accepts the argv `server_options()` builds even when a `-M`
/// payload repeats a local option (options.c:3185-3192 appends
/// `remote_options[]` after the serialized local set). clap instead errors for
/// `Set`/`SetTrue`/`SetFalse` actions unless the arg overrides itself, which
/// turned every repeat - plain or via `-M` - into a spurious "cannot be used
/// multiple times" rejection, so the relaxation applies to the primary parse
/// and the folded local re-parse alike. `Count` and `Append` actions already
/// accept repeats, so only the three erroring actions gain the self-override -
/// explicit `overrides_with` pairs (e.g. `--no-X`) keep their declared
/// relationships.
fn popt_last_wins(command: clap::Command) -> clap::Command {
    use clap::ArgAction;
    command.mut_args(|arg| match arg.get_action() {
        ArgAction::Set | ArgAction::SetTrue | ArgAction::SetFalse => {
            let id = arg.get_id().clone();
            arg.overrides_with(id)
        }
        _ => arg,
    })
}

/// Parses command-line arguments into a structured [`ParsedArgs`] representation.
///
/// This function accepts an iterator of arguments (typically from `std::env::args_os()`)
/// and returns a parsed structure or a Clap error if parsing fails.
///
/// **Warning**: This function is exposed via `cli::test_utils` for integration
/// tests only. It is not part of the stable public API.
pub fn parse_args<I, S>(arguments: I) -> Result<ParsedArgs, clap::Error>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut args: Vec<OsString> = arguments.into_iter().map(Into::into).collect();

    let program_name = detect_program_name(args.first().map(OsString::as_os_str));

    if args.is_empty() {
        args.push(OsString::from(program_name.as_str()));
    }

    check_daemon_option_argv(&args, program_name.as_str())?;

    let command = apply_last_wins_pairs(popt_last_wins(clap_command(program_name.as_str())));
    let typed = args;
    let raw = popt_numbers(&command, &typed, program_name.as_str())?;
    let args = hoist_options_before_operands(&command, raw.clone());
    let mut args = expand_short_options(&command, args);
    let mut matches = command
        .try_get_matches_from(args.clone())
        .map_err(|error| {
            popt_error(
                error,
                &clap_command(program_name.as_str()),
                &typed,
                program_name.as_str(),
            )
        })?;

    if let Some(option) = given_unsupported_option(&matches) {
        return Err(unsupported_option_error(program_name.as_str(), option));
    }

    // A local transfer applies its `-M` values to its receiver half, exactly as
    // upstream's forked server child does: pipe.c:144-149 local_child() re-runs
    // parse_arguments() over them in the child only. The fold is the receiver's
    // option set; the client's own parse stays the sender's.
    let mut refused_remote_option = None;
    let mut sender = None;
    // Fold into the argv as typed: re-hoisting an already hoisted argv would
    // double a leading `--` a second time.
    if let Some(folded) = local_remote_option_argv(&matches, &raw) {
        let direct = leftover_tokens(&matches);
        let command = apply_last_wins_pairs(popt_last_wins(clap_command(program_name.as_str())));
        let unsupported = first_unsupported_option(&command, &folded);
        let folded = hoist_options_before_operands(&command, folded);
        let folded = expand_short_options(&command, folded);
        let receiver = command.try_get_matches_from(folded.clone())?;
        refused_remote_option = unsupported
            .map(|option| ArgvRefusal::unsupported(option, true))
            .or_else(|| refused_local_remote_option(&direct, &leftover_tokens(&receiver)))
            .or_else(|| {
                given_unsupported_option(&receiver)
                    .map(|option| ArgvRefusal::unsupported(option, true))
            });
        sender = Some((std::mem::replace(&mut matches, receiver), args));
        args = folded;
    }
    let mut parsed = parsed_args_from_matches(matches, &args, program_name, refused_remote_option)?;
    if let Some((matches, args)) = sender {
        parsed.local_sender = Some(Box::new(parsed_args_from_matches(
            matches,
            &args,
            program_name,
            None,
        )?));
    }
    Ok(parsed)
}

/// Builds one option set from its matches and the argv they were parsed from.
fn parsed_args_from_matches(
    mut matches: clap::ArgMatches,
    args: &[OsString],
    program_name: ProgramName,
    refused_remote_option: Option<ArgvRefusal>,
) -> Result<ParsedArgs, clap::Error> {
    check_basis_dirs(&matches, program_name.as_str())?;
    #[cfg(not(feature = "quic"))]
    check_quic_feature(&matches)?;

    let show_help = matches.get_flag("help");
    let show_version = matches.get_count("version");
    let show_io_uring_status = matches.get_flag("io-uring-status");
    let show_lsm_status = matches.get_flag("lsm-status");

    // Handle human-readable: `-h`/`--human-readable` take no argument and are
    // repeatable, so we count occurrences. upstream: options.c:116 defaults
    // `human_readable` to 1 (rendered as the None case here), options.c:1686
    // increments it per -h, and options.c:626 resets it to 0 for --no-h. A
    // single -h selects base-1000 units; -hh (or more) selects base-1024.
    let mut human_readable = None;
    let h_count = matches.get_count("human-readable");
    if h_count > 0 {
        human_readable = Some(if h_count == 1 {
            HumanReadableMode::DecimalUnits
        } else {
            HumanReadableMode::BinaryUnits
        });
    }

    if matches.get_flag("no-human-readable") {
        human_readable = Some(HumanReadableMode::Raw);
    }
    let dry_run = matches.get_flag("dry-run");
    let list_only = matches.get_flag("list-only");
    let mkpath = tri_state_flag_positive_first(&matches, "mkpath", "no-mkpath").unwrap_or(false);
    let prune_empty_dirs =
        tri_state_flag_negative_first(&matches, "prune-empty-dirs", "no-prune-empty-dirs");
    let omit_link_times =
        tri_state_flag_negative_first(&matches, "omit-link-times", "no-omit-link-times");
    let atimes = leveled_flag_pair(&matches, "atimes", "no-atimes");
    let crtimes = tri_state_flag_negative_first(&matches, "crtimes", "no-crtimes");
    // upstream: options.c:2572-2573 - only `dry_run` sets `do_xfers = 0` (and
    // thus the compact `n` letter); `list_only` does NOT (options.c:2810 "Note:
    // NOT dry_run!"). The receiver skips destination writes under `list_only`
    // independently (see `run_client` mode selection and
    // `TransferFlags::skip_dest_writes`), so we must not conflate the two here.
    let explicit_remote_shell = matches
        .remove_one::<OsString>("rsh")
        .filter(|value| !value.is_empty());
    // upstream: main.c:540-542 - RSYNC_RSH is only the default command for a
    // remote shell that is being spawned anyway; it never sets `shell_cmd`.
    let remote_shell_from_env = explicit_remote_shell.is_none();
    let remote_shell = explicit_remote_shell
        .or_else(|| env::var_os("RSYNC_RSH").filter(|value| !value.is_empty()));
    let rsync_path = matches
        .remove_one::<OsString>("rsync-path")
        .filter(|value| !value.is_empty());
    let connect_program = matches
        .remove_one::<OsString>("connect-program")
        .filter(|value| !value.is_empty());
    // upstream: options.c:855 reads --port into an int and nothing checks its
    // range: main.c:1613-1614 turns a negative port into the default and
    // socket.c:395 lets getaddrinfo() wrap a larger one. A port outside
    // 0-65535 is refused here instead, a deliberate difference from 3.5.2.
    let daemon_port = match matches.remove_one::<OsString>("port") {
        Some(value) => {
            let text = value.to_string_lossy();
            Some(parse_popt_port(&text).map_err(|reason| {
                option_error(
                    program_name.as_str(),
                    clap::error::ErrorKind::ValueValidation,
                    format_args!("--port={text}: {reason}"),
                )
            })?)
        }
        None => None,
    };
    #[cfg(feature = "quic")]
    let quic = matches.get_flag("quic");
    #[cfg(feature = "quic")]
    let quic_ca = matches
        .remove_one::<OsString>("quic-ca")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    #[cfg(feature = "quic")]
    let quic_cert = matches
        .remove_one::<OsString>("quic-cert")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    #[cfg(feature = "quic")]
    let quic_key = matches
        .remove_one::<OsString>("quic-key")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    #[cfg(feature = "quic")]
    let quic_cc = matches
        .remove_one::<String>("quic-cc")
        .map(|value| rsync_io::quic::CongestionAlgorithm::parse(&value))
        .transpose()
        .map_err(|error| {
            clap::Error::raw(
                clap::error::ErrorKind::ValueValidation,
                format!("{error}\n"),
            )
        })?;
    #[cfg(feature = "quic")]
    let quic_window = matches
        .remove_one::<OsString>("quic-window")
        .filter(|value| !value.is_empty())
        .map(|value| parse_quic_window(&value))
        .transpose()?;
    #[cfg(feature = "quic")]
    let quic_cipher = matches
        .remove_one::<String>("quic-cipher")
        .map(|value| rsync_io::quic::QuicCipher::parse(&value))
        .transpose()
        .map_err(|error| {
            clap::Error::raw(
                clap::error::ErrorKind::ValueValidation,
                format!("{error}\n"),
            )
        })?;
    let remote_options: Vec<OsString> = matches
        .remove_many::<OsString>("remote-option")
        .map_or_default(Iterator::collect);
    check_remote_option_dashes(&remote_options, program_name.as_str())?;
    let protect_args = if matches.get_flag("no-protect-args") {
        Some(false)
    } else if matches.get_flag("protect-args") {
        Some(true)
    } else {
        None
    };
    // upstream: options.c:1791-1796 OPT_OLD_ARGS increments `old_style_args`; the
    // level (1 vs doubled 2) selects how much safe_arg escaping is skipped.
    let old_args = leveled_flag_pair(&matches, "old-args", "no-old-args");
    let (protect_args, old_args) = resolve_arg_protection(protect_args, old_args);
    let address_mode = if matches.get_flag("ipv4") {
        AddressMode::Ipv4
    } else if matches.get_flag("ipv6") {
        AddressMode::Ipv6
    } else {
        AddressMode::Default
    };
    let bind_address_raw = matches.remove_one::<OsString>("address");
    let sockopts = matches.remove_one::<OsString>("sockopts");
    let tcp_fastopen = match matches.remove_one::<OsString>("tcp-fastopen") {
        Some(value) => value
            .to_string_lossy()
            .parse::<TcpFastOpenMode>()
            .map_err(|error| {
                clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    format!("{error}\n"),
                )
            })?,
        None => TcpFastOpenMode::default(),
    };
    let blocking_io = tri_state_flag_positive_first(&matches, "blocking-io", "no-blocking-io");
    let archive = matches.get_flag("archive");
    // Last command-line index of `-a`, used to resolve every archive-implied
    // dimension in argv order (upstream: options.c:1686 `case 'a'`). Gated on
    // `archive` because clap's `SetTrue` args carry an implicit default whose
    // synthetic index `indices_of` reports even when `-a` was never supplied.
    let archive_index = if archive {
        matches.indices_of("archive").and_then(Iterator::max)
    } else {
        None
    };
    // upstream: options.c:641-642 - `--old-dirs`/`--old-d` set xfer_dirs=4, and
    // options.c:2323-2325 resolves that to `recurse = xfer_dirs = 1`
    // unconditionally (after the argv scan), so it forces recursion on even over
    // a `--no-recursive`, and appends the `- /*/*` filter rule (injected below).
    let old_dirs = matches.get_flag("old-dirs");
    // Recursion that survives `--files-from`. Upstream clears only the value
    // `-a` implies (options.c:2314-2315 `if (recurse == 1) recurse = 0`), so
    // `Some(true)` here marks the two ways recursion outlives a files-from list:
    // an explicit `-r` (recurse == 2, options.c:630) and `--old-dirs`, whose
    // `xfer_dirs = 4` re-forces recursion (`recurse = xfer_dirs = 1`, options.c:2325) - after the
    // files-from clearing has already run.
    let recursive_override = if old_dirs {
        Some(true)
    } else {
        tri_state_flag_negative_first(&matches, "recursive", "no-recursive")
    };
    // upstream: options.c:1686 `case 'a'` runs `if (!recurse) recurse = 1` in
    // argv order, so a `--no-recursive` that precedes `-a` is re-enabled by the
    // later `-a`, while one that follows it wins.
    let recursive = if old_dirs {
        true
    } else {
        archive_aware_flag(&matches, "recursive", "no-recursive", archive_index, false)
            .unwrap_or(archive)
    };
    let inc_recursive =
        tri_state_flag_positive_first(&matches, "inc-recursive", "no-inc-recursive");
    let dirs = tri_state_flag_negative_first(&matches, "dirs", "no-dirs");
    let delete_flag = matches.get_flag("delete");
    let delete_before_flag = matches.get_flag("delete-before");
    let delete_during_flag = matches.get_flag("delete-during");
    let delete_delay_flag = matches.get_flag("delete-delay");
    let delete_after_flag = matches.get_flag("delete-after");
    let mut ignore_missing_args = matches.get_flag("ignore-missing-args");
    let delete_missing_args = matches.get_flag("delete-missing-args");
    if delete_missing_args {
        ignore_missing_args = true;
    }
    let delete_excluded = matches.get_flag("delete-excluded");
    let ignore_errors =
        tri_state_flag_negative_first(&matches, "ignore-errors", "no-ignore-errors");
    let max_delete = match matches.remove_one::<OsString>("max-delete") {
        Some(value) => {
            let s = value.to_string_lossy();
            // upstream: options.c:751 parses --max-delete as POPT_ARG_INT; a
            // negative value is accepted here and clamped to 0 later.
            if s.parse::<i64>().is_err() {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    format!("invalid --max-delete value '{s}': must be an integer\n"),
                ));
            }
            Some(value)
        }
        None => None,
    };

    let min_size = matches.remove_one::<OsString>("min-size");
    let max_size = matches.remove_one::<OsString>("max-size");
    // `--block-size` is validated where `--min-size` / `--max-size` are, by the
    // shared suffix-aware parser (`parse_block_size_argument`). A bare-integer
    // gate here would pre-empt it and make upstream's whole size grammar
    // unreachable for this one option.
    //
    // upstream: options.c:1844 `parse_size_arg(arg, 'b', "block-size", 0,
    // max_blength, False)` - the same parser the three siblings use.
    let block_size = matches.remove_one::<OsString>("block-size");

    let rayon_threads = parse_thread_count(&mut matches, "rayon-threads")?;
    let tokio_threads = parse_thread_count(&mut matches, "tokio-threads")?;
    let checksum_threads = parse_checksum_threads(&mut matches)?;

    let modify_window = match matches.remove_one::<OsString>("modify-window") {
        Some(value) => {
            let s = value.to_string_lossy();
            // upstream: options.c:670 parses `--modify-window`/`-@` as a signed
            // int (`POPT_ARG_INT`); a negative value is valid and requests
            // nanosecond-exact comparison (util1.c:1744-1753), so accept any integer.
            match s.parse::<i32>() {
                Ok(_) => Some(value),
                Err(_) => {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ValueValidation,
                        format!("invalid --modify-window value '{s}': must be an integer\n"),
                    ));
                }
            }
        }
        None => None,
    };

    // upstream: options.c:2391 - the multiple-delete-WHEN check counts
    // `delete_before + !!delete_during + delete_after`, where both
    // `--delete-during`/`--del` and `--delete-delay` write the single
    // `delete_during` counter (options.c:735,738-739). Combining `--del` with
    // `--delete-delay` therefore selects one "during" term and is NOT an error;
    // only distinct WHEN phases (before/during/after) conflict.
    let delete_mode_conflicts = [
        delete_before_flag,
        delete_during_flag || delete_delay_flag,
        delete_after_flag,
    ]
    .into_iter()
    .filter(|flag| *flag)
    .count();

    if delete_mode_conflicts > 1 {
        return Err(option_error(
            program_name.as_str(),
            clap::error::ErrorKind::ArgumentConflict,
            "You may not combine multiple --delete-WHEN options.",
        ));
    }

    // upstream: options.c:2363-2366,2341-2355 - a negative `--max-delete` is
    // clamped to 0 ("no deletions") but NEVER enables deletion; delete mode is
    // turned on only by an explicit `--delete*`/`--delete-excluded`.
    let mut delete_mode = if delete_before_flag {
        DeleteMode::Before
    } else if delete_delay_flag {
        DeleteMode::Delay
    } else if delete_after_flag {
        DeleteMode::After
    } else if delete_during_flag {
        DeleteMode::During
    } else if delete_flag {
        DeleteMode::DuringDefault
    } else {
        DeleteMode::Disabled
    };

    if delete_excluded && !delete_mode.is_enabled() {
        delete_mode = DeleteMode::DuringDefault;
    }

    let mut backup = matches.get_flag("backup");
    let backup_dir = matches.remove_one::<OsString>("backup-dir");
    let backup_suffix = matches.remove_one::<OsString>("suffix");
    // upstream: options.c:2511-2513 - only `--backup-dir` implies `--backup`
    // (`make_backups = 1`). `--suffix` alone merely sets the suffix string and
    // never enables backups, so it must not flip `backup` on here.
    if backup_dir.is_some() {
        backup = true;
    }
    // upstream: options.c:2514-2527 - leading "./" pairs and a lone "." are
    // stripped; an empty remainder names the destination itself, so the
    // backup dir is dropped (backup_dir_len = -1) while --backup stays on.
    let backup_dir_given = backup_dir.is_some();
    let backup_dir = backup_dir
        .map(strip_backup_dir_dot_prefix)
        .filter(|dir| !dir.is_empty());
    let compress_count = matches.get_count("compress");
    let compress_flag = compress_count > 0;
    let no_compress = matches.get_flag("no-compress");
    let mut compress = if no_compress { false } else { compress_flag };
    let no_open_noatime = matches.get_flag("no-open-noatime");
    let open_noatime_flag = matches.get_flag("open-noatime");
    let open_noatime = if no_open_noatime {
        false
    } else {
        // upstream: options.c:1724-1726 `case 'U': if (++preserve_atimes > 1)
        // open_noatime = 1;` - a doubled `-U` (`-UU`, atimes level 2) implies
        // `--open-noatime`.
        open_noatime_flag || atimes == Some(2)
    };
    let prefer_aes_gcm = if matches.get_flag("no-aes") {
        Some(false)
    } else if matches.get_flag("aes") {
        Some(true)
    } else {
        None
    };
    let ssh_cipher: Vec<String> =
        matches
            .remove_one::<OsString>("ssh-cipher")
            .map_or_default(|v| {
                v.to_string_lossy()
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
    let ssh_connect_timeout = matches
        .remove_one::<OsString>("ssh-connect-timeout")
        .and_then(|v| v.to_string_lossy().parse::<u64>().ok());
    let ssh_keepalive = matches
        .remove_one::<OsString>("ssh-keepalive")
        .and_then(|v| v.to_string_lossy().parse::<u64>().ok());
    let ssh_identity: Vec<PathBuf> = matches
        .remove_many::<OsString>("ssh-identity")
        .map_or_default(|vals| vals.map(PathBuf::from).collect());
    let ssh_no_agent = matches.get_flag("ssh-no-agent");
    let ssh_strict_host_key_checking = matches
        .remove_one::<OsString>("ssh-strict-host-key-checking")
        .map(|v| v.to_string_lossy().into_owned());
    let ssh_ipv6 = matches.get_flag("ssh-ipv6");
    let ssh_port = matches
        .remove_one::<OsString>("ssh-port")
        .and_then(|v| v.to_string_lossy().parse::<u16>().ok());
    let jump_host = matches
        .remove_one::<OsString>("jump-host")
        .filter(|v| !v.is_empty());

    let compress_level_opt = matches.get_one::<OsString>("compress-level").cloned();
    if let Some(ref value) = compress_level_opt
        && let Ok(setting) =
            parse_compress_level_argument(value.as_os_str(), CompressionAlgorithm::Zlib)
    {
        // The codec here is only a base estimate for the `compress` flag; the
        // authoritative codec-aware level is finalised in
        // `parse_compression_settings()` once `--compress-choice` is known.
        compress = !setting.is_disabled();
    }
    let no_iconv = matches.get_flag("no-iconv");
    // upstream: options.c:1509-1510 - `if (!am_daemon && protect_args <= 0 &&
    // (arg = getenv("RSYNC_ICONV")) != NULL && *arg) iconv_opt = strdup(arg);`
    // runs before popt parses the command line, so on a client `protect_args`
    // is still its initial -1 and neither `-s` nor RSYNC_PROTECT_ARGS can
    // suppress RSYNC_ICONV. `--no-iconv` and `--iconv` still win over it.
    let iconv = matches
        .remove_one::<OsString>("iconv")
        .or_else(|| if no_iconv { None } else { env_iconv_default() });
    let owner = archive_aware_flag(&matches, "owner", "no-owner", archive_index, true);
    let group = archive_aware_flag(&matches, "group", "no-group", archive_index, true);
    let usermap = join_os_values(matches.remove_many::<OsString>("usermap"));
    let groupmap = join_os_values(matches.remove_many::<OsString>("groupmap"));
    let chown = matches.remove_one::<OsString>("chown");
    let copy_as = matches.remove_one::<OsString>("copy-as");
    let chmod = matches
        .remove_many::<OsString>("chmod")
        .map_or_default(Iterator::collect);
    let perms = archive_aware_flag(&matches, "perms", "no-perms", archive_index, true);
    let executability = if matches.get_flag("executability") {
        Some(true)
    } else {
        None
    };
    let (super_mode, fake_super) = am_root_flags(&matches);
    let times = archive_aware_flag(&matches, "times", "no-times", archive_index, true);
    let omit_dir_times =
        tri_state_flag_positive_first(&matches, "omit-dir-times", "no-omit-dir-times");
    let acls = tri_state_flag_positive_first(&matches, "acls", "no-acls");
    let xattrs = leveled_flag_pair(&matches, "xattrs", "no-xattrs");
    let numeric_ids = tri_state_flag_positive_first(&matches, "numeric-ids", "no-numeric-ids");
    let hard_links = leveled_flag_pair(&matches, "hard-links", "no-hard-links");
    let links = archive_aware_flag(&matches, "links", "no-links", archive_index, true);
    let sparse = tri_state_flag_positive_first(&matches, "sparse", "no-sparse");
    let sparse_detect = match matches.remove_one::<OsString>("sparse-detect") {
        Some(value) => {
            let text = value.to_string_lossy().into_owned();
            match engine::SparseDetectStrategy::parse(&text) {
                Ok(strategy) => Some(strategy),
                Err(_) => {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ValueValidation,
                        format!(
                            "invalid value for --sparse-detect: '{text}' (expected auto, seek, map, or none)\n",
                        ),
                    ));
                }
            }
        }
        None => None,
    };
    let fuzzy = {
        let count = matches.get_count("fuzzy");
        let negated = matches.get_flag("no-fuzzy");
        if negated && count == 0 {
            Some(0u8)
        } else if count > 0 {
            Some(count.min(2))
        } else {
            None
        }
    };
    let copy_links = if matches.get_flag("copy-links") {
        Some(true)
    } else {
        None
    };
    let copy_dirlinks = matches.get_flag("copy-dirlinks");
    let copy_unsafe_links_option = if matches.get_flag("copy-unsafe-links") {
        Some(true)
    } else if matches.get_flag("safe-links") {
        Some(false)
    } else {
        None
    };
    let keep_dirlinks = if matches.get_flag("keep-dirlinks") {
        Some(true)
    } else {
        None
    };
    let safe_links = matches.get_flag("safe-links") || copy_unsafe_links_option == Some(true);
    let munge_links = tri_state_flag_positive_first(&matches, "munge-links", "no-munge-links");
    let trust_sender = matches.get_flag("trust-sender");
    let server_mode = matches.get_flag("server");
    let sender_mode = matches.get_flag("sender");
    let detach = tri_state_flag_positive_first(&matches, "detach", "no-detach");
    let daemon_mode = matches.get_flag("daemon");
    let config = matches.remove_one::<OsString>("config");
    let force = tri_state_flag_positive_first(&matches, "force", "no-force");
    let qsort = matches.get_flag("qsort");
    let copy_devices = matches.get_flag("copy-devices");
    let devices = device_class_flag(&matches, "devices", "no-devices", archive_index);
    let specials = device_class_flag(&matches, "specials", "no-specials", archive_index);
    let write_devices =
        tri_state_flag_positive_first(&matches, "write-devices", "no-write-devices");
    // Deliberately NOT derived from `archive_devices`: --drop-D is orthogonal to
    // -D. It withholds creation without touching the preserve_devices /
    // preserve_specials pair that frames the file list's rdev fields
    // (upstream generator.c:2067-2074).
    let drop_devices =
        tri_state_flag_positive_first(&matches, "drop-devices", "no-drop-devices").unwrap_or(false);
    let relative = tri_state_flag_positive_first(&matches, "relative", "no-relative");
    let one_file_system = {
        let count = matches.get_count("one-file-system");
        let negated = matches.get_flag("no-one-file-system");
        if negated && count == 0 {
            Some(0u8)
        } else if count > 0 {
            Some(count.min(2))
        } else {
            None
        }
    };
    let implied_dirs = tri_state_flag_positive_first(&matches, "implied-dirs", "no-implied-dirs");
    let msgs_to_stderr = tri_state_flag_positive_first(&matches, "msgs2stderr", "no-msgs2stderr");
    let stderr_mode = matches.remove_one::<OsString>("stderr");
    // upstream: options.c:2061-2078 OPT_STDERR rejects any value that is not a
    // non-empty prefix of "errors", "all", or "client" with this exact message.
    if let Some(value) = stderr_mode.as_ref() {
        let valid = value
            .to_str()
            .is_some_and(|text| StderrMode::from_str(text).is_some());
        if !valid {
            return Err(option_error(
                program_name.as_str(),
                clap::error::ErrorKind::ValueValidation,
                format_args!(
                    "--stderr mode \"{}\" is not one of errors, all, or client",
                    value.to_string_lossy()
                ),
            ));
        }
    }
    let outbuf = matches.remove_one::<OsString>("outbuf");
    // upstream: options.c:2103-2107 - `if (!max_alloc_arg) { max_alloc_arg =
    // getenv("RSYNC_MAX_ALLOC"); ... }`. RSYNC_MAX_ALLOC supplies the default
    // cap when --max-alloc is absent; an empty value is treated as unset.
    let max_alloc = matches
        .remove_one::<OsString>("max-alloc")
        .or_else(env_max_alloc_default);
    let stats = matches.get_flag("stats");
    let eight_bit_output = matches.get_flag("8-bit-output");
    // upstream: options.c:789-790, :1765-1773 - `--partial`, `-P` and
    // `--no-partial` assign the one `keep_partial`, so the last one wins.
    let keep_partial = last_given(&matches, &["partial", "partial-progress"])
        > last_given(&matches, &["no-partial"]);
    let preallocate = matches.get_flag("preallocate");
    let fsync = if matches.get_flag("fsync") {
        Some(true)
    } else {
        None
    };
    let io_uring_policy = if matches.get_flag("io-uring") {
        fast_io::IoUringPolicy::Enabled
    } else if matches.get_flag("no-io-uring") {
        fast_io::IoUringPolicy::Disabled
    } else if matches.get_flag("no-io-uring-sqpoll") {
        // Set the process-wide SQPOLL gate eagerly so that any io_uring
        // ring built later in this process - including ones created from
        // configs with `sqpoll: true` and the session pool's shared rings
        // - honours the opt-out without re-reading the policy.
        fast_io::set_sqpoll_disabled_by_policy();
        fast_io::IoUringPolicy::SqpollOff
    } else {
        fast_io::IoUringPolicy::Auto
    };
    let io_uring_depth = match matches.remove_one::<OsString>("io-uring-depth") {
        Some(value) => {
            let s = value.to_string_lossy();
            let parsed = s.parse::<u32>().map_err(|_| {
                clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    format!("invalid --io-uring-depth value '{s}': must be a positive integer\n"),
                )
            })?;
            let validated = fast_io::validate_io_uring_depth(parsed).map_err(|e| {
                clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    format!("invalid --io-uring-depth value '{s}': {e}\n"),
                )
            })?;
            Some(validated)
        }
        None => None,
    };
    let zero_copy_policy = if matches.get_flag("zero-copy") {
        fast_io::ZeroCopyPolicy::Enabled
    } else if matches.get_flag("no-zero-copy") {
        fast_io::ZeroCopyPolicy::Disabled
    } else {
        fast_io::ZeroCopyPolicy::Auto
    };
    // Local-only sender optimization; default on, never forwarded to a peer.
    let parallel_delta_scan =
        tri_state_flag_positive_first(&matches, "parallel-delta", "no-parallel-delta")
            .unwrap_or(true);
    // Capture the reflink index before remove_one drains the match data;
    // resolve_cow_policy needs it to break ties against --cow / --no-cow.
    let reflink_index = last_occurrence(&matches, "reflink");
    let reflink_value = matches.remove_one::<OsString>("reflink");
    let reflink_explicit = match reflink_value {
        Some(value) => {
            let text = value.to_string_lossy();
            let policy = parse_reflink_mode(text.as_ref()).ok_or_else(|| {
                clap::Error::raw(
                    clap::error::ErrorKind::InvalidValue,
                    format!(
                        "invalid value '{text}' for '--reflink <MODE>': \
                         expected one of auto, always, never\n"
                    ),
                )
            })?;
            Some(policy)
        }
        None => None,
    };
    let cow_policy = resolve_cow_policy(&matches, reflink_explicit, reflink_index);
    let simd_override = match matches.remove_one::<OsString>("simd") {
        Some(value) => {
            let text = value.to_string_lossy();
            match checksums::SimdLevel::parse_cli(text.as_ref()) {
                Some(level) => Some(level),
                None => {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::InvalidValue,
                        format!(
                            "invalid value '{text}' for '--simd <LEVEL>': \
                             expected one of auto, avx512, avx2, sse4, neon, none\n"
                        ),
                    ));
                }
            }
        }
        None => None,
    };
    let delay_updates = matches.get_flag("delay-updates") && !matches.get_flag("no-delay-updates");
    let delay_symlinks =
        matches.get_flag("delay-symlinks") && !matches.get_flag("no-delay-symlinks");
    let niceness = {
        let mut opts = core::niceness::PriorityOptions::default();
        let mut ordered: Vec<(usize, Option<String>)> = Vec::new();
        if let (Some(indices), Some(values)) = (
            matches.indices_of("nice"),
            matches.get_many::<String>("nice"),
        ) {
            for (idx, val) in indices.zip(values) {
                ordered.push((idx, Some(val.clone())));
            }
        }
        if matches.value_source("no-nice") == Some(clap::parser::ValueSource::CommandLine)
            && let Some(indices) = matches.indices_of("no-nice")
        {
            for idx in indices {
                ordered.push((idx, None));
            }
        }
        ordered.sort_by_key(|(idx, _)| *idx);
        for (_, spec) in ordered {
            match spec {
                Some(val) => {
                    if opts.parse_into(&val).is_err() {
                        return Err(option_error(
                            program_name.as_str(),
                            clap::error::ErrorKind::InvalidValue,
                            format_args!("Invalid argument passed to --nice ({val})"),
                        ));
                    }
                }
                None => opts.reset(),
            }
        }
        opts
    };
    let inplace = tri_state_flag_positive_first(&matches, "inplace", "no-inplace");
    // upstream: options.c:1871-1876 - OPT_APPEND increments append_mode only on
    // the server (`am_server`); a non-server invocation caps it at 1. A second
    // `--append` on the server wire is the encoding of `--append-verify`
    // (append_mode == 2). `--append-verify` sets it directly (options.c:733).
    let append_count = matches.get_count("append");
    let append_verify_flag =
        matches.get_flag("append-verify") || (server_mode && append_count >= 2);
    let append = if append_verify_flag || append_count >= 1 {
        Some(true)
    } else if matches.get_flag("no-append") {
        Some(false)
    } else {
        None
    };
    let partial_dir_cli = matches
        .remove_one::<OsString>("partial-dir")
        .map(PathBuf::from);
    // upstream: options.c:2606-2625 - `--append` and `--write-devices` set
    // `inplace`, before the partial directory is looked at.
    let writes_in_place =
        inplace == Some(true) || append == Some(true) || write_devices == Some(true);
    let partial_dir_given = if partial_dir_cli.is_some() || writes_in_place {
        partial_dir_cli
    } else if keep_partial && !server_mode {
        // upstream: options.c:2654-2657 - RSYNC_PARTIAL_DIR is consulted only
        // when keep_partial is set (--partial/-P) and no explicit --partial-dir
        // was given, and never by a server. Upstream's own guard here is only
        // `*arg` (non-empty); a literal "." is rejected by the shared
        // normalisation below, which runs over the CLI value and the
        // environment value alike.
        env::var_os("RSYNC_PARTIAL_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    } else {
        None
    };
    // upstream: options.c:2658-2667 - any partial directory turns on
    // `keep_partial`, whatever `--no-partial` said, and does so after a "no
    // partial directory" spelling has become NULL: `.` means `--partial`. An
    // in-place run clears it (:2645), so it is not sent to the server (:3133).
    let partial = !writes_in_place && (keep_partial || partial_dir_given.is_some());
    // upstream: options.c:2630-2638 - an in-place run refuses the directory as
    // it was given, so `.` is refused there too.
    let partial_dir = if writes_in_place {
        partial_dir_given
    } else {
        partial_dir_given
            .as_deref()
            .and_then(crate::frontend::partial_dir::normalize_partial_dir)
    };
    let temp_dir = matches
        .remove_one::<OsString>("temp-dir")
        .map(PathBuf::from);
    let log_file = matches.remove_one::<OsString>("log-file");
    let log_file_format = matches.remove_one::<OsString>("log-file-format");
    // upstream: options.c:1816-1824 - both write forms assign the one
    // `write_batch` mode (and `batch_name`), so the later of the two wins.
    let only_write_wins =
        last_index(&matches, "only-write-batch") > last_index(&matches, "write-batch");
    let write_batch = matches
        .remove_one::<OsString>("write-batch")
        .filter(|_| !only_write_wins);
    let only_write_batch = matches
        .remove_one::<OsString>("only-write-batch")
        .filter(|_| only_write_wins);
    let read_batch = matches.remove_one::<OsString>("read-batch");
    let early_input = matches.remove_one::<OsString>("early-input");
    let link_dest_args: Vec<OsString> = matches
        .remove_many::<OsString>("link-dest")
        .map_or_default(Iterator::collect);
    let link_dests = link_dest_args.iter().map(PathBuf::from).collect();
    let link_destinations = link_dest_args;
    let remove_source_files =
        matches.get_flag("remove-source-files") || matches.get_flag("remove-sent-files");
    // upstream: options.c:745,3163-3166 - the deprecated `--remove-sent-files`
    // spelling is forwarded verbatim. The two flags `.overrides_with` each other
    // (transfer_behavior_options.rs), so `get_flag` yields the effective
    // last-wins spelling, matching upstream's popt `remove_source_files = 2`.
    let remove_sent_files = matches.get_flag("remove-sent-files");
    let whole_file = tri_state_flag_positive_first(&matches, "whole-file", "no-whole-file");
    // upstream: options.c:787-788, :1765-1773 - `--progress`, `-P` and
    // `--no-progress` assign the one `do_progress`, so the last one wins.
    let no_progress = last_given(&matches, &["no-progress"]);
    let progress_setting = if last_given(&matches, &["progress", "partial-progress"]) > no_progress
    {
        ProgressSetting::PerFile
    } else if no_progress.is_some() {
        ProgressSetting::Disabled
    } else {
        ProgressSetting::Unspecified
    };
    let itemize_changes_flag = matches.get_count("itemize-changes") > 0;
    // upstream: options.c:1721 increments itemize_changes per `-i`, and
    // options.c:2507 sets `stdout_format_has_i = itemize_changes`; the
    // emit gate at generator.c:589 fires on `stdout_format_has_i > 1`, i.e.
    // the `-i` flag given at least twice.
    let itemize_changes_repeated =
        matches.get_count("itemize-changes") > 1 && !matches.get_flag("no-itemize-changes");
    let no_itemize_changes_flag = matches.get_flag("no-itemize-changes");
    let name_overridden = itemize_changes_flag || no_itemize_changes_flag;
    let quiet = matches.get_flag("quiet");
    let verbosity = if quiet || matches.get_flag("no-verbose") {
        0
    } else {
        matches.get_count("verbose")
    };
    let remainder = matches
        .remove_many::<OsString>("args")
        .map_or_default(Iterator::collect);
    let checksum = tri_state_flag_positive_first(&matches, "checksum", "no-checksum");
    let size_only = matches.get_flag("size-only");
    let ignore_times = matches.get_flag("ignore-times");
    let (checksum_choice, checksum_choice_arg) =
        match matches.remove_one::<OsString>("checksum-choice") {
            Some(value) => {
                let text = value.to_string_lossy().into_owned();
                match StrongChecksumChoice::parse(&text) {
                    Ok(choice) => {
                        let normalized = OsString::from(choice.to_argument());
                        (Some(choice), Some(normalized))
                    }
                    Err(message) => {
                        return Err(clap::Error::raw(
                            clap::error::ErrorKind::ValueValidation,
                            message.text().to_owned(),
                        ));
                    }
                }
            }
            None => (None, None),
        };

    let checksum_seed = match matches.remove_one::<OsString>("checksum-seed") {
        Some(value) => match parse_checksum_seed_argument(value.as_os_str()) {
            Ok(seed) => Some(seed),
            Err(message) => {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    message.text().to_owned(),
                ));
            }
        },
        None => None,
    };

    let compress_level = matches.remove_one::<OsString>("compress-level");
    // upstream: options.c:1778-1789 - `--old-compress`, `--new-compress` and
    // `--compress-choice` each overwrite `compress_choice` in command-line
    // order, and `--no-compress` clears it.
    // Flag defaults carry an index too, so only command-line occurrences count.
    let last_index = |id: &str| {
        (matches.value_source(id) == Some(clap::parser::ValueSource::CommandLine))
            .then(|| matches.indices_of(id).and_then(Iterator::last))
            .flatten()
    };
    let cleared_at = last_index("no-compress");
    let old_at = last_index("old-compress");
    let new_at = last_index("new-compress");
    let choice_at = last_index("compress-choice");
    let compress_choice = [
        (old_at, Some(OsString::from("zlib"))),
        (new_at, Some(OsString::from("zlibx"))),
        (choice_at, matches.remove_one::<OsString>("compress-choice")),
    ]
    .into_iter()
    .filter_map(|(index, choice)| Some((index?, choice?)))
    .max_by_key(|(index, _)| *index)
    .filter(|(index, _)| cleared_at.is_none_or(|cleared| cleared < *index))
    .map(|(_, choice)| choice)
    // upstream: options.c:2167 - a repeated `-z` alone selects zlibx.
    .or_else(|| (compress_count > 1).then(|| OsString::from("zlibx")));
    let compress_threads = matches.remove_one::<OsString>("compress-threads");
    let skip_compress = matches.remove_one::<OsString>("skip-compress");
    let no_bwlimit = matches.get_flag("no-bwlimit");
    let bwlimit = if no_bwlimit {
        Some(BandwidthArgument::Disabled)
    } else {
        matches
            .remove_one::<OsString>("bwlimit")
            .map(BandwidthArgument::Limit)
    };
    // Capture every filter-producing option in true command-line order before
    // the per-option values below are drained. upstream: options.c dispatches
    // each --include/--exclude/--filter/--include-from/--exclude-from/-C/-F at
    // its argv position, so evaluation is first-match-wins over encounter order.
    let mut filter_order = build_filter_order(&matches, args);
    let excludes = matches
        .remove_many::<OsString>("exclude")
        .map_or_default(Iterator::collect);
    let includes = matches
        .remove_many::<OsString>("include")
        .map_or_default(Iterator::collect);
    let compare_destinations = matches
        .remove_many::<OsString>("compare-dest")
        .map_or_default(Iterator::collect);
    let copy_destinations = matches
        .remove_many::<OsString>("copy-dest")
        .map_or_default(Iterator::collect);
    let exclude_from = matches
        .remove_many::<OsString>("exclude-from")
        .map_or_default(Iterator::collect);
    let include_from = matches
        .remove_many::<OsString>("include-from")
        .map_or_default(Iterator::collect);
    let _ = matches.remove_many::<OsString>("filter");
    let rsync_filter_shortcuts = matches.get_count("rsync-filter") as usize;
    // parsed.filters is the ordered stream's `--filter`/`-f`/`-F` directives,
    // preserving their command-line position relative to each other.
    let filter_args: Vec<OsString> = filter_order
        .iter()
        .filter_map(|token| match token {
            FilterOrderToken::Filter(rule) => Some(rule.clone()),
            _ => None,
        })
        .collect();
    // upstream: options.c:2378-2380 - once the argv scan is complete, xfer_dirs>=4
    // (set by --old-dirs/--old-d) appends `- /*/*` to the TAIL of the filter list
    // via parse_filter_str(&filter_list, "- /*/*", ...). exclude.c:parse_filter_str
    // appends each rule at the end, so this rule evaluates AFTER every user
    // --include/--exclude/--filter, excluding anything two or more levels deep
    // while still recursing into the immediate children. Injected into the
    // evaluation stream only (not `filter_args`) so `--filter` echoing is
    // unaffected.
    if old_dirs {
        filter_order.push(FilterOrderToken::Filter(OsString::from("- /*/*")));
    }
    let cvs_exclude = matches.get_flag("cvs-exclude");
    let apple_double_skip = matches.get_flag("apple-double-skip");
    let files_from: Vec<OsString> = matches
        .remove_many::<OsString>("files-from")
        .map_or_default(Iterator::collect);
    let from0 = matches.get_flag("from0");
    let disable_from0 = matches.get_flag("no-from0");
    let from0 = from0 && !disable_from0;
    let info: Vec<OsString> = matches
        .remove_many::<OsString>("info")
        .map_or_default(Iterator::collect);
    // upstream: generator.c:625-626 - the itemize line for an unchanged entry
    // is emitted only when `INFO_GTE(NAME, 2)` is in effect, which `-vv` and
    // `--info=name2` both set. Resolve the effective NAME info level the same
    // way the logging config does (verbose count + any `--info=` override) so
    // `-ivv` surfaces unchanged dirs, files, and symlinks like upstream rather
    // than capping at the updated-only level.
    let name_info_level = {
        let mut cfg = logging::VerbosityConfig::from_verbose_level(verbosity);
        for token in &info {
            if let Some(text) = token.to_str() {
                for part in text.split(',') {
                    let _ = cfg.apply_info_flag(part.trim());
                }
            }
        }
        cfg.info.get(logging::InfoFlag::Name)
    };
    let name_level = if itemize_changes_flag && !no_itemize_changes_flag {
        // upstream: generator.c:625-626 - the itemize emit gate fires for an
        // unchanged entry when `stdout_format_has_i > 1` (i.e. `-i` given at
        // least twice, captured by `itemize_changes_repeated`) OR
        // `INFO_GTE(NAME, 2)` (`-vv` / `--info=name2`, captured by
        // `name_info_level >= 2`). Either path surfaces unchanged rows.
        if name_info_level >= 2 || itemize_changes_repeated {
            NameOutputLevel::UpdatedAndUnchanged
        } else {
            NameOutputLevel::UpdatedOnly
        }
    } else {
        NameOutputLevel::Disabled
    };
    let debug = matches
        .remove_many::<OsString>("debug")
        .map_or_default(Iterator::collect);
    let ignore_existing = matches.get_flag("ignore-existing");
    let existing = matches.get_flag("existing");
    let update = matches.get_flag("update");
    let password_file = matches.remove_one::<OsString>("password-file");
    let password_command = matches.remove_one::<OsString>("password-command");
    // upstream: options.c does not range-check --protocol at parse time.
    // Incompatible versions fail during negotiation with RERR_PROTOCOL (exit 2).
    let protocol = matches.remove_one::<OsString>("protocol");
    let timeout = matches.remove_one::<OsString>("timeout");
    let contimeout = matches.remove_one::<OsString>("contimeout");
    let stop_options = stop_options_in_order(&mut matches);
    let out_format = matches.remove_one::<OsString>("out-format");
    let dparam: Vec<OsString> = matches
        .remove_many::<OsString>("dparam")
        .map_or_default(Iterator::collect);
    let itemize_changes = itemize_changes_flag && !no_itemize_changes_flag;
    let no_motd = matches.get_flag("no-motd") && !matches.get_flag("motd");

    // upstream: options.c:2291-2302 - `--fake-super` (am_root < 0) conflicts with
    // `-XX` (preserve_xattrs > 1); `-X`/`-XX` map to xattr levels 1/2 here.
    if fake_super == Some(true) && xattrs == Some(2) {
        return Err(option_error(
            program_name.as_str(),
            clap::error::ErrorKind::ArgumentConflict,
            "--fake-super conflicts with -XX",
        ));
    }

    // upstream: options.c:2446-2464 - `--confine-root` carries two validation
    // rules, and their ORDER is observable: a relative root reports the
    // absolute-path error even when `--insecure-links` is also present.
    //
    // The daemon arm (`am_daemon` clears `confine_root` outright) is not
    // reachable here: this parser only ever sees a client argv.
    let insecure_links = matches.get_flag("insecure-links");
    let confine_root = matches.get_one::<String>("confine-root").map(PathBuf::from);
    if let Some(root) = confine_root.as_deref() {
        if !root.is_absolute() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::InvalidValue,
                "--confine-root must be an absolute path\n",
            ));
        }
        // The opt-out restores the legacy open, which short-circuits the walk
        // that enforces the root - so the pair would silently mean no
        // confinement at all.
        if insecure_links {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--insecure-links cannot be combined with --confine-root\n",
            ));
        }
    }

    // upstream: options.c:2304-2308 - either write form with `--read-batch`.
    if read_batch.is_some() && (write_batch.is_some() || only_write_batch.is_some()) {
        return Err(option_error(
            program_name.as_str(),
            clap::error::ErrorKind::ArgumentConflict,
            "--write-batch and --read-batch can not be used together",
        ));
    }

    // upstream: options.c:2323-2349 - `--read-batch` cannot be combined with
    // `--files-from` or `--remove-source-files`/`--remove-sent-files`.
    if read_batch.is_some() {
        if !files_from.is_empty() {
            return Err(option_error(
                program_name.as_str(),
                clap::error::ErrorKind::ArgumentConflict,
                "--read-batch cannot be used with --files-from",
            ));
        }
        if remove_source_files {
            let which = if remove_sent_files { "sent" } else { "source" };
            return Err(option_error(
                program_name.as_str(),
                clap::error::ErrorKind::ArgumentConflict,
                format_args!("--read-batch cannot be used with --remove-{which}-files"),
            ));
        }
    }

    // upstream: options.c:2350-2355 - the shared `batch_name` (set by
    // --write-batch, --only-write-batch, or --read-batch) must be at most
    // MAX_BATCH_NAME_LEN bytes, else parse_arguments() aborts with
    // RERR_SYNTAX (1). Length is measured in bytes (strlen), matching
    // upstream's `strlen(batch_name) > MAX_BATCH_NAME_LEN`.
    if let Some(name) = write_batch
        .as_ref()
        .or(only_write_batch.as_ref())
        .or(read_batch.as_ref())
        && name.len() > MAX_BATCH_NAME_LEN
    {
        return Err(option_error(
            program_name.as_str(),
            clap::error::ErrorKind::ValueValidation,
            format_args!("the batch-file name must be {MAX_BATCH_NAME_LEN} characters or less."),
        ));
    }

    // upstream: options.c:2319-2322 - `--dry-run` zeroes `write_batch` for both
    // write forms (after the name check above, which still sees `batch_name`),
    // so a dry run creates neither the batch file nor its `.sh`.
    let (write_batch, only_write_batch) = if dry_run {
        (None, None)
    } else {
        (write_batch, only_write_batch)
    };

    // upstream: options.c:2505-2510 - a `--suffix` containing a slash is rejected
    // regardless of `--backup-dir`.
    if let Some(suffix) = backup_suffix.as_ref()
        && suffix.to_string_lossy().contains('/')
    {
        return Err(option_error(
            program_name.as_str(),
            clap::error::ErrorKind::ValueValidation,
            format_args!(
                "--suffix cannot contain slashes: {}",
                suffix.to_string_lossy()
            ),
        ));
    }

    // upstream: options.c:2502-2503,2534-2541 - without a usable backup dir the
    // suffix must be non-empty. A `--backup-dir` that named the destination
    // itself leaves the suffix at its "" default, so it is refused too.
    if backup_dir.is_none()
        && backup_suffix
            .as_ref()
            .map_or(backup_dir_given, |suffix| suffix.is_empty())
    {
        return Err(option_error(
            program_name.as_str(),
            clap::error::ErrorKind::ValueValidation,
            empty_backup_suffix_error(backup_dir_given),
        ));
    }

    // upstream: options.c:2368-2384,2356-2360 - `--delete` needs `--recursive`
    // (-r) or `--dirs` (-d), gated on the RESOLVED xfer_dirs. When neither -r nor
    // an explicit -d is given, `--files-from` (options.c:2316-2317) and
    // `--list-only` (options.c:2328-2329) still set xfer_dirs, so `--delete` is
    // permitted in those cases.
    if delete_mode.is_enabled() {
        let xfer_dirs = if recursive || old_dirs {
            true
        } else {
            match dirs {
                Some(value) => value,
                None => !files_from.is_empty() || list_only,
            }
        };
        if !xfer_dirs {
            return Err(option_error(
                program_name.as_str(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "--delete does not work without --recursive (-r) or --dirs (-d).",
            ));
        }
    }

    Ok(ParsedArgs {
        program_name,
        show_help,
        show_version,
        show_io_uring_status,
        show_lsm_status,
        human_readable,
        dry_run,
        list_only,
        remote_shell,
        remote_shell_from_env,
        connect_program,
        remote_options,
        refused_remote_option,
        local_sender: None,
        rsync_path,
        protect_args,
        old_args,
        address_mode,
        bind_address: bind_address_raw,
        sockopts,
        tcp_fastopen,
        blocking_io,
        archive,
        recursive,
        recursive_override,
        inc_recursive,
        dirs,
        delete_mode,
        delete_excluded,
        delete_missing_args,
        ignore_errors,
        backup,
        backup_dir,
        backup_suffix,
        checksum,
        checksum_choice,
        checksum_choice_arg,
        checksum_seed,
        size_only,
        ignore_times,
        ignore_existing,
        existing,
        ignore_missing_args,
        update,
        remainder,
        bwlimit,
        max_delete,
        min_size,
        max_size,
        block_size,
        modify_window,
        compress,
        no_compress,
        compress_level,
        compress_choice,
        compress_threads,
        compress_count,
        skip_compress,
        open_noatime,
        no_open_noatime,
        iconv,
        owner,
        group,
        chown,
        copy_as,
        usermap,
        groupmap,
        chmod,
        perms,
        super_mode,
        fake_super,
        times,
        omit_dir_times,
        omit_link_times,
        atimes,
        crtimes,
        acls,
        numeric_ids,
        hard_links,
        links,
        sparse,
        sparse_detect,
        fuzzy,
        copy_links,
        copy_dirlinks,
        copy_unsafe_links: copy_unsafe_links_option,
        keep_dirlinks,
        safe_links,
        munge_links,
        insecure_links,
        confine_root,
        trust_sender,
        server_mode,
        sender_mode,
        detach,
        daemon_mode,
        config,
        write_devices,
        devices,
        drop_devices,
        copy_devices,
        specials,
        force,
        qsort,
        relative,
        one_file_system,
        implied_dirs,
        mkpath,
        prune_empty_dirs,
        verbosity,
        quiet,
        progress: progress_setting,
        name_level,
        name_overridden,
        stats,
        eight_bit_output,
        partial,
        preallocate,
        fsync,
        io_uring_policy,
        io_uring_depth,
        zero_copy_policy,
        parallel_delta_scan,
        cow_policy,
        simd_override,
        delay_updates,
        delay_symlinks,
        niceness,
        partial_dir,
        temp_dir,
        log_file,
        log_file_format,
        write_batch,
        only_write_batch,
        read_batch,
        early_input,
        link_dests,
        remove_source_files,
        remove_sent_files,
        inplace,
        append,
        append_verify: append_verify_flag,
        msgs_to_stderr,
        stderr_mode,
        outbuf,
        max_alloc,
        itemize_changes,
        itemize_repeated: itemize_changes_repeated,
        whole_file,
        excludes,
        includes,
        compare_destinations,
        copy_destinations,
        link_destinations,
        exclude_from,
        include_from,
        filters: filter_args,
        filter_order,
        cvs_exclude,
        apple_double_skip,
        rsync_filter_shortcuts,
        files_from,
        from0,
        info,
        debug,
        xattrs,
        no_motd,
        password_file,
        password_command,
        protocol,
        timeout,
        contimeout,
        stop_options,
        out_format,
        daemon_port,
        #[cfg(feature = "quic")]
        quic,
        #[cfg(feature = "quic")]
        quic_ca,
        #[cfg(feature = "quic")]
        quic_cert,
        #[cfg(feature = "quic")]
        quic_key,
        #[cfg(feature = "quic")]
        quic_cc,
        #[cfg(feature = "quic")]
        quic_window,
        #[cfg(feature = "quic")]
        quic_cipher,
        dparam,
        no_iconv,
        executability,
        prefer_aes_gcm,
        ssh_cipher,
        ssh_connect_timeout,
        ssh_keepalive,
        ssh_identity,
        ssh_no_agent,
        ssh_strict_host_key_checking,
        ssh_ipv6,
        ssh_port,
        jump_host,
        rayon_threads,
        tokio_threads,
        checksum_threads,
    })
}
