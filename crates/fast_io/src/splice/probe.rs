//! Kernel-capability detection for `splice(2)`.

#[cfg(target_os = "linux")]
use std::sync::OnceLock;

/// Whether `splice` is supported on this kernel. Cached after first probe.
#[cfg(target_os = "linux")]
static SPLICE_SUPPORTED: OnceLock<bool> = OnceLock::new();

/// Returns whether `splice(2)` is available on the current system.
///
/// The result is probed once and cached for the lifetime of the process.
/// On non-Linux platforms, always returns `false`.
pub fn is_splice_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        *SPLICE_SUPPORTED.get_or_init(probe_splice_support)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Returns whether `splice(2)` is available and not disabled by `policy`.
///
/// Combines [`is_splice_available`] with the
/// [`ZeroCopyPolicy`](crate::ZeroCopyPolicy) gate. Returns `false` when
/// the policy is [`ZeroCopyPolicy::Disabled`](crate::ZeroCopyPolicy::Disabled)
/// regardless of kernel support, so callers can opt out of zero-copy
/// transfer paths via `--no-zero-copy`.
#[must_use]
pub fn is_splice_enabled(policy: crate::ZeroCopyPolicy) -> bool {
    !matches!(policy, crate::ZeroCopyPolicy::Disabled) && is_splice_available()
}

/// Probes splice support by creating a pipe pair and attempting a zero-length splice.
///
/// This detects kernels or seccomp profiles that block `splice(2)`.
#[cfg(target_os = "linux")]
fn probe_splice_support() -> bool {
    let Ok(pipe) = super::SplicePipe::new() else {
        return false;
    };
    // A zero-length splice from the pipe's read end to its write end moves
    // nothing but fails with ENOSYS where the syscall is missing or blocked by
    // seccomp. EAGAIN still proves the syscall exists.
    matches!(
        rustix::pipe::splice(
            pipe.read_fd(),
            None,
            pipe.write_fd(),
            None,
            0,
            rustix::pipe::SpliceFlags::empty()
        ),
        Ok(_) | Err(rustix::io::Errno::AGAIN)
    )
}
