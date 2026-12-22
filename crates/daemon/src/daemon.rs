//! Implementation details backing [`crate::run_daemon`].
//!
//! Hosts the TCP listener loop, `@RSYNCD:` greeting negotiation, module
//! authentication, and per-connection session management. Configuration is
//! loaded from `oc-rsyncd.conf` and parsed into [`RuntimeOptions`] before the
//! accept loop starts.

use dns_lookup::lookup_host;

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::HashSet;
use std::convert::TryFrom;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, SystemTime};
#[cfg(feature = "tracing")]
use tracing::instrument;

use std::process::{Command as ProcessCommand, Stdio};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use clap::{Arg, ArgAction, Command, builder::OsStringValueParser};
use core::client::TcpFastOpenMode;
use core::{
    auth::{
        DaemonAuthDigest, daemon_auth_digest_by_name, negotiate_server_daemon_digest,
        supported_daemon_digest_list, verify_daemon_auth_response,
    },
    bandwidth::{BandwidthLimitComponents, BandwidthLimiter, parse_bandwidth_limit},
    branding::{self, Brand, manifest},
    exit_code::ExitCode,
    message::{Message, Role},
    rsync_error, rsync_info, rsync_warning,
    server::{
        DaemonFileLog, DaemonLog, DaemonLogRow, HandshakeResult, ReferenceDirectory,
        ReferenceDirectoryKind, ServerConfig, ServerResult, ServerRole, ServerStats,
        ServerTransferHooks, SharedDaemonLog,
        config::parse_block_size_arg,
        run_server_with_handshake_adopting,
        writer::{MessageRoute, frame_code},
    },
};
use logging_sink::MessageSink;
use metadata::id_lookup::ConverterOutcome;
use protocol::{
    AdvertisedDigests, EARLY_INPUT_CMD, EARLY_INPUT_MAX_SIZE, LEGACY_DAEMON_PREFIX_LEN,
    LegacyDaemonMessage, MessageCode, MessageFrame, NegotiationError, ProtocolVersion,
    advertised_digests_in_greeting, filters::FilterRuleWireFormat, format_daemon_module_listing,
    format_legacy_daemon_message, iconv::FilenameConverter, is_version_banner,
    missing_greeting_token, parse_daemon_auth_response, parse_legacy_daemon_greeting_details,
    parse_legacy_daemon_message,
};

use crate::{
    auth::{ChallengeGenerator, KERNEL_RNG_UNAVAILABLE_WARNING},
    config::DaemonConfig,
    connection::{ConnectionState, InvalidTransition},
    daemon_stream::DaemonStream,
    error::DaemonError,
    systemd,
};

mod at_error;
pub(crate) mod handshake_deadline;
use handshake_deadline::{
    DeadlineBufRead, HandshakeDeadline, handshake_timeout, handshake_timeout_message,
};
mod help;
pub(crate) mod operator_file;
pub(crate) mod peer_address;
use peer_address::PeerAddress;

pub(crate) use self::at_error::AtError;

/// Concurrent session tracking for the daemon accept loop.
#[cfg(feature = "concurrent-sessions")]
pub mod session_registry;

/// Thread-safe connection pool with per-IP rate limiting.
#[cfg(feature = "concurrent-sessions")]
pub mod connection_pool;

#[cfg(all(test, feature = "concurrent-sessions"))]
mod concurrent_tests;

/// Tokio-based async session handling for the rsync daemon.
#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
pub mod async_session;

use self::help::help_text;

/// Exit code used when daemon functionality is unavailable.
pub(crate) const FEATURE_UNAVAILABLE_EXIT_CODE: i32 = 1;
/// Exit code for a usage/syntax error, mirroring upstream `RERR_SYNTAX`.
///
/// upstream: errcode.h:25 - `#define RERR_SYNTAX 1`. The daemon's read-only
/// push and write-only pull rejections call `exit_cleanup(RERR_SYNTAX)`
/// (main.c:964 in `do_server_sender()`, main.c:1203 in `do_server_recv()`).
pub(crate) const RERR_SYNTAX_EXIT_CODE: i32 = 1;
/// Exit code for a refused option or a failed `pre-xfer exec` script,
/// mirroring upstream `RERR_UNSUPPORTED`.
///
/// upstream: errcode.h:28 - `#define RERR_UNSUPPORTED 4`
///
/// A refused option and a failed `pre-xfer exec` script share one exit path:
/// upstream: clientserver.c:1263 - `if (!ret || err_msg) {` opens the single
/// post-`@RSYNCD: OK` fatal branch, and
/// upstream: clientserver.c:1276 - `exit_cleanup(RERR_UNSUPPORTED);` ends it.
/// That is the code the peer observes for both.
pub(crate) const RERR_UNSUPPORTED_EXIT_CODE: i32 = 4;
/// Exit code for a generic module-session abort (chroot/setuid/setgid syscall
/// failure, name-converter or early-exec spawn failure, and similar setup
/// errors that occur after the module child has been forked).
///
/// upstream: clientserver.c:rsync_module() - these paths `return -1` after
/// the `post-xfer exec` fork point (clientserver.c:966-991); the
/// forked child's `_exit(-1)` truncates to the low 8 bits, so the waiting
/// parent's `WEXITSTATUS()` observes 255.
pub(crate) const MODULE_ABORT_EXIT_CODE: i32 = 255;
/// Exit code returned when socket I/O fails.
const SOCKET_IO_EXIT_CODE: i32 = 10;

/// Maximum exit code representable by a Unix process.
pub(crate) const MAX_EXIT_CODE: i32 = u8::MAX as i32;

/// Default bind address when no CLI overrides are provided.
const DEFAULT_BIND_ADDRESS: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
/// Default port used for the development daemon listener.
const DEFAULT_PORT: u16 = 873;
/// Default `lock file` path used when no CLI or config value names one.
///
/// upstream: rsync.h:33 `#define DEFAULT_LOCK_FILE "/var/run/rsyncd.lock"`,
/// installed as the `lock_file` default by daemon-parm.txt:34. Upstream has
/// no per-platform default; on Windows the string resolves below the
/// installation root when it is opened, as Cygwin maps it
/// (`crate::posix_path`). It is opened lazily, per connection, only for a
/// non-zero `max connections` (connection.c:30-36).
const DEFAULT_LOCK_FILE: &str = "/var/run/rsyncd.lock";

/// Environment variable that overrides the default config file path (branded).
pub(crate) const BRANDED_CONFIG_ENV: &str = "OC_RSYNC_CONFIG";
/// Legacy environment variable for config file override; checked when `OC_RSYNC_CONFIG` is unset.
pub(crate) const LEGACY_CONFIG_ENV: &str = "RSYNCD_CONFIG";
/// Environment variable that overrides the default secrets file path (branded).
pub(crate) const BRANDED_SECRETS_ENV: &str = "OC_RSYNC_SECRETS";
/// Legacy environment variable for secrets file override; checked when `OC_RSYNC_SECRETS` is unset.
pub(crate) const LEGACY_SECRETS_ENV: &str = "RSYNCD_SECRETS";

/// Error payload returned to clients while daemon functionality is incomplete.
pub(crate) const HANDSHAKE_ERROR_PAYLOAD: &str =
    "@ERROR: daemon functionality is unavailable in this build";
/// Error payload sent when a host is denied access to a module.
///
/// upstream: clientserver.c:784 - `@ERROR: access denied to %s from %s (%s)\n`
/// where args are (name, host, addr).
pub(crate) const ACCESS_DENIED_PAYLOAD: &str =
    "@ERROR: access denied to {module} from {host} ({addr})";
/// Error payload sent when authentication fails on a protected module.
///
/// upstream: clientserver.c:816 - `@ERROR: auth failed on module %s\n`
pub(crate) const AUTH_FAILED_PAYLOAD: &str = "@ERROR: auth failed on module {module}";
/// Error payload sent when no digest the client offered is supported here.
///
/// `{digests}` is replaced with this build's own daemon-auth list, exactly as
/// upstream re-renders `get_default_nno_list()` into the message.
///
/// upstream: compat.c:893-895 `negotiate_daemon_auth()` - `@ERROR: your client
/// does not support one of our daemon-auth checksums: %s\n`, followed by
/// `exit_cleanup(RERR_UNSUPPORTED)`.
pub(crate) const UNSUPPORTED_AUTH_DIGEST_PAYLOAD: &str =
    "@ERROR: your client does not support one of our daemon-auth checksums: {digests}";
/// Exit code used when the client and daemon share no auth digest.
///
/// upstream: compat.c:895 - `exit_cleanup(RERR_UNSUPPORTED)`. The refusal happens
/// in the per-connection child, so the listening parent is unaffected; only the
/// single-session modes (stdio, inetd) surface it as the process exit status.
pub(crate) const UNSUPPORTED_AUTH_DIGEST_EXIT_CODE: ExitCode = ExitCode::Unsupported;
/// Error payload returned when a requested module does not exist.
///
/// upstream: clientserver.c:781 - `@ERROR: Unknown module '%s'\n`
pub(crate) const UNKNOWN_MODULE_PAYLOAD: &str = "@ERROR: Unknown module '{module}'";
/// Error payload returned when the client's first line is not a version banner.
///
/// upstream: clientserver.c:213-217 - `if (sscanf(buf, "@RSYNCD: %d.%d", ...) < 1)`
/// the server writes `@ERROR: protocol startup error\n` and drops the connection.
pub(crate) const PROTOCOL_STARTUP_ERROR_PAYLOAD: &str = "@ERROR: protocol startup error";
/// Error payload returned when a `#`-prefixed request is not a recognized command.
///
/// A `#`-prefixed line (e.g. `#bogus`) that is neither `#list` nor the
/// already-consumed `#early_input=` command is a command the daemon does not
/// understand. Upstream rejects it with a message distinct from the
/// unknown-module response, keeping the raw line (leading `#` included).
///
/// upstream: clientserver.c:1573 - `@ERROR: Unknown command '%s'\n`
pub(crate) const UNKNOWN_COMMAND_PAYLOAD: &str = "@ERROR: Unknown command '{command}'";
/// Error payload returned when a module reaches its connection cap.
///
/// upstream: clientserver.c:803 - `@ERROR: max connections (%d) reached -- try again later\n`
pub(crate) const MODULE_MAX_CONNECTIONS_PAYLOAD: &str =
    "@ERROR: max connections ({limit}) reached -- try again later";
/// Error payload returned when opening the module connection lock file fails.
///
/// upstream: clientserver.c:799 - `@ERROR: failed to open lock file\n`
pub(crate) const MODULE_LOCK_ERROR_PAYLOAD: &str = "@ERROR: failed to open lock file";
/// Error payload returned when chroot fails during module setup.
///
/// upstream: clientserver.c:1056 - `@ERROR: chroot failed\n`
pub(crate) const CHROOT_FAILED_PAYLOAD: &str = "@ERROR: chroot failed";
/// Error payload returned when chdir fails during module setup.
///
/// upstream: clientserver.c:698 - `@ERROR: chdir failed\n`
pub(crate) const CHDIR_FAILED_PAYLOAD: &str = "@ERROR: chdir failed";
/// Error payload returned when setuid fails after chroot.
///
/// upstream: clientserver.c:1133 - `@ERROR: setuid failed\n`
pub(crate) const SETUID_FAILED_PAYLOAD: &str = "@ERROR: setuid failed";
/// Error payload returned when setgid fails after chroot.
///
/// upstream: clientserver.c:1104 - `@ERROR: setgid failed\n`
pub(crate) const SETGID_FAILED_PAYLOAD: &str = "@ERROR: setgid failed";
/// Error payload returned when setgroups fails after chroot.
///
/// upstream: clientserver.c:1111 - `@ERROR: setgroups failed\n`
pub(crate) const SETGROUPS_FAILED_PAYLOAD: &str = "@ERROR: setgroups failed";
/// Error payload template returned when a module's uid NAME cannot be resolved
/// at connection time. `{uid}` is replaced with the offending name. This is a
/// distinct wire string from `SETUID_FAILED_PAYLOAD`, which reports a later
/// `setuid(2)` SYSCALL failure.
///
/// upstream: clientserver.c:841 - `io_printf(f_out, "@ERROR: invalid uid %s\n", p)`
pub(crate) const INVALID_UID_PAYLOAD: &str = "@ERROR: invalid uid {uid}";
/// Error payload template returned when a module's gid NAME cannot be resolved
/// at connection time. `{gid}` is replaced with the offending name. Distinct
/// from `SETGID_FAILED_PAYLOAD`, which reports a later `setgid(2)` SYSCALL
/// failure.
///
/// upstream: clientserver.c:707 - `io_printf(f_out, "@ERROR: invalid gid %s\n", gname)`
pub(crate) const INVALID_GID_PAYLOAD: &str = "@ERROR: invalid gid {gid}";
/// Error payload returned when a module is read-only and the client pushes.
///
/// upstream: main.c:1202 `do_server_recv()` - `rprintf(FERROR, "ERROR:
/// module is read only\n")`. This fires after `setup_protocol()` and
/// `io_start_multiplex_out()`, so the text is a plain `FERROR` message (no
/// `@ERROR:` greeting prefix) delivered inside a `MSG_ERROR_XFER` frame.
pub(crate) const MODULE_READ_ONLY_PAYLOAD: &str = "ERROR: module is read only";
/// Error payload returned when a module is write-only and the client pulls.
///
/// upstream: main.c:963 `do_server_sender()` - `rprintf(FERROR, "ERROR:
/// module is write only\n")`, delivered post-multiplex like the read-only
/// rejection above.
pub(crate) const MODULE_WRITE_ONLY_PAYLOAD: &str = "ERROR: module is write only";
/// Error payload returned when a client pulls from a read-only module with
/// `--remove-source-files`.
///
/// upstream: main.c:966-971 `do_server_sender()` - `rprintf(FERROR, "ERROR:
/// --remove-%s-files cannot be used with a read-only module\n", ...)`,
/// delivered post-multiplex like the two rejections above.
pub(crate) const REMOVE_SOURCE_READ_ONLY_PAYLOAD: &str =
    "ERROR: --remove-source-files cannot be used with a read-only module";
/// The same refusal for the deprecated `--remove-sent-files` spelling, which
/// upstream names in the message (`remove_source_files == 1 ? "source" :
/// "sent"`, main.c:969).
pub(crate) const REMOVE_SENT_READ_ONLY_PAYLOAD: &str =
    "ERROR: --remove-sent-files cannot be used with a read-only module";
mod module_state;
#[cfg(test)]
use self::module_state::TEST_CONFIG_CANDIDATES;
pub(crate) use self::module_state::{
    AuthUser, ConnectionLimiter, DeferredParam, DeferredTemplates, GidSetting, MaxConnections,
    ModuleConnectionError, ModuleDefinition, ModuleRuntime, PeerHost, UnresolvedId,
    UserAccessLevel, module_peer_hostname,
};
use self::module_state::{
    NameLookupFailure, malformed_peer_address, peer_host_display, resolve_peer_hostname,
};
#[cfg(test)]
pub(crate) use self::module_state::{
    TEST_SECRETS_CANDIDATES, TEST_SECRETS_ENV, TestSecretsEnvOverride,
    clear_test_hostname_overrides, set_test_forward_override, set_test_hostname_override,
    set_test_netgroup_members,
};
use self::module_state::{build_module_runtimes, build_module_runtimes_with_lock_file};

// upstream: log.c:142 logit() - every daemon log-file line is stamped
// with `%Y/%m/%d %H:%M:%S [pid] `, provided by the LogFileWriter wrapper.
type SharedLogSink = Arc<Mutex<MessageSink<logging_sink::logfile::LogFileWriter<std::fs::File>>>>;

include!("daemon/runtime_options/types.rs");
include!("daemon/runtime_options/parsing.rs");
include!("daemon/runtime_options/setters.rs");
include!("daemon/runtime_options/config.rs");
include!("daemon/runtime_options/accessors.rs");
include!("daemon/runtime_options/resolve.rs");
#[cfg(feature = "quic")]
include!("daemon/runtime_options/quic_identity.rs");
include!("daemon/runtime_options/tests.rs");

include!("daemon/sections/config_paths.rs");

include!("daemon/sections/config_parsing.rs");

include!("daemon/sections/module_definition.rs");

include!("daemon/sections/config_helpers.rs");

include!("daemon/sections/session_process.rs");

/// Runs the daemon orchestration using the provided configuration.
///
/// Parses runtime options from the `DaemonConfig` arguments, loads
/// `rsyncd.conf`, and either serves a single session over stdin/stdout
/// (inetd/connect-program mode) or binds a TCP listener and enters the
/// connection accept loop.
///
/// On Unix the accept loop forks a child per connection, so call it from a
/// single-threaded process: a child forked from a multithreaded one can
/// inherit locks held by threads it does not have. Debug builds check this.
/// upstream: socket.c:760 forks straight from `start_accept_loop()`, and the
/// daemon process never starts a thread.
///
/// upstream: clientserver.c:1810-1824 - `daemon_main()` checks
/// `is_inetd_socket(STDIN_FILENO)` before binding TCP. When stdin is a
/// connected stream socket with an `AF_INET`/`AF_INET6` peer (inetd, xinetd,
/// systemd socket activation), the daemon serves one session over the
/// inherited file descriptors and exits. Otherwise it proceeds to the normal
/// TCP accept loop.
///
/// # Errors
///
/// Returns a `DaemonError` if option parsing, config loading, or socket
/// binding fails.
#[cfg_attr(feature = "tracing", instrument(skip(config), name = "daemon_run"))]
pub fn run_daemon(mut config: DaemonConfig) -> Result<(), DaemonError> {
    let external_signal_flags = config.take_signal_flags();
    let pre_bound_listener = config.take_pre_bound_listener();
    let pre_bound_quic_sockets = config.take_pre_bound_quic_sockets();
    // upstream: clientserver.c:1812-1821 - an inetd daemon points stdout and
    // stderr at /dev/null before it reads rsyncd.conf, so neither config
    // diagnostics nor anything later lands on the descriptors inetd left. Its
    // options were parsed before that (main.c:1911), so their errors still
    // reach stderr.
    let inetd = is_stdin_socket();
    if inetd {
        RuntimeOptions::check_arguments(config.arguments(), config.brand())?;
        let _ = platform::daemonize::redirect_output_to_devnull();
    }
    let mut options = RuntimeOptions::parse_with_brand(
        config.arguments(),
        config.brand(),
        config.load_default_paths(),
    )?;

    apply_verbosity(options.verbosity());
    options.apply_niceness();

    // upstream: clientserver.c:1812 - `if (is_inetd_socket(STDIN_FILENO))`
    // serves a single session over stdio (inetd mode) instead of binding a
    // TCP listener.
    if inetd {
        return serve_inetd_session(options);
    }

    serve_connections(
        options,
        external_signal_flags,
        pre_bound_listener,
        pre_bound_quic_sockets,
        #[cfg(windows)]
        SessionSpawn::for_config(&config),
    )
}

/// Seeds the thread-local [`logging::VerbosityConfig`] from the daemon's
/// `-v` / `--verbose` counter so subsequent `info_gte` / `debug_gte` checks
/// emitted from the protocol and transfer crates respect the operator's
/// requested verbosity.
///
/// upstream: options.c:2224 `set_output_verbosity(verbose, DEFAULT_PRIORITY)`
/// runs once after option parsing. Without this seeding the daemon's
/// `INFO_GTE`/`DEBUG_GTE` checks short-circuit at level 0 regardless of how
/// many `-v` flags were stacked on the daemon command line.
pub(crate) fn apply_verbosity(level: u8) {
    logging::init(logging::VerbosityConfig::from_verbose_level(level));
}

/// Runs the daemon protocol over stdin/stdout for remote-shell daemon mode.
///
/// This implements the `--server --daemon` path where the daemon protocol is
/// served over inherited file descriptors instead of a TCP listener. Used when
/// a remote shell (e.g., SSH via `lsh.sh`) invokes the daemon, matching
/// upstream rsync's `start_daemon(STDIN_FILENO, STDOUT_FILENO)` in `main.c`.
///
/// The function loads configuration (from `--config` or default paths), builds
/// the module table, and serves a single connection on the provided
/// stdin/stdout streams. No TCP binding or signal handler registration occurs.
///
/// upstream: main.c:1975-1979 - under `am_server`, `if (am_daemon) return
/// start_daemon(STDIN_FILENO, STDOUT_FILENO);`
///
/// # Errors
///
/// Returns a `DaemonError` if configuration loading fails or the session
/// encounters an I/O error.
pub fn run_daemon_stdio(config: DaemonConfig) -> Result<(), DaemonError> {
    let brand = config.brand();
    // upstream: clientserver.c:1409-1417 `load_config()` - when invoked as
    // `--server --daemon` (rsh-spawned, am_daemon < 0) by a non-root user
    // without an explicit `--config`, upstream picks `RSYNCD_USERCONF`
    // (`./rsyncd.conf`, relative to CWD) instead of `/etc/rsyncd.conf`. The test harness
    // (`testsuite/daemon_test.py`) drops a `rsyncd.conf` symlink in the
    // scratch dir and invokes `rsync -e lsh.sh --rsync-path=oc-rsync host::`
    // - lsh.sh stays in CWD via `--no-cd`, so the CWD lookup is what makes
    // the per-test config visible. Without this branch, the daemon parses
    // an empty config, serves an empty module listing, and the upstream
    // `daemon` test fails with "module list did not contain the expected
    // modules". Inject `--config=rsyncd.conf` ahead of parse when a usable
    // CWD config exists and the caller did not supply one; the absolute
    // brand paths take over otherwise via `parse_with_brand`.
    let arguments: Vec<OsString> = if config.load_default_paths()
        && !config_argument_present(config.arguments())
        && PathBuf::from("rsyncd.conf").is_file()
    {
        let mut augmented = Vec::with_capacity(config.arguments().len() + 1);
        let mut config_flag = OsString::from("--config=");
        config_flag.push("rsyncd.conf");
        augmented.push(config_flag);
        augmented.extend(config.arguments().iter().cloned());
        augmented
    } else {
        config.arguments().to_vec()
    };
    let mut options =
        RuntimeOptions::parse_with_brand(&arguments, brand, config.load_default_paths())?;

    apply_verbosity(options.verbosity());
    options.apply_niceness();

    let RuntimeOptions {
        modules,
        motd_lines,
        bandwidth_limit,
        log_file,
        reverse_lookup,
        lock_file,
        daemon_timeout,
        unresolved_daemon_id,
        ..
    } = options;

    let (log_sink, log_fallback) = match log_file {
        Some(path) => match open_daemon_log_sink(&path, brand) {
            Ok(sink) => (Some(sink), None),
            Err(fallback) => (None, Some(fallback)),
        },
        None => (None, None),
    };
    if let Some(fallback) = &log_fallback {
        fallback.report();
    }

    // Apply Linux-only defense-in-depth startup hardenings before serving
    // the remote-shell daemon session. Mirrors the standalone and inetd
    // paths so PR_SET_NO_NEW_PRIVS and the LSM audit line apply uniformly
    // regardless of which entry point launched the daemon.
    apply_startup_hardening(log_sink.as_ref());

    let (modules, _connection_limiter) = build_module_runtimes_with_lock_file(modules, lock_file)?;

    // Verify required Linux capabilities are present before serving
    // the remote-shell daemon session. Same pre-flight as the standalone and
    // inetd paths so capability misconfiguration fails loud and uniformly.
    // No-op on non-Linux targets.
    if let Err(reason) = preflight_required_capabilities(&modules) {
        return Err(DaemonError::new(
            FEATURE_UNAVAILABLE_EXIT_CODE,
            rsync_error!(
                FEATURE_UNAVAILABLE_EXIT_CODE,
                format!("oc-rsyncd: error: {reason}")
            )
            .with_role(Role::Daemon),
        ));
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let pair = crate::daemon_stream::StdioPair::remote_shell(Box::new(stdin), Box::new(stdout));
    let stream = DaemonStream::stdio(pair);

    let peer = remote_shell_session_peer(log_sink.as_ref())?;

    // upstream: clientname.c `client_name` forward-confirms unconditionally;
    // per-module `forward lookup` governs the access-control match.
    let peer_host = if reverse_lookup {
        lookup_remote_peer_host(&peer, log_sink.as_ref())
    } else {
        None
    };

    if refuse_unresolved_daemon_id(unresolved_daemon_id.as_ref(), log_sink.as_ref()) {
        return single_session_exit(
            Ok(Some(SessionExit::Aborted)),
            "stdio daemon session failed",
        );
    }

    if let Some(log) = log_sink.as_ref() {
        log_connection(
            log,
            peer_host_display(peer_host.as_deref(), reverse_lookup),
            &peer,
        );
    }

    let outcome = handle_legacy_session(
        stream,
        peer,
        LegacySessionParams {
            modules: &modules,
            motd_lines: &motd_lines,
            daemon_limit: bandwidth_limit,
            log_sink,
            peer_host,
            reverse_lookup,
            daemon_timeout,
        },
    );

    single_session_exit(outcome, "stdio daemon session failed")
}

/// Resolves the peer of a daemon started behind a remote shell.
///
/// upstream: clientname.c:63-81 `client_addr()` with `am_daemon < 0` - a
/// remote-shell daemon takes the peer from the environment, seeded with
/// `0.0.0.0`. The seed is the security-relevant part: a fabricated `127.0.0.1`
/// matched `hosts allow = 127.0.0.1`, the canonical "local only" rule, and
/// admitted every client; `0.0.0.0` matches no realistic allow token.
///
/// A set-but-invalid variable falls through to `client_sockaddr()` on fd 0.
/// A socket stdin yields its peer. Behind sshd, stdin is a pipe, so
/// `getpeername` fails: upstream logs `rsyserr(FLOG, errno, "getpeername on
/// fd%d failed", fd)` and exits `RERR_SOCKETIO` (clientname.c:323-327), whose
/// trailer `log_exit()` writes to the log file and to stderr (log.c:1025-1051).
fn remote_shell_session_peer(log: Option<&SharedLogSink>) -> Result<PeerAddress, DaemonError> {
    match peer_address::remote_shell_peer_addr() {
        peer_address::RemoteShellPeer::Addr(peer) => Ok(peer),
        peer_address::RemoteShellPeer::Unusable(field) => peer_address::stdin_socket_peer(&field)
            .map_err(|error| {
                let code = ExitCode::SocketIo;
                let trailer = rsync_error!(code.as_i32(), code.description())
                    .with_role(Role::PreForkReceiver);
                if let Some(log) = log {
                    log_getpeername_failure(log, &error);
                    log_message(log, &trailer);
                }
                DaemonError::with_code(code, trailer)
            }),
    }
}

/// Runs the daemon orchestration using the hybrid tokio listener.
///
/// The configuration is parsed identically to [`run_daemon`], but the accept
/// loop is hosted on a tokio multi-thread runtime via
/// [`crate::async_listener::run_hybrid_listener`]. Each accepted connection is
/// served by the existing synchronous session handler on a dedicated OS thread
/// (see `ConnectionContext::serve_one_connection`), so the wire protocol,
/// auth, and transfer pipeline stay byte-identical with the sync daemon; only
/// the accept + task dispatch is asynchronous. The number of concurrent worker
/// threads is bounded so it never throttles below the configured
/// `max connections` (see `async_max_inflight`).
///
/// # Selection
///
/// This entrypoint is not the default. The TCP daemon dispatch selects it only
/// when the `async-daemon` cargo feature is compiled in **and** the
/// `OC_RSYNC_ASYNC_DAEMON` environment variable is set; otherwise the daemon
/// runs through [`run_daemon`]. It exists to enable the async-vs-sync daemon
/// concurrency benchmark and for downstream embedders opting in early.
///
/// # Limitation: privileged modules unsupported
///
/// Privilege drop, chroot, and setuid/setgid are **not** plumbed through the
/// async accept path. To avoid a silent security regression, this function
/// fails closed: if any module sets `uid`, `gid`, or `use chroot = true`
/// (`use chroot` defaults to unset, which upstream resolves to a chroot whenever
/// `chroot("/")` succeeds, clientserver.c:883-895), or a global daemon
/// `uid`/`gid`/`chroot` is configured, it returns a `DaemonError` instructing
/// the operator to use the synchronous daemon. Non-privileged modules
/// (`use chroot = false`, no `uid`/`gid`) - the benchmark case - run fine.
///
/// It also refuses to start as root. A root daemon drops every session to
/// `nobody` even when a module names no `uid` (upstream's default), and the
/// async path runs sessions inside the daemon process, so the first session
/// would drop the whole daemon.
///
/// # Signals
///
/// `SIGTERM` and `SIGINT` drain the listener as on the sync path. `SIGHUP` is
/// caught and ignored, and the listener keeps the configuration it started
/// with. This is not upstream behaviour: upstream treats `SIGHUP` like
/// `SIGINT` and terminates, and it never reloads on a signal; each forked
/// session re-reads `rsyncd.conf` instead.
///
/// upstream: main.c:1924 `SIGACTMASK(SIGHUP, sig_int)`; clientserver.c:1443
/// `start_daemon()` calls `load_config(0)` per connection.
///
/// # Errors
///
/// Returns a `DaemonError` if option parsing, config loading, capability
/// preflight, runtime construction, or the initial socket bind fails, or when
/// a privileged module is configured (see the limitation above).
#[cfg(feature = "async-daemon")]
#[cfg_attr(docsrs, doc(cfg(feature = "async-daemon")))]
pub fn run_async_daemon(mut config: DaemonConfig) -> Result<(), DaemonError> {
    let external_signal_flags = config.take_signal_flags();
    let _ = config.take_pre_bound_listener();
    let brand = config.brand();
    let options =
        RuntimeOptions::parse_with_brand(config.arguments(), brand, config.load_default_paths())?;

    apply_verbosity(options.verbosity());

    let max_connections = options.max_connections.map(NonZeroUsize::get);
    let socket_options_str = options.socket_options().map(str::to_string);
    let RuntimeOptions {
        bind_address,
        bind_address_failure,
        port,
        modules,
        motd_lines,
        bandwidth_limit,
        log_file,
        reverse_lookup,
        lock_file,
        proxy_protocol,
        proxy_protocol_hosts,
        daemon_uid,
        daemon_gid,
        unresolved_daemon_id,
        daemon_chroot,
        daemon_timeout,
        ..
    } = options;

    // Fail closed on privileged configuration: the async accept path does not
    // perform chroot or setuid/setgid, so silently serving a privileged module
    // would be a security regression. Reject up front with a clear message.
    if daemon_uid.is_some()
        || daemon_gid.is_some()
        || unresolved_daemon_id.is_some()
        || daemon_chroot.is_some()
    {
        return Err(async_privileged_module_error());
    }
    if daemon_is_root() {
        return Err(async_root_daemon_error());
    }
    // Sessions run inside this process, so none of them may confine it.
    #[cfg(unix)]
    mark_daemon_parent();

    let (log_sink, log_fallback) = match log_file {
        Some(path) => match open_daemon_log_sink(&path, brand) {
            Ok(sink) => (Some(sink), None),
            Err(fallback) => (None, Some(fallback)),
        },
        None => (None, None),
    };
    if let Some(fallback) = &log_fallback {
        fallback.report();
    }

    apply_startup_hardening(log_sink.as_ref());

    // The async listener has no SIGHUP reload path, so the daemon-wide limiter
    // is not retained past module construction.
    let (modules, _connection_limiter) = build_module_runtimes_with_lock_file(modules, lock_file)?;
    let modules: Arc<Vec<ModuleRuntime>> = Arc::new(modules);

    // Reject privileged per-module settings for the same reason as the global
    // checks above.
    for module in modules.iter() {
        if module.definition.uid.is_some()
            || module.definition.gid.is_some()
            || module.definition.unresolved_id.is_some()
            || module.definition.use_chroot
        {
            return Err(async_privileged_module_error());
        }
    }

    // Same capability preflight the sync path runs before binding.
    if let Err(reason) = preflight_required_capabilities(&modules) {
        return Err(DaemonError::new(
            FEATURE_UNAVAILABLE_EXIT_CODE,
            rsync_error!(
                FEATURE_UNAVAILABLE_EXIT_CODE,
                format!("oc-rsyncd: error: {reason}")
            )
            .with_role(Role::Daemon),
        ));
    }

    let client_socket_options: Arc<str> = Arc::from(socket_options_str.unwrap_or_default());

    // The async accept path carries the same trust gate as the sync one: a
    // PROXY header is read only from a listed trusted proxy, and an enabled
    // feature with no list warns once at startup (clientserver.c:1771-1777).
    let proxy_policy = ProxyProtocolPolicy::new(proxy_protocol, proxy_protocol_hosts);
    warn_if_proxy_protocol_trusts_nobody(&proxy_policy, log_sink.as_ref());

    let context = ConnectionContext::new(
        modules,
        Arc::new(motd_lines),
        log_sink,
        client_socket_options,
        bandwidth_limit,
        reverse_lookup,
        proxy_policy,
        daemon_timeout,
        unresolved_daemon_id,
    );

    if let Some(failure) = bind_address_failure {
        return Err(failure.into_error(port));
    }
    let bind_addr = std::net::SocketAddr::new(bind_address, port);
    let worker_threads = std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(8);

    // Reuse the existing platform signal handlers so SIGTERM/SIGINT (or the
    // Windows Service stop event injected via `signal_flags`) drains the
    // async loop the same way it drains the sync accept loop.
    let signal_flags = match external_signal_flags {
        Some(flags) => SignalFlags::from(flags),
        None => register_signal_handlers().map_err(|error| {
            DaemonError::new(
                FEATURE_UNAVAILABLE_EXIT_CODE,
                rsync_error!(
                    FEATURE_UNAVAILABLE_EXIT_CODE,
                    format!("failed to register signal handlers: {error}")
                )
                .with_role(Role::Daemon),
            )
        })?,
    };
    let shutdown = Arc::clone(&signal_flags.shutdown);

    // Bound concurrent in-flight connections to `max_connections` in addition
    // to any per-module `ConnectionLimiter` already enforced inside the
    // session handler, mirroring the sync path's daemon-level cap. `None`
    // leaves dispatch unbounded (matching the sync default).
    let admission = max_connections.map(|limit| Arc::new(tokio::sync::Semaphore::new(limit)));

    let worker: crate::async_listener::SyncWorker = Arc::new(move |stream, peer| {
        // Enforce the daemon-level connection cap by refusing to serve past
        // the limit. Acquiring fails only when the semaphore is exhausted; on
        // exhaustion write the same `@ERROR: max connections` refusal the sync
        // path emits, then drop the connection.
        let _permit = match admission.as_ref() {
            Some(sem) => match Arc::clone(sem).try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    refuse_async_connection_at_capacity(stream, peer, max_connections);
                    return Ok(());
                }
            },
            None => None,
        };
        context.serve_one_connection(stream, peer)
    });

    let max_inflight = async_max_inflight(max_connections);

    crate::async_listener::run_hybrid_listener(
        bind_addr,
        worker_threads,
        max_inflight,
        shutdown,
        worker,
    )
    .map_err(|error| {
        DaemonError::new(
            FEATURE_UNAVAILABLE_EXIT_CODE,
            rsync_error!(
                FEATURE_UNAVAILABLE_EXIT_CODE,
                format!("async-daemon listener failed: {error}")
            )
            .with_role(Role::Daemon),
        )
    })
}

/// Builds the fail-closed error returned when the async daemon is asked to
/// serve a privileged (`uid`/`gid`/`use chroot`) module.
///
/// The async accept path does not perform chroot or setuid/setgid, so serving
/// such a module would silently skip the privilege drop. Refusing at startup
/// keeps the security posture explicit.
#[cfg(feature = "async-daemon")]
fn async_privileged_module_error() -> DaemonError {
    DaemonError::new(
        FEATURE_UNAVAILABLE_EXIT_CODE,
        rsync_error!(
            FEATURE_UNAVAILABLE_EXIT_CODE,
            "async-daemon does not support privileged (uid/gid/chroot) modules; \
             use the sync daemon"
                .to_owned()
        )
        .with_role(Role::Daemon),
    )
}

#[cfg(feature = "async-daemon")]
fn async_root_daemon_error() -> DaemonError {
    DaemonError::new(
        FEATURE_UNAVAILABLE_EXIT_CODE,
        rsync_error!(
            FEATURE_UNAVAILABLE_EXIT_CODE,
            "async-daemon cannot run as root: a root daemon drops each session \
             to nobody, which the async path would do to the daemon itself; \
             use the sync daemon"
                .to_owned()
        )
        .with_role(Role::Daemon),
    )
}

/// Derives the concurrent-worker-thread cap for the async accept loop.
///
/// The accept loop bounds in-flight per-connection worker threads with a
/// semaphore for flood protection. That backstop must never be the binding
/// constraint below the operator's configured `max connections`: a daemon set
/// to `max connections = 1000` should serve up to 1000 concurrent sessions,
/// not the 512-thread flood floor. So the cap is the larger of the configured
/// limit and `DEFAULT_MAX_INFLIGHT_WORKERS`. When `max connections` is unset
/// (unbounded, matching the sync default) the floor alone applies. Keeping the
/// cap at or above the configured limit also preserves the per-session refusal
/// semantics: the `max connections` admission semaphore inside the worker still
/// fires first, emitting the upstream `@ERROR: max connections` reply rather
/// than silently parking the excess connection.
#[cfg(feature = "async-daemon")]
pub(crate) fn async_max_inflight(max_connections: Option<usize>) -> usize {
    use crate::async_listener::DEFAULT_MAX_INFLIGHT_WORKERS;
    match max_connections {
        Some(limit) => limit.max(DEFAULT_MAX_INFLIGHT_WORKERS),
        None => DEFAULT_MAX_INFLIGHT_WORKERS,
    }
}

/// Writes the upstream-compatible max-connections refusal to an accepted
/// async socket, then lets it drop.
///
/// upstream: clientserver.c:803 - `@ERROR: max connections (%d) reached --
/// try again later\n`. Mirrors the sync accept loop's `refuse_if_at_capacity`
/// wording so clients see an identical reply regardless of accept engine.
#[cfg(feature = "async-daemon")]
fn refuse_async_connection_at_capacity(
    mut stream: TcpStream,
    _peer: SocketAddr,
    limit: Option<usize>,
) {
    let limit = limit.unwrap_or(0);
    let payload = AtError::MaxConnections {
        limit: limit as i64,
    }
    .to_wire();
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

include!("daemon/sections/cli_args.rs");

/// Writes a `Message` to the given [`MessageSink`].
///
/// Delegates to `sink.write(message)`, providing a uniform call site for
/// diagnostic output across daemon entry points.
pub(crate) fn write_message<W: Write>(
    message: &Message,
    sink: &mut MessageSink<W>,
) -> io::Result<()> {
    sink.write(message)
}

include!("daemon/sections/legacy_messages.rs");

include!("daemon/sections/signals.rs");

#[cfg(unix)]
include!("daemon/sections/daemonize.rs");

include!("daemon/sections/server_runtime.rs");

include!("daemon/sections/session_runtime.rs");

include!("daemon/sections/greeting.rs");

include!("daemon/sections/privilege.rs");

include!("daemon/sections/sandbox_optout.rs");

include!("daemon/sections/seccomp.rs");

include!("daemon/sections/capabilities.rs");

include!("daemon/sections/hardening.rs");

include!("daemon/sections/log_format.rs");

include!("daemon/sections/variable_expansion.rs");

include!("daemon/sections/name_converter.rs");

include!("daemon/sections/module_access.rs");

include!("daemon/sections/xfer_exec.rs");

include!("daemon/sections/symlink_munge.rs");

include!("daemon/sections/proxy_protocol.rs");

include!("daemon/sections/auth_helpers.rs");

include!("daemon/sections/module_parsing.rs");

include!("daemon/sections/inetd.rs");
