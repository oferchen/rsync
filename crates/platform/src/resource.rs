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

/// Returns the calling process's current resident set size in bytes.
///
/// Reads `VmRSS` from `/proc/self/status` on Linux and the task's resident
/// size from `proc_pidinfo(PROC_PIDTASKINFO)` on Apple targets. Returns `None`
/// elsewhere or when the read fails.
#[must_use]
pub fn resident_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kib = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))?
            .trim()
            .strip_suffix("kB")?
            .trim()
            .parse::<u64>()
            .ok()?;
        Some(kib.saturating_mul(1024))
    }
    #[cfg(target_vendor = "apple")]
    {
        apple_resident_bytes()
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        None
    }
}

/// Reads the task's resident size through `proc_pidinfo(PROC_PIDTASKINFO)`.
#[cfg(target_vendor = "apple")]
#[allow(unsafe_code)]
fn apple_resident_bytes() -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>()).ok()?;
    // SAFETY: `info` is a writable buffer of exactly `size` bytes, and
    // `proc_pidinfo` writes at most `size` bytes into it for this flavor.
    let written = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call reported filling all `size` bytes of `info`.
    Some(unsafe { info.assume_init() }.pti_resident_size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Touching a fresh 64 MiB buffer must show up as resident memory: the
    /// RSS regression bench reads growth through this call, so a reader that
    /// ignored the process's pages would report every regression as zero.
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn resident_bytes_grows_after_touching_a_buffer() {
        const LEN: usize = 64 << 20;
        let before = resident_bytes().expect("resident size before");
        let buffer: Vec<u8> = (0..LEN).map(|i| (i % 251) as u8).collect();
        let after = resident_bytes().expect("resident size after");
        assert!(
            after >= before + (LEN as u64) / 2,
            "before={before} after={after}"
        );
        std::hint::black_box(&buffer);
    }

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
