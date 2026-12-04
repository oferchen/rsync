//! Linux platform tests for the splice module, split by concern.

mod recv_fd_to_file;
mod splice_to_file;
mod vmsplice;

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::thread::JoinHandle;

/// Returns the receiving end of a socket pair whose peer, on its own thread,
/// writes `content` and then closes, so the receiver sees EOF after the data.
/// The thread keeps a large payload from deadlocking on the socket buffer.
pub(super) fn socket_with_payload(content: Vec<u8>) -> (UnixStream, JoinHandle<()>) {
    let (recv, mut send) = UnixStream::pair().expect("socketpair");
    let writer = std::thread::spawn(move || send.write_all(&content).expect("write payload"));
    (recv, writer)
}

/// Reads the whole destination file from the start.
pub(super) fn read_back(dest: &mut tempfile::NamedTempFile) -> Vec<u8> {
    dest.seek(SeekFrom::Start(0)).unwrap();
    let mut content = Vec::new();
    dest.read_to_end(&mut content).unwrap();
    content
}

/// A byte pattern of `len` bytes that cycles through every byte value.
pub(super) fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 256) as u8).collect()
}
