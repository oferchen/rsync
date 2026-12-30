// Bandwidth-limit parsing and daemon error constructors.
//
// Parses the daemon `--bwlimit` value and builds the `DaemonError`
// instances used throughout daemon configuration parsing: config errors,
// parse/IO errors, repeated-CLI-argument errors, module-name validation, and
// network (bind/accept/stream) errors. Exit codes mirror upstream rsync.

/// Converts the daemon's `--bwlimit`, in KiB per second, to bytes per second.
///
/// `0` is no limit. Unlike the client's option it takes no size suffix.
///
/// Deviation from upstream: a negative number is refused. rsync takes it and
/// then paces nothing, although the operator asked for a limit.
///
/// upstream: options.c long_daemon_options[] - `bwlimit` is a `POPT_ARG_INT`.
fn parse_runtime_bwlimit(value: &str) -> Result<Option<NonZeroU64>, &'static str> {
    let kib = u64::try_from(parse_popt_int(value)?).map_err(|_| OVERFLOW)?;
    Ok(NonZeroU64::new(kib * 1024))
}

/// Refuses the daemon option `argument` with popt's `reason`.
///
/// upstream: options.c parse_arguments() - `rsync: <option>: <reason> (in
/// daemon mode)` and the hint at its `daemon_error:` label.
fn refused_daemon_option(argument: &OsStr, reason: &str, brand: Brand) -> DaemonError {
    let argument = argument.to_string_lossy();
    let program = brand.daemon_program_name();
    daemon_syntax_error(format!(
        "rsync: {argument}: {reason} (in daemon mode)\n(Type \"{program} --daemon --help\" for assistance with daemon mode.)"
    ))
}

/// Reads the number an option takes, or refuses it naming the word popt names:
/// the whole `--option=value`, or the value alone when it is a word of its own.
///
/// upstream: popt/popt.c poptBadOption() - `argv[next - 1]`.
fn read_option_number<T>(
    argument: &OsStr,
    value: &OsStr,
    brand: Brand,
    read: impl FnOnce(&str) -> Result<T, &'static str>,
) -> Result<T, DaemonError> {
    read(&value.to_string_lossy()).map_err(|reason| {
        let attached = argument.as_encoded_bytes().contains(&b'=');
        refused_daemon_option(if attached { argument } else { value }, reason, brand)
    })
}

/// upstream: options.c:1810-1814 and the shared `daemon_error:` label at
/// options.c:1853-1855.
fn dparam_missing_equals(value: &str, brand: Brand) -> DaemonError {
    let program = brand.daemon_program_name();
    daemon_syntax_error(format!(
        "--dparam value is missing an '=': {value}\n(Type \"{program} --daemon --help\" for assistance with daemon mode.)"
    ))
}

/// Refuses a daemon command line the way upstream's option parser does.
///
/// upstream: options.c:1833-1856 - the cause is printed bare, then
/// `exit_cleanup(RERR_SYNTAX)` adds its own trailer. `am_daemon` is not yet
/// set, so the trailer names the client role.
fn daemon_syntax_error(cause: String) -> DaemonError {
    DaemonError::with_code(
        ExitCode::Syntax,
        SYNTAX_ERROR_TRAILER
            .to_message()
            .with_role(Role::Client)
            .with_source(core::tracked_message_source!()),
    )
    .with_preamble(cause)
}

/// The `syntax or usage error` trailer (upstream: errcode.h RERR_SYNTAX).
const SYNTAX_ERROR_TRAILER: core::message::strings::ExitCodeMessage =
    match core::message::strings::exit_code_message(1) {
        Some(template) => template,
        None => panic!("exit code missing from the exit-code table"),
    };

fn config_error(text: String) -> DaemonError {
    DaemonError::new(
        FEATURE_UNAVAILABLE_EXIT_CODE,
        rsync_error!(FEATURE_UNAVAILABLE_EXIT_CODE, text).with_role(Role::Daemon),
    )
}

fn secrets_env_error(env: &'static str, path: &Path, detail: impl Into<String>) -> DaemonError {
    config_error(format!(
        "environment variable {env} points to invalid secrets file '{}': {}",
        path.display(),
        detail.into()
    ))
}

fn config_parse_error(path: &Path, line: usize, message: impl Into<String>) -> DaemonError {
    let text = format!(
        "failed to parse config '{}': {} (line {})",
        path.display(),
        message.into(),
        line
    );
    DaemonError::new(
        FEATURE_UNAVAILABLE_EXIT_CODE,
        rsync_error!(FEATURE_UNAVAILABLE_EXIT_CODE, text).with_role(Role::Daemon),
    )
}

fn config_io_error(action: &str, path: &Path, error: io::Error) -> DaemonError {
    let text = format!("failed to {action} config '{}': {error}", path.display());
    DaemonError::new(
        FEATURE_UNAVAILABLE_EXIT_CODE,
        rsync_error!(FEATURE_UNAVAILABLE_EXIT_CODE, text).with_role(Role::Daemon),
    )
}

/// A `--motd-file` / `--motd` that cannot be read names the motd, not the
/// config: the flag is oc-only and has no upstream message to mirror.
fn motd_io_error(path: &Path, error: io::Error) -> DaemonError {
    config_error(format!(
        "failed to read motd file '{}': {error}",
        path.display()
    ))
}

fn ensure_valid_module_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("module name must be non-empty and cannot contain whitespace");
    }

    if name
        .chars()
        .any(|ch| ch.is_whitespace() || ch == '/' || ch == '\\')
    {
        return Err("module name cannot contain whitespace or path separators");
    }

    Ok(())
}

/// Validates an already-collapsed `rsyncd.conf` `[section]` header name.
///
/// Deliberately separate from `ensure_valid_module_name`: the whitespace
/// collapse that makes a single interior space legal lives in
/// params.c:188 Section(), which upstream runs only while scanning a config-file
/// section header. The daemon's CLI `NAME=PATH` specs never pass through that
/// scanner, so they keep the stricter no-whitespace rule.
///
/// The caller must pass a name produced by `collapse_section_name`, so the only
/// whitespace it can still hold is a single interior space. Path separators
/// stay fatal exactly as they are for a CLI spec.
fn ensure_valid_section_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("module name must be non-empty and cannot contain whitespace");
    }

    if name.chars().any(|ch| ch == '/' || ch == '\\') {
        return Err("module name cannot contain whitespace or path separators");
    }

    Ok(())
}

fn duplicate_argument(option: &str) -> DaemonError {
    config_error(format!("duplicate daemon argument '{option}'"))
}

/// Reports two CLI `--module NAME=PATH` specs claiming the same module name, or
/// a CLI spec colliding with a module the config file already defined.
///
/// This is deliberately not reachable from a config file alone: a repeated
/// `[name]` header re-opens the section the first header created
/// (loadparm.c:457-462 add_a_section()), so the two blocks merge into one module.
/// `--module` has no upstream equivalent, and two specs for one name have no
/// merge order to follow, so the collision stays an error there.
fn duplicate_module(name: &str) -> DaemonError {
    config_error(format!("duplicate module definition '{name}'"))
}

fn bind_error(address: SocketAddr, error: io::Error) -> DaemonError {
    network_error("bind listener", address, error)
}

fn network_error<T: fmt::Display>(action: &str, target: T, error: io::Error) -> DaemonError {
    let text = format!("failed to {action} {target}: {error}");
    DaemonError::new(
        SOCKET_IO_EXIT_CODE,
        rsync_error!(SOCKET_IO_EXIT_CODE, text).with_role(Role::Daemon),
    )
}
