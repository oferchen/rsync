//! Force the standard input/output streams to blocking mode at server entry.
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
//! was inherited.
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
        clear_nonblock(libc::STDIN_FILENO)?;
        clear_nonblock(libc::STDOUT_FILENO)?;
    }
    Ok(())
}

/// Clear `O_NONBLOCK` on the inherited stderr file descriptor.
///
/// upstream: main.c:1360-1368 `start_server()` sets fd 2 blocking once
/// `setup_protocol()` is done, because ssh may have made it non-blocking (and
/// when stderr is a clone of stdout that would lose print output). Idempotent
/// like [`force_blocking_stdio`]; on non-Unix platforms it returns `Ok(())`.
///
/// # Errors
///
/// Returns the OS error from `fcntl(2)`, typically `EBADF` when fd 2 is closed.
pub fn force_blocking_stderr() -> io::Result<()> {
    #[cfg(unix)]
    clear_nonblock(libc::STDERR_FILENO)?;
    Ok(())
}

#[cfg(unix)]
fn clear_nonblock(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `libc::fcntl` with `F_GETFL` takes a file descriptor and
    // returns the current flags (or `-1` on error). The descriptor is the
    // inherited stdio FD, which is owned by the process for its lifetime.
    // No memory is read or written; only the kernel-side flags are queried.
    #[allow(unsafe_code)]
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK == 0 {
        return Ok(());
    }
    let cleared = flags & !libc::O_NONBLOCK;
    // SAFETY: `libc::fcntl` with `F_SETFL` writes the supplied integer flag
    // mask back to the descriptor. The flags value originated from a
    // preceding `F_GETFL` on the same descriptor with `O_NONBLOCK` masked
    // off, so the kernel will accept it without altering any other state.
    #[allow(unsafe_code)]
    let result = unsafe { libc::fcntl(fd, libc::F_SETFL, cleared) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

    #[test]
    fn force_blocking_stdio_is_idempotent() {
        // First call clears any inherited O_NONBLOCK (typically already
        // clear in cargo test); the second call must still succeed on the
        // now-blocking descriptors and report Ok.
        force_blocking_stdio().expect("first call succeeds on inherited stdio");
        force_blocking_stdio().expect("second call is idempotent");
    }

    /// The server's post-setup call must leave fd 2 blocking even when a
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
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(rc, pid);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "force_blocking_stderr must clear O_NONBLOCK on fd 2 (status {status})"
        );
    }

    #[test]
    fn clear_nonblock_removes_flag_on_owned_fd() {
        // Use a pipe so we can flip the flag on a real FD and verify the
        // helper clears it without affecting any other bits.
        let (read_fd, _write_fd) = io::pipe().expect("pipe");
        let prev = fcntl_getfl(&read_fd).expect("F_GETFL");
        fcntl_setfl(&read_fd, prev | OFlags::NONBLOCK).expect("F_SETFL");

        clear_nonblock(read_fd.as_raw_fd()).expect("clear_nonblock succeeds on owned pipe fd");

        let post = fcntl_getfl(&read_fd).expect("F_GETFL");
        assert_eq!(post & !OFlags::NONBLOCK, prev, "other flags must be kept");
        assert!(
            !post.contains(OFlags::NONBLOCK),
            "O_NONBLOCK should be cleared"
        );
    }
}
