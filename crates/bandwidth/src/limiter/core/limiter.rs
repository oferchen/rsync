//! Core token-bucket bandwidth limiter.
//!
//! The algorithm mirrors upstream rsync's `io.c:sleep_for_bwlimit()`. Each
//! call to [`BandwidthLimiter::register`] accumulates byte debt, subtracts
//! the time-based allowance elapsed since the previous call, and sleeps when
//! the outstanding debt exceeds the minimum sleep threshold
//! (`MINIMUM_SLEEP_MICROS`).

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use super::super::{
    MICROS_PER_SECOND, MINIMUM_SLEEP_MICROS, duration_from_microseconds, sleep_for,
};
use super::write_max::calculate_write_max;

/// Token-bucket style bandwidth limiter that mirrors upstream rsync's pacing rules.
///
/// Each call to [`register`](Self::register) accumulates byte debt. The limiter
/// subtracts a time-based allowance (proportional to the configured rate) for
/// the wall-clock time elapsed since the previous call. When outstanding debt
/// exceeds a minimum threshold, the limiter sleeps to keep the transfer at or
/// below the target byte-per-second rate.
///
/// The chunk size returned by [`write_max_bytes`](Self::write_max_bytes) scales
/// linearly with the rate so that pacing sleeps remain short and responsive,
/// matching the `bwlimit_writemax = bwlimit * 128` formula in upstream rsync.
///
/// upstream: io.c:sleep_for_bwlimit()
#[doc(alias = "--bwlimit")]
#[derive(Clone, Debug)]
pub struct BandwidthLimiter {
    limit_bytes: NonZeroU64,
    write_max: usize,
    total_written: u128,
    last_instant: Option<Instant>,
    simulated_elapsed_us: u128,
}

impl BandwidthLimiter {
    /// Constructs a new limiter from the supplied byte-per-second rate.
    /// upstream: io.c:sleep_for_bwlimit() - statics `total_written` and `prior_tv` start zeroed
    #[must_use]
    pub fn new(limit: NonZeroU64) -> Self {
        let write_max = calculate_write_max(limit);

        Self {
            limit_bytes: limit,
            write_max,
            total_written: 0,
            last_instant: None,
            simulated_elapsed_us: 0,
        }
    }

    /// Updates the limiter so a new byte-per-second limit takes effect.
    ///
    /// Recalculates the write-max chunk size for the new rate and resets all
    /// internal accounting (debt, timing, simulated elapsed time) so the new
    /// rate applies immediately without carryover from the previous period.
    /// This is also used when a daemon module overrides the client-supplied
    /// `--bwlimit`.
    /// upstream: options.c:3023-3028 - `daemon_bwlimit` override then `bwlimit_writemax`
    #[doc(alias = "--bwlimit")]
    pub fn update_limit(&mut self, limit: NonZeroU64) {
        let write_max = calculate_write_max(limit);

        self.limit_bytes = limit;
        self.write_max = write_max;
        self.total_written = 0;
        self.last_instant = None;
        self.simulated_elapsed_us = 0;
    }

    /// Resets the limiter while keeping the current configuration.
    ///
    /// Clears accumulated debt and timing state so the next
    /// [`register`](Self::register) call starts a fresh accounting period.
    /// The rate setting is preserved.
    pub const fn reset(&mut self) {
        self.total_written = 0;
        self.last_instant = None;
        self.simulated_elapsed_us = 0;
    }

    /// Configured bytes-per-second transfer cap.
    #[inline]
    #[must_use]
    pub const fn limit_bytes(&self) -> NonZeroU64 {
        self.limit_bytes
    }

    /// Maximum bytes permitted in a single I/O operation.
    ///
    /// The value scales linearly with the configured rate so that pacing
    /// sleeps remain short and responsive. Callers should split writes
    /// larger than this threshold into chunks.
    /// upstream: options.c:3026 - `bwlimit_writemax = (size_t)bwlimit * 128`
    #[inline]
    #[must_use]
    pub const fn write_max_bytes(&self) -> usize {
        self.write_max
    }

    /// Clamps `buffer_len` to [`write_max_bytes`](Self::write_max_bytes) so each
    /// I/O batch stays within the pacing budget.
    ///
    /// Returns the smaller of `buffer_len` and the configured write-max,
    /// guaranteeing at least one byte to prevent zero-length reads.
    #[inline]
    #[must_use]
    pub fn recommended_read_size(&self, buffer_len: usize) -> usize {
        let limit = self.write_max.max(1);
        buffer_len.min(limit)
    }

    /// Records a completed write and sleeps if the accumulated debt exceeds
    /// the minimum threshold.
    ///
    /// The method adds `bytes` to the outstanding debt, subtracts the
    /// time-based allowance for the wall-clock time since the previous call,
    /// and sleeps if the resulting debt represents at least 100 ms of transfer
    /// time. Returns a
    /// [`LimiterSleep`](super::super::LimiterSleep) describing the requested
    /// and actual sleep durations.
    ///
    /// A zero-byte call is a no-op and returns immediately.
    /// upstream: io.c:sleep_for_bwlimit() - debt accumulation and sleep logic
    pub fn register(&mut self, bytes: usize) -> super::super::LimiterSleep {
        self.register_with_clock(bytes, Instant::now)
    }

    /// Records a completed write at `now` without sleeping, and returns how
    /// long to wait before the next one: zero while less than 100 ms are owed.
    ///
    /// For a caller that can do something useful while it waits, such as
    /// reading the peer's input. What it waits - or oversleeps - counts for the
    /// next charge, because every charge deducts the time since the last one.
    /// A zero-byte call is a no-op.
    ///
    /// upstream: io.c:sleep_for_bwlimit() up to its select().
    #[must_use]
    pub fn charge(&mut self, bytes: usize, now: Instant) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        let owed_us = self.charge_micros(bytes, now);
        if owed_us < MINIMUM_SLEEP_MICROS {
            Duration::ZERO
        } else {
            duration_from_microseconds(owed_us)
        }
    }

    /// Adds `bytes` to the debt, deducts what the time since the last write
    /// allows, and returns the microseconds the rest is worth.
    fn charge_micros(&mut self, bytes: usize, now: Instant) -> u128 {
        self.total_written = self.total_written.saturating_add(bytes as u128);

        let bytes_per_second = u128::from(self.limit_bytes.get());

        let mut elapsed_us = self.simulated_elapsed_us;
        if let Some(previous) = self.last_instant {
            let elapsed = now.duration_since(previous);
            let measured = elapsed.as_micros().min(u128::from(u64::MAX));
            elapsed_us = elapsed_us.saturating_add(measured);
        }
        self.simulated_elapsed_us = 0;
        self.last_instant = Some(now);
        if elapsed_us > 0 {
            let allowed = elapsed_us.saturating_mul(bytes_per_second) / MICROS_PER_SECOND;
            self.total_written = self.total_written.saturating_sub(allowed);
        }

        self.total_written.saturating_mul(MICROS_PER_SECOND) / bytes_per_second
    }

    /// [`register`](Self::register) with the clock supplied by the caller.
    ///
    /// `now` is read once before the sleep decision and, when the limiter
    /// sleeps, once after it - the two `gettimeofday()` calls of upstream's
    /// `sleep_for_bwlimit()`. Tests pass a fixed or scripted clock so the debt
    /// arithmetic does not depend on how long the host took between calls.
    pub(crate) fn register_with_clock(
        &mut self,
        bytes: usize,
        mut now: impl FnMut() -> Instant,
    ) -> super::super::LimiterSleep {
        if bytes == 0 {
            return super::super::LimiterSleep::default();
        }

        let start = now();
        let sleep_us = self.charge_micros(bytes, start);

        if sleep_us < MINIMUM_SLEEP_MICROS {
            return super::super::LimiterSleep::default();
        }

        let requested = duration_from_microseconds(sleep_us);
        if !requested.is_zero() {
            sleep_for(requested);
        }

        let end = now();
        let elapsed_us = end
            .checked_duration_since(start)
            .map_or(0, |duration| duration.as_micros().min(u128::from(u64::MAX)));
        // A short sleep leaves the remainder un-slept. It is credited as
        // simulated elapsed time on the next register(), which cancels the
        // `leftover` debt below; this is what lets `cfg(test)` builds (where
        // `sleep_for` only records) behave as if the sleep had happened.
        // Deviation from upstream: io.c:2491 carries the remaining debt and,
        // after an oversleep, a negative `total_written` credit; here
        // undersleep debt is forgiven and oversleep credit is clamped to zero.
        if sleep_us > elapsed_us {
            self.simulated_elapsed_us = sleep_us - elapsed_us;
        }
        let remaining_us = sleep_us.saturating_sub(elapsed_us);
        let bytes_per_second = u128::from(self.limit_bytes.get());
        let leftover = remaining_us.saturating_mul(bytes_per_second) / MICROS_PER_SECOND;

        self.total_written = leftover;
        self.last_instant = Some(end);
        let actual = Duration::from_micros(elapsed_us as u64);
        super::super::LimiterSleep::new(requested, actual)
    }

    #[cfg(test)]
    pub(crate) const fn accumulated_debt_for_testing(&self) -> u128 {
        self.total_written
    }
}
