//! Cached runtime probes for Linux-specific kernel capabilities used by the
//! SEC-1 dirfd sandbox.
//!
//! The SEC-1 family of patches replaces path-based `*` syscalls
//! (`open`, `rename`, `link`, `unlink`, ...) with their dirfd-anchored `*at`
//! siblings, preferring the `*2` variants (`openat2`, `renameat2`, ...) when
//! the kernel supports them. Each call site needs to know whether the
//! strict-resolution `openat2(2)` path is available so it can pick the right
//! variant; rather than each site reinventing the probe, this module exposes
//! [`openat2_supported`] as the single source of truth.
//!
//! The module is gated `#[cfg(unix)]` so callers can use the helper without
//! `#[cfg(target_os = "linux")]` branching - on non-Linux Unix targets the
//! probe is a compile-time constant `false`. Windows callers do not use
//! this path at all (see the SEC-1.l audit on NTFS handle-based APIs).

/// Returns `true` when the running kernel supports `openat2(2)` and `false`
/// otherwise.
///
/// On Linux the first invocation issues a no-op
/// `openat2(AT_FDCWD, ".", { resolve: 0 })` syscall and caches the outcome
/// in a [`OnceLock`](std::sync::OnceLock):
///
/// - A non-negative return value (a fresh fd which we close immediately)
///   means the kernel supports the syscall - cache `true`.
/// - `ENOSYS` means the kernel pre-dates Linux 5.6 (or the syscall is
///   blocked by seccomp) - cache `false`.
/// - Any other errno still means the syscall reached the kernel, so the
///   ABI is supported - cache `true`. Callers will see the real errno on
///   their own subsequent invocations.
///
/// Subsequent invocations on Linux read the cached value and skip the
/// syscall. The probe is thread-safe; the first caller wins the
/// `OnceLock::set`, and every later caller observes the same result.
///
/// On non-Linux Unix targets this is a compile-time `false`.
#[must_use]
pub fn openat2_supported() -> bool {
    imp::openat2_supported()
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) use imp::pretend_openat2_is_missing;

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::OnceLock;

    static OPENAT2_AVAILABLE: OnceLock<bool> = OnceLock::new();

    pub(super) fn openat2_supported() -> bool {
        if let Some(cached) = OPENAT2_AVAILABLE.get().copied() {
            return cached;
        }
        let result = probe();
        let _ = OPENAT2_AVAILABLE.set(result);
        // Re-read in case another thread won the race; both writers wrote
        // the same value, so the observed result is stable.
        OPENAT2_AVAILABLE.get().copied().unwrap_or(result)
    }

    /// Makes this process behave as on a kernel older than 5.6. The answer is
    /// kept for the life of the process, so only a test that runs in its own
    /// may ask for it.
    #[cfg(test)]
    pub(crate) fn pretend_openat2_is_missing() {
        assert!(
            !OPENAT2_AVAILABLE.get_or_init(|| false),
            "openat2 was already probed in this process"
        );
    }

    fn probe() -> bool {
        // No-op probe path: "." resolves the current working directory,
        // which is guaranteed to exist for any running process. The kernel
        // returns a fresh fd we close immediately, or `ENOSYS` if the
        // syscall is unavailable.
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};

        !matches!(
            openat2(
                CWD,
                c".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::empty(),
            ),
            Err(rustix::io::Errno::NOSYS)
        )
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub(super) fn openat2_supported() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openat2_supported_returns_bool_without_panic() {
        // Two back-to-back calls exercise both the "no cache yet" path and
        // the "cache hit" path within a single test invocation. Either
        // outcome (true on Linux 5.6+, false elsewhere) is valid; what we
        // assert is the absence of panics and a consistent return value
        // across the two calls.
        let first = openat2_supported();
        let second = openat2_supported();
        assert_eq!(
            first, second,
            "openat2_supported() must return a stable value across calls"
        );
    }

    #[test]
    fn openat2_supported_is_cached() {
        // Hammer the probe from many calls and confirm the cached result
        // never wavers. The probe must not depend on transient kernel
        // state, environment, or call ordering.
        let baseline = openat2_supported();
        for _ in 0..1024 {
            assert_eq!(
                openat2_supported(),
                baseline,
                "openat2_supported() result must be cached and stable"
            );
        }
    }

    #[test]
    fn openat2_supported_is_thread_safe() {
        // Spawn several threads that all race to read the probe. The
        // OnceLock-backed cache must serialise the first writer and let
        // every other thread observe the same outcome.
        let baseline = openat2_supported();
        let handles: Vec<_> = (0..8)
            .map(|_| std::thread::spawn(openat2_supported))
            .collect();
        for handle in handles {
            let observed = handle.join().expect("probe thread panicked");
            assert_eq!(
                observed, baseline,
                "openat2_supported() must agree across threads"
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn openat2_supported_is_false_on_non_linux() {
        // Non-Linux Unix targets (macOS, *BSD, illumos) do not implement
        // `openat2(2)`. The helper must short-circuit to `false` without
        // any syscall traffic.
        assert!(!openat2_supported());
    }
}
