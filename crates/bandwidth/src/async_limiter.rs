//! Async leaky bucket rate limiter using tokio's time facilities.
//!
//! Provides [`AsyncRateLimiter`], a `Send + Sync` bandwidth limiter for use in
//! async contexts. Tokens accumulate at the configured byte-per-second rate up
//! to a burst capacity equal to one second's worth of bytes. When a caller
//! consumes more tokens than are available, the method sleeps until enough
//! tokens have accumulated.
//!
//! Deviation from upstream: an oc-only token bucket with a one-second burst;
//! upstream's only pacing model is the debt-based `io.c:sleep_for_bwlimit()`.

use std::num::NonZeroU64;

use tokio::time::{Duration, Instant};

/// Async leaky bucket rate limiter for bandwidth throttling in tokio tasks.
///
/// Tokens accumulate at `bytes_per_second` up to a burst capacity equal to one
/// second's worth of tokens. Calling [`consume`](Self::consume) drains tokens;
/// if insufficient tokens exist the method yields to the tokio runtime until
/// enough have accumulated.
///
/// # Examples
///
/// ```no_run
/// # async fn example() {
/// use bandwidth::AsyncRateLimiter;
///
/// let mut limiter = AsyncRateLimiter::new(1_048_576); // 1 MiB/s
/// limiter.consume(4096).await;
/// # }
/// ```
pub struct AsyncRateLimiter {
    /// Bytes-per-second rate.
    rate: NonZeroU64,
    /// Maximum tokens that can accumulate (one second's worth).
    burst: u64,
    /// Currently available tokens.
    tokens: u64,
    /// Last time tokens were replenished.
    last_replenish: Instant,
}

impl AsyncRateLimiter {
    /// Creates a new rate limiter with the specified bytes-per-second rate.
    ///
    /// The burst capacity is set to one second's worth of tokens, and the
    /// bucket starts full. A rate of zero is not accepted - the caller must
    /// provide a positive rate.
    ///
    /// # Panics
    ///
    /// Panics if `bytes_per_second` is zero.
    #[must_use]
    pub fn new(bytes_per_second: u64) -> Self {
        let rate =
            NonZeroU64::new(bytes_per_second).expect("bytes_per_second must be greater than zero");
        let burst = rate.get();
        Self {
            rate,
            burst,
            tokens: burst,
            last_replenish: Instant::now(),
        }
    }

    /// Consumes the specified number of bytes, sleeping if the rate would be
    /// exceeded.
    ///
    /// Tokens are first replenished based on elapsed time since the last call.
    /// If the available tokens are insufficient, the method sleeps until enough
    /// tokens have accumulated to cover the request.
    ///
    /// A request larger than the burst capacity is handled in a single sleep -
    /// the method calculates the total time needed and waits accordingly.
    pub async fn consume(&mut self, bytes: u64) {
        self.replenish();

        if bytes == 0 {
            return;
        }

        if self.tokens >= bytes {
            self.tokens -= bytes;
            return;
        }

        let deficit = bytes - self.tokens;
        self.tokens = 0;

        let sleep_nanos = u128::from(deficit) * 1_000_000_000 / u128::from(self.rate.get());
        let sleep_duration = Duration::from_nanos(sleep_nanos as u64);

        tokio::time::sleep(sleep_duration).await;

        // Replenish uses elapsed wall-clock time, which includes the sleep,
        // so any drift beyond the target also generates tokens.
        self.replenish();
    }

    /// Resets the token bucket to full capacity without changing the rate.
    pub fn reset(&mut self) {
        self.tokens = self.burst;
        self.last_replenish = Instant::now();
    }

    /// Changes the rate to a new bytes-per-second value.
    ///
    /// The burst capacity is updated to match the new rate. Existing tokens
    /// are clamped to the new burst capacity. The replenish timestamp is
    /// updated so accumulated time is not lost.
    ///
    /// # Panics
    ///
    /// Panics if `bytes_per_second` is zero.
    pub fn set_rate(&mut self, bytes_per_second: u64) {
        let rate =
            NonZeroU64::new(bytes_per_second).expect("bytes_per_second must be greater than zero");
        // Drain accumulated tokens under the old rate before swapping it in,
        // otherwise the rate change would silently discard prior allowance.
        self.replenish();
        self.rate = rate;
        self.burst = rate.get();
        self.tokens = self.tokens.min(self.burst);
    }

    /// Configured bytes-per-second limit.
    #[inline]
    #[must_use]
    pub const fn rate(&self) -> u64 {
        self.rate.get()
    }

    /// Maximum token accumulation before capping.
    #[inline]
    #[must_use]
    pub const fn burst_capacity(&self) -> u64 {
        self.burst
    }

    /// Tokens currently available for consumption.
    #[inline]
    #[must_use]
    pub const fn available_tokens(&self) -> u64 {
        self.tokens
    }

    /// Replenishes tokens based on elapsed time since the last replenish.
    fn replenish(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_replenish);
        self.last_replenish = now;

        // Compute in nanoseconds to keep precision for sub-second elapsed windows.
        let elapsed_nanos = elapsed.as_nanos();
        let earned = (elapsed_nanos * u128::from(self.rate.get())) / 1_000_000_000;
        let earned = earned.min(u128::from(u64::MAX)) as u64;

        self.tokens = self.tokens.saturating_add(earned).min(self.burst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn new_starts_with_full_bucket() {
        let limiter = AsyncRateLimiter::new(1000);
        assert_eq!(limiter.rate(), 1000);
        assert_eq!(limiter.burst_capacity(), 1000);
        assert_eq!(limiter.available_tokens(), 1000);
    }

    #[tokio::test(start_paused = true)]
    async fn consume_zero_is_noop() {
        let mut limiter = AsyncRateLimiter::new(1000);
        limiter.consume(0).await;
        assert_eq!(limiter.available_tokens(), 1000);
    }

    #[tokio::test(start_paused = true)]
    async fn consume_within_budget_does_not_sleep() {
        let mut limiter = AsyncRateLimiter::new(10_000);
        let start = Instant::now();
        limiter.consume(5_000).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(limiter.available_tokens(), 5_000);
    }

    #[tokio::test(start_paused = true)]
    async fn consume_exceeding_budget_sleeps() {
        let mut limiter = AsyncRateLimiter::new(10_000);
        // Drain the bucket.
        limiter.consume(10_000).await;
        // Now consuming more should cause a sleep.
        let start = Instant::now();
        limiter.consume(1_000).await;
        // 1000 bytes owed at 10000 B/s.
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn reset_refills_bucket() {
        let mut limiter = AsyncRateLimiter::new(1000);
        limiter.consume(1000).await;
        assert_eq!(limiter.available_tokens(), 0);
        limiter.reset();
        assert_eq!(limiter.available_tokens(), 1000);
    }

    #[tokio::test(start_paused = true)]
    async fn set_rate_updates_burst_and_clamps_tokens() {
        let mut limiter = AsyncRateLimiter::new(1000);
        // Start with 1000 tokens. Lower rate to 500.
        limiter.set_rate(500);
        assert_eq!(limiter.rate(), 500);
        assert_eq!(limiter.burst_capacity(), 500);
        assert_eq!(limiter.available_tokens(), 500);
    }

    #[tokio::test(start_paused = true)]
    async fn set_rate_increases_burst() {
        let mut limiter = AsyncRateLimiter::new(500);
        limiter.set_rate(2000);
        assert_eq!(limiter.rate(), 2000);
        assert_eq!(limiter.burst_capacity(), 2000);
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "bytes_per_second must be greater than zero")]
    async fn new_with_zero_rate_panics() {
        let _limiter = AsyncRateLimiter::new(0);
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "bytes_per_second must be greater than zero")]
    async fn set_rate_zero_panics() {
        let mut limiter = AsyncRateLimiter::new(1000);
        limiter.set_rate(0);
    }

    #[tokio::test(start_paused = true)]
    async fn multiple_small_consumes_accumulate() {
        let mut limiter = AsyncRateLimiter::new(10_000);
        // Consume in small chunks until budget is exhausted.
        for _ in 0..10 {
            limiter.consume(1_000).await;
        }
        // Next consume should require a sleep.
        let start = Instant::now();
        limiter.consume(1_000).await;
        assert_eq!(start.elapsed(), Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn large_consume_beyond_burst_works() {
        // Request more than burst capacity in one call.
        let mut limiter = AsyncRateLimiter::new(10_000);
        let start = Instant::now();
        // 20_000 bytes at 10_000 bytes/s = 2 seconds, but bucket starts full
        // with 10_000 tokens, so deficit is 10_000 = 1 second sleep.
        limiter.consume(20_000).await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn tokens_replenish_over_time() {
        let mut limiter = AsyncRateLimiter::new(10_000);
        // Drain the bucket.
        limiter.consume(10_000).await;
        assert_eq!(limiter.available_tokens(), 0);
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Force replenish via a zero-byte consume.
        limiter.consume(0).await;
        assert_eq!(limiter.available_tokens(), 5_000);
    }

    #[tokio::test(start_paused = true)]
    async fn burst_caps_token_accumulation() {
        let mut limiter = AsyncRateLimiter::new(1_000);
        limiter.consume(500).await;
        // 2 s would earn 2000 tokens uncapped; the bucket holds one second.
        tokio::time::sleep(Duration::from_secs(2)).await;
        limiter.consume(0).await;
        assert_eq!(limiter.available_tokens(), 1_000);
    }

    /// Verifies the type is `Send + Sync` at compile time.
    const _: () = {
        const fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AsyncRateLimiter>();
    };
}
