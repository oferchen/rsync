//! Tests for `try_splice_to_file`, `SplicePipe`, and probe behaviour on Linux.

use super::super::super::*;
use super::{pattern, read_back, socket_with_payload};
use std::os::fd::AsRawFd;

#[test]
fn test_splice_pipe_creation() {
    let pipe = SplicePipe::new().expect("pipe2 should succeed");
    assert_ne!(pipe.read_fd().as_raw_fd(), pipe.write_fd().as_raw_fd());
}

#[test]
fn test_splice_pipe_multiple_creates() {
    // Each pipe closes both ends on drop, so 100 creations cannot exhaust fds.
    for _ in 0..100 {
        SplicePipe::new().unwrap();
    }
}

/// Transfers `content` through `try_splice_to_file` and checks it lands intact.
fn assert_splices(content: Vec<u8>, request: usize) {
    if !is_splice_available() {
        return;
    }
    let mut dest = test_support::create_named_tempfile();
    let (recv, writer) = socket_with_payload(content.clone());

    let spliced = try_splice_to_file(&recv, dest.as_file(), request).unwrap();
    writer.join().expect("writer thread");

    assert_eq!(spliced, content.len());
    assert_eq!(read_back(&mut dest), content);
}

#[test]
fn test_splice_socketpair_to_file() {
    let content = b"Testing splice: socket to file transfer via pipe intermediary";
    assert_splices(content.to_vec(), content.len());
}

#[test]
fn test_splice_large_transfer() {
    // 512KB spans several SPLICE_CHUNK_SIZE iterations.
    assert_splices(pattern(512 * 1024), 512 * 1024);
}

#[test]
fn test_splice_empty_transfer() {
    // The peer closes at once, so splice reads EOF and moves nothing.
    assert_splices(Vec::new(), 1024);
}

#[test]
fn test_splice_exact_chunk_boundary() {
    let size = super::super::super::SPLICE_CHUNK_SIZE;
    assert_splices(pattern(size), size);
}

#[test]
fn test_splice_to_read_only_dest_returns_error() {
    if !is_splice_available() {
        return;
    }
    let dest = test_support::create_named_tempfile();
    let read_only = std::fs::File::open(dest.path()).unwrap();
    let (recv, writer) = socket_with_payload(b"data".to_vec());

    // The source fills the pipe, then draining into a read-only fd fails;
    // the error must surface instead of a silent short count.
    let result = try_splice_to_file(&recv, &read_only, 4);
    writer.join().expect("writer thread");
    assert!(result.is_err());
}

#[test]
fn test_splice_pipe_with_capacity() {
    let pipe = SplicePipe::with_capacity(1024 * 1024).unwrap();
    // The kernel may cap the value, but never below the 64KB default.
    assert!(pipe.capacity() >= 64 * 1024);
}

#[test]
fn test_splice_pipe_default_capacity() {
    assert!(SplicePipe::new().unwrap().capacity() > 0);
}

#[test]
fn test_splice_pipe_reuse() {
    if !is_splice_available() {
        return;
    }

    let pipe = SplicePipe::with_capacity(DEFAULT_PIPE_CAPACITY).unwrap();

    // Two sequential transfers through the same pipe must not bleed into
    // each other: the first drain leaves the pipe empty.
    for i in 0u8..2 {
        let content: Vec<u8> = (0..128u8).map(|j| j.wrapping_add(i * 64)).collect();
        let mut dest = test_support::create_named_tempfile();
        let (recv, writer) = socket_with_payload(content.clone());

        let spliced = pipe
            .splice_to_file(&recv, dest.as_file(), content.len())
            .unwrap();
        writer.join().expect("writer thread");

        assert_eq!(spliced, content.len());
        assert_eq!(read_back(&mut dest), content);
    }
}
