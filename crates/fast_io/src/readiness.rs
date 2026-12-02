//! Bounded readiness wait on a single descriptor.
//!
//! Upstream rsync never blocks in `read(2)` during a daemon handshake: it
//! `poll(2)`s first with a timeout derived from the handshake deadline and
//! exits once the deadline has passed (upstream: io.c:151-178
//! `handshake_poll_timeout_ms()`). A blocking `Read` cannot be interrupted
//! from outside, so callers that need a wall-clock bound wait here before
//! each read.

use std::io;
use std::os::fd::BorrowedFd;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};

/// Waits until `fd` is readable or `timeout` elapses.
///
/// Returns `Ok(true)` when a read would not block - data, end of file or a
/// pending error - and `Ok(false)` when the timeout expired first. An
/// interrupted wait surfaces as [`io::ErrorKind::Interrupted`] so the caller
/// re-checks its own deadline before waiting again.
///
/// # Errors
///
/// Returns the `poll(2)` error, or [`io::ErrorKind::InvalidInput`] when
/// `timeout` does not fit a `timespec`.
pub fn wait_readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    wait_any_readable([fd], timeout)
}

/// Waits until any of `fds` is readable or `timeout` elapses.
///
/// The multi-descriptor form of [`wait_readable`], for an event loop that
/// sleeps on a data socket and a wake channel at once. Returns `Ok(true)`
/// when at least one descriptor is ready.
///
/// # Errors
///
/// As for [`wait_readable`].
pub fn wait_any_readable<const N: usize>(
    fds: [BorrowedFd<'_>; N],
    timeout: Duration,
) -> io::Result<bool> {
    wait(fds, PollFlags::IN, timeout)
}

/// Waits until `fd` accepts a write without blocking, or `timeout` elapses.
///
/// For a non-blocking socket whose send buffer is full: the sender waits
/// here instead of dropping or spinning. Returns `Ok(false)` on timeout.
///
/// # Errors
///
/// As for [`wait_readable`].
pub fn wait_writable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    wait([fd], PollFlags::OUT, timeout)
}

/// Waits until any of `fds` is readable or `timeout` elapses, and records which.
///
/// Clears `ready`, then pushes the position in `fds` of every descriptor that
/// reported input, an error or a hang-up. An error or hang-up is reported by
/// the next `read` or `accept` itself, and leaving it out would spin on a
/// descriptor that stays ready. A timeout or an interrupted wait leaves
/// `ready` empty, so the caller re-checks its own state and waits again.
/// `None` waits without a bound.
///
/// `ready` belongs to the caller, so a loop that keeps it allocates nothing
/// for the result once it has grown to the descriptor count.
///
/// # Errors
///
/// Returns the `poll(2)` error, or [`io::ErrorKind::InvalidInput`] when
/// `timeout` does not fit a `timespec`.
pub fn poll_readable<'fd>(
    fds: impl IntoIterator<Item = BorrowedFd<'fd>>,
    timeout: Option<Duration>,
    ready: &mut Vec<usize>,
) -> io::Result<()> {
    ready.clear();
    let timeout = timeout.map(timespec).transpose()?;
    let mut polled: Vec<PollFd<'fd>> = fds
        .into_iter()
        .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
        .collect();
    match poll(&mut polled, timeout.as_ref()) {
        Ok(0) | Err(rustix::io::Errno::INTR) => Ok(()),
        Ok(_) => {
            let fired = PollFlags::IN | PollFlags::ERR | PollFlags::HUP;
            ready.extend(
                polled
                    .iter()
                    .enumerate()
                    .filter(|(_, fd)| fd.revents().intersects(fired))
                    .map(|(index, _)| index),
            );
            Ok(())
        }
        Err(errno) => Err(errno.into()),
    }
}

fn wait<const N: usize>(
    fds: [BorrowedFd<'_>; N],
    flags: PollFlags,
    timeout: Duration,
) -> io::Result<bool> {
    let timeout = timespec(timeout)?;
    let mut fds = fds.map(|fd| PollFd::from_borrowed_fd(fd, flags));
    Ok(poll(&mut fds, Some(&timeout))? > 0)
}

fn timespec(timeout: Duration) -> io::Result<Timespec> {
    Timespec::try_from(timeout)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "poll timeout out of range"))
}

/// Whether `err` is `EMSGSIZE`: a datagram larger than the socket or path
/// allows. std exposes this errno only as a raw code.
#[must_use]
pub fn is_message_too_large(err: &io::Error) -> bool {
    err.raw_os_error() == Some(rustix::io::Errno::MSGSIZE.raw_os_error())
}

#[cfg(test)]
mod tests {
    use super::{
        is_message_too_large, poll_readable, wait_any_readable, wait_readable, wait_writable,
    };
    use std::io::{self, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    /// A silent peer must not block the caller past its timeout: this is the
    /// property the daemon connection deadline depends on.
    #[test]
    fn times_out_on_a_silent_descriptor() {
        let (_peer, ours) = UnixStream::pair().expect("socketpair");
        let start = Instant::now();
        assert!(!wait_readable(ours.as_fd(), Duration::from_millis(50)).expect("poll"));
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn reports_pending_data() {
        let (mut peer, ours) = UnixStream::pair().expect("socketpair");
        peer.write_all(b"x").expect("write");
        assert!(wait_readable(ours.as_fd(), Duration::from_secs(5)).expect("poll"));
    }

    /// End of file is readable too: a read returns 0 at once, so a closed
    /// peer must not be mistaken for a timeout.
    #[test]
    fn reports_end_of_file() {
        let (peer, ours) = UnixStream::pair().expect("socketpair");
        drop(peer);
        assert!(wait_readable(ours.as_fd(), Duration::from_secs(5)).expect("poll"));
    }

    /// A wake channel must end the wait even while the data socket stays
    /// silent: the event loop relies on it to pick up queued work at once.
    #[test]
    fn any_readable_returns_when_the_second_descriptor_is_ready() {
        let (_silent_peer, silent) = UnixStream::pair().expect("socketpair");
        let (mut waker, woken) = UnixStream::pair().expect("socketpair");
        waker.write_all(b"w").expect("write");
        // `true` is the readiness verdict; a timeout would have returned `false`.
        assert!(
            wait_any_readable([silent.as_fd(), woken.as_fd()], Duration::from_secs(5))
                .expect("poll")
        );
    }

    #[test]
    fn any_readable_times_out_when_every_descriptor_is_silent() {
        let (_a_peer, a) = UnixStream::pair().expect("socketpair");
        let (_b_peer, b) = UnixStream::pair().expect("socketpair");
        assert!(
            !wait_any_readable([a.as_fd(), b.as_fd()], Duration::from_millis(30)).expect("poll")
        );
    }

    #[test]
    fn message_too_large_matches_only_emsgsize() {
        let emsgsize = rustix::io::Errno::MSGSIZE.raw_os_error();
        assert!(is_message_too_large(&io::Error::from_raw_os_error(
            emsgsize
        )));
        let eacces = rustix::io::Errno::ACCESS.raw_os_error();
        assert!(!is_message_too_large(&io::Error::from_raw_os_error(eacces)));
    }

    /// Only the descriptor with input is reported, by its position, and stale
    /// entries left in the caller's buffer are cleared first.
    #[test]
    fn poll_readable_reports_the_ready_position_only() {
        let (_silent_peer, silent) = UnixStream::pair().expect("socketpair");
        let (mut writer, readable) = UnixStream::pair().expect("socketpair");
        writer.write_all(b"x").expect("write");
        let mut ready = vec![7, 8, 9];
        poll_readable(
            [silent.as_fd(), readable.as_fd()],
            Some(Duration::from_secs(5)),
            &mut ready,
        )
        .expect("poll");
        assert_eq!(ready, vec![1]);
    }

    /// A hang-up counts as ready: the accept loop must try the descriptor and
    /// see the failure, not park on it forever.
    #[test]
    fn poll_readable_reports_a_hang_up() {
        let (peer, ours) = UnixStream::pair().expect("socketpair");
        drop(peer);
        let mut ready = Vec::new();
        poll_readable([ours.as_fd()], None, &mut ready).expect("poll");
        assert_eq!(ready, vec![0]);
    }

    #[test]
    fn poll_readable_times_out_with_nothing_ready() {
        let (_peer, ours) = UnixStream::pair().expect("socketpair");
        let mut ready = vec![0];
        poll_readable([ours.as_fd()], Some(Duration::from_millis(20)), &mut ready).expect("poll");
        assert!(ready.is_empty(), "a timeout reports no descriptor ready");
    }

    #[test]
    fn writable_reports_an_empty_send_buffer() {
        let (_peer, ours) = UnixStream::pair().expect("socketpair");
        assert!(wait_writable(ours.as_fd(), Duration::from_secs(5)).expect("poll"));
    }
}
