//! Non-Linux platform tests for the splice module.

use super::super::*;

#[test]
fn test_splice_pipe_unavailable_on_non_linux() {
    assert!(!is_splice_available());
    assert!(SplicePipe::new().is_err());
    assert!(SplicePipe::with_capacity(1024).is_err());
}

#[cfg(unix)]
mod unix_fallback_tests {
    use super::super::super::syscalls::copy_fd_to_fd;
    use super::super::super::*;
    use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn test_splice_unavailable_on_non_linux() {
        let file = test_support::create_named_tempfile();
        let err = try_splice_to_file(file.as_file(), file.as_file(), 1024).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn test_vmsplice_unavailable_on_non_linux() {
        let file = test_support::create_named_tempfile();
        let err = try_vmsplice_to_file(b"test data", file.as_file()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Unsupported);
    }

    /// Sends `content` over a socket pair, receives it with `recv`, and
    /// checks that exactly `content` arrived.
    fn assert_receives(
        content: &[u8],
        recv: impl Fn(
            std::os::fd::BorrowedFd<'_>,
            std::os::fd::BorrowedFd<'_>,
            u64,
        ) -> std::io::Result<u64>,
    ) {
        let mut dest = test_support::create_named_tempfile();
        let (socket, mut send) = UnixStream::pair().unwrap();
        send.write_all(content).unwrap();
        drop(send);

        let received = recv(socket.as_fd(), dest.as_file().as_fd(), content.len() as u64).unwrap();

        assert_eq!(received, content.len() as u64);
        dest.seek(SeekFrom::Start(0)).unwrap();
        let mut file_content = Vec::new();
        dest.read_to_end(&mut file_content).unwrap();
        assert_eq!(file_content, content);
    }

    #[test]
    fn test_recv_fd_to_file_uses_fallback() {
        // Without splice, recv_fd_to_file is the buffered read/write loop.
        assert_receives(
            b"Testing recv_fd_to_file fallback on non-Linux unix",
            |s, d, n| recv_fd_to_file(s, d, n),
        );
    }

    #[test]
    fn test_copy_fd_to_fd_on_non_linux() {
        assert_receives(
            b"Fallback path direct test on non-Linux unix",
            copy_fd_to_fd,
        );
    }
}
