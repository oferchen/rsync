//! The syscall allowlist for the daemon worker's seccomp filter.
//!
//! Deviation from upstream: rsync installs no seccomp filter. The daemon
//! builds the BPF program from this table (`daemon-seccomp` feature); the
//! table lives here because it is a list of libc syscall numbers, and
//! platform owns the process-level FFI surface. See
//! `docs/design/lsm-seccomp-allowlist.md` for the per-syscall justification.

/// Returns the deduplicated syscall numbers comprising the worker
/// allowlist documented in `docs/design/lsm-seccomp-allowlist.md`.
///
/// Centralised so the unit tests can audit completeness without
/// reconstructing the filter. The list spans four buckets:
///
/// - A: file I/O on the module tree (read/write/open/stat/rename/etc.)
/// - B: network and IPC for the wire protocol
/// - C: process / scheduling / runtime primitives
/// - D: io_uring (additive; harmless when the runtime path is inert)
pub fn worker_seccomp_allowlist() -> Vec<i64> {
    let mut s: Vec<i64> = Vec::new();

    // Bucket A - file I/O on the module tree.
    s.extend([
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_preadv,
        libc::SYS_pwritev,
        libc::SYS_preadv2,
        libc::SYS_pwritev2,
        libc::SYS_openat,
        libc::SYS_openat2,
        libc::SYS_close,
        libc::SYS_close_range,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        // Whether the modes or the daemon's own sandbox refused a filter file.
        // rustix calls `faccessat2`, and `faccessat` where the kernel (before
        // Linux 5.8) answers ENOSYS.
        libc::SYS_faccessat2,
        libc::SYS_faccessat,
        libc::SYS_statx,
        // --remove-source-files asks whether a source whose inode number
        // changed is on FUSE.
        libc::SYS_fstatfs,
        libc::SYS_lseek,
        // SYS_fcntl is required by std::fs::File operations and socket I/O:
        // F_GETFL/F_SETFL toggle non-blocking, F_DUPFD clones descriptors, and
        // F_GETFD/F_SETFD manage CLOEXEC. Without it, the worker dies with
        // SIGSYS the moment a transfer issues its first fcntl - any recursive
        // module listing crashes immediately because the sender's open+read
        // path probes F_GETFL on the source fd. Verified via aarch64
        // audit type=1326 syscall=25 (`__NR3264_fcntl`) on a
        // `rsync rsync://host/module` recursive listing.
        libc::SYS_fcntl,
        libc::SYS_ftruncate,
        libc::SYS_fsync,
        libc::SYS_fdatasync,
        libc::SYS_fallocate,
        libc::SYS_fchmodat,
        libc::SYS_fchmod,
        libc::SYS_fchownat,
        libc::SYS_fchown,
        libc::SYS_utimensat,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_unlinkat,
        libc::SYS_mkdirat,
        // Device nodes, FIFOs and unix-socket nodes under `-D` / `--specials`.
        // `metadata::special` materialises all three through
        // `nix::sys::stat::mknod`, i.e. the libc `mknod()` SYMBOL (deliberate:
        // fakeroot interposes the symbol, matching upstream `syscall.c`
        // `do_mknod()`), which glibc lowers to `mknodat`. Omitting it made a
        // `-a` push drop every special SILENTLY: MEASURED on Linux 7.0.0
        // aarch64, a source tree holding `plain.txt` + a FIFO arrived with
        // only `plain.txt` and the client still exited 0.
        libc::SYS_mknodat,
        libc::SYS_symlinkat,
        libc::SYS_linkat,
        libc::SYS_readlinkat,
        libc::SYS_getdents64,
        libc::SYS_copy_file_range,
        seccomp_syscall_sendfile(),
        libc::SYS_splice,
        libc::SYS_tee,
        libc::SYS_vmsplice,
        seccomp_syscall_fadvise64(),
        libc::SYS_fgetxattr,
        libc::SYS_fsetxattr,
        libc::SYS_flistxattr,
        libc::SYS_fremovexattr,
        libc::SYS_getxattr,
        libc::SYS_lgetxattr,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_listxattr,
        libc::SYS_llistxattr,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
    ]);

    // Bucket B - network and IPC for the wire protocol.
    s.extend([
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_bind,
        libc::SYS_listen,
        libc::SYS_accept,
        libc::SYS_accept4,
        libc::SYS_connect,
        libc::SYS_recvfrom,
        libc::SYS_recvmsg,
        libc::SYS_recvmmsg,
        libc::SYS_sendto,
        libc::SYS_sendmsg,
        libc::SYS_sendmmsg,
        libc::SYS_setsockopt,
        libc::SYS_getsockopt,
        libc::SYS_shutdown,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_ppoll,
        libc::SYS_pselect6,
    ]);

    // Bucket C - process / scheduling / runtime.
    s.extend([
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_setaffinity,
        libc::SYS_sched_yield,
        libc::SYS_membarrier,
        libc::SYS_rt_sigtimedwait,
        libc::SYS_rt_sigsuspend,
        libc::SYS_uname,
        libc::SYS_sysinfo,
        libc::SYS_fchdir,
        libc::SYS_chdir,
        // The worker's working directory is the module root (it enters it
        // before the privilege drop, as upstream does), and the confined
        // ownership walk reads it to track where a relative name resolves
        // (`owner_walk`, upstream syscall.c:513-515 `module_dir`). Reading the
        // cwd grants no reach: it names a directory the process is already in.
        libc::SYS_getcwd,
        libc::SYS_futex,
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_gettid,
        libc::SYS_getpid,
        libc::SYS_getppid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        // The receiver's group gate lists the process groups to decide whether
        // a non-root worker may set a file's group (upstream uidlist.c:236-280
        // `is_in_group`). Denied, it reports every supplementary group as
        // foreign and each such chown is skipped while the transfer exits 0.
        // MEASURED on aarch64: UTS `daemon-groupmap-wild` over TCP. Read-only:
        // it reports the caller's own credentials. x86_64 and aarch64 have only
        // this number; `getgroups32` exists on 32-bit ABIs this filter skips.
        libc::SYS_getgroups,
        libc::SYS_getrandom,
        libc::SYS_prctl,
        libc::SYS_seccomp,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_tgkill,
        libc::SYS_sigaltstack,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        // The kernel injects `restart_syscall` (not the program) when a
        // signal interrupts a restartable blocking call - `nanosleep`,
        // `clock_nanosleep`, `futex` with a timeout, `ppoll`, all of which
        // the transfer worker issues (bandwidth limiter, Condvar timeouts,
        // I/O readiness waits). Under load, signal delivery to the worker
        // makes this fire rarely; omitting it from a lethal-default filter
        // is a latent whole-daemon kill mid-transfer. Not attacker-
        // controllable (it carries no arguments and only resumes an
        // already-permitted syscall), so allowing it costs no surface.
        libc::SYS_restart_syscall,
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_mprotect,
        libc::SYS_madvise,
        libc::SYS_set_robust_list,
        libc::SYS_set_tid_address,
        libc::SYS_pipe2,
        libc::SYS_dup,
        libc::SYS_dup3,
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_eventfd2,
    ]);
    #[cfg(target_arch = "x86_64")]
    s.push(libc::SYS_arch_prctl);

    // glibc before 2.33 lowers `mknod()` to the legacy `mknod` syscall rather
    // than `mknodat`. The legacy number exists only on x86_64 (aarch64 never
    // had it), so gate the push on the arch, not on the libc version we
    // cannot see from here. Same shape as the `arch_prctl` push above.
    #[cfg(target_arch = "x86_64")]
    s.push(libc::SYS_mknod);
    // Same lowering, different call: glibc turns `mkdir()` into the legacy
    // `mkdir` syscall on x86_64 rather than `mkdirat`. The receiver creates its
    // destination root through `std::fs`, which goes through that symbol, so
    // without this the daemon EPERMs on its own dest root and the transfer dies
    // at RERR_FILESELECT before a single file moves.
    //
    // This grants no reach the filter does not already grant: `mkdir(p, m)` is
    // by definition `mkdirat(AT_FDCWD, p, m)`, and `SYS_mkdirat` is admitted in
    // bucket A above. The legacy number is the same operation spelled the way
    // this libc happens to spell it.
    #[cfg(target_arch = "x86_64")]
    s.push(libc::SYS_mkdir);
    // And `rename()` into the legacy `rename` syscall rather than `renameat`:
    // `--backup-dir` moves the replaced or deleted file through `std::fs`.
    // MEASURED on x86_64: `rename("./stale", "./bak/stale") = -1 EPERM` with
    // `renameat`/`renameat2` admitted. Like `mkdir`, it is `renameat` with
    // `AT_FDCWD` for both names, so it grants no additional reach.
    #[cfg(target_arch = "x86_64")]
    s.push(libc::SYS_rename);
    // And `readlink()` into the legacy `readlink` syscall rather than
    // `readlinkat`: the receiver reads a symlink in a `--link-dest` /
    // `--compare-dest` directory through `std::fs::read_link` to compare its
    // target (upstream: generator.c:1549 try_dests_non() -> generator.c:742
    // quick_check_ok() `do_readlink()`). MEASURED on x86_64:
    // `readlink("<mod>/alt/link") = -1 EPERM` with `readlinkat` admitted, so
    // the identical link never matched, was made again and was confirmed to a
    // `--remove-source-files` sender, which unlinked a source rsync 3.5.2
    // keeps. It is `readlinkat` with `AT_FDCWD`, so it grants no additional
    // reach.
    #[cfg(target_arch = "x86_64")]
    s.push(libc::SYS_readlink);

    // glibc 2.39+ lowers `fchmodat(..., AT_SYMLINK_NOFOLLOW)` to `fchmodat2`.
    // The confined chmod falls back to that call when the leaf cannot be
    // opened (an unreadable directory, upstream syscall.c:2245-2262
    // do_fchmodat_nofollow()), and the generator raises a 0000 directory to
    // owner rwx through it before the delete sweep lists it. Refused, the
    // sweep reported `opendir "a" failed: Permission denied` and exited 23
    // where rsync 3.5.2 exits 0. It is `fchmodat` with a flag, which is
    // admitted above, so it grants no additional reach.
    s.push(seccomp_syscall_fchmodat2());

    // glibc 2.35+ initialises restartable sequences per thread. `SYS_rseq`
    // is missing from older libc bindings; fall back to the documented
    // numbers from `arch/*/include/uapi/asm/unistd*.h`.
    s.push(seccomp_syscall_rseq());

    // Bucket D - io_uring. Additive: if the build does not opt into the
    // runtime io_uring path the kernel never sees these calls, so leaving
    // them in the allowlist is harmless and avoids a feature matrix here.
    s.extend([
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
    ]);

    s.sort_unstable();
    s.dedup();
    s
}

/// `rseq(2)` syscall number for the current target.
///
/// `libc::SYS_rseq` is not stable across libc versions; fall back to the
/// documented numbers from `arch/*/include/uapi/asm/unistd*.h`.
const fn seccomp_syscall_rseq() -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        334
    }
    #[cfg(target_arch = "aarch64")]
    {
        293
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        -1
    }
}

/// `fchmodat2(2)` syscall number for the current target.
///
/// libc exposes `SYS_fchmodat2` on x86_64 but not on aarch64; both use 452
/// (`arch/x86/entry/syscalls/syscall_64.tbl`,
/// `include/uapi/asm-generic/unistd.h`).
const fn seccomp_syscall_fchmodat2() -> i64 {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        452
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        -1
    }
}

/// `sendfile(2)` syscall number for the current target.
///
/// `libc::SYS_sendfile` is exposed on x86_64 but missing from the
/// aarch64 binding in older libc releases; pinning the documented
/// `arch/*/include/uapi/asm/unistd*.h` number keeps the allowlist build
/// portable across both architectures.
const fn seccomp_syscall_sendfile() -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        40
    }
    #[cfg(target_arch = "aarch64")]
    {
        71
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        -1
    }
}

/// `fadvise64(2)` syscall number for the current target.
///
/// Same rationale as `seccomp_syscall_sendfile`: the aarch64 libc
/// binding does not expose `SYS_fadvise64`, so fall back to the
/// generic syscall number defined in
/// `include/uapi/asm-generic/unistd.h`.
const fn seccomp_syscall_fadvise64() -> i64 {
    #[cfg(target_arch = "x86_64")]
    {
        221
    }
    #[cfg(target_arch = "aarch64")]
    {
        223
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        -1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_is_non_empty_and_sorted() {
        let list = worker_seccomp_allowlist();
        assert!(!list.is_empty(), "allowlist must contain entries");
        let mut sorted = list.clone();
        sorted.sort_unstable();
        assert_eq!(list, sorted, "allowlist must be sorted");
        let mut dedup = list.clone();
        dedup.dedup();
        assert_eq!(list.len(), dedup.len(), "allowlist must be deduplicated");
    }

    /// `-D` / `--specials` materialises devices, FIFOs and socket nodes via
    /// the libc `mknod()` symbol, which glibc lowers to `mknodat` (and, on
    /// pre-2.33 x86_64 glibc, to the legacy `mknod`). Without these the
    /// receiver drops every special SILENTLY and still exits 0.
    #[test]
    fn allowlist_admits_special_file_creation() {
        let list = worker_seccomp_allowlist();
        assert!(
            list.binary_search(&libc::SYS_mknodat).is_ok(),
            "mknodat missing: -D / --specials would silently drop every device, fifo and socket",
        );
        #[cfg(target_arch = "x86_64")]
        assert!(
            list.binary_search(&libc::SYS_mknod).is_ok(),
            "legacy mknod missing: glibc < 2.33 on x86_64 lowers mknod() to it",
        );
    }

    /// The receiver creates its destination root with `std::fs`, whose
    /// `mkdir()` glibc lowers to the legacy `mkdir` syscall on x86_64.
    ///
    /// Measured before the legacy number was admitted: the daemon worker took
    /// `mkdir("<mod>/dest/", 0777) = -1 EPERM` and the push died at
    /// RERR_FILESELECT reporting only "failed to create destination root",
    /// with `mkdirat` allowlisted the whole time.
    #[test]
    fn allowlist_admits_directory_creation() {
        let list = worker_seccomp_allowlist();
        assert!(
            list.binary_search(&libc::SYS_mkdirat).is_ok(),
            "mkdirat missing: the receiver could not create any directory",
        );
        #[cfg(target_arch = "x86_64")]
        assert!(
            list.binary_search(&libc::SYS_mkdir).is_ok(),
            "legacy mkdir missing: glibc on x86_64 lowers mkdir() to it, so the \
             receiver cannot create its own destination root",
        );
    }

    /// `--backup-dir` renames through `std::fs::rename`, which glibc lowers
    /// to the legacy `rename` syscall on x86_64, and the confined walk of a
    /// module-relative name reads the working directory.
    #[test]
    fn allowlist_admits_backup_rename_and_cwd_reads() {
        let list = worker_seccomp_allowlist();
        assert!(
            list.binary_search(&libc::SYS_getcwd).is_ok(),
            "getcwd missing: a module-relative name cannot be walked",
        );
        #[cfg(target_arch = "x86_64")]
        assert!(
            list.binary_search(&libc::SYS_rename).is_ok(),
            "legacy rename missing: --backup-dir cannot move a replaced file",
        );
    }

    /// The receiver compares a symlink in an alternate-basis directory through
    /// `std::fs::read_link`, which glibc lowers to the legacy `readlink`
    /// syscall on x86_64. Refused, the identical link is taken for a missing
    /// one and `--remove-source-files` deletes a source rsync 3.5.2 keeps.
    #[test]
    fn allowlist_admits_symlink_target_reads() {
        let list = worker_seccomp_allowlist();
        assert!(
            list.binary_search(&libc::SYS_readlinkat).is_ok(),
            "readlinkat missing: no symlink target could be read",
        );
        #[cfg(target_arch = "x86_64")]
        assert!(
            list.binary_search(&libc::SYS_readlink).is_ok(),
            "legacy readlink missing: an identical --link-dest / --compare-dest \
             symlink never matches",
        );
    }

    /// Refused, a filter file of mode 000 looks like one the daemon's own
    /// sandbox denies, and the transfer ends.
    #[test]
    fn allowlist_admits_access_checks() {
        let list = worker_seccomp_allowlist();
        for call in [libc::SYS_faccessat2, libc::SYS_faccessat] {
            assert!(list.binary_search(&call).is_ok(), "{call} missing");
        }
    }

    /// The symlink-safe chmod reaches `fchmodat2` through glibc when the leaf
    /// cannot be opened. Refused, a 0000 directory is never raised to owner
    /// rwx and the daemon's delete sweep cannot list it.
    #[test]
    fn allowlist_admits_nofollow_chmod() {
        let list = worker_seccomp_allowlist();
        assert!(
            list.binary_search(&libc::SYS_fchmodat).is_ok(),
            "fchmodat missing: no mode could be applied by name",
        );
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        assert!(
            list.binary_search(&452).is_ok(),
            "fchmodat2 missing: a mode-0000 directory keeps its mode and the \
             delete sweep cannot list it",
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(seccomp_syscall_fchmodat2(), libc::SYS_fchmodat2);
    }

    #[test]
    fn allowlist_contains_steady_state_essentials() {
        let list = worker_seccomp_allowlist();
        for required in [
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_openat,
            libc::SYS_close,
            libc::SYS_futex,
            libc::SYS_clock_gettime,
            libc::SYS_exit_group,
            libc::SYS_recvfrom,
            libc::SYS_sendto,
            // SYS_fcntl is pinned as a regression for the upstream
            // `daemon` testsuite: subtests 3-5 (test-hidden listing,
            // test-from glob, test-from glob -U) all triggered SIGSYS
            // on aarch64 when fcntl was missing. Sender file open and
            // socket non-blocking toggling both require it.
            libc::SYS_fcntl,
            // SYS_restart_syscall is kernel-injected when a signal
            // interrupts a restartable blocking call the worker issues
            // (nanosleep, clock_nanosleep, futex-with-timeout, ppoll).
            // Its omission was the residual whole-daemon SIGSYS kill under
            // full-CI concurrency; pin it so it can never regress out.
            libc::SYS_restart_syscall,
        ] {
            assert!(
                list.binary_search(&required).is_ok(),
                "missing essential syscall {required}",
            );
        }
    }
}
