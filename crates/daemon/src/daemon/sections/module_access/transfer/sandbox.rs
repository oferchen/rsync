// Privilege drop, chroot, path validation, and LSM sandbox engagement
// (Landlock + seccomp) applied before the transfer engine runs.
/// Applies chroot and privilege restrictions, sending upstream-compatible
/// `@ERROR` messages on failure.
///
/// Upstream sends distinct error strings for each failure type:
/// - `@ERROR: chroot failed` (clientserver.c:1090)
/// - `@ERROR: setgid failed` (clientserver.c:1140)
/// - `@ERROR: setgroups failed` (clientserver.c:1147)
/// - `@ERROR: setuid failed` (clientserver.c:1169)
///
/// Returns `Ok(Some(outcome))` when restrictions applied successfully or were
/// not configured; `outcome.chroot_applied` records whether the process is
/// actually chrooted (false after a rootless auto-fallback). Returns `Ok(None)`
/// after sending an error to the client.
///
/// A `chroot()`/`setgid()`/`setuid()` syscall failure runs the module's post-xfer
/// exec hook before returning: upstream: clientserver.c:1080-1175 -
/// these syscalls execute after the post-xfer-exec fork point (964-992), so
/// the waiting parent still observes the child's exit and still fires the
/// hook. A `resolve_drop_target` uid/gid *name* resolution failure does not:
/// upstream: clientserver.c:875-878/739-741 - that lookup runs before the
/// fork point, so the waiting parent never sees a child at all.
/// Publishes this module's `insecure links` opt-out for the ownership walk.
///
/// upstream: `syscall.c:158-163` `symlink_optout_allowed()` - a daemon reads
/// ONLY `lp_insecure_links(module_id)`. A client that sends `--insecure-links`
/// cannot relax a daemon's confinement, which is why this takes the served
/// module and never a peer-supplied flag.
///
/// Called on EVERY success exit below, including the early return taken when
/// neither chroot nor a privilege drop is configured - the commonest rootless
/// deployment, and precisely the path an install placed after the chroot would
/// skip.
/// Pid of the daemon's serving parent; 0 until [`mark_daemon_parent`] runs.
static DAEMON_PARENT_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Records the calling process as the daemon's serving parent.
///
/// Called once the daemon holds its final pid (after `become_daemon`). From
/// then on [`apply_privilege_restrictions_with_upstream_errors`] refuses to
/// chroot or drop privileges in this process, so a session that was not forked
/// fails closed instead of confining the whole daemon.
#[cfg(unix)]
fn mark_daemon_parent() {
    DAEMON_PARENT_PID.store(std::process::id(), Ordering::Relaxed);
}

/// Returns `true` in the process recorded by [`mark_daemon_parent`].
fn is_daemon_parent() -> bool {
    DAEMON_PARENT_PID.load(Ordering::Relaxed) == std::process::id()
}

fn publish_module_confinement(module: &ModuleRuntime, root: &Path, chrooted: bool) {
    fast_io::confinement::install_daemon_session(fast_io::confinement::ModuleState {
        root: Some(root.to_path_buf()),
        chrooted,
        selected: true,
        insecure_links: fast_io::confinement::ModuleInsecureLinks::from_module_config(
            module.insecure_links,
        ),
    });
}

fn apply_privilege_restrictions_with_upstream_errors(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    auth_user: Option<&str>,
    client_args: &[String],
) -> io::Result<Option<PrivilegeOutcome>> {
    // upstream: clientserver.c:870-871 - `uid = MY_UID(); am_root = (uid ==
    // ROOT_UID)`. A root daemon drops to `nobody:nobody` by default even when
    // the module sets no explicit uid/gid.
    let am_root = daemon_is_root();
    let needs_chroot = module.use_chroot;
    let needs_privdrop = am_root || module.uid.is_some() || module.gid.is_some();

    if !needs_chroot && !needs_privdrop {
        publish_module_confinement(module, &module.path, false);
        // upstream: clientserver.c:1099 - `change_dir(module_chdir)` runs for
        // every module session, privileged or not.
        #[cfg(unix)]
        {
            let fallback_sink;
            let log_sink: &SharedLogSink = match ctx.log_sink {
                Some(log) => log,
                None => {
                    fallback_sink = open_privilege_fallback_sink();
                    &fallback_sink
                }
            };
            // No chdir: the session keeps naming the module by its path and
            // walks beneath the root's descriptor, so nothing it does depends
            // on a process-wide working directory another session shares.
            let Some(root_fd) = enter_unchrooted_module_root(
                ctx,
                module,
                &module.path,
                log_sink,
                auth_user,
                client_args,
                false,
            )?
            else {
                return Ok(None);
            };
            return Ok(Some(PrivilegeOutcome {
                root_fd: Some(root_fd),
                ..PrivilegeOutcome::not_chrooted()
            }));
        }
        #[cfg(not(unix))]
        return Ok(Some(PrivilegeOutcome::not_chrooted()));
    }

    // Resolve log sink: use the configured one, or create a fallback.
    let fallback_sink;
    let log_sink: &SharedLogSink = match ctx.log_sink {
        Some(log) => log,
        None => {
            fallback_sink = open_privilege_fallback_sink();
            &fallback_sink
        }
    };

    // The serving parent must never confine itself: its identity is every
    // later session's identity. Only a forked session child reaches the
    // chroot and privilege drop below.
    if is_daemon_parent() {
        let message = rsync_error!(
            1,
            "refusing to chroot or drop privileges in the daemon parent"
        )
        .with_role(Role::Daemon);
        log_message(log_sink, &message);
        let error = AtError::message("session is not isolated from the daemon");
        send_error(
            ctx.reader.get_mut(),
            ctx.limiter,
            &error,
            SessionExit::Aborted,
            ctx.session_exit_code,
        )?;
        return Ok(None);
    }

    // Resolve the identity BEFORE the chroot, because resolving it is a name
    // lookup and the chroot is what makes names unresolvable.
    //
    // upstream: clientserver.c:870-915 resolves the uid (`user_to_uid`, :875)
    // and the whole group set (`want_all_groups` :889, `add_a_group` :736-745,
    // the `NOBODY_GROUP` default :913) while still outside any jail; the
    // `chroot()` does not happen until :1088. Every impure arm of
    // `resolve_drop_target` goes through NSS - the `nobody` user, the
    // `nobody`/`nogroup` group, and the `gid = *` supplementary-group
    // enumeration - so a jail that does not contain `/etc/passwd`, `/etc/group`
    // and the NSS modules cannot answer them. Resolving after the chroot turns
    // the `nobody` default that a root daemon applies to every module without
    // an explicit numeric `uid` into `@ERROR: invalid uid nobody`, and the
    // module never serves.
    //
    // Only the `setgid`/`setgroups`/`setuid` SYSCALLS need to run after the
    // chroot (they need the root privileges the chroot also needs); those stay
    // below. upstream: clientserver.c:1140/1147/1169.
    let drop_target = if needs_privdrop {
        match resolve_drop_target(module, am_root) {
            Ok(target) => Some(target),
            Err(err) => {
                // A uid/gid NAME that fails to resolve (here the `nobody`
                // default) is a distinct failure point from the setgid/setuid
                // SYSCALL failures handled below: it yields `@ERROR: invalid
                // uid <name>` / `@ERROR: invalid gid <name>` with a matching
                // FLOG `Invalid uid/gid <name>`.
                // upstream: clientserver.c:876-878 (uid) / 702-703 (gid). This
                // lookup runs before the post-xfer-exec fork point (967), so
                // no `post-xfer exec` hook fires here.
                let (flog, error) = err.upstream_reply();
                let message = rsync_error!(1, flog).with_role(Role::Daemon);
                log_message(log_sink, &message);
                send_error(
                    ctx.reader.get_mut(),
                    ctx.limiter,
                    &error,
                    SessionExit::Aborted,
                    ctx.session_exit_code,
                )?;
                return Ok(None);
            }
        }
    } else {
        None
    };

    // upstream: clientserver.c:1080-1097 - chroot, then chdir into the served
    // root. Only the privilege-drop SYSCALLS follow it; the identity they drop
    // to was resolved above.
    // A rootless auto-fallback (unset `use chroot` + failing probe) yields
    // `Ok(false)`; an explicit `use chroot = yes` that fails is fatal.
    let mut chroot_applied = false;
    let mut inner_module_path = None;
    let mut anchored_root = None;
    if needs_chroot {
        match chroot_or_fallback(module, log_sink) {
            Ok(ChrootDecision::Skipped) => {}
            Ok(ChrootDecision::Jailed { inner }) => {
                chroot_applied = true;
                inner_module_path = Some(inner);
            }
            // Cygwin sets am_chrooted = 1 because its chroot re-roots every later lookup
            // (syscalls.cc:3836-3859); this flips to chrooted once that re-rooting lands.
            Ok(ChrootDecision::Anchored { root }) => anchored_root = Some(root),
            Err(err) => {
                // Operator demanded chroot explicitly: a failure is fatal.
                // upstream: clientserver.c:1090 - `@ERROR: chroot failed\n`
                // upstream: clientserver.c:732 - `@ERROR: chdir failed\n`
                let text = err.to_string();
                let error = if text.contains("chdir") {
                    AtError::ChdirFailed
                } else {
                    AtError::ChrootFailed
                };
                send_error(
                    ctx.reader.get_mut(),
                    ctx.limiter,
                    &error,
                    SessionExit::Aborted,
                    ctx.session_exit_code,
                )?;
                let host_owned = ctx.host_display().to_owned();
                run_post_xfer_finalizer(
                    ctx,
                    module,
                    &host_owned,
                    auth_user,
                    client_args,
                    MODULE_ABORT_EXIT_CODE,
                );
                return Ok(None);
            }
        }
    }

    // upstream: clientserver.c:1099-1105 - `change_dir(module_chdir, CD_NORMAL)`
    // and `module_dirfd = open(".", O_RDONLY | O_DIRECTORY | O_CLOEXEC)` both
    // run here, ABOVE the setgid/setuid at clientserver.c:1136+. The ordering
    // is the whole mechanism: after the drop, every lookup that names the
    // module by its absolute path re-traverses the module's ancestors as the
    // module uid, so a module under a directory that uid cannot search (the
    // 0700-home shape, `path = /home/backup/data`) fails with EACCES even
    // though the module itself is world-readable. Publishing the root here
    // rather than after the drop also means its canonicalisation still runs
    // privileged.
    let module_root = inner_module_path
        .as_deref()
        .or(anchored_root.as_deref())
        .unwrap_or(&module.path);
    publish_module_confinement(module, module_root, chroot_applied);
    // The pin itself is unix-only: `pin_session_root_fd` and the rest of the
    // held-dirfd family are `#[cfg(unix)]` in `fast_io::confinement`, because
    // there is no dirfd to hold and no setgid/setuid drop to precede on
    // Windows. The policy half above is cross-platform and still runs. A
    // no-op Windows arm returning `Ok(())` would report a pin that never
    // happened - the opposite of what the warning below exists to say.
    #[cfg(unix)]
    let (served_root, root_fd) = if chroot_applied {
        if let Err(err) = fast_io::confinement::pin_session_root_fd(module_root) {
            // Upstream leaves `module_dirfd` at -1 and carries on with the
            // absolute path (`clientserver.c:1104-1106` has no error arm), so a
            // failed pin is not fatal here either - it only means the lookups
            // below fall back to the absolute form they used before. Say so, since
            // it is the difference between the module being sandboxed and not.
            let text = format!(
                "module '{}': could not pin the module root before the privilege drop: {err}; lookups fall back to the absolute module path",
                module.name,
            );
            let message = rsync_warning!(text).with_role(Role::Daemon);
            log_message(log_sink, &message);
        }
        // upstream: util1.c:1552 - change_dir() takes the secure walk for
        // `am_chrooted && module_dirlen` too: the chroot guards the outer
        // path, not the inner module, so the client's destination is entered
        // beneath the inner root's descriptor.
        let inner_root_fd = chroot_leaves_inner_boundary(module_root)
            .then(|| fast_io::confinement::pinned_root_fd_for(module_root))
            .flatten();
        (None, inner_root_fd)
    } else {
        // Entered before the privilege drop below, as upstream does
        // (clientserver.c:1099 before :1138/:1163): the dropped identity may
        // not be able to search the root's ancestors, so the transfer is then
        // served from the working directory as `.`.
        let Some(root_fd) = enter_unchrooted_module_root(
            ctx,
            module,
            module_root,
            log_sink,
            auth_user,
            client_args,
            true,
        )?
        else {
            return Ok(None);
        };
        (Some(PathBuf::from(".")), Some(root_fd))
    };
    #[cfg(not(unix))]
    let served_root = None;

    if let Some(target) = drop_target
        && (target.uid.is_some() || !target.gids.is_empty())
        && let Err(err) = drop_privileges(target.uid, &target.gids, log_sink)
    {
        let error = drop_failure_reply(err.call);
        send_error(
            ctx.reader.get_mut(),
            ctx.limiter,
            &error,
            SessionExit::Aborted,
            ctx.session_exit_code,
        )?;
        let host_owned = ctx.host_display().to_owned();
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user,
            client_args,
            MODULE_ABORT_EXIT_CODE,
        );
        return Ok(None);
    }

    Ok(Some(PrivilegeOutcome {
        chroot_applied,
        inner_module_path,
        anchored_root,
        served_root,
        #[cfg(unix)]
        root_fd,
    }))
}

/// Whether a chroot onto the module's outer path leaves an inner boundary it
/// does not guard, upstream's non-zero `module_dirlen` under `use chroot`.
///
/// upstream: clientserver.c:943-963 - the inner path after a `/./` split is
/// `module_dir`; one that normalizes to `/` resets `module_dirlen` to 0.
#[cfg(unix)]
fn chroot_leaves_inner_boundary(inner_root: &Path) -> bool {
    inner_root.parent().is_some()
}

/// Opens an unchrooted module's root through the ownership walk and returns
/// its descriptor, or `None` once the refusal has been logged and sent to the
/// client.
///
/// `chdir` is set only for a session that drops privileges: it pins the root
/// and enters it as the working directory before the drop. Every other
/// session keeps the process working directory untouched, so concurrent
/// sessions of one process cannot see each other's root.
///
/// upstream: clientserver.c:1099 - `change_dir(module_chdir, CD_NORMAL)`, then
/// `path_failure()` (clientserver.c:726-733) when it fails.
#[cfg(unix)]
fn enter_unchrooted_module_root(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    module_root: &Path,
    log_sink: &SharedLogSink,
    auth_user: Option<&str>,
    client_args: &[String],
    chdir: bool,
) -> io::Result<Option<std::sync::Arc<std::os::fd::OwnedFd>>> {
    // An unchrooted module is entered through the ownership walk, the arm
    // upstream's `change_dir()` takes for `am_daemon && !am_chrooted`
    // (util1.c:1473-1482): the operator's own symlinks are followed, any
    // other uid's is refused. A refusal is upstream's `path_failure()` -
    // the module is not served at all - never a fall back to the absolute
    // path, which would reach the module through the very link the walk
    // refused. upstream: clientserver.c:1099-1100, :726-733
    let entered = if chdir {
        fast_io::confinement::pin_session_root_fd(module_root)
            .and_then(|()| enter_pinned_module_root(module_root))
    } else {
        fast_io::operator_open_dir(module_root).map(std::sync::Arc::new)
    };
    let root_fd = match entered {
        Ok(fd) => fd,
        Err(err) => {
            // upstream: clientserver.c:729 - `rsyserr(FLOG, errno, "chdir %s
            // failed", dir)`. who_am_i() is still "Receiver" here, before
            // am_sender is known, for a push and a pull alike (rsync.c:1074-1082).
            // The walk's own refusal notice (syscall.c:665-670) is logged first.
            log_pending_diagnostics(log_sink);
            let flog = format!(
                "{}: [{}] chdir {} failed: {}",
                core::version::PROGRAM_NAME,
                Role::PreForkReceiver,
                module_root.display(),
                logging::upstream_errno_text(&err)
            );
            log_raw_line(log_sink, flog.as_bytes());
            send_error(
                ctx.reader.get_mut(),
                ctx.limiter,
                &AtError::ChdirFailed,
                SessionExit::Aborted,
                ctx.session_exit_code,
            )?;
            let host_owned = ctx.host_display().to_owned();
            run_post_xfer_finalizer(
                ctx,
                module,
                &host_owned,
                auth_user,
                client_args,
                MODULE_ABORT_EXIT_CODE,
            );
            return Ok(None);
        }
    };
    Ok(Some(root_fd))
}

/// Enters the pinned module root as the working directory, from which the
/// transfer is then served as `.`.
///
/// Used for a module that is not chrooted. The transfer names the module `.`
/// from here on, so no lookup re-traverses the module's ancestors after the
/// privilege drop - a module under a directory the drop identity cannot
/// search (`path = /home/backup/data` with a 0700 home) is still served.
/// Confinement is not derived from this name: the published session root, the
/// pin, and the Landlock root all keep the real module path.
///
/// A chrooted module is already served from its working directory: the
/// chroot enters it and names it `/` (or the `/./` inner path), which is also
/// the spelling upstream's messages use there (`"/sub" (in m)`), so it keeps
/// that name.
///
/// A failure is upstream's failed `change_dir()`, which the caller refuses the
/// module over.
///
/// upstream: clientserver.c:1099-1105 `change_dir(module_chdir)` and
/// `module_dirfd = open(".")`, above the setgid/setuid at :1138/:1163.
#[cfg(unix)]
fn enter_pinned_module_root(
    module_root: &Path,
) -> io::Result<std::sync::Arc<std::os::fd::OwnedFd>> {
    use std::os::fd::AsFd;
    let fd = fast_io::confinement::pinned_root_fd_for(module_root)
        .ok_or_else(|| io::Error::other("the module root is not pinned"))?;
    platform::privilege::enter_directory(fd.as_fd())?;
    Ok(fd)
}

/// Result of applying a module's chroot and privilege restrictions.
struct PrivilegeOutcome {
    /// Whether `chroot()` was actually applied. `false` when the module runs
    /// without chroot, or when `use chroot` was unset and the runtime probe
    /// failed (rootless fallback) - downstream path handling must then treat
    /// the module as non-chrooted.
    ///
    /// upstream: clientserver.c:923-936 - the effective `use_chroot` decides
    /// whether the module path is rewritten to the post-chroot inner path.
    chroot_applied: bool,
    /// The post-chroot working directory to serve from, when `chroot_applied`
    /// is `true`. `/` unless the module path carried a `/./` inner/outer
    /// marker, in which case it is the normalized remainder after the
    /// marker (e.g. `/module` for `path = /var/data/./module`).
    ///
    /// upstream: clientserver.c:937-954 - `module_dir` after the `/./` split.
    inner_module_path: Option<PathBuf>,
    /// Windows: the host directory the session is served from when `use
    /// chroot` resolved true. There is no jail - Cygwin's chroot is a path
    /// prefix - so the process stays unchrooted and the confinement layer
    /// sees the module as not chrooted.
    ///
    /// Cygwin: winsup/cygwin/syscalls.cc:3836-3859 `chroot()`.
    anchored_root: Option<PathBuf>,
    /// The root the transfer is served from once the module root is the
    /// working directory (`.`), or `None` when the transfer keeps naming the
    /// module by the path above.
    ///
    /// upstream: clientserver.c:1099 - after `change_dir(module_chdir)` the
    /// receiver works with names relative to the module root.
    served_root: Option<PathBuf>,
    /// The descriptor of a module root no chroot guards - an unchrooted
    /// module's, or the inner path of a `/./` chroot; the receiver walks the
    /// destination beneath it.
    ///
    /// upstream: util1.c:1552 - `am_daemon && (!am_chrooted || module_dirlen)`.
    #[cfg(unix)]
    root_fd: Option<std::sync::Arc<std::os::fd::OwnedFd>>,
}

impl PrivilegeOutcome {
    /// Outcome for a module served without chroot.
    const fn not_chrooted() -> Self {
        Self {
            chroot_applied: false,
            inner_module_path: None,
            anchored_root: None,
            served_root: None,
            #[cfg(unix)]
            root_fd: None,
        }
    }

    /// The directory the session finds the module in, or `None` if that is
    /// still the module's own path.
    fn session_root(&self) -> Option<&Path> {
        if let Some(root) = self.served_root.as_deref() {
            return Some(root);
        }
        if self.chroot_applied {
            let inner = self.inner_module_path.as_deref();
            return Some(inner.unwrap_or(Path::new("/")));
        }
        self.anchored_root.as_deref()
    }
}

/// Validates that the module path exists and resolves it for this session.
///
/// Returns the path the session serves from - the stored value resolved as
/// Cygwin opens it (`crate::posix_path::resolve_module_path`) - or sends an
/// error and returns `None`. `use_chroot` is the settled `use chroot`: a
/// chrooted module reaches its path in two steps, and the refusal names the
/// step that would fail.
///
/// upstream: clientserver.c:937-958 split the path at `/./`; :1088-1092
/// chroot into the outer half, then :1099-1100 change_dir() into the inner
/// half, which path_failure() (:726-733) reports.
fn validate_module_path(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    use_chroot: bool,
) -> io::Result<Option<PathBuf>> {
    // A path that exists but is not a directory fails chroot() and chdir()
    // with ENOTDIR; opening it as a directory yields that same errno.
    let reachable = |path: &Path| {
        let resolved = crate::posix_path::resolve_module_path(path, use_chroot)?;
        let (outer, inner) = split_chroot_path(&resolved);
        let dir = anchor_below(&outer, &inner);
        if fs::metadata(&dir)?.is_dir() {
            return Ok(resolved);
        }
        fs::read_dir(&dir).map(|_| resolved)
    };
    let (failure, error) = if use_chroot {
        let (outer, inner) = split_chroot_path(&module.path);
        match reachable(&outer) {
            Err(cause) => (
                logging::rsyserr_io(
                    "rsync",
                    "Receiver",
                    format_args!("chroot(\"{}\") failed", outer.display()),
                    &cause,
                ),
                AtError::ChrootFailed,
            ),
            Ok(_) => match reachable(&module.path) {
                Ok(resolved) => return Ok(Some(resolved)),
                Err(cause) => (chdir_failure(&inner, &cause), AtError::ChdirFailed),
            },
        }
    } else {
        match reachable(&module.path) {
            Ok(resolved) => return Ok(Some(resolved)),
            Err(cause) => (chdir_failure(&module.path, &cause), AtError::ChdirFailed),
        }
    };

    // upstream: the log names the directory and the errno; the peer only
    // learns which step failed. The role is who_am_i() before the server
    // arguments are parsed.
    if let Some(log) = ctx.log_sink {
        log_message(log, &rsync_info!(failure).with_role(Role::Daemon));
    }
    send_error(
        ctx.reader.get_mut(),
        ctx.limiter,
        &error,
        SessionExit::Aborted,
        ctx.session_exit_code,
    )?;

    Ok(None)
}

/// upstream: clientserver.c:726-733 path_failure() - `chdir %s failed`.
fn chdir_failure(dir: &Path, cause: &io::Error) -> String {
    logging::rsyserr_io(
        "rsync",
        "Receiver",
        format_args!("chdir {} failed", dir.display()),
        cause,
    )
}

/// Outcome of [`validate_client_paths_in_module`].
///
/// `Rejected` is the daemon-error path: an `@ERROR` reply was already sent.
/// `Accepted` carries the absolute, canonicalised, in-module paths the
/// client requested via `--temp-dir` / `--partial-dir` / `--backup-dir` /
/// `--compare-dest` / `--copy-dest` / `--link-dest`. These paths are
/// guaranteed to start with the module root (SEC-1.p invariant) and are
/// fed straight into [`engage_landlock_sandbox`] so the kernel allowlist
/// covers every writable / readable surface the receiver will touch.
#[derive(Debug, Default)]
struct ValidatedClientPaths {
    /// Canonicalised, in-module paths suitable for `Landlock` allowlisting.
    landlock_roots: Vec<std::path::PathBuf>,
}

/// Classifies one client-supplied path against the canonical module root.
///
/// Pure helper extracted from [`validate_client_paths_in_module`] so the
/// containment + allowlist-widening logic is unit-testable without spinning
/// up a full [`ModuleRequestContext`]. Returns:
///
/// - `Ok(Some(canonical))` when `raw_path` is absolute and (after
///   canonicalisation, with a lexical fallback) starts with `module_root` -
///   the caller adds the result to the Landlock allowlist.
/// - `Ok(None)` when the path is relative; relative paths resolve under
///   the module root, so they cannot escape and need no explicit entry.
/// - `Err(())` when the path is absolute and escapes the module root -
///   the caller sends an `@ERROR` reply.
fn classify_client_path_against_module(
    raw_path: &str,
    module_root: &Path,
) -> Result<Option<std::path::PathBuf>, ()> {
    let path = Path::new(raw_path);
    if path.is_relative() {
        return Ok(None);
    }
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if canonical.starts_with(module_root) {
        Ok(Some(canonical))
    } else {
        Err(())
    }
}

/// Collects client-supplied `--temp-dir` / `--partial-dir` / `--backup-dir`
/// / `--compare-dest` / `--copy-dest` / `--link-dest` paths that resolve
/// inside the module root so the SEC-1.p Landlock allowlist can be widened
/// to cover them. Out-of-module paths are silently dropped instead of
/// rejected: upstream rsync's daemon `sanitize_path` rewrites such paths
/// under `module_dir` (with `..` segments collapsed in place), turning
/// alt-basis lookups into no-ops and `--temp-dir` / `--partial-dir` /
/// `--backup-dir` into module-internal paths. Aborting the connection with
/// `@ERROR` would diverge from that behaviour and break upstream interop
/// tests (`standalone:link-dest` / `standalone:copy-dest`) which legitimately
/// reference siblings of the module path.
///
/// For *in-module* absolute paths the operator's configuration permits the
/// access, so they must reach the Landlock allowlist or a default-on flip
/// would EACCES legitimate writes (URV-5.b.REOPEN).
///
/// upstream: util1.c:1357 `sanitize_path` collapses `..` against the
/// module root depth; main.c:934 `check_alt_basis_dirs` warns but does not
/// abort when the sanitised basis is missing or out-of-tree.
///
/// Returns `Ok(Some(ValidatedClientPaths))` carrying only the in-module
/// absolute paths. The function never emits `@ERROR`, so it never returns
/// `Ok(None)` today; the `Option` is preserved so a future hard-reject
/// policy can be reintroduced without rippling through every caller.
fn validate_client_paths_in_module(
    _ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    client_args: &[String],
    privilege_outcome: &PrivilegeOutcome,
) -> io::Result<Option<ValidatedClientPaths>> {
    // chroot + the privilege drop already ran pre-OK. After a chroot the process
    // root IS the module dir, so a client's absolute --link-dest/--temp-dir path
    // resolves under the post-chroot root ("/" or the `/./` inner remainder);
    // validate against that (the kernel chroot already contains every in-module
    // path). Without chroot (unset + rootless fallback, `use chroot = no`, or a
    // non-Linux build) validate against the real module path so SEC-1.p still
    // rejects out-of-tree basis dirs.
    let root_source = if privilege_outcome.chroot_applied {
        privilege_outcome
            .inner_module_path
            .as_deref()
            .unwrap_or_else(|| Path::new("/"))
    } else {
        module.path.as_path()
    };
    let Ok(module_root) = root_source.canonicalize() else {
        // Root path failed to canonicalize - the existence check above already
        // succeeded, so this is a race or a permission problem; let the transfer
        // continue and fail with a more precise error later.
        return Ok(Some(ValidatedClientPaths::default()));
    };

    // De-duplicate inside this single connection so a client sending the
    // same `--link-dest=/abs/snap` twice does not bloat the allowlist.
    let mut accepted: Vec<std::path::PathBuf> = Vec::new();

    let mut iter = client_args.iter();
    while let Some(arg) = iter.next() {
        let raw_path = if let Some(rest) = arg.strip_prefix("--temp-dir=") {
            Some(rest.to_owned())
        } else if let Some(rest) = arg.strip_prefix("--partial-dir=") {
            Some(rest.to_owned())
        } else if let Some(rest) = arg.strip_prefix("--backup-dir=") {
            Some(rest.to_owned())
        } else if let Some(rest) = arg.strip_prefix("--compare-dest=") {
            Some(rest.to_owned())
        } else if let Some(rest) = arg.strip_prefix("--copy-dest=") {
            Some(rest.to_owned())
        } else if let Some(rest) = arg.strip_prefix("--link-dest=") {
            Some(rest.to_owned())
        } else if matches!(
            arg.as_str(),
            "--temp-dir"
                | "--partial-dir"
                | "--backup-dir"
                | "--compare-dest"
                | "--copy-dest"
                | "--link-dest"
        ) {
            iter.next().cloned()
        } else {
            None
        };

        let Some(raw_path) = raw_path else {
            continue;
        };

        // In-module absolute paths feed the Landlock allowlist. Relative
        // paths (`Ok(None)`) resolve under the module root and need no
        // explicit entry. Out-of-module absolute paths (`Err(())`) are
        // silently dropped here; `build_server_config`'s `retain_mut` block
        // then strips the matching `cfg.reference_directories` entry so the
        // receiver re-transfers instead of hard-linking outside the tree.
        if let Ok(Some(canonical)) = classify_client_path_against_module(&raw_path, &module_root)
            && !accepted.iter().any(|p| p == &canonical)
        {
            accepted.push(canonical);
        }
    }

    Ok(Some(ValidatedClientPaths {
        landlock_roots: accepted,
    }))
}

/// Why this module's Landlock sandbox is skipped, or `None` to engage it.
///
/// Both arms are per-module operator configuration, and both are skips rather
/// than downgrades because a Landlock ruleset cannot be relaxed once applied -
/// it is inherited by children and only ever narrows. The process-wide
/// operator opt-out ([`SandboxLayer::Landlock`]) is decided by the caller
/// before this runs, so it is deliberately not an arm here.
///
/// - **exec hooks**: rulesets are inherited across `exec()`, so an allowlist
///   pinned to the module path would block hook scripts that live outside it
///   (the common case, e.g. `/usr/local/bin/notify.sh`).
/// - **`insecure links = yes`**: the directive exists to restore the legacy
///   follow-any-symlink behaviour for a module, which necessarily means reading
///   through an in-module symlink that leaves the module tree. A kernel
///   allowlist pinned to `module.path` refuses exactly that, so leaving
///   Landlock engaged does not harden the module - it makes the directive
///   silently inoperative while the daemon still logs that it accepted it.
///   The ownership walk consults the same opt-out
///   (`fast_io::confinement::session_optout_allowed`), so this keeps the two
///   confinement layers agreeing on one operator decision.
///
/// upstream: rsync has no Landlock layer; `syscall.c:158-163`
/// `symlink_optout_allowed()` is the whole of its daemon-side rule, and it is
/// read as `module_id >= 0 && lp_insecure_links(module_id)`.
fn landlock_skip_reason(module: &ModuleRuntime) -> Option<&'static str> {
    if let Some(reason) = exec_hook_skip_reason(module) {
        return Some(reason);
    }
    if module.insecure_links {
        return Some("insecure links = yes (operator opted this module out of path confinement)");
    }
    None
}

/// Where the Landlock allowlist must be pinned once chroot has already run,
/// or why the layer deliberately stands aside.
///
/// `restrict_to_module_paths` opens every root it is handed, and it runs
/// **after** `chroot()`. A pre-chroot absolute path is therefore not a path
/// this process can name any more, which is why the root has to be re-derived
/// from the privilege outcome rather than read off `module.path`.
#[derive(Debug, PartialEq, Eq)]
enum LandlockRoot<'a> {
    /// Pin the allowlist beneath this (currently resolvable) directory.
    Confine(&'a Path),
    /// The chroot root *is* the module root, so the kernel already denies
    /// exactly what the allowlist would deny. Skip, deliberately.
    SubsumedByChroot,
}

/// Selects the Landlock root for a connection whose chroot and privilege drop
/// have already been applied.
///
/// Three cases, and the split mirrors upstream's own predicate for "does the
/// kernel chroot already confine this module?":
///
/// - **Not chrooted** (`use chroot = no`, or the unset rootless auto-fallback):
///   confine to the real module path, as before.
/// - **Chrooted at the module root** (no `/./` marker): upstream sets
///   `module_dir = "/"` and `module_dirlen = 1`, then immediately zeroes that
///   length - clientserver.c:952-965 - so its own
///   `use_secure_symlinks = am_daemon && (!am_chrooted || module_dirlen)`
///   (clientserver.c:1133) evaluates false: with no inner boundary the chroot
///   is the whole confinement. Landlock over the post-chroot `/` would deny
///   nothing extra, and it would actively *narrow* the module: the
///   `READONLY_SYSTEM_PATHS` rules (`/etc`, `/usr`, `/var`, ...) are resolved
///   inside the jail, and a Landlock rule on a deeper directory overrides a
///   shallower one - so a module tree that happens to contain `etc/` or `var/`
///   (a system backup, say) would become read-only. Stand aside.
/// - **Chrooted with a `/./` inner boundary**: the chroot lands on the OUTER
///   path, leaving the inner module boundary unguarded - upstream keeps its
///   secure-symlink path active for exactly this shape (clientserver.c:1124-1133
///   `the kernel chroot confines the outer path but not the inner module`).
///   Confine to the post-chroot inner directory, which is the one root that is
///   both resolvable now and narrower than the jail.
///
/// upstream: rsync has no Landlock layer at all; only the
/// chrooted-vs-inner-boundary predicate above is mirrored from it.
fn landlock_root<'a>(
    module: &'a ModuleRuntime,
    privilege_outcome: &'a PrivilegeOutcome,
) -> LandlockRoot<'a> {
    if !privilege_outcome.chroot_applied {
        return LandlockRoot::Confine(module.path.as_path());
    }
    match privilege_outcome.inner_module_path.as_deref() {
        Some(inner) if inner != Path::new("/") => LandlockRoot::Confine(inner),
        _ => LandlockRoot::SubsumedByChroot,
    }
}

/// Why a kernel sandbox layer must be skipped for a module that runs an
/// `exec()` hook, or `None` when no hook is configured.
///
/// Shared by BOTH layers because both are inherited across `exec()` and
/// neither can be relaxed for the child:
///
/// - **Landlock**: the ruleset is inherited, so an allowlist pinned to
///   `module.path` blocks a hook script living outside it.
/// - **seccomp**: the filter is inherited too, and the worker allowlist
///   deliberately omits `execve` / `fork` / `wait4` - the exact syscalls a
///   hook needs. MEASURED on Linux 7.0 aarch64: with the filter engaged the
///   daemon logs `failed to run post-xfer exec command for module 'data':
///   Operation not permitted (os error 1)` and the hook never runs, while the
///   same config with the filter disabled runs it.
///
/// Keeping one predicate is the point: the layers previously disagreed, so
/// Landlock stood aside for the operator's declared hook while seccomp
/// silently `EPERM`ed it. Widening the allowlist instead would hand `execve`
/// to anything that hijacks the worker, which is the attack the filter exists
/// to stop - so the layer stands aside per module, exactly as Landlock does.
fn exec_hook_skip_reason(module: &ModuleRuntime) -> Option<&'static str> {
    (module.pre_xfer_exec.is_some() || module.post_xfer_exec.is_some())
        .then_some("pre-xfer-exec or post-xfer-exec configured (would block hook exec)")
}

/// Engages the SEC-1.p Landlock LSM allowlist for the receiver path.
///
/// Called immediately after `apply_module_privilege_restrictions` has
/// applied chroot + uid/gid drop so the kernel allowlist covers exactly the
/// writable surface the remainder of the connection needs. The stub on
/// non-Linux targets short-circuits to `Unavailable` so the wire-in does
/// not need `#[cfg]` branching.
///
/// Because it runs post-chroot, the root comes from [`landlock_root`] and not
/// from `module.path`, which by then names nothing this process can open. That
/// helper also decides the one case where the layer stands aside on purpose: a
/// chroot whose root is already the module root.
///
/// `extra_allowed_paths` carries absolute, in-module paths that
/// `validate_client_paths_in_module` admitted from the client args
/// (`--temp-dir` / `--partial-dir` / `--backup-dir` / `--compare-dest` /
/// `--copy-dest` / `--link-dest`). The caller is responsible for the
/// containment check; this helper only forwards the slice to the kernel.
/// Closing URV-5.b.REOPEN: without the widening, a default-on Landlock
/// flip would EACCES the very paths the operator's configuration permits.
///
/// Always returns `Ok(true)`: no Landlock outcome aborts the connection,
/// because SEC-1 `*at` helpers remain the primary defense in every one of
/// them. The `Ok(false)` arm is kept in the signature so a future default-on
/// flip can make a failed install fatal without rippling through the caller.
/// A ruleset the kernel advertised but refused is logged as a WARNING naming
/// the root and the OS error - it is a regression, and after the post-chroot
/// root fix it can no longer be produced by our own path handling.
///
/// When `pre_xfer_exec` or `post_xfer_exec` is configured, the sandbox is
/// skipped: Landlock rulesets are inherited by child processes, so engaging
/// the allowlist would block `exec()` of hook scripts that live outside the
/// module path (the common case - e.g. `/usr/local/bin/notify.sh`). Per-module
/// opt-out via configuration matches the operator's intent (they explicitly
/// chose to run hooks) and preserves SEC-1 *at* helpers as the primary
/// defense for those modules.
fn engage_landlock_sandbox(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    privilege_outcome: &PrivilegeOutcome,
    extra_allowed_paths: &[&Path],
) -> io::Result<bool> {
    use fast_io::landlock::{
        EnforcementStatus, LandlockOutcome, best_effort_fs_downgrade, is_supported,
        restrict_to_module_paths,
    };

    // Operator opt-out first: it is the most explicit signal and it is
    // process-wide, so it outranks the per-module skips below. Landlock had
    // no escape hatch at all while seccomp had two, which made a Landlock
    // denial the one sandbox failure an operator could not A/B in the field.
    if let Some(var) = SandboxLayer::Landlock.operator_optout_var() {
        if let Some(log) = ctx.log_sink {
            let text = SandboxLayer::Landlock.optout_log_text(ctx.request, var);
            let message = rsync_info!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        trace_landlock(
            ctx.request,
            &format!("skipped (operator opt-out via {var})"),
        );
        return Ok(true);
    }
    if let Some(reason) = landlock_skip_reason(module) {
        trace_landlock(ctx.request, &format!("skipped ({reason})"));
        if let Some(log) = ctx.log_sink {
            let text = format!("module '{}': landlock=skipped reason={reason}", ctx.request);
            let message = rsync_info!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        return Ok(true);
    }

    // Chroot already ran, so the root must be re-derived: `module.path` is a
    // pre-chroot absolute path this process can no longer name, and handing it
    // to the kernel produced `landlock setup failed: failed to open <path>: No
    // such file or directory` on every chrooted module - an attempted-and-
    // failed layer reported as a warning rather than as a decision. MEASURED
    // on Linux 7.0 x86_64 before this change, for both `path = /srv/data` and
    // `path = /srv/outer/./inner`.
    let root = match landlock_root(module, privilege_outcome) {
        LandlockRoot::Confine(path) => path,
        LandlockRoot::SubsumedByChroot => {
            trace_landlock(
                ctx.request,
                "skipped (the kernel chroot root is the module root)",
            );
            if let Some(log) = ctx.log_sink {
                let text = format!(
                    "module '{}': landlock=skipped reason=chroot root is the module root (the kernel chroot already confines this module; see clientserver.c:1133)",
                    ctx.request,
                );
                let message = rsync_info!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
            return Ok(true);
        }
    };

    if !is_supported() {
        trace_landlock(ctx.request, "unavailable on this kernel or build");
        if let Some(log) = ctx.log_sink {
            let text = format!(
                "module '{}': landlock unavailable on this kernel; SEC-1 *at* helpers remain the sole defense",
                ctx.request,
            );
            let message = rsync_info!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        return Ok(true);
    }

    // Roots: the module root selected above is the always-present writable
    // surface plus any client-supplied alt-basis (`--compare-dest` /
    // `--copy-dest` / `--link-dest`) or relocation (`--temp-dir` /
    // `--partial-dir` / `--backup-dir`) paths that
    // `validate_client_paths_in_module` has already confirmed to resolve
    // beneath that same root (URV-5.b.1) - it derives the root from the very
    // same privilege outcome, so both halves of the allowlist live in the same
    // (post-chroot) namespace. Widening the allowlist to those paths is safe
    // because the containment check already proved they cannot escape the
    // module tree; without the widening, a default-on Landlock flip
    // (URV-5.c.5) would EACCES legitimate writes the operator's configuration
    // permits.
    let mut roots: Vec<&Path> = Vec::with_capacity(1 + extra_allowed_paths.len());
    roots.push(root);
    roots.extend_from_slice(extra_allowed_paths);

    match restrict_to_module_paths(&roots) {
        LandlockOutcome::Enforced(status) => {
            let label = match status {
                EnforcementStatus::FullyEnforced => "fully enforced",
                EnforcementStatus::PartiallyEnforced => "partially enforced",
                EnforcementStatus::NotEnforced => "NOT enforced",
            };
            trace_landlock(
                ctx.request,
                &format!("{label} over {} root(s)", roots.len()),
            );
            trace_landlock_allowlist(ctx.request, &roots);
            if let Some(log) = ctx.log_sink {
                let message = match status {
                    // Full confinement: routine, log at info.
                    EnforcementStatus::FullyEnforced => {
                        let text = format!(
                            "module '{}': landlock fully enforced over {} root(s)",
                            ctx.request,
                            roots.len(),
                        );
                        rsync_info!(text).with_role(Role::Daemon)
                    }
                    // Best-effort downgrade silently dropped rights because the
                    // kernel is too old. Do NOT bury this at info: name exactly
                    // what is missing so the operator understands the sandbox is
                    // weaker than intended - the lost `refer` right breaks
                    // cross-directory renames (--delay-updates / --backup-dir).
                    EnforcementStatus::PartiallyEnforced => {
                        let dropped = best_effort_fs_downgrade()
                            .unwrap_or_else(|| "some requested access rights".to_owned());
                        let text = format!(
                            "module '{}': landlock PARTIALLY enforced over {} root(s) - this kernel's Landlock ABI is missing {}. The sandbox is weaker than requested; upgrade to Linux 5.19+ (6.2+ for truncate, 6.10+ for ioctl_dev) for the full allowlist.",
                            ctx.request,
                            roots.len(),
                            dropped,
                        );
                        rsync_warning!(text).with_role(Role::Daemon)
                    }
                    // The kernel accepted the ruleset but applied nothing:
                    // equivalent to no sandbox. Warn - SEC-1 *at* helpers are
                    // now the only defense.
                    EnforcementStatus::NotEnforced => {
                        let text = format!(
                            "module '{}': landlock NOT enforced - the kernel accepted the ruleset but applied no confinement; SEC-1 *at* helpers remain the sole defense.",
                            ctx.request,
                        );
                        rsync_warning!(text).with_role(Role::Daemon)
                    }
                };
                log_message(log, &message);
            }
        }
        LandlockOutcome::Unavailable => {
            trace_landlock(ctx.request, "unavailable after a positive probe");
            // Race: probe said supported, restrict_self() said no. Log and
            // continue - SEC-1 *at* helpers still mitigate the attack.
            if let Some(log) = ctx.log_sink {
                let text = format!(
                    "module '{}': landlock probe positive but kernel returned Unavailable - falling back to SEC-1 *at* defense",
                    ctx.request,
                );
                let message = rsync_warning!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
        }
        LandlockOutcome::Error(err) => {
            trace_landlock(
                ctx.request,
                &format!("setup failed for root {}: {err}", root.display()),
            );
            // The kernel said yes to landlock but no to our ruleset; this
            // is a regression worth surfacing. Log a warning and continue
            // rather than killing the connection - the SEC-1 *at* chain
            // still provides the primary defense. Name the root we asked the
            // kernel to pin: the previous message reported only the OS error,
            // which read as an environment problem when it was in fact a
            // pre-chroot path handed to a post-chroot process.
            if let Some(log) = ctx.log_sink {
                let text = format!(
                    "module '{}': landlock setup failed for root {}: {err}; relying on SEC-1 *at* defense",
                    ctx.request,
                    root.display(),
                );
                let message = rsync_warning!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
        }
    }
    Ok(true)
}

/// Engages the LSM-SECCOMP BPF allowlist for the worker.
///
/// Layers above the Landlock LSM defense engaged immediately prior:
/// Landlock denies path-based syscalls with `EACCES`; seccomp denies
/// out-of-scope syscalls with `EPERM` (default action `SECCOMP_RET_ERRNO`)
/// before the kernel ever consults the LSM stack. A non-lethal default
/// keeps a rare, benign syscall from killing a legitimate transfer.
///
/// On builds without the `daemon-seccomp` feature the helper is a no-op
/// that returns `Unavailable`; the wire-in is unconditional so the call
/// site does not need `#[cfg]` branching. The operator opt-out
/// (`OC_RSYNC_NO_SECCOMP` / `OC_RSYNC_DAEMON_SECCOMP=0`) is decided here
/// rather than read out of `Unavailable`, which cannot distinguish a build
/// without seccomp from a build whose operator turned it off. Construction or installation
/// failure is logged as a warning and the connection continues - SEC-1
/// `*at` helpers and Landlock remain the primary defenses.
///
/// **Modules with an exec hook are skipped**, for the same reason Landlock
/// skips them: the filter is inherited across `exec()` and the worker
/// allowlist omits `execve` / `fork` / `wait4`, so an engaged filter turns
/// the operator's configured `pre-xfer exec` / `post-xfer exec` into an
/// `EPERM` failure instead of hardening anything.
///
/// **Stdio sessions are skipped.** When the daemon runs as `--server
/// --daemon` over stdin/stdout (remote-shell daemon mode via `lsh.sh` /
/// SSH), the process IS the worker. A process-scoped filter would
/// restrict post-transfer cleanup, process exit, and any syscalls the
/// Python test harness or shell wrapper needs after the transfer
/// completes (an `EPERM` there would fail cleanup just as surely). TCP
/// daemon workers are disposable threads inside a long-lived process, so
/// the filter dies with the thread and does not affect the daemon or any
/// other connection.
fn engage_seccomp_sandbox(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
) -> io::Result<()> {
    // Stdio sessions: the process IS the worker. Applying seccomp here
    // would restrict the entire process (including post-transfer cleanup,
    // exit handlers, and the parent shell). Skip - Landlock + SEC-1 *at*
    // remain the defense for remote-shell daemon mode.
    if ctx.reader.get_ref().is_stdio() {
        trace_seccomp(
            ctx.request,
            "skipped (stdio session: the filter would restrict the entire process)",
        );
        if let Some(log) = ctx.log_sink {
            let text = format!(
                "module '{}': seccomp BPF skipped (stdio session - filter would restrict entire process)",
                ctx.request,
            );
            let message = rsync_info!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        return Ok(());
    }

    // Operator opt-out. Checked here as well as inside
    // `apply_worker_seccomp_filter` because the filter can only answer
    // `Unavailable`, which conflates "this build has no seccomp" with "the
    // operator turned it off" - two facts an operator reading the log needs
    // to tell apart.
    if let Some(var) = SandboxLayer::Seccomp.operator_optout_var() {
        trace_seccomp(
            ctx.request,
            &format!("skipped (operator opt-out via {var})"),
        );
        if let Some(log) = ctx.log_sink {
            let text = SandboxLayer::Seccomp.optout_log_text(ctx.request, var);
            let message = rsync_info!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        return Ok(());
    }

    // Exec hooks: the filter is inherited across `exec()` and the worker
    // allowlist has no `execve` / `fork` / `wait4`, so leaving it engaged
    // does not harden the module - it makes the operator's configured hook
    // fail with EPERM. Same predicate, same decision as Landlock.
    if let Some(reason) = exec_hook_skip_reason(module) {
        trace_seccomp(ctx.request, &format!("skipped ({reason})"));
        if let Some(log) = ctx.log_sink {
            let text = format!("module '{}': seccomp=skipped reason={reason}", ctx.request);
            let message = rsync_info!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        return Ok(());
    }

    match apply_worker_seccomp_filter() {
        #[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
        SeccompOutcome::Installed => {
            trace_seccomp(ctx.request, "engaged");
            trace_seccomp_allowlist(ctx.request);
            if let Some(log) = ctx.log_sink {
                let text = format!(
                    "module '{}': seccomp BPF filter engaged (EPERM on unlisted syscalls)",
                    ctx.request,
                );
                let message = rsync_info!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
        }
        SeccompOutcome::Unavailable => {
            trace_seccomp(ctx.request, "unavailable in this build");
            // No-op build (non-Linux, daemon-seccomp feature off,
            // unsupported arch, or operator opt-out via env var).
            if let Some(log) = ctx.log_sink {
                let text = format!(
                    "module '{}': seccomp BPF unavailable in this build; Landlock + SEC-1 *at* remain the defense",
                    ctx.request,
                );
                let message = rsync_info!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
        }
        #[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
        SeccompOutcome::Error(err) => {
            trace_seccomp(ctx.request, &format!("setup failed: {err}"));
            if let Some(log) = ctx.log_sink {
                let text = format!(
                    "module '{}': seccomp BPF setup failed: {err}; relying on Landlock + SEC-1 *at* defense",
                    ctx.request,
                );
                let message = rsync_warning!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
        }
    }
    Ok(())
}

/// Traces a Landlock decision for `module` at `Landlock` 1, which only
/// `--debug=landlock` reaches. The daemon-log line beside each call is kept.
fn trace_landlock(module: &str, decision: &str) {
    logging::debug_log!(Landlock, 1, "module '{module}': landlock: {decision}");
}

/// Traces every path the module's Landlock ruleset admits, at `Landlock` 2.
fn trace_landlock_allowlist(module: &str, roots: &[&Path]) {
    if logging::debug_gte(logging::DebugFlag::Landlock, 2) {
        let rendered: Vec<String> = roots.iter().map(|p| p.display().to_string()).collect();
        logging::debug_log!(
            Landlock,
            2,
            "module '{module}': landlock: allowlist: {}",
            rendered.join(", ")
        );
    }
}

/// Traces a seccomp decision for `module` at `Seccomp` 1, which only
/// `--debug=seccomp` reaches. The daemon-log line beside each call is kept.
fn trace_seccomp(module: &str, decision: &str) {
    logging::debug_log!(Seccomp, 1, "module '{module}': seccomp: {decision}");
}

/// Traces the engaged filter's shape at `Seccomp` 2: the allowlist size and
/// the action every other syscall gets.
#[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
fn trace_seccomp_allowlist(module: &str) {
    if logging::debug_gte(logging::DebugFlag::Seccomp, 2) {
        logging::debug_log!(
            Seccomp,
            2,
            "module '{module}': seccomp: {} syscalls allowed; any other fails with EPERM",
            worker_seccomp_allowlist().len()
        );
    }
}

#[cfg(all(test, unix))]
mod inner_boundary_tests {
    use super::chroot_leaves_inner_boundary;
    use std::path::Path;

    /// upstream: clientserver.c:943-963 - only a non-root inner path keeps
    /// `module_dirlen` non-zero, and only then does change_dir() still need
    /// the secure walk inside the jail (util1.c:1552): a symlink in the inner
    /// module can otherwise lead the receiver into the rest of the jail.
    #[test]
    fn only_an_inner_path_below_the_jail_root_needs_the_confined_walk() {
        assert!(chroot_leaves_inner_boundary(Path::new("/inner")));
        assert!(chroot_leaves_inner_boundary(Path::new("/a/inner")));
        assert!(!chroot_leaves_inner_boundary(Path::new("/")));
    }
}

#[cfg(test)]
mod sandbox_trace_tests {
    use super::{trace_landlock, trace_landlock_allowlist, trace_seccomp};
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
    use std::path::Path;

    fn lines(flag: DebugFlag, at: u8, events: &[DiagnosticEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: f,
                    level,
                    message,
                    ..
                } if *f == flag && *level == at => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    fn run(config: VerbosityConfig, token: Option<&str>, emit: impl Fn()) -> Vec<DiagnosticEvent> {
        init(config);
        if let Some(token) = token {
            logging::apply_debug_flag(token).expect("debug token parses");
        }
        drain_events();
        emit();
        drain_events()
    }

    fn landlock_emit() {
        trace_landlock("m", "fully enforced over 1 root(s)");
        trace_landlock_allowlist("m", &[Path::new("/srv/m")]);
    }

    /// No `-v` count prints a Landlock line, since rsync 3.5.2 has none;
    /// `--debug=landlock` shows the decision but not the allowlist,
    /// `landlock2` adds it, and `seccomp` alone enables nothing here.
    #[test]
    fn landlock_trace_levels() {
        let silent = run(VerbosityConfig::from_verbose_level(5), None, landlock_emit);
        assert!(silent.is_empty(), "{silent:?}");
        let events = run(VerbosityConfig::default(), Some("landlock"), landlock_emit);
        assert_eq!(
            lines(DebugFlag::Landlock, 1, &events),
            ["module 'm': landlock: fully enforced over 1 root(s)"],
            "{events:?}"
        );
        assert!(
            lines(DebugFlag::Landlock, 2, &events).is_empty(),
            "{events:?}"
        );
        let events = run(VerbosityConfig::default(), Some("landlock2"), landlock_emit);
        assert_eq!(
            lines(DebugFlag::Landlock, 2, &events),
            ["module 'm': landlock: allowlist: /srv/m"],
            "{events:?}"
        );
        let other = run(VerbosityConfig::default(), Some("seccomp2"), landlock_emit);
        assert!(other.is_empty(), "{other:?}");
    }

    /// Same contract for seccomp; `landlock` alone enables nothing here.
    #[test]
    fn seccomp_trace_levels() {
        let emit = || trace_seccomp("m", "engaged");
        let silent = run(VerbosityConfig::from_verbose_level(5), None, emit);
        assert!(silent.is_empty(), "{silent:?}");
        for events in [
            run(VerbosityConfig::default(), Some("seccomp"), emit),
            run(VerbosityConfig::default(), Some("sandbox"), emit),
        ] {
            assert_eq!(
                lines(DebugFlag::Seccomp, 1, &events),
                ["module 'm': seccomp: engaged"],
                "{events:?}"
            );
        }
        let other = run(VerbosityConfig::default(), Some("landlock2"), emit);
        assert!(other.is_empty(), "{other:?}");
    }

    /// The allowlist detail is level 2 only.
    #[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
    #[test]
    fn seccomp_allowlist_detail_is_level_two() {
        let emit = || super::trace_seccomp_allowlist("m");
        let at_one = run(VerbosityConfig::default(), Some("seccomp"), emit);
        assert!(at_one.is_empty(), "{at_one:?}");
        let at_two = run(VerbosityConfig::default(), Some("seccomp2"), emit);
        let detail = lines(DebugFlag::Seccomp, 2, &at_two);
        assert_eq!(detail.len(), 1, "{at_two:?}");
        assert!(
            detail[0].ends_with("syscalls allowed; any other fails with EPERM"),
            "{detail:?}"
        );
    }
}
