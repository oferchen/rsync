//! The error of a connection the peer cut, as the operating system reports it.

use std::io;

#[cfg(unix)]
const CONNECTION_RESET: i32 = libc::ECONNRESET;
/// `WSAECONNRESET`.
#[cfg(not(unix))]
const CONNECTION_RESET: i32 = 10054;

#[cfg(unix)]
const CONNECTION_TIMED_OUT: i32 = libc::ETIMEDOUT;
/// `WSAETIMEDOUT`.
#[cfg(not(unix))]
const CONNECTION_TIMED_OUT: i32 = 10060;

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

/// The error of a connection whose peer has not answered for so long that the
/// system gives it up.
///
/// The kind is not `TimedOut`, because that kind stands for `--timeout`. The
/// operating system's error is inside, for the report.
#[must_use]
pub fn connection_timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        io::Error::from_raw_os_error(CONNECTION_TIMED_OUT),
    )
}

#[cfg(test)]
mod tests {
    use super::{connection_reset, connection_timed_out};
    use std::io;

    /// The exit code of a cut connection is chosen by this kind.
    #[test]
    fn the_error_number_is_a_connection_reset() {
        assert_eq!(connection_reset().kind(), io::ErrorKind::ConnectionReset);
    }

    /// `--timeout` gives exit code 30 and a lost connection 10.
    #[test]
    fn a_lost_connection_is_not_an_expired_timeout() {
        let error = connection_timed_out();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        let inner = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<io::Error>())
            .expect("the system's error");
        assert_eq!(inner.kind(), io::ErrorKind::TimedOut);
    }
}
