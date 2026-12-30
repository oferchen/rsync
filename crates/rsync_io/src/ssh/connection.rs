//! SSH connection management with split read/write support.
//!
//! This module provides [`SshConnection`] for managing SSH subprocess I/O,
//! with support for splitting into separate read/write halves for bidirectional
//! protocol communication. The child inherits our stderr, so its diagnostics
//! reach the user directly (upstream: pipe.c:48-97 `piped_child()` redirects
//! only stdin and stdout).

use std::io::{self, Read, Write};
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fast_io::transport::{BlockingStreams, Transport};
use logging::debug_log;

use super::stall::{IoStallWatchdog, StallHandle, effective_io_timeout};
use super::wire::{
    WireEnds, WireIoPolicy, WirePrimitive, WireReadEnd, WireReader, WireWriteEnd, WireWriter,
};

/// Applies stall detection to a completed read/write on a stall-tracked half.
///
/// Translates the watchdog's latched timeout into an [`io::ErrorKind::TimedOut`]
/// error (mapped by `core` to `ExitCode::Timeout`, upstream `RERR_TIMEOUT`) and
/// records forward progress on success so the shared clock is reset. When no
/// timeout is configured the result passes through untouched.
fn guard_io_result(stall: Option<&StallHandle>, res: io::Result<usize>) -> io::Result<usize> {
    let Some(handle) = stall else {
        return res;
    };
    // Checking after the (possibly blocking) call catches a watchdog that fired
    // mid-read: the child was killed to unblock the pipe, so the raw result is
    // an EOF or broken-pipe error that must surface as a timeout.
    if handle.timed_out() {
        return Err(handle.timeout_error());
    }
    if let Ok(n) = &res {
        handle.record(*n);
    }
    res
}

/// Arms the data-phase stall watchdog for a shared child handle.
///
/// Returns `(None, None)` when `io_timeout` is disabled. Otherwise arms a
/// watchdog whose abort action kills the child - closing its pipe endpoints and
/// unblocking any pending read/write - so the stalled I/O returns promptly and
/// the read/write half can surface a timeout error.
fn arm_io_stall(
    io_timeout: Option<Duration>,
    shared_child: &Arc<Mutex<Option<Child>>>,
) -> (Option<IoStallWatchdog>, Option<StallHandle>) {
    match effective_io_timeout(io_timeout) {
        Some(timeout) => {
            let kill_child = Arc::clone(shared_child);
            let abort = Box::new(move || {
                if let Ok(mut guard) = kill_child.lock()
                    && let Some(child) = guard.as_mut()
                {
                    let _ = child.kill();
                }
            });
            let (watchdog, handle) = IoStallWatchdog::arm(timeout, abort);
            (Some(watchdog), Some(handle))
        }
        None => (None, None),
    }
}

/// Shuts down both socketpairs of a remote-shell wire from any thread, so a
/// read or write blocked on the wire returns at once.
///
/// It holds duplicates of the parent ends, so it must be dropped before the
/// connection relies on closing them: a live duplicate keeps the child's
/// stdin open.
#[derive(Debug)]
pub struct WireShutdown {
    #[cfg(unix)]
    ends: [std::os::unix::net::UnixStream; 2],
}

impl WireShutdown {
    /// Shuts down both directions of both socketpairs. Best effort: an end
    /// whose peer is already gone reports `ENOTCONN`, and nothing is blocked
    /// on it.
    pub fn shutdown(&self) {
        #[cfg(unix)]
        for end in &self.ends {
            let _ = end.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Owns an active SSH subprocess and exposes its stdio handles.
///
/// The connection can be used directly via the [`Read`] and [`Write`] traits,
/// or split into separate [`SshReader`] and [`SshWriter`] halves using [`split`](Self::split).
///
/// The child's stderr is inherited, so nothing in this process reads it.
pub struct SshConnection {
    /// Child process handle shared with the connect watchdog thread.
    /// The watchdog needs access to call `Child::kill()` on timeout,
    /// so the handle is wrapped in `Arc<Mutex<Option<Child>>>`.
    child: Arc<Mutex<Option<Child>>>,
    stdin: Option<WireWriteEnd>,
    stdout: Option<WireReadEnd>,
    /// Kernel primitive behind `stdin`/`stdout`.
    wire_primitive: WirePrimitive,
    /// io_uring / zero-copy preferences applied to the halves at split time.
    wire_io: WireIoPolicy,
    connect_watchdog: Option<ConnectWatchdog>,
    /// Data-phase stall watchdog enforcing the negotiated `--timeout`. `None`
    /// when the timeout is disabled (`0`/absent), matching upstream's off state.
    io_stall_watchdog: Option<IoStallWatchdog>,
    /// Progress/timeout handle consulted by the read and write paths. Shares
    /// its clock and latch with [`Self::io_stall_watchdog`].
    stall: Option<StallHandle>,
}

impl SshConnection {
    /// Constructs a new connection from the spawned child process.
    ///
    /// If `connect_timeout` is `Some`, a watchdog thread is armed that will kill
    /// the child process if the connection is not established within the
    /// given duration. Call
    /// [`cancel_connect_watchdog`](Self::cancel_connect_watchdog) after
    /// the remote rsync version greeting is received to disarm it.
    ///
    /// `io_timeout` is the negotiated `--timeout` applied to the data channel.
    /// When `Some(non-zero)`, a stall watchdog is armed that aborts the transfer
    /// with a timeout error if no read/write makes progress for that long. `0`
    /// or `None` disables stall detection, matching upstream's `io_timeout == 0`
    /// off state. upstream: io.c `set_io_timeout` / `check_timeout`.
    pub(super) fn new(
        child: Child,
        wire: WireEnds,
        wire_io: WireIoPolicy,
        connect_timeout: Option<Duration>,
        io_timeout: Option<Duration>,
    ) -> Self {
        let shared_child = Arc::new(Mutex::new(Some(child)));
        let connect_watchdog =
            connect_timeout.map(|timeout| ConnectWatchdog::arm(timeout, Arc::clone(&shared_child)));
        let (io_stall_watchdog, stall) = arm_io_stall(io_timeout, &shared_child);
        Self {
            child: shared_child,
            stdin: Some(wire.stdin),
            stdout: Some(wire.stdout),
            wire_primitive: wire.primitive,
            wire_io,
            connect_watchdog,
            io_stall_watchdog,
            stall,
        }
    }

    /// A [`WireShutdown`] for this connection's wire, taken before
    /// [`split`](Self::split).
    ///
    /// `None` on a pipe wire and on Windows: `shutdown(2)` exists only for
    /// sockets, and closing a duplicate of a pipe end does not wake a writer
    /// blocked on it. Also `None` once a half has been taken.
    ///
    /// # Errors
    ///
    /// Returns the `dup(2)` error.
    pub fn wire_shutdown(&self) -> io::Result<Option<WireShutdown>> {
        #[cfg(unix)]
        {
            use std::os::fd::OwnedFd;
            use std::os::unix::net::UnixStream;

            if self.wire_primitive != WirePrimitive::Socketpair {
                return Ok(None);
            }
            let (Some(to_child), Some(from_child)) = (&self.stdin, &self.stdout) else {
                return Ok(None);
            };
            let dup = |end: &std::fs::File| -> io::Result<UnixStream> {
                Ok(UnixStream::from(OwnedFd::from(end.try_clone()?)))
            };
            Ok(Some(WireShutdown {
                ends: [dup(to_child)?, dup(from_child)?],
            }))
        }
        #[cfg(not(unix))]
        Ok(None)
    }

    /// Disarms the connection establishment watchdog.
    ///
    /// Call this after the SSH connection is confirmed as established (e.g.,
    /// after receiving the remote rsync version greeting). If the watchdog has
    /// already fired, this returns an error indicating the timeout expired.
    /// If no watchdog was armed, this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error when the watchdog cannot be stopped.
    pub fn cancel_connect_watchdog(&mut self) -> io::Result<()> {
        if let Some(watchdog) = self.connect_watchdog.take() {
            watchdog.cancel()
        } else {
            Ok(())
        }
    }

    /// Returns the kernel primitive carrying the child's stdin and stdout.
    #[must_use]
    pub const fn wire_primitive(&self) -> WirePrimitive {
        self.wire_primitive
    }

    /// Flushes and closes the stdin pipe, signalling EOF to the subprocess.
    ///
    /// # Errors
    ///
    /// Returns the error from flushing stdin.
    pub fn close_stdin(&mut self) -> io::Result<()> {
        if let Some(mut stdin) = self.stdin.take() {
            stdin.flush()?;
        }
        Ok(())
    }

    /// Waits for the subprocess to exit, consuming the connection.
    ///
    /// # Errors
    ///
    /// Returns the wait error, or `io::ErrorKind::InvalidInput` when the child was already
    /// reaped.
    pub fn wait(mut self) -> io::Result<ExitStatus> {
        let _ = self.close_stdin();
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.take() {
            Some(mut child) => {
                drop(guard);
                child.wait()
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process already taken",
            )),
        }
    }

    /// Attempts to retrieve the subprocess exit status without blocking.
    ///
    /// # Errors
    ///
    /// Returns the wait error, or `io::ErrorKind::InvalidInput` when the child was already
    /// reaped.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(child) => child.try_wait(),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process already taken",
            )),
        }
    }

    /// Splits the connection into separate read and write halves for bidirectional I/O.
    ///
    /// This consumes the connection and returns:
    /// - A reader (stdout) for receiving data from the remote process
    /// - A writer (stdin) for sending data to the remote process
    /// - An owned handle for waiting on the child process
    ///
    /// On a socketpair wire the halves are driven through io_uring only under
    /// an explicit `--io-uring` (`IoUringPolicy::Enabled`); otherwise they use
    /// plain `read`/`write`.
    ///
    /// # Returns
    ///
    /// Returns `(reader, writer, child_handle)` on success.
    /// Returns an error if stdin, stdout, or the child process has already been
    /// taken, or if io_uring was explicitly requested but is unavailable.
    pub fn split(mut self) -> io::Result<(SshReader, SshWriter, SshChildHandle)> {
        let stdin = self.stdin.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "stdin has already been closed")
        })?;

        let stdout = self.stdout.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "stdout has already been taken")
        })?;

        {
            let guard = self
                .child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "child process already taken",
                ));
            }
        }
        // Move the whole shared handle to the child owner so the stall watchdog
        // (which holds a clone of this same `Arc`) can still reach the child to
        // kill it on a timeout. Leaving an empty `Arc` behind keeps
        // `SshConnection::Drop` from reaping the child we just handed off.
        let child = std::mem::replace(&mut self.child, Arc::new(Mutex::new(None)));

        let stdout = WireReader::new(stdout, self.wire_primitive, self.wire_io)?;
        let stdin = WireWriter::new(stdin, self.wire_primitive, self.wire_io)?;

        let connect_watchdog = self.connect_watchdog.take();
        let io_stall_watchdog = self.io_stall_watchdog.take();
        let stall = self.stall.take();

        Ok((
            SshReader {
                stdout,
                stall: stall.clone(),
            },
            SshWriter { stdin, stall },
            SshChildHandle {
                child,
                connect_watchdog,
                io_stall_watchdog,
            },
        ))
    }
}

/// Read half of an SSH connection (subprocess stdout).
#[derive(Debug)]
pub struct SshReader {
    stdout: WireReader,
    /// Shared stall handle; `None` when `--timeout` is disabled.
    stall: Option<StallHandle>,
}

impl SshReader {
    /// The connection as a transfer uses it.
    ///
    /// Both directions are polled together, so that this side takes the remote
    /// side's output while it waits to write. Calls through io_uring cannot be
    /// polled, nor can the pipes on Windows; there each call blocks.
    ///
    /// The descriptors stay in non-blocking mode afterwards. The remote shell
    /// has the other ends, whose mode does not change.
    ///
    /// # Errors
    ///
    /// Returns the error of switching a descriptor to non-blocking mode.
    ///
    /// upstream: main.c:1467-1468 client_run() - `set_nonblocking(f_in)`,
    /// `set_nonblocking(f_out)`
    pub fn transport<'a>(
        &'a mut self,
        writer: &'a mut SshWriter,
    ) -> io::Result<Box<dyn Transport + 'a>> {
        #[cfg(unix)]
        if !self.stdout.uses_io_uring() && !writer.stdin.uses_io_uring() {
            return Ok(Box::new(fast_io::transport::FdTransport::pair(
                self, writer,
            )?));
        }
        Ok(Box::new(BlockingStreams::new(self, writer)))
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for SshReader {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.stdout)
    }
}

impl Read for SshReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let res = self.stdout.read(buf);
        guard_io_result(self.stall.as_ref(), res)
    }
}

/// Write half of an SSH connection (subprocess stdin).
#[derive(Debug)]
pub struct SshWriter {
    stdin: WireWriter,
    /// Shared stall handle; `None` when `--timeout` is disabled.
    stall: Option<StallHandle>,
}

#[cfg(unix)]
impl std::os::fd::AsFd for SshWriter {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.stdin)
    }
}

impl Write for SshWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let res = self.stdin.write(buf);
        guard_io_result(self.stall.as_ref(), res)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin.flush()
    }
}

impl SshWriter {
    /// Flushes and closes the stdin pipe, signalling EOF to the subprocess.
    ///
    /// # Errors
    ///
    /// Returns the error from flushing stdin.
    pub fn close(mut self) -> io::Result<()> {
        self.stdin.flush()
    }
}

/// Background watchdog that kills the SSH child process if the connection
/// is not established within a configurable timeout.
///
/// The watchdog thread sleeps on a condvar until either the timeout expires
/// or the watchdog is cancelled. If the timeout fires, the thread sets the
/// `fired` flag. The caller (or Drop) is responsible for killing the child
/// process when the watchdog fires - the watchdog itself only signals that
/// the timeout expired.
///
/// The condvar-based design avoids busy polling and allows the cancel path
/// to wake the thread immediately.
struct ConnectWatchdog {
    cancelled: Arc<AtomicBool>,
    fired: Arc<AtomicBool>,
    condvar_pair: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
    timeout: Duration,
}

impl ConnectWatchdog {
    /// Arms a watchdog that will fire after `timeout`.
    ///
    /// The `shared_child` handle allows the watchdog thread to call
    /// `Child::kill()` directly on timeout, which unblocks any pending
    /// read/write on the child's pipes.
    fn arm(timeout: Duration, shared_child: Arc<Mutex<Option<Child>>>) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let fired = Arc::new(AtomicBool::new(false));
        let condvar_pair = Arc::new((Mutex::new(false), Condvar::new()));

        let thread_cancelled = Arc::clone(&cancelled);
        let thread_fired = Arc::clone(&fired);
        let thread_pair = Arc::clone(&condvar_pair);

        let handle = thread::Builder::new()
            .name("ssh-connect-watchdog".into())
            .spawn(move || {
                let (lock, cvar) = &*thread_pair;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Wait until timeout or cancellation signal.
                let (_guard, result) = cvar
                    .wait_timeout_while(guard, timeout, |notified| !*notified)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);

                // If we were cancelled, exit quietly.
                if thread_cancelled.load(Ordering::Acquire) {
                    return;
                }

                // Timeout expired - set the fired flag and kill the child process.
                // Killing the child unblocks any pending read/write on its pipes,
                // preventing callers from hanging in blocking I/O.
                if result.timed_out() {
                    thread_fired.store(true, Ordering::Release);
                    debug_log!(
                        Connect,
                        1,
                        "ssh connect watchdog: timeout after {timeout:?}"
                    );
                    // Kill the child via the shared handle. Child::kill() is safe
                    // Rust - no unsafe code needed. Killing closes the child's
                    // pipe endpoints, unblocking any blocking read/write.
                    if let Ok(mut guard) = shared_child.lock()
                        && let Some(ref mut child) = *guard
                    {
                        let _ = child.kill();
                    }
                }
            })
            .expect("failed to spawn ssh connect watchdog thread");

        Self {
            cancelled,
            fired,
            condvar_pair,
            handle: Some(handle),
            timeout,
        }
    }

    /// Returns `true` if the watchdog timeout has fired.
    fn has_fired(&self) -> bool {
        self.fired.load(Ordering::Acquire)
    }

    /// Cancels the watchdog, preventing it from firing.
    ///
    /// Returns `Ok(())` if the watchdog was successfully cancelled before it
    /// fired. Returns an `io::Error` with `ErrorKind::TimedOut` if the
    /// watchdog already fired (meaning the timeout expired).
    fn cancel(mut self) -> io::Result<()> {
        self.cancelled.store(true, Ordering::Release);

        // Wake the watchdog thread so it exits immediately.
        let (lock, cvar) = &*self.condvar_pair;
        if let Ok(mut notified) = lock.lock() {
            *notified = true;
            cvar.notify_one();
        }

        // Join the watchdog thread.
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }

        if self.fired.load(Ordering::Acquire) {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "ssh connection establishment timed out after {} seconds",
                    self.timeout.as_secs()
                ),
            ))
        } else {
            Ok(())
        }
    }
}

impl Drop for ConnectWatchdog {
    fn drop(&mut self) {
        // Signal cancellation so the thread exits if still running.
        self.cancelled.store(true, Ordering::Release);
        let (lock, cvar) = &*self.condvar_pair;
        if let Ok(mut notified) = lock.lock() {
            *notified = true;
            cvar.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Handle to wait for SSH subprocess completion, produced by
/// [`SshConnection::split`].
pub struct SshChildHandle {
    /// Shared with the stall watchdog so both can reach the child; the watchdog
    /// kills it on an I/O timeout, while `wait`/`Drop` reap it normally.
    child: Arc<Mutex<Option<Child>>>,
    connect_watchdog: Option<ConnectWatchdog>,
    /// Data-phase stall watchdog transferred here on `split`. Dropped/cancelled
    /// before the child is reaped so it cannot fire during teardown.
    io_stall_watchdog: Option<IoStallWatchdog>,
}

impl std::fmt::Debug for SshChildHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshChildHandle")
            .field("child", &self.child)
            .field(
                "connect_watchdog",
                &self
                    .connect_watchdog
                    .as_ref()
                    .map(|_| "ConnectWatchdog(armed)"),
            )
            .field(
                "io_stall_watchdog",
                &self
                    .io_stall_watchdog
                    .as_ref()
                    .map(|_| "IoStallWatchdog(armed)"),
            )
            .finish()
    }
}

impl SshChildHandle {
    /// Disarms the connection establishment watchdog.
    ///
    /// Call this after the SSH connection is confirmed as established (e.g.,
    /// after receiving the remote rsync version greeting). If the watchdog has
    /// already fired, this returns an error indicating the timeout expired.
    /// If no watchdog was armed, this is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error when the watchdog cannot be stopped.
    pub fn cancel_connect_watchdog(&mut self) -> io::Result<()> {
        if let Some(watchdog) = self.connect_watchdog.take() {
            watchdog.cancel()
        } else {
            Ok(())
        }
    }

    /// Reaps the shared child handle, waiting for it to exit.
    ///
    /// Returns an error if the child was already taken by a prior wait/drop.
    fn take_and_wait_child(&mut self) -> io::Result<ExitStatus> {
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.take() {
            Some(mut child) => {
                drop(guard);
                child.wait()
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process already taken",
            )),
        }
    }

    /// Waits for the subprocess to exit.
    ///
    /// # Errors
    ///
    /// Returns the wait error.
    pub fn wait(mut self) -> io::Result<ExitStatus> {
        // Cancel stall detection before reaping so it cannot kill the child
        // during a legitimate final lull.
        drop(self.io_stall_watchdog.take());
        self.take_and_wait_child()
    }

    /// Polls the subprocess once without blocking and returns a drop guard that
    /// sends `SIGUSR1` when dropped if the child is still running.
    ///
    /// Splitting the `WNOHANG` poll (`cleanup.c:165-171`) from `kill_all(SIGUSR1)`
    /// (`cleanup.c:220-221`) lets the client print its own error before the
    /// remote-shell child receives `SIGUSR1` and writes its own trailer to the
    /// inherited stderr.
    ///
    /// # Errors
    ///
    /// Returns the `try_wait` error, or `io::ErrorKind::InvalidInput` when the
    /// child was already taken by a prior wait.
    pub fn poll_exit_deferred(mut self) -> io::Result<(Option<ExitStatus>, Option<CleanupChild>)> {
        drop(self.connect_watchdog.take());
        drop(self.io_stall_watchdog.take());
        let child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let Some(mut child) = child else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "child process already taken",
            ));
        };
        let status = child.try_wait()?;
        let guard = if status.is_none() {
            Some(CleanupChild {
                #[cfg(unix)]
                pid: Some(child.id()),
                writer: Mutex::new(None),
            })
        } else {
            None
        };
        Ok((status, guard))
    }
}

/// Drop guard that signals a still-running remote-shell child with `SIGUSR1`.
///
/// Mirrors `kill_all(SIGUSR1)` at the end of upstream `_exit_cleanup()`
/// (`cleanup.c:221-222`) so the child receives `SIGUSR1` after the parent has
/// rendered its error message.
pub struct CleanupChild {
    #[cfg(unix)]
    pid: Option<u32>,
    writer: Mutex<Option<SshWriter>>,
}

impl CleanupChild {
    /// Retains the child stdin writer until this guard is dropped, so closing
    /// the pipe cannot race ahead of the parent's error message.
    #[must_use]
    pub fn with_writer(mut self, writer: SshWriter) -> Self {
        self.writer = Mutex::new(Some(writer));
        self
    }
}

impl std::fmt::Debug for CleanupChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CleanupChild").finish_non_exhaustive()
    }
}

impl Drop for CleanupChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid.take() {
            // upstream: util1.c:840 kill_all() ignores kill()'s result.
            let _ = platform::signal::send_sigusr1(pid);
        }
        drop(
            self.writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        );
    }
}

impl Drop for SshChildHandle {
    fn drop(&mut self) {
        // Drop the watchdogs first so their background threads exit before we
        // touch the child handle.
        drop(self.connect_watchdog.take());
        drop(self.io_stall_watchdog.take());

        // Reap the child to prevent zombies. Unlike SshConnection::Drop,
        // stdin is not owned here (it lives in SshWriter) so we skip the
        // close_stdin step.
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut child) = guard.take() {
            drop(guard);
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

impl Read for SshConnection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Check whether the connect watchdog has fired before attempting a read.
        // When the watchdog fires, the child will be killed by Drop, and reads
        // would return EOF or a broken pipe error. Returning TimedOut gives the
        // caller a clear signal to map to the appropriate exit code.
        if let Some(ref watchdog) = self.connect_watchdog
            && watchdog.has_fired()
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "ssh connection establishment timed out after {} seconds",
                    watchdog.timeout.as_secs()
                ),
            ));
        }
        let res = match self.stdout.as_mut() {
            Some(stdout) => stdout.read(buf),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdout has already been taken",
            )),
        };
        guard_io_result(self.stall.as_ref(), res)
    }
}

impl Write for SshConnection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let res = match self.stdin.as_mut() {
            Some(stdin) => stdin.write(buf),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stdin has already been closed",
            )),
        };
        guard_io_result(self.stall.as_ref(), res)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.stdin.as_mut() {
            Some(stdin) => stdin.flush(),
            None => Ok(()),
        }
    }
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        // Drop the watchdogs first so their background threads exit before we
        // touch the child handle.
        drop(self.connect_watchdog.take());
        drop(self.io_stall_watchdog.take());

        let _ = self.close_stdin();

        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref mut child) = *guard {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}
