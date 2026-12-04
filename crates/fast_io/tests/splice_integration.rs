//! Integration tests for the splice zero-copy transfer module.
//!
//! These tests exercise `fast_io::splice` public APIs from the consumer
//! perspective - verifying that `try_splice_to_file`, `recv_fd_to_file`,
//! and `is_splice_available` behave correctly across platforms with
//! realistic payloads, boundary conditions, and error scenarios.

use fast_io::splice::is_splice_available;
#[cfg(unix)]
use fast_io::splice::{recv_fd_to_file, try_splice_to_file};

#[test]
fn splice_availability_is_deterministic() {
    // Repeated calls must return the same cached result.
    assert_eq!(is_splice_available(), is_splice_available());
}

#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn try_splice_returns_unsupported_on_non_linux() {
    assert!(!is_splice_available());
    let file = test_support::create_named_tempfile();
    let err = try_splice_to_file(file.as_file(), file.as_file(), 1024).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
}

/// Returns the receiving end of a socket pair whose peer, on its own thread,
/// writes `content` and then closes, so the receiver sees EOF after the data.
#[cfg(unix)]
fn socket_with_payload(
    content: Vec<u8>,
) -> (std::os::unix::net::UnixStream, std::thread::JoinHandle<()>) {
    use std::io::Write;

    let (recv, mut send) = std::os::unix::net::UnixStream::pair().expect("socketpair");
    let writer = std::thread::spawn(move || send.write_all(&content).expect("write payload"));
    (recv, writer)
}

/// Verifies that `dest` contains exactly `expected` after seeking to the start.
#[cfg(unix)]
fn assert_file_contents(dest: &mut tempfile::NamedTempFile, expected: &[u8]) {
    use std::io::{Read, Seek, SeekFrom};

    dest.seek(SeekFrom::Start(0)).unwrap();
    let mut buf = Vec::new();
    dest.read_to_end(&mut buf).unwrap();
    assert_eq!(buf.len(), expected.len(), "file length mismatch");
    assert_eq!(buf, expected, "file content mismatch");
}

/// A byte pattern of `len` bytes cycling through `modulus` values.
#[cfg(unix)]
fn pattern(len: usize, modulus: usize) -> Vec<u8> {
    (0..len).map(|i| (i % modulus) as u8).collect()
}

/// Sends `content`, receives up to `request` bytes with `recv_fd_to_file`,
/// and checks that exactly `content` arrived.
#[cfg(unix)]
fn assert_recv(content: Vec<u8>, request: u64) {
    let mut dest = test_support::create_named_tempfile();
    let (recv, writer) = socket_with_payload(content.clone());

    let received = recv_fd_to_file(&recv, dest.as_file(), request).unwrap();
    writer.join().unwrap();

    assert_eq!(received, content.len() as u64);
    assert_file_contents(&mut dest, &content);
}

/// Unix fallback tests (run on all unix platforms including Linux).
#[cfg(unix)]
mod fallback {
    use super::*;

    #[test]
    fn recv_fd_small_payload() {
        let content = b"hello splice fallback";
        assert_recv(content.to_vec(), content.len() as u64);
    }

    #[test]
    fn recv_fd_eof_before_length_exhausted() {
        // Source has fewer bytes than requested - stops at EOF.
        assert_recv(b"short".to_vec(), 1_000_000);
    }

    #[test]
    fn recv_fd_zero_length_source() {
        // Sender closes immediately - zero bytes transferred.
        assert_recv(Vec::new(), 4096);
    }

    #[test]
    fn recv_fd_binary_payload_roundtrip() {
        // All 256 byte values to verify binary-safe transfer.
        assert_recv((0..=255).collect(), 256);
    }

    #[test]
    fn recv_fd_just_below_threshold() {
        // 64KB - 1: always uses the buffered path on Linux.
        let size = 64 * 1024 - 1;
        assert_recv(pattern(size, 251), size as u64);
    }

    #[test]
    fn recv_fd_large_multichunk_transfer() {
        // 384KB - spans multiple internal buffer fills (buffer is 256KB).
        let size = 384 * 1024;
        assert_recv(pattern(size, 256), size as u64);
    }
}

/// Linux-specific splice tests.
#[cfg(target_os = "linux")]
mod linux_splice {
    use super::*;

    /// Sends `content`, splices up to `request` bytes, and checks that
    /// exactly `content` arrived.
    fn assert_splice(content: Vec<u8>, request: usize) {
        if !is_splice_available() {
            return;
        }
        let mut dest = test_support::create_named_tempfile();
        let (recv, writer) = socket_with_payload(content.clone());

        let spliced = try_splice_to_file(&recv, dest.as_file(), request).unwrap();
        writer.join().unwrap();

        assert_eq!(spliced, content.len());
        assert_file_contents(&mut dest, &content);
    }

    #[test]
    fn try_splice_basic_transfer() {
        let content = b"Integration test: basic splice socket-to-file transfer";
        assert_splice(content.to_vec(), content.len());
    }

    #[test]
    fn try_splice_at_exact_threshold() {
        // Exactly 64KB - the splice threshold boundary.
        assert_splice(pattern(64 * 1024, 256), 64 * 1024);
    }

    #[test]
    fn try_splice_multiple_chunks() {
        // 512KB requires 8 splice-chunk iterations (64KB each).
        assert_splice(pattern(512 * 1024, 256), 512 * 1024);
    }

    #[test]
    fn try_splice_eof_returns_partial() {
        // Ask for more bytes than available - splice returns what it got.
        assert_splice(b"partial data".to_vec(), 1_000_000);
    }

    #[test]
    fn try_splice_immediate_eof() {
        assert_splice(Vec::new(), 4096);
    }

    #[test]
    fn try_splice_unreadable_source_fd() {
        if !is_splice_available() {
            return;
        }
        let dest = test_support::create_named_tempfile();
        let write_only = std::fs::OpenOptions::new()
            .write(true)
            .open(dest.path())
            .unwrap();

        assert!(try_splice_to_file(&write_only, dest.as_file(), 1024).is_err());
    }

    #[test]
    fn try_splice_unwritable_dest_fd() {
        if !is_splice_available() {
            return;
        }
        let dest = test_support::create_named_tempfile();
        let read_only = std::fs::File::open(dest.path()).unwrap();
        let (recv, writer) = socket_with_payload(b"test".to_vec());

        let result = try_splice_to_file(&recv, &read_only, 4);
        writer.join().unwrap();

        assert!(result.is_err());
    }

    #[test]
    fn recv_fd_routes_large_through_splice() {
        // 128KB - above the 64KB threshold, takes the splice path.
        assert_recv(pattern(128 * 1024, 256), 128 * 1024);
    }

    #[test]
    fn recv_fd_routes_small_through_buffered() {
        // 32KB - below threshold, uses read/write even on Linux.
        assert_recv(pattern(32 * 1024, 256), 32 * 1024);
    }

    #[test]
    fn recv_fd_one_megabyte_stress() {
        // 1MB payload spanning many splice chunks.
        assert_recv(pattern(1024 * 1024, 256), 1024 * 1024);
    }
}
