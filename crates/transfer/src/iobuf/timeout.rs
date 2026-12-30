//! The connection's `--timeout`, checked each time a wait comes back empty
//! (upstream: io.c:235-274 check_timeout(), called from io.c:934 and io.c:341).

use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use fast_io::late_wait::LateWaits;

use crate::ForkPoint;

/// Longest single wait, in seconds (upstream: rsync.h SELECT_TIMEOUT).
const SELECT_TIMEOUT_SECS: u64 = 60;

/// The clock the timeout reads; a seam so tests can drive it.
pub(crate) type Clock = Rc<dyn Fn() -> Instant>;

/// The end of a run whose connection was idle for the whole timeout.
///
/// The timeout of a client can be the one its daemon has sent, so the report of a
/// client needs this error and not only its own `--timeout`.
#[derive(Debug)]
pub struct TimeoutExpired {
    who: &'static str,
    idle_secs: u64,
}

impl TimeoutExpired {
    /// The error of the process `who`, whose connection was idle for `idle_secs`.
    #[must_use]
    pub fn error(who: &'static str, idle_secs: u64) -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, Self { who, idle_secs })
    }

    /// For how many seconds the connection was idle, if `error` is this one.
    #[must_use]
    pub fn idle_secs(error: &io::Error) -> Option<u64> {
        let expired = error.get_ref()?.downcast_ref::<Self>()?;
        Some(expired.idle_secs)
    }
}

/// upstream: io.c check_timeout()
impl std::fmt::Display for TimeoutExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { who, idle_secs } = self;
        write!(f, "[{who}] io timeout after {idle_secs} seconds -- exiting")
    }
}

impl std::error::Error for TimeoutExpired {}

/// The `--timeout` state of one connection.
///
/// Every core is built with one, so a transport that can wait never runs
/// without the configured timeout: `None` means the user set no timeout,
/// never that nobody wired it in.
pub(crate) struct IoTimeout {
    /// The timeout in seconds, 0 for none. The reader of a client changes it
    /// when it adopts the timeout of a daemon.
    limit_secs: Arc<AtomicU64>,
    who: &'static str,
    /// Marked once a receiving side has passed the point where rsync's forks.
    fork_point: Option<Arc<ForkPoint>>,
    clock: Clock,
    /// The last transfer I/O; `None` until the first I/O or the first
    /// empty wait (upstream: io.c:260-261 `if (!last_io_in) last_io_in = t`).
    last_io: Option<Instant>,
    /// The last transfer output; `None` before the first, which counts as long
    /// ago (upstream: io.c:116 `last_io_out` starts at 0).
    last_output: Option<Instant>,
    /// Finds the waits after which the time must not be judged.
    late: LateWaits,
    /// The end of the last wait that took the whole timeout or longer, and how
    /// long it took. No wait is meant to, so this process was stopped.
    stopped: Option<(Instant, Duration)>,
}

impl IoTimeout {
    /// The timeout of `--timeout=secs` (`None` or 0 disables it), reported as
    /// `who` (upstream: rsync.c:1074 who_am_i()).
    pub(crate) fn new(secs: Option<u64>, who: &'static str) -> Self {
        Self::with_clock(secs, who, Rc::new(Instant::now))
    }

    /// [`IoTimeout::new`] reading `clock`.
    pub(crate) fn with_clock(secs: Option<u64>, who: &'static str, clock: Clock) -> Self {
        Self {
            limit_secs: Arc::new(AtomicU64::new(secs.unwrap_or(0))),
            who,
            fork_point: None,
            clock,
            last_io: None,
            last_output: None,
            late: LateWaits::default(),
            stopped: None,
        }
    }

    fn limit(&self) -> Option<Duration> {
        let secs = self.limit_secs.load(Ordering::Relaxed);
        (secs > 0).then(|| Duration::from_secs(secs))
    }

    /// The timeout in seconds, for the one who adopts the peer's
    /// (upstream: io.c read_a_msg() `MSG_IO_TIMEOUT` -> set_io_timeout()).
    pub(crate) fn shared_limit(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.limit_secs)
    }

    /// Reports as `generator` once `fork_point` is marked: rsync's receiver
    /// leaves the timeout to its generator (upstream: io.c check_timeout()
    /// `if (am_receiver) return;`, rsync.c who_am_i()).
    pub(crate) fn name_after_fork(&mut self, fork_point: Arc<ForkPoint>) {
        self.fork_point = Some(fork_point);
    }

    /// The connection's clock.
    pub(crate) fn now(&self) -> Instant {
        (self.clock)()
    }

    /// Bounds the connection at `secs` when no `--timeout` was set.
    ///
    /// upstream: io.c:1158-1160 - `if (!io_timeout) set_io_timeout(60);`.
    pub(crate) fn arm_if_unset(&mut self, secs: u64) {
        if self.limit().is_none() {
            self.limit_secs.store(secs, Ordering::Relaxed);
            self.last_io = None;
        }
    }

    /// Whether the receiving side has passed the point where rsync's forks.
    pub(crate) fn forked(&self) -> bool {
        is_marked(self.fork_point.as_deref())
    }

    /// How long one wait may last: `ceil(timeout / 2)`, at most a minute, or
    /// unbounded with no timeout, where upstream's wake-ups do nothing
    /// (upstream: io.c:1402-1406 set_io_timeout(), io.c:149 poll_timeout_ms()).
    pub(crate) fn wait_bound(&self) -> Option<Duration> {
        self.limit().map(|limit| {
            let lull = limit.as_secs().div_ceil(2);
            Duration::from_secs(lull.min(SELECT_TIMEOUT_SECS))
        })
    }

    /// How long one call on a connection that cannot be polled may block, so that
    /// a wait ends as [`IoTimeout::wait_bound`] says. `None` without a timeout.
    #[cfg(windows)]
    pub(crate) fn call_limits(&self) -> Option<fast_io::transport::CallLimits> {
        let limits = self.wait_bound().zip(self.limit());
        limits.map(|(read, write)| fast_io::transport::CallLimits { read, write })
    }

    /// Records transfer input (upstream: io.c:998 `last_io_in`).
    pub(crate) fn mark_input(&mut self) {
        if self.limit().is_some() {
            self.last_io = Some(self.now());
        }
    }

    /// Records transfer output (upstream: io.c:1046 `last_io_out`).
    pub(crate) fn mark_output(&mut self) {
        if self.limit().is_some() {
            self.last_io = Some(self.now());
            self.last_output = self.last_io;
        }
    }

    /// Whether a keepalive is due: nothing has been written for half the
    /// timeout, rounded up. Never without a timeout.
    ///
    /// upstream: io.c maybe_send_keepalive() `now - last_io_out >= allowed_lull`
    pub(crate) fn keepalive_is_due(&self) -> bool {
        self.limit().is_some_and(|limit| {
            let lull = Duration::from_secs(limit.as_secs().div_ceil(2));
            self.last_output
                .is_none_or(|at| self.now().saturating_duration_since(at) >= lull)
        })
    }

    /// When a wait begins, for [`IoTimeout::was_late`]. `None` without a timeout,
    /// where nobody asks.
    pub(crate) fn start_of_wait(&self) -> Option<Instant> {
        self.limit().map(|_| self.now())
    }

    /// Whether the wait that began at `began` and was to end within `bound` ended
    /// so late that its result says nothing about the peer. Then the caller waits
    /// once more before it calls [`IoTimeout::check`].
    pub(crate) fn was_late(&mut self, began: Option<Instant>, bound: Option<Duration>) -> bool {
        let (Some(began), Some(bound)) = (began, bound) else {
            return false;
        };
        let now = self.now();
        let took = now.saturating_duration_since(began);
        // Half of a short timeout, rounded up, can be all of it.
        if let (Some(limit), Some(longest)) = (self.limit(), self.wait_bound())
            && took >= limit.max(longest * 2)
        {
            self.stopped = Some((now, took));
        }
        self.late.forgive(bound, took)
    }

    /// The timeout as the error of a receiving side that has lost its connection
    /// right after it was stopped for the whole timeout; `None` in any other case.
    /// The loss counts while the next wait could still be running.
    ///
    /// upstream: after the fork the generator decides. It does not read the
    /// connection, so it does not see the end of it but the time (io.c
    /// check_timeout()).
    pub(crate) fn expired_in_a_stop(&self) -> Option<io::Error> {
        let (end, took) = self.stopped?;
        let since = self.now().saturating_duration_since(end);
        (self.forked() && since < self.wait_bound()?).then(|| self.expired(took))
    }

    /// Called when a wait ended with nothing ready: fails once the connection
    /// has been idle for the whole timeout, with upstream's message.
    pub(crate) fn check(&mut self) -> io::Result<()> {
        let Some(limit) = self.limit() else {
            return Ok(());
        };
        let now = (self.clock)();
        let last = *self.last_io.get_or_insert(now);
        let idle = now.saturating_duration_since(last);
        if idle < limit {
            return Ok(());
        }
        Err(self.expired(idle))
    }

    /// `error`, or the timeout it stands for, see [`IoTimeout::expiry`].
    pub(crate) fn or_expired(&self, error: io::Error) -> io::Error {
        self.expiry(&error).unwrap_or(error)
    }

    /// The timeout as an error if `error` is the end of a wait that a blocking
    /// connection limits by itself.
    ///
    /// A Unix socket reports the end of its `SO_RCVTIMEO` or `SO_SNDTIMEO` as
    /// `WouldBlock`, a Windows socket and a QUIC stream as `TimedOut`. On Unix a
    /// `TimedOut` with an error number is another thing: the network gave the
    /// connection up. Windows has one number for both.
    pub(crate) fn expiry(&self, error: &io::Error) -> Option<io::Error> {
        let ended = match error.kind() {
            io::ErrorKind::WouldBlock => true,
            io::ErrorKind::TimedOut => cfg!(windows) || error.raw_os_error().is_none(),
            _ => false,
        };
        self.limit()
            .filter(|_| ended)
            .map(|limit| self.expired(limit))
    }

    fn expired(&self, idle: Duration) -> io::Error {
        expired(self.who, self.fork_point.as_deref(), idle)
    }
}

/// The timeout of the side `who`, which reports as `generator` once `fork_point` is
/// marked, see [`IoTimeout::name_after_fork`].
pub(crate) fn expired(
    who: &'static str,
    fork_point: Option<&ForkPoint>,
    idle: Duration,
) -> io::Error {
    let who = if is_marked(fork_point) { "generator" } else { who };
    TimeoutExpired::error(who, idle.as_secs())
}

fn is_marked(fork_point: Option<&ForkPoint>) -> bool {
    fork_point.is_some_and(|point| point.total_read_at_fork().is_some())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// `ETIMEDOUT`, on Windows `WSAETIMEDOUT`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NETWORK_TIMED_OUT: i32 = 110;
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    const NETWORK_TIMED_OUT: i32 = 60;
    #[cfg(windows)]
    const NETWORK_TIMED_OUT: i32 = 10060;

    fn fake_clock() -> (Clock, Rc<Cell<Duration>>) {
        let base = Instant::now();
        let offset = Rc::new(Cell::new(Duration::ZERO));
        let reading = Rc::clone(&offset);
        (Rc::new(move || base + reading.get()), offset)
    }

    /// WHY: the wait bound is upstream's select_timeout, so keep-alive and
    /// timeout checks happen on its cadence.
    #[test]
    fn the_wait_bound_is_half_the_timeout_rounded_up_and_at_most_a_minute() {
        let bound = |secs| IoTimeout::new(secs, "sender").wait_bound();
        assert_eq!(bound(None), None);
        assert_eq!(bound(Some(0)), None, "0 disables the timeout");
        assert_eq!(bound(Some(1)), Some(Duration::from_secs(1)));
        assert_eq!(bound(Some(5)), Some(Duration::from_secs(3)));
        assert_eq!(bound(Some(1000)), Some(Duration::from_secs(60)));
    }

    /// WHY: rsync's receiving side is two processes, and the one that watches the
    /// timeout is the generator. A client or an administrator who looks for the
    /// line of rsync must find it.
    #[test]
    fn a_receiving_side_times_out_as_the_generator_after_the_fork() {
        let mut timeout = IoTimeout::new(Some(3), "Receiver");
        let point = Arc::new(ForkPoint::default());
        timeout.name_after_fork(Arc::clone(&point));
        let line = || {
            timeout
                .or_expired(io::ErrorKind::WouldBlock.into())
                .to_string()
        };
        assert_eq!(line(), "[Receiver] io timeout after 3 seconds -- exiting");
        point.mark(0);
        assert_eq!(line(), "[generator] io timeout after 3 seconds -- exiting");
    }

    /// WHY: only a socket with a timeout set reports one. Without `--timeout` a
    /// `WouldBlock` is an error of its own and must stay one.
    #[test]
    fn a_would_block_without_a_timeout_stays_what_it_is() {
        let timeout = IoTimeout::new(None, "sender");
        let kept = timeout.or_expired(io::ErrorKind::WouldBlock.into());
        assert_eq!(kept.kind(), io::ErrorKind::WouldBlock);
    }

    /// WHY: a user who set `--timeout` looks for its line and exit code, on every
    /// kind of connection. A network that gives up is something else, and there
    /// rsync reports the failed read or write.
    #[test]
    fn a_timed_out_wait_is_the_timeout_and_a_lost_network_is_not() {
        let line = "[sender] io timeout after 3 seconds -- exiting";
        let timeout = IoTimeout::new(Some(3), "sender");
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::TimedOut] {
            assert_eq!(timeout.or_expired(kind.into()).to_string(), line);
        }
        let lost = || io::Error::from_raw_os_error(NETWORK_TIMED_OUT);
        assert_eq!(lost().kind(), io::ErrorKind::TimedOut);
        assert_eq!(timeout.expiry(&lost()).is_some(), cfg!(windows));
        let none = IoTimeout::new(None, "sender");
        assert!(none.expiry(&lost()).is_none());
        assert!(none.expiry(&io::ErrorKind::TimedOut.into()).is_none());
    }

    /// WHY: a daemon tells the client its timeout after the transfer has begun.
    /// The waits must follow it, or a silent daemon holds the client for ever.
    #[test]
    fn an_adopted_timeout_bounds_the_next_wait() {
        let timeout = IoTimeout::new(None, "Receiver");
        timeout.shared_limit().store(4, Ordering::Relaxed);
        assert_eq!(timeout.wait_bound(), Some(Duration::from_secs(2)));
    }

    /// WHY: the idle clock starts at the first empty wait, not at
    /// construction, and I/O restarts it - so the timeout fires on upstream's
    /// third empty one-second wait for `--timeout=2`.
    #[test]
    fn the_timeout_fires_after_a_full_idle_interval_since_the_last_io() {
        let (clock, offset) = fake_clock();
        let mut timeout = IoTimeout::with_clock(Some(2), "Receiver", clock);
        offset.set(Duration::from_secs(1));
        timeout.check().unwrap();
        offset.set(Duration::from_secs(2));
        timeout.check().unwrap();
        timeout.mark_input();
        offset.set(Duration::from_secs(3));
        timeout.check().unwrap();
        offset.set(Duration::from_secs(4));
        let err = timeout.check().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            err.to_string(),
            "[Receiver] io timeout after 2 seconds -- exiting"
        );
    }

    /// WHY: a keepalive tells the peer that this side is there, so only what was
    /// written counts for it. Input must not put it off: the peer that sends
    /// would hear nothing for too long and give up. An adopted timeout sets the
    /// time, too, and without a timeout no frame is ever added to the stream.
    #[test]
    fn a_keepalive_is_due_half_the_timeout_after_the_last_output() {
        let (clock, offset) = fake_clock();
        let mut timeout = IoTimeout::with_clock(None, "sender", clock);
        assert!(!timeout.keepalive_is_due(), "no timeout");
        timeout.shared_limit().store(5, Ordering::Relaxed);
        assert!(timeout.keepalive_is_due(), "nothing written yet");
        timeout.mark_output();
        offset.set(Duration::from_millis(2_999));
        timeout.mark_input();
        assert!(!timeout.keepalive_is_due());
        offset.set(Duration::from_secs(3));
        assert!(timeout.keepalive_is_due());
    }

    /// WHY: the exit code must be 30 only if this process really was stopped for
    /// the whole timeout. A wait that ran as long as it may, or a little longer on
    /// a busy machine, must not turn a broken connection into a timeout. With a
    /// timeout of one second the longest wait is as long as the timeout itself.
    #[test]
    fn only_a_wait_of_the_whole_timeout_and_twice_its_limit_was_a_stop() {
        for secs in 1..=999 {
            let limit = Duration::from_secs(secs);
            let longest = IoTimeout::new(Some(secs), "").wait_bound().unwrap();
            for (took, stopped) in [
                (longest, false),
                (longest + Duration::from_millis(500), false),
                (longest * 2, longest * 2 >= limit),
                (limit.max(longest * 2), true),
            ] {
                let (clock, offset) = fake_clock();
                let mut timeout = IoTimeout::with_clock(Some(secs), "Receiver", clock);
                let point = Arc::new(ForkPoint::default());
                point.mark(0);
                timeout.name_after_fork(point);
                let began = timeout.start_of_wait();
                offset.set(took);
                timeout.was_late(began, Some(longest));
                assert_eq!(
                    timeout.expired_in_a_stop().is_some(),
                    stopped,
                    "--timeout={secs}, a wait of {took:?}"
                );
            }
        }
    }

    /// WHY: without `--timeout` an idle connection is never declared dead.
    #[test]
    fn no_timeout_never_fires() {
        let (clock, offset) = fake_clock();
        let mut timeout = IoTimeout::with_clock(None, "sender", clock);
        offset.set(Duration::from_secs(1 << 40));
        timeout.check().unwrap();
    }
}
