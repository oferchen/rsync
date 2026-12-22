//! Delta token processing loop for streaming transfers.
//!
//! Handles buffer recycling, literal-to-buffer conversion, and the main
//! token loop that reads delta tokens from the wire and sends them as
//! `FileMessage` chunks to the disk commit thread.
//!
//! # Buffer Recycling
//!
//! Mirrors upstream rsync's `simple_recv_token` (token.c:289) single-buffer
//! pattern. Buffers flow from the network thread to the disk thread and back
//! through a return channel, avoiding per-chunk allocation.

use std::io::{self, Read};

use crate::delta_apply::ChecksumVerifier;
use crate::map_file::MapFile;
use crate::pipeline::messages::FileMessage;
use crate::pipeline::spsc;
use crate::reader::ServerReader;
use crate::receiver::SumHead;
use crate::token_reader::{DeltaToken, LiteralData, TokenReader};

use super::streaming::StreamingResult;

/// Try to reuse a buffer returned by the disk thread, or allocate a new one.
///
/// Mirrors upstream rsync's `simple_recv_token` (token.c:289) which uses a
/// single static buffer. Here we recycle buffers through a return channel.
#[inline]
pub(super) fn recycle_or_alloc(
    buf_return_rx: &spsc::Receiver<Vec<u8>>,
    capacity: usize,
) -> Vec<u8> {
    if let Ok(mut buf) = buf_return_rx.try_recv() {
        buf.clear();
        if buf.capacity() < capacity {
            buf.reserve(capacity - buf.capacity());
        }
        buf
    } else {
        Vec::with_capacity(capacity)
    }
}

/// Converts a [`LiteralData`] to a buffer, reading pending bytes from the stream.
///
/// For `Ready` data (compressed mode), wraps the decompressed data directly.
/// For `Pending` data (plain mode), reads the specified number of bytes from `reader`,
/// using a recycled buffer when available.
pub(super) fn literal_to_buf<R: Read>(
    literal: LiteralData,
    reader: &mut ServerReader<R>,
    buf_return_rx: &spsc::Receiver<Vec<u8>>,
) -> io::Result<Vec<u8>> {
    match literal {
        LiteralData::Ready(data) => Ok(data),
        LiteralData::Pending(len) => {
            let mut buf = recycle_or_alloc(buf_return_rx, len);
            if let Some(borrowed) = reader.try_borrow_exact(len)? {
                buf.extend_from_slice(borrowed);
            } else {
                let start = buf.len();
                buf.resize(start + len, 0);
                reader.read_exact(&mut buf[start..])?;
            }
            Ok(buf)
        }
    }
}

/// Whether the disk thread is writing the current file, rather than discarding
/// its data because the output could not be opened.
///
/// Waits until the disk thread has handled every message queued before this
/// one, so it is asked only on the way to a protocol error.
fn output_is_open(file_tx: &spsc::Sender<FileMessage>) -> bool {
    let (reply, answer) = std::sync::mpsc::sync_channel(1);
    file_tx.send(FileMessage::ConfirmOutput(reply)).is_ok() && answer.recv().is_ok()
}

/// Processes remaining delta tokens after the initial coalescing check.
///
/// If `pending_delta` is `Some`, it is processed first without reading from
/// the wire. Then the regular token loop continues until end-of-file.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_remaining_tokens<R: Read>(
    reader: &mut ServerReader<R>,
    file_tx: &spsc::Sender<FileMessage>,
    buf_return_rx: &spsc::Receiver<Vec<u8>>,
    checksum_verifier: &mut ChecksumVerifier,
    sum_head: &SumHead,
    basis_map: &mut Option<MapFile>,
    mut total_bytes: u64,
    pending_delta: Option<DeltaToken>,
    token_reader: &mut TokenReader,
    initial_literal_bytes: u64,
    updating_basis: bool,
    is_inplace: bool,
    describe_file: &dyn Fn() -> String,
) -> io::Result<StreamingResult> {
    let send_abort = |tx: &spsc::Sender<FileMessage>, reason: String| {
        let _ = tx.send(FileMessage::Abort { reason });
    };

    let mut literal_bytes: u64 = initial_literal_bytes;
    let mut matched_bytes: u64 = 0;
    let mut next_delta = pending_delta;
    let mut discarding = false;

    loop {
        let delta = match next_delta.take() {
            Some(d) => d,
            None => match token_reader.read_token(reader) {
                Ok(d) => d,
                Err(e) => {
                    send_abort(file_tx, format!("network read error: {e}"));
                    return Err(e);
                }
            },
        };

        match delta {
            DeltaToken::End => {
                let checksum_len = checksum_verifier.digest_len();
                let mut expected_checksum = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
                if let Err(e) = reader.read_exact(&mut expected_checksum[..checksum_len]) {
                    send_abort(file_tx, format!("failed to read checksum: {e}"));
                    return Err(e);
                }
                // upstream: receiver.c:687-689
                matching::trace_deltasum::trace_got_file_sum();

                file_tx
                    .send(FileMessage::Commit {
                        expected_checksum: crate::pipeline::messages::ExpectedChecksum {
                            bytes: expected_checksum,
                            len: checksum_len,
                        },
                    })
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "disk commit thread disconnected during commit",
                        )
                    })?;

                // The caller fills `data_read`: it alone holds the pre-sum-head
                // counter snapshot.
                return Ok(StreamingResult {
                    total_bytes,
                    literal_bytes,
                    matched_bytes,
                    expected_checksum,
                    checksum_len,
                    is_inplace,
                    data_read: 0,
                });
            }
            DeltaToken::Literal(literal_data) => {
                let buf = match literal_to_buf(literal_data, reader, buf_return_rx) {
                    Ok(b) => b,
                    Err(e) => {
                        send_abort(file_tx, format!("network read error: {e}"));
                        return Err(e);
                    }
                };
                let len = buf.len() as u64;

                // upstream: receiver.c:563-569 - the literal's length and the
                // output offset it lands at, before it is written.
                matching::trace_deltasum::trace_data_recv(len as usize, total_bytes);

                file_tx.send(FileMessage::Chunk(buf)).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "disk commit thread disconnected during chunk send",
                    )
                })?;
                total_bytes += len;
                literal_bytes += len;
            }
            DeltaToken::BlockRef(block_idx) => {
                // upstream: receiver.c:585-589 bounds the index by the echoed
                // head before the receiver.c:616 no-basis test, so a
                // whole-file head refuses the token as an invalid index, and a
                // head announcing blocks the receiver has no basis for ends on
                // the missing basis.
                let (offset, bytes_to_copy) =
                    crate::delta_apply::block_span(sum_head.layout(), block_idx)
                        .inspect_err(|error| send_abort(file_tx, error.to_string()))?;
                let Some(basis_map) = basis_map.as_mut() else {
                    // upstream: receiver.c:596-624 - with no output open
                    // (discard_receive_data()) the match is ordinary protocol:
                    // count it and keep draining, so the open failure stays a
                    // per-file error.
                    discarding = discarding || !output_is_open(file_tx);
                    if discarding {
                        total_bytes += bytes_to_copy as u64;
                        matched_bytes += bytes_to_copy as u64;
                        continue;
                    }
                    let error = super::block_match_without_basis(&describe_file());
                    send_abort(file_tx, error.to_string());
                    return Err(error);
                };
                let block_data = basis_map.map_ptr(offset, bytes_to_copy)?;

                // upstream: token.c:688 - see_deflate_token() keeps the
                // decompressor dictionary in sync after block matches.
                token_reader.see_token(block_data)?;

                let mut buf = recycle_or_alloc(buf_return_rx, bytes_to_copy);
                buf.extend_from_slice(block_data);

                // upstream: receiver.c:640-650 - when updating the basis in
                // place (fnamecmp == fname) and this matched block's basis
                // offset equals the current output position, the bytes are
                // already correct in the destination. Seek past them via
                // skip_matched() instead of rewriting identical data. The
                // bytes are still hashed on the disk thread (upstream's
                // sum_update runs regardless), so the file checksum and
                // final size stay byte-identical to a full rewrite.
                // Matched bytes are never `Chunk`: `Chunk` means literal
                // data received from the sender, and the disk thread arms
                // `--partial` retention off that. upstream sets
                // `cleanup_got_literal` only in the literal branch
                // (receiver.c:575), so a temp holding nothing but basis
                // copies is unlinked on abort (cleanup.c:159, :200-201)
                // rather than renamed over a complete destination.
                let seek = updating_basis && offset == total_bytes;
                // upstream: receiver.c:625-630 - the ` (seek)` suffix marks
                // the in-place skip, where the basis bytes are already
                // correct at the output offset.
                matching::trace_deltasum::trace_recv_chunk(
                    block_idx as u64,
                    bytes_to_copy,
                    offset,
                    total_bytes,
                    seek,
                );

                let msg = if seek {
                    FileMessage::SkipMatched(buf)
                } else {
                    FileMessage::MatchedChunk(buf)
                };
                file_tx.send(msg).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "disk commit thread disconnected during block send",
                    )
                })?;
                let copy_len = bytes_to_copy as u64;
                total_bytes += copy_len;
                matched_bytes += copy_len;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::ProtocolViolation;

    use super::*;

    /// A one-block head: the sender echoed a sum_head describing exactly
    /// block 0, whatever basis the receiver itself ended up with.
    const ONE_BLOCK: SumHead = SumHead::new(1, 700, 16, 0);

    /// Feeds one block-match token to the loop with no basis mapped, the way a
    /// crafted delta reaches the receiver, and returns the error it ends on.
    fn refuse_match(sum_head: &SumHead, block_idx: usize) -> io::Error {
        let mut reader = ServerReader::new_plain(std::io::Cursor::new(Vec::new()));
        let (file_tx, file_rx) = spsc::channel(4);
        let (_buf_tx, buf_return_rx) = spsc::channel(4);
        let mut verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        let mut token_reader = TokenReader::new(None, 31).expect("plain token reader");
        // Stands in for a disk thread that is writing the file.
        let disk = std::thread::spawn(move || {
            loop {
                match file_rx.recv() {
                    Ok(FileMessage::ConfirmOutput(reply)) => reply.send(()).unwrap(),
                    Ok(FileMessage::Abort { .. }) => return true,
                    _ => return false,
                }
            }
        });
        let Err(err) = process_remaining_tokens(
            &mut reader,
            &file_tx,
            &buf_return_rx,
            &mut verifier,
            sum_head,
            &mut None,
            0,
            Some(DeltaToken::BlockRef(block_idx)),
            &mut token_reader,
            0,
            false,
            false,
            &|| "\"/dest/f\"".to_owned(),
        ) else {
            panic!("block {block_idx} must be refused");
        };
        drop(file_tx);
        assert!(
            disk.join().unwrap(),
            "the disk thread must be told to abort so no partial temp survives"
        );
        assert!(
            err.get_ref()
                .and_then(|inner| inner.downcast_ref::<ProtocolViolation>())
                .is_some(),
            "must map to RERR_PROTOCOL (2), not a per-file failure"
        );
        err
    }

    /// A block match with no basis mapped is the peer contradicting the basis
    /// the generator announced. upstream names the file and exits
    /// RERR_PROTOCOL (receiver.c:616-620), and the rsync 3.5.1 testsuite's
    /// strict-basis cell greps for that exact text - a forged or refused basis
    /// (a leaf symlink under --link-dest) must end on it. The index is judged
    /// by the echoed head alone: the receiver's refused basis gave it no
    /// signature, yet the head's block 0 is in range.
    #[test]
    fn block_match_without_basis_names_the_file_as_a_protocol_error() {
        let err = refuse_match(&ONE_BLOCK, 0);
        assert_eq!(
            err.to_string(),
            "got a block match with no basis file for \"/dest/f\" [receiver]"
        );
    }

    /// Runs a delta of two block matches and a literal, with no basis mapped,
    /// against a real disk thread writing `file_path`. Returns the network
    /// side's result and the disk thread's result for the file.
    fn matches_without_basis(
        file_path: std::path::PathBuf,
    ) -> (io::Result<StreamingResult>, io::Error) {
        // Plain tokens: match block 0, match block 0, 3 literal bytes, end.
        let mut wire = Vec::new();
        for token in [-1i32, -1, 3] {
            wire.extend_from_slice(&token.to_le_bytes());
        }
        wire.extend_from_slice(b"abc");
        wire.extend_from_slice(&0i32.to_le_bytes());
        wire.extend_from_slice(&[0; 16]);

        let mut reader = ServerReader::new_plain(std::io::Cursor::new(wire));
        let mut verifier = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
        let mut token_reader = TokenReader::new(None, 31).expect("plain token reader");
        let disk = crate::disk_commit::spawn_disk_thread(Default::default()).unwrap();
        disk.file_tx
            .send(FileMessage::Begin(Box::new(
                crate::pipeline::messages::BeginMessage {
                    file_path,
                    target_size: 1403,
                    file_entry_index: 0,
                    checksum_verifier: None,
                    is_device_target: false,
                    is_inplace: false,
                    one_inplace_target: None,
                    append_offset: 0,
                    xattr_list: None,
                    xattr_basis: None,
                    dest_mode_basis: None,
                    file_entry: None,
                    log_name: None,
                },
            )))
            .unwrap();
        let network = process_remaining_tokens(
            &mut reader,
            &disk.file_tx,
            &disk.buf_return_rx,
            &mut verifier,
            &ONE_BLOCK,
            &mut None,
            0,
            None,
            &mut token_reader,
            0,
            false,
            false,
            &|| "\"/dest/f\"".to_owned(),
        );
        let Err(file_error) = disk.result_rx.recv().unwrap() else {
            panic!("the file must not be committed");
        };
        disk.file_tx.send(FileMessage::Shutdown).unwrap();
        disk.join_handle.join().unwrap();
        (network, file_error)
    }

    /// When the output cannot be opened, upstream discards the file's delta and
    /// absorbs its block matches, so the open failure is the only error and the
    /// next file still arrives (receiver.c:604-624, :1254-1261). Ending the run
    /// on the match instead hides the cause and leaves the peer waiting.
    #[test]
    fn a_match_without_basis_is_absorbed_when_the_output_did_not_open() {
        let _registry_lock = test_support::cleanup_registry_test_guard();
        let dir = test_support::create_tempdir();
        let (network, file_error) = matches_without_basis(dir.path().join("missing/f"));
        let result = network.expect("the delta is drained");
        assert_eq!(
            (
                result.matched_bytes,
                result.literal_bytes,
                result.total_bytes
            ),
            (1400, 3, 1403)
        );
        assert_eq!(file_error.kind(), io::ErrorKind::NotFound);
    }

    /// With the output open, the same delta would leave a hole in the file, so
    /// it ends the run and nothing is left at the destination.
    #[test]
    fn a_match_without_basis_ends_the_run_when_the_output_is_open() {
        let _registry_lock = test_support::cleanup_registry_test_guard();
        let dir = test_support::create_tempdir();
        let (network, _) = matches_without_basis(dir.path().join("f"));
        let Err(error) = network else {
            panic!("the match must be refused");
        };
        assert_eq!(
            error.to_string(),
            "got a block match with no basis file for \"/dest/f\" [receiver]"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// The index is bounded before the basis is consulted (receiver.c:585-589
    /// precedes :616), so a token one past the announced count is refused as
    /// an invalid index even though no basis is mapped either.
    #[test]
    fn block_index_past_the_count_is_refused_before_the_basis_check() {
        let err = refuse_match(&ONE_BLOCK, 1);
        assert_eq!(
            err.to_string(),
            "Invalid block index 1 (count=1) [receiver]"
        );
    }

    /// A whole-file transfer announced no blocks, so block 0 is already out of
    /// range: upstream reports the index, not a missing basis.
    #[test]
    fn a_whole_file_transfer_refuses_block_zero_as_an_invalid_index() {
        let err = refuse_match(&SumHead::default(), 0);
        assert_eq!(
            err.to_string(),
            "Invalid block index 0 (count=0) [receiver]"
        );
    }
}
