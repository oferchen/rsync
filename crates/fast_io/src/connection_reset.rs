//! The error of a connection the peer cut, as the operating system reports it.

use std::io;

#[cfg(unix)]
const CONNECTION_RESET: i32 = libc::ECONNRESET;
/// `WSAECONNRESET`.
#[cfg(not(unix))]
const CONNECTION_RESET: i32 = 10054;

/// The error `read(2)` returns on a TCP connection that the peer reset.
///
/// For a transport that learns of the cut in another way, such as a QUIC
/// close frame. The error number makes the report read like that of a TCP
/// connection.
///
/// upstream: io.c:perform_io() prints `read error` with the error number.
#[must_use]
pub fn connection_reset() -> io::Error {
    io::Error::from_raw_os_error(CONNECTION_RESET)
}

#[cfg(test)]
mod tests {
    use super::connection_reset;
    use std::io;

    /// The exit code of a cut connection is chosen by this kind.
    #[test]
    fn the_error_number_is_a_connection_reset() {
        assert_eq!(connection_reset().kind(), io::ErrorKind::ConnectionReset);
    }
}
