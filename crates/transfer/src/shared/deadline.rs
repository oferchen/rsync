//! Deadline enforcement for `--stop-at` / `--stop-after` / `--time-limit`.
//!
//! Converts the wall-clock `SystemTime` deadline from `ServerConfig::stop_at`
//! into a monotonic `Instant` that can be cheaply compared without syscalls.
//! The connection's transport core checks it on every read, write and wait, so
//! a transfer stops inside a file, as it does upstream.
//!
//! # Upstream Reference
//!
//! - `options.c:175` - `stop_at_utime` global, set from the options at `options.c:2324-2346`
//! - `io.c:1013-1015 perform_io()` - "stopping at requested limit" and `RERR_TIMEOUT`

use std::io;
use std::time::{Duration, Instant, SystemTime};

/// The transfer reached its `--stop-at` / `--stop-after` time.
///
/// Carried as the source of a [`io::ErrorKind::TimedOut`] error, so it is
/// graded `RERR_TIMEOUT` but can be told from an expired `--timeout`.
#[derive(Debug, thiserror::Error)]
#[error("stopping at requested limit")]
pub struct StopTimeReached;

/// Whether `error` is the one a transfer ends with at its stop time.
#[must_use]
pub fn is_stop_time_reached(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<StopTimeReached>().is_some())
}

/// Monotonic deadline derived from a wall-clock `SystemTime`.
///
/// Created once at transfer start and checked on every transport operation.
/// Using `Instant` avoids repeated `SystemTime::now()` calls which may involve
/// syscalls on some platforms.
#[derive(Debug, Clone, Copy)]
pub struct TransferDeadline {
    /// Monotonic instant at which the transfer should stop.
    instant: Instant,
}

impl TransferDeadline {
    /// Creates a deadline from a wall-clock `SystemTime`.
    ///
    /// A deadline already in the past triggers immediately.
    pub fn from_system_time(deadline: SystemTime) -> Self {
        let instant = match deadline.duration_since(SystemTime::now()) {
            Ok(remaining) => Instant::now() + remaining,
            Err(_) => Instant::now(), // Already past
        };
        Self { instant }
    }

    /// A deadline at `instant`, for tests that run on a clock of their own.
    #[cfg(test)]
    pub(crate) const fn at(instant: Instant) -> Self {
        Self { instant }
    }

    /// Returns `true` if the deadline has been reached at `now`.
    #[must_use]
    pub fn is_reached(&self, now: Instant) -> bool {
        now >= self.instant
    }

    /// Time left at `now`; zero once the deadline has been reached.
    #[must_use]
    pub fn remaining(&self, now: Instant) -> Duration {
        self.instant.saturating_duration_since(now)
    }

    /// Returns an I/O error indicating the deadline was reached.
    ///
    /// The error uses `TimedOut` kind with upstream's message (`io.c:1014`).
    /// Exit code 30 (`RERR_TIMEOUT`) is mapped by the caller.
    pub fn as_io_error() -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, StopTimeReached)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn from_system_time_future_returns_some() {
        let future = SystemTime::now() + Duration::from_secs(3600);
        let deadline = TransferDeadline::from_system_time(future);
        assert!(!deadline.is_reached(Instant::now()));
    }

    #[test]
    fn from_system_time_past_returns_reached() {
        let past = SystemTime::now() - Duration::from_secs(1);
        let deadline = TransferDeadline::from_system_time(past);
        assert!(deadline.is_reached(Instant::now()));
    }

    #[test]
    fn as_io_error_is_timed_out() {
        let err = TransferDeadline::as_io_error();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("stopping at requested limit"));
        assert!(is_stop_time_reached(&err));
        assert!(!is_stop_time_reached(&io::ErrorKind::TimedOut.into()));
    }

    #[test]
    fn deadline_debug_format() {
        let future = SystemTime::now() + Duration::from_secs(60);
        let deadline = TransferDeadline::from_system_time(future);
        let debug = format!("{deadline:?}");
        assert!(debug.contains("TransferDeadline"));
    }

    #[test]
    fn deadline_clone() {
        let future = SystemTime::now() + Duration::from_secs(60);
        let deadline = TransferDeadline::from_system_time(future);
        let cloned = deadline;
        assert!(!cloned.is_reached(Instant::now()));
    }
}
