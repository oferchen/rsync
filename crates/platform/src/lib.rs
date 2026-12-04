//! Platform-specific unsafe code isolation for oc-rsync.
//!
//! This crate encapsulates all platform FFI (libc, Windows API) behind safe
//! public APIs. Higher-level crates (daemon, cli, core) depend on this crate
//! and remain 100% safe Rust.
//!
//! # Unix
//!
//! Uses `nix` for safe POSIX wrappers where available (chroot, setuid, setgid,
//! setsid, getuid, dup2, close, open). Falls back to `libc` for operations
//! not covered by nix (setgroups on macOS, fork, getgrnam_r).
//!
//! # Windows
//!
//! Uses the `windows` crate for Win32 API bindings. Unsafe blocks are required
//! for FFI calls but are scoped to individual functions.
//!
//! # Safety Policy
//!
//! This crate uses `#![deny(unsafe_code)]` at the crate level. Individual
//! functions that require unsafe are annotated with `#[allow(unsafe_code)]`
//! and include detailed `// SAFETY:` comments.

#![deny(unsafe_code)]
#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]

/// C ABI type aliases (`off_t`, `ino_t`, `time_t`) for the `--version` report.
pub mod c_types;
/// Process daemonization - fork, setsid, and stdio redirection.
pub mod daemonize;
/// Environment variable manipulation with RAII restoration.
pub mod env;
/// Typed platform error variants used by daemon/cli/core for I/O failures.
pub mod error;
/// Passing a descriptor plus a metadata record over a socket pair (Unix only).
pub mod fd_pass;
/// System group membership lookups.
pub mod group;
/// Per-instant local timezone offset (mirrors upstream `timestring()`'s
/// `localtime_r`), used to render file modtimes in local time.
pub mod local_time;
/// Process `LC_CTYPE` locale adoption and codeset discovery (mirrors
/// upstream's `setlocale(LC_CTYPE, "")` and `nl_langinfo(CODESET)`).
pub mod locale;
/// Process-wide memory policy applied at startup (jemalloc tuning, transparent huge pages).
pub mod memory;
/// Windows account name to RID resolution and the `AI_NUMERICHOST` hint.
pub mod name_resolution;
/// Network interface name and index lookups for IPv6 scope ids.
pub mod net_interface;
/// Netgroup host-membership lookup for daemon `hosts allow`/`hosts deny`
/// `@netgroup` tokens.
pub mod netgroup;
#[cfg(unix)]
pub mod peer_name;
/// Process privilege operations - chroot and uid/gid dropping.
pub mod priority;
pub mod privilege;
/// Child-process umask and pidfd handles.
#[cfg(unix)]
pub mod process;
/// Process resource limits and usage (Unix only).
#[cfg(unix)]
pub mod resource;
/// Linux-only: the syscall allowlist for the daemon worker's seccomp filter.
#[cfg(target_os = "linux")]
pub mod seccomp;
/// Secrets file permission validation.
pub mod secrets;
/// Per-connection process splitting for the daemon (Unix only).
pub mod session_fork;
/// Per-connection session processes for the Windows daemon.
pub mod session_process;
/// Signal handler registration and shared atomic flags.
pub mod signal;
/// Host user and group database lookups (Unix).
#[cfg(unix)]
pub mod user_db;
/// Permanent identity switch for `--copy-as`.
#[cfg(any(unix, windows))]
pub mod user_switch;
/// Frame-registration shims the `x86_64-pc-windows-gnu` link needs.
pub mod windows_gnu_eh;
/// Windows Service Control Manager (SCM) integration.
pub mod windows_service;
