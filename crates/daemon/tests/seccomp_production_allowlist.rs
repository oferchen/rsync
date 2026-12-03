//! Integration test for the production daemon worker seccomp allowlist.
//!
//! Verifies that the allowlist published by the daemon crate covers the
//! syscalls a clean transfer issues on the writable surface that the
//! worker actually touches post-fork. Strategy:
//!
//! 1. Fork a child process so the test harness thread is unaffected.
//! 2. Build the production allowlist via the daemon crate's
//!    `worker_seccomp_allowlist()` accessor.
//! 3. Install the filter with the production `Errno(EPERM)` default
//!    action - identical to the production wire-in.
//! 4. Exercise a representative slice of file / metadata / process
//!    syscalls that a daemon transfer touches in steady state. Network
//!    socket creation is intentionally NOT exercised here: in production
//!    the worker inherits the accepted socket fd from the parent and
//!    never calls `socket(2)` / `connect(2)`.
//! 5. Exit cleanly. A missing allow-listed syscall would fail with EPERM
//!    and surface as a non-zero exit code in the parent.
//!
//! Gated on `cfg(all(target_os = "linux", feature = "daemon-seccomp"))`.

#![cfg(all(target_os = "linux", feature = "daemon-seccomp"))]

use daemon::seccomp_test_support::{
    SeccompOutcome, apply_worker_seccomp_filter, worker_seccomp_allowlist,
};
use platform::session_fork::{ChildEnd, ForkSide, exit_child, fork_session, wait_for_child};
use std::fs;
use tempfile::TempDir;

/// Forks a child, runs `body` in it and returns how the child ended.
///
/// The child leaves through `exit_child` (`_exit`), skipping at-exit
/// handlers that could issue syscalls outside the filter.
fn fork_run(body: impl FnOnce() -> i32) -> ChildEnd {
    match fork_session().expect("fork failed") {
        ForkSide::Child => exit_child(body()),
        ForkSide::Parent { child_pid } => wait_for_child(child_pid).expect("waitpid failed"),
    }
}

#[test]
fn production_allowlist_covers_a_clean_transfer_slice() {
    // Pre-fork setup: create a temp dir and a basis file. Doing this
    // before the fork keeps the child's path simple (no setup-related
    // syscalls outside the allowlist).
    let tmp = TempDir::new().expect("tempdir");
    let basis_path = tmp.path().join("basis.txt");
    fs::write(&basis_path, vec![0xAB; 4096]).expect("write basis");
    let target_path = tmp.path().join("target.txt");

    let basis_path_for_child = basis_path.clone();
    let target_path_for_child = target_path.clone();

    let end = fork_run(|| {
        // 1. Install the production filter. Identical to what
        //    `engage_seccomp_sandbox` does at the daemon's post-fork
        //    point.
        match apply_worker_seccomp_filter() {
            SeccompOutcome::Installed => {}
            SeccompOutcome::Unavailable => return 77, // skip
            SeccompOutcome::Error(_) => return 78,
        }

        // 2. File read slice: open the basis, stat it, read the bytes,
        //    close. Covers openat, fstat / statx, read, close.
        let bytes = match fs::read(&basis_path_for_child) {
            Ok(b) => b,
            Err(_) => return 10,
        };
        if bytes.len() != 4096 {
            return 11;
        }

        // 3. File write slice: create a target file, write to it,
        //    close. Covers openat (O_CREAT), write, close.
        if fs::write(&target_path_for_child, &bytes).is_err() {
            return 12;
        }

        // 4. Metadata slice: stat the target, read its modified-time.
        //    Covers fstatat / statx.
        let meta = match fs::metadata(&target_path_for_child) {
            Ok(m) => m,
            Err(_) => return 13,
        };
        if meta.len() != 4096 {
            return 14;
        }

        // 5. Time / random / futex slice: take a timestamp, draw some
        //    randomness, lock a mutex. Covers clock_gettime, getrandom,
        //    futex.
        let _ = std::time::Instant::now();
        let mut buf = [0u8; 16];
        if getrandom::fill(&mut buf).is_err() {
            return 30;
        }
        let m = std::sync::Mutex::new(0u32);
        *m.lock().unwrap() = 1;

        0
    });

    let code = match end {
        ChildEnd::Signalled(sig) => panic!(
            "production allowlist trapped SIGSYS (signal {sig}) during clean-transfer slice - missing syscall",
        ),
        ChildEnd::Exited(code) => code,
    };
    if code == 77 {
        eprintln!("seccomp filter unavailable in this build/kernel; skipping");
        return;
    }
    assert_eq!(
        code, 0,
        "clean-transfer slice failed with exit code {code} - check allowlist",
    );
}

#[test]
fn unlisted_syscall_fails_eperm_without_killing_the_process() {
    // Intent: upstream rsync has no seccomp, so oc's hardening must never
    // make a legitimate transfer more fragile than upstream. The default
    // action is `Errno(EPERM)`, not `KillProcess`: an unanticipated
    // syscall is denied (never executes) but the worker - and therefore
    // the whole daemon and every concurrent connection - stays alive. A
    // regression back to a lethal default would let one rare, benign
    // syscall RST every in-flight transfer, which is the bug this guards.
    let tmp = TempDir::new().expect("tempdir");
    let lock_path = tmp.path().join("lock");
    let lock_file = fs::File::create(&lock_path).expect("create lock file");

    let end = fork_run(|| {
        match apply_worker_seccomp_filter() {
            SeccompOutcome::Installed => {}
            SeccompOutcome::Unavailable => return 77, // skip
            SeccompOutcome::Error(_) => return 78,
        }

        // `flock` is absent from the production allowlist and always
        // succeeds on a fresh private file, so only the filter can make it
        // fail. Under an `Errno(EPERM)` default it returns EPERM and
        // execution continues; under a kill default the process dies here.
        match lock_file.lock() {
            Ok(()) => 20, // syscall unexpectedly succeeded - not denied
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => 0,
            Err(_) => 21, // denied, but with the wrong errno
        }
    });

    let code = match end {
        ChildEnd::Signalled(sig) => panic!(
            "production filter killed the process (signal {sig}) on an unlisted syscall - default action must be non-lethal Errno(EPERM)",
        ),
        ChildEnd::Exited(code) => code,
    };
    if code == 77 {
        eprintln!("seccomp filter unavailable in this build/kernel; skipping");
        return;
    }
    assert_eq!(
        code, 0,
        "unlisted syscall must fail with EPERM and leave the process alive (exit code {code})",
    );
}

#[test]
fn allowlist_is_a_concrete_set() {
    // Sanity: the production allowlist must round-trip through the same
    // public accessor the integration child uses.
    let list = worker_seccomp_allowlist();
    assert!(!list.is_empty());
    assert!(list.binary_search(&libc::SYS_openat).is_ok());
    assert!(list.binary_search(&libc::SYS_close).is_ok());
    assert!(list.binary_search(&libc::SYS_futex).is_ok());
}
