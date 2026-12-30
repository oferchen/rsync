//! High-performance I/O abstractions for rsync.
//!
//! This crate provides optimized I/O primitives that leverage modern OS features
//! and parallelism to maximize throughput.
//!
//! # Unsafe Boundary Isolation
//!
//! `fast_io` is the designated encapsulation layer for unsafe I/O optimizations.
//! Consumer crates - `engine` (`#[deny(unsafe_code)]`), `transfer`
//! (`#[deny(unsafe_code)]` per-module), `core`, and others - depend on `fast_io`
//! through safe public APIs only. This separation ensures that unsafe code is
//! confined to a single, auditable crate rather than scattered across the tree.
//!
//! ## Invariants that unsafe code in this crate must uphold
//!
//! - **Valid file descriptors** - every raw fd passed to FFI (`sendfile`,
//!   `splice`, `copy_file_range`, `utimensat`, io_uring submission) must be open and owned
//!   or borrowed for the duration of the call.
//! - **Proper lifetimes** - buffers handed to the kernel (io_uring SQEs, mmap
//!   regions) must outlive the I/O operation. No use-after-free on async completion.
//! - **No data races** - `unsafe impl Send` is only applied to fd-wrapper types
//!   whose descriptors are not aliased across threads.
//! - **Graceful fallback** - every unsafe optimization must have a safe fallback
//!   path so callers work on all platforms and filesystem types (NFS, FUSE, etc.).
//!
//! ## Adding new unsafe optimizations
//!
//! 1. Implement the optimization inside `fast_io` behind a safe public API.
//! 2. Gate platform-specific code with `#[cfg(...)]` and provide a stub module.
//! 3. Document the safety argument on every `unsafe` block - why each invariant holds.
//! 4. Add tests that exercise both the optimized and fallback paths.
//! 5. Never expose raw pointers, fds, or `unsafe fn` in the public API.
//!
//! # Features
//!
//! - **Parallel file operations** using rayon for multi-core utilization
//! - **Memory-mapped I/O** for large files with runtime fallback to buffered I/O
//! - **Zero-copy file transfer** using `copy_file_range` for file-to-file copies
//! - **Zero-copy socket send** using `sendfile` for file-to-socket transfers
//! - **Zero-copy socket receive** using `splice` for socket-to-file transfers (Linux)
//! - **Windows optimized copy** using `CopyFileExW` with optional no-buffering
//! - **ReFS reflink** via `FSCTL_DUPLICATE_EXTENTS_TO_FILE` for instant CoW on Windows
//! - **Windows IOCP** for overlapped async file I/O (optional, `iocp` feature)
//! - **io_uring** for batched syscalls on Linux (optional, `io_uring` feature)
//! - **macOS optimized writes** using `F_NOCACHE` (cache bypass) and `writev` (scatter-gather)
//! - **macOS event loop** using `kqueue` / `kevent` for readiness-driven I/O
//! - **Platform copy trait** abstracting `copy_file_range`, `clonefile`, `CopyFileExW`
//! - **Cached sorting** with Schwartzian transform
//!
//! # I/O Fallback Chain
//!
//! The crate selects the best available I/O mechanism at runtime, falling back
//! through increasingly portable options:
//!
//! 1. **`FICLONE`** - Linux 4.5+, Btrfs/XFS/bcachefs. Instant copy-on-write
//!    reflink clone. O(1) regardless of file size.
//! 2. **io_uring** - Linux 5.6+, `io_uring` feature enabled, kernel not blocking
//!    the syscalls via seccomp. Batches multiple reads/writes into a single
//!    `io_uring_enter` syscall.
//! 3. **`copy_file_range`** - Linux 4.5+ for same-filesystem, 5.3+ for
//!    cross-filesystem. Zero-copy file-to-file transfer in kernel space.
//! 4. **`sendfile`** - Linux. Zero-copy file-to-socket transfer.
//! 5. **`splice`** - Linux 2.6.17+. Zero-copy socket-to-file transfer via
//!    pipe intermediary. Used for network receive paths.
//! 6. **Standard buffered I/O** - All platforms. Uses `BufReader`/`BufWriter`
//!    with 64 KB default buffers.
//!
//! Each mechanism independently falls back to standard I/O on failure (e.g.,
//! NFS/FUSE mounts, old kernels, seccomp restrictions).
//!
//! # Design Principles
//!
//! 1. **Zero-copy where possible** - Use mmap, sendfile, and buffer reuse
//! 2. **Batch operations** - Reduce syscall overhead
//! 3. **Parallel by default** - Utilize all CPU cores
//! 4. **Graceful fallback** - Work on all platforms, fall back to buffered I/O
//!    when specialized syscalls are unavailable (NFS, FUSE, old kernels, etc.)

#![deny(rustdoc::broken_intra_doc_links)]
#![deny(missing_docs)]
#![cfg_attr(not(test), warn(clippy::unwrap_used))]

/// Extended ACL apply through a held descriptor (macOS only).
#[cfg(target_os = "macos")]
pub mod acl_fd;
/// Cached sorting using the Schwartzian transform.
pub mod cached_sort;
/// Closing a written file with the result of `close(2)` reported.
pub mod checked_close;
/// The stage of a batched file commit that failed.
pub mod commit_failure;
/// Sender-side confined source open beneath a module root.
///
/// Unix-only: mirrors upstream `secure_relative_open` so a non-chroot
/// daemon sender cannot be redirected outside its module by a swapped
/// directory symlink (TOCTOU escape).
/// Upstream's three-arm fallback contract for a path-based syscall.
///
/// Unix-only: the contract is stated in terms of a parent dirfd and a
/// `*at` syscall, neither of which the Windows arms have.
#[cfg(unix)]
pub mod confined_fallback;
pub mod confined_open;
pub mod confined_readdir;
/// Path-confinement activation: who is confined, and against what root.
///
/// Pure policy with no I/O, so it builds and is tested on every target.
pub mod confinement;
/// The error of a connection the peer cut.
mod connection_reset;
/// Rootless container / user-namespace detection for SQPOLL gating.
pub mod container;
/// Destination-side calls anchored on the pinned destination root.
pub mod destination_at;
/// Block-device byte length on Apple targets, where `lseek` reports `0`.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod device_size;
/// Parent-dirfd carrier (`DirSandbox`) for the SEC-1 sandbox.
///
/// Threads an in-tree dirfd stack plus a `DashMap<PathBuf, Arc<OwnedFd>>`
/// side cache through the receiver pipeline so SEC-1.f-j can convert
/// path-based syscalls to `*at` siblings without re-walking the path
/// through the kernel.
///
/// Unix-only: Windows callers use NTFS handle-based APIs which sidestep
/// path TOCTOU naturally (see the SEC-1.l audit).
#[cfg(unix)]
pub mod dir_sandbox;
/// Unix-only: a directory entered once and held, in place of `chdir()`.
#[cfg(unix)]
mod entered_dir;
#[cfg(unix)]
pub use entered_dir::{EnteredDir, absolute_source_parent, descriptor_path, source_parent_beneath};
/// Metadata from whichever stat answered: `fstatat` or the path-based call.
pub mod entry_metadata;
/// Unix-only: errno values for classifying `raw_os_error()`.
#[cfg(unix)]
pub mod errno;
/// Unix-only: ownership, mode and `lstat` calls routed through the C library
/// symbols, so an `LD_PRELOAD` interposer such as fakeroot sees them.
///
#[cfg(unix)]
pub mod libc_calls;
pub use entry_metadata::{EntryFileType, EntryMetadata};
pub mod file_times;
#[cfg(unix)]
pub use file_times::set_fd_times;
pub use file_times::{accessed_filetime, modified_filetime, set_path_times};
/// Unix-only: ownership-walk resolution for a sender's `--files-from`
/// entries, mirroring upstream `filesfrom_link_stat()` (`flist.c:422`).
#[cfg(unix)]
pub mod files_from_walk;
/// Active-allocator heap counters for the `--info=stats3` diagnostic block.
pub mod heap_stats;
/// Unix-only: one-slot held directory descriptor reused across a run of
/// per-entry `*at` operations, mirroring upstream `dpc_dir_fd()`.
#[cfg(unix)]
pub mod held_dir;
/// The receiver's in-place output open: upstream's three-arm chain
/// (`receiver.c:1356-1385`) with the path resolution injected.
///
pub mod inplace_open;
/// Kernel version parsing and io_uring probe logging.
pub mod kernel_version;
pub mod late_wait;
/// Cached runtime probes for Linux-specific kernel capabilities used by the
/// SEC-1 dirfd sandbox.
///
/// Unix-only: on non-Linux Unix targets the helpers short-circuit to
/// compile-time `false`. Windows callers use NTFS handle-based APIs (see
/// the SEC-1.l audit) and do not depend on this module.
#[cfg(unix)]
pub mod linux_capabilities;
/// Receiver-side socket-read seam: the `NetReader` abstraction and the
/// `for_socket` factory that selects an accelerated socket reader by policy
/// with a behaviour-preserving standard-read fallback.
///
pub mod net_reader;
/// Receiver-side basis open with `O_NOFOLLOW` on the basename, matching
/// upstream rsync's `do_open_at()` dirname/basename split.
pub mod nofollow_open;
/// Unix-only: `open(2)` flag values for `custom_flags` and `openat`.
#[cfg(unix)]
pub mod open_flags;
/// Unix-only: ownership-trusted resolution for operator-supplied paths
/// (`--backup-dir`, `--temp-dir`, alt-dests), mirroring upstream
/// `owner_walk_parent` (`syscall.c:980`).
///
#[cfg(unix)]
pub mod owner_walk;
/// Page-aligned buffer pool for IOCP no-buffering mode.
pub mod page_aligned;
/// Parallel file I/O operations using rayon.
pub mod parallel;
/// The platform's own `MAXPATHLEN`, for callers that must refuse an over-long
/// path before issuing a syscall.
pub mod path_limit;
/// Unix-only: path-based, unconfined `mkfifo(3)` / `mknod(2)` for callers
/// with no directory descriptor (Apple targets, test fixtures).
///
#[cfg(unix)]
pub mod path_node;
/// Total physical memory detection (for the buffer pool's RAM-derived cap).
pub mod physical_memory;
/// Source lookups anchored on the daemon's pinned module root.
pub mod pinned_root;
/// Non-blocking exclusive byte-range locks (Windows `LockFileEx`).
pub mod range_lock;
/// Unix-only: read-only in-place recovery, mirroring upstream
/// `open_readonly_inplace` (`receiver.c:234`).
#[cfg(unix)]
pub mod readiness;
#[cfg(unix)]
pub mod readonly_inplace;
/// The errno a confinement refusal is reported with.
pub mod refusal_errno;
pub use connection_reset::{connection_reset, connection_timed_out};
/// Same-filesystem (device) detection for reflink / copy-on-write gating.
pub mod same_fs;
pub use same_fs::InodeId;
#[cfg(unix)]
pub use same_fs::is_fuse;

/// Strict-resolution directory open for the SEC-1 dirfd sandbox.
///
/// Unix-only: Windows callers use NTFS handle-based APIs which sidestep
/// path TOCTOU naturally (see the SEC-1.l audit).
#[cfg(unix)]
pub mod secure_dir;
/// Windows security descriptors read and written as SDDL.
#[cfg(windows)]
pub mod security_descriptor;

/// Names of the NTFS alternate data streams attached to a path.
#[cfg(windows)]
pub mod alternate_streams;

/// Guard-page buffer for over-read harnesses; built with the test seams.
#[cfg(all(unix, any(test, feature = "test-seams")))]
pub mod guard_page;
/// NTFS reparse points opened without being followed, and their raw data.
#[cfg(windows)]
pub mod reparse_point;
/// Batched read-ahead of small sender source files (io_uring on Linux).
pub mod source_prefetch;
/// Explicit source roots a non-daemon sender holds by identity, mirroring
/// upstream `open_sender_source_path()` (`flist.c:354`).
pub mod source_roots;
/// Cross-platform temporary file strategy abstraction.
pub mod temp_file_strategy;
/// Test-only: make the owner walk judge a named symlink as another uid's.
///
/// Exists only under `cfg(test)` or the `test-seams` feature, which crates
/// enable from `[dev-dependencies]` alone (`tools/ci/test_seam_gate.py`).
#[cfg(all(unix, any(test, feature = "test-seams")))]
pub mod test_seams;
/// Core traits for file I/O abstraction.
pub mod traits;
/// Non-blocking transfer transports with a readiness wait (upstream perform_io's poll).
pub mod transport;
/// The depth ceiling of upstream's confined path resolver.
pub mod walk_depth;
/// SIMD-accelerated zero-byte detection for sparse file writing.
pub mod zero_detect;

/// Extended-attribute access by descriptor or path (Linux).
#[cfg(target_os = "linux")]
pub mod xattr;

/// One extended-attribute value read as a size query and a read, by stage.
#[cfg(unix)]
pub mod xattr_staged;

/// Positioned extended-attribute reads past the 64 MiB single-call limit (macOS).
#[cfg(target_os = "macos")]
pub mod xattr_macos;

/// Shared exponentially-weighted moving average primitive, used by the
/// throughput governor's per-stage telemetry.
pub mod ewma;

/// Linux `FICLONERANGE` partial-reflink wrapper for the delta-apply COPY-token
/// fast path.
///
/// Returns `Ok(true)` on metadata-only clone, `Ok(false)` when the
/// platform / filesystem / alignment is unsuitable so the caller can fall
/// back to a real copy.
///
pub mod clone_file_range;
/// Offset-aware basis-to-destination range copy via `copy_file_range(2)` for
/// the delta-apply COPY-token fast path (IUD-10).
pub mod copy_basis_range;
/// Windows `CopyFileExW` file copy with automatic fallback.
pub mod copy_file_ex;
/// High-performance file copying with tiered fallback.
pub mod copy_file_range;
/// Uncached bulk file writer that lands chunks via `pwritev2` + `RWF_DONTCACHE`.
///
pub mod dontcache_writer;
/// Anonymous temporary file creation via `O_TMPFILE` and finalization via `linkat`.
pub mod o_tmpfile;
/// Platform-abstracted file copy trait with automatic optimization selection.
pub mod platform_copy;
/// Destination file preallocation via `fallocate(FALLOC_FL_KEEP_SIZE)`, reserving
/// blocks for a file's eventual length before writing (upstream `--preallocate`).
///
pub mod preallocate;
/// Sparse-file hole punching via `fallocate(PUNCH_HOLE)` with a zero-write
/// fallback, for reclaiming/zeroing basis blocks during in-place sparse writes.
pub mod punch_hole;
/// ReFS filesystem detection for Windows reflink support.
pub mod refs_detect;
/// Zero-copy file-to-socket transfer using `sendfile` with automatic fallback.
pub mod sendfile;
/// Low-level macOS `sendfile(2)` wrapper exposing BSD partial-progress semantics.
///
/// See `docs/design/net-sf-macos-audit.md` for the audit. Complements the
/// dispatch wrapper in [`sendfile`] by exposing explicit `offset` / `len`
/// and surfacing `EAGAIN` with the partial byte count.
pub mod sendfile_macos;
/// Safe wrappers around platform signal-handler installation.
pub mod signal;
/// Safe wrappers around platform `setsockopt` for integer-valued options.
pub mod socket_options;
/// `SEEK_DATA` / `SEEK_HOLE` queries for walking a sparse file's extents (Linux).
#[cfg(target_os = "linux")]
pub mod sparse_seek;
/// Zero-copy socket-to-disk transfer using `splice`/`vmsplice` syscalls.
pub mod splice;
/// Lightweight `statx(2)` wrappers for file-list metadata fetching.
///
/// Linux-only wrappers built on `rustix` (no unsafe); `has_statx_support`
/// compiles everywhere and reports `false` where the syscall is unavailable.
pub mod statx;
/// Force inherited stdin/stdout to blocking mode for server-side stdio.
pub mod stdio_blocking;
/// Half-close the write side of inherited stdout to signal end-of-stream.
pub mod stdio_shutdown;
/// Whole-filesystem sync (`syncfs(2)`) for batched durability.
pub mod syncfs;
/// Batched metadata syscall operations with dual-path runtime selection.
pub mod syscall_batch;
/// Zero-copy file writer that pushes literal chunks via `vmsplice` + `splice`.
pub mod vmsplice_writer;
/// No-follow temp-create and handle-anchored commit rename for the Windows
/// receiver (reparse-point TOCTOU hardening, CVE-2024-12747 residual).
///
pub mod win_atomic_commit;
#[cfg(windows)]
mod win_dest_walk;
/// Windows extended-length path (`\\?\`) prefixing helper.
pub mod win_path;
/// NTFS sparse-file marking (`FSCTL_SET_SPARSE`) with a non-Windows no-op stub.
pub mod win_sparse;
/// Windows directory-symlink creation with an unprivileged junction fallback.
pub mod win_symlink;
/// Delete-on-close temporary file creation for Windows via `FileDispositionInfo`.
pub mod win_tmpfile;

/// macOS-optimized file writer using `F_NOCACHE` and `writev`.
pub mod macos_io;

/// Memory-mapped file reader for efficient large file access.
#[cfg(unix)]
pub mod mmap_reader;
/// Memory-mapped file reader stub for non-Unix platforms.
#[cfg(not(unix))]
#[path = "mmap_reader_stub.rs"]
pub mod mmap_reader;

/// Bounded-RSS chunked file reader for Windows.
///
/// Production replacement for
/// `mmap_reader_stub`'s `Vec<u8>`-per-file allocation, capping peak RSS at the
/// configured chunk size rather than the file size. See the module-level
/// documentation for the call-site migration path and the
/// `OC_RSYNC_WIN_CHUNK_BYTES` tuning override.
///
#[cfg(windows)]
pub mod windows_chunked_reader;
/// Non-Windows stub aliasing `WindowsChunkedReader` to [`std::fs::File`] so
/// cross-platform callers can name the type without `#[cfg(windows)]`
/// plumbing. Mirrors the `iocp_stub` / `io_uring_stub` pattern.
///
#[cfg(not(windows))]
#[path = "windows_chunked_reader_stub.rs"]
pub mod windows_chunked_reader;

/// io_uring-based async file and socket I/O for Linux 5.6+.
///
/// This module provides high-performance I/O using Linux's io_uring interface
/// with automatic fallback to standard buffered I/O on unsupported systems.
/// On non-Linux platforms or without the `io_uring` cargo feature, a stub
/// module is compiled that always returns standard I/O implementations.
///
/// See the module-level documentation for kernel requirements, runtime
/// detection, and the SQPOLL/fd-registration features.
#[cfg(all(target_os = "linux", feature = "io_uring"))]
pub mod io_uring;
#[cfg(not(all(target_os = "linux", feature = "io_uring")))]
#[path = "io_uring_stub/mod.rs"]
pub mod io_uring;

/// Windows I/O Completion Ports (IOCP) for async file I/O.
///
/// This module provides high-performance overlapped file I/O using Windows
/// IOCP with automatic fallback to standard buffered I/O on unsupported
/// systems. On non-Windows platforms or without the `iocp` cargo feature,
/// a stub module is compiled that always returns standard I/O implementations.
#[cfg(all(target_os = "windows", feature = "iocp"))]
pub mod iocp;
#[cfg(not(all(target_os = "windows", feature = "iocp")))]
#[path = "iocp_stub/mod.rs"]
pub mod iocp;

/// Landlock LSM defense-in-depth allowlist for the daemon receiver path
/// (SEC-1.p).
///
/// On Linux with the `landlock` feature, exposes `restrict_to_module_paths`
/// which engages a kernel-enforced allowlist above the SEC-1 `*at` helpers.
/// On every other target (or with the feature disabled) a stub module
/// compiles with the same public surface: every call returns `Unavailable`
/// so cross-platform callers share a single code path. See
/// `docs/design/sec-1-p-landlock-defense-in-depth-2026-05-22.md` for the
/// kernel-version matrix and integration plan.
#[cfg(all(target_os = "linux", feature = "landlock"))]
pub mod landlock;
#[cfg(not(all(target_os = "linux", feature = "landlock")))]
#[path = "landlock_stub.rs"]
pub mod landlock;

/// macOS `kqueue`-based event loop primitive.
///
/// Exposes a thin safe wrapper over `kqueue(2)` / `kevent(2)` used as
/// the foundation for the kqueue-driven `AsyncFileWriter` backend.
/// On macOS the real implementation is compiled in. On every
/// other platform a stub module provides the same public API with
/// constructors returning `io::ErrorKind::Unsupported`, so callers can
/// probe availability at runtime without `#[cfg]` branching.
///
/// See `docs/design/macos-kqueue-fast-io.md` for design rationale and
/// the planned consumer migrations (disk-commit thread, daemon accept
/// loop).
#[cfg(target_os = "macos")]
pub mod kqueue;
#[cfg(not(target_os = "macos"))]
#[path = "kqueue_stub.rs"]
pub mod kqueue;

/// macOS Grand Central Dispatch (`dispatch_io`) async file I/O primitives
/// (MFAST-1, `macos-gcd` feature).
///
/// Exposes `GcdQueue`, `GcdReader`, and `GcdWriter`: safe wrappers that drive
/// `dispatch_io_read`/`dispatch_io_write` to completion and bridge the async
/// completion back to the crate's blocking, threaded call model. Compiled only
/// on macOS with the `macos-gcd` feature enabled; the feature is default-off
/// and the module is simply absent otherwise (no transfer path consumes these
/// primitives yet - that is MFAST-3/4/5).
#[cfg(all(target_os = "macos", feature = "macos-gcd"))]
pub mod gcd;

mod io_uring_common;
mod io_uring_depth;
mod io_uring_ops;
/// Linux Security Module (LSM) detection.
///
/// Reads `/sys/kernel/security/lsm` and classifies the listed modules.
/// Used by the CLI `--lsm-status` diagnostic and by the receiver's
/// `PermissionDenied` audit-log hint to decide when to point operators at
/// `ausearch`. On non-Linux targets and on Linux hosts without
/// securityfs mounted the helpers return "no LSMs visible" without error.
pub mod lsm;
mod policy;
mod send_zc_stats;
/// SQM-3: pin mmap'd basis windows in memory before SQPOLL submissions
/// so the kthread cannot fault on a page the userspace task has not
/// touched. See `docs/design/sqm-2b-implementation-design.md`.
///
pub mod sqpoll_basis;
mod status;

pub use cached_sort::{CachedSortKey, cached_sort_by};
pub use checked_close::close_file;
pub use clone_file_range::{CLONE_FILE_RANGE_MIN_BYTES, try_clone_file_range};
pub use commit_failure::CommitFailure;
pub use container::{
    FORCE_ROOTLESS_ENV, RootlessSignal, detect_rootless_container, rootless_signal,
};
pub use copy_basis_range::{
    COPY_BASIS_RANGE_MIN_BYTES, copy_basis_range, copy_file_range_supported,
};
pub use page_aligned::{PageAlignedBuffer, page_size, round_up_to_page};
pub use parallel::{ParallelExecutor, ParallelResult};
pub use platform_copy::{
    CopyMethod, CopyResult, DefaultPlatformCopy, NoCowPlatformCopy, NoZeroCopyPlatformCopy,
    PlatformCopy, RequireCowPlatformCopy, reflink_may_succeed, try_clonefile, try_fcopyfile,
    try_ficlone, try_refs_reflink, try_refs_reflink_range,
};
pub use preallocate::preallocate;
pub use punch_hole::punch_hole;
pub use traits::{FileReader, FileWriter};

#[cfg(all(target_os = "macos", feature = "macos-gcd"))]
pub use gcd::{GcdQueue, GcdReader, GcdWriter};

#[cfg(unix)]
pub use confined_fallback::{ConfinedFallback, FallbackArm};
pub use confined_open::ConfinedSourceRoot;
#[cfg(unix)]
pub use confined_open::{
    DestLeaf, LeafPolicy, open_source_confined, pin_dest_leaf_confined, read_link_confined,
};
pub use confined_readdir::read_dir_confined;
#[cfg(unix)]
pub use dir_sandbox::{
    AtMetadata, CloneAttempt, CloneFreshTimes, DirEntryView, DirSandbox, EntryKind, LinkDestArm,
    ReadDirOutcome, SymlinkedDir, UnlinkFailure, UnlinkFlags, UnlinkResidue, chmod_path,
    confined_clone_file, confined_copy_then_unlink, confined_create_new, confined_link_anonymous,
    confined_rename, create_dir_all_via_sandbox_or_fallback, create_dir_beneath,
    create_new_via_sandbox_or_fallback, fchmodat, fchmodat_via_sandbox_or_fallback, fchownat,
    fchownat_via_sandbox_or_fallback, fstatat_follow, fstatat_nofollow, link_dest_arm,
    link_dest_via_sandbox_or_fallback, linkat, linkat_via_sandbox_or_fallback,
    lstat_via_sandbox_or_fallback, make_path_beneath, make_path_beneath_cwd, mkdirat,
    mkdirat_via_sandbox_or_fallback, mknodat_via_sandbox_or_fallback, nofollow_open_may_be_symlink,
    open_basis_via_sandbox_or_fallback, open_dir_beneath, open_dir_beneath_nofollow,
    open_inplace_output_via_sandbox_or_fallback, open_write_via_sandbox_or_fallback, openat,
    openat_via_sandbox_or_fallback, read_dir_via_sandbox_or_fallback, readlinkat,
    readlinkat_via_sandbox_or_fallback, recursive_unlinkat,
    recursive_unlinkat_via_sandbox_or_fallback, renameat, renameat_via_sandbox_or_fallback,
    secure_chmod_at, secure_chmod_at_dirfd, secure_chown_at, secure_chown_at_dirfd,
    secure_utimes_at, secure_utimes_at_dirfd, stat_via_sandbox_or_fallback, symlinkat,
    symlinkat_via_sandbox_or_fallback, unlink_path, unlink_via_sandbox_or_fallback, unlinkat,
    utimensat, utimensat_via_sandbox_or_fallback,
};
#[cfg(unix)]
pub use files_from_walk::FilesFromBase;
#[cfg(unix)]
pub use held_dir::HeldDir;
pub use inplace_open::{InplaceResolution, open_inplace_output};
pub use kernel_version::{
    IO_URING_MIN_KERNEL, IoUringRequirement, KernelVersion, LinkatRequirement, PbufRingRequirement,
    SendZcRequirement, StatxRenameatRequirement, VersionRequirement, log_io_uring_probe_result,
    parse_kernel_version,
};
#[cfg(unix)]
pub use linux_capabilities::openat2_supported;
pub use nofollow_open::{open_basis_nofollow, open_basis_secure};
#[cfg(unix)]
pub use owner_walk::{
    OperatorBasisEntry, enter_confined_dir, may_read_by_mode, operator_basis_entry,
    operator_create_dir_all, operator_create_dir_all_confined, operator_link_confined,
    operator_link_confined_at, operator_make_path, operator_mkdir, operator_mknod_confined,
    operator_open_append, operator_open_basis_read, operator_open_create_new,
    operator_open_create_new_confined, operator_open_destination, operator_open_dir,
    operator_open_for_attrs, operator_open_read, operator_open_read_confined,
    operator_open_read_confined_at, operator_open_recv, operator_open_rw_create,
    operator_open_write_create, operator_open_write_create_confined,
    operator_read_scanned_file_confined, operator_read_to_string, operator_read_to_string_confined,
    operator_remove_file_confined, operator_rename, operator_rename_confined,
    operator_rename_confined_at, operator_symlink_confined, operator_symlink_metadata,
    operator_symlink_metadata_confined, owner_trusted_parent, owner_trusted_parent_kind,
    symlink_owner_is_trusted,
};
#[cfg(unix)]
pub use path_node::{mkfifo, mknod};
pub use refs_detect::{clear_refs_cache, is_refs_filesystem};
#[cfg(unix)]
pub use secure_dir::{open_trusted_dir, secure_open_dir};
pub use source_roots::SourceRoots;
// Non-unix `send_file_to_fd_with_policy` stub silently routes bytes to
// `io::sink` (data-loss footgun for any future caller). Gate the public
// re-export on unix; the stub stays available in-crate for symbol parity.
// See WIN-S.LAND.1.a audit confirming zero external callers.
pub use dontcache_writer::{DontcacheFileWriter, dontcache_read_exact, dontcache_supported};
#[cfg(unix)]
pub use sendfile::send_file_to_fd_with_policy;
pub use socket_options::{
    DEFAULT_TCP_FASTOPEN_QLEN, DEFAULT_TCP_NOTSENT_LOWAT, MAX_SOCKET_BUFFER_SIZE,
    connectx_fastopen_raw, connectx_fastopen_supported, enable_tcp_fastopen_connect_raw,
    enable_tcp_fastopen_listener, enable_tcp_fastopen_raw, rearm_tcp_quickack,
    reuse_port_supported, set_listener_int_option, set_so_busy_poll, set_so_max_pacing_rate,
    set_socket_buffer_sizes, set_socket_int_option, set_socket_int_option_raw, set_tcp_cork,
    set_tcp_notsent_lowat, set_tcp_quickack, so_busy_poll_supported, so_max_pacing_rate_supported,
    tcp_cork_supported, tcp_fastopen_connect_supported, tcp_fastopen_listener_supported,
    tcp_notsent_lowat_supported, tcp_quickack_supported,
};
#[cfg(target_os = "linux")]
pub use splice::DEFAULT_PIPE_CAPACITY;
#[cfg(unix)]
pub use splice::recv_fd_to_file;
pub use splice::{SplicePipe, is_splice_available, is_splice_enabled};
#[cfg(unix)]
pub use splice::{try_splice_to_file, try_vmsplice_to_file};
pub use stdio_blocking::{force_blocking_stderr, force_blocking_stdio, force_nonblocking_stdio};
pub use stdio_shutdown::shutdown_stdio_write;
pub use vmsplice_writer::{VMSPLICE_MIN_CHUNK, VmspliceFileWriter};

pub use macos_io::{
    F_NOCACHE_THRESHOLD, MAX_IOV_COUNT, MacosWriter, apply_sequential_read_hint, is_nocache_set,
    open_sequential_read, set_nocache, writev_buffers,
};

pub use kqueue::{KEvent, KEventFilter, KqueueLoop, is_kqueue_available};

pub use mmap_reader::MmapReader;
pub use o_tmpfile::{
    AnonymousTempFile, OTmpfileSupport, TempFileResult, link_anonymous_tmpfile,
    o_tmpfile_available, o_tmpfile_probe, open_anonymous_tmpfile, open_temp_file,
};
#[cfg(target_os = "linux")]
pub use temp_file_strategy::AnonymousTempFileStrategy;
#[cfg(target_os = "windows")]
pub use temp_file_strategy::WindowsTempFileStrategy;
pub use temp_file_strategy::{
    DefaultTempFileStrategy, NamedTempFileStrategy, TempFileHandle, TempFileKind, TempFileStrategy,
};
pub use win_atomic_commit::is_cross_device;
#[cfg(windows)]
pub use win_atomic_commit::{create_new_no_follow, rename_no_follow};
pub use win_path::{
    LiteralRoot, absolute_path, literal_path, literal_unless_relative, plain_path, stays_below,
};
pub use win_sparse::mark_file_sparse;
pub use win_symlink::{
    WindowsDirLink, create_directory_symlink_or_junction, create_file_symlink,
    is_unprivileged_symlink_error, read_link_target,
};
pub use win_tmpfile::{
    WinDeleteOnCloseSupport, WinTempFileResult, WindowsTempFile, clear_delete_on_close,
    commit_delete_on_close, delete_on_close_available, open_delete_on_close_tmpfile,
    open_win_temp_file, rename_temp_to_dest, set_delete_on_close, win_tmpfile_probe,
};

pub use io_uring::{
    BgidAllocError, BgidAllocator, BgidSessionStats, BgidSnapshot, BufferRing, BufferRingConfig,
    BufferRingError, CancelOutcome, IORING_OP_LINKAT, IORING_OP_RENAMEAT, IORING_OP_STATX,
    IoUringConfig, IoUringDiskBatch, IoUringKernelInfo, IoUringOrStdReader, IoUringOrStdWriter,
    IoUringReader, IoUringReaderFactory, IoUringWriter, IoUringWriterFactory, LINKAT_MIN_KERNEL,
    OpTag, RENAME_EXCHANGE, RENAME_NOREPLACE, RENAME_WHITEOUT, RegisteredBufferGroup,
    RegisteredBufferSlot, RegisteredBufferStats, RegisteredBufferStatus, RenameAt2Args, RingLease,
    STATX_MIN_KERNEL, SessionPoolConfig, SessionRingPool, SharedCompletion, SharedRing,
    SharedRingConfig, StatxArgs, StatxResult, ThreadLocalRingLease, ThreadLocalRingPool,
    bgid_exhausted_count, bgid_inflight, bgid_peak_used, bgid_snapshot, buffer_id_from_cqe_flags,
    build_renameat2_sqe, build_renameat2_sqe_unchecked, build_statx_sqe, build_statx_sqe_unchecked,
    is_io_uring_available, is_sqpoll_disabled_by_policy, pbuf_ring_supported, reader_from_path,
    reader_from_path_with_depth, renameat2_blocking, renameat2_supported,
    set_sqpoll_disabled_by_policy, sqpoll_fell_back, statx_supported, submit_statx_batch,
    submit_statx_blocking, writer_from_file, writer_from_file_with_depth,
};

#[cfg(all(target_os = "linux", feature = "iouring-data-reads"))]
pub use io_uring::IoUringFileReader;

/// Reads `path` in full via the IUD-6 io_uring slurp wrapper.
///
/// Opens the file with `IoUringFileReader::open` and pulls the entire
/// contents through the registered-buffer `READ_FIXED` pipeline shared with
/// the main `IoUringReader`. Intended for opt-in dispatch on basis-file
/// reads above a callsite-defined size threshold; default builds neither
/// compile this entry point nor call it.
///
/// # Errors
///
/// Returns the underlying io_uring error if ring construction, submission,
/// or completion processing fails.
#[cfg(all(target_os = "linux", feature = "iouring-data-reads"))]
pub fn read_file_with_io_uring<P: AsRef<std::path::Path>>(path: P) -> std::io::Result<Vec<u8>> {
    IoUringFileReader::open(path.as_ref())?.read_to_end()
}

/// Stub for non-Linux targets or when the `iouring-data-reads` feature is
/// disabled. Always returns [`std::io::ErrorKind::Unsupported`] so callers
/// fall back to their default reader.
#[cfg(not(all(target_os = "linux", feature = "iouring-data-reads")))]
pub fn read_file_with_io_uring<P: AsRef<std::path::Path>>(_path: P) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "iouring-data-reads feature is not enabled on this build",
    ))
}

#[cfg(all(target_os = "windows", feature = "iocp"))]
pub use iocp::post_completion as iocp_post_completion;
pub use iocp::{
    CompletionHandler, CompletionPump, IocpConfig, IocpDiskBatch, IocpError, IocpOrStdWriter,
    IocpPumpConfig, IocpWriter, IocpWriterFactory,
    bounce_copies_avoided as iocp_bounce_copies_avoided, iocp_availability_reason,
    is_iocp_available, oneshot_handler, skip_event_optimization_available,
    writer_from_file as iocp_writer_from_file,
};
#[cfg(all(target_os = "windows", feature = "transmitfile"))]
pub use iocp::{TRANSMIT_FILE_MAX_BYTES, try_transmit_file};

#[cfg(unix)]
pub use io_uring::{
    IoUringOrStdSocketReader, IoUringOrStdSocketWriter, IoUringSocketReader, IoUringSocketWriter,
    socket_reader_from_fd, socket_writer_from_fd, socket_writer_from_fd_zero_copy,
};

/// `IORING_OP_SEND_ZC` transport-send dispatch (Linux + `io_uring`).
///
/// Exposed when the `iouring-send-zc` cargo feature is enabled, which it is
/// by default. The
/// stub on non-Linux returns [`std::io::ErrorKind::Unsupported`] from every
/// method so cross-platform callers compile but never route real traffic
/// through the zero-copy path. See the module docs on `io_uring::send_zc`
/// for the buffer-lifetime contract.
#[cfg(feature = "iouring-send-zc")]
pub use io_uring::{SEND_ZC_DISPATCH_MIN_BYTES, ZeroCopySender};

/// Writes `data` to `path` via the io_uring registered-buffer write path.
///
/// When compiled with both `target_os = "linux"` and the
/// `iouring-data-writes` feature, this dispatches to the live
/// [`io_uring::write_file_with_io_uring`] helper which reuses
/// [`io_uring::IoUringWriter`] and the registered-buffer pool. On every other
/// configuration, the function returns `io::ErrorKind::Unsupported` so
/// callers can fall back to their existing copy path.
///
/// # Errors
///
/// Returns `io::ErrorKind::Unsupported` when the platform or feature gate
/// disables the io_uring data-write path. On Linux with the feature on,
/// propagates ring-construction, submission, and fsync errors from the
/// underlying writer.
#[cfg(all(target_os = "linux", feature = "iouring-data-writes"))]
pub fn write_file_with_io_uring(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    io_uring::write_file_with_io_uring(path, data)
}

/// Stub for non-Linux targets or when `iouring-data-writes` is disabled.
///
/// Always returns `io::ErrorKind::Unsupported`. Callers should treat this
/// outcome as the signal to use their standard write path.
#[cfg(not(all(target_os = "linux", feature = "iouring-data-writes")))]
pub fn write_file_with_io_uring(_path: &std::path::Path, _data: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "iouring-data-writes feature is not enabled for this build",
    ))
}

pub use io_uring_common::IoBackend;
pub use io_uring_depth::{
    IO_URING_DEPTH_MAX, IO_URING_DEPTH_MIN, IoUringDepthError, validate_io_uring_depth,
};
pub use io_uring_ops::{hard_link, try_rename_via_io_uring, try_statx_batch_via_io_uring};
pub use policy::{
    BackendPolicy, BasisReadBackend, CowPolicy, IoUringPolicy, IocpPolicy,
    MMAP_TO_SQPOLL_THRESHOLD, MMAP_TO_SQPOLL_THRESHOLD_ENV, ZERO_COPY_ENV, ZeroCopyPolicy,
    choose_basis_read_backend, choose_basis_read_backend_with_threshold,
    mmap_to_sqpoll_threshold_bytes, resolve_server_zero_copy_policy, send_zc_policy_permits,
    server_zero_copy_policy,
};
pub use send_zc_stats::{SendZcStats, send_zc_stats};
pub use source_prefetch::{
    PREFETCH_MAX_FILE_LEN, PrefetchOpen, PrefetchRequest, PrefetchedSource, prefetch_sources,
};
pub use sqpoll_basis::{
    MAX_WIRED_WINDOW_BYTES, MlockError, WiredBasisWindow, mlock_attempts, mlock_downgrades,
};
pub use status::{
    IoUringRestriction, detect_io_uring_restriction, io_uring_availability_reason,
    io_uring_capability_matrix, io_uring_kernel_info, io_uring_status_detail, iocp_status_detail,
    platform_io_capabilities,
};

/// Whether `error` is the ownership walk's security refusal.
///
/// The walk refuses a path component that is a symlink owned by neither uid 0
/// nor our effective uid, and reports it as `ELOOP`. Callers that mirror
/// upstream's non-fatal handling of a failed auxiliary-file open need to
/// recognise that refusal without duplicating the errno, so the crate that
/// produces it also owns the predicate that names it.
///
/// `ELOOP` is deliberate rather than `EXDEV`: callers treat `EXDEV` as
/// cross-device and fall back to copy+remove, which would defeat the refusal.
/// `std::io::ErrorKind::FilesystemLoop` is still unstable, so the comparison is
/// on the raw errno.
///
/// On Windows it is the refusal of a link that leaves the entered destination;
/// there is no `st_uid` to trust there.
///
/// # Upstream Reference
///
/// - `syscall.c:665` - `if (lst.st_uid != 0 && lst.st_uid != trusted_uid)`
///   refuses with `ELOOP`.
#[must_use]
pub fn is_symlink_refusal(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(win_dest_walk::REFUSED)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = error;
        false
    }
}
