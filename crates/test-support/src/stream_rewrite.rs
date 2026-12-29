//! Replaces one byte pattern in a relayed stream, so that a real peer appears
//! to send a crafted file list. `rewrite-rsh` uses it for a remote shell.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

/// Length of the longest suffix of `data` that is a proper prefix of `pattern`.
fn partial_tail(data: &[u8], pattern: &[u8]) -> usize {
    (1..pattern.len().min(data.len() + 1))
        .rev()
        .find(|&n| data.ends_with(&pattern[..n]))
        .unwrap_or(0)
}

/// Copies `from` into `to`, replacing the first `pattern` with
/// `replacement` (unchanged when `pattern` is empty).
///
/// `rewrote` is set before the rewritten bytes are written, so it is set by
/// the time the receiving side has read them.
///
/// Bytes that could start the pattern are held back until more input
/// arrives or the stream ends; there is no timer. That cannot stall the
/// transfer only while the peer never waits on the other side holding a
/// partial match. The tests guarantee it: under `--no-inc-recursive` the
/// sender writes the whole file list before it waits, and every name is
/// followed by its mode, mtime and the rest of the list; the bytes before
/// the list are fixed by `--protocol` and `--checksum-seed`, and none of
/// them starts the pattern. Once the replacement is made nothing is held.
pub fn relay(
    mut from: impl Read,
    mut to: impl Write,
    pattern: &[u8],
    replacement: &[u8],
    rewrote: &AtomicBool,
) {
    let mut buf = [0u8; 65536];
    let mut pending: Vec<u8> = Vec::new();
    let mut done = pattern.is_empty();
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        pending.extend_from_slice(&buf[..n]);
        let keep = if done {
            0
        } else if let Some(at) = pending.windows(pattern.len()).position(|w| w == pattern) {
            pending[at..at + pattern.len()].copy_from_slice(replacement);
            rewrote.store(true, Ordering::SeqCst);
            done = true;
            0
        } else {
            partial_tail(&pending, pattern)
        };
        let send = pending.len() - keep;
        if to
            .write_all(&pending[..send])
            .and_then(|()| to.flush())
            .is_err()
        {
            return;
        }
        pending.drain(..send);
    }
    let _ = to.write_all(&pending).and_then(|()| to.flush());
}
