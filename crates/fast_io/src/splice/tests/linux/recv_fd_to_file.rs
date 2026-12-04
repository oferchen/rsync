//! Tests for `recv_fd_to_file` and the `copy_fd_to_fd` fallback on Linux.

use super::super::super::syscalls::copy_fd_to_fd;
use super::super::super::*;
use super::{pattern, read_back, socket_with_payload};
use std::os::fd::AsFd;

/// Sends `content`, receives up to `request` bytes with `recv`, and checks
/// that exactly `content` arrived.
fn assert_receives(
    content: Vec<u8>,
    request: u64,
    recv: impl Fn(std::os::fd::BorrowedFd<'_>, std::os::fd::BorrowedFd<'_>, u64) -> std::io::Result<u64>,
) {
    let mut dest = test_support::create_named_tempfile();
    let (socket, writer) = socket_with_payload(content.clone());

    let received = recv(socket.as_fd(), dest.as_file().as_fd(), request).unwrap();
    writer.join().expect("writer thread");

    assert_eq!(received, content.len() as u64);
    assert_eq!(read_back(&mut dest), content);
}

#[test]
fn test_recv_fd_to_file_small_transfer() {
    // Below SPLICE_THRESHOLD - the read/write fallback runs directly.
    let content = b"Small transfer below splice threshold";
    assert_receives(content.to_vec(), content.len() as u64, |s, d, n| {
        recv_fd_to_file(s, d, n)
    });
}

#[test]
fn test_recv_fd_to_file_large_transfer() {
    // Above SPLICE_THRESHOLD - splice is attempted first.
    assert_receives(pattern(256 * 1024), 256 * 1024, |s, d, n| {
        recv_fd_to_file(s, d, n)
    });
}

#[test]
fn test_recv_fd_to_file_empty() {
    assert_receives(Vec::new(), 1024, |s, d, n| recv_fd_to_file(s, d, n));
}

#[test]
fn test_recv_fd_to_file_exact_threshold() {
    let size = super::super::super::SPLICE_THRESHOLD;
    assert_receives(pattern(size as usize), size, |s, d, n| {
        recv_fd_to_file(s, d, n)
    });
}

#[test]
fn test_recv_fd_to_file_partial_read() {
    // Asking for more than the peer sends stops cleanly at EOF.
    let content = b"Short content for EOF test";
    assert_receives(content.to_vec(), 100_000, |s, d, n| {
        recv_fd_to_file(s, d, n)
    });
}

#[test]
fn test_copy_fd_to_fd_fallback() {
    let content = b"Testing copy_fd_to_fd fallback path directly";
    assert_receives(content.to_vec(), content.len() as u64, copy_fd_to_fd);
}

#[test]
fn test_copy_fd_to_fd_large() {
    // More than one 256KB buffer fill.
    assert_receives(pattern(512 * 1024), 512 * 1024, copy_fd_to_fd);
}
