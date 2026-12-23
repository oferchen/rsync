//! Streaming file transfer response processing via SPSC channel.
//!
//! Reads delta tokens from the sender and streams them as `FileMessage` chunks
//! to a background disk commit thread, decoupling network I/O from disk writes.
//! Supports single-chunk coalescing to reduce channel overhead for small files.
//!
//! # Upstream Reference
//!
//! - `receiver.c:recv_files()` reads deltas
//! - `receiver.c:receive_data()` applies delta tokens

use std::io::{self, Read};

use protocol::codec::NdxCodec;

use crate::delta_apply::ChecksumVerifier;
use crate::pipeline::PendingTransfer;
use crate::pipeline::messages::{BeginMessage, FileMessage};
use crate::pipeline::spsc;
use crate::reader::ServerReader;
use crate::token_reader::{DeltaToken, TokenReader};

use super::token_loop::{literal_to_buf, process_remaining_tokens};
use super::{ResponseContext, read_response_header};

/// Result of streaming a file response to the disk thread.
pub struct StreamingResult {
    /// Total bytes of file data read from the wire.
    pub total_bytes: u64,
    /// Literal (new) data bytes for this file.
    ///
    /// Data from `DeltaToken::Literal` tokens that did not match any block
    /// in the basis file. Accumulated during token processing.
    pub literal_bytes: u64,
    /// Matched (reused) data bytes for this file.
    ///
    /// Data from `DeltaToken::BlockRef` tokens that reference basis file blocks.
    /// Accumulated during token processing.
    pub matched_bytes: u64,
    /// Expected whole-file checksum read from the sender (for deferred verification).
    pub expected_checksum: [u8; ChecksumVerifier::MAX_DIGEST_LEN],
    /// Number of valid bytes in `expected_checksum`.
    pub checksum_len: usize,
    /// Whether this file was written in place (`--inplace`/`--append`).
    ///
    /// Mirrors `BeginMessage::is_inplace` so the caller can select the
    /// upstream `keptstr` wording on a verification failure (an in-place update
    /// is "retained", not "discarded").
    pub is_inplace: bool,
    /// Payload bytes read for this file: sum head, delta tokens and file sum.
    ///
    /// upstream: log.c `case 'b'` - `total_data_read - initial_data_read`.
    pub data_read: u64,
}

/// Outcome of reading one pipelined response.
///
/// Either the awaited file's delta was received and dispatched, or the sender
/// declined a file with `MSG_NO_SEND`. On a decline the front request is handed
/// back untouched (`pending`) so the caller can retire the declined entry by
/// NDX: against an upstream sender the declined index may name a later, still
/// outstanding request rather than the awaited front, and that front's response
/// is still on its way.
///
/// upstream: io.c:1232-1281 `got_flist_entry_status(FES_NO_SEND, ndx)`.
pub enum ResponseProgress {
    /// The awaited file's delta arrived and was streamed to the disk thread.
    Received(StreamingResult),
    /// The sender declined a file.
    Declined {
        /// The unconsumed front request, to restore if the decline named a
        /// different, still-outstanding entry.
        pending: PendingTransfer,
        /// The declined file's wire NDX, from the `MSG_NO_SEND` payload.
        ndx: i32,
    },
    /// The sender ended the phase (`NDX_DONE`) instead of answering.
    PhaseEnd,
}

/// Processes a file transfer response, streaming chunks to the disk thread.
///
/// Reads the echoed attributes and delta tokens and, rather than writing to
/// disk itself, sends `FileMessage::Chunk` items through `file_tx` for the
/// disk commit thread.
///
/// Checksum computation is deferred to the disk thread. The expected checksum
/// read from the wire is returned in [`StreamingResult`] for the caller to
/// pass to [`crate::pipeline::receiver::PipelinedReceiver::note_commit_sent`].
///
/// # Arguments
///
/// * `reader` - Input stream from sender
/// * `ndx_codec` - NDX decoder (maintains delta decoding state)
/// * `pending` - The pending transfer to process
/// * `ctx` - Response processing context
/// * `receiver` - The receiver context, supplied as the file-list marker sink
///   so an INC_RECURSE sub-list arriving between responses is received into its
///   own file list instead of aborting the transfer
/// * `checksum_verifier` - Reusable checksum verifier (reset per call)
/// * `file_tx` - Channel sender to the disk commit thread
/// * `buf_return_rx` - Return channel for recycled buffers from the disk thread
/// * `file_entry_index` - Index into the file list, correlated back on the
///   returned [`crate::pipeline::messages::CommitResult`]
/// * `file_entry` - This file's flist entry, cloned into the begin message so
///   the disk thread applies its metadata without indexing a shared flist copy
/// * `is_device_target` - Whether the target is a device file
/// * `xattr_list` - Optional extended attribute list for metadata application
/// * `log_name` - The `-v` name line the disk thread prints once the output opens
/// * `token_reader` - Reusable token reader, shared across files in a session.
///   For zstd, the decompression context must be preserved across files because
///   upstream rsync uses a single continuous zstd stream for the entire session.
///   The caller must call `token_reader.reset()` between files.
#[allow(clippy::too_many_arguments)]
pub fn process_file_response_streaming<R: Read>(
    reader: &mut ServerReader<R>,
    ndx_codec: &mut impl NdxCodec,
    pending: PendingTransfer,
    ctx: &ResponseContext<'_>,
    receiver: &mut crate::receiver::ReceiverContext,
    checksum_verifier: &mut ChecksumVerifier,
    file_tx: &spsc::Sender<FileMessage>,
    buf_return_rx: &spsc::Receiver<Vec<u8>>,
    file_entry_index: usize,
    file_entry: &protocol::flist::FileEntry,
    is_device_target: bool,
    xattr_list: Option<protocol::xattr::XattrList>,
    log_name: Option<String>,
    token_reader: &mut TokenReader,
) -> io::Result<ResponseProgress> {
    let header = match read_response_header(reader, ndx_codec, pending, ctx, receiver)? {
        super::HeaderOutcome::Header(header) => header,
        super::HeaderOutcome::Declined { pending, ndx } => {
            return Ok(ResponseProgress::Declined { pending, ndx });
        }
        super::HeaderOutcome::PhaseEnd => return Ok(ResponseProgress::PhaseEnd),
    };

    let is_inplace = header.use_inplace;
    let data_read_start = header.data_read_start;

    // upstream: xattrs.c:765-781 - apply abbreviated values from sender to xattr list
    let xattr_list = if header.xattr_values.is_empty() {
        xattr_list
    } else {
        receiver.record_xattr_values(file_entry, &header.xattr_values);
        receiver.resolve_xattr_list(file_entry).or(xattr_list)
    };

    // Move the checksum verifier to the disk thread so hashing overlaps with
    // I/O and the network thread can focus solely on reading the wire.
    let algo = checksum_verifier.algorithm();
    // upstream: checksum.c:624-628 sum_init() prepends the seed only for the
    // legacy MD4 variants (proto < 30). The replacement verifier must match the
    // protocol-gated seeding of the next file.
    let disk_verifier = std::mem::replace(
        checksum_verifier,
        ChecksumVerifier::for_algorithm_seeded(algo, ctx.config.checksum_seed, ctx.config.protocol),
    );

    let mut basis_map = if let Some(map) = header
        .basis_path
        .as_deref()
        .and_then(|path| ctx.open_delta_basis(&header.file_path, path))
    {
        // upstream: receiver.c:515-517 - `receive_data()` names the basis it
        // mapped, and its size, before consuming the first token. Upstream's
        // `fname_r` is the flist-relative name (it chdir'd into the destination
        // root), so print that spelling rather than the absolute path. The size
        // is the signature's file length: the basis this delta was built against.
        matching::trace_deltasum::trace_recv_mapped(
            &ctx.wire_basis.entry_relative_path.display(),
            header
                .signature
                .as_ref()
                .map_or(0, |sig| sig.layout().file_size()),
        );
        Some(map)
    } else {
        None
    };

    // upstream: receiver.c:1109-1123 - a partial-dir basis that did not open
    // leaves the destination name as the basis name, with no basis open.
    let basis_path = if header.partial_dir_basis && basis_map.is_none() {
        Some(super::unopened_partial_basis_fallback(
            ctx.config,
            &header.file_path,
            ctx.wire_basis.entry_relative_path,
        )?)
    } else {
        header.basis_path
    };

    // upstream: receiver.c:1153-1155 - one_inplace also needs the basis open
    // (fd1 != -1); the file it rewrites is that basis.
    let one_inplace_target = basis_path
        .as_ref()
        .filter(|_| header.one_inplace && basis_map.is_some())
        .cloned();
    let updating_basis = super::updates_basis_in_place(
        one_inplace_target.is_some(),
        header.use_inplace,
        header.basis_is_backup,
        basis_path.as_deref(),
        &header.file_path,
    );

    // upstream: receiver.c:1158-1208 - without --perms, dest_mode() reads the
    // fstat of the basis the receiver opened (fnamecmp: a --partial-dir,
    // --fuzzy or alt-dest file, else the destination itself). Captured here,
    // before any byte is written, so an --inplace write cannot destroy it.
    let dest_mode_basis = if ctx.config.needs_dest_mode_basis() {
        dest_mode_basis(basis_map.as_ref(), &header.file_path)
    } else {
        None
    };

    // Defer sending Begin - allows coalescing single-chunk files into a
    // single WholeFile message (3 channel sends -> 1, reducing futex overhead).
    let begin_msg = Box::new(BeginMessage {
        file_path: header.file_path,
        target_size: header.target_size,
        file_entry_index,
        checksum_verifier: Some(disk_verifier),
        is_device_target,
        is_inplace: header.use_inplace,
        one_inplace_target,
        append_offset: header.append_offset,
        xattr_list,
        // upstream: xattrs.c:1175 rsync_xal_set(fname, ..., fnamecmp, ...) - the
        // abbreviated-value resolution re-reads the basis actually used, which
        // for a --fuzzy / --link-dest / --compare-dest / --partial-dir transfer
        // is not the primary destination. Carry that basis so an entry the
        // generator left abbreviated (it matched the basis) still resolves.
        xattr_basis: basis_path,
        dest_mode_basis,
        // Carry this file's metadata entry with the message instead of having
        // the disk thread index a shared clone of the whole flist. Cloning one
        // entry per in-flight file is transient (freed at commit) and immune to
        // the receiver reclaiming its own flist segments mid-transfer.
        file_entry: Some(file_entry.clone()),
        log_name,
    });

    let mut total_bytes: u64 = 0;
    let describe_file = || ctx.full_fname(receiver);

    // upstream: token.c:866-868 - reset per-file token state. For zstd the
    // decompression context is preserved (single continuous stream across all
    // files); for zlib it reinitializes the inflate context (per-file streams).
    token_reader.reset();

    // Read the first token to determine if this is a single-chunk file.
    let first_delta = token_reader.read_token(reader)?;

    // Try single-chunk coalescing: if the first token is a literal and the
    // next token is end-of-file, send one WholeFile message instead of
    // Begin + Chunk + Commit (3 sends -> 1).
    let mut result = match first_delta {
        DeltaToken::Literal(literal_data) if basis_map.is_none() => {
            let buf = literal_to_buf(literal_data, reader, buf_return_rx)?;
            let len = buf.len();

            let next_delta = token_reader.read_token(reader)?;

            if matches!(next_delta, DeltaToken::End) {
                total_bytes = len as u64;
                // upstream: receiver.c:563-569 - the coalesced single-literal
                // file is still one literal token arriving at offset 0.
                matching::trace_deltasum::trace_data_recv(len, 0);
                let checksum_len = checksum_verifier.digest_len();
                let mut expected_checksum = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
                reader.read_exact(&mut expected_checksum[..checksum_len])?;
                // upstream: receiver.c:687-689
                matching::trace_deltasum::trace_got_file_sum();

                file_tx
                    .send(FileMessage::WholeFile {
                        begin: begin_msg,
                        data: buf,
                        expected_checksum: crate::pipeline::messages::ExpectedChecksum {
                            bytes: expected_checksum,
                            len: checksum_len,
                        },
                    })
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "disk commit thread disconnected")
                    })?;

                return Ok(ResponseProgress::Received(StreamingResult {
                    total_bytes,
                    literal_bytes: total_bytes,
                    matched_bytes: 0,
                    expected_checksum,
                    checksum_len,
                    is_inplace,
                    data_read: reader.data_read() - data_read_start,
                }));
            }

            // Not a single-chunk file - send Begin + first Chunk,
            // then continue the regular loop starting with the peeked token.
            // upstream: receiver.c:563-569 - this first literal lands at 0.
            matching::trace_deltasum::trace_data_recv(len, 0);
            file_tx.send(FileMessage::Begin(begin_msg)).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "disk commit thread disconnected")
            })?;
            file_tx.send(FileMessage::Chunk(buf)).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "disk commit thread disconnected during chunk send",
                )
            })?;
            total_bytes = len as u64;

            process_remaining_tokens(
                reader,
                file_tx,
                buf_return_rx,
                checksum_verifier,
                &header.sum_head,
                &mut basis_map,
                total_bytes,
                Some(next_delta),
                token_reader,
                total_bytes, // initial literal bytes from first chunk
                updating_basis,
                is_inplace,
                &describe_file,
            )?
        }
        first_delta => {
            // First token was not a simple literal - send Begin and process normally.
            file_tx.send(FileMessage::Begin(begin_msg)).map_err(|_| {
                io::Error::new(io::ErrorKind::BrokenPipe, "disk commit thread disconnected")
            })?;

            process_remaining_tokens(
                reader,
                file_tx,
                buf_return_rx,
                checksum_verifier,
                &header.sum_head,
                &mut basis_map,
                total_bytes,
                Some(first_delta),
                token_reader,
                0,
                updating_basis,
                is_inplace,
                &describe_file,
            )?
        }
    };
    result.data_read = reader.data_read() - data_read_start;
    Ok(ResponseProgress::Received(result))
}

/// The basis stat `dest_mode()` reads: an `fstat` of the mapped basis's own
/// descriptor, or with no basis map the destination name, which is upstream's
/// default `fnamecmp`.
///
/// Returns `None` - upstream's `exists == 0` - for a missing destination and
/// for a basis that is not a regular file: upstream closes such a `fd1` again
/// before `dest_mode()`, so a symlink, fifo or device obstacle never lends its
/// permission bits to the received file.
///
/// upstream: receiver.c:1158-1208
fn dest_mode_basis(
    basis_map: Option<&crate::map_file::MapFile>,
    file_path: &std::path::Path,
) -> Option<fast_io::EntryMetadata> {
    match basis_map {
        Some(map) => map
            .buffered_basis_file()
            .and_then(|file| file.metadata().ok())
            .map(fast_io::EntryMetadata::from),
        None => fast_io::destination_at::symlink_metadata(file_path).ok(),
    }
    .filter(fast_io::EntryMetadata::is_file)
}

#[cfg(all(test, unix))]
mod dest_mode_basis_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::dest_mode_basis;
    use crate::map_file::MapFile;

    fn mode_of(meta: fast_io::EntryMetadata) -> u32 {
        meta.mode() & 0o7777
    }

    // WHY: upstream feeds dest_mode() the basis it opened (receiver.c:1158),
    // so a --partial-dir, --fuzzy or alt-dest basis lends its bits even when
    // the destination name holds something else; the destination must not
    // be consulted once a basis is mapped.
    #[test]
    fn a_mapped_basis_wins_over_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let basis = dir.path().join("partial");
        std::fs::write(&basis, b"basis").unwrap();
        std::fs::set_permissions(&basis, std::fs::Permissions::from_mode(0o600)).unwrap();
        let dest = dir.path().join("dest");
        std::fs::write(&dest, b"dest").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640)).unwrap();

        let map = MapFile::open(&basis).unwrap();
        assert_eq!(dest_mode_basis(Some(&map), &dest).map(mode_of), Some(0o600));
    }

    // WHY: with no basis map upstream's fnamecmp is the destination name, so
    // an existing regular destination keeps its own bits (rsync.c:470-480)
    // and a missing one is a new file (exists == 0).
    #[test]
    fn without_a_map_the_destination_is_the_basis() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        assert_eq!(dest_mode_basis(None, &dest).map(mode_of), None);
        std::fs::write(&dest, b"dest").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(dest_mode_basis(None, &dest).map(mode_of), Some(0o640));
    }

    // WHY: upstream closes a non-regular fd1 before dest_mode()
    // (receiver.c:1191-1194), so a symlink obstacle's lstat bits (0o777 on
    // Linux) must never become the received file's permissions.
    #[test]
    fn a_non_regular_destination_is_no_basis() {
        let dir = tempfile::tempdir().unwrap();
        let pointee = dir.path().join("pointee");
        std::fs::write(&pointee, b"pointee").unwrap();
        let dest = dir.path().join("dest");
        std::os::unix::fs::symlink(&pointee, &dest).unwrap();
        assert_eq!(dest_mode_basis(None, &dest).map(mode_of), None);
    }
}
