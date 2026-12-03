//! Child-process setup and process handles that need a system call std does
//! not expose: the umask a spawned child starts with, and a pidfd that turns
//! another process's exit into a readable descriptor.

#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::process::Command;

/// Makes `cmd`'s child start with file-creation mask `mask`.
///
/// The mask is set in the forked child before `exec`, so the parent's own
/// umask never changes and concurrent spawns cannot see each other's mask.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn set_child_umask(cmd: &mut Command, mask: u32) {
    use nix::sys::stat::{Mode, umask};
    use std::os::unix::process::CommandExt;

    let mode = Mode::from_bits_truncate(mask as libc::mode_t);
    // SAFETY: the closure runs in the forked child between fork and exec,
    // where only async-signal-safe calls are permitted. `umask(2)` is one of
    // them (POSIX.1-2017 async-signal-safe list); it allocates nothing, takes
    // no lock and touches no memory shared with the parent. `nix`'s safe
    // `umask` cannot set the mask in the child alone, which is the point here.
    unsafe {
        cmd.pre_exec(move || {
            umask(mode);
            Ok(())
        });
    }
}

/// Returns the process's file-creation mask without changing it.
///
/// POSIX has no read-only query, so this sets an empty mask and restores the
/// previous one at once; a file another thread creates in that window gets
/// no umask applied.
///
/// The value is returned unvalidated: a call failed by a seccomp filter
/// yields an out-of-range value (`(mode_t)-1`) instead of a panic, so callers
/// can detect it.
#[cfg(unix)]
#[allow(unsafe_code)]
#[allow(clippy::useless_conversion)] // REASON: mode_t is u32 on Linux but u16 on macOS
pub fn current_umask() -> u32 {
    // SAFETY: `umask(2)` takes a plain integer, touches no memory and has no
    // preconditions. The safe wrappers cannot be used: nix's `umask` panics
    // on a value outside `Mode`, and rustix treats the call as infallible and
    // unwraps it in debug builds, so both abort when the daemon's seccomp
    // filter answers `EPERM`. libc hands back the raw value.
    let previous = unsafe { libc::umask(0) };
    // SAFETY: as above.
    unsafe { libc::umask(previous) };
    u32::from(previous)
}

/// Opens a pidfd for process `pid`: it becomes readable once that process
/// has exited, so its end can be awaited with `poll(2)` instead of a sleep.
///
/// # Errors
///
/// Returns the `pidfd_open(2)` error, or [`io::ErrorKind::InvalidInput`] for a
/// `pid` that is zero or does not fit a `pid_t`.
#[cfg(target_os = "linux")]
pub fn pidfd_open(pid: u32) -> io::Result<OwnedFd> {
    use rustix::process::{Pid, PidfdFlags};

    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    rustix::process::pidfd_open(pid, PidfdFlags::empty()).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mask read must be the one children inherit, and reading it must
    /// leave it in place: a read that forgot to restore would leave every
    /// later file world-writable.
    #[cfg(unix)]
    #[test]
    fn current_umask_reads_the_mask_and_leaves_it_in_place() {
        let mask = current_umask();
        let output = Command::new("sh")
            .args(["-c", "umask"])
            .output()
            .expect("run sh");
        let reported = String::from_utf8(output.stdout).expect("utf-8");
        let reported = u32::from_str_radix(reported.trim(), 8).expect("octal umask");
        assert_eq!(reported, mask);
        assert_eq!(current_umask(), mask);
    }

    /// The child must create files under the requested mask, not the
    /// parent's: a test fixture that asks for umask 077 and gets 022 would
    /// pass permission checks it is meant to fail.
    #[cfg(unix)]
    #[test]
    fn a_spawned_child_starts_with_the_requested_umask() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "umask"]);
        set_child_umask(&mut cmd, 0o077);
        let out = cmd.output().expect("run sh");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0077");
    }

    /// A pidfd reports the process's exit as readability, and not before.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pidfd_becomes_readable_when_the_process_exits() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let mut child = Command::new("sh")
            .args(["-c", "read _"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let fd = pidfd_open(child.id()).expect("pidfd_open");
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        assert_eq!(poll(&mut fds, Some(&Timespec::default())).expect("poll"), 0);
        drop(child.stdin.take());
        child.wait().expect("wait");
        assert_eq!(poll(&mut fds, None).expect("poll"), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pid_zero_is_refused() {
        assert_eq!(
            pidfd_open(0).expect_err("pid 0").kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
