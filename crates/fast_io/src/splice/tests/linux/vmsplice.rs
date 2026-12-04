//! Tests for `try_vmsplice_to_file` and `SplicePipe::vmsplice_to_file` on Linux.

use super::super::super::*;
use super::{pattern, read_back};

/// Moves `content` with `try_vmsplice_to_file` and checks it lands intact.
fn assert_vmsplices(content: &[u8]) {
    if !is_splice_available() {
        return;
    }
    let mut dest = test_support::create_named_tempfile();

    let transferred = try_vmsplice_to_file(content, dest.as_file()).unwrap();

    assert_eq!(transferred, content.len());
    assert_eq!(read_back(&mut dest), content);
}

#[test]
fn test_vmsplice_small_buffer() {
    assert_vmsplices(b"Testing vmsplice: buffer to file via pipe intermediary");
}

#[test]
fn test_vmsplice_empty_buffer() {
    assert_vmsplices(&[]);
}

#[test]
fn test_vmsplice_large_buffer() {
    // 512KB spans several SPLICE_CHUNK_SIZE iterations.
    assert_vmsplices(&pattern(512 * 1024));
}

#[test]
fn test_vmsplice_exact_chunk_boundary() {
    assert_vmsplices(&pattern(super::super::super::SPLICE_CHUNK_SIZE));
}

#[test]
fn test_vmsplice_via_splice_pipe() {
    if !is_splice_available() {
        return;
    }

    let content = b"Testing vmsplice through SplicePipe method";
    let pipe = SplicePipe::with_capacity(DEFAULT_PIPE_CAPACITY).unwrap();
    let mut dest = test_support::create_named_tempfile();

    let transferred = pipe.vmsplice_to_file(content, dest.as_file()).unwrap();

    assert_eq!(transferred, content.len());
    assert_eq!(read_back(&mut dest), content);
}

#[test]
fn test_vmsplice_to_read_only_dest_returns_error() {
    if !is_splice_available() {
        return;
    }
    let dest = test_support::create_named_tempfile();
    let read_only = std::fs::File::open(dest.path()).unwrap();

    assert!(try_vmsplice_to_file(b"test data", &read_only).is_err());
}
