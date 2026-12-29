//! Socket option parsing and application for rsync daemon connections.
//!
//! Translates user-facing option strings (e.g. `SO_KEEPALIVE,TCP_NODELAY`)
//! into platform-specific `setsockopt` calls on the pre-connect socket.
// upstream: socket.c:888 set_socket_options()

mod apply;
mod consts;
mod lookup;
mod types;

pub(crate) use apply::apply_socket_options;
pub use apply::apply_socket_options_reporting;

#[cfg(test)]
mod tests {
    use super::consts;
    #[cfg(not(target_family = "windows"))]
    use super::consts::{IPTOS_LOWDELAY, IPTOS_THROUGHPUT};
    use super::lookup::{intern_name, lookup_socket_option, parse_socket_integer};
    use super::types::SocketOptionKind;

    /// upstream: rsync 3.5.3 socket.c `parse_socket_integer()` - a sign, digits
    /// and nothing else, up to the limits of an `int`.
    #[test]
    fn parse_socket_integer_accepts_a_whole_int() {
        for (text, value) in [
            ("0", 0),
            ("65536", 65536),
            ("+70000", 70000),
            ("-1", -1),
            ("2147483647", i32::MAX),
            ("-2147483648", i32::MIN),
        ] {
            assert_eq!(parse_socket_integer(text), Some(value), "{text}");
        }
    }

    /// Read as `atoi()` does, each of these became a number nobody typed.
    #[test]
    fn parse_socket_integer_refuses_everything_else() {
        for text in [
            "",
            "+",
            "-",
            "+-1",
            "12x",
            "0x10",
            "yes",
            " 1",
            "1 ",
            "1.5",
            "2147483648",
            "9999999999",
        ] {
            assert_eq!(parse_socket_integer(text), None, "{text:?}");
        }
    }

    #[test]
    fn lookup_socket_option_finds_so_keepalive() {
        let result = lookup_socket_option("SO_KEEPALIVE");
        assert!(result.is_some());
        let SocketOptionKind::Bool { level, option } = result.unwrap() else {
            panic!("expected Bool variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_KEEPALIVE);
    }

    #[test]
    fn lookup_socket_option_finds_so_sndbuf() {
        let result = lookup_socket_option("SO_SNDBUF");
        assert!(result.is_some());
        let SocketOptionKind::Int { level, option } = result.unwrap() else {
            panic!("expected Int variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_SNDBUF);
    }

    #[test]
    fn lookup_socket_option_finds_tcp_nodelay() {
        let result = lookup_socket_option("TCP_NODELAY");
        assert!(result.is_some());
        let SocketOptionKind::Bool { level, option } = result.unwrap() else {
            panic!("expected Bool variant");
        };
        assert_eq!(level, consts::IPPROTO_TCP);
        assert_eq!(option, consts::TCP_NODELAY);
    }

    #[test]
    fn lookup_socket_option_returns_none_for_unknown() {
        assert!(lookup_socket_option("UNKNOWN_OPTION").is_none());
        assert!(lookup_socket_option("SO_INVALID").is_none());
        assert!(lookup_socket_option("").is_none());
    }

    #[cfg(not(target_family = "windows"))]
    #[test]
    fn lookup_socket_option_finds_iptos_lowdelay() {
        let result = lookup_socket_option("IPTOS_LOWDELAY");
        assert!(result.is_some());
        match result.unwrap() {
            SocketOptionKind::On {
                level,
                option,
                value,
            } => {
                assert_eq!(level, fast_io::socket_options::IPPROTO_IP);
                assert_eq!(option, fast_io::socket_options::IP_TOS);
                assert_eq!(value, IPTOS_LOWDELAY);
            }
            _ => panic!("expected On variant"),
        }
    }

    #[cfg(not(target_family = "windows"))]
    #[test]
    fn lookup_socket_option_finds_iptos_throughput() {
        let result = lookup_socket_option("IPTOS_THROUGHPUT");
        assert!(result.is_some());
        match result.unwrap() {
            SocketOptionKind::On {
                level,
                option,
                value,
            } => {
                assert_eq!(level, fast_io::socket_options::IPPROTO_IP);
                assert_eq!(option, fast_io::socket_options::IP_TOS);
                assert_eq!(value, IPTOS_THROUGHPUT);
            }
            _ => panic!("expected On variant"),
        }
    }

    #[test]
    fn intern_name_returns_static_str_for_known_options() {
        assert_eq!(intern_name("SO_KEEPALIVE"), "SO_KEEPALIVE");
        assert_eq!(intern_name("SO_REUSEADDR"), "SO_REUSEADDR");
        assert_eq!(intern_name("SO_BROADCAST"), "SO_BROADCAST");
        assert_eq!(intern_name("SO_SNDBUF"), "SO_SNDBUF");
        assert_eq!(intern_name("SO_RCVBUF"), "SO_RCVBUF");
        assert_eq!(intern_name("SO_SNDLOWAT"), "SO_SNDLOWAT");
        assert_eq!(intern_name("SO_RCVLOWAT"), "SO_RCVLOWAT");
        assert_eq!(intern_name("SO_SNDTIMEO"), "SO_SNDTIMEO");
        assert_eq!(intern_name("SO_RCVTIMEO"), "SO_RCVTIMEO");
        assert_eq!(intern_name("TCP_NODELAY"), "TCP_NODELAY");
        assert_eq!(intern_name("IPTOS_LOWDELAY"), "IPTOS_LOWDELAY");
        assert_eq!(intern_name("IPTOS_THROUGHPUT"), "IPTOS_THROUGHPUT");
    }

    #[test]
    fn lookup_socket_option_finds_so_reuseaddr() {
        let result = lookup_socket_option("SO_REUSEADDR");
        assert!(result.is_some());
        let SocketOptionKind::Bool { level, option } = result.unwrap() else {
            panic!("expected Bool variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_REUSEADDR);
    }

    #[test]
    fn lookup_socket_option_finds_so_rcvbuf() {
        let result = lookup_socket_option("SO_RCVBUF");
        assert!(result.is_some());
        let SocketOptionKind::Int { level, option } = result.unwrap() else {
            panic!("expected Int variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_RCVBUF);
    }

    #[test]
    fn lookup_socket_option_finds_so_sndtimeo() {
        let result = lookup_socket_option("SO_SNDTIMEO");
        assert!(result.is_some());
        let SocketOptionKind::Int { level, option } = result.unwrap() else {
            panic!("expected Int variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_SNDTIMEO);
    }

    #[test]
    fn lookup_socket_option_finds_so_rcvtimeo() {
        let result = lookup_socket_option("SO_RCVTIMEO");
        assert!(result.is_some());
        let SocketOptionKind::Int { level, option } = result.unwrap() else {
            panic!("expected Int variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_RCVTIMEO);
    }

    #[cfg(any(target_family = "unix", target_os = "windows"))]
    #[test]
    fn lookup_socket_option_finds_so_broadcast() {
        let result = lookup_socket_option("SO_BROADCAST");
        assert!(result.is_some());
        let SocketOptionKind::Bool { level, option } = result.unwrap() else {
            panic!("expected Bool variant");
        };
        assert_eq!(level, consts::SOL_SOCKET);
        assert_eq!(option, consts::SO_BROADCAST);
    }
}
