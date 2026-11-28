// Seccomp BPF allowlist for the daemon worker.
//
// Deviation from upstream: rsync installs no seccomp filter. This layers a
// kernel-enforced syscall allowlist above the Landlock LSM defense. Landlock denies path-based syscalls with EACCES; seccomp
// denies out-of-scope syscalls before the kernel ever consults the LSM
// stack.
//
// Default action is `Errno(EPERM)`, not `KillProcess`. Upstream rsync
// ships no seccomp at all, so oc's hardening must never make a legitimate
// transfer *more* fragile than upstream: a `KillProcess` default turns
// any allowlist gap into a fatal SIGSYS that - because `KILL_PROCESS`
// targets the whole thread group - tears down the entire daemon and RSTs
// every concurrent connection, the exact residual observed under full-CI
// concurrency (a rare, load-triggered `restart_syscall` from a signal-
// interrupted blocking call killed the worker mid-transfer). `Errno`
// preserves the hardening intent - a disallowed syscall still does NOT
// execute, so an attacker who hijacks the worker still cannot `execve`/
// `ptrace`/`mount`/etc. - while a benign, unanticipated syscall from a
// valid transfer degrades to a syscall error surfaced through normal I/O
// error handling instead of crashing the daemon. This matches the
// industry-standard container seccomp posture (Docker, Podman, and
// containerd all default to `SCMP_ACT_ERRNO(EPERM)`).
//
// See `docs/design/lsm-seccomp-allowlist.md` for the per-syscall
// justification. Enabled by default when the `daemon-seccomp` feature
// is compiled in; opt out with `OC_RSYNC_NO_SECCOMP=1`. Default
// builds (without the feature) compile the no-op stub below so the
// wire-in at `module_access/transfer.rs` does not need `#[cfg]`
// branching at the call site.
//
// Scope: the filter is only installed on TCP daemon worker threads.
// Stdio daemon sessions (`--server --daemon` spawned by lsh.sh / SSH)
// are the entire process, so a process-scoped filter would restrict
// post-transfer cleanup and the exit path. The wire-in at
// `engage_seccomp_sandbox` skips stdio sessions.

/// Outcome of [`apply_worker_seccomp_filter`].
#[derive(Debug)]
pub enum SeccompOutcome {
    /// Filter installed; the calling thread now fails unlisted syscalls
    /// with `EPERM` (default action `SECCOMP_RET_ERRNO`).
    #[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
    Installed,
    /// Build target is not one of the supported architectures, or the
    /// running kernel rejected the filter. Daemon should log and continue
    /// with Landlock as the sole layer.
    Unavailable,
    /// Filter construction or installation failed even though the build
    /// supports seccomp. The daemon must treat this as a fatal worker
    /// error - the intended sandbox did not engage.
    #[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
    Error(io::Error),
}

/// Applies the worker seccomp filter to the calling thread.
///
/// Call this at the same post-fork point as Landlock: after `chroot`,
/// after privilege drop, after daemon-filter rules are loaded into
/// memory, before any client-controlled data is parsed. The filter is
/// per-thread; the parent `accept(2)` loop is not affected.
///
/// On supported architectures (`x86_64`, `aarch64`) the call returns
/// [`SeccompOutcome::Installed`] on success. On other architectures and
/// on builds where the `daemon-seccomp` feature is off the call returns
/// [`SeccompOutcome::Unavailable`] without touching kernel state.
///
/// **Scope restriction:** only call this on TCP daemon worker threads,
/// never on stdio daemon sessions. Stdio sessions run as the entire
/// process (spawned by `lsh.sh` / SSH with `--server --daemon`), so a
/// process-scoped seccomp filter would restrict post-transfer cleanup
/// and the exit path. The caller (`engage_seccomp_sandbox`) enforces
/// this by checking `DaemonStream::is_stdio()` before calling here.
#[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
pub fn apply_worker_seccomp_filter() -> SeccompOutcome {
    // Default ON when the daemon-seccomp feature is compiled in.
    // Operators can opt out with `OC_RSYNC_NO_SECCOMP=1` if a workload
    // trips a missing syscall (which now surfaces as an `EPERM` I/O error
    // in the transfer, not a crash - see the module header on the
    // non-lethal default).
    if seccomp_runtime_disabled() {
        return SeccompOutcome::Unavailable;
    }
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompFilter, SeccompRule, TargetArch, apply_filter,
    };
    use std::collections::BTreeMap;

    let arch = if cfg!(target_arch = "x86_64") {
        TargetArch::x86_64
    } else if cfg!(target_arch = "aarch64") {
        TargetArch::aarch64
    } else {
        return SeccompOutcome::Unavailable;
    };

    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for sysno in worker_seccomp_allowlist() {
        rules.insert(sysno, Vec::new());
    }

    let filter = match SeccompFilter::new(
        rules,
        // Mismatched syscall: fail it with EPERM instead of killing the
        // process. The syscall never executes (attack surface identical to
        // a kill default), but a benign, unanticipated syscall from a valid
        // transfer degrades to an errno the daemon can surface through its
        // normal error path rather than a whole-daemon SIGSYS that RSTs
        // every concurrent connection. See the module header for the
        // upstream-fidelity rationale.
        SeccompAction::Errno(fast_io::errno::EPERM as u32),
        // Matched syscall: allow it through unconditionally. Argument-
        // level conditions are out of scope for the first cut; tightening
        // is deferred until the allowlist itself bakes.
        SeccompAction::Allow,
        arch,
    ) {
        Ok(f) => f,
        Err(err) => return SeccompOutcome::Error(io::Error::other(err.to_string())),
    };

    let prog: BpfProgram = match filter.try_into() {
        Ok(p) => p,
        Err(err) => return SeccompOutcome::Error(io::Error::other(err.to_string())),
    };

    match apply_filter(&prog) {
        Ok(()) => SeccompOutcome::Installed,
        Err(err) => SeccompOutcome::Error(io::Error::other(err.to_string())),
    }
}

/// No-op stub for non-Linux targets and builds without the
/// `daemon-seccomp` feature. Mirrors the Landlock stub pattern so the
/// wire-in at `module_access/transfer.rs` does not need `#[cfg]`
/// branches.
#[cfg(not(all(target_os = "linux", feature = "daemon-seccomp")))]
pub fn apply_worker_seccomp_filter() -> SeccompOutcome {
    SeccompOutcome::Unavailable
}

/// The worker allowlist, kept in `platform::seccomp` with the syscall
/// numbers it lists.
#[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
pub use platform::seccomp::worker_seccomp_allowlist;

/// Operator-driven runtime opt-out for the worker seccomp filter.
///
/// The filter is ON by default when the `daemon-seccomp` feature is
/// compiled in; `OC_RSYNC_NO_SECCOMP=1` or `OC_RSYNC_DAEMON_SECCOMP=0`
/// disables it. [`SandboxLayer`] owns the variable names and the parsing
/// for both kernel sandbox layers, so Landlock and seccomp cannot drift
/// apart on what counts as an opt-out.
///
/// The wire-in (`engage_seccomp_sandbox`) checks the same predicate so it
/// can log the operator's decision by name. This second check keeps the
/// opt-out honoured for direct callers of
/// [`apply_worker_seccomp_filter`] that never reach the wire-in.
#[cfg(all(target_os = "linux", feature = "daemon-seccomp"))]
fn seccomp_runtime_disabled() -> bool {
    SandboxLayer::Seccomp.operator_optout_var().is_some()
}

#[cfg(all(target_os = "linux", feature = "daemon-seccomp", test))]
mod seccomp_tests {
    use super::*;
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, SeccompRule, TargetArch};
    use std::collections::BTreeMap;

    #[test]
    fn filter_builds_without_error() {
        // Construct (but do not install) the filter on whatever
        // architecture the test binary runs on. If SeccompFilter::new
        // accepts the rule map and the BPF compiler accepts the filter,
        // installation on a supported kernel will not fail on shape.
        let arch = if cfg!(target_arch = "x86_64") {
            TargetArch::x86_64
        } else if cfg!(target_arch = "aarch64") {
            TargetArch::aarch64
        } else {
            eprintln!("seccomp filter build skipped: unsupported test arch");
            return;
        };
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        for sysno in worker_seccomp_allowlist() {
            rules.insert(sysno, Vec::new());
        }
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Errno(fast_io::errno::EPERM as u32),
            SeccompAction::Allow,
            arch,
        )
        .expect("filter construction must succeed");
        let _prog: BpfProgram = filter.try_into().expect("BPF compilation must succeed");
    }

    // The kernel-side install + SIGSYS assertion lives in
    // `tests/seccomp_worker_filter.rs` so it can fork a child and observe
    // the killed exit status without affecting the test harness thread.
}
