//! Set the blocking mode of the standard input/output streams at server entry.
//!
//! Pipes inherited from a parent process are normally blocking on Unix, but a
//! misbehaving parent (or a future runtime change) could leave `O_NONBLOCK`
//! set on stdin/stdout. The multiplex-frame writer in `transfer` assumes
//! blocking I/O semantics matching upstream rsync's `io.c::writefd_unbuffered`,
//! which retries on `EAGAIN` via `select()`/`poll()`. When our writer sees a
//! `WouldBlock` error it currently propagates immediately, surfacing as
//! `Resource temporarily unavailable (os error 11)` and aborting the transfer.
//!
//! Calling [`force_blocking_stdio`] at server entry clears `O_NONBLOCK` on FDs
//! 0 and 1 so the writer's blocking contract holds regardless of how stdio
//! was inherited. The daemon that a remote shell starts polls its connection
//! from the first line on and uses [`force_nonblocking_stdio`] instead.
//!
//! On Windows the helper is a no-op: there is no `O_NONBLOCK` equivalent on
//! the inherited stdio handles.
//!
//! upstream: `io.c::writefd_unbuffered` relies on blocking stdin/stdout.

use std::io;

/// Clear `O_NONBLOCK` on the inherited stdin and stdout file descriptors so
/// they match upstream rsync's blocking-I/O contract.
///
/// On Unix this calls `fcntl(F_GETFL)` and `fcntl(F_SETFL)` to clear the
/// `O_NONBLOCK` bit on FDs 0 and 1. The call is idempotent: if `F_GETFL`
/// shows the flag is already cleared, it returns without issuing `F_SETFL`.
///
/// On non-Unix platforms this returns `Ok(())` immediately.
///
/// # Errors
///
/// Returns the OS error from `fcntl(2)` on the first descriptor that fails.
/// Typical failures (`EBADF`) only occur if the calling process closed its
/// stdin or stdout before invoking this helper.
pub fn force_blocking_stdio() -> io::Result<()> {
    #[cfg(unix)]
    {
        switch_nonblock(io::stdin(), false)?;
        switch_nonblock(io::stdout(), false)?;
    }
    Ok(())
}

/// Set `O_NONBLOCK` on the inherited stdin and stdout file descriptors.
///
/// The mode belongs to the open file, so every process that shares it sees the
/// change. rsync does not undo it when it exits, and neither does this.
///
/// upstream: main.c main() calls set_nonblocking() on both before
/// start_daemon(); no exit path calls set_blocking() on them
///
/// On non-Unix platforms this returns `Ok(())` immediately.
///
/// # Errors
///
/// Returns the OS error from `fcntl(2)` on the first descriptor that fails.
pub fn force_nonblocking_stdio() -> io::Result<()> {
    #[cfg(unix)]
    {
        switch_nonblock(io::stdin(), true)?;
        switch_nonblock(io::stdout(), true)?;
    }
    Ok(())
}

/// Clear `O_NONBLOCK` on the inherited stderr file descriptor.
///
/// For a client only. upstream: main.c `client_run()` sets fd 2 blocking once
/// `setup_protocol()` is done, because ssh may have made it non-blocking (and
/// when stderr is a clone of stdout that would lose print output). Idempotent
/// like [`force_blocking_stdio`]; on non-Unix platforms it returns `Ok(())`.
///
/// # Errors
///
/// Returns the OS error from `fcntl(2)`, typically `EBADF` when fd 2 is closed.
pub fn force_blocking_stderr() -> io::Result<()> {
    #[cfg(unix)]
    switch_nonblock(io::stderr(), false)?;
    Ok(())
}

/// upstream: util1.c set_blocking() and set_nonblocking()
#[cfg(unix)]
fn switch_nonblock(fd: impl std::os::fd::AsFd, nonblocking: bool) -> io::Result<()> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    let flags = fcntl_getfl(&fd)?;
    let mut wanted = flags;
    wanted.set(OFlags::NONBLOCK, nonblocking);
    if wanted != flags {
        fcntl_setfl(&fd, wanted)?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use rustix::fs::{OFlags, fcntl_getfl};

    #[test]
    fn force_blocking_stdio_is_idempotent() {
        // First call clears any inherited O_NONBLOCK (typically already
        // clear in cargo test); the second call must still succeed on the
        // now-blocking descriptors and report Ok.
        force_blocking_stdio().expect("first call succeeds on inherited stdio");
        force_blocking_stdio().expect("second call is idempotent");
    }

    /// The client's post-setup call must leave fd 2 blocking even when a
    /// parent (ssh) handed it over non-blocking. Runs in a forked child so
    /// toggling the test process's own stderr flags cannot leak into other tests.
    #[test]
    fn force_blocking_stderr_clears_nonblock_on_fd2() {
        // SAFETY: fork(2) in a test; the child only issues async-signal-safe
        // fcntl/_exit calls before exiting, and the parent reaps it with waitpid.
        #[allow(unsafe_code)]
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed: {}", io::Error::last_os_error());
        if pid == 0 {
            // SAFETY: flag reads/writes on the child's own fd 2, then _exit.
            #[allow(unsafe_code)]
            unsafe {
                let flags = libc::fcntl(libc::STDERR_FILENO, libc::F_GETFL);
                libc::fcntl(libc::STDERR_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK);
                let code = match force_blocking_stderr() {
                    Ok(())
                        if libc::fcntl(libc::STDERR_FILENO, libc::F_GETFL) & libc::O_NONBLOCK
                            == 0 =>
                    {
                        0
                    }
                    _ => 1,
                };
                libc::_exit(code);
            }
        }
        let mut status = 0;
        // SAFETY: waitpid on the child we just forked, writing into a local int.
        #[allow(unsafe_code)]
        let rc = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(rc, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "force_blocking_stderr must clear O_NONBLOCK on fd 2 (status {status})"
        );
    }

    #[test]
    fn switch_nonblock_changes_only_that_flag() {
        // Use a pipe so we can flip the flag on a real FD and verify the
        // helper switches it without affecting any other bits.
        let (read_fd, _write_fd) = io::pipe().expect("pipe");
        let prev = fcntl_getfl(&read_fd).expect("F_GETFL");

        switch_nonblock(&read_fd, true).expect("set the flag on an owned pipe fd");
        let set = fcntl_getfl(&read_fd).expect("F_GETFL");
        assert_eq!(set, prev | OFlags::NONBLOCK);

        switch_nonblock(&read_fd, false).expect("clear the flag on an owned pipe fd");

        let post = fcntl_getfl(&read_fd).expect("F_GETFL");
        assert_eq!(post & !OFlags::NONBLOCK, prev, "other flags must be kept");
        assert!(
            !post.contains(OFlags::NONBLOCK),
            "O_NONBLOCK should be cleared"
        );
    }
}
