//! Signal handler registration and shared atomic flags.
//!
//! # Unix
//!
//! Uses `signal_hook` crate (safe Rust) for POSIX signal registration.
//!
//! # Windows
//!
//! Uses `SetConsoleCtrlHandler` for console control events.
//!
//! # Other
//!
//! No-op - returns flags that are never set.
//!
//! # Upstream Reference
//!
//! `main.c:1854-1855` (SIGUSR1/SIGUSR2), `main.c:1919-1921` (SIGINT/SIGHUP/SIGTERM)
//! and `main.c:1928` (SIGPIPE ignored).

use std::io;

/// Signal numbers the client installs its shutdown handlers for.
///
/// upstream: `main.c:1923-1925` - `SIGACTMASK(SIGINT, sig_int)`,
/// `SIGACTMASK(SIGHUP, sig_int)`, `SIGACTMASK(SIGTERM, sig_int)`.
#[cfg(unix)]
pub use libc::{SIGHUP, SIGINT, SIGTERM};

/// The signal no process can catch: a test harness ends a child with it.
#[cfg(unix)]
pub use libc::SIGKILL;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Shared atomic flags checked by the server accept loop.
///
/// On Unix, signal handlers set these via `signal_hook`. On Windows,
/// `SetConsoleCtrlHandler` sets them from a console control callback.
///
/// upstream: main.c:1858-1932 - signal handler setup for SIGPIPE, SIGHUP,
/// SIGTERM, SIGUSR1, SIGUSR2.
#[derive(Clone, Debug, Default)]
pub struct SignalFlags {
    /// Reload configuration (SIGHUP on Unix).
    ///
    /// Deviation from upstream: upstream treats SIGHUP like SIGINT/SIGTERM and
    /// exits with `RERR_SIGNAL` (main.c:1920 `sig_int`).
    pub reload_config: Arc<AtomicBool>,
    /// Stop accepting connections and drain workers (SIGTERM/SIGINT on Unix,
    /// CTRL_C/CTRL_CLOSE on Windows).
    pub shutdown: Arc<AtomicBool>,
    /// Finish current transfers then exit with code 19 (`RERR_SIGNAL1`).
    /// Unlike `shutdown`, allows in-progress transfers to complete.
    ///
    /// Deviation from upstream: upstream's `sigusr1_handler()` (main.c:1688)
    /// exits immediately via `exit_cleanup(RERR_SIGNAL1)`.
    pub graceful_exit: Arc<AtomicBool>,
    /// Log a progress summary of active connections (SIGUSR2 on Unix).
    ///
    /// Deviation from upstream: upstream's `sigusr2_handler()` (main.c:1699)
    /// tells the receiver child to wrap up and exit.
    /// Consumed (reset to `false`) after each dump.
    pub progress_dump: Arc<AtomicBool>,
}

impl SignalFlags {
    /// Creates a new set of signal flags with all flags initially unset.
    pub fn new() -> Self {
        Self {
            reload_config: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
            graceful_exit: Arc::new(AtomicBool::new(false)),
            progress_dump: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Registers platform signal handlers and returns shared flags.
///
/// On Unix, registers handlers for SIGPIPE (ignore), SIGHUP (reload),
/// SIGTERM/SIGINT (shutdown), SIGUSR1 (graceful exit), SIGUSR2 (progress dump).
///
/// On Windows, registers a console control handler mapping CTRL_C/CTRL_CLOSE
/// to shutdown and CTRL_BREAK to graceful exit.
///
/// upstream: main.c:1858-1932 - `SIGACTMASK()`/`SIGACTION()` calls for SIGPIPE,
/// SIGHUP, SIGTERM, SIGUSR1, SIGUSR2.
#[cfg(unix)]
pub fn register_signal_handlers() -> io::Result<SignalFlags> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGPIPE, SIGTERM, SIGUSR1, SIGUSR2};

    let flags = SignalFlags::new();

    // upstream: main.c:1932 SIGACTION(SIGPIPE, SIG_IGN) - prevent daemon termination
    // on broken client sockets; errors surface as EPIPE io::Error instead.
    let sigpipe_sink = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(SIGPIPE, Arc::clone(&sigpipe_sink))?;

    signal_hook::flag::register(SIGHUP, Arc::clone(&flags.reload_config))?;
    signal_hook::flag::register(SIGTERM, Arc::clone(&flags.shutdown))?;
    signal_hook::flag::register(SIGINT, Arc::clone(&flags.shutdown))?;
    signal_hook::flag::register(SIGUSR1, Arc::clone(&flags.graceful_exit))?;
    signal_hook::flag::register(SIGUSR2, Arc::clone(&flags.progress_dump))?;

    Ok(flags)
}

#[cfg(any(windows, test))]
const CONSOLE_CTRL_C_EVENT: u32 = 0;
#[cfg(any(windows, test))]
const CONSOLE_CTRL_BREAK_EVENT: u32 = 1;
#[cfg(any(windows, test))]
const CONSOLE_CTRL_CLOSE_EVENT: u32 = 2;

/// Dispatches a Windows console control event to the shutdown / graceful-exit flags.
///
/// Returns `true` when the event was handled (`CTRL_C_EVENT`,
/// `CTRL_CLOSE_EVENT`, or `CTRL_BREAK_EVENT`) and `false` otherwise so Windows
/// chains to the next registered handler.
#[cfg(any(windows, test))]
fn dispatch_console_ctrl(
    ctrl_type: u32,
    shutdown: Option<&AtomicBool>,
    graceful: Option<&AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;

    match ctrl_type {
        CONSOLE_CTRL_C_EVENT | CONSOLE_CTRL_CLOSE_EVENT => {
            if let Some(flag) = shutdown {
                flag.store(true, Ordering::Relaxed);
            }
            true
        }
        CONSOLE_CTRL_BREAK_EVENT => {
            if let Some(flag) = graceful {
                flag.store(true, Ordering::Relaxed);
            }
            true
        }
        _ => false,
    }
}

/// Registers Windows console control handlers via `SetConsoleCtrlHandler`.
///
/// Maps CTRL_C/CTRL_CLOSE to `shutdown` and CTRL_BREAK to `graceful_exit`.
/// Broken pipes surface as I/O errors natively on Windows (no SIGPIPE).
/// Config reload requires a named event (not yet implemented).
///
/// # One-shot constraint
///
/// Internally stores flag references in `OnceLock` statics so the
/// `extern "system"` callback can reach them. This means the function
/// can only succeed once per process - subsequent calls return
/// [`crate::error::SignalRegistrationError::AlreadyRegistered`] (wrapped in
/// `io::ErrorKind::Other`; downcast via `io::Error::get_ref()`).
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn register_signal_handlers() -> io::Result<SignalFlags> {
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };

    use crate::error::SignalRegistrationError;

    let flags = SignalFlags::new();

    // OnceLock statics allow the extern "system" callback to access the flags.
    static SHUTDOWN: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();
    static GRACEFUL: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();

    SHUTDOWN
        .set(Arc::clone(&flags.shutdown))
        .map_err(|_| io::Error::from(SignalRegistrationError::AlreadyRegistered))?;
    GRACEFUL
        .set(Arc::clone(&flags.graceful_exit))
        .map_err(|_| io::Error::from(SignalRegistrationError::AlreadyRegistered))?;

    const _: () = {
        assert!(CONSOLE_CTRL_C_EVENT == CTRL_C_EVENT);
        assert!(CONSOLE_CTRL_BREAK_EVENT == CTRL_BREAK_EVENT);
        assert!(CONSOLE_CTRL_CLOSE_EVENT == CTRL_CLOSE_EVENT);
    };

    // SAFETY: The handler function signature matches what SetConsoleCtrlHandler expects.
    // The OnceLock statics ensure the Arc references remain valid for the process lifetime.
    unsafe extern "system" fn handler(ctrl_type: u32) -> windows::core::BOOL {
        let handled = dispatch_console_ctrl(
            ctrl_type,
            SHUTDOWN.get().map(Arc::as_ref),
            GRACEFUL.get().map(Arc::as_ref),
        );
        windows::core::BOOL(i32::from(handled))
    }

    // SAFETY: `handler` is a static `extern "system" fn` with the signature
    // expected by `PHANDLER_ROUTINE`. The Windows console preserves the
    // handler pointer for the lifetime of the process, so no dangling pointer
    // can be invoked.
    unsafe { SetConsoleCtrlHandler(Some(handler), true) }
        .map_err(|e| io::Error::from(SignalRegistrationError::SetConsoleCtrlHandlerFailed(e)))?;

    Ok(flags)
}

/// Runs `handler` on a dedicated thread the first time the process receives
/// `SIGTERM`.
///
/// For a harness that must act on an external termination request, such as a
/// test runner's timeout. The daemon's own disposition is
/// [`register_signal_handlers`]. The thread blocks in the signal iterator, so
/// nothing polls, and registering replaces the default action: the process is
/// not terminated by the signal itself, `handler` decides what happens.
///
/// # Errors
///
/// Returns the error from installing the handler or spawning the thread.
#[cfg(unix)]
pub fn on_sigterm<F>(handler: F) -> io::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])?;
    std::thread::Builder::new()
        .name("sigterm-hook".to_owned())
        .spawn(move || {
            if signals.forever().next().is_some() {
                handler();
            }
        })?;
    Ok(())
}

/// Sends `SIGUSR1` to the process `pid`.
///
/// upstream: cleanup.c:203-204 - an exiting process with a nonzero code calls
/// kill_all(SIGUSR1) (util1.c:692-709), which signals every child it forked,
/// the remote shell included, and never waits for them.
///
/// # Errors
///
/// Returns the `kill(2)` error, or `InvalidInput` for a `pid` that does not fit
/// a `pid_t`.
#[cfg(unix)]
pub fn send_sigusr1(pid: u32) -> io::Result<()> {
    send_signal(pid, libc::SIGUSR1)
}

/// Sends signal number `signal` to process `pid`.
///
/// # Errors
///
/// Returns the `kill(2)` error, or `InvalidInput` for a `pid` that does not fit
/// a `pid_t` or a `signal` that is not a valid signal number.
#[cfg(unix)]
pub fn send_signal(pid: u32, signal: i32) -> io::Result<()> {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    let pid = i32::try_from(pid).map_err(|_| invalid())?;
    let signal = Signal::try_from(signal).map_err(|_| invalid())?;
    kill(Pid::from_raw(pid), signal).map_err(io::Error::from)
}

/// Whether `pid` still occupies a process-table slot.
///
/// `kill(pid, 0)` succeeds for a live process and for an un-reaped zombie
/// alike; `EPERM` also means the process exists, only that it belongs to
/// another user. A `pid` that does not fit a `pid_t` names no process.
#[cfg(unix)]
#[must_use]
pub fn process_exists(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    matches!(kill(Pid::from_raw(pid), None), Ok(()) | Err(Errno::EPERM))
}

/// No-op signal registration for platforms that are neither Unix nor Windows.
#[cfg(all(not(unix), not(windows)))]
pub fn register_signal_handlers() -> io::Result<SignalFlags> {
    Ok(SignalFlags::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The exported numbers must be the ones the kernel delivers: a handler
    /// installed under a wrong number would never run on Ctrl+C, `kill` or a
    /// hangup, and the raised signal would kill this test process instead.
    #[cfg(unix)]
    #[test]
    fn exported_signal_numbers_are_delivered_to_their_handler() {
        use nix::sys::signal::{Signal, raise};
        use std::sync::atomic::Ordering;
        for (signum, signal) in [
            (SIGINT, Signal::SIGINT),
            (SIGTERM, Signal::SIGTERM),
            (SIGHUP, Signal::SIGHUP),
        ] {
            let fired = Arc::new(AtomicBool::new(false));
            signal_hook::flag::register(signum, Arc::clone(&fired)).expect("register");
            raise(signal).expect("raise");
            assert!(
                fired.load(Ordering::SeqCst),
                "signal {signum} reached its handler"
            );
        }
    }

    /// The signal reaches the child and ends it the way an unhandled SIGUSR1
    /// does, so a remote shell that ignores end-of-file still goes away.
    #[cfg(unix)]
    #[test]
    fn send_sigusr1_terminates_a_default_disposition_child() {
        use std::os::unix::process::ExitStatusExt;

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        send_sigusr1(child.id()).expect("send SIGUSR1");
        let status = child.wait().expect("wait");
        assert_eq!(status.signal(), Some(libc::SIGUSR1));
    }

    /// A child counts as present until it is reaped, including while it is a
    /// zombie, and is gone once `wait` has collected it.
    #[cfg(unix)]
    #[test]
    fn process_exists_until_the_child_is_reaped() {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        assert!(process_exists(std::process::id()), "own process exists");
        assert!(
            process_exists(pid),
            "unreaped child exists (live or zombie)"
        );
        child.wait().expect("wait");
        assert!(!process_exists(pid), "reaped child is gone");
        assert!(
            !process_exists(u32::MAX),
            "out-of-range pid names no process"
        );
    }
    use std::sync::atomic::Ordering;

    #[test]
    fn signal_flags_default_to_false() {
        let flags = SignalFlags::new();
        assert!(!flags.reload_config.load(Ordering::Relaxed));
        assert!(!flags.shutdown.load(Ordering::Relaxed));
        assert!(!flags.graceful_exit.load(Ordering::Relaxed));
        assert!(!flags.progress_dump.load(Ordering::Relaxed));
    }

    #[test]
    fn signal_flags_can_be_set() {
        let flags = SignalFlags::new();
        flags.reload_config.store(true, Ordering::Relaxed);
        assert!(flags.reload_config.load(Ordering::Relaxed));
        flags.shutdown.store(true, Ordering::Relaxed);
        assert!(flags.shutdown.load(Ordering::Relaxed));
        flags.graceful_exit.store(true, Ordering::Relaxed);
        assert!(flags.graceful_exit.load(Ordering::Relaxed));
        flags.progress_dump.store(true, Ordering::Relaxed);
        assert!(flags.progress_dump.load(Ordering::Relaxed));
    }

    /// The hook runs on SIGTERM and the process survives it, which is what
    /// lets a harness report before it exits.
    #[cfg(unix)]
    #[test]
    fn on_sigterm_runs_the_handler_instead_of_terminating() {
        let (tx, rx) = std::sync::mpsc::channel();
        on_sigterm(move || tx.send(()).expect("receiver alive")).expect("hook installs");
        signal_hook::low_level::raise(signal_hook::consts::SIGTERM).expect("raise SIGTERM");
        rx.recv().expect("the handler ran");
    }

    #[test]
    fn register_signal_handlers_succeeds() {
        let result = register_signal_handlers();
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn registered_flags_start_unset() {
        let flags = register_signal_handlers().expect("registration succeeds");
        assert!(!flags.reload_config.load(Ordering::Relaxed));
        assert!(!flags.shutdown.load(Ordering::Relaxed));
        assert!(!flags.graceful_exit.load(Ordering::Relaxed));
        assert!(!flags.progress_dump.load(Ordering::Relaxed));
    }

    #[test]
    fn graceful_exit_flag_independent_of_shutdown() {
        let flags = SignalFlags::new();
        flags.graceful_exit.store(true, Ordering::Relaxed);
        assert!(flags.graceful_exit.load(Ordering::Relaxed));
        assert!(
            !flags.shutdown.load(Ordering::Relaxed),
            "graceful_exit must not affect shutdown flag"
        );
    }

    #[test]
    fn progress_dump_consumed_on_swap() {
        let flags = SignalFlags::new();
        flags.progress_dump.store(true, Ordering::Relaxed);
        assert!(flags.progress_dump.swap(false, Ordering::Relaxed));
        assert!(
            !flags.progress_dump.load(Ordering::Relaxed),
            "swap must reset progress_dump to false"
        );
    }

    #[test]
    fn signal_flags_arcs_are_independent_clones() {
        let flags = SignalFlags::new();
        let shutdown_clone = Arc::clone(&flags.shutdown);
        shutdown_clone.store(true, Ordering::Relaxed);
        assert!(
            flags.shutdown.load(Ordering::Relaxed),
            "cloned arc must share state with original"
        );
        assert!(
            !flags.reload_config.load(Ordering::Relaxed),
            "other flags must remain unaffected"
        );
    }

    #[test]
    fn multiple_flags_can_be_set_simultaneously() {
        let flags = SignalFlags::new();
        flags.shutdown.store(true, Ordering::Relaxed);
        flags.graceful_exit.store(true, Ordering::Relaxed);
        flags.reload_config.store(true, Ordering::Relaxed);
        flags.progress_dump.store(true, Ordering::Relaxed);
        assert!(flags.shutdown.load(Ordering::Relaxed));
        assert!(flags.graceful_exit.load(Ordering::Relaxed));
        assert!(flags.reload_config.load(Ordering::Relaxed));
        assert!(flags.progress_dump.load(Ordering::Relaxed));
    }

    #[cfg(unix)]
    #[test]
    fn registered_flags_are_shared_via_arc() {
        let flags = register_signal_handlers().expect("registration succeeds");
        let shutdown_clone = Arc::clone(&flags.shutdown);
        shutdown_clone.store(true, Ordering::Relaxed);
        assert!(
            flags.shutdown.load(Ordering::Relaxed),
            "registered flag arcs must be shared"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_console_ctrl_tests {
    use super::register_signal_handlers;
    use crate::error::SignalRegistrationError;
    use std::sync::atomic::Ordering;

    // The Windows console control handler is installed via
    // `SetConsoleCtrlHandler` and stores its flag references in process-global
    // `OnceLock` statics so the `extern "system"` callback can reach them. That
    // makes registration one-shot per process. nextest runs each test in its own
    // process, so this test owns a fresh registration and can assert both the
    // successful install (flags start unset) and the one-shot refusal on a
    // second call - a regression to a panic, a silent re-register, or a stale
    // handler would fail here.
    #[test]
    fn windows_console_ctrl_registration_is_one_shot() {
        let flags = register_signal_handlers().expect("first console-ctrl registration succeeds");
        assert!(
            !flags.shutdown.load(Ordering::Relaxed),
            "shutdown flag must start unset after a fresh registration"
        );
        assert!(
            !flags.graceful_exit.load(Ordering::Relaxed),
            "graceful_exit flag must start unset after a fresh registration"
        );

        let err = register_signal_handlers()
            .expect_err("second registration in the same process must be refused");
        let inner = err
            .get_ref()
            .expect("the refusal wraps a SignalRegistrationError");
        assert!(
            inner
                .downcast_ref::<SignalRegistrationError>()
                .is_some_and(|e| matches!(e, SignalRegistrationError::AlreadyRegistered)),
            "second registration must surface AlreadyRegistered, got: {inner}"
        );
    }
}

#[cfg(test)]
mod console_ctrl_dispatch_tests {
    use super::{
        CONSOLE_CTRL_BREAK_EVENT, CONSOLE_CTRL_C_EVENT, CONSOLE_CTRL_CLOSE_EVENT,
        dispatch_console_ctrl,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn ctrl_c_and_close_set_shutdown_only() {
        for event in [CONSOLE_CTRL_C_EVENT, CONSOLE_CTRL_CLOSE_EVENT] {
            let shutdown = AtomicBool::new(false);
            let graceful = AtomicBool::new(false);
            assert!(dispatch_console_ctrl(
                event,
                Some(&shutdown),
                Some(&graceful),
            ));
            assert!(shutdown.load(Ordering::Relaxed));
            assert!(!graceful.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn ctrl_break_sets_graceful_only() {
        let shutdown = AtomicBool::new(false);
        let graceful = AtomicBool::new(false);
        assert!(dispatch_console_ctrl(
            CONSOLE_CTRL_BREAK_EVENT,
            Some(&shutdown),
            Some(&graceful),
        ));
        assert!(!shutdown.load(Ordering::Relaxed));
        assert!(graceful.load(Ordering::Relaxed));
    }

    #[test]
    fn unknown_event_is_not_handled() {
        let shutdown = AtomicBool::new(false);
        let graceful = AtomicBool::new(false);
        assert!(!dispatch_console_ctrl(5, Some(&shutdown), Some(&graceful)));
        assert!(!shutdown.load(Ordering::Relaxed));
        assert!(!graceful.load(Ordering::Relaxed));
    }

    #[test]
    fn missing_flags_do_not_panic() {
        assert!(dispatch_console_ctrl(CONSOLE_CTRL_C_EVENT, None, None));
        assert!(dispatch_console_ctrl(CONSOLE_CTRL_BREAK_EVENT, None, None));
        assert!(!dispatch_console_ctrl(6, None, None));
    }
}
