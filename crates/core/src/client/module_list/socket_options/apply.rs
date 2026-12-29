//! Public entry point for applying socket options to a pre-connect socket.
//!
//! Parses a comma/whitespace-separated option string and applies each
//! option via platform-specific `setsockopt` calls.
// upstream: socket.c:837 set_socket_options()

use std::ffi::OsStr;

use super::lookup::{intern_name, lookup_socket_option, parse_socket_integer};
use super::types::{ParsedSocketOption, SocketOptionKind};

/// Applies caller-provided socket options to the supplied socket.
///
/// The option string is a comma/whitespace-separated list of names with
/// optional `=value` suffixes:
///
/// - `SO_KEEPALIVE`
/// - `SO_SNDBUF=65536`
/// - `TCP_NODELAY`
/// - `IPTOS_LOWDELAY` (Unix only)
///
/// Must be called on `socket` before `connect(2)` - upstream:
/// socket.c:434-435 applies `set_socket_options(s, sockopts)` immediately
/// before `connect(s, ...)` so options that shape the SYN (e.g.
/// `SO_SNDBUF`/`SO_RCVBUF` window scaling) actually take effect; setting
/// them after `connect(2)` returns is a no-op for the handshake.
///
/// upstream: socket.c:set_socket_options() is `void` - every parse or
/// `setsockopt(2)` failure warns to stderr and `continue`s the loop, so a bad
/// option never aborts the connection. We mirror that warn-and-continue
/// contract rather than propagating a fatal error.
pub(crate) fn apply_socket_options(socket: &socket2::Socket, options: &OsStr) {
    apply_socket_options_reporting(socket, options, &mut |text| eprintln!("{text}"));
}

/// Applies an upstream socket-options string to `socket`, handing each
/// warning line to `report` instead of printing it.
///
/// This is the one parser for both the client's `--sockopts` and the daemon's
/// `socket options` / `--sockopts`: upstream uses the single
/// socket.c:set_socket_options() for all of them, and its `rprintf(FERROR)`
/// lands wherever the calling process sends errors - the terminal for a
/// client, the log for a daemon. An option whose value is refused is left out.
pub fn apply_socket_options_reporting(
    socket: &socket2::Socket,
    options: &OsStr,
    report: &mut dyn FnMut(String),
) {
    let list = options.to_string_lossy();

    if list.trim().is_empty() {
        return;
    }

    let mut parsed = Vec::new();

    for token in list
        .split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
        .filter(|token| !token.is_empty())
    {
        let (name, value_str) = match token.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (token, None),
        };

        let Some(kind) = lookup_socket_option(name) else {
            // upstream: socket.c:863-866 - an unknown option name reports
            // `rprintf(FERROR,"Unknown socket option %s\n",tok)` and `continue`s.
            report(format!("Unknown socket option {name}"));
            continue;
        };

        let explicit_value = match kind {
            // upstream: SOCKOPT_FIXED - the option is left out, not applied
            // with its fixed value.
            #[cfg(not(target_family = "windows"))]
            SocketOptionKind::On { .. } => {
                if value_str.is_some() {
                    report(format!("Socket option {name} does not take a value"));
                    continue;
                }
                None
            }
            SocketOptionKind::Bool { .. } | SocketOptionKind::Int { .. } => {
                let Some(value) = value_str.map_or(Some(1), parse_socket_integer) else {
                    report(format!("Invalid integer value for socket option {name}"));
                    continue;
                };
                Some(value)
            }
        };
        parsed.push(ParsedSocketOption {
            kind,
            explicit_value,
            name: intern_name(name),
        });
    }

    for option in parsed {
        if let Err(error) = option.apply(socket) {
            // upstream: socket.c:889-892 - a failed `setsockopt(2)` reports
            // `rsyserr(FERROR, errno, "failed to set socket option %s")` and
            // keeps applying the remaining options.
            report(format!(
                "failed to set socket option {}: {}",
                option.name(),
                logging::upstream_errno_text(&error)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_socket_options, apply_socket_options_reporting};

    /// Builds a connected `socket2::Socket`, mirroring the pre-connect socket
    /// `apply_socket_options` runs against (upstream: socket.c:434-435 -
    /// `set_socket_options()` must run before `connect(2)`). The accept thread
    /// only needs to complete the handshake; the options under test are applied
    /// (and read back) after connect for test convenience, which does not
    /// change the option semantics being exercised here.
    fn connected_socket() -> (socket2::Socket, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let addr = listener.local_addr().expect("addr");

        let handle = std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let stream = std::net::TcpStream::connect(addr).expect("connect");
        (socket2::Socket::from(stream), handle)
    }

    #[test]
    fn apply_socket_options_sets_send_buffer_size() {
        let (socket, handle) = connected_socket();

        apply_socket_options(&socket, std::ffi::OsStr::new("SO_SNDBUF=32768"));

        let reported = socket.send_buffer_size().expect("query send buffer size");
        assert!(reported >= 32768);

        drop(socket);
        handle.join().expect("accept thread completes");
    }

    /// upstream: socket.c:863-866 - an unknown option name warns
    /// (`Unknown socket option %s`) and `continue`s; `set_socket_options()` is
    /// `void`, so a bogus name must never abort the connection. A later valid
    /// option in the same string must still be applied, proving the loop
    /// continued past the unknown token instead of bailing out.
    #[test]
    fn apply_socket_options_warns_and_continues_on_unknown_name() {
        let (socket, handle) = connected_socket();

        apply_socket_options(
            &socket,
            std::ffi::OsStr::new("SO_NOTREAL=1,SO_SNDBUF=32768"),
        );

        assert!(
            socket.send_buffer_size().expect("query send buffer size") >= 32768,
            "valid option after an unknown one must still apply"
        );

        drop(socket);
        handle.join().expect("accept thread completes");
    }

    /// Applies `options` and returns the reported lines.
    fn reported(socket: &socket2::Socket, options: &str) -> Vec<String> {
        let mut lines = Vec::new();
        apply_socket_options_reporting(socket, std::ffi::OsStr::new(options), &mut |line| {
            lines.push(line);
        });
        lines
    }

    /// `SO_SNDBUF=12x` was applied as 12 without a word: a typo set a tiny
    /// buffer. The value is refused, the option left alone, and the rest of the
    /// list still applies.
    ///
    /// upstream: rsync 3.5.3 socket.c set_socket_options(), `SOCKOPT_INTEGER`.
    #[test]
    fn an_invalid_integer_leaves_the_option_alone() {
        let (socket, handle) = connected_socket();
        socket.set_send_buffer_size(65536).expect("set send buffer");
        let before = socket.send_buffer_size().expect("query send buffer");

        assert_eq!(
            reported(&socket, "SO_SNDBUF=12x,SO_KEEPALIVE"),
            ["Invalid integer value for socket option SO_SNDBUF"]
        );
        assert_eq!(socket.send_buffer_size().expect("query"), before);
        assert!(socket.keepalive().expect("query keepalive"));

        drop(socket);
        handle.join().expect("accept thread completes");
    }

    /// upstream: rsync 3.5.3 socket.c set_socket_options(), `SOCKOPT_FIXED` -
    /// an option with a fixed value is refused when it is given one, also an
    /// empty one. 3.5.2 warned with other words and applied it.
    #[cfg(not(target_family = "windows"))]
    #[test]
    fn a_fixed_option_with_a_value_is_refused() {
        let (socket, handle) = connected_socket();

        for options in ["IPTOS_LOWDELAY=5", "IPTOS_LOWDELAY="] {
            assert_eq!(
                reported(&socket, options),
                ["Socket option IPTOS_LOWDELAY does not take a value"]
            );
            assert_eq!(socket.tos_v4().expect("query the type of service"), 0);
        }
        assert!(reported(&socket, "IPTOS_LOWDELAY").is_empty());
        assert_ne!(socket.tos_v4().expect("query the type of service"), 0);

        drop(socket);
        handle.join().expect("accept thread completes");
    }
}
