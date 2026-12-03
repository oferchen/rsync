//! Process resource limits and usage (Unix only).
//!
//! upstream: `main.c:1824-1839` `raise_fd_limit()` reads and writes
//! `RLIMIT_NOFILE` with `getrlimit`/`setrlimit`.

use std::io;

/// A process's open-file limit; `None` encodes `RLIM_INFINITY`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NofileLimit {
    /// Soft limit, enforced by the kernel.
    pub current: Option<u64>,
    /// Hard limit, the ceiling for the soft limit.
    pub maximum: Option<u64>,
}

/// Returns the calling process's `RLIMIT_NOFILE`.
#[must_use]
pub fn nofile_limit() -> NofileLimit {
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    NofileLimit {
        current: limit.current,
        maximum: limit.maximum,
    }
}

/// Sets the calling process's `RLIMIT_NOFILE`, returning the OS error unchanged.
pub fn set_nofile_limit(limit: NofileLimit) -> io::Result<()> {
    rustix::process::setrlimit(
        rustix::process::Resource::Nofile,
        rustix::process::Rlimit {
            current: limit.current,
            maximum: limit.maximum,
        },
    )
    .map_err(io::Error::from)
}

/// Returns the calling process's peak resident set size in bytes, from
/// `getrusage(RUSAGE_SELF).ru_maxrss`.
///
/// The kernel reports `ru_maxrss` in KiB on Linux and the BSDs and in bytes
/// on Apple targets; this normalises both to bytes. Returns `None` when the
/// call fails or the kernel reports no value.
#[must_use]
pub fn peak_rss_bytes() -> Option<u64> {
    use nix::sys::resource::{UsageWho, getrusage};

    let raw = u64::try_from(getrusage(UsageWho::RUSAGE_SELF).ok()?.max_rss()).ok()?;
    if raw == 0 {
        return None;
    }
    let unit = if cfg!(target_vendor = "apple") {
        1
    } else {
        1024
    };
    Some(raw.saturating_mul(unit))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A soft limit written through the wrapper must be the one read back,
    /// and asking for more than the hard limit must fail rather than clamp:
    /// `raise_fd_limit()` relies on both to stay raise-only and clamped.
    #[test]
    fn set_nofile_limit_round_trips_and_refuses_past_the_hard_limit() {
        let original = nofile_limit();
        let lowered = NofileLimit {
            current: Some(64),
            maximum: original.maximum,
        };
        set_nofile_limit(lowered).expect("lowering the soft limit is permitted");
        assert_eq!(nofile_limit(), lowered);

        if let Some(hard) = original.maximum {
            let past = NofileLimit {
                current: Some(hard + 1),
                maximum: original.maximum,
            };
            assert!(set_nofile_limit(past).is_err(), "soft above hard must fail");
        }
        set_nofile_limit(original).expect("restore");
    }

    /// After touching a 64 MiB buffer the peak must be at least that many
    /// bytes and well under 1 TiB: reading KiB as bytes (or bytes as KiB on
    /// Apple) misses one of the bounds by a factor of 1024.
    #[test]
    fn peak_rss_bytes_reports_bytes_after_touching_a_buffer() {
        const SIZE: usize = 64 << 20;
        let buf = vec![1u8; SIZE];
        std::hint::black_box(&buf);
        let peak = peak_rss_bytes().expect("getrusage reports a peak");
        assert!(
            peak >= SIZE as u64,
            "peak {peak} below the touched {SIZE} bytes"
        );
        assert!(peak < 1 << 40, "peak {peak} is not in bytes");
    }
}
