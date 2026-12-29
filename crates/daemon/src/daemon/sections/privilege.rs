/// Applies a chroot jail.
///
/// Delegates to [`enter_chroot`]. Failure is propagated to the caller so the
/// daemon refuses to serve rather than continuing without the requested
/// isolation.
///
/// On success, fires the `--debug=CHDIR` emission to mirror upstream
/// `util1.c:1615` (`[%s] change_dir(%s)`). Upstream's
/// `clientserver.c:1099` calls `change_dir(module_chdir, CD_NORMAL)`
/// immediately after `chroot(module_chdir)`; in oc-rsync the
/// `platform::privilege::apply_chroot` call performs both the chroot and the
/// follow-up `chdir("/")`, so the post-syscall `curr_dir` is `"/"` (the new
/// root). The emission carries the upstream `who_am_i()` role string for the
/// daemon's pre-fork code path (`"Receiver"`, see `rsync.c:1074` `who_am_i()`).
///
/// Caveat: chroot is process-wide. On Unix each session runs in its own
/// forked child, so the chroot is confined to that session. See
/// `docs/DAEMON_PROCESS_MODEL.md`.
///
/// upstream: `clientserver.c:1080-1099` `rsync_module()` - `chroot(module_chdir)`
/// then `change_dir(module_chdir, CD_NORMAL)` after sanitising the module
/// path; `@ERROR: chroot failed` returned to the client when chroot fails.
fn apply_chroot(module_path: &Path, log_sink: &SharedLogSink) -> io::Result<()> {
    let shown = fast_io::plain_path(module_path);
    if let Err(err) = enter_chroot(module_path) {
        // upstream: clientserver.c:1089 rsyserr(FLOG, errno, "chroot(\"%s\") failed", ...)
        let text = logging::rsyserr_io(
            "rsync",
            "Receiver",
            format_args!("chroot(\"{}\") failed", shown.display()),
            &err,
        );
        log_message(log_sink, &rsync_info!(text).with_role(Role::Daemon));
        return Err(err);
    }

    protocol::chdir::trace_change_dir(protocol::chdir::ChdirRole::PreForkReceiver, "/");

    let text = format!("chroot applied: '{}'", shown.display());
    let message = rsync_info!(text).with_role(Role::Daemon);
    log_message(log_sink, &message);

    Ok(())
}

/// Makes `path` the process root and working directory.
#[cfg(unix)]
fn enter_chroot(path: &Path) -> io::Result<()> {
    platform::privilege::apply_chroot(path)
}

/// Accepts `path` as a chroot target the way Cygwin's `chroot()` does.
///
/// Cygwin's chroot needs no privilege. It checks that the target is an
/// existing directory and records it as the root that later POSIX lookups
/// resolve below; it is a path prefix, not a jail, and confines nothing. The
/// session is anchored below the target by [`chroot_or_fallback`].
///
/// Cygwin: winsup/cygwin/syscalls.cc:3836-3859 `chroot()`.
#[cfg(not(unix))]
fn enter_chroot(path: &Path) -> io::Result<()> {
    cygwin_chroot_root(path).map(drop)
}

/// The directory a Cygwin `chroot(path)` makes the root: `path` resolved as
/// Cygwin resolves it, which must be an existing directory (`ENOENT`,
/// `ENOTDIR` otherwise).
///
/// Cygwin: winsup/cygwin/syscalls.cc:3841-3848.
#[cfg(any(not(unix), test))]
fn cygwin_chroot_root(path: &Path) -> io::Result<PathBuf> {
    let root = crate::posix_path::resolve_daemon_path(path)?;
    if std::fs::metadata(&root)?.is_dir() {
        Ok(root)
    } else {
        Err(io::Error::from(io::ErrorKind::NotADirectory))
    }
}

/// Probes whether this process can chroot, with upstream's no-op
/// `chroot("/")`.
///
/// Under Cygwin that call succeeds whenever the root is a directory, so an
/// unset `use chroot` resolves to yes there. Upstream's `chdir("/")` after a
/// successful probe is not repeated on Windows: the module `change_dir()` at
/// clientserver.c:1099 supersedes it.
///
/// upstream: clientserver.c:926 `chroot("/") < 0`.
fn probe_chroot_capability() -> io::Result<()> {
    #[cfg(unix)]
    {
        platform::privilege::probe_chroot_capability()
    }
    #[cfg(not(unix))]
    {
        cygwin_chroot_root(Path::new("/")).map(drop)
    }
}

/// Drops process privileges to the specified uid and gid.
///
/// Delegates to `platform::privilege::drop_privileges()`. The underlying call
/// sequence is `setgid` -> `setgroups` -> `setuid` (upstream
/// clientserver.c:1136-1174), with the irreversible `setuid` last. Any failure
/// is propagated; the
/// daemon must refuse to serve rather than continue as root.
///
/// Caveat: the identity change is process-wide (on Linux `setuid` reaches
/// every thread). On Unix each session runs in its own forked child, so the
/// drop is confined to that session.
///
/// upstream: `clientserver.c:1136-1174` `rsync_module()` - `setgid`/
/// `setgroups`/`setuid` after chroot. Each failure returns `@ERROR: setgid
/// failed`, `@ERROR: setgroups failed`, or `@ERROR: setuid failed` and the
/// connection is dropped.
fn drop_privileges(
    uid: Option<u32>,
    gids: &[u32],
    log_sink: &SharedLogSink,
) -> Result<(), platform::privilege::PrivilegeDropError> {
    if let Err(err) = platform::privilege::drop_privileges(uid, gids) {
        let message = rsync_info!(drop_failure_line(&err)).with_role(Role::Daemon);
        log_message(log_sink, &message);
        return Err(err);
    }

    if let Some(&primary) = gids.first() {
        let text = format!("dropped group privileges to gid {primary} (group set: {gids:?})");
        let message = rsync_info!(text).with_role(Role::Daemon);
        log_message(log_sink, &message);
    }

    if let Some(uid_val) = uid {
        let text = format!("dropped user privileges to uid {uid_val}");
        let message = rsync_info!(text).with_role(Role::Daemon);
        log_message(log_sink, &message);
    }

    Ok(())
}

/// The log line for a failed privilege-drop call.
///
/// upstream: clientserver.c:1139, :1146, :1168 `rsyserr(FLOG, errno, ...)`
fn drop_failure_line(error: &platform::privilege::PrivilegeDropError) -> String {
    logging::rsyserr_io(
        "rsync",
        "Receiver",
        format_args!("{} failed", error.call),
        &error.source,
    )
}

/// The reply for a failed privilege-drop call.
///
/// upstream: clientserver.c:1140, :1147, :1169
fn drop_failure_reply(call: platform::privilege::DropCall) -> AtError {
    use platform::privilege::DropCall;
    match call {
        DropCall::Setgid(_) => AtError::SetgidFailed,
        DropCall::Setgroups => AtError::SetgroupsFailed,
        DropCall::Setuid(_) => AtError::SetuidFailed,
    }
}

/// Splits a module path at the first `/./` marker into the outer chroot
/// root and the inner post-chroot working directory.
///
/// A path without `/./` chroots into the whole path, starting the session
/// at the new root (inner = `/`). A path with `/./` chroots into only the
/// portion before the marker and starts the session at the (still-absolute)
/// portion after it - upstream's inner/outer split, which leaves siblings
/// of the inner directory reachable inside the jail for modules that need
/// to share a parent directory with other served paths.
///
/// upstream: clientserver.c:937-958 `rsync_module()` - `strstr(module_dir,
/// "/./")` locates the marker; the outer half becomes `module_chdir` (the
/// chroot target) and the normalized remainder becomes `module_dir` (the
/// post-chroot `change_dir` target).
fn split_chroot_path(path: &Path) -> (PathBuf, PathBuf) {
    let Some((outer, inner)) = path.to_str().and_then(|s| s.split_once("/./")) else {
        return (path.to_path_buf(), PathBuf::from("/"));
    };
    let outer = if outer.is_empty() { "/" } else { outer };
    let inner = inner.trim_start_matches('/');
    let inner_path = if inner.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(format!("/{inner}"))
    };
    (PathBuf::from(outer), inner_path)
}

/// Resolves the effective per-module chroot decision, mirroring upstream's
/// tri-state `use_chroot` (`0`/`1`/unset).
///
/// - An explicit `use chroot = yes|no` always wins.
/// - Unset with a `/./` inner/outer marker in the path is treated as an
///   implicit `yes`: the path itself signals chroot intent, so no probe runs.
/// - Unset otherwise probes chroot capability with a no-op `chroot("/")`;
///   success resolves to `yes`, failure (typically `EPERM`, the common
///   rootless-daemon case) resolves to `no` with a log notice matching
///   upstream's wording.
///
/// upstream: clientserver.c:790,923-935 `rsync_module()`.
fn resolve_use_chroot(
    module: &ModuleDefinition,
    log_sink: Option<&SharedLogSink>,
    probe: impl FnOnce() -> io::Result<()>,
) -> bool {
    if module.use_chroot_explicit {
        return module.use_chroot;
    }
    if module.path.to_str().is_some_and(|s| s.contains("/./")) {
        return true;
    }
    match probe() {
        Ok(()) => true,
        Err(err) => {
            if let Some(log_sink) = log_sink {
                let notice = format!(
                    "chroot test failed: {}. Switching 'use chroot' from unset to false.",
                    logging::upstream_strerror(&err)
                );
                let message = rsync_warning!(notice).with_role(Role::Daemon);
                log_message(log_sink, &message);
            }
            false
        }
    }
}

/// Returns `definition` with its `use chroot` settled, the value every later
/// step of the session reads.
///
/// upstream: clientserver.c:922-935 settles an unset `use_chroot` once, before
/// the module is entered; the chroot (:1080), the `munge symlinks` default
/// (:1110-1111) and the forced `numeric ids` (:1328-1331) all read the settled
/// value, so a rootless daemon whose probe fails munges symlinks and keeps
/// names, as an unchrooted module does.
fn settle_use_chroot(
    definition: &ModuleDefinition,
    log_sink: Option<&SharedLogSink>,
    probe: impl FnOnce() -> io::Result<()>,
) -> ModuleDefinition {
    ModuleDefinition {
        use_chroot: resolve_use_chroot(definition, log_sink, probe),
        use_chroot_explicit: true,
        ..definition.clone()
    }
}

/// Whether a session enters a chroot or changes its user for this module, as
/// far as the configuration tells. A daemon that runs as root also does so for
/// other modules; see [`daemon_is_root`].
#[cfg(any(unix, feature = "async-daemon"))]
fn module_confines_its_session(definition: &ModuleDefinition) -> bool {
    definition.uid.is_some()
        || definition.gid.is_some()
        || definition.unresolved_id.is_some()
        || definition.use_chroot
}

/// The directory whose existence makes symlink munging unsafe for a module
/// whose `use chroot` is settled.
///
/// Upstream stats `SYMLINK_PREFIX` without its trailing slash after the
/// `chroot()`, so `/rsyncd-munged` names the jail's own entry - at the outer
/// half of a `/./` path - for a chrooted module, and the host's root entry
/// otherwise; never one inside an unchrooted module.
///
/// upstream: clientserver.c:1080-1084 (the chroot), :1112-1117 (the stat).
fn munge_prefix_dir(definition: &ModuleDefinition) -> PathBuf {
    let name = ::metadata::SYMLINK_MUNGE_PREFIX.trim_matches('/');
    if definition.use_chroot {
        split_chroot_path(&definition.path).0.join(name)
    } else {
        Path::new("/").join(name)
    }
}

/// The refusal `munge symlinks` ends a session with when `prefix_dir` exists
/// as a directory, and the status that session exits with.
///
/// upstream: clientserver.c:1116-1120 - `@ERROR: daemon security issue --
/// contact admin`, then `exit_cleanup(RERR_UNSUPPORTED)`.
fn munge_prefix_refusal(prefix_dir: &Path) -> Option<(AtError, SessionExit)> {
    std::fs::metadata(prefix_dir)
        .is_ok_and(|meta| meta.is_dir())
        .then(|| {
            (
                AtError::message("daemon security issue -- contact admin"),
                SessionExit::Refused(ExitCode::from_raw(RERR_UNSUPPORTED_EXIT_CODE)),
            )
        })
}

/// How a module's `use chroot` was carried out for one session.
#[derive(Debug, PartialEq, Eq)]
enum ChrootDecision {
    /// No chroot: `use chroot` is off, or was unset and the probe failed.
    Skipped,
    /// The process is jailed at the outer path and the session starts at
    /// `inner` inside it: `/` unless the path carried a `/./` marker.
    Jailed { inner: PathBuf },
    /// Windows: no jail. As under Cygwin, where chroot is a path prefix, the
    /// session is served from `root`, the inner path below the outer one.
    Anchored { root: PathBuf },
}

/// Applies chroot for a module, resolving the tri-state `use chroot`
/// decision and (when enabled) chrooting into the possibly `/./`-split
/// module path.
///
/// Once `use_chroot` resolves true - explicitly, via `/./`, or via a
/// successful probe - a failure of the chroot itself is always fatal,
/// matching upstream's unconditional `@ERROR: chroot failed` once the
/// tri-state is settled.
///
/// upstream: clientserver.c:923-1099 `rsync_module()`.
fn chroot_or_fallback(
    module: &ModuleDefinition,
    log_sink: &SharedLogSink,
) -> io::Result<ChrootDecision> {
    if !resolve_use_chroot(module, Some(log_sink), probe_chroot_capability) {
        return Ok(ChrootDecision::Skipped);
    }

    let (outer, inner) = split_chroot_path(&module.path);
    apply_chroot(&outer, log_sink)?;
    Ok(if cfg!(unix) {
        ChrootDecision::Jailed { inner }
    } else {
        ChrootDecision::Anchored {
            root: anchor_below(&outer, &inner),
        }
    })
}

/// The host path of the post-chroot path `inner` (absolute, `/` for the root
/// itself) under a chroot at `outer`.
fn anchor_below(outer: &Path, inner: &Path) -> PathBuf {
    match inner.strip_prefix("/") {
        Ok(relative) if !relative.as_os_str().is_empty() => outer.join(relative),
        _ => outer.to_path_buf(),
    }
}

/// The uid and complete group set the daemon will drop to for a connection.
///
/// upstream: clientserver.c:871-915 `rsync_module()` resolves the effective
/// identity before `setgid`/`setgroups`/`setuid`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DropTarget {
    /// Target uid, or `None` to leave the user identity unchanged.
    uid: Option<u32>,
    /// Complete group set (primary first). Empty leaves groups unchanged.
    gids: Vec<u32>,
}

/// A module identity that could not be resolved during connection setup,
/// tagged with the exact upstream `@ERROR` wording and the offending NAME.
///
/// Upstream distinguishes two failure points with two different strings: a
/// `user_to_uid()`/`group_to_gid()` NAME lookup that returns no match yields
/// `@ERROR: invalid uid <name>` / `@ERROR: invalid gid <name>`
/// (clientserver.c:875-878 / 736-741), which is separate from the later
/// `setuid`/`setgid` SYSCALL failures (clientserver.c:1163-1169 / 1138-1140). oc-rsync
/// resolves configured `uid`/`gid` names at parse time, so the only NAME that
/// reaches connection-time resolution is the `nobody` default a root daemon
/// falls back to when the module sets no explicit identity.
#[derive(Debug)]
enum DropResolutionError {
    /// A user NAME (the `nobody` default) failed to resolve.
    /// upstream: clientserver.c:877 `@ERROR: invalid uid %s`.
    InvalidUid(String),
    /// A group NAME (the `nobody` default) failed to resolve.
    /// upstream: clientserver.c:741 `@ERROR: invalid gid %s`.
    InvalidGid(String),
    /// A `gid = *` group enumeration failed - not a name lookup.
    /// upstream: clientserver.c:889-892 `want_all_groups`.
    GroupEnumeration(io::Error),
}

impl DropResolutionError {
    /// Maps the resolution failure to upstream's FLOG log text and the exact
    /// `@ERROR:` payload sent to the client, keeping both byte-identical to
    /// upstream so the client sees the same greeting-phase reply. This is the
    /// single point that decides resolution-vs-syscall wording, so the
    /// `invalid uid/gid` and `setuid/setgid failed` strings can never be
    /// collapsed again.
    ///
    /// upstream: clientserver.c:876-878 (`Invalid uid %s` / `@ERROR: invalid
    /// uid %s`) and clientserver.c:740-741 (`Invalid gid %s` / `@ERROR: invalid
    /// gid %s`).
    fn upstream_reply(&self) -> (String, AtError) {
        match self {
            Self::InvalidUid(name) => (
                format!("Invalid uid {name}"),
                AtError::InvalidUid(name.clone()),
            ),
            Self::InvalidGid(name) => (
                format!("Invalid gid {name}"),
                AtError::InvalidGid(name.clone()),
            ),
            Self::GroupEnumeration(err) => (
                format!("group enumeration failed: {err}"),
                AtError::SetuidFailed,
            ),
        }
    }
}

impl From<DropResolutionError> for io::Error {
    fn from(err: DropResolutionError) -> Self {
        match err {
            DropResolutionError::GroupEnumeration(inner) => inner,
            DropResolutionError::InvalidUid(name) => {
                Self::new(io::ErrorKind::NotFound, format!("invalid uid {name}"))
            }
            DropResolutionError::InvalidGid(name) => {
                Self::new(io::ErrorKind::NotFound, format!("invalid gid {name}"))
            }
        }
    }
}

/// Returns whether the daemon process currently has an effective uid of 0.
///
/// Delegates to the `platform` crate, which owns the `nix` dependency on every
/// Unix target (the daemon crate links `nix` only on Linux).
///
/// upstream: clientserver.c:871 `am_root = (uid == ROOT_UID)`. Non-Unix
/// platforms have no root uid and use the impersonation path instead.
fn daemon_is_root() -> bool {
    platform::privilege::is_effective_root()
}

/// Resolves the effective uid/gid drop for a module, applying upstream's
/// default-to-`nobody` policy when the daemon runs as root.
///
/// - An explicit module `uid` always wins; otherwise a root daemon defaults to
///   the `nobody` user (upstream clientserver.c:873
///   `am_root ? NOBODY_USER : NULL`).
/// - An explicit module `gid` list wins; `gid = *` expands to the target user's
///   full group set (clientserver.c:889-892 `want_all_groups`); otherwise a root
///   daemon defaults to the `nobody` group (clientserver.c:912-913).
/// - When the daemon is not root and the module sets no `uid`/`gid`, nothing is
///   dropped, matching `set_uid = 0` with an empty `gid_list`.
///
/// upstream: clientserver.c:871-915 `rsync_module()`.
fn resolve_drop_target(
    module: &ModuleDefinition,
    am_root: bool,
) -> Result<DropTarget, DropResolutionError> {
    let uid = match module.uid {
        Some(explicit) => Some(explicit),
        None if am_root => Some(
            resolve_nobody_uid()
                .map_err(|_| DropResolutionError::InvalidUid("nobody".to_owned()))?,
        ),
        None => None,
    };

    let gids = match module.gid.as_ref() {
        Some(GidSetting::List(list)) => list.clone(),
        Some(GidSetting::AllUserGroups { extra }) => {
            let mut all =
                resolve_all_user_groups(uid).map_err(DropResolutionError::GroupEnumeration)?;
            for gid in extra {
                if !all.contains(gid) {
                    all.push(*gid);
                }
            }
            all
        }
        None if am_root => vec![
            resolve_nobody_gid()
                .map_err(|_| DropResolutionError::InvalidGid("nobody".to_owned()))?,
        ],
        None => Vec::new(),
    };

    Ok(DropTarget { uid, gids })
}

/// Resolves the `nobody` user to its uid via NSS.
///
/// upstream: clientserver.c:873-875 `user_to_uid(NOBODY_USER, ...)`; NOBODY_USER is
/// `"nobody"` (config.h). Errors when the account is absent, mirroring
/// upstream's `@ERROR: invalid uid nobody`.
#[cfg(unix)]
fn resolve_nobody_uid() -> io::Result<u32> {
    metadata::id_lookup::lookup_user_by_name(b"nobody")?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "cannot drop to default user: no 'nobody' account (set an explicit uid)",
        )
    })
}

/// Non-Unix stub: only reachable via `am_root`, which is always false off Unix.
#[cfg(not(unix))]
fn resolve_nobody_uid() -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "default 'nobody' user drop is Unix-only",
    ))
}

/// Candidate names for the unprivileged default group, in upstream's order.
///
/// upstream: configure.sh:7504-7518 picks NOBODY_GROUP by probing `/etc/group`
/// at BUILD time - `nobody` if that group exists, else `nogroup`, else `nobody`
/// as a last resort. Debian and Ubuntu ship `nogroup`; most others ship
/// `nobody`, which is why a build configured on one family names a group the
/// other does not have.
///
/// oc ships ONE binary for every distribution, so the build-time answer is not
/// available to it. Probing the same names in the same order at RUNTIME is the
/// faithful mirror: it resolves to exactly what upstream would have baked in on
/// the host actually running the daemon, and it keeps working if the binary is
/// moved between distributions.
/// upstream: clientserver.c:913 `add_a_group(f_out, NOBODY_GROUP)`
#[cfg(unix)]
const NOBODY_GROUP_CANDIDATES: [&[u8]; 2] = [b"nobody", b"nogroup"];

/// Resolves the unprivileged default group to its gid via NSS.
///
/// Returns the first of [`NOBODY_GROUP_CANDIDATES`] that exists. Errors naming
/// every candidate when none does, mirroring upstream's `@ERROR: invalid gid`
/// while telling the operator which names were tried - upstream can name only
/// the single group it was configured with.
#[cfg(unix)]
fn resolve_nobody_gid() -> io::Result<u32> {
    resolve_first_existing_group(&NOBODY_GROUP_CANDIDATES)
}

/// Returns the gid of the first `candidates` entry that resolves.
///
/// Split from [`resolve_nobody_gid`] so the FALLBACK is testable independently
/// of which groups the test host happens to have: a test that only asserts
/// "the default group resolves" passes on a host carrying the first candidate
/// no matter whether the fallback works at all.
#[cfg(unix)]
fn resolve_first_existing_group(candidates: &[&[u8]]) -> io::Result<u32> {
    for candidate in candidates {
        if let Some(gid) = metadata::id_lookup::lookup_group_by_name(candidate)? {
            return Ok(gid);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cannot drop to default group: no 'nobody' or 'nogroup' group \
         (set an explicit gid)",
    ))
}

/// Non-Unix stub: only reachable via `am_root`, which is always false off Unix.
#[cfg(not(unix))]
fn resolve_nobody_gid() -> io::Result<u32> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "default 'nobody' group drop is Unix-only",
    ))
}

/// Resolves every group of the target uid for a `gid = *` directive.
///
/// Falls back to the current effective uid when no target uid is known (the
/// non-root, no-explicit-uid case), matching upstream's use of the resolved
/// `uid` variable in `want_all_groups`.
///
/// upstream: clientserver.c:889 `want_all_groups(f_out, uid)` ->
/// uidlist.c:645 `getallgroups()`.
#[cfg(unix)]
fn resolve_all_user_groups(uid: Option<u32>) -> io::Result<Vec<u32>> {
    let target = uid.unwrap_or_else(platform::privilege::effective_uid);
    metadata::id_lookup::supplementary_gids_for_uid(target)
}

/// Non-Unix stub: no NSS group list is available, so only the explicit extras
/// (resolved by the caller) apply.
#[cfg(not(unix))]
fn resolve_all_user_groups(_uid: Option<u32>) -> io::Result<Vec<u32>> {
    Ok(Vec::new())
}

/// Creates a fallback [`SharedLogSink`] for privilege operations when no log file
/// is configured.
fn open_privilege_fallback_sink() -> SharedLogSink {
    let devnull = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let file = OpenOptions::new()
        .write(true)
        .open(devnull)
        .unwrap_or_else(|_| {
            tempfile::tempfile().expect("open temporary file for privilege log sink")
        });
    Arc::new(Mutex::new(MessageSink::with_brand(
        logging_sink::logfile::LogFileWriter::new(file),
        Brand::Oc,
    )))
}

/// Creates a [`SharedLogSink`] backed by a temporary file for testing.
#[cfg(test)]
fn test_log_sink() -> SharedLogSink {
    let file = tempfile::tempfile().expect("create temp file for test log sink");
    Arc::new(Mutex::new(MessageSink::with_brand(
        logging_sink::logfile::LogFileWriter::new(file),
        Brand::Oc,
    )))
}

/// A stdio session whose client has sent nothing, and the file that collects
/// everything the daemon writes to the client.
#[cfg(test)]
fn captured_stdio_session() -> (DaemonStream, fs::File) {
    captured_stdio_session_with("")
}

/// As [`captured_stdio_session`], with a client that has sent `request`.
#[cfg(test)]
fn captured_stdio_session_with(request: &str) -> (DaemonStream, fs::File) {
    use std::io::{Seek, Write};

    let mut input = tempfile::tempfile().expect("client input");
    input.write_all(request.as_bytes()).expect("client request");
    input.rewind().expect("rewind the client request");
    let capture = tempfile::tempfile().expect("daemon output");
    let output = capture.try_clone().expect("second handle on the output");
    let pair = crate::daemon_stream::StdioPair::new(input, output).expect("stdio pair");
    (DaemonStream::stdio(pair), capture)
}

/// The bytes the daemon has written into `capture`.
#[cfg(test)]
fn captured(mut capture: fs::File) -> Vec<u8> {
    use std::io::Seek;

    let mut bytes = Vec::new();
    capture.rewind().expect("rewind the daemon output");
    capture
        .read_to_end(&mut bytes)
        .expect("read the daemon output");
    bytes
}

#[cfg(test)]
mod privilege_tests {
    use super::*;

    /// Runs the REAL connection-setup sequence
    /// ([`apply_privilege_restrictions_with_upstream_errors`], the only
    /// privilege-ordering owner) over a captured stdio connection and returns
    /// `(outcome_is_some, reply_bytes_as_text)`.
    ///
    /// Deliberately no seam of its own: the observable is the `@ERROR:` line the
    /// production function sends to the client, which is what tells the two
    /// failure stages apart on the wire, plus the confinement root it publishes
    /// through `fast_io::confinement` - the same state the ownership walk and
    /// the receiver's path resolution read in production.
    #[cfg(unix)]
    fn run_privilege_setup(module: ModuleDefinition) -> (bool, String) {
        let (stream, capture) = captured_stdio_session();
        let mut reader = BufReader::new(stream);
        let mut session_exit_code: Option<SessionExit> = None;
        let sink = test_log_sink();
        let runtime = ModuleRuntime::new(module, None);
        let peer = PeerAddress::from_socket(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        let module_log = OnceCell::new();
        let mut ctx = ModuleRequestContext {
            reader: &mut reader,
            daemon_limit: None,
            peer: &peer,
            session_peer_host: None,
            module_peer_host: None,
            reverse_lookup: false,
            request: &runtime.name,
            log_sink: Some(&sink),
            module_log: &module_log,
            messages: LegacyMessageCache::shared(),
            early_input_data: None,
            client_digests: AdvertisedDigests::Absent,
            unsupported_peer_protocol: None,
            session_exit_code: &mut session_exit_code,
            post_xfer_command: None,
            conn_state: ConnectionState::Authenticating,
        };

        let outcome =
            apply_privilege_restrictions_with_upstream_errors(&mut ctx, &runtime, None, &[])
                .expect("the setup sequence must not fail at the transport layer");

        let bytes = captured(capture);
        (
            outcome.is_some(),
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    /// A uid with no `passwd` entry, so a `gid = *` group enumeration against it
    /// cannot resolve. Probed rather than hardcoded: `(uid_t)-2` is a real
    /// account (`nobody`) on macOS, and any fixed number can collide with a
    /// site-local account. Panics rather than skipping if every candidate
    /// resolves - a silent skip would make the ordering test vacuous.
    #[cfg(unix)]
    fn unresolvable_uid() -> u32 {
        const CANDIDATES: [u32; 3] = [4_000_000_001, 3_999_999_991, 2_147_483_601];
        CANDIDATES
            .into_iter()
            .find(|uid| resolve_all_user_groups(Some(*uid)).is_err())
            .expect("no candidate uid lacks a passwd entry; the fixture cannot discriminate")
    }

    /// WHY: upstream resolves the drop identity at clientserver.c:873-915
    /// (`user_to_uid`, `want_all_groups`, `add_a_group`) and does not
    /// `chroot()` until clientserver.c:1088. Every impure arm of
    /// `resolve_drop_target` is an NSS lookup, so a jail without
    /// `/etc/passwd`, `/etc/group` and the NSS modules cannot answer it -
    /// resolving after the chroot turns the `nobody` default a root daemon
    /// applies to every module into `@ERROR: invalid uid nobody` and the module
    /// never serves.
    ///
    /// The two stages are told apart by the `@ERROR:` line the daemon puts on
    /// the wire, so the fixture makes BOTH fail and asserts which one spoke
    /// first: an unresolvable `uid` under `gid = *` (resolution fails) plus an
    /// explicit `use chroot = yes` on a path that does not exist (chroot
    /// fails). Resolution-first replies `@ERROR: setuid failed`;
    /// chroot-first replies `@ERROR: chroot failed`.
    ///
    /// Root-independent: chroot to a missing path fails with `ENOENT` for root
    /// too, and the resolution failure precedes every syscall, so no `setuid`
    /// ever runs in the test process.
    #[cfg(unix)]
    #[test]
    fn privilege_setup_resolves_the_drop_identity_before_the_chroot() {
        let module = ModuleDefinition {
            name: "ordering".to_owned(),
            path: PathBuf::from("/nonexistent_oc_rsync_order_xyz_31337"),
            use_chroot: true,
            use_chroot_explicit: true,
            uid: Some(unresolvable_uid()),
            gid: Some(GidSetting::AllUserGroups { extra: Vec::new() }),
            ..Default::default()
        };

        let (served, reply) = run_privilege_setup(module);
        assert!(
            !served,
            "both stages fail, so the module must not be served"
        );
        assert!(
            !reply.contains(AtError::ChrootFailed.line().as_ref()),
            "the chroot ran before the identity was resolved; \
             identity resolution must precede it (clientserver.c:891-915 vs :1088), got: {reply:?}"
        );
        assert_eq!(
            reply,
            format!("{}\n", AtError::SetuidFailed.line()),
            "an unresolvable drop identity must be reported from the resolution \
             stage, before any chroot is attempted, got: {reply:?}"
        );
    }

    /// WHY: the serving parent's identity is every later session's identity, so
    /// a session that reaches the chroot in the parent - a transport served
    /// in-process instead of in a forked child - must be refused rather than
    /// confine the whole daemon. The module asks for a chroot that would fail
    /// anyway: without the guard the reply is `@ERROR: chroot failed`, so only
    /// a guard that runs before the chroot produces the isolation refusal.
    #[cfg(unix)]
    #[test]
    fn privilege_setup_refuses_to_confine_the_daemon_parent() {
        let module = ModuleDefinition {
            name: "parent".to_owned(),
            path: PathBuf::from("/nonexistent_oc_rsync_parent_xyz_31337"),
            use_chroot: true,
            use_chroot_explicit: true,
            ..Default::default()
        };

        mark_daemon_parent();
        let (served, reply) = run_privilege_setup(module);

        assert!(
            !served,
            "the daemon parent must not serve a confined module"
        );
        assert_eq!(
            reply, "@ERROR: session is not isolated from the daemon\n",
            "the refusal must come before the chroot is attempted, got: {reply:?}"
        );
    }

    /// WHY: upstream opens `module_dirfd` on the served root at
    /// clientserver.c:1105, AFTER `chroot()` at :1088 - the root it pins is the
    /// post-chroot one. oc publishes the same root through
    /// `fast_io::confinement`, so hoisting that publish above the chroot would
    /// install a pre-chroot absolute path as the session root and would install
    /// it even for a connection the chroot then refuses to serve.
    ///
    /// Reads the published root back through the production accessor
    /// (`session_confinement_root`, the same one the ownership walk uses), not
    /// through a test hook.
    #[cfg(unix)]
    #[test]
    fn privilege_setup_publishes_no_confinement_root_when_the_chroot_fails() {
        let module = ModuleDefinition {
            name: "chroot-fails".to_owned(),
            path: PathBuf::from("/nonexistent_oc_rsync_publish_xyz_31337"),
            use_chroot: true,
            use_chroot_explicit: true,
            ..Default::default()
        };

        let (served, _reply) = run_privilege_setup(module);
        assert!(
            !served,
            "an explicit chroot that fails must refuse the module"
        );
        assert_eq!(
            fast_io::confinement::session_confinement_root(),
            None,
            "a refused chroot must leave no session root published; the publish \
             belongs below the chroot (clientserver.c:1088 then :1105)"
        );
    }

    /// WHY: the no-restriction early return - no chroot, no privilege drop - is
    /// the commonest rootless deployment, and it must still publish the module
    /// root: it is precisely the path a publish placed after the chroot block
    /// would skip, leaving the ownership walk with no root at all.
    ///
    /// Doubles as the control for the sibling test above: it proves
    /// `session_confinement_root()` does report a root when the sequence
    /// reaches the publish, so that test's `None` is a decision and not a
    /// permanently-empty observable.
    #[cfg(unix)]
    #[test]
    fn privilege_setup_publishes_the_confinement_root_on_the_no_restriction_path() {
        if platform::privilege::is_effective_root() {
            // A root daemon defaults to dropping to `nobody`, so this is not the
            // no-restriction path there - and letting the drop run would
            // irreversibly change the test process.
            return;
        }
        let root = tempfile::tempdir().expect("create module root");
        let module = ModuleDefinition {
            name: "plain".to_owned(),
            path: root.path().to_path_buf(),
            use_chroot: false,
            use_chroot_explicit: true,
            ..Default::default()
        };

        let (served, reply) = run_privilege_setup(module);
        assert!(
            served,
            "an unrestricted module must be served, got: {reply:?}"
        );
        // The publish canonicalises the root, which on macOS resolves the
        // `/var` -> `/private/var` symlink the temp directory sits behind.
        let expected = root
            .path()
            .canonicalize()
            .expect("canonicalise module root");
        assert_eq!(
            fast_io::confinement::session_confinement_root(),
            Some(expected),
            "the no-restriction early return must still publish the module root"
        );
    }

    /// Chroot failure must propagate so the daemon refuses to serve rather
    /// than continuing as root. Mirrors upstream `clientserver.c:1088-1091`
    /// where `@ERROR: chroot failed` is sent and the connection returns -1.
    #[cfg(unix)]
    #[test]
    fn apply_chroot_returns_err_for_nonexistent_path() {
        let sink = test_log_sink();
        let result = apply_chroot(
            std::path::Path::new("/nonexistent_oc_rsync_chroot_test_xyz_12345"),
            &sink,
        );
        assert!(result.is_err(), "chroot to missing path must fail");
    }

    /// WHY: upstream clientserver.c:873,912-913 - a root daemon whose module sets
    /// no `uid`/`gid` MUST drop to `nobody:nobody`, not keep serving as root.
    /// A regression here re-exposes the HIGH-severity default-root-worker gap.
    /// Asserts the resolver picks the `nobody` account, not that we perform a
    /// real setuid (which would corrupt the shared test process).
    #[cfg(unix)]
    #[test]
    fn resolve_drop_target_defaults_root_daemon_to_nobody() {
        let (Ok(Some(nobody_uid)), Ok(Some(nobody_gid))) = (
            metadata::id_lookup::lookup_user_by_name(b"nobody"),
            metadata::id_lookup::lookup_group_by_name(b"nobody"),
        ) else {
            // System without a `nobody` account/group: nothing to assert.
            return;
        };

        let module = ModuleDefinition {
            uid: None,
            gid: None,
            ..Default::default()
        };
        let target = resolve_drop_target(&module, true).expect("resolve nobody target");
        assert_eq!(
            target.uid,
            Some(nobody_uid),
            "root daemon must default uid to nobody"
        );
        assert_eq!(
            target.gids,
            vec![nobody_gid],
            "root daemon must default group set to [nobody]"
        );
    }

    /// WHY: upstream clientserver.c:870-871 recomputes `am_root` from the live
    /// uid; a non-root daemon with an unconfigured module leaves the identity
    /// untouched (`set_uid = 0`, empty `gid_list`). Guarantees we never attempt
    /// a spurious drop that would EPERM and break unprivileged daemons.
    #[test]
    fn resolve_drop_target_non_root_no_config_drops_nothing() {
        let module = ModuleDefinition {
            uid: None,
            gid: None,
            ..Default::default()
        };
        let target = resolve_drop_target(&module, false).expect("resolve empty target");
        assert_eq!(target.uid, None);
        assert!(target.gids.is_empty());
    }

    /// WHY: upstream clientserver.c:1138,1145 - `setgid(gid_array[0])` then
    /// `setgroups(gid_list)` install EXACTLY the configured list, clearing every
    /// inherited supplementary group. The resolver must hand `drop_privileges`
    /// the full list verbatim so the `setgroups` call replaces the group set.
    #[test]
    fn resolve_drop_target_gid_list_is_installed_verbatim() {
        let module = ModuleDefinition {
            uid: None,
            gid: Some(GidSetting::List(vec![4321, 27, 44])),
            ..Default::default()
        };
        let target = resolve_drop_target(&module, false).expect("resolve gid list");
        assert_eq!(
            target.gids,
            vec![4321, 27, 44],
            "the whole gid list must reach setgroups so inherited groups are cleared"
        );
        assert_eq!(target.uid, None);
    }

    /// WHY: upstream clientserver.c:873 - an explicit module `uid` overrides the
    /// nobody default even on a root daemon. Preserves existing deployments.
    #[cfg(unix)]
    #[test]
    fn resolve_drop_target_explicit_uid_overrides_nobody_default() {
        let module = ModuleDefinition {
            uid: Some(1234),
            gid: Some(GidSetting::List(vec![5678])),
            ..Default::default()
        };
        let target = resolve_drop_target(&module, true).expect("resolve explicit target");
        assert_eq!(target.uid, Some(1234));
        assert_eq!(target.gids, vec![5678]);
    }

    /// WHY: upstream clientserver.c:923-935 - when `use_chroot` is UNSET and the
    /// runtime `chroot()` probe fails (rootless daemon), the daemon switches to
    /// no-chroot instead of aborting. Non-root callers cannot chroot, so this
    /// reproduces the rootless case and asserts the connection is not refused.
    #[cfg(unix)]
    #[test]
    fn chroot_or_fallback_auto_disables_when_unset_and_probe_fails() {
        if platform::privilege::is_effective_root() {
            // A root tester could actually chroot; the fallback is untestable.
            return;
        }
        let module = ModuleDefinition {
            path: PathBuf::from("/nonexistent_oc_rsync_rootless_xyz_98765"),
            use_chroot: true,
            use_chroot_explicit: false,
            ..Default::default()
        };
        let sink = test_log_sink();
        let decision =
            chroot_or_fallback(&module, &sink).expect("unset use chroot must fall back, not error");
        assert_eq!(
            decision,
            ChrootDecision::Skipped,
            "rootless fallback must report chroot NOT applied"
        );
    }

    /// The inner path after a `/./` marker lands below the chroot target, and
    /// the root itself is the target: the host path the session serves from
    /// when chroot is a path prefix (Cygwin) rather than a jail.
    #[test]
    fn anchor_below_places_the_inner_path_under_the_chroot_target() {
        let outer = Path::new("/srv/outer");
        assert_eq!(anchor_below(outer, Path::new("/")), outer);
        assert_eq!(
            anchor_below(outer, Path::new("/in/ner")),
            Path::new("/srv/outer/in/ner")
        );
    }

    /// Cygwin's chroot accepts an existing directory and refuses anything
    /// else with `ENOENT` or `ENOTDIR` (syscalls.cc:3841-3848), without
    /// needing privilege.
    #[test]
    fn a_cygwin_chroot_needs_an_existing_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            cygwin_chroot_root(temp.path()).expect("a directory is accepted"),
            temp.path()
        );

        let missing = cygwin_chroot_root(&temp.path().join("missing")).expect_err("missing");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        let file = temp.path().join("file");
        std::fs::write(&file, b"x").expect("write file");
        let not_dir = cygwin_chroot_root(&file).expect_err("a file is no root");
        assert_eq!(not_dir.kind(), io::ErrorKind::NotADirectory);
    }

    /// On Windows an unset `use chroot` resolves to yes, as Cygwin's
    /// `chroot("/")` probe succeeds, and the session is anchored below the
    /// outer path instead of being served from the drive root.
    #[cfg(windows)]
    #[test]
    fn windows_chroot_anchors_the_session_below_the_outer_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("inner")).expect("inner dir");
        let module = ModuleDefinition {
            path: PathBuf::from(format!("{}/./inner", temp.path().display())),
            use_chroot: true,
            use_chroot_explicit: false,
            ..Default::default()
        };
        let decision = chroot_or_fallback(&module, &test_log_sink()).expect("chroot accepted");
        assert_eq!(
            decision,
            ChrootDecision::Anchored {
                root: temp.path().join("inner")
            }
        );
    }

    /// An explicit `use chroot` on a missing outer path is still fatal on
    /// Windows, as Cygwin's chroot fails with `ENOENT`.
    #[cfg(windows)]
    #[test]
    fn windows_chroot_to_a_missing_path_is_fatal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let module = ModuleDefinition {
            path: temp.path().join("missing"),
            use_chroot: true,
            use_chroot_explicit: true,
            ..Default::default()
        };
        let error = chroot_or_fallback(&module, &test_log_sink()).expect_err("missing outer");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    /// WHY: rsync 3.5.2 tells the client which call of the privilege drop
    /// failed (clientserver.c:1140 setgid, :1147 setgroups, :1169 setuid). An
    /// operator debugging a refused module reads that word, so a setgroups or
    /// setuid failure must not be reported as `setgid failed`.
    #[test]
    fn a_failed_drop_call_gets_its_own_upstream_reply() {
        use platform::privilege::DropCall;
        for (call, line) in [
            (DropCall::Setgid(12345), "@ERROR: setgid failed"),
            (DropCall::Setgroups, "@ERROR: setgroups failed"),
            (DropCall::Setuid(12345), "@ERROR: setuid failed"),
        ] {
            assert_eq!(drop_failure_reply(call).line(), line);
        }
    }

    /// WHY: the daemon log is where an operator finds which id and which errno
    /// a refused module failed on. The first two lines are the ones an rsync
    /// 3.5.2 daemon wrote for a gid and a group list it could not set
    /// (clientserver.c:1139, :1146); the third has the same form (:1168).
    #[cfg(unix)]
    #[test]
    fn a_failed_drop_call_is_logged_as_upstream_logs_it() {
        use platform::privilege::{DropCall, PrivilegeDropError};
        // EINVAL and EPERM have these numbers on every Unix the daemon runs on.
        let (einval, eperm) = (22, 1);
        for (call, errno, line) in [
            (
                DropCall::Setgid(12345),
                einval,
                "rsync: [Receiver] setgid 12345 failed: Invalid argument (22)",
            ),
            (
                DropCall::Setgroups,
                eperm,
                "rsync: [Receiver] setgroups failed: Operation not permitted (1)",
            ),
            (
                DropCall::Setuid(12345),
                eperm,
                "rsync: [Receiver] setuid 12345 failed: Operation not permitted (1)",
            ),
        ] {
            let source = io::Error::from_raw_os_error(errno);
            assert_eq!(
                drop_failure_line(&PrivilegeDropError { call, source }),
                line
            );
        }
    }

    /// WHY: upstream clientserver.c:736-741 / 873-878 - a uid/gid NAME that
    /// fails to resolve is a DISTINCT failure point from the setgid/setuid
    /// SYSCALL failures (clientserver.c:1138 / 1163). The resolution failure
    /// must reply `@ERROR: invalid uid/gid <name>` (FLOG `Invalid uid/gid
    /// <name>`), never `@ERROR: setuid failed`. Collapsing the two hides which
    /// stage failed from the operator and diverges from upstream's wire output.
    /// Pins both strings so they can never be merged again.
    #[test]
    fn drop_resolution_error_maps_to_upstream_invalid_strings() {
        let (flog, error) = DropResolutionError::InvalidUid("nobody".to_owned()).upstream_reply();
        assert_eq!(flog, "Invalid uid nobody");
        assert_eq!(error.line(), "@ERROR: invalid uid nobody");
        assert_ne!(
            error.line(),
            SETUID_FAILED_PAYLOAD,
            "resolution failure must not reuse the setuid syscall string"
        );

        let (flog, error) = DropResolutionError::InvalidGid("nobody".to_owned()).upstream_reply();
        assert_eq!(flog, "Invalid gid nobody");
        assert_eq!(error.line(), "@ERROR: invalid gid nobody");
        assert_ne!(
            error.line(),
            SETGID_FAILED_PAYLOAD,
            "resolution failure must not reuse the setgid syscall string"
        );
    }

    /// WHY: upstream clientserver.c:873-878 - when a root daemon's `nobody`
    /// default user does not resolve, `user_to_uid()` fails and the daemon
    /// replies `@ERROR: invalid uid nobody`. This drives the real
    /// `resolve_drop_target` path (not just the mapping helper) on hosts that
    /// lack a `nobody` account; hosts that have one skip, since the resolution
    /// then legitimately succeeds.
    #[cfg(unix)]
    #[test]
    fn resolve_drop_target_missing_nobody_maps_to_invalid_uid() {
        if metadata::id_lookup::lookup_user_by_name(b"nobody")
            .ok()
            .flatten()
            .is_some()
        {
            return;
        }
        let module = ModuleDefinition {
            uid: None,
            gid: None,
            ..Default::default()
        };
        let err = resolve_drop_target(&module, true).expect_err("missing nobody must fail");
        let (flog, error) = err.upstream_reply();
        assert_eq!(error.line(), "@ERROR: invalid uid nobody");
        assert_eq!(flog, "Invalid uid nobody");
        assert_ne!(error.line(), SETUID_FAILED_PAYLOAD);
    }

    /// WHY: upstream clientserver.c:923 - an EXPLICIT `use chroot = yes` has no
    /// unset-fallback escape; a chroot failure must abort so the operator's
    /// isolation guarantee is never silently dropped.
    #[cfg(unix)]
    #[test]
    fn chroot_or_fallback_is_fatal_when_explicitly_requested() {
        if platform::privilege::is_effective_root() {
            return;
        }
        let module = ModuleDefinition {
            path: PathBuf::from("/nonexistent_oc_rsync_explicit_xyz_98765"),
            use_chroot: true,
            use_chroot_explicit: true,
            ..Default::default()
        };
        let sink = test_log_sink();
        assert!(
            chroot_or_fallback(&module, &sink).is_err(),
            "explicit use chroot must not silently fall back"
        );
    }

    /// WHY: upstream clientserver.c:937-958 - a module path without `/./`
    /// chroots into the whole path and starts the session at the new root.
    /// Pure path-string logic, no syscall involved.
    #[test]
    fn split_chroot_path_without_marker_chroots_whole_path() {
        let (outer, inner) = split_chroot_path(Path::new("/var/data/module"));
        assert_eq!(outer, PathBuf::from("/var/data/module"));
        assert_eq!(inner, PathBuf::from("/"));
    }

    /// WHY: upstream clientserver.c:938-947 - a `/./` marker splits the path
    /// into the outer chroot root and the inner post-chroot working
    /// directory, e.g. `path = /var/data/./module` chroots to `/var/data`
    /// then starts the session at `/module` (still reachable: siblings of
    /// `module` under `/var/data` remain inside the jail).
    #[test]
    fn split_chroot_path_splits_at_first_slash_dot_marker() {
        let (outer, inner) = split_chroot_path(Path::new("/var/data/./module"));
        assert_eq!(outer, PathBuf::from("/var/data"));
        assert_eq!(inner, PathBuf::from("/module"));
    }

    /// WHY: a marker at the very end of the path (empty inner segment)
    /// normalizes to the root, matching upstream's `module_dirlen` resetting
    /// to 0 for a trailing `/./`.
    #[test]
    fn split_chroot_path_trailing_marker_normalizes_inner_to_root() {
        let (outer, inner) = split_chroot_path(Path::new("/var/data/./"));
        assert_eq!(outer, PathBuf::from("/var/data"));
        assert_eq!(inner, PathBuf::from("/"));
    }

    /// WHY: only the FIRST `/./` marker is a split point; a nested module
    /// tree that happens to contain a second `/./` further down stays part
    /// of the inner half, matching `strstr`'s first-match semantics.
    #[test]
    fn split_chroot_path_only_splits_at_first_marker() {
        let (outer, inner) = split_chroot_path(Path::new("/a/./b/./c"));
        assert_eq!(outer, PathBuf::from("/a"));
        assert_eq!(inner, PathBuf::from("/b/./c"));
    }

    /// WHY: upstream clientserver.c:923-925 - `strstr(module_dir, "/./") !=
    /// NULL` short-circuits the tri-state straight to enabled, with no
    /// `chroot("/")` probe at all. This must hold even on an unprivileged
    /// runner (no root guard needed), because the marker check happens
    /// before the probe would ever run.
    #[test]
    fn resolve_use_chroot_slash_dot_marker_skips_probe() {
        let module = ModuleDefinition {
            path: PathBuf::from("/some/outer/./inner"),
            use_chroot: true,
            use_chroot_explicit: false,
            ..Default::default()
        };
        let sink = test_log_sink();
        assert!(
            resolve_use_chroot(&module, Some(&sink), probe_chroot_capability),
            "a /./ marker must resolve to chroot-enabled without probing"
        );
    }

    /// WHY: an explicit `use chroot = no` always wins, even when the path
    /// carries a `/./` marker - upstream only consults the marker when the
    /// tri-state is unset (`use_chroot < 0`).
    #[test]
    fn resolve_use_chroot_explicit_false_overrides_slash_dot_marker() {
        let module = ModuleDefinition {
            path: PathBuf::from("/some/outer/./inner"),
            use_chroot: false,
            use_chroot_explicit: true,
            ..Default::default()
        };
        let sink = test_log_sink();
        assert!(
            !resolve_use_chroot(&module, Some(&sink), probe_chroot_capability),
            "explicit 'use chroot = no' must not be overridden by a /./ marker"
        );
    }

    /// WHY: upstream picks NOBODY_GROUP at BUILD time by probing /etc/group -
    /// `nobody` if present, else `nogroup` (configure.sh:7388-7398). Debian and
    /// Ubuntu ship only `nogroup`. oc ships one binary for every distribution,
    /// so it must probe the same names in the same order at RUNTIME or a root
    /// daemon on those distributions dies with `@ERROR: invalid gid nobody`
    /// where upstream succeeds.
    ///
    /// Exercises the FALLBACK specifically. Asserting only that the real
    /// default group resolves would pass on any host carrying the first
    /// candidate regardless of whether the fallback works, so this drives a
    /// synthetic list whose first entry cannot exist.
    #[cfg(unix)]
    #[test]
    fn resolve_first_existing_group_falls_through_to_the_later_candidate() {
        let Ok(Some(expected)) = metadata::id_lookup::lookup_group_by_name(b"nobody") else {
            // Host lacks `nobody`; the sibling `nogroup` arm below covers it.
            return;
        };

        let candidates: [&[u8]; 2] = [b"oc-rsync-no-such-group-zz", b"nobody"];
        let gid = resolve_first_existing_group(&candidates)
            .expect("must fall through the missing first candidate");
        assert_eq!(
            gid, expected,
            "fallback must resolve the second candidate, not the first"
        );
    }

    /// WHY: the candidate ORDER is upstream's, not ours - configure.sh prefers
    /// `nobody` and only then `nogroup`. A host carrying both must therefore
    /// pick `nobody`, matching what upstream would have baked in there.
    #[cfg(unix)]
    #[test]
    fn nobody_group_candidates_mirror_upstream_probe_order() {
        assert_eq!(
            NOBODY_GROUP_CANDIDATES,
            [b"nobody".as_slice(), b"nogroup".as_slice()],
            "order mirrors configure.sh:7388-7398 (nobody, then nogroup)"
        );
    }

    /// WHY: a root daemon with no explicit `gid` must find SOME unprivileged
    /// group on any host that has either candidate. This is the end-to-end
    /// regression guard for the Debian/Ubuntu case - before the fallback it
    /// failed there outright.
    #[cfg(unix)]
    #[test]
    fn default_group_resolves_when_either_candidate_exists() {
        let has_any = NOBODY_GROUP_CANDIDATES.iter().any(|candidate| {
            matches!(
                metadata::id_lookup::lookup_group_by_name(candidate),
                Ok(Some(_))
            )
        });
        if !has_any {
            return;
        }

        assert!(
            resolve_nobody_gid().is_ok(),
            "a host carrying 'nobody' or 'nogroup' must resolve a default group"
        );
    }

    /// upstream: clientserver.c:1112-1117 - after the chroot, `/rsyncd-munged`
    /// is the jail's own entry, at the outer half of a `/./` path.
    #[test]
    fn munge_prefix_dir_is_the_chroot_jails_entry() {
        let split = ModuleDefinition {
            path: PathBuf::from("/srv/outer/./inner"),
            use_chroot: true,
            ..Default::default()
        };
        assert_eq!(
            munge_prefix_dir(&split),
            Path::new("/srv/outer/rsyncd-munged")
        );
        let whole = ModuleDefinition {
            path: PathBuf::from("/srv/mod"),
            use_chroot: true,
            ..Default::default()
        };
        assert_eq!(
            munge_prefix_dir(&whole),
            Path::new("/srv/mod/rsyncd-munged")
        );
    }

    /// upstream: clientserver.c:1112-1117 - without a chroot the stat of the
    /// absolute `/rsyncd-munged` reaches the host root, never the module.
    #[test]
    fn munge_prefix_dir_is_the_host_root_entry_without_chroot() {
        let module = ModuleDefinition {
            path: PathBuf::from("/srv/mod"),
            use_chroot: false,
            ..Default::default()
        };
        assert_eq!(munge_prefix_dir(&module), Path::new("/rsyncd-munged"));
    }

    /// upstream: clientserver.c:1116-1120 - an existing prefix directory ends
    /// the session with the fixed line and `exit_cleanup(RERR_UNSUPPORTED)`;
    /// a missing one, or a file of that name, does not.
    #[test]
    fn munge_prefix_refusal_exits_unsupported_for_an_existing_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prefix = dir.path().join("rsyncd-munged");
        assert!(munge_prefix_refusal(&prefix).is_none());
        std::fs::write(&prefix, b"").expect("plant a file");
        assert!(munge_prefix_refusal(&prefix).is_none());
        std::fs::remove_file(&prefix).expect("remove the file");
        std::fs::create_dir(&prefix).expect("plant the directory");
        let (error, exit) = munge_prefix_refusal(&prefix).expect("refusal");
        assert_eq!(
            error.line(),
            "@ERROR: daemon security issue -- contact admin"
        );
        assert_eq!(exit.code().as_i32(), 4);
        assert!(matches!(exit, SessionExit::Refused(_)));
    }

    /// upstream: clientserver.c:922-935, 1110-1111 - a failed probe switches
    /// an unset `use chroot` to false before the munge default reads it.
    #[test]
    fn settle_use_chroot_takes_the_probe_result_for_an_unset_use_chroot() {
        let unset = ModuleDefinition {
            path: PathBuf::from("/srv/mod"),
            use_chroot: true,
            use_chroot_explicit: false,
            ..Default::default()
        };
        let sink = test_log_sink();
        let refused =
            settle_use_chroot(&unset, Some(&sink), || Err(io::Error::from_raw_os_error(1)));
        assert!(!refused.use_chroot);
        assert!(refused.use_chroot_explicit, "settled once, never re-probed");
        assert!(refused.effective_munge_symlinks());

        let granted = settle_use_chroot(&unset, None, || Ok(()));
        assert!(granted.use_chroot);
        assert!(!granted.effective_munge_symlinks());

        let explicit_no = ModuleDefinition {
            use_chroot: false,
            use_chroot_explicit: true,
            ..unset
        };
        let kept = settle_use_chroot(&explicit_no, None, || {
            panic!("an explicit `use chroot` must not be probed")
        });
        assert!(!kept.use_chroot);
    }
}
