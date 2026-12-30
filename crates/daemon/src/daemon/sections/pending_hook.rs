/// Bytes that `start_pre_exec()` keeps of the request and of each argument.
///
/// upstream: clientserver.c:587 - a `BIGPATHBUFLEN` buffer, one byte of which
/// is the terminator.
#[cfg(unix)]
const PRE_EXEC_ARGUMENT_LIMIT: usize = 5120 - 1;

/// A `pre-xfer exec` or `name converter` command that has been expanded.
///
/// A client may write to the module, so a hook must never look for its shell
/// below the module's root. It is started before the session enters the module.
enum PreparedHook {
    /// Started, and waiting for the client's request.
    #[cfg(unix)]
    Waiting(PendingHook),
    /// To be started once the request is known. The session is a thread of the
    /// listener and stays unconfined, or runs on Windows, which has neither a
    /// chroot nor another user for a session.
    Deferred(String),
}

impl PreparedHook {
    /// Starts `command` if this session is a process of its own. Fails if it
    /// is not and would be confined before the hook could start.
    ///
    /// The new process closes the descriptors in `foreign`: the client's
    /// connection and the pipes of a hook that is already waiting. If it kept
    /// them, the client or that hook would not see the session end.
    fn prepare(
        command: String,
        module: &ModuleDefinition,
        ctx: &XferExecContext<'_>,
        foreign: &[i32],
    ) -> io::Result<Self> {
        #[cfg(unix)]
        if SESSION_PROCESS.load(Ordering::Relaxed) {
            let command = build_base_xfer_command(&command, ctx);
            return PendingHook::start(command, foreign).map(Self::Waiting);
        }
        #[cfg(unix)]
        require_unconfined_session(module)?;
        #[cfg(not(unix))]
        let _ = (module, ctx, foreign);
        Ok(Self::Deferred(command))
    }

    /// The session's ends of the hook's pipes.
    fn pipe_fds(&self) -> Vec<i32> {
        match self {
            #[cfg(unix)]
            Self::Waiting(hook) => {
                use std::os::fd::AsRawFd;

                vec![hook.sender.as_raw_fd(), hook.output.as_raw_fd()]
            }
            Self::Deferred(_) => Vec::new(),
        }
    }
}

/// The process of a hook that waits for the client's request and arguments.
///
/// It is forked before the session enters the chroot and changes its user, so
/// it keeps the daemon's root directory and identity. If it is dropped first,
/// the process sees the end of its input and exits without running the hook.
///
/// upstream: clientserver.c:582-645 `start_pre_exec()`
#[cfg(unix)]
struct PendingHook {
    // The pipes are dropped before the process is waited for.
    sender: io::PipeWriter,
    output: io::PipeReader,
    process: WaitingHookProcess,
}

/// The pid of a waiting hook, reaped on drop.
#[cfg(unix)]
struct WaitingHookProcess(i32);

#[cfg(unix)]
impl WaitingHookProcess {
    /// Waits for the process and returns its raw wait status.
    fn wait(self) -> io::Result<i32> {
        let pid = self.0;
        self.leave();
        platform::session_fork::wait_for_raw_status(pid)
    }

    /// Gives up the process without waiting for it.
    fn leave(self) {
        std::mem::forget(self);
    }
}

#[cfg(unix)]
impl Drop for WaitingHookProcess {
    fn drop(&mut self) {
        let _ = platform::session_fork::wait_for_child(self.0);
    }
}

#[cfg(unix)]
impl PendingHook {
    fn start(command: ProcessCommand, foreign: &[i32]) -> io::Result<Self> {
        debug_assert_single_threaded();
        let (input, sender) = io::pipe()?;
        let (output, answer) = io::pipe()?;
        match platform::session_fork::fork_session()? {
            platform::session_fork::ForkSide::Child => {
                drop((sender, output));
                platform::session_fork::close_inherited_listeners(foreign);
                let code = run_pending_hook(command, input, answer);
                platform::session_fork::exit_child(code);
            }
            platform::session_fork::ForkSide::Parent { child_pid } => Ok(Self {
                sender,
                output,
                process: WaitingHookProcess(child_pid),
            }),
        }
    }

    /// Sends the request and arguments, which starts the hook, and hands over
    /// its process and pipes.
    ///
    /// The waiting process reads everything itself, so a hook that ignores its
    /// input cannot block this. A write fails only if that process is gone,
    /// and then its status or the end of its output says so.
    ///
    /// upstream: clientserver.c:649-673 `write_pre_exec_args()`
    fn release(
        self,
        request: &HookRequest,
    ) -> (WaitingHookProcess, io::PipeWriter, io::PipeReader) {
        use std::os::unix::ffi::OsStrExt;

        let Self {
            mut sender,
            output,
            process,
        } = self;
        let mut message = Vec::new();
        let request_text = std::iter::once(OsStr::new(&request.request));
        let arguments = request.arguments.iter().map(OsString::as_os_str);
        for text in request_text.chain(arguments) {
            message.extend_from_slice(text.as_bytes());
            message.push(0);
        }
        message.push(0);
        let _ = sender.write_all(&message);
        (process, sender, output)
    }

    /// Runs `pre-xfer exec` and returns why it refuses the transfer, if it
    /// does.
    ///
    /// upstream: clientserver.c:675-724 `finish_pre_exec()`
    fn finish(self, request: &HookRequest) -> io::Result<Option<String>> {
        use std::os::unix::process::ExitStatusExt;

        let (process, sender, output) = self.release(request);
        drop(sender);
        let output = read_pre_exec_output(output);
        let status = process.wait()?;
        Ok(pre_xfer_verdict(
            std::process::ExitStatus::from_raw(status),
            &output,
        ))
    }
}

/// Reads the request and arguments, then runs the hook. Returns the exit code
/// for the process.
///
/// The pipes replace standard input and output first. Under inetd or a remote
/// shell those are the client's connection.
///
/// upstream: clientserver.c:589-632, main.c:198-217 `shell_exec()`
#[cfg(unix)]
fn run_pending_hook(
    mut command: ProcessCommand,
    mut input: io::PipeReader,
    answer: io::PipeWriter,
) -> i32 {
    if platform::session_fork::replace_stdin_and_stdout(&input, &answer).is_err() {
        return 1;
    }
    drop(answer);
    let Ok(request) = read_pre_exec_argument(&mut input) else {
        return 1;
    };
    command.env("RSYNC_REQUEST", request);
    for index in 0.. {
        match read_pre_exec_argument(&mut input) {
            Ok(argument) if argument.is_empty() => break,
            Ok(argument) => {
                command.env(format!("RSYNC_ARG{index}"), argument);
            }
            Err(_) => return 1,
        }
    }
    match command.status() {
        Ok(status) => status.code().unwrap_or(1),
        // The shell could not be run: execlp() failed in shell_exec(), or in
        // system(3), which reports 127.
        Err(_) if env::var_os("RSYNC_SHELL").is_some() => 1,
        Err(_) => 127,
    }
}

/// Reads up to the next NUL, byte by byte: what follows the arguments is the
/// hook's own input. What exceeds the limit is dropped.
///
/// upstream: clientserver.c:505-524 `read_arg_from_pipe()`
#[cfg(unix)]
fn read_pre_exec_argument(input: &mut io::PipeReader) -> io::Result<OsString> {
    use std::os::unix::ffi::OsStringExt;

    let mut argument = Vec::new();
    let mut byte = [0];
    loop {
        input.read_exact(&mut byte)?;
        if byte == [0] {
            return Ok(OsString::from_vec(argument));
        }
        if argument.len() < PRE_EXEC_ARGUMENT_LIMIT {
            argument.push(byte[0]);
        }
    }
}

#[cfg(all(test, unix))]
mod pending_hook_tests {
    use super::*;

    fn prepare(module: &ModuleDefinition) -> io::Result<PreparedHook> {
        let ctx = XferExecContext {
            module_name: "m",
            module_path: Path::new("/srv/m"),
            host_addr: "192.0.2.1",
            host_name: "client.example.com",
            user_name: None,
            request: EARLY_EXEC_REQUEST,
            client_args: &[],
        };
        PreparedHook::prepare("true".to_owned(), module, &ctx, &[])
    }

    // WHY: this test's process is not marked as a session, like a thread of
    // the listener. If such a session entered a chroot, a hook started later
    // would find its shell inside the module.
    #[test]
    fn a_hook_is_refused_if_it_would_start_inside_the_module() {
        let open = ModuleDefinition {
            use_chroot: false,
            use_chroot_explicit: true,
            ..Default::default()
        };
        let chrooted = ModuleDefinition {
            use_chroot: true,
            ..open.clone()
        };
        let user = ModuleDefinition {
            uid: Some(65534),
            ..open.clone()
        };
        let group = ModuleDefinition {
            gid: Some(GidSetting::List(vec![65534])),
            ..open.clone()
        };
        for module in [&chrooted, &user, &group] {
            let error = prepare(module).err().expect("refused");
            assert_eq!(error.raw_os_error(), Some(EPERM));
        }
        // Root serves every module as another user.
        assert_eq!(prepare(&open).is_err(), daemon_is_root());
    }
}
