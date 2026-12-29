//! Option name resolution and value parsing.
//!
//! Maps user-facing option name strings (e.g. `"SO_KEEPALIVE"`) to their
//! corresponding `SocketOptionKind`, and provides the integer parser
//! for option values.

use super::consts;
#[cfg(not(target_family = "windows"))]
use super::consts::{IPTOS_LOWDELAY, IPTOS_THROUGHPUT};
use super::types::SocketOptionKind;

/// Resolves an option name to its `SocketOptionKind`.
///
/// Returns `None` for unrecognized names.
/// upstream: socket.c:888 set_socket_options()
pub(super) fn lookup_socket_option(name: &str) -> Option<SocketOptionKind> {
    match name {
        "SO_KEEPALIVE" => Some(SocketOptionKind::Bool {
            level: consts::SOL_SOCKET,
            option: consts::SO_KEEPALIVE,
        }),
        "SO_REUSEADDR" => Some(SocketOptionKind::Bool {
            level: consts::SOL_SOCKET,
            option: consts::SO_REUSEADDR,
        }),
        #[cfg(any(target_family = "unix", target_os = "windows"))]
        "SO_BROADCAST" => Some(SocketOptionKind::Bool {
            level: consts::SOL_SOCKET,
            option: consts::SO_BROADCAST,
        }),
        "SO_SNDBUF" => Some(SocketOptionKind::Int {
            level: consts::SOL_SOCKET,
            option: consts::SO_SNDBUF,
        }),
        "SO_RCVBUF" => Some(SocketOptionKind::Int {
            level: consts::SOL_SOCKET,
            option: consts::SO_RCVBUF,
        }),
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "solaris",
            target_os = "illumos",
            target_os = "aix",
            target_os = "haiku",
            target_os = "redox",
            target_os = "fuchsia",
            target_os = "nto",
            target_os = "vxworks",
            target_os = "hurd",
            target_os = "cygwin"
        ))]
        "SO_SNDLOWAT" => Some(SocketOptionKind::Int {
            level: fast_io::socket_options::SOL_SOCKET,
            option: fast_io::socket_options::SO_SNDLOWAT,
        }),
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "solaris",
            target_os = "illumos",
            target_os = "aix",
            target_os = "haiku",
            target_os = "redox",
            target_os = "fuchsia",
            target_os = "nto",
            target_os = "vxworks",
            target_os = "hurd",
            target_os = "cygwin"
        ))]
        "SO_RCVLOWAT" => Some(SocketOptionKind::Int {
            level: fast_io::socket_options::SOL_SOCKET,
            option: fast_io::socket_options::SO_RCVLOWAT,
        }),
        "SO_SNDTIMEO" => Some(SocketOptionKind::Int {
            level: consts::SOL_SOCKET,
            option: consts::SO_SNDTIMEO,
        }),
        "SO_RCVTIMEO" => Some(SocketOptionKind::Int {
            level: consts::SOL_SOCKET,
            option: consts::SO_RCVTIMEO,
        }),
        "TCP_NODELAY" => Some(SocketOptionKind::Bool {
            level: consts::IPPROTO_TCP,
            option: consts::TCP_NODELAY,
        }),
        #[cfg(not(target_family = "windows"))]
        "IPTOS_LOWDELAY" => Some(SocketOptionKind::On {
            level: fast_io::socket_options::IPPROTO_IP,
            option: fast_io::socket_options::IP_TOS,
            value: IPTOS_LOWDELAY,
        }),
        #[cfg(not(target_family = "windows"))]
        "IPTOS_THROUGHPUT" => Some(SocketOptionKind::On {
            level: fast_io::socket_options::IPPROTO_IP,
            option: fast_io::socket_options::IP_TOS,
            value: IPTOS_THROUGHPUT,
        }),
        _ => None,
    }
}

/// Parses a socket option value: an optional sign, then only digits, within
/// the range of a C `int`. Anything else is `None`.
///
/// upstream: rsync 3.5.3 socket.c `parse_socket_integer()`.
pub(super) fn parse_socket_integer(raw: &str) -> Option<std::ffi::c_int> {
    raw.parse().ok()
}

/// Interns well-known option names into static string slices so error paths
/// can safely hold references without allocating.
pub(super) fn intern_name(name: &str) -> &'static str {
    match name {
        "SO_KEEPALIVE" => "SO_KEEPALIVE",
        "SO_REUSEADDR" => "SO_REUSEADDR",
        "SO_BROADCAST" => "SO_BROADCAST",
        "SO_SNDBUF" => "SO_SNDBUF",
        "SO_RCVBUF" => "SO_RCVBUF",
        "SO_SNDLOWAT" => "SO_SNDLOWAT",
        "SO_RCVLOWAT" => "SO_RCVLOWAT",
        "SO_SNDTIMEO" => "SO_SNDTIMEO",
        "SO_RCVTIMEO" => "SO_RCVTIMEO",
        "TCP_NODELAY" => "TCP_NODELAY",
        "IPTOS_LOWDELAY" => "IPTOS_LOWDELAY",
        "IPTOS_THROUGHPUT" => "IPTOS_THROUGHPUT",
        other => {
            debug_assert!(false, "unexpected socket option '{other}'");
            ""
        }
    }
}
