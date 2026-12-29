// Top-level approved-module request driver: connection acquisition,
// auth, exec hooks, config build, transfer execution, and TCP drain.

/// Refuses a client whose greeting protocol lies outside the supported window,
/// at the point upstream's setup_protocol() checks it. Returns whether it did.
///
/// upstream: compat.c:627-631 - `remote_protocol` outside [MIN_PROTOCOL_VERSION,
/// MAX_PROTOCOL_VERSION] logs the shell-clean lines and exits RERR_PROTOCOL.
/// The daemon has not started multiplexing yet, so the text goes only to its
/// log and the client sees the connection close. The post-xfer hook still runs,
/// as upstream's waiting parent sees the child's exit status.
fn refuse_unsupported_peer_protocol(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    host_name: &str,
    user_name: Option<&str>,
    client_args: &[String],
) -> bool {
    let Some(raw) = ctx.unsupported_peer_protocol else {
        return false;
    };
    if let Some(log) = ctx.log_sink {
        for line in NegotiationError::UnsupportedVersion(raw)
            .to_string()
            .lines()
        {
            log_message(log, &rsync_info!(line.to_owned()).with_role(Role::Daemon));
        }
        let message = rsync_error!(ExitCode::Protocol.as_i32(), "protocol incompatibility")
            .with_role(Role::Daemon);
        log_message(log, &message);
    }
    *ctx.session_exit_code = Some(SessionExit::Refused(ExitCode::Protocol));
    run_post_xfer_finalizer(
        ctx,
        module,
        host_name,
        user_name,
        client_args,
        ExitCode::Protocol.as_i32(),
    );
    true
}

/// Runs the module's `post-xfer exec` hook, once it has been armed, with the
/// given transfer `exit_status`.
///
/// upstream: clientserver.c:1004-1031 - the daemon forks a child that runs the
/// whole module session while the parent waits for the child's exit status and
/// then runs `post-xfer exec` with it. Because the parent waits for *any* child
/// outcome, the hook fires regardless of transfer success - including a refused
/// request (a read-only push or write-only pull exits `RERR_SYNTAX`, so the
/// hook sees `RSYNC_EXIT_STATUS=1`) and every other early-return abort that
/// happens after the fork point (early/pre-xfer exec failures, chroot/setuid
/// failures, a refused option, and so on). This finalizer lets those
/// early-return paths mirror that "post-xfer always runs" flow, matching the
/// inline post-xfer dispatch on the success path.
///
/// The hook is armed only once its directive has been expanded, which is
/// upstream's fork point (`ctx.post_xfer_command`); an abort before it runs
/// nothing, as a refusal before upstream's fork does.
///
/// A process forked by [`fork_transfer_process`] only makes sure that it exits
/// with `exit_status`: the waiting process runs the hook.
fn run_post_xfer_finalizer(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    host_name: &str,
    user_name: Option<&str>,
    client_args: &[String],
    exit_status: i32,
) {
    if waiting_process().is_some() {
        ctx.session_exit_code
            .get_or_insert(SessionExit::Reported(ExitCode::from_raw(exit_status)));
        return;
    }
    let Some(command) = ctx.post_xfer_command.as_deref() else {
        return;
    };

    let module_path = fast_io::plain_path(&module.path);
    let xfer_ctx = XferExecContext {
        module_name: &module.name,
        module_path: &module_path,
        host_addr: ctx.peer.text(),
        host_name,
        user_name,
        request: ctx.request,
        client_args,
    };
    run_post_xfer_exec(command, &xfer_ctx, exit_status, ctx.log_sink);
}

/// The descriptors of the client's connection, unless that is the process's
/// standard input and output.
#[cfg(unix)]
fn client_socket_fds(stream: &DaemonStream) -> Vec<i32> {
    use std::os::fd::AsRawFd;

    #[cfg(feature = "quic")]
    if let Some(relay) = stream.quic_relay_stream() {
        return relay.raw_fds().to_vec();
    }
    stream
        .tcp_stream()
        .map(AsRawFd::as_raw_fd)
        .into_iter()
        .collect()
}

/// Forks the process that runs the rest of the session, while this one waits
/// to run `command` with its exit status. Only the new process returns.
///
/// The hook then runs however the transfer ends, also after an abort or a
/// SIGKILL. A session that is a thread of the listener cannot be forked and
/// keeps running the hook itself.
///
/// The session has no other thread here: the drain reader, the signal watcher
/// and the transfer's own threads all start after the module is confined.
///
/// upstream: clientserver.c:1004-1031
#[cfg(unix)]
fn fork_transfer_process(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    host_name: &str,
    user_name: Option<&str>,
) -> io::Result<()> {
    if ctx.post_xfer_command.is_none() {
        return Ok(());
    }
    if !SESSION_PROCESS.load(Ordering::Relaxed) {
        return require_unconfined_session(&module.definition);
    }
    let Some(command) = ctx.post_xfer_command.take() else {
        return Ok(());
    };
    debug_assert_single_threaded();
    let waiting = std::process::id();
    let transfer_pid = match platform::session_fork::fork_session()? {
        platform::session_fork::ForkSide::Child => {
            WAITING_PROCESS.store(waiting, Ordering::Relaxed);
            return Ok(());
        }
        platform::session_fork::ForkSide::Parent { child_pid } => child_pid,
    };

    // The client must see the end of the connection when the transfer process
    // ends, not when the hook does. Under inetd or a remote shell the
    // connection is also this process's standard input and output. Its standard
    // error stays, for the hook: a remote shell shows it to the user.
    let connection = client_socket_fds(ctx.reader.get_ref());
    platform::session_fork::close_inherited_listeners(&connection);
    let null = OpenOptions::new().read(true).write(true).open("/dev/null");
    let replaced =
        null.and_then(|null| platform::session_fork::replace_stdin_and_stdout(&null, &null));
    if let Err(error) = replaced
        && let Some(log) = ctx.log_sink
    {
        let text = format!("cannot open /dev/null: {error}");
        log_message(log, &rsync_warning!(text).with_role(Role::Daemon));
    }

    let xfer_ctx = XferExecContext {
        module_name: &module.name,
        module_path: &module.path,
        host_addr: ctx.peer.text(),
        host_name,
        user_name,
        request: ctx.request,
        client_args: &[],
    };
    wait_for_transfer(transfer_pid, &command, &xfer_ctx, ctx.log_sink);
}

/// Refuses the client's options with `cause`, then runs the post-xfer hook.
///
/// upstream: options.c:974-985 option_error() and the exit_cleanup() behind it.
fn refuse_client_options(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    user_name: Option<&str>,
    cause: &str,
    protocol_version: Option<ProtocolVersion>,
    client_args: &[String],
) -> io::Result<()> {
    if let Some(log) = ctx.log_sink {
        let text = format!("module '{}': {cause}", ctx.request);
        log_message(log, &rsync_warning!(text).with_role(Role::Daemon));
    }
    let host_name = ctx.host_display().to_owned();
    let result =
        handle_client_arg_rejection_post_handshake(ctx, cause, protocol_version, client_args);
    run_post_xfer_finalizer(
        ctx,
        module,
        &host_name,
        user_name,
        client_args,
        RERR_UNSUPPORTED_EXIT_CODE,
    );
    result
}

/// Logs a refused shell hook; the session then ends with nothing sent.
///
/// The hook may be an access check, so a template whose substitution carries
/// shell syntax fails the transfer rather than running the hook unprotected or
/// skipping it. Upstream sends the peer nothing: `exit_cleanup()` closes the
/// connection, and a client reports "didn't get server startup line".
///
/// upstream: `loadparm.c:266-273` - `rprintf(FLOG, ...)` then
/// `exit_cleanup(RERR_UNSUPPORTED)`.
fn refuse_shell_hook(ctx: &mut ModuleRequestContext<'_>, refusal: &ShellHookRefusal) {
    let exit = ExitCode::from_raw(RERR_UNSUPPORTED_EXIT_CODE);
    *ctx.session_exit_code = Some(SessionExit::Refused(exit));
    if let Some(log) = ctx.log_sink {
        let message =
            rsync_error!(RERR_UNSUPPORTED_EXIT_CODE, refusal.log_line()).with_role(Role::Daemon);
        log_message(log, &message);
    }
}

/// One of a module's exec-hook directives.
///
/// The discriminants are upstream's read order in the `||` chain at
/// clientserver.c:999-1000.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hook {
    EarlyExec,
    PreXferExec,
    PostXferExec,
    NameConverter,
}

/// Ends a session whose hook process could not be started.
///
/// upstream: clientserver.c:1057-1061, :1066-1070
fn abort_hook_start(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    host_name: &str,
    user_name: Option<&str>,
    hook: Hook,
    cause: &io::Error,
) -> io::Result<()> {
    let text = if hook == Hook::NameConverter {
        "name-converter exec preparation failed"
    } else {
        "pre-xfer exec preparation failed"
    };
    if let Some(log) = ctx.log_sink {
        let line = logging::rsyserr_io("rsync", "Receiver", text, cause);
        log_message(log, &rsync_info!(line).with_role(Role::Daemon));
    }
    send_error(
        ctx.reader.get_mut(),
        ctx.limiter,
        &AtError::message(text.to_string()),
        SessionExit::Aborted,
        ctx.session_exit_code,
    )?;
    run_post_xfer_finalizer(
        ctx,
        module,
        host_name,
        user_name,
        &[],
        MODULE_ABORT_EXIT_CODE,
    );
    Ok(())
}

/// A module's exec-hook directives, each expanded at most once.
///
/// upstream: loadparm.c:336 `RETURN_EXPANDED` expands a directive on its first
/// read and caches the result, so a directive that expanded once is never
/// refused later.
struct HookDirectives<'m> {
    templates: [Option<&'m str>; 4],
    expanded: [Option<String>; 4],
}

impl<'m> HookDirectives<'m> {
    fn new(module: &'m ModuleRuntime) -> Self {
        let templates = [
            module.early_exec.as_deref(),
            module.pre_xfer_exec.as_deref(),
            module.post_xfer_exec.as_deref(),
            module.name_converter.as_deref(),
        ]
        .map(|template| template.filter(|text| !text.is_empty()));
        Self {
            templates,
            expanded: Default::default(),
        }
    }

    /// The first configured directive in upstream's read order.
    fn first_configured(&self) -> Option<Hook> {
        const ORDER: [Hook; 4] = [
            Hook::EarlyExec,
            Hook::PreXferExec,
            Hook::PostXferExec,
            Hook::NameConverter,
        ];
        ORDER
            .into_iter()
            .find(|hook| self.templates[*hook as usize].is_some())
    }

    /// Expands `hook` unless it is unset or already expanded.
    fn expand(&mut self, hook: Hook, vars: &HookVariables<'_>) -> Result<(), ShellHookRefusal> {
        let slot = hook as usize;
        if self.expanded[slot].is_none()
            && let Some(template) = self.templates[slot]
        {
            self.expanded[slot] = Some(expand_exec_command(template, vars)?);
        }
        Ok(())
    }

    /// Takes the expanded command for `hook`, if it is set.
    fn take(&mut self, hook: Hook) -> Option<String> {
        self.expanded[hook as usize].take()
    }
}

/// Refuses a module whose `uid`/`gid` did not resolve or that has no `path`.
///
/// upstream: rsync_module() checks these after authentication and before the
/// post-xfer exec fork, in this order: `@ERROR: invalid uid`/`invalid gid`
/// (clientserver.c:873-910), then `@ERROR: no path setting.` (:917-921).
/// Returns `false` after sending the reply; no hook runs.
fn module_settings_usable(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleDefinition,
) -> io::Result<bool> {
    let (flog, error) = if let Some(unresolved) = &module.unresolved_id {
        let failure = match unresolved {
            UnresolvedId::Uid(name) => DropResolutionError::InvalidUid(name.clone()),
            UnresolvedId::Gid(token) => DropResolutionError::InvalidGid(token.clone()),
        };
        failure.upstream_reply()
    } else if module.path.as_os_str().is_empty() {
        (
            format!("No path specified for module {}", module.name),
            AtError::message("no path setting."),
        )
    } else {
        return Ok(true);
    };

    if let Some(log) = ctx.log_sink {
        let message = rsync_error!(1, flog).with_role(Role::Daemon);
        log_message(log, &message);
    }
    send_error(
        ctx.reader.get_mut(),
        ctx.limiter,
        &error,
        SessionExit::Aborted,
        ctx.session_exit_code,
    )?;
    Ok(false)
}

/// Processes an approved module request.
///
/// `ECHILD`, the same number on Linux, macOS, the BSDs and Cygwin.
const ECHILD: i32 = 10;

/// Handles the full transfer flow: connection acquisition, authentication,
/// reading client arguments, building configuration, and executing transfer.
fn process_approved_module(
    ctx: &mut ModuleRequestContext<'_>,
    module: &ModuleRuntime,
    selected_vars: &HookVariables<'_>,
    negotiated_protocol: Option<ProtocolVersion>,
) -> io::Result<()> {
    // upstream: clientserver.c:823-826 - access is logged before the slot is
    // claimed, so a refusal by the cap or the lock file follows the line. Only
    // a listening daemon logs it (`am_daemon > 0`); a daemon over a remote
    // shell does not.
    if let Some(log) = ctx.log_sink
        && !ctx.reader.get_ref().is_remote_shell()
    {
        log_module_request(log, ctx.host_display(), ctx.peer, ctx.request);
    }

    let _connection_guard = match module.try_acquire_connection() {
        Ok(guard) => guard,
        Err(ModuleConnectionError::Limit { configured, .. }) => {
            return handle_max_connections_exceeded(ctx, configured);
        }
        Err(ModuleConnectionError::Io(error)) => {
            let lock_file = module
                .connection_limiter
                .as_deref()
                .map(ConnectionLimiter::path);
            return handle_lock_error(ctx, lock_file, &error);
        }
    };

    apply_module_timeout(ctx.reader.get_mut(), module)?;

    let (auth_user, auth_access_level) =
        match handle_authentication(ctx, module, negotiated_protocol)? {
            Some(outcome) => outcome,
            None => return Ok(()),
        };

    // upstream: clientserver.c:855 - RSYNC_USER_NAME is set once auth has
    // passed, and the module's other path-type parameters are read after it.
    let authed_module = {
        let mut definition = module.definition.clone();
        let vars = HookVariables {
            user_name: Some(auth_user.as_deref().unwrap_or("")),
            ..*selected_vars
        };
        expand_authenticated_module_vars(&mut definition, &vars);
        ModuleRuntime::from(definition)
    };
    let module = &authed_module;

    // upstream: clientserver.c:873-921 - uid/gid and path are checked after
    // authentication and before the daemon filter parse (:970).
    if !module_settings_usable(ctx, module)? {
        return Ok(());
    }

    // upstream: clientserver.c:973-992 - the five daemon filter parameters
    // (`filter`, `include from`, `include`, `exclude from`, `exclude`) are
    // parsed HERE, and the ordering is the substance of this placement:
    //
    //   :974-991  parse_filter_str / parse_filter_file  <- the reads
    //   :1088     chroot(module_chdir)
    //   :1099     change_dir(module_chdir)
    //   :1138     setgid
    //   :1163     setuid
    //   :1192     `@RSYNCD: OK`
    //
    // ⚠ ALL THREE OF chroot, THE UID DROP AND THE CWD CHANGE LAND AFTER THE
    // PARSE UPSTREAM, AND EACH ONE BREAKS A DIFFERENT CONFIGURATION IF THE
    // PARSE IS MOVED BELOW IT:
    //
    // - after `chroot`, an absolute path outside the module - the documented
    //   `exclude from = /etc/rsync/excludes` shape - no longer names a file
    //   this process can reach, so the whole connection is refused on a
    //   DEFAULT config (`use chroot` defaults on);
    // - after `setuid`, an operator file readable only by root (mode 0600)
    //   becomes unreadable, which breaks it with no chroot involved at all;
    // - after `change_dir`, a RELATIVE path resolves against the module root
    //   rather than the daemon's launch directory, which is where upstream
    //   resolves it because :1099 has not run yet.
    //
    // Reading them here reproduces all three. The rules are enforced
    // server-side regardless of what filters the client later sends.
    //
    // ⚠ The parse is SPLIT from its assignment deliberately: `config` does not
    // exist until the client's argv has been read, which is necessarily after
    // `@RSYNCD: OK` and therefore after the privilege drop. Only the READ has
    // to happen early, so only the read moves; the rules are parked in this
    // local and installed into `config` at its construction site below. Upstream
    // has no analogue of that assignment - it parses straight into the global
    // `daemon_filter_list` - so the split is an oc structural artefact, not a
    // behavioural difference.
    //
    // The parse precedes the post-xfer fork (:1007), so a refusal here runs no
    // hook at all. It also precedes `@RSYNCD: OK`, and upstream's refusal is
    // exit_cleanup() with the cause in the daemon log only, so the client sees
    // the connection close with nothing sent. MEASURED against rsync 3.5.1:
    // `filter = - foo clear,- keep` logs `'!' rule has trailing characters:
    // clear,- keep` and the client reports `didn't get server startup line`.
    let daemon_filter_rules = match build_daemon_filter_rules(module) {
        Ok(rules) => rules,
        Err(refusal) => {
            let code = refusal.exit_code();
            let cause = refusal.to_string();
            // upstream: exclude.c:136 - the cause is rprintf(FERROR) as is,
            // then exit_cleanup(RERR_SYNTAX) logs the trailer through
            // log_exit() (log.c:1220-1246). who_am_i() is still Receiver: the
            // server arguments have not been parsed.
            if let Some(log) = ctx.log_sink {
                log_message(log, &rsync_info!(cause.clone()).with_role(Role::Daemon));
                log_message(
                    log,
                    &rsync_error!(code.as_i32(), code.description())
                        .with_role(Role::PreForkReceiver),
                );
            }
            *ctx.session_exit_code = Some(SessionExit::RefusedWithCause { exit: code, cause });
            return Ok(());
        }
    };

    // upstream: clientserver.c:996 `log_init(1)` - the module's own log takes
    // over only now; every line above went to the daemon's log.
    ctx.reopen_module_log(module);
    // Reconfigure the process-wide syslog handle for this connection when the
    // module carries a `syslog tag`/`syslog facility` (its own override or an
    // inherited global-section value). The guard restores the daemon-global
    // logger on drop, so it is held for the module's whole session. In log-file
    // mode (`log_sink` is Some) syslog is inactive, so the reconfiguration is
    // skipped. upstream: log.c:285-304 log_init(1) reopens syslog per module.
    #[cfg(unix)]
    let _module_syslog_guard = if ctx.log_sink.is_none() {
        module.reconfigure_syslog()
    } else {
        None
    };

    // upstream: clientserver.c:999-1072 - the hook directives are read, and so
    // expanded, after authentication (RSYNC_USER_NAME is set at :855) and the
    // daemon filter parse (:970-994), and before the post-xfer fork, the early
    // exec and the chroot:
    //
    // - the `||` chain at :999-1000 reads them in `Hook` order and stops at the
    //   first configured one, expanding it even when RSYNC_NO_XFER_EXEC then
    //   disables every hook (the name converter included);
    // - post-xfer is read next, before the fork (:1007);
    // - early exec, pre-xfer and the name converter are read after the fork
    //   (:1036, :1055, :1064), so their refusal is a child exit the post-xfer
    //   parent still observes, and a pre-xfer or name-converter refusal comes
    //   only after early exec has run.
    let hook_module_path = module.path.display().to_string();
    let hook_host_addr = ctx.peer.to_string();
    let hook_host_name = ctx.host_display().to_owned();
    let hook_vars = HookVariables {
        module_name: Some(&module.name),
        module_path: Some(&hook_module_path),
        host_name: Some(&hook_host_name),
        host_addr: Some(&hook_host_addr),
        user_name: Some(auth_user.as_deref().unwrap_or("")),
    };
    let mut hooks = HookDirectives::new(module);
    if let Some(first) = hooks.first_configured()
        && let Err(refusal) = hooks.expand(first, &hook_vars)
    {
        refuse_shell_hook(ctx, &refusal);
        return Ok(());
    }
    let exec_enabled = xfer_exec_enabled();
    if exec_enabled {
        if let Err(refusal) = hooks.expand(Hook::PostXferExec, &hook_vars) {
            refuse_shell_hook(ctx, &refusal);
            return Ok(());
        }
        ctx.post_xfer_command = hooks.take(Hook::PostXferExec);
        #[cfg(unix)]
        if let Err(error) =
            fork_transfer_process(ctx, module, &hook_host_name, auth_user.as_deref())
        {
            // upstream: clientserver.c:1005-1009
            if let Some(log) = ctx.log_sink {
                let text = logging::rsyserr_io("rsync", "Receiver", "fork failed", &error);
                log_message(log, &rsync_info!(text).with_role(Role::Daemon));
            }
            return send_error(
                ctx.reader.get_mut(),
                ctx.limiter,
                &AtError::message("fork failed".to_string()),
                SessionExit::Aborted,
                ctx.session_exit_code,
            );
        }
        if let Err(refusal) = hooks.expand(Hook::EarlyExec, &hook_vars) {
            refuse_shell_hook(ctx, &refusal);
            run_post_xfer_finalizer(
                ctx,
                module,
                &hook_host_name,
                auth_user.as_deref(),
                &[],
                RERR_UNSUPPORTED_EXIT_CODE,
            );
            return Ok(());
        }
    }

    if exec_enabled && let Some(expanded_command) = hooks.take(Hook::EarlyExec) {
        let early_ctx = XferExecContext {
            module_name: &module.name,
            module_path: &module.path,
            host_addr: ctx.peer.text(),
            host_name: ctx.host_display(),
            user_name: auth_user.as_deref(),
            // Early exec runs before the client names a request, so
            // upstream passes NULL and the hook sees "(NONE)" with no
            // RSYNC_ARG<n>. upstream: clientserver.c:1044 -
            // write_pre_exec_args(arg_fd, NULL, NULL, NULL, 1).
            request: EARLY_EXEC_REQUEST,
            client_args: &[],
        };
        match run_early_exec(
            &expanded_command,
            &early_ctx,
            ctx.early_input_data.as_deref(),
        ) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                // upstream: clientserver.c:1045-1048 - a hook that ran and
                // exited non-zero logs `rsyserr(FLOG, errno, "early exec
                // failed")` and sends the fixed `@ERROR: early exec failed`
                // line. finish_pre_exec()'s description of the exit is
                // discarded, and errno is the ECHILD its waitpid() met because
                // the SIGCHLD handler had already reaped the hook (main.c:174-188).
                if let Some(log) = ctx.log_sink {
                    let text = logging::rsyserr("rsync", "Receiver", "early exec failed", ECHILD);
                    log_message(log, &rsync_info!(text).with_role(Role::Daemon));
                }
                let error = AtError::message("early exec failed".to_string());
                send_error(
                    ctx.reader.get_mut(),
                    ctx.limiter,
                    &error,
                    SessionExit::Aborted,
                    ctx.session_exit_code,
                )?;
                // upstream: clientserver.c:1034-1050 - early exec runs after
                // the post-xfer-exec fork point, so its failure is a
                // child exit the waiting parent still observes.
                let host_owned = ctx.host_display().to_owned();
                run_post_xfer_finalizer(
                    ctx,
                    module,
                    &host_owned,
                    auth_user.as_deref(),
                    &[],
                    MODULE_ABORT_EXIT_CODE,
                );
                return Ok(());
            }
            Err(err) => {
                // upstream: clientserver.c:1039-1042 - a hook that could not
                // be started logs `rsyserr(FLOG, errno, "early exec
                // preparation failed")` and sends the fixed `@ERROR: early
                // exec preparation failed` line; the OS error detail stays
                // in the daemon log.
                if let Some(log) = ctx.log_sink {
                    let text = logging::rsyserr_io(
                        "rsync",
                        "Receiver",
                        "early exec preparation failed",
                        &err,
                    );
                    log_message(log, &rsync_info!(text).with_role(Role::Daemon));
                }
                let error = AtError::message("early exec preparation failed".to_string());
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
                    auth_user.as_deref(),
                    &[],
                    MODULE_ABORT_EXIT_CODE,
                );
                return Ok(());
            }
        }
    }

    let mut pre_xfer = None;
    let mut name_converter = None;
    #[cfg(unix)]
    let mut foreign = Vec::from_iter(client_socket_fd(ctx.reader.get_ref()));
    #[cfg(not(unix))]
    let mut foreign = Vec::new();
    if exec_enabled {
        for hook in [Hook::PreXferExec, Hook::NameConverter] {
            if let Err(refusal) = hooks.expand(hook, &hook_vars) {
                refuse_shell_hook(ctx, &refusal);
                run_post_xfer_finalizer(
                    ctx,
                    module,
                    &hook_host_name,
                    auth_user.as_deref(),
                    &[],
                    RERR_UNSUPPORTED_EXIT_CODE,
                );
                return Ok(());
            }
            let Some(command) = hooks.take(hook) else {
                continue;
            };
            let hook_ctx = XferExecContext {
                module_name: &module.name,
                module_path: &module.path,
                host_addr: ctx.peer.text(),
                host_name: &hook_host_name,
                user_name: auth_user.as_deref(),
                request: EARLY_EXEC_REQUEST,
                client_args: &[],
            };
            match PreparedHook::prepare(command, &module.definition, &hook_ctx, &foreign) {
                Ok(prepared) if hook == Hook::PreXferExec => {
                    foreign.extend(prepared.pipe_fds());
                    pre_xfer = Some(prepared);
                }
                Ok(prepared) => name_converter = Some(prepared),
                Err(error) => {
                    let user = auth_user.as_deref();
                    return abort_hook_start(ctx, module, &hook_host_name, user, hook, &error);
                }
            }
        }
    }

    // upstream: clientserver.c:1088-1163 - chroot + setgid + setuid run BEFORE
    // `@RSYNCD: OK` (:1192), so their `@ERROR: chroot/setgid/setuid failed`
    // replies are raw pre-OK lines the client reads before it switches to the
    // multiplexed input stream. Run them here, then emit OK, so a failure can
    // never desync the client's multiplex decoder. Client args are not yet
    // available (the client blocks on OK before sending its argv), so the
    // post-xfer-exec hook fires with an empty arg list - matching upstream's
    // pre-read_args fork position (clientserver.c:1007-1008).
    //
    // ⚠ The daemon filter parameters are read ABOVE this point, not below it -
    // see the ordering table there for why each of the three steps in this
    // block would break a different working configuration.
    // upstream: clientserver.c:922-935 settles an unset use chroot before
    // the module path is entered, so the refusal below knows which step fails.
    let settled = settle_use_chroot(&module.definition, ctx.log_sink, probe_chroot_capability);
    let Some(module_root) = validate_module_path(ctx, module, settled.use_chroot)? else {
        // upstream: clientserver.c:1099-1100 - the change_dir() into the module
        // path is post-fork, so a missing/unreachable path still hooks.
        let host_owned = ctx.host_display().to_owned();
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &[],
            MODULE_ABORT_EXIT_CODE,
        );
        return Ok(());
    };
    // From here the session works in the resolved module root, as upstream's
    // child does after change_dir(); the hook variables above keep the module
    // path as configured (RSYNC_MODULE_PATH, clientserver.c:810).
    let resolved_module = ModuleRuntime::new(
        ModuleDefinition {
            path: module_root,
            ..settled
        },
        module.connection_limiter.clone(),
    );
    let module = &resolved_module;

    // upstream: clientserver.c:rsync_module (1070-1082) - once munge_symlinks is
    // resolved and the daemon has entered the module root, a pre-existing
    // `rsyncd-munged` directory (SYMLINK_PREFIX without its trailing slash)
    // would let an attacker plant real paths through which munged
    // `/rsyncd-munged/...` symlinks resolve, defeating the munging. This runs
    // after path validation and before the privilege drop and `@RSYNCD: OK`,
    // mirroring upstream's abort with `@ERROR: daemon security issue --
    // contact admin` and exit_cleanup(RERR_UNSUPPORTED).
    if module.effective_munge_symlinks()
        && let Some((error, exit)) = munge_prefix_refusal(&munge_prefix_dir(&module.definition))
    {
        send_error(
            ctx.reader.get_mut(),
            ctx.limiter,
            &error,
            exit,
            ctx.session_exit_code,
        )?;
        let host_owned = ctx.host_display().to_owned();
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &[],
            RERR_UNSUPPORTED_EXIT_CODE,
        );
        return Ok(());
    }

    // Split into separate steps so each failure sends the correct upstream
    // error message: `@ERROR: chroot failed` vs `@ERROR: setgid failed` etc.
    // After chroot the effective module path becomes the post-chroot inner
    // directory (see `config_module` below).
    let privilege_outcome = match apply_privilege_restrictions_with_upstream_errors(
        ctx,
        module,
        auth_user.as_deref(),
        &[],
    )? {
        Some(outcome) => outcome,
        None => return Ok(()),
    };

    // upstream: clientserver.c:1192 - emit `@RSYNCD: OK` now that chroot and the
    // privilege drop have succeeded; the client then switches to multiplexed
    // input and sends its argv, which we read next.
    send_daemon_ok(ctx.reader.get_mut(), ctx.limiter, ctx.messages)?;

    let Some(ClientArguments {
        words: client_args,
        last_list,
        early,
        unsorted_flist,
    }) = read_and_log_client_args(ctx, negotiated_protocol, module.timeout)?
    else {
        return Ok(());
    };

    // Extract host name before building structs that borrow ctx, so the
    // borrow is released before the FSM transition mutates ctx.conn_state.
    let host_name_owned = ctx.host_display().to_owned();

    let module_path = fast_io::plain_path(&module.path);
    let hook_request = if pre_xfer.is_some() || name_converter.is_some() {
        HookRequest::new(
            &early,
            &client_args[last_list..],
            &module.name,
            privilege_outcome.session_root().unwrap_or(&module.path),
            module.sanitize_paths(),
        )
    } else {
        HookRequest::default()
    };
    let xfer_ctx = XferExecContext {
        module_name: &module.name,
        module_path: &module_path,
        host_addr: ctx.peer.text(),
        host_name: &host_name_owned,
        user_name: auth_user.as_deref(),
        request: &hook_request.request,
        client_args: &hook_request.arguments,
    };

    // upstream: clientserver.c:1220-1223 - the pre-xfer hook is handed the
    // request and argv as soon as read_args() has them, and its verdict is
    // taken before any other use of the argv. Its failure shares the single
    // post-OK fatal exit with a refused option (:1299-1313), and wins over it:
    // `err_msg` is printed in preference to option_error(). So the hook runs
    // here, ahead of the refuse-options and read-only/write-only checks.
    let pre_xfer = pre_xfer.map(|hook| match hook {
        #[cfg(unix)]
        PreparedHook::Waiting(hook) => hook.finish(&hook_request),
        PreparedHook::Deferred(command) => run_pre_xfer_exec(&command, &xfer_ctx),
    });
    // upstream: clientserver.c:1225-1226 - the converter gets its arguments
    // here, before the hook's verdict (:1299) or any later refusal is reported,
    // so it also runs for a client that is refused.
    #[cfg(unix)]
    let name_converter = name_converter.map(|hook| match hook {
        PreparedHook::Waiting(hook) => Ok(NameConverter::from_hook(hook, &hook_request)),
        PreparedHook::Deferred(command) => NameConverter::spawn(&command),
    });
    if let Some(outcome) = pre_xfer {
        let failure = match outcome {
            Ok(failure) => failure,
            // upstream: clientserver.c:1057-1060 - a hook that cannot be started
            // is logged with its errno and reported by this fixed text.
            Err(io_err) => {
                if let Some(log) = ctx.log_sink {
                    let text = format!(
                        "pre-xfer exec preparation failed: {}",
                        logging::upstream_errno_text(&io_err)
                    );
                    let message = rsync_error!(1, text).with_role(Role::Daemon);
                    log_message(log, &message);
                }
                Some("pre-xfer exec preparation failed".to_owned())
            }
        };
        if let Some(text) = failure {
            // upstream: clientserver.c:1277 - the failure path finishes
            // setup_protocol() first, so an unsupported peer is refused there.
            if refuse_unsupported_peer_protocol(
                ctx,
                module,
                &host_name_owned,
                auth_user.as_deref(),
                &client_args,
            ) {
                return Ok(());
            }
            // upstream: clientserver.c:1271-1313 - finish the protocol setup so
            // the error can travel multiplexed, send the text as FERROR, and
            // exit RERR_UNSUPPORTED. Nothing is written raw after `@RSYNCD: OK`.
            let payload = text.strip_suffix('\n').unwrap_or(&text);
            // upstream: a daemon's rwrite() also logs every FERROR line
            // (log.c:588-601) before sending it.
            if let Some(log) = ctx.log_sink {
                for line in payload.lines() {
                    log_message(log, &rsync_info!(line.to_owned()).with_role(Role::Daemon));
                }
            }
            refuse_post_handshake(
                ctx,
                PostOkRefusal {
                    cause: payload,
                    exit_code: RERR_UNSUPPORTED_EXIT_CODE,
                    point: RefusalPoint::Arguments,
                },
                negotiated_protocol,
                &client_args,
                &client_args,
            )?;
            run_post_xfer_finalizer(
                ctx,
                module,
                &host_name_owned,
                auth_user.as_deref(),
                &client_args,
                RERR_UNSUPPORTED_EXIT_CODE,
            );
            return Ok(());
        }
    }

    // upstream: every path past the pre-xfer hook runs setup_protocol() before
    // its first message - the refused-option and pre-xfer error path
    // (clientserver.c:1271-1277) and start_server() (main.c:1422) alike - so an
    // unsupported peer is refused ahead of them all.
    if refuse_unsupported_peer_protocol(
        ctx,
        module,
        &host_name_owned,
        auth_user.as_deref(),
        &client_args,
    ) {
        return Ok(());
    }
    // upstream: clientserver.c:rsync_module() -> parse_arguments() applies the
    // module's `refuse options` list against the actual client argv after the
    // post-OK `read_args()` round-trip; this is the only refusal point.
    //
    // Because `@RSYNCD: OK` has already been emitted, the client has switched
    // to multiplexed input. A listening daemon's error must travel as `MSG_ERROR_XFER` +
    // `MSG_ERROR_EXIT` frames; raw `@ERROR:` text would surface on the
    // receiver as `unexpected tag 77` (the 'T' from "The server ..." minus
    // `MPLEX_BASE = 7`). upstream: clientserver.c:1296 io_start_multiplex_out
    // immediately followed by `rwrite(FERROR, ...)`.
    if let Some(refused) = refused_client_arg(module, &client_args) {
        let host_owned = ctx.host_display().to_owned();
        let result = handle_refused_option_post_handshake(
            ctx,
            module,
            &refused,
            negotiated_protocol,
            &client_args,
        );
        // upstream: clientserver.c:1200-1206 - parse_arguments() rejecting a
        // refused option runs after the post-xfer-exec fork point and exits
        // via exit_cleanup(RERR_UNSUPPORTED), which the waiting parent
        // observes and still hooks.
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &client_args,
            RERR_UNSUPPORTED_EXIT_CODE,
        );
        return result;
    }

    // Every reader from here on takes `folded_args`, one letter word whichever
    // words the client used. `client_args` stays as sent, for the hooks.
    // upstream: options.c:1757 - one popt loop reads them all.
    let folded_args = match fold_option_words(&client_args) {
        Ok(folded) => folded,
        Err(text) => {
            return refuse_client_options(
                ctx,
                module,
                auth_user.as_deref(),
                &format!("rsync: {text}"),
                negotiated_protocol,
                &client_args,
            );
        }
    };

    // upstream: clientserver.c:1333-1334 - the client's forwarded `--timeout`
    // has now been read, so the connection is re-armed with the minimum of it
    // and the module's `timeout` directive (0 on either side meaning "no
    // timeout"). Before this point only the module value is known.
    let io_timeout = apply_effective_io_timeout(ctx.reader.get_mut(), module, &folded_args)?;

    // Enforce read-only / write-only access restrictions.
    // upstream: main.c:1311-1315 `do_server_recv()` rejects a read-only push
    // and main.c:1019-1022 `do_server_sender()` rejects a write-only pull, both
    // via `rprintf(FERROR, "ERROR: module is ...\n")` + `exit_cleanup(
    // RERR_SYNTAX)`. When --sender is absent the client is pushing (server =
    // Receiver); a read-only module must reject pushes and a write-only module
    // must reject pulls.
    //
    // Both upstream checks fire after `setup_protocol()` and
    // `io_start_multiplex_out()`, so a listening daemon's error must be framed as
    // `MSG_ERROR_XFER` + `MSG_ERROR_EXIT` rather than written as a raw line.
    // The `@RSYNCD: OK` acknowledgement already flipped the client to
    // multiplexed input; a raw `ERROR: ...\n` line would be decoded as a
    // 4-byte frame header and desync the stream
    // (`invalid multi-message 102 (code 12)`).
    // `handle_access_denied_post_handshake` finishes the post-OK protocol
    // setup, then reports the error and exit code by the route the daemon has
    // (`refuse_post_handshake`).
    //
    // upstream: clientserver.c:845 seeds `read_only = lp_read_only(i)`;
    // auth_server() (authenticate.c:527-532) then overrides it from the
    // authenticated user's `:ro` / `:rw` suffix. Apply that override here so a
    // `name:rw` user may push to a `read only = yes` module and a `name:ro`
    // user is refused writes to a `read only = no` module. The `write only`
    // check is unaffected: upstream's auth override only touches `read_only`.
    let role = determine_server_role(&folded_args);
    let effective_read_only = access_effective_read_only(module.read_only, auth_access_level);
    // upstream: clientserver.c:1004-1031 - the post-xfer parent waits for the
    // module child and runs `post-xfer exec` regardless of outcome. A refused
    // read-only push / write-only pull exits `RERR_SYNTAX` (1) in the child, so
    // the hook still fires with `RSYNC_EXIT_STATUS=1`. Emit the framed
    // rejection first (the child's `rprintf(FERROR, ...)` + `exit_cleanup`),
    // then run the post-xfer finalizer, matching that ordering.
    if effective_read_only && matches!(role, ServerRole::Receiver) {
        let host_owned = ctx.host_display().to_owned();
        let result = handle_access_denied_post_handshake(
            ctx,
            MODULE_READ_ONLY_PAYLOAD,
            negotiated_protocol,
            &folded_args,
        );
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &folded_args,
            RERR_SYNTAX_EXIT_CODE,
        );
        return result;
    }
    if module.write_only && matches!(role, ServerRole::Generator) {
        let host_owned = ctx.host_display().to_owned();
        let result = handle_access_denied_post_handshake(
            ctx,
            MODULE_WRITE_ONLY_PAYLOAD,
            negotiated_protocol,
            &folded_args,
        );
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &folded_args,
            RERR_SYNTAX_EXIT_CODE,
        );
        return result;
    }
    // upstream: main.c:1023-1028 `do_server_sender()` - a sender in a read-only
    // module refuses to remove its sources, straight after the write-only
    // check and before any file is listed or opened. `read_only` is the same
    // auth-adjusted value the push refusal above tests.
    if effective_read_only
        && matches!(role, ServerRole::Generator)
        && let Some(payload) = source_removal_refusal(&folded_args)
    {
        let host_owned = ctx.host_display().to_owned();
        let result =
            handle_access_denied_post_handshake(ctx, payload, negotiated_protocol, &folded_args);
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &folded_args,
            RERR_SYNTAX_EXIT_CODE,
        );
        return result;
    }

    // SEC-1.p: harvest the in-module --temp-dir / --partial-dir /
    // --backup-dir / --compare-dest / --copy-dest / --link-dest paths the
    // operator's configuration permits, so the Landlock allowlist below can
    // be widened to cover them (URV-5.b.REOPEN). Out-of-module paths are
    // silently dropped here and again in `build_server_config`'s ref_dir
    // retain block - upstream `main.c:934 check_alt_basis_dirs` warns on
    // a missing/out-of-tree basis but never aborts, and the standalone
    // link-dest / copy-dest interop fixtures rely on that contract.
    //
    // chroot + the privilege drop already ran pre-OK above, so validate against
    // the post-chroot root (the process root is now the module dir) when the
    // module is chrooted, else the real module path. `privilege_outcome` records
    // which applies.
    let Some(validated_client_paths) =
        validate_client_paths_in_module(ctx, module, &folded_args, &privilege_outcome)?
    else {
        return Ok(());
    };

    #[cfg(unix)]
    let _name_converter_guard = if let Some(started) = name_converter {
        match started {
            Ok(nc) => Some(install_name_converter(nc)),
            Err(err) => {
                if let Some(log) = ctx.log_sink {
                    let text = format!(
                        "name-converter exec preparation failed: {}",
                        logging::upstream_errno_text(&err)
                    );
                    log_message(log, &rsync_error!(1, text).with_role(Role::Daemon));
                }
                let error = AtError::message("name-converter exec preparation failed");
                send_error(
                    ctx.reader.get_mut(),
                    ctx.limiter,
                    &error,
                    SessionExit::Aborted,
                    ctx.session_exit_code,
                )?;
                // upstream: clientserver.c:1004-1032 - the name-converter spawn
                // runs after the post-xfer-exec fork point, so its failure
                // is a child exit the waiting parent still observes.
                let host_owned = ctx.host_display().to_owned();
                run_post_xfer_finalizer(
                    ctx,
                    module,
                    &host_owned,
                    auth_user.as_deref(),
                    &folded_args,
                    MODULE_ABORT_EXIT_CODE,
                );
                return Ok(());
            }
        }
    } else {
        None
    };

    #[cfg(not(unix))]
    let _ = name_converter;
    #[cfg(windows)]
    let _name_converter_guard = Some(install_windows_name_converter());

    // Rewrite the module path to the post-chroot inner directory only when
    // chroot was actually applied. After a rootless auto-fallback (D3) the
    // process is not chrooted, so the real absolute module path must be
    // preserved. The inner directory is "/" unless the module path carried a
    // `/./` marker, in which case it is the normalized remainder after it.
    // upstream: clientserver.c:937-954 - `module_dir` after the `/./` split.
    let effective_module;
    // An unchrooted module whose root is now the working directory is served
    // as `.`; see `enter_pinned_module_root`.
    let config_module = if let Some(root) = privilege_outcome.session_root() {
        effective_module =
            ModuleRuntime::from(chroot_adjusted_definition(&module.definition, Some(root)));
        &effective_module
    } else {
        module
    };

    // upstream's `module_dir`: the chroot rewrites it (clientserver.c:937-954),
    // entering the module as the working directory does not - the process is
    // served from `.`, but `module_dir` stays the module's real path.
    let module_dir = if privilege_outcome.served_root.is_some() {
        &module.path
    } else {
        &config_module.path
    };
    // The session's one record of where the module is, set here and read by
    // every diagnostic and every name built from the root.
    let served_root =
        core::server::ServedRoot::new(module_dir.clone(), privilege_outcome.served_root.is_some());
    #[cfg(unix)]
    let served_root = match privilege_outcome.root_fd.clone() {
        Some(fd) => served_root.with_fd(fd),
        None => served_root,
    };
    let mut config = match build_server_config(
        ctx,
        &folded_args,
        unsorted_flist,
        config_module,
        &served_root,
        negotiated_protocol,
    )? {
        Some(cfg) => cfg,
        None => {
            // upstream: clientserver.c - config assembly runs after the
            // post-xfer-exec fork point (post-chroot, post-args), so a
            // failure here is a child exit the waiting parent still hooks.
            let host_owned = ctx.host_display().to_owned();
            run_post_xfer_finalizer(
                ctx,
                module,
                &host_owned,
                auth_user.as_deref(),
                &folded_args,
                MODULE_ABORT_EXIT_CODE,
            );
            return Ok(());
        }
    };

    // Install the rules parsed before the chroot and the privilege drop. This
    // is the assignment half of the split described at the parse site; no file
    // is read here, so nothing in this statement depends on paths the chroot
    // or the uid drop has since taken away.
    config.daemon_filter_rules = daemon_filter_rules;
    config.connection.dry_run_is_one_sided = dry_run_is_one_sided(&client_args, &folded_args);
    // upstream: options.c:1879-1915 - the daemon's `parse_arguments()` applies
    // the filter options a client puts in the server argv (reachable with
    // `-M`). It runs after the module root is entered and privileges are
    // dropped, which is when these files are read here too, and every one is
    // gated by the module's own rules installed above.
    // upstream: exclude.c:735-746 parse_merge_name() - a relative merge name
    // is joined onto the module-rooted `dirbuf`, so a refusal names the file
    // under the absolute `module_dir`, never under the cwd spelling.
    match build_argv_filter_rules(
        &folded_args,
        &config.daemon_filter_rules,
        served_root.path(),
    ) {
        Ok(rules) => config.argv_filter_rules = rules,
        Err(refusal) => {
            refuse_argv_filters(ctx, &refusal, negotiated_protocol, &folded_args)?;
            let host_owned = ctx.host_display().to_owned();
            run_post_xfer_finalizer(
                ctx,
                module,
                &host_owned,
                auth_user.as_deref(),
                &folded_args,
                MODULE_ABORT_EXIT_CODE,
            );
            return Ok(());
        }
    }

    // LSM-CAP.3: drop every Linux capability not required by this module
    // before Landlock engages. The worker process inherits the resulting
    // capability set across the transfer pipeline; combined with Landlock
    // (kernel-enforced filesystem allowlist) and seccomp (syscall surface
    // narrowing) this is the third layer of the LSM defense-in-depth stack.
    // Stub on non-Linux short-circuits to a no-op.
    drop_worker_capabilities(module, ctx.log_sink);

    // SEC-1.p: engage the Landlock LSM allowlist now that chroot, the
    // uid/gid drop, and daemon-config filter-rule loading have completed.
    // Filter rules referencing files outside module.path (e.g.
    // `exclude from = <abs-path>`) are read into memory well above this point;
    // once Landlock engages, those external paths become unreadable.
    //
    // ⚠ LANDLOCK IS NOT WHAT DECIDES WHERE THE PARSE GOES, and reading this
    // comment as if it were is how the parse came to sit below the chroot.
    // Landlock is only the LAST of four steps that each independently require
    // the read to have already happened - chroot, the cwd change and the uid
    // drop all land earlier and each breaks a different working config. The
    // ordering constraint is stated in full at the parse site; this block is
    // downstream of it, not the reason for it. Stub on
    // non-Linux short-circuits to `Unavailable`. Failure to engage is
    // logged but does not abort the connection: SEC-1 *at* helpers still
    // provide the primary defense. The validated client-supplied paths
    // collected above are admitted to the allowlist alongside the module
    // root (URV-5.b.REOPEN): they are guaranteed in-tree and would
    // otherwise EACCES under a default-on flip.
    //
    // `privilege_outcome` is threaded through because the root itself depends
    // on it: post-chroot, `module.path` is a name this process no longer has.
    // It also carries the case where the layer deliberately stands aside -
    // a chroot rooted at the module directory.
    let extra_allowed: Vec<&Path> = validated_client_paths
        .landlock_roots
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect();
    if !engage_landlock_sandbox(ctx, module, &privilege_outcome, &extra_allowed)? {
        let host_owned = ctx.host_display().to_owned();
        run_post_xfer_finalizer(
            ctx,
            module,
            &host_owned,
            auth_user.as_deref(),
            &folded_args,
            MODULE_ABORT_EXIT_CODE,
        );
        return Ok(());
    }

    // LSM-SECCOMP: layer the BPF syscall allowlist over Landlock. Same
    // lifecycle phase as the LSM helper above: post-chroot, post-
    // privilege-drop, post-filter-load, pre-client-data. The seccomp
    // helper is a no-op on builds without the `daemon-seccomp` feature so
    // the call is unconditional. Stdio sessions are skipped because the
    // process IS the worker, so a process-scoped filter would restrict its
    // post-transfer cleanup. Failures do not abort the connection -
    // Landlock + SEC-1 `*at` remain the primary defenses.
    engage_seccomp_sandbox(ctx, module)?;

    // #503: arm the background delta-drain thread only for a real transfer. An
    // empty client-arg list means the peer requested the module then dropped the
    // socket without sending a transfer request, so no bidirectional delta data
    // flows and there is nothing to deadlock. Reading the socket directly on that
    // degenerate path returns EOF promptly on every platform (see
    // `setup_transfer_streams`); arming the drain there would spawn a thread that
    // hangs on a half-closed socket clone on Windows.
    let arm_drain = should_arm_delta_drain(&folded_args);
    // The daemon-sender's socket write side opts into io_uring SEND_ZC when
    // `fast_io::send_zc_policy_permits` accepts this policy. It is the
    // daemon's own startup policy (`--zero-copy` / `OC_RSYNC_ZERO_COPY`,
    // stamped onto the module), never the client's. `Disabled` and the
    // default `Auto` never dispatch SEND_ZC; only `Enabled` does.
    let zero_copy_policy = config.write.zero_copy_policy;
    // upstream: io.c:235-274 `check_timeout()`. The reconciled `io_timeout` is
    // armed on the socket as `SO_RCVTIMEO`/`SO_SNDTIMEO`, but that option lives
    // on the shared socket and the drain thread's own 50 ms poll cadence
    // overwrites it on a `try_clone`d fd - so the session timeout needs a
    // userspace clock of its own. See `io_progress.rs`.
    //
    // upstream: io.c:263-264 `if (am_receiver) return;`. A receiver can spend a
    // long time hashing without touching the socket; upstream leaves the timing
    // decision to the generator process sharing that socket. oc fuses both roles
    // into one thread, so honouring the gate means a daemon RECEIVING a push has
    // no transfer-phase deadline - the same exposure upstream accepts for its
    // receiver, and the conservative reading while the roles are fused.
    let transfer_deadline = TransferDeadline::for_session(role, io_timeout);
    let mut streams =
        match setup_transfer_streams(ctx, arm_drain, zero_copy_policy, transfer_deadline)? {
            Some(s) => s,
            None => {
                let host_owned = ctx.host_display().to_owned();
                run_post_xfer_finalizer(
                    ctx,
                    module,
                    &host_owned,
                    auth_user.as_deref(),
                    &folded_args,
                    MODULE_ABORT_EXIT_CODE,
                );
                return Ok(());
            }
        };

    // upstream: clientserver.c:1248-1259 - the per-request line, emitted once
    // the argv is parsed, the refusals have been applied and the pre-xfer hook
    // has run, and before the transfer's own output starts.
    log_daemon_request(ctx, &folded_args, role, auth_user.as_deref());

    // FSM: -> Transferring - auth passed (or was not required), all
    // pre-transfer validation complete, transfer engine about to run.
    ctx.conn_state = ctx
        .conn_state
        .transition(ConnectionState::Transferring)
        .map_err(transition_error)?;

    let handshake =
        build_handshake_result(ctx.reader, negotiated_protocol, folded_args, io_timeout);
    let supports_tcp_shutdown = streams.supports_tcp_shutdown;
    let outcome = execute_transfer(
        ctx,
        config,
        handshake,
        &mut *streams.read,
        &mut *streams.write,
        role,
        module,
        auth_user.as_deref(),
    );
    let exit_status = outcome.unwrap_or_else(|code| code);
    // upstream: cleanup.c:286 - the session's process exits with that code.
    if exit_status != 0 {
        *ctx.session_exit_code = Some(SessionExit::Transferred(ExitCode::from_raw(exit_status)));
    }

    // #503: stop and join the background delta-drain thread before the TCP
    // goodbye drain below reads the socket via a different clone. The engine's
    // own goodbye handshake completed inside `execute_transfer` (it read
    // through the `DrainingReader`), so stopping here only halts draining of
    // any post-goodbye trailing bytes, which the drain-until-EOF loop below
    // discards anyway. Joining before that loop prevents two readers competing
    // for the same socket. `Drop` on `streams` is a backstop for early-return
    // paths above that never reach this point.
    let drain_holds_unread = streams.drain_handle.take().is_some_and(|drain| {
        drain.stop();
        drain.holds_unread()
    });

    // Graceful TCP shutdown: drain peer's goodbye, then linger + close.
    //
    // Background:
    //
    // Upstream rsync forks a child process per connection; the child holds
    // the sole fd reference and exits via `exit_cleanup` which calls
    // `_exit()`. The kernel closes the orphaned fd, the TCP stack delivers
    // any pending TX bytes, and FIN is queued AFTER the kernel finishes
    // processing the receive buffer. In particular, the sender's
    // `read_final_goodbye()` returns AFTER reading the receiver's final
    // NDX_DONE, but the kernel still has room to receive whatever the
    // receiver writes immediately afterward (its MSG_STATS / extra
    // NDX_DONE pair) before the process exit triggers FIN.
    //
    // Our daemon uses threads, not fork. The connection thread holds
    // multiple cloned `TcpStream` handles (a read clone, a write clone,
    // and the original `DaemonStream`) for the same kernel socket. When
    // the thread function returns, those drop and the kernel closes the
    // last fd. The structural challenge is that calling
    // `shutdown(SHUT_WR)` BEFORE the receiver has finished writing its
    // goodbye causes the receiver to see FIN immediately, abort its
    // pending writes (which our `read_final_goodbye()` equivalent has not
    // yet drained), and report
    // "connection unexpectedly closed (N bytes received so far)".
    //
    // The failure cluster (batch-mode, alt-dest, daemon-gzip-download,
    // daemon-refuse-compress) all hit this race: the engine's
    // `goodbye_draining_source_removals` reads the receiver's first NDX_DONE,
    // writes the daemon's NDX_DONE, and reads the receiver's second
    // NDX_DONE; but upstream's receiver then writes MSG_STATS + a final
    // NDX_DONE on its side, relayed through the generator-to-sender pipe.
    // Closing the socket immediately after our `handle_goodbye` returns
    // races those trailing bytes.
    //
    // The structural fix mirrors upstream's
    // `noop_io_until_death()` semantics for the sender side: keep reading
    // from the peer until it sends FIN (EOF). The peer FINs once its own
    // `exit_cleanup` runs, which only happens after it has flushed its
    // goodbye. Bounded by a generous timeout (5 seconds) so a wedged
    // peer cannot block the daemon thread indefinitely.
    //
    // Sequence:
    //   1. SO_LINGER(5s) - kernel blocks close() until TX data is ACKed
    //      or the linger window expires, so the final goodbye bytes our
    //      engine wrote reach the peer even after we drop the socket.
    //   2. Drain read until EOF - waits for the peer to finish its own
    //      goodbye and FIN. We do NOT call `shutdown(Write)` first;
    //      sending FIN early would tell the peer "I'm done" before the
    //      peer has written its trailing goodbye (the oc<->upstream
    //      download case where the receiver still sends MSG_STATS + a
    //      final NDX_DONE after our engine's handle_goodbye returns).
    //   3. shutdown(SHUT_WR) - half-close the write side now the protocol
    //      is complete, so the peer observes our FIN and stops reading.
    //   4. Drain read until EOF AGAIN - once we have FINed, wait for the
    //      peer to observe it and close, draining any last bytes so the
    //      final close() finds an EMPTY receive buffer. A close() with
    //      unread bytes queued is an abortive close: the kernel discards
    //      the data and sends a RST instead of a FIN, which the peer
    //      reports as "Connection reset by peer (os error 104)" (exit 23)
    //      even though the transfer completed. Steps 2 and 4 bracket the
    //      half-close so neither an early FIN (step 2 first) nor a slow
    //      peer that has not yet FINed by step 2's timeout (step 4 catches
    //      it after the half-close prompts its close) can leave unread
    //      bytes at the final close.
    //   5. close() - the linger window guarantees in-flight TX bytes are
    //      delivered before the close completes.
    //
    // Every drain is bounded by a read timeout so a wedged peer can never
    // pin the connection thread (never an unbounded blocking read).
    //
    // upstream: io.c:1145-1164 noop_io_until_death() loops on read_buf() until
    // the peer sends FIN; cleanup.c:286 then calls close_all(). Our
    // sequence collapses that pattern to fit the threaded daemon model.
    //
    // For stdio streams (remote-shell daemon mode), TCP shutdown is not
    // applicable - the pipe/fd closes naturally when dropped.

    // upstream: a failing daemon receiver closes without the drain. Its
    // generator reads only the receiver child's pipe (main.c:1248-1255), so
    // noop_io_until_death() (io.c:1145-1164) never consumes the client's
    // socket data; cleanup.c:283-286 sleeps 100 ms and close_all() closes the
    // socket with that data unread, which the client sees as a reset.
    // Bytes the drain thread read but the transfer never consumed are that
    // same unread data, so a zero linger gives the close the reset the kernel
    // gives a socket closed with data still queued.
    let abortive_close = role == ServerRole::Receiver && outcome.is_err();
    if abortive_close {
        std::thread::sleep(Duration::from_millis(100));
        if drain_holds_unread && let Some(tcp) = ctx.reader.get_mut().tcp_stream() {
            let _ = socket2::SockRef::from(tcp).set_linger(Some(Duration::ZERO));
        }
    }

    if supports_tcp_shutdown && !abortive_close {
        let stream = ctx.reader.get_mut();

        // SO_LINGER ensures the final goodbye TX bytes the engine wrote
        // are delivered before the kernel reclaims the socket. The 5s
        // window matches upstream's expected goodbye round-trip latency.
        // Catastrophic-failure fallback: even if the UTS-V3.A
        // `shutdown_send_side` barrier below cannot be reached (e.g. the
        // TcpStream accessor is unavailable on a non-socket path),
        // SO_LINGER still bounds the kernel-level drain.
        if let Some(tcp) = stream.tcp_stream() {
            let sock = socket2::SockRef::from(tcp);
            let _ = sock.set_linger(Some(Duration::from_secs(5)));
        }

        // Pre-shutdown drain: read the peer's trailing bytes until FIN (EOF).
        // We do NOT shutdown(Write) first: that would tell the peer "I'm done"
        // before it has written its trailing MSG_STATS / NDX_DONE, which the
        // peer (an upstream receiver in the oc<->upstream download case)
        // abandons on receipt of FIN. Mirrors upstream's
        // `noop_io_until_death()`: read until the peer FINs on its own
        // `exit_cleanup`. Bounded by a read timeout so a wedged peer cannot pin
        // the daemon thread; the window is generous for any goodbye exchange.
        drain_until_peer_eof(stream, GOODBYE_DRAIN_TIMEOUT);

        // UTS-V3.A explicit drain barrier (kernel-level half-close).
        // Once the peer has FINed (read-drain returned EOF/timeout) and
        // the generator orchestrator has already flushed every user-space
        // byte via `ServerWriter::flush_all_pending`, an explicit
        // `shutdown(SHUT_WR)` is safe and observable: it confirms the
        // half-close with a bounded SO_LINGER drain. Errors that mean
        // "peer already closed" are tolerated; any other shutdown error
        // is logged so the operator sees the failure rather than relying
        // on the implicit Drop-time close. The companion SO_LINGER set
        // above is the catastrophic-failure fallback.
        //
        // upstream: cleanup.c:_exit_cleanup() -> close_all() (cleanup.c:286) emits the
        // kernel FIN as the process exits; the threaded daemon collapses
        // that pattern into the explicit shutdown here.
        if let Some(tcp) = stream.tcp_stream()
            && let Err(err) = core::server::writer::shutdown_send_side(tcp, Duration::from_secs(5))
            && let Some(log) = ctx.log_sink
        {
            let text = format!("daemon-sender drain-barrier shutdown failed: {err}");
            let message = rsync_warning!(text).with_role(Role::Daemon);
            log_message(log, &message);
        }
        // A QUIC relay half-closes the same way; the front process turns it
        // into a QUIC FIN.
        #[cfg(all(unix, feature = "quic"))]
        if stream.quic_relay_stream().is_some() {
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }

        // Post-shutdown drain: now that our FIN is on the wire, wait for the
        // peer to observe it and close, consuming any last bytes so the final
        // close() below finds an EMPTY receive buffer and emits a clean FIN
        // rather than an abortive RST. This catches the slow-peer case where
        // the pre-shutdown drain timed out before the peer had FINed: the
        // half-close prompts the peer to finish reading and close, and this
        // drain reaps its FIN. Bounded by the same read timeout so it can never
        // hang. See `graceful_close.rs` for the abortive-close rationale.
        drain_until_peer_eof(stream, GOODBYE_DRAIN_TIMEOUT);
    }

    // Drop transfer-engine stream clones after the drain completes.
    // These cloned TcpStream handles share the same kernel socket as the
    // DaemonStream; keeping them alive during the drain preserves the fd
    // refcount that was present during the transfer. Dropping now lets
    // the kernel queue FIN + close once the SO_LINGER window completes
    // delivery of any in-flight TX bytes.
    drop(streams);

    // upstream: clientserver.c:1015-1028 - the post-xfer parent runs the hook
    // once the transfer child has exited, whatever its outcome.
    if let Some(command) = ctx.post_xfer_command.as_deref() {
        run_post_xfer_exec(command, &xfer_ctx, exit_status, ctx.log_sink);
    }

    // FSM: Transferring -> Closing - transfer and post-xfer hooks complete.
    ctx.conn_state = ctx.conn_state.close();

    Ok(())
}

/// Rebuild a module definition as the chrooted process sees it.
///
/// The path becomes the post-chroot inner directory: `/` unless the configured
/// path carried a `/./` marker, in which case it is the normalized remainder
/// after it. upstream: clientserver.c:937-954 - `module_dir` after the split.
///
/// Any decision that reads the *pre-chroot* path must be resolved here, before
/// the rewrite consumes its input. `munge symlinks` is such a decision: upstream
/// captures `module_dirlen` while normalising the configured path
/// (clientserver.c:937-963), rewrites `module_chdir` only afterwards (:1096),
/// and defaults munging from the captured length (:1110-1111,
/// `munge_symlinks = !use_chroot || module_dirlen`). oc re-derives that quantity
/// textually from the `/./` marker, so evaluating it after the rewrite reports
/// "no inside-chroot split" for every partial-chroot module - turning munging
/// off exactly where upstream turns it on.
/// The refusal a read-only module gives a client that asked the sender to
/// remove its sources, or `None` when the client asked for no removal.
///
/// Only the option region before the standalone `.` is read, and the last
/// spelling given decides the text, as it decides `remove_source_files`.
///
/// upstream: options.c:785-786 - `--remove-sent-files` stores 2 and
/// `--remove-source-files` stores 1; main.c:1026 names the option by that
/// value.
fn source_removal_refusal(client_args: &[String]) -> Option<&'static str> {
    client_args
        .iter()
        .take_while(|arg| arg.as_str() != ".")
        .filter_map(|arg| match arg.as_str() {
            "--remove-source-files" => Some(REMOVE_SOURCE_READ_ONLY_PAYLOAD),
            "--remove-sent-files" => Some(REMOVE_SENT_READ_ONLY_PAYLOAD),
            _ => None,
        })
        .last()
}

fn chroot_adjusted_definition(
    definition: &ModuleDefinition,
    inner_module_path: Option<&Path>,
) -> ModuleDefinition {
    let mut adjusted = definition.clone();
    adjusted.munge_symlinks = Some(definition.effective_munge_symlinks());
    adjusted.pinned_sanitize_paths = Some(definition.sanitize_paths());
    adjusted.path = inner_module_path.map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
    adjusted
}

#[cfg(test)]
mod source_removal_refusal_tests {
    use super::{
        REMOVE_SENT_READ_ONLY_PAYLOAD, REMOVE_SOURCE_READ_ONLY_PAYLOAD, source_removal_refusal,
    };

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// A read-only module must stop a pulling client from removing the files
    /// it serves, and tell it which option it refused. Either spelling asks
    /// for removal; a file operand that merely looks like the option, after
    /// the `.` separator, asks for nothing.
    ///
    /// upstream: main.c:1023-1028 - `remove_source_files == 1 ? "source" :
    /// "sent"`; options.c:785-786 - the last spelling given sets the value.
    #[test]
    fn names_the_spelling_the_client_asked_for() {
        let cases: [(&[&str], Option<&str>); 6] = [
            (&["--server", "--sender", "-r", ".", "m/"], None),
            (
                &["--server", "--sender", "--remove-source-files", ".", "m/"],
                Some(REMOVE_SOURCE_READ_ONLY_PAYLOAD),
            ),
            (
                &["--server", "--sender", "--remove-sent-files", ".", "m/"],
                Some(REMOVE_SENT_READ_ONLY_PAYLOAD),
            ),
            (
                &[
                    "--server",
                    "--sender",
                    "--remove-source-files",
                    "--remove-sent-files",
                    ".",
                    "m/",
                ],
                Some(REMOVE_SENT_READ_ONLY_PAYLOAD),
            ),
            (
                &[
                    "--server",
                    "--sender",
                    "--remove-sent-files",
                    "--remove-source-files",
                    ".",
                    "m/",
                ],
                Some(REMOVE_SOURCE_READ_ONLY_PAYLOAD),
            ),
            (
                &["--server", "--sender", "-r", ".", "--remove-source-files"],
                None,
            ),
        ];
        for (list, expected) in cases {
            assert_eq!(source_removal_refusal(&args(list)), expected, "{list:?}");
        }
    }
}

#[cfg(test)]
mod chroot_adjusted_definition_tests {
    use super::{ModuleDefinition, chroot_adjusted_definition};
    use std::path::{Path, PathBuf};

    /// Build a chrooted module at `path`, leaving `munge symlinks` unset so the
    /// auto default is what the assertions observe.
    fn chrooted_module(path: &str) -> ModuleDefinition {
        ModuleDefinition {
            name: "m".to_owned(),
            path: PathBuf::from(path),
            use_chroot: true,
            munge_symlinks: None,
            ..ModuleDefinition::default()
        }
    }

    /// A module served at its own root chroots to `/`, so `module_dirlen`
    /// collapses to 0 and munging defaults OFF.
    ///
    /// upstream: clientserver.c:951-963 then :1110-1111.
    #[test]
    fn whole_module_chroot_keeps_munging_off() {
        let adjusted = chroot_adjusted_definition(&chrooted_module("/srv/mod"), None);

        assert_eq!(adjusted.path, Path::new("/"));
        assert!(!adjusted.effective_munge_symlinks());
    }

    /// A `/./` module still exposes a sanitized inner path, so `module_dirlen`
    /// is non-zero and munging defaults ON - and it must stay ON after the
    /// rewrite has consumed the marker that says so.
    ///
    /// This is the pin: reading the default off the rewritten `/sub` path finds
    /// no marker and answers OFF, which is the defect.
    ///
    /// upstream: clientserver.c:943-947 then :1110-1111.
    #[test]
    fn inside_chroot_split_keeps_munging_on_after_the_rewrite() {
        let adjusted = chroot_adjusted_definition(
            &chrooted_module("/srv/base/./sub"),
            Some(Path::new("/sub")),
        );

        assert_eq!(adjusted.path, Path::new("/sub"));
        assert!(adjusted.effective_munge_symlinks());
    }

    /// WHY: `sanitize_paths` is decided by the configured path, which the
    /// rewrite replaces. A module chrooted to its root keeps it off; a `/./`
    /// module keeps it on after the rewritten `/sub` no longer carries the
    /// marker (clientserver.c:943-956 then :1107-1108).
    #[test]
    fn sanitize_paths_is_pinned_from_the_configured_path() {
        let whole = chroot_adjusted_definition(&chrooted_module("/srv/mod"), None);
        assert!(!whole.sanitize_paths());

        let split = chroot_adjusted_definition(
            &chrooted_module("/srv/base/./sub"),
            Some(Path::new("/sub")),
        );
        assert!(split.sanitize_paths());
    }

    /// An explicit directive is not a default, so the rewrite must not disturb
    /// it in either direction.
    #[test]
    fn an_explicit_directive_survives_the_rewrite() {
        for explicit in [false, true] {
            let mut definition = chrooted_module("/srv/base/./sub");
            definition.munge_symlinks = Some(explicit);

            let adjusted = chroot_adjusted_definition(&definition, Some(Path::new("/sub")));

            assert_eq!(adjusted.effective_munge_symlinks(), explicit);
        }
    }
}
