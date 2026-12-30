//! The connection's `--timeout`, checked each time a wait comes back empty
//! (upstream: io.c:235-274 check_timeout(), called from io.c:934 and io.c:341).

use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
///
/// Only the time in which this side waited for the connection counts. rsync's
/// receiving side has a second process that goes on with the connection while the
/// first one reads an old file or writes a new one. Here one thread does both, so
/// the peer may well have been waiting for this side during that time.
pub(crate) struct IoTimeout {
    /// The timeout in seconds, 0 for none. The reader of a client changes it
    /// when it adopts the timeout of a daemon.
    limit_secs: Arc<AtomicU64>,
    who: &'static str,
    clock: Clock,
    /// How long this side has waited in vain since the last transfer I/O; `None`
    /// until the first I/O or the first empty wait
    /// (upstream: io.c:260-261 `if (!last_io_in) last_io_in = t`).
    idle: Option<Duration>,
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
            clock,
            idle: None,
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

    /// Bounds the connection at `secs` when no `--timeout` was set.
    ///
    /// upstream: io.c:1158-1160 - `if (!io_timeout) set_io_timeout(60);`.
    pub(crate) fn arm_if_unset(&mut self, secs: u64) {
        if self.limit().is_none() {
            self.limit_secs.store(secs, Ordering::Relaxed);
            self.idle = None;
        }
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

    /// Records transfer I/O (upstream: io.c:998 `last_io_in`, io.c:1046
    /// `last_io_out`).
    pub(crate) fn mark_io(&mut self) {
        self.idle = Some(Duration::ZERO);
    }

    /// When a wait begins, for [`IoTimeout::check`]. `None` without a timeout,
    /// where nobody asks.
    pub(crate) fn start_of_wait(&self) -> Option<Instant> {
        self.limit().map(|_| (self.clock)())
    }

    /// Called when the wait that began at `began` ended with nothing ready: fails
    /// once such waits add up to the whole timeout, with upstream's message.
    ///
    /// A wait counts for no more than [`IoTimeout::wait_bound`]. One that took
    /// longer means that this process was stopped, and the peer had no chance to
    /// be heard then.
    pub(crate) fn check(&mut self, began: Option<Instant>) -> io::Result<()> {
        let (Some(limit), Some(bound), Some(began)) = (self.limit(), self.wait_bound(), began)
        else {
            return Ok(());
        };
        let waited = (self.clock)().saturating_duration_since(began).min(bound);
        let idle = self.idle.map_or(Duration::ZERO, |idle| idle + waited);
        self.idle = Some(idle);
        if idle < limit {
            return Ok(());
        }
        Err(TimeoutExpired::error(self.who, idle.as_secs()))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// A timeout of `secs` for `who` on a clock that only [`Waits::pass`] moves.
    struct Waits {
        timeout: IoTimeout,
        now: Rc<Cell<Duration>>,
    }

    impl Waits {
        fn new(secs: Option<u64>, who: &'static str) -> Self {
            let base = Instant::now();
            let now = Rc::new(Cell::new(Duration::ZERO));
            let reading = Rc::clone(&now);
            Self {
                timeout: IoTimeout::with_clock(secs, who, Rc::new(move || base + reading.get())),
                now,
            }
        }

        fn pass(&self, secs: u64) {
            self.now.set(self.now.get() + Duration::from_secs(secs));
        }

        /// A wait of `secs` that brings nothing.
        fn empty_wait(&mut self, secs: u64) -> io::Result<()> {
            let began = self.timeout.start_of_wait();
            self.pass(secs);
            self.timeout.check(began)
        }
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

    /// WHY: the idle clock starts at the first empty wait, not at
    /// construction, and I/O restarts it - so the timeout fires on upstream's
    /// third empty one-second wait for `--timeout=2`.
    #[test]
    fn the_timeout_fires_after_a_full_idle_interval_since_the_last_io() {
        let mut waits = Waits::new(Some(2), "Receiver");
        waits.empty_wait(1).unwrap();
        waits.empty_wait(1).unwrap();
        waits.timeout.mark_io();
        waits.empty_wait(1).unwrap();
        let err = waits.empty_wait(1).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            err.to_string(),
            "[Receiver] io timeout after 2 seconds -- exiting"
        );
        assert_eq!(TimeoutExpired::idle_secs(&err), Some(2));
    }

    /// WHY: without `--timeout` an idle connection is never declared dead.
    #[test]
    fn no_timeout_never_fires() {
        let mut waits = Waits::new(None, "sender");
        waits.timeout.mark_io();
        waits.empty_wait(1 << 40).unwrap();
        waits.empty_wait(1 << 40).unwrap();
    }

    /// WHY: reading a large old file or syncing a new one can take longer than the
    /// timeout. The peer waits for this side then. The first wait after it must not
    /// end a good copy.
    #[test]
    fn time_spent_on_local_work_does_not_count() {
        let mut waits = Waits::new(Some(5), "Receiver");
        waits.timeout.mark_io();
        waits.pass(100);
        waits.empty_wait(3).unwrap();
        waits.pass(100);
        let err = waits.empty_wait(3).unwrap_err();
        assert_eq!(TimeoutExpired::idle_secs(&err), Some(6));
    }

    /// WHY: a user stops the program with Ctrl-Z and goes on later. The peer did
    /// nothing wrong, so it gets the rest of the timeout to answer; if it is really
    /// gone the run still ends.
    #[test]
    fn a_wait_in_which_the_process_was_stopped_counts_as_one_wait() {
        let mut waits = Waits::new(Some(5), "Receiver");
        waits.timeout.mark_io();
        waits.empty_wait(100).unwrap();
        waits.empty_wait(3).unwrap_err();
    }

    /// WHY: a daemon tells the client its timeout after the transfer has begun.
    /// The waits must follow it, or a silent daemon holds the client for ever.
    #[test]
    fn an_adopted_timeout_bounds_the_next_waits() {
        let mut waits = Waits::new(None, "Receiver");
        waits.timeout.mark_io();
        waits.timeout.shared_limit().store(4, Ordering::Relaxed);
        assert_eq!(waits.timeout.wait_bound(), Some(Duration::from_secs(2)));
        waits.empty_wait(2).unwrap();
        waits.empty_wait(2).unwrap_err();
    }
}
