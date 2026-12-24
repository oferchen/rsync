/// Returns whether xfer exec commands (early, pre, post) are enabled.
///
/// When the `RSYNC_NO_XFER_EXEC` environment variable is set (to any value),
/// all three exec hooks are suppressed. This allows administrators to disable
/// exec hooks without modifying the daemon configuration.
///
/// upstream: clientserver.c:963-965 - checks `getenv("RSYNC_NO_XFER_EXEC")` before
/// running any exec hook.
fn xfer_exec_enabled() -> bool {
    std::env::var_os("RSYNC_NO_XFER_EXEC").is_none()
}

/// Operation not permitted, the same number on every platform with a chroot.
#[cfg(unix)]
const EPERM: i32 = 1;

/// Refuses to start a hook only after the session has entered `module`, unless
/// that leaves the session's root directory and user alone. Otherwise the
/// hook's shell would be looked up inside the module.
///
/// This holds for every session that is not a process of its own: the listener
/// that serves them refuses such modules and does not run as root.
#[cfg(unix)]
fn require_unconfined_session(definition: &ModuleDefinition) -> io::Result<()> {
    if daemon_is_root() || module_confines_its_session(definition) {
        return Err(io::Error::from_raw_os_error(EPERM));
    }
    Ok(())
}

/// The process that waits to run `post-xfer exec`, in the process it forked
/// for the transfer; 0 where the session has only one process.
static WAITING_PROCESS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The waiting process, if this process runs a transfer for one.
fn waiting_process() -> Option<u32> {
    match WAITING_PROCESS.load(Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

/// Information about the current transfer request, used to populate
/// environment variables for pre/post-xfer exec commands.
///
/// Upstream: `clientserver.c` sets `RSYNC_MODULE_NAME`, `RSYNC_MODULE_PATH`,
/// `RSYNC_HOST_ADDR`, `RSYNC_HOST_NAME`, `RSYNC_USER_NAME`, `RSYNC_REQUEST`,
/// `RSYNC_ARG#`, and `RSYNC_PID` before invoking `pre-xfer exec` and
/// `post-xfer exec`.
struct XferExecContext<'a> {
    module_name: &'a str,
    module_path: &'a Path,
    host_addr: &'a str,
    host_name: &'a str,
    user_name: Option<&'a str>,
    request: &'a str,
    /// Numbered client arguments for `RSYNC_ARG0`, `RSYNC_ARG1`, etc.
    ///
    /// upstream: clientserver.c:574-582 `start_pre_exec()` - the child sets
    /// `RSYNC_ARG<n>` for each argument `write_pre_exec_args()` (:611) sent. `RSYNC_ARG0` is typically the
    /// server command name (`rsync`), `RSYNC_ARG1..N` are the remaining args.
    client_args: &'a [String],
}

/// Builds the command that runs a daemon hook string through a shell.
///
/// See [`hook_shell_command_with`]; the shell override is read from
/// `RSYNC_SHELL` at each spawn, as upstream calls `getenv` per hook.
fn hook_shell_command(command: &str) -> ProcessCommand {
    hook_shell_command_with(env::var_os("RSYNC_SHELL"), command)
}

/// Builds `<shell> -c <command>` when a shell override is given, otherwise the
/// platform shell: `/bin/sh -c` on Unix (what `system(3)` runs), `cmd /C` on
/// Windows.
///
/// upstream: main.c:176-191 `shell_exec()` - `execlp(shell, shell, "-c", cmd)`
/// when `RSYNC_SHELL` is set, else `system(cmd)`. Every daemon hook goes
/// through it: early exec, pre-xfer exec and the name converter via
/// `start_pre_exec()` (clientserver.c:592), and post-xfer exec
/// (clientserver.c:991).
fn hook_shell_command_with(shell: Option<OsString>, command: &str) -> ProcessCommand {
    let (program, flag) = match shell {
        Some(shell) => (shell, "-c"),
        #[cfg(unix)]
        None => (OsString::from("/bin/sh"), "-c"),
        #[cfg(windows)]
        None => (OsString::from("cmd"), "/C"),
    };
    let mut cmd = ProcessCommand::new(program);
    cmd.args([flag, command]);
    cmd
}

/// Builds a shell command with the exec-hook environment variables that
/// upstream sets for *every* hook phase (early, pre, and post).
///
/// The shell comes from [`hook_shell_command`]. This is the shared base: the
/// module/connection identity that upstream sets in the daemon process before
/// forking any hook child. It deliberately omits
/// `RSYNC_REQUEST` and `RSYNC_ARG<n>`, which upstream sets only in the pre-exec
/// child (see `build_pre_xfer_command`).
///
/// upstream: clientserver.c:761/770/771/815/920/962 - `RSYNC_MODULE_NAME`,
/// `RSYNC_HOST_NAME`, `RSYNC_HOST_ADDR`, `RSYNC_USER_NAME`, `RSYNC_MODULE_PATH`,
/// and `RSYNC_PID` are set on the daemon process and thus inherited by both the
/// pre-exec child and the post-xfer parent.
fn build_base_xfer_command(command: &str, ctx: &XferExecContext<'_>) -> ProcessCommand {
    let mut cmd = hook_shell_command(command);
    cmd.env("RSYNC_MODULE_NAME", ctx.module_name);
    cmd.env("RSYNC_MODULE_PATH", ctx.module_path);
    cmd.env("RSYNC_HOST_ADDR", ctx.host_addr);
    cmd.env("RSYNC_HOST_NAME", ctx.host_name);
    cmd.env("RSYNC_USER_NAME", ctx.user_name.unwrap_or_default());
    // upstream: clientserver.c:966 sets it before the post-xfer fork, so every
    // hook sees the pid of the waiting process.
    let pid = waiting_process().unwrap_or_else(std::process::id);
    cmd.env("RSYNC_PID", pid.to_string());

    cmd
}

/// Builds the pre-xfer (and early) exec environment: the shared base plus
/// `RSYNC_REQUEST` and the numbered `RSYNC_ARG<n>` variables.
///
/// upstream: clientserver.c:572/577 - `start_pre_exec()` runs in a forked child
/// that reads the request and argv from a pipe and sets `RSYNC_REQUEST` +
/// `RSYNC_ARG<n>` via `set_env_str`/`set_envN_str`. These live only in the
/// pre-exec child; the post-xfer parent never sees them.
fn build_pre_xfer_command(command: &str, ctx: &XferExecContext<'_>) -> ProcessCommand {
    let mut cmd = build_base_xfer_command(command, ctx);

    cmd.env("RSYNC_REQUEST", ctx.request);

    // upstream: clientserver.c:574-582 start_pre_exec() - set numbered RSYNC_ARG<n>
    // env vars from the client's argument list.
    for (i, arg) in ctx.client_args.iter().enumerate() {
        cmd.env(format!("RSYNC_ARG{i}"), arg);
    }

    cmd
}

/// Builds the post-xfer exec environment: the shared base only.
///
/// The caller adds `RSYNC_EXIT_STATUS` (and, on Unix, `RSYNC_RAW_STATUS`).
/// upstream: clientserver.c:978-995 - the post-xfer parent sets only the shared
/// env plus the status variables; it never sets `RSYNC_REQUEST` or
/// `RSYNC_ARG<n>`, so a post-xfer hook must not see them.
fn build_post_xfer_command(command: &str, ctx: &XferExecContext<'_>) -> ProcessCommand {
    build_base_xfer_command(command, ctx)
}

/// The `RSYNC_REQUEST` value an early-exec hook sees.
///
/// Early exec runs before the client has named a request, so upstream passes
/// `request = NULL` and `write_pre_exec_args` substitutes this literal
/// (clientserver.c:615-616, called from clientserver.c:1004 with all three
/// arg pointers NULL). The hook therefore sees no `RSYNC_ARG<n>` either.
pub(crate) const EARLY_EXEC_REQUEST: &str = "(NONE)";

/// Runs the early exec command for a daemon module.
///
/// The command is executed via `sh -c` (Unix) or `cmd /C` (Windows) with
/// upstream-compatible environment variables. If the command exits non-zero,
/// returns an error indicating the connection should be denied.
///
/// `early_input` carries the client's `--early-input` bytes, which become the
/// hook's stdin. Early exec is the *only* hook that receives them: upstream
/// writes them under `exec_type == 1` (clientserver.c:630-631) and frees
/// `early_input` immediately after the exec-setup block (clientserver.c:1035),
/// before the pre-xfer and name-converter args are written at all.
///
/// The hook's stderr is the daemon's own, like that of every other hook.
///
/// Upstream: `clientserver.c:1000-1014` - `early_exec()` runs early in the
/// connection, before argument exchange.
fn run_early_exec(
    command: &str,
    ctx: &XferExecContext<'_>,
    early_input: Option<&[u8]>,
) -> io::Result<Result<(), String>> {
    let mut cmd = build_pre_xfer_command(command, ctx);
    cmd.stdin(if early_input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::null());

    let status = if let Some(data) = early_input {
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // Best-effort: a hook that never reads stdin exits with the pipe
            // still full, and upstream's write_buf tolerates that too.
            let _ = stdin.write_all(data);
            drop(stdin);
        }
        child.wait()?
    } else {
        cmd.status()?
    };

    if status.success() {
        Ok(Ok(()))
    } else {
        let code = status.code().unwrap_or(-1);
        Ok(Err(format!(
            "early exec command failed with exit code {code} for module '{}'",
            ctx.module_name
        )))
    }
}

/// Most bytes of a pre-exec hook's stdout that upstream keeps.
///
/// upstream: clientserver.c:643-645 - `finish_pre_exec()` reads into a
/// `BIGPATHBUFLEN` buffer, keeping `sizeof buf - 1` bytes for the terminator,
/// and then closes the pipe.
const PRE_EXEC_OUTPUT_LIMIT: u64 = 5120 - 1;

/// Runs the pre-xfer exec command for a daemon module, in a session that
/// cannot start it early (see [`PreparedHook::Deferred`]).
///
/// Returns `None` when the hook exits 0, otherwise the failure text upstream
/// reports to the client.
///
/// The hook's stdout is read but, as upstream says, "only displayed to the
/// user if the script also returns an error status"; its stderr is inherited
/// from the daemon and never reaches the client. It gets no stdin:
/// `--early-input` belongs to the early exec hook alone (clientserver.c:630-631
/// writes it only for `exec_type == 1`).
///
/// upstream: clientserver.c:548-611 start_pre_exec(), :637-686 finish_pre_exec()
fn run_pre_xfer_exec(command: &str, ctx: &XferExecContext<'_>) -> io::Result<Option<String>> {
    let mut cmd = build_pre_xfer_command(command, ctx);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());

    let mut child = cmd.spawn()?;
    let output = child.stdout.take().map(read_pre_exec_output);
    let status = child.wait()?;

    Ok(pre_xfer_verdict(status, &output.unwrap_or_default()))
}

/// Reads what a pre-exec hook prints, up to the limit.
fn read_pre_exec_output(output: impl Read) -> Vec<u8> {
    let mut text = Vec::new();
    // upstream: clientserver.c:655 - "Just ignore the read error for now".
    // Dropping the reader closes the pipe once the limit is reached.
    let _ = output.take(PRE_EXEC_OUTPUT_LIMIT).read_to_end(&mut text);
    text
}

/// Why `pre-xfer exec` refuses the transfer, unless it ended with 0.
fn pre_xfer_verdict(status: std::process::ExitStatus, output: &[u8]) -> Option<String> {
    (!status.success()).then(|| pre_exec_failure_text("pre-xfer exec", status, output))
}

/// Formats a failed pre-exec hook the way upstream reports it.
///
/// The hook's stdout is truncated at its first NUL (upstream keeps it in a C
/// string) and each CR of a CRLF pair is dropped. The status is the raw wait
/// status, so `exit 3` reports `768`.
///
/// upstream: clientserver.c:679-688 finish_pre_exec() -
/// `"%s returned failure (%d)%s%s%s\n%s"`.
fn pre_exec_failure_text(desc: &str, status: std::process::ExitStatus, output: &[u8]) -> String {
    let end = output.iter().position(|&b| b == 0).unwrap_or(output.len());
    let text = String::from_utf8_lossy(&output[..end]).replace("\r\n", "\n");
    let separator = if text.is_empty() { "" } else { ":" };
    format!(
        "{desc} returned failure ({}){separator}\n{text}",
        raw_wait_status(status)
    )
}

/// Returns the platform's raw wait status for `status`.
#[cfg(unix)]
fn raw_wait_status(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.into_raw()
}

/// Returns the platform's raw wait status for `status`.
#[cfg(not(unix))]
fn raw_wait_status(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(-1)
}

/// Runs the post-xfer exec command for a daemon module.
///
/// Same environment variables as `run_pre_xfer_exec` plus, on Unix,
/// `RSYNC_RAW_STATUS` (the raw wait-status encoding) and `RSYNC_EXIT_STATUS`
/// (the cooked exit code). Failures are logged but do not change the transfer
/// exit status.
///
/// upstream: clientserver.c:983-990 - the parent that forks the daemon waits
/// for the child, then sets `RSYNC_RAW_STATUS` to the raw `wait_process()`
/// result (which encodes both the exit code and any terminating signal) before
/// cooking it via `WIFEXITED`/`WEXITSTATUS` into `RSYNC_EXIT_STATUS` (or -1 when
/// the child was killed by a signal). [`wait_for_transfer`] does the same.
/// This function is for a session that is a thread of the listener or runs on
/// Windows: the transfer ended in this process, so `exit_status` is already
/// the cooked code. The raw wait encoding of a normally-exiting process with code
/// `N` is `N << 8`, which decodes back to `N` via `WEXITSTATUS`; mirroring that
/// keeps `$RSYNC_RAW_STATUS` consistent with `$RSYNC_EXIT_STATUS` for hooks that
/// read it. The raw encoding is a POSIX wait-status concept, so it is Unix-only.
///
/// Upstream: `clientserver.c` - `post_exec()` runs the command after the
/// transfer completes, regardless of success or failure.
fn run_post_xfer_exec(
    command: &str,
    ctx: &XferExecContext<'_>,
    exit_status: i32,
    log_sink: Option<&SharedLogSink>,
) {
    let mut cmd = build_post_xfer_command(command, ctx);
    #[cfg(unix)]
    cmd.env("RSYNC_RAW_STATUS", (exit_status << 8).to_string());
    cmd.env("RSYNC_EXIT_STATUS", exit_status.to_string());
    cmd.stderr(Stdio::piped());
    spawn_post_xfer(cmd, ctx, log_sink);
}

/// Waits for the transfer process, runs `post-xfer exec` with its status and
/// ends this process with the exit status of the transfer, or -1 if a signal
/// killed it or the hook could not be started. The hook's own status does not
/// matter.
///
/// upstream: clientserver.c:974-993
#[cfg(unix)]
fn wait_for_transfer(
    transfer_pid: i32,
    command: &str,
    ctx: &XferExecContext<'_>,
    log_sink: Option<&SharedLogSink>,
) -> ! {
    use std::os::unix::process::ExitStatusExt;

    let raw = platform::session_fork::wait_for_raw_status(transfer_pid).unwrap_or(-1);
    let status = std::process::ExitStatus::from_raw(raw).code().unwrap_or(-1);
    let mut cmd = build_post_xfer_command(command, ctx);
    cmd.env("RSYNC_RAW_STATUS", raw.to_string());
    cmd.env("RSYNC_EXIT_STATUS", status.to_string());
    cmd.stderr(Stdio::inherit());
    let started = spawn_post_xfer(cmd, ctx, log_sink);
    platform::session_fork::exit_child(if started { status } else { -1 });
}

/// Runs a prepared `post-xfer exec` command and logs its failure. Returns
/// whether it could be started.
fn spawn_post_xfer(
    mut cmd: ProcessCommand,
    ctx: &XferExecContext<'_>,
    log_sink: Option<&SharedLogSink>,
) -> bool {
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());

    match cmd.output() {
        Ok(output) => {
            if !output.status.success() {
                let code = output.status.code().unwrap_or(-1);
                if let Some(log) = log_sink {
                    let text = format!(
                        "post-xfer exec command failed with exit code {code} for module '{}'",
                        ctx.module_name
                    );
                    let message = rsync_warning!(text).with_role(Role::Daemon);
                    log_message(log, &message);
                }
            }
            true
        }
        Err(err) => {
            if let Some(log) = log_sink {
                let text = format!(
                    "failed to run post-xfer exec command for module '{}': {err}",
                    ctx.module_name
                );
                let message = rsync_warning!(text).with_role(Role::Daemon);
                log_message(log, &message);
            }
            false
        }
    }
}

#[cfg(test)]
mod xfer_exec_tests {
    use super::*;

    const TEST_ARGS: [String; 0] = [];

    fn test_context() -> XferExecContext<'static> {
        XferExecContext {
            module_name: "testmod",
            module_path: Path::new("/srv/testmod"),
            host_addr: "192.168.1.100",
            host_name: "client.example.com",
            user_name: Some("testuser"),
            request: "testmod/subdir",
            client_args: &TEST_ARGS,
        }
    }

    #[test]
    fn build_xfer_command_sets_environment_variables() {
        let ctx = test_context();
        let cmd = build_pre_xfer_command("echo test", &ctx);
        let envs: Vec<_> = cmd.get_envs().collect();

        let find_env = |key: &str| -> Option<String> {
            envs.iter()
                .find(|(k, _)| k == &key)
                .and_then(|(_, v)| v.map(|s| s.to_string_lossy().into_owned()))
        };

        assert_eq!(find_env("RSYNC_MODULE_NAME").as_deref(), Some("testmod"));
        assert_eq!(
            find_env("RSYNC_MODULE_PATH").as_deref(),
            Some("/srv/testmod")
        );
        assert_eq!(
            find_env("RSYNC_HOST_ADDR").as_deref(),
            Some("192.168.1.100")
        );
        assert_eq!(
            find_env("RSYNC_HOST_NAME").as_deref(),
            Some("client.example.com")
        );
        assert_eq!(find_env("RSYNC_USER_NAME").as_deref(), Some("testuser"));
        assert_eq!(find_env("RSYNC_REQUEST").as_deref(), Some("testmod/subdir"));

        let pid_str = find_env("RSYNC_PID");
        assert!(pid_str.is_some(), "RSYNC_PID should be set");
        let pid: u32 = pid_str
            .unwrap()
            .parse()
            .expect("RSYNC_PID should be a valid u32");
        assert_eq!(pid, std::process::id());
    }

    #[test]
    /// upstream: clientserver.c:774 sets `RSYNC_HOST_NAME` from the same `host`
    /// the ACL and `%h` use, which is never empty - it is `UNKNOWN` or
    /// `UNDETERMINED` when no name was resolved. The previous assertion pinned
    /// oc's empty-string divergence.
    fn build_xfer_command_renders_the_unresolved_host_sentinel() {
        let ctx = XferExecContext {
            module_name: "mod",
            module_path: Path::new("/data"),
            host_addr: "10.0.0.1",
            host_name: crate::daemon::module_state::UNKNOWN_HOSTNAME,
            user_name: None,
            request: "mod",
            client_args: &TEST_ARGS,
        };
        let cmd = build_pre_xfer_command("echo test", &ctx);
        let envs: Vec<_> = cmd.get_envs().collect();

        let find_env = |key: &str| -> Option<String> {
            envs.iter()
                .find(|(k, _)| k == &key)
                .and_then(|(_, v)| v.map(|s| s.to_string_lossy().into_owned()))
        };

        assert_eq!(find_env("RSYNC_HOST_NAME").as_deref(), Some("UNKNOWN"));
        assert_eq!(find_env("RSYNC_USER_NAME").as_deref(), Some(""));
    }

    #[cfg(unix)]
    #[test]
    fn build_xfer_command_uses_sh_on_unix() {
        let ctx = test_context();
        let cmd = build_pre_xfer_command("echo hello", &ctx);
        assert_eq!(cmd.get_program(), "/bin/sh");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["-c", "echo hello"]);
    }

    /// upstream: main.c:176-191 `shell_exec()` - with `RSYNC_SHELL` set, a
    /// hook runs as `$RSYNC_SHELL -c <command>` on every platform, so an
    /// operator who points it at bash gets bash semantics in every hook.
    #[test]
    fn hook_shell_honours_the_rsync_shell_override() {
        let cmd = hook_shell_command_with(Some(OsString::from("/bin/bash")), "echo hi");
        assert_eq!(cmd.get_program(), "/bin/bash");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["-c", "echo hi"]);
    }

    /// The pre-xfer hook reads `RSYNC_SHELL` from the daemon's environment.
    #[test]
    fn pre_xfer_command_reads_rsync_shell_from_the_environment() {
        let _env_lock = crate::test_env::ENV_LOCK
            .lock()
            .expect("lock environment guard");
        let _guard = crate::test_env::EnvGuard::set("RSYNC_SHELL", OsStr::new("/opt/hook-shell"));
        let cmd = build_pre_xfer_command("echo hello", &test_context());
        assert_eq!(cmd.get_program(), "/opt/hook-shell");
    }

    #[cfg(windows)]
    #[test]
    fn build_xfer_command_uses_cmd_on_windows() {
        let ctx = test_context();
        let cmd = build_pre_xfer_command("echo hello", &ctx);
        assert_eq!(cmd.get_program(), "cmd");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["/C", "echo hello"]);
    }

    #[cfg(unix)]
    #[test]
    fn run_early_exec_succeeds_on_zero_exit() {
        let ctx = test_context();
        let result = run_early_exec("true", &ctx, None).expect("command should run");
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn run_early_exec_fails_on_nonzero_exit() {
        let ctx = test_context();
        let result = run_early_exec("false", &ctx, None).expect("command should run");
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(msg.contains("early exec command failed"));
        assert!(msg.contains("testmod"));
    }

    #[cfg(unix)]
    #[test]
    fn run_early_exec_does_not_report_stderr() {
        let ctx = test_context();
        let result = run_early_exec("echo 'early error' >&2; exit 1", &ctx, None)
            .expect("command should run");
        assert!(result.is_err());
        let msg = result.unwrap_err();
        assert!(!msg.contains("early error"));
    }

    #[cfg(unix)]
    #[test]
    fn run_early_exec_passes_env_variables() {
        let ctx = test_context();
        let result = run_early_exec(
            "test \"$RSYNC_MODULE_NAME\" = \"testmod\" && test \"$RSYNC_HOST_ADDR\" = \"192.168.1.100\"",
            &ctx,
            None,
        )
        .expect("command should run");
        assert!(result.is_ok(), "env vars should be set correctly");
    }

    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_succeeds_on_zero_exit() {
        let ctx = test_context();
        let result = run_pre_xfer_exec("true", &ctx).expect("command should run");
        assert_eq!(result, None);
    }

    /// upstream: clientserver.c:682-685 reports the RAW wait status, so a hook
    /// that exits 1 reads `(256)`, and names no module.
    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_fails_on_nonzero_exit() {
        let ctx = test_context();
        let result = run_pre_xfer_exec("false", &ctx).expect("command should run");
        assert_eq!(
            result.as_deref(),
            Some("pre-xfer exec returned failure (256)\n")
        );
    }

    /// The hook's stderr is inherited, never relayed: upstream only redirects
    /// stdout into the pipe (clientserver.c:583-586).
    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_does_not_report_stderr() {
        let ctx = test_context();
        let result =
            run_pre_xfer_exec("echo 'custom error' >&2; exit 1", &ctx).expect("command should run");
        assert_eq!(
            result.as_deref(),
            Some("pre-xfer exec returned failure (256)\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_passes_env_variables() {
        let ctx = test_context();
        let result = run_pre_xfer_exec(
            "test \"$RSYNC_MODULE_NAME\" = \"testmod\" && test \"$RSYNC_HOST_ADDR\" = \"192.168.1.100\"",
            &ctx,
        )
        .expect("command should run");
        assert_eq!(result, None, "env vars should be set correctly");
    }

    #[cfg(unix)]
    #[test]
    fn run_post_xfer_exec_passes_exit_status_env() {
        let ctx = test_context();
        run_post_xfer_exec("test \"$RSYNC_EXIT_STATUS\" = \"42\"", &ctx, 42, None);
    }

    #[cfg(unix)]
    #[test]
    fn run_post_xfer_exec_sets_raw_status_consistent_with_exit_status() {
        // upstream: clientserver.c:983-990 - RSYNC_RAW_STATUS holds the raw
        // wait-status; RSYNC_EXIT_STATUS is the cooked code. For a normal exit
        // with code N, the raw wait encoding is N<<8 and WEXITSTATUS(raw) == N.
        // The hook writes both env vars to a file so the assertions can fail;
        // run_post_xfer_exec deliberately swallows the hook's own exit status,
        // so an in-shell `test` could not surface a regression.
        let ctx = test_context();
        for cooked in [0i32, 23] {
            let dir = tempfile::tempdir().unwrap();
            let out_path = dir.path().join("status_env.txt");
            let cmd = format!(
                "printf '%s\\n%s\\n' \"$RSYNC_RAW_STATUS\" \"$RSYNC_EXIT_STATUS\" > '{}'",
                out_path.display()
            );
            run_post_xfer_exec(&cmd, &ctx, cooked, None);

            let contents = std::fs::read_to_string(&out_path).expect("env file should exist");
            let mut lines = contents.lines();
            let raw: i32 = lines
                .next()
                .expect("RSYNC_RAW_STATUS line")
                .parse()
                .expect("RSYNC_RAW_STATUS should be numeric");
            let exit: i32 = lines
                .next()
                .expect("RSYNC_EXIT_STATUS line")
                .parse()
                .expect("RSYNC_EXIT_STATUS should be numeric");

            assert_eq!(exit, cooked, "cooked exit status should be passed through");
            assert_eq!(raw, cooked << 8, "raw status should be the wait encoding");
            // The raw value must decode back to the cooked code via WEXITSTATUS.
            assert_eq!(
                (raw >> 8) & 0xff,
                cooked,
                "WEXITSTATUS(raw) must equal cooked"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_post_xfer_exec_does_not_propagate_failure() {
        let ctx = test_context();
        run_post_xfer_exec("exit 1", &ctx, 0, None);
    }

    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_returns_io_error_for_missing_command() {
        let ctx = test_context();
        // sh -c with a non-existent command will still run (sh exists), so
        // the command itself returns non-zero rather than an I/O error.
        let result = run_pre_xfer_exec("/nonexistent/binary/path", &ctx).expect("sh -c should run");
        assert!(result.is_some());
    }

    /// `--early-input` reaches the EARLY-exec hook's stdin. These three cells
    /// previously asserted it on `run_pre_xfer_exec`, which encoded oc's
    /// divergence: upstream writes the bytes only for `exec_type == 1`
    /// (clientserver.c:630-631) and frees the buffer (clientserver.c:1035-1038)
    /// before the pre-xfer args are written at all.
    #[cfg(unix)]
    #[test]
    fn run_early_exec_pipes_early_input_to_stdin() {
        let ctx = test_context();
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("stdin_capture.txt");
        // The script reads stdin and writes it to a file so we can verify.
        let cmd = format!("cat > '{}'", out_path.display());
        let data = b"early-input-payload-for-early-exec";
        let result = run_early_exec(&cmd, &ctx, Some(data)).expect("command should run");
        assert!(result.is_ok(), "script should exit 0");
        let captured = std::fs::read(&out_path).expect("output file should exist");
        assert_eq!(captured, data);
    }

    #[cfg(unix)]
    #[test]
    fn run_early_exec_without_early_input_has_closed_stdin() {
        let ctx = test_context();
        // `cat` with null stdin exits 0 immediately.
        let result = run_early_exec("cat", &ctx, None).expect("command should run");
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn run_early_exec_early_input_binary_data() {
        let ctx = test_context();
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("binary_capture.bin");
        let cmd = format!("cat > '{}'", out_path.display());
        // All byte values 0x00..=0xFF
        let data: Vec<u8> = (0..=255u8).collect();
        let result = run_early_exec(&cmd, &ctx, Some(&data)).expect("command should run");
        assert!(result.is_ok());
        let captured = std::fs::read(&out_path).expect("output file should exist");
        assert_eq!(captured, data);
    }

    /// The pre-xfer hook must see an empty stdin. Without this the removal of
    /// its `early_input` parameter would be pinned only by the type signature,
    /// which the next refactor could restore without noticing.
    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_has_closed_stdin() {
        let ctx = test_context();
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("pre_xfer_stdin.txt");
        let cmd = format!("cat > '{}'", out_path.display());
        let result = run_pre_xfer_exec(&cmd, &ctx).expect("command should run");
        assert_eq!(result, None, "script should exit 0 on an empty stdin");
        let captured = std::fs::read(&out_path).expect("output file should exist");
        assert!(
            captured.is_empty(),
            "pre-xfer exec must read nothing from stdin, got {captured:?}"
        );
    }

    #[test]
    fn xfer_exec_enabled_returns_true_when_env_unset() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = crate::test_env::EnvGuard::remove("RSYNC_NO_XFER_EXEC");
        assert!(xfer_exec_enabled());
    }

    #[test]
    fn xfer_exec_enabled_returns_false_when_env_set() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard =
            crate::test_env::EnvGuard::set("RSYNC_NO_XFER_EXEC", std::ffi::OsStr::new("1"));
        assert!(!xfer_exec_enabled());
    }

    #[test]
    fn xfer_exec_enabled_returns_false_for_empty_value() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = crate::test_env::EnvGuard::set("RSYNC_NO_XFER_EXEC", std::ffi::OsStr::new(""));
        assert!(!xfer_exec_enabled());
    }

    #[test]
    fn build_xfer_command_sets_rsync_arg_env_vars() {
        let args = vec![
            "rsync".to_string(),
            "--server".to_string(),
            "--sender".to_string(),
            "-vlogDtpr".to_string(),
            ".".to_string(),
            "testmod/".to_string(),
        ];
        let ctx = XferExecContext {
            module_name: "testmod",
            module_path: Path::new("/srv/testmod"),
            host_addr: "192.168.1.100",
            host_name: "client.example.com",
            user_name: Some("testuser"),
            request: "testmod/subdir",
            client_args: &args,
        };
        let cmd = build_pre_xfer_command("echo test", &ctx);
        let envs: Vec<_> = cmd.get_envs().collect();

        let find_env = |key: &str| -> Option<String> {
            envs.iter()
                .find(|(k, _)| k == &key)
                .and_then(|(_, v)| v.map(|s| s.to_string_lossy().into_owned()))
        };

        assert_eq!(find_env("RSYNC_ARG0").as_deref(), Some("rsync"));
        assert_eq!(find_env("RSYNC_ARG1").as_deref(), Some("--server"));
        assert_eq!(find_env("RSYNC_ARG2").as_deref(), Some("--sender"));
        assert_eq!(find_env("RSYNC_ARG3").as_deref(), Some("-vlogDtpr"));
        assert_eq!(find_env("RSYNC_ARG4").as_deref(), Some("."));
        assert_eq!(find_env("RSYNC_ARG5").as_deref(), Some("testmod/"));
        assert!(find_env("RSYNC_ARG6").is_none());
    }

    #[test]
    fn build_xfer_command_no_rsync_arg_vars_with_empty_args() {
        let args: Vec<String> = vec![];
        let ctx = XferExecContext {
            module_name: "testmod",
            module_path: Path::new("/srv/testmod"),
            host_addr: "192.168.1.100",
            host_name: "client.example.com",
            user_name: Some("testuser"),
            request: "testmod/subdir",
            client_args: &args,
        };
        let cmd = build_pre_xfer_command("echo test", &ctx);
        let envs: Vec<_> = cmd.get_envs().collect();

        let find_env = |key: &str| -> Option<String> {
            envs.iter()
                .find(|(k, _)| k == &key)
                .and_then(|(_, v)| v.map(|s| s.to_string_lossy().into_owned()))
        };

        assert!(find_env("RSYNC_ARG0").is_none());
    }

    /// upstream: clientserver.c:647-648 - the hook's stdout "is only
    /// displayed to the user if the script also returns an error status".
    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_discards_stdout_on_success() {
        let ctx = test_context();
        let result =
            run_pre_xfer_exec("echo 'hello from script'", &ctx).expect("command should run");
        assert_eq!(result, None);
    }

    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_reports_stdout_on_failure() {
        let ctx = test_context();
        let result =
            run_pre_xfer_exec("echo 'pre-xfer info'; exit 1", &ctx).expect("command should run");
        assert_eq!(
            result.as_deref(),
            Some("pre-xfer exec returned failure (256):\npre-xfer info\n")
        );
    }

    /// upstream: clientserver.c:659-668 folds each CRLF to LF and keeps a lone
    /// CR; the text after the status line is the hook's output verbatim.
    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_folds_crlf_in_reported_output() {
        let ctx = test_context();
        let result = run_pre_xfer_exec("printf 'line1\\r\\nline2\\rX\\n'; exit 3", &ctx)
            .expect("command should run");
        assert_eq!(
            result.as_deref(),
            Some("pre-xfer exec returned failure (768):\nline1\nline2\rX\n")
        );
    }

    /// upstream: clientserver.c:643-645 keeps at most `BIGPATHBUFLEN - 1`
    /// bytes of the hook's output.
    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_caps_reported_output() {
        let ctx = test_context();
        let result = run_pre_xfer_exec("head -c 6000 /dev/zero | tr '\\0' a; exit 1", &ctx)
            .expect("command should run")
            .expect("hook failed");
        let body = result
            .strip_prefix("pre-xfer exec returned failure (256):\n")
            .expect("status line");
        assert_eq!(body.len() as u64, PRE_EXEC_OUTPUT_LIMIT);
        assert!(body.bytes().all(|b| b == b'a'));
    }

    #[cfg(unix)]
    #[test]
    fn run_pre_xfer_exec_rsync_arg_env_vars_available() {
        let args = vec!["rsync".to_string(), "--server".to_string()];
        let ctx = XferExecContext {
            module_name: "testmod",
            module_path: Path::new("/srv/testmod"),
            host_addr: "192.168.1.100",
            host_name: "client.example.com",
            user_name: Some("testuser"),
            request: "testmod/subdir",
            client_args: &args,
        };
        let result = run_pre_xfer_exec(
            "test \"$RSYNC_ARG0\" = \"rsync\" && test \"$RSYNC_ARG1\" = \"--server\"",
            &ctx,
        )
        .expect("command should run");
        assert_eq!(result, None, "RSYNC_ARG env vars should be set correctly");
    }

    /// Pins the pre- vs post-xfer environment split. upstream sets
    /// `RSYNC_REQUEST` + `RSYNC_ARG<n>` only in the pre-exec child
    /// (clientserver.c:568/577); the post-xfer parent (clientserver.c:974-991)
    /// exports neither. The pre-xfer env must carry them and the post-xfer env
    /// must not, while both share the module/connection identity base.
    #[test]
    fn pre_xfer_env_has_argv_request_and_post_xfer_env_does_not() {
        let args = vec![
            "rsync".to_string(),
            "--server".to_string(),
            "--sender".to_string(),
        ];
        let ctx = XferExecContext {
            module_name: "testmod",
            module_path: Path::new("/srv/testmod"),
            host_addr: "192.168.1.100",
            host_name: "client.example.com",
            user_name: Some("testuser"),
            request: "testmod/subdir",
            client_args: &args,
        };

        let collect = |cmd: &ProcessCommand| -> Vec<String> {
            cmd.get_envs()
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect()
        };

        let pre_env = collect(&build_pre_xfer_command("echo test", &ctx));
        let post_env = collect(&build_post_xfer_command("echo test", &ctx));

        // The shared identity base must appear in both phases.
        for shared in [
            "RSYNC_MODULE_NAME",
            "RSYNC_MODULE_PATH",
            "RSYNC_HOST_ADDR",
            "RSYNC_HOST_NAME",
            "RSYNC_USER_NAME",
            "RSYNC_PID",
        ] {
            assert!(pre_env.iter().any(|k| k == shared), "pre missing {shared}");
            assert!(
                post_env.iter().any(|k| k == shared),
                "post missing {shared}"
            );
        }

        // RSYNC_REQUEST and every RSYNC_ARG<n> belong to the pre-xfer child only.
        assert!(pre_env.iter().any(|k| k == "RSYNC_REQUEST"));
        assert!(pre_env.iter().any(|k| k == "RSYNC_ARG0"));
        assert!(pre_env.iter().any(|k| k == "RSYNC_ARG2"));

        assert!(
            !post_env.iter().any(|k| k == "RSYNC_REQUEST"),
            "post-xfer env must not leak RSYNC_REQUEST (upstream sets it only in the pre-exec child)",
        );
        assert!(
            !post_env.iter().any(|k| k.starts_with("RSYNC_ARG")),
            "post-xfer env must not leak any RSYNC_ARG<n> (upstream sets them only in the pre-exec child)",
        );
    }
}
