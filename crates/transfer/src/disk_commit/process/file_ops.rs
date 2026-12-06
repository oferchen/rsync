//! Per-file processing for the disk commit thread.
//!
//! Drives chunked file writes, whole-file coalesced writes, output file
//! opening (device, inplace, temp+rename), and writer backend selection
//! (io_uring, IOCP, macOS `F_NOCACHE`, dontcache, vmsplice, buffered).

use std::fs;
use std::io;

use engine::CleanupManager;

use crate::delta_apply::{ChecksumVerifier, SparseWriteState};
use crate::pipeline::messages::{
    BeginMessage, CommitResult, ComputedChecksum, ExpectedChecksum, FileMessage,
};
use crate::pipeline::spsc;
#[cfg(not(unix))]
use crate::temp_guard::open_tmpfile;
#[cfg(unix)]
use crate::temp_guard::open_tmpfile_sandboxed;
use crate::temp_guard::{CommitOp, TempFileGuard, attach_commit_op};

use super::super::config::{DiskCommitConfig, PartialMode};
use super::super::thread::DiagnosticSender;
use super::super::writer::{ReusableBufWriter, Writer, close_received_file, write_failed};
use super::commit::{
    SparseFinalize, commit_file, finalize_sparse, finalize_sparse_file, make_backup_copy,
    retain_partial_file,
};
use super::metadata::{apply_file_metadata, finalize_checksum};

/// Registers a network temp file with both global cleanup registries.
///
/// `register_temp_file` covers the orphan case (an abort that never runs the
/// guard's `Drop` must not leave a `.name.XXXXXX` behind).
/// `register_partial` covers the retention case: it records where an
/// interrupted temp should end up so the process-wide abort path
/// (`CleanupManager::finalize_partials`, driven by a second interrupt signal)
/// honours `--partial` / `--partial-dir` without needing the disk thread to
/// unwind.
///
/// `partial_dest` is `None` until literal data has actually been received,
/// mirroring upstream's `cleanup_got_literal` gate (`cleanup.c:159`) - a temp
/// file with no bytes in it is unlinked, never promoted to a partial.
///
/// upstream: `cleanup.c:cleanup_set()` records the `cleanup_fname` /
/// `cleanup_new_fname` pair for exactly this purpose.
fn register_temp_with_cleanup(
    config: &DiskCommitConfig,
    guard: &mut TempFileGuard,
    dest_path: &std::path::Path,
    got_literal: bool,
) {
    let temp = guard.path().to_path_buf();
    CleanupManager::global().register_temp_file(temp.clone());
    let (partial_dest, tweak_mtime) = if got_literal {
        partial_destination(config, dest_path)
    } else {
        (None, false)
    };
    CleanupManager::global().register_partial(temp, partial_dest, tweak_mtime);
    guard.mark_registered();
}

/// Resolves where an interrupted temp file should be moved, mirroring the
/// branches of [`retain_partial_file`].
///
/// `--partial` renames onto the destination itself and stamps mtime 0 so
/// `--update` will not skip the stub (`cleanup.c:174-178`); `--partial-dir`
/// moves into the partial dir and leaves the mtime alone.
fn partial_destination(
    config: &DiskCommitConfig,
    dest_path: &std::path::Path,
) -> (Option<std::path::PathBuf>, bool) {
    match &config.partial_mode {
        PartialMode::None => (None, false),
        PartialMode::Partial => (Some(dest_path.to_path_buf()), true),
        PartialMode::PartialDir(dir) => {
            (crate::temp_guard::partial_dir_fname(dest_path, dir), false)
        }
    }
}

/// Folds the existing on-disk prefix into the whole-file checksum for
/// `--append-verify` (append_mode == 2).
///
/// Reads `[0, append_offset)` from the destination and feeds it to `verifier`
/// before the appended tokens are hashed, so a corrupted prefix fails
/// verification and triggers a re-transmit. A no-op unless append-verify is
/// active with a non-zero offset and a live verifier.
///
/// # Upstream Reference
///
/// - `receiver.c:529-543` - `if (append_mode == 2 && mapbuf)` sum_update loop
///   over `sum.flength` bytes in `CHUNK_SIZE` steps.
fn sum_append_prefix(
    config: &DiskCommitConfig,
    begin: &BeginMessage,
    verifier: &mut Option<ChecksumVerifier>,
) -> io::Result<()> {
    use std::io::Read;

    if !config.append_verify || begin.append_offset == 0 {
        return Ok(());
    }
    let Some(verifier) = verifier.as_mut() else {
        return Ok(());
    };

    // Append implies inplace (options.c:2561), so the prefix lives at the final
    // destination and is untouched until the appended tail is written.
    let mut file = fs::File::open(&begin.file_path)?;
    let mut remaining = begin.append_offset;
    let mut buf = vec![0u8; 256 * 1024];
    while remaining > 0 {
        let to_read = buf.len().min(remaining as usize);
        file.read_exact(&mut buf[..to_read])?;
        verifier.update(&buf[..to_read]);
        remaining -= to_read as u64;
    }
    Ok(())
}

/// Finalizes the per-file checksum and compares it against the sender's
/// trailing whole-file sum.
///
/// Returns the computed digest (so the receiver's redo bookkeeping still runs)
/// and whether verification passed. A missing verifier or a zero-length
/// expected sum means no checksum was supplied, so it always passes.
///
/// # Upstream Reference
///
/// - `receiver.c:677` - `sum_end(file_sum1)` computes the whole-file digest.
/// - `receiver.c:687-691` - `read_buf(f_in, sender_file_sum, ...)` then
///   `if (fd != -1 && memcmp(file_sum1, sender_file_sum, xfer_sum_len) != 0)
///   return 0;` - a mismatch yields `recv_ok = 0` and the file is not put into
///   place.
fn verify_whole_file_checksum(
    verifier: Option<ChecksumVerifier>,
    expected: &ExpectedChecksum,
) -> (Option<ComputedChecksum>, bool) {
    let computed = finalize_checksum(verifier);
    let verify_ok = match computed {
        Some(ref c) if expected.len > 0 => {
            c.len == expected.len && c.bytes[..c.len] == expected.bytes[..expected.len]
        }
        _ => true,
    };
    (computed, verify_ok)
}

/// Handles a whole-file checksum verification failure for a temp+rename file.
///
/// The temp file is retained in the partial dir (when `--partial`/`--partial-dir`
/// is active) or discarded via the guard's `Drop`; it is never renamed over the
/// destination. The computed digest is still reported so the receiver queues a
/// redo (phase 1) or logs the error (phase 2).
///
/// The retained stub keeps its recent temp-creation mtime (not the epoch):
/// upstream `receiver.c:1326` passes `recv_ok` as `ok_to_set_time`, and a failed
/// verify has `recv_ok == 0`, which maps to `ATTRS_SKIP_MTIME` (rsync.c:938).
/// The epoch stamp is reserved for the signal/abort cleanup path (cleanup.c:
/// 174-180), so `retain_partial_file` is called here with `zero_mtime = false`.
///
/// # Upstream Reference
///
/// - `receiver.c:1318-1335` - on `recv_ok == 0` the temp goes to the partial dir
///   (`handle_partial_dir(PDIR_CREATE)`) or is unlinked (`do_unlink_at`);
///   `finish_transfer()` - the destination rename - is skipped.
/// - `receiver.c:1326` / `rsync.c:937-938` - `ok_to_set_time = recv_ok` (0 here)
///   -> `ATTRS_SKIP_MTIME`, so the kept stub retains its temp-creation mtime.
fn withhold_failed_commit(
    config: &DiskCommitConfig,
    mut cleanup_guard: TempFileGuard,
    begin: &BeginMessage,
    bytes_written: u64,
    touched_blocks_4k: u64,
    computed_checksum: Option<ComputedChecksum>,
    truncate_error: Option<(std::path::PathBuf, String)>,
) -> CommitResult {
    // upstream: receiver.c:1318-1335 - a one_inplace update that fails
    // verification is neither kept nor unlinked: it stays in the partial file
    // it was written in, and the destination is untouched.
    if begin.one_inplace_target.is_none() {
        retain_partial_file(config, &mut cleanup_guard, &begin.file_path, false);
    }
    drop(cleanup_guard);
    CommitResult {
        bytes_written,
        // upstream credits blocks at write time (fileio.c:218), so a file that
        // fails verification still counts what it wrote.
        touched_blocks_4k,
        file_entry_index: begin.file_entry_index,
        truncate_error,
        metadata_error: None,
        computed_checksum,
        delayed_path: None,
        backup_notice: None,
    }
}

/// Processes a single file: open, write chunks, commit or abort.
///
/// After writing each chunk, the owned `Vec<u8>` is returned through
/// `buf_return_tx` for reuse by the network thread.
///
/// When `disk_batch` is `Some` (Linux/io_uring) or `iocp_batch` is `Some`
/// (Windows/IOCP) and sparse mode is disabled, writes are submitted via the
/// shared batched writer. Sparse mode requires `Seek`, which neither batch
/// writer provides, so it always falls back to buffered writes. Only one of
/// the two batched writers can be active at a time.
pub(in crate::disk_commit) fn process_file(
    file_rx: &spsc::Receiver<FileMessage>,
    diagnostics: &DiagnosticSender,
    buf_return_tx: &spsc::Sender<Vec<u8>>,
    config: &DiskCommitConfig,
    mut begin: BeginMessage,
    write_buf: &mut Vec<u8>,
    disk_batch: Option<&mut fast_io::IoUringDiskBatch>,
    iocp_batch: Option<&mut fast_io::IocpDiskBatch>,
) -> io::Result<CommitResult> {
    // upstream: receiver.c:1254-1261 - when open_tmpfile() fails (e.g. EACCES
    // from a read-only destination directory) the receiver does NOT abort the
    // receive loop. It logs the error, calls discard_receive_data() to drain
    // this file's delta, and continues to the next file. On the pipelined path
    // the network thread has already lifted this file's entire delta off the
    // wire into channel messages, so the wire itself cannot desync here - but
    // the leftover Chunk/Commit messages for this file are still queued.
    // Returning the open error immediately would leave those messages in the
    // channel; the disk loop would then read the next Chunk and mis-parse it as
    // a "message without Begin", corrupting the result stream. We instead drain
    // this file's queued messages (the channel analog of discard_receive_data)
    // and then surface the original open error. `drain_all_results` maps a
    // permission failure to a per-file partial (IOERR_GENERAL -> RERR_PARTIAL,
    // exit 23) with the upstream sender warning, exactly like the synchronous
    // receiver (receiver/transfer/sync.rs via delta_apply::discard_delta_stream).
    // upstream: generator.c:2323-2343 make_backup() inplace copy path - under
    // --inplace --backup the destination inode is rewritten in place, so the
    // backup must be a COPY of the pre-transfer contents taken BEFORE the first
    // write (a rename would move the very inode we are about to update). The
    // temp+rename path instead backs up at commit time (see commit_file).
    let inplace_backup_notice = match make_inplace_backup(&begin, config) {
        Ok(notice) => notice,
        Err(err) => return discard_file_messages(file_rx, buf_return_tx, err),
    };

    let (file, mut cleanup_guard, needs_rename) = match open_output_file(&begin, config) {
        Ok(triple) => triple,
        Err(open_err) => {
            return discard_file_messages(file_rx, buf_return_tx, open_err);
        }
    };
    log_name_after_open(&mut begin);
    // A one_inplace output is renamed on commit like a temp, but it is the
    // partial file itself: upstream registers no temp name for it
    // (receiver.c:1245-1246), so an abort leaves it where it is.
    let temp_output = needs_rename && begin.one_inplace_target.is_none();
    // Register the temp file with the global cleanup manager so an abort that
    // bypasses Drop still removes orphaned temp files (and honours --partial
    // once literal data arrives). Only temp+rename paths produce actual temp
    // files; inplace and device writes operate on the final destination. The
    // guard records its registration so its Drop unregisters the path on both
    // success and error, preventing a per-errored-file PathBuf leak into the
    // global set.
    if temp_output {
        register_temp_with_cleanup(config, &mut cleanup_guard, &begin.file_path, false);
    }

    // Pre-existing basis length for sparse hole-punching: only in-place writes
    // reuse existing bytes, so a zero run there must be punched rather than
    // merely seeked over. upstream: receiver.c:491-508 preallocated_len.
    let basis_len = if config.use_sparse && writes_in_place(&begin) {
        file.metadata().map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    // upstream: receiver.c:491-508 - when --preallocate is set, fallocate the
    // destination to its eventual length before writing. do_fallocate()'s return
    // becomes preallocated_len, overriding the inplace basis for sparse hole
    // decisions; a failure warns and continues (never aborts).
    let mut preallocation = maybe_preallocate(&file, config, &begin, basis_len);
    report_diagnostic(diagnostics, preallocation.warning.take());

    let mut output = match make_writer(
        file,
        write_buf,
        disk_batch,
        iocp_batch,
        config.use_sparse,
        begin.append_offset,
        writes_in_place(&begin),
        begin.target_size,
    ) {
        Ok(output) => output,
        Err(err) => return discard_file_messages(file_rx, buf_return_tx, err),
    };

    let mut sparse_state = if config.use_sparse {
        let mut state = SparseWriteState::default();
        state.set_preallocated_len(preallocation.sparse_len);
        Some(state)
    } else {
        None
    };

    // Per-file checksum verifier, moved from the network thread.
    // Computing the checksum here overlaps hashing with disk I/O and
    // removes ~42% of instructions from the network-critical path.
    let mut checksum_verifier = begin.checksum_verifier.take();

    // upstream: receiver.c:529-543 - fold the existing prefix into the
    // whole-file checksum under --append-verify before hashing the tail.
    if let Err(err) = sum_append_prefix(config, &begin, &mut checksum_verifier) {
        return discard_file_messages(file_rx, buf_return_tx, err);
    }

    let mut bytes_written: u64 = 0;
    // Literal bytes only - matched basis copies are excluded. This is upstream's
    // `cleanup_got_literal`, which decides whether an interrupted temp is worth
    // keeping. `bytes_written` cannot serve: it also counts basis copies, so a
    // delta transfer with zero literal data would look like progress and get
    // renamed over a complete destination.
    //
    // upstream: `receiver.c:575` sets the latch only in the literal branch;
    // `cleanup.c:159` gates retention on it and `cleanup.c:200-201` unlinks the
    // temp otherwise.
    let mut literal_bytes: u64 = 0;
    // Tracks whether the temp's cleanup entry has been upgraded to name a
    // partial destination (see the `cleanup_got_literal` gate at the loop tail).
    let mut partial_registered = false;
    // Dense-mode touched blocks, credited at each write's absolute offset
    // (sparse mode credits its own data spans). A fresh tracker per file is
    // upstream's per-file reset. upstream: receiver.c:489 reset_block_tracker(),
    // fileio.c:251-252 track_block_touches() for every non-seek write_file().
    let mut touched = engine::BlockTouchTracker::new();
    let mut write_offset = begin.append_offset;

    loop {
        let msg = match file_rx.recv() {
            Ok(m) => m,
            Err(_) => {
                // Channel disconnected - treat as an interrupt.
                // Flush buffered data and commit any batched writes (io_uring/
                // IOCP) before considering partial retention. flush_and_sync
                // handles Buffered/Macos; finish handles IoUring/Iocp.
                let _ = output.flush_and_sync(false, &begin.file_path);
                // finish() takes `self`, closing the file handle before
                // rename+mtime stamp (Windows resets mtime on handle close).
                let _ = output.finish(false, &begin.file_path);
                // upstream: cleanup.c - retain partial on unexpected disconnect
                if literal_bytes > 0 && temp_output {
                    // Interrupt path (cleanup.c:174-180): zero the mtime so an
                    // aborted partial stands out and --update will not skip it.
                    retain_partial_file(config, &mut cleanup_guard, &begin.file_path, true);
                }
                drop(cleanup_guard);
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "disk thread: channel disconnected while processing file",
                ));
            }
        };

        // Read the literal length before the match moves the payload. Matched
        // basis copies contribute 0, which is what keeps them out of the
        // retention gate below.
        let literal_len = match &msg {
            FileMessage::Chunk(data) => data.len() as u64,
            _ => 0,
        };

        match msg {
            FileMessage::Chunk(data) | FileMessage::MatchedChunk(data) => {
                // Update per-file checksum before writing (mirrors upstream
                // receiver.c:577 which hashes each token before writing).
                if let Some(ref mut verifier) = checksum_verifier {
                    verifier.update(&data);
                }

                let written = match sparse_state {
                    Some(ref mut sparse) => sparse
                        .write(&mut output.buffered_for_sparse(), &data)
                        .map(drop),
                    None => output.write_chunk(&data),
                };
                if let Err(err) = written.map_err(|e| write_failed(&begin.file_path, e)) {
                    let _ = buf_return_tx.try_send(data);
                    return discard_file_messages(file_rx, buf_return_tx, err);
                }
                if sparse_state.is_none() {
                    touched.record(write_offset, data.len() as u64);
                }
                write_offset += data.len() as u64;
                bytes_written += data.len() as u64;
                literal_bytes += literal_len;
                // Return the buffer for reuse. Ignore errors - the network
                // thread may have moved on (e.g. after an error).
                let _ = buf_return_tx.try_send(data);
            }
            FileMessage::SkipMatched(data) => {
                // In-place matched block already at its destination offset.
                // upstream: receiver.c:633-638 hashes the matched bytes via
                // sum_update BEFORE skip_matched(), so fold them into the
                // per-file checksum here regardless of whether we write them.
                if let Some(ref mut verifier) = checksum_verifier {
                    verifier.update(&data);
                }
                let skipped = if let Some(ref mut sparse) = sparse_state {
                    // upstream: fileio.c:298-302 skip_matched() sparse branch
                    // hands the bytes to the sparse processor (with the seek
                    // flag). Writing them through SparseWriteState is
                    // byte-identical for an in-place basis==dest update, and
                    // like upstream's seek it credits no touched blocks.
                    sparse
                        .skip_matched(&mut output.buffered_for_sparse(), &data)
                        .map(drop)
                        .map_err(|e| write_failed(&begin.file_path, e))
                } else {
                    // upstream: fileio.c:304-313 skip_matched() - flush then
                    // lseek past the already-in-place bytes instead of
                    // rewriting identical data.
                    output.skip_matched(data.len() as u64, &begin.file_path, write_offset)
                };
                if let Err(err) = skipped {
                    let _ = buf_return_tx.try_send(data);
                    return discard_file_messages(file_rx, buf_return_tx, err);
                }
                write_offset += data.len() as u64;
                bytes_written += data.len() as u64;
                let _ = buf_return_tx.try_send(data);
            }
            FileMessage::Commit { expected_checksum } => {
                // upstream: fileio.c:47 sparse_end() - flush the trailing hole
                // and hand the logical length + in-basis hole ranges to the
                // commit step for ftruncate + punch (no materialized byte).
                let sparse_final = if let Some(ref mut sparse) = sparse_state {
                    let logical = sparse
                        .finish(&mut output.buffered_for_sparse())
                        .map_err(|e| write_failed(&begin.file_path, e))?;
                    Some(SparseFinalize {
                        logical_len: logical,
                        holes: sparse.take_holes(),
                    })
                } else {
                    None
                };
                let touched_blocks_4k = sparse_state
                    .as_ref()
                    .map_or(touched.total(), SparseWriteState::touched_blocks);

                output.flush_and_sync(config.do_fsync, &begin.file_path)?;
                let mut file = output.finish(config.do_fsync, &begin.file_path)?;
                size_one_inplace_output(
                    file.as_mut(),
                    &begin,
                    sparse_final.as_ref(),
                    bytes_written,
                )?;
                let truncate_error = if temp_output && sparse_final.is_none() {
                    trim_preallocation(
                        file.as_mut(),
                        &begin,
                        config,
                        preallocation.reserved,
                        write_offset,
                    )
                } else {
                    None
                };
                close_received_file(file, cleanup_guard.path())?;

                // upstream: receiver.c:677-691 - compute the whole-file checksum
                // and compare it against the sender's trailing sum BEFORE the
                // file is put into place. On a temp+rename mismatch (recv_ok == 0)
                // the temp is retained/discarded, never renamed over the
                // destination. Inplace/device targets cannot be withheld (the
                // bytes already landed), matching upstream's `|| inplace` branch
                // at receiver.c:1302; the receiver still queues the redo.
                let (computed_checksum, verify_ok) =
                    verify_whole_file_checksum(checksum_verifier.take(), &expected_checksum);
                if !verify_ok && needs_rename {
                    return Ok(withhold_failed_commit(
                        config,
                        cleanup_guard,
                        &begin,
                        bytes_written,
                        touched_blocks_4k,
                        computed_checksum,
                        truncate_error,
                    ));
                }

                // upstream: fileio.c:47 sparse_end() runs inside receive_data()
                // BEFORE receiver.c calls finish_transfer() -> set_file_attrs().
                // Truncate/punch the temp file first so the ftruncate + punch
                // (both of which touch mtime) cannot clobber the timestamp the
                // metadata step is about to apply.
                if temp_output && let Some(ref sparse) = sparse_final {
                    finalize_sparse(config.backup_env(), cleanup_guard.path(), sparse)?;
                }

                // upstream: rsync.c:937-938 finish_transfer() - "Change
                // permissions before putting the file into place."
                // Apply metadata to the temp file before rename so the
                // file is already correct when it appears at the final
                // path. For inplace/device, metadata is applied after, and
                // so for a one_inplace output: its partial-dir path may run
                // through an operator symlink that the confined metadata
                // resolver does not follow, while the destination name it is
                // renamed to does not.
                let pre_meta_error = if temp_output {
                    apply_file_metadata(cleanup_guard.path(), &begin, config)
                } else {
                    None
                };

                let outcome = commit_file(
                    &begin,
                    config,
                    &mut cleanup_guard,
                    needs_rename,
                    bytes_written,
                    sparse_final,
                )?;

                // Temp file has been renamed to its final destination (or
                // kept via guard.keep()), so remove it from the global
                // cleanup registry - it is no longer an orphan candidate.
                if needs_rename && outcome.delayed_path.is_none() {
                    CleanupManager::global().unregister_temp_file(cleanup_guard.path());
                }

                // After commit: apply metadata for inplace/device paths
                // (no pre-rename step), or re-apply after cross-device
                // copy since fs::copy does not preserve ownership,
                // timestamps, ACLs, or xattrs.
                // When delay_updates staged the file, apply metadata to
                // the staging path (it will be renamed to final later).
                let metadata_error = if let Some(staged) = outcome.delayed_path.as_ref() {
                    // upstream: receiver.c:1326 - finish_transfer(partialptr, ...)
                    // applies metadata to the staged partial file.
                    apply_file_metadata(staged, &begin, config)
                } else if temp_output && !outcome.was_copy {
                    pre_meta_error
                } else {
                    apply_file_metadata(&begin.file_path, &begin, config)
                };

                return Ok(CommitResult {
                    bytes_written,
                    touched_blocks_4k,
                    file_entry_index: begin.file_entry_index,
                    truncate_error,
                    metadata_error,
                    computed_checksum,
                    delayed_path: outcome.delayed_path,
                    // Inplace copy-backup (taken before the write) or the
                    // temp+rename backup (taken at commit); never both.
                    backup_notice: outcome.backup_notice.or(inplace_backup_notice),
                });
            }
            FileMessage::Abort { reason } => {
                // Flush buffered data and commit any batched writes (io_uring/
                // IOCP) so the temp file contains all received data.
                let _ = output.flush_and_sync(false, &begin.file_path);
                // finish() takes `self`, closing the file handle before
                // rename+mtime stamp (Windows resets mtime on handle close).
                let _ = output.finish(false, &begin.file_path);
                // upstream: cleanup.c:159 - on abort, retain the temp only if
                // LITERAL data was received. Matched basis copies do not count:
                // upstream sets `cleanup_got_literal` solely in the literal
                // branch (receiver.c:564-583), so a temp built entirely from
                // basis blocks is unlinked (cleanup.c:200-201) rather than
                // renamed over an intact destination.
                if literal_bytes > 0 && temp_output {
                    // Interrupt path (cleanup.c:174-180): zero the mtime so an
                    // aborted partial stands out and --update will not skip it.
                    retain_partial_file(config, &mut cleanup_guard, &begin.file_path, true);
                }
                drop(cleanup_guard);
                return Err(io::Error::other(reason));
            }
            FileMessage::Shutdown => {
                // Flush buffered data and commit any batched writes (io_uring/
                // IOCP) before considering partial retention.
                let _ = output.flush_and_sync(false, &begin.file_path);
                // finish() takes `self`, closing the file handle before
                // rename+mtime stamp (Windows resets mtime on handle close).
                let _ = output.finish(false, &begin.file_path);
                // upstream: cleanup.c - same partial retention on shutdown
                if literal_bytes > 0 && temp_output {
                    // Interrupt path (cleanup.c:174-180): zero the mtime so an
                    // aborted partial stands out and --update will not skip it.
                    retain_partial_file(config, &mut cleanup_guard, &begin.file_path, true);
                }
                drop(cleanup_guard);
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "disk thread: shutdown received while processing file",
                ));
            }
            FileMessage::Begin(_) | FileMessage::WholeFile { .. } => {
                drop(output);
                drop(cleanup_guard);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "disk thread: received Begin while processing another file",
                ));
            }
        }

        // upstream: cleanup.c:159 `cleanup_got_literal` - only once bytes have
        // landed does an interrupted temp become a partial worth keeping. Same
        // gate the Abort/Shutdown/disconnect branches above apply; recorded in
        // the registry here so the process-wide abort path reaches the same
        // decision without the disk thread unwinding.
        if temp_output && !partial_registered && literal_bytes > 0 {
            register_temp_with_cleanup(config, &mut cleanup_guard, &begin.file_path, true);
            partial_registered = true;
        }
    }
}

/// Processes a single-chunk file in one shot (coalesced Begin+Chunk+Commit).
///
/// Avoids the per-message channel recv loop of [`process_file`], reducing
/// futex overhead from 3+ sends/recvs to 1 for small files. When
/// `disk_batch` (io_uring) or `iocp_batch` (IOCP) is `Some` and sparse mode
/// is disabled, the chunk is submitted via the shared batched writer.
#[allow(clippy::too_many_arguments)]
pub(in crate::disk_commit) fn process_whole_file(
    diagnostics: &DiagnosticSender,
    buf_return_tx: &spsc::Sender<Vec<u8>>,
    config: &DiskCommitConfig,
    mut begin: BeginMessage,
    data: Vec<u8>,
    expected_checksum: ExpectedChecksum,
    write_buf: &mut Vec<u8>,
    disk_batch: Option<&mut fast_io::IoUringDiskBatch>,
    iocp_batch: Option<&mut fast_io::IocpDiskBatch>,
) -> io::Result<CommitResult> {
    // upstream: receiver.c:1254-1261 - open failure is a benign per-file partial,
    // not a fatal abort. The coalesced WholeFile carries its data inline, so
    // there are no queued channel messages to drain (unlike process_file); the
    // open error surfaces directly and drain_all_results maps a permission
    // failure to RERR_PARTIAL (exit 23).
    // upstream: generator.c:2323-2343 - copy the pre-transfer contents aside
    // before rewriting the destination in place (see process_file).
    let inplace_backup_notice = make_inplace_backup(&begin, config)?;

    let (file, mut cleanup_guard, needs_rename) = open_output_file(&begin, config)?;
    log_name_after_open(&mut begin);
    if needs_rename {
        // The coalesced path carries its whole payload inline, so the
        // `cleanup_got_literal` question is already settled: a non-empty
        // WholeFile has literal bytes, an empty one has none.
        register_temp_with_cleanup(
            config,
            &mut cleanup_guard,
            &begin.file_path,
            !data.is_empty(),
        );
    }

    // Pre-existing basis length for sparse hole-punching (see process_file).
    let basis_len = if config.use_sparse && begin.is_inplace {
        file.metadata().map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    // upstream: receiver.c:491-508 - preallocate the destination before writing
    // when --preallocate is set (see process_file).
    let mut preallocation = maybe_preallocate(&file, config, &begin, basis_len);
    report_diagnostic(diagnostics, preallocation.warning.take());
    // upstream: receiver.c:receive_data - a coalesced whole-file rewrite starts
    // the in-place destination empty so the sparse writer seeks over interior
    // zero runs instead of punching holes (see truncate_for_whole_file_sparse).
    // upstream: receiver.c:492-499 - the else-if: only when --preallocate did
    // not run.
    let preallocated_len = if preallocation.attempted {
        preallocation.sparse_len
    } else {
        truncate_for_whole_file_sparse(&file, &begin, preallocation.sparse_len)
    };

    let mut output = make_writer(
        file,
        write_buf,
        disk_batch,
        iocp_batch,
        config.use_sparse,
        begin.append_offset,
        begin.is_inplace,
        begin.target_size,
    )?;
    let bytes_written = data.len() as u64;

    let mut checksum_verifier = begin.checksum_verifier.take();
    // upstream: receiver.c:529-543 - fold the existing prefix into the
    // whole-file checksum under --append-verify before hashing the tail.
    sum_append_prefix(config, &begin, &mut checksum_verifier)?;
    if let Some(ref mut verifier) = checksum_verifier {
        verifier.update(&data);
    }

    // upstream: fileio.c:218-243 - the single literal lands at the append
    // offset (0 unless resuming); sparse mode credits only its data spans.
    let (sparse_final, touched_blocks_4k) = if config.use_sparse {
        let mut sparse = SparseWriteState::default();
        sparse.set_preallocated_len(preallocated_len);
        sparse
            .write(&mut output.buffered_for_sparse(), &data)
            .map_err(|e| write_failed(&begin.file_path, e))?;
        let logical = sparse
            .finish(&mut output.buffered_for_sparse())
            .map_err(|e| write_failed(&begin.file_path, e))?;
        let touched = sparse.touched_blocks();
        (
            Some(SparseFinalize {
                logical_len: logical,
                holes: sparse.take_holes(),
            }),
            touched,
        )
    } else {
        output
            .write_chunk(&data)
            .map_err(|e| write_failed(&begin.file_path, e))?;
        (
            None,
            engine::BlockTouchTracker::blocks_spanned(begin.append_offset, bytes_written),
        )
    };

    let _ = buf_return_tx.try_send(data);

    output.flush_and_sync(config.do_fsync, &begin.file_path)?;
    let mut file = output.finish(config.do_fsync, &begin.file_path)?;
    let truncate_error = if needs_rename && sparse_final.is_none() {
        trim_preallocation(
            file.as_mut(),
            &begin,
            config,
            preallocation.reserved,
            begin.append_offset + bytes_written,
        )
    } else {
        None
    };
    close_received_file(file, cleanup_guard.path())?;

    // upstream: receiver.c:677-691 - verify the whole-file checksum before the
    // file is put into place (see process_file for the full rationale). A
    // temp+rename mismatch is retained/discarded, never renamed over dest.
    let (computed_checksum, verify_ok) =
        verify_whole_file_checksum(checksum_verifier.take(), &expected_checksum);
    if !verify_ok && needs_rename {
        return Ok(withhold_failed_commit(
            config,
            cleanup_guard,
            &begin,
            bytes_written,
            touched_blocks_4k,
            computed_checksum,
            truncate_error,
        ));
    }

    // upstream: fileio.c:47 sparse_end() runs before finish_transfer() ->
    // set_file_attrs() (see process_file for full rationale). Truncate/punch
    // the temp file before applying metadata so the mtime survives.
    if needs_rename && let Some(ref sparse) = sparse_final {
        finalize_sparse(config.backup_env(), cleanup_guard.path(), sparse)?;
    }

    // upstream: rsync.c:937-938 finish_transfer() - apply metadata to the
    // temp file before rename (see process_file for full rationale).
    let pre_meta_error = if needs_rename {
        apply_file_metadata(cleanup_guard.path(), &begin, config)
    } else {
        None
    };

    let outcome = commit_file(
        &begin,
        config,
        &mut cleanup_guard,
        needs_rename,
        bytes_written,
        sparse_final,
    )?;

    if needs_rename && outcome.delayed_path.is_none() {
        CleanupManager::global().unregister_temp_file(cleanup_guard.path());
    }

    let metadata_error = if let Some(staged) = outcome.delayed_path.as_ref() {
        apply_file_metadata(staged, &begin, config)
    } else if needs_rename && !outcome.was_copy {
        pre_meta_error
    } else {
        apply_file_metadata(&begin.file_path, &begin, config)
    };

    Ok(CommitResult {
        bytes_written,
        touched_blocks_4k,
        file_entry_index: begin.file_entry_index,
        truncate_error,
        metadata_error,
        computed_checksum,
        delayed_path: outcome.delayed_path,
        // Inplace copy-backup (before the write) or temp+rename backup (at
        // commit); never both.
        backup_notice: outcome.backup_notice.or(inplace_backup_notice),
    })
}

/// Drains a chunked file's remaining channel messages after a disk error, then
/// surfaces the original error.
///
/// Every error exit taken before this file's `Commit` arrives must come through
/// here: open, backup, writer setup, append-prefix hashing and chunk writes.
/// The network thread keeps enqueueing the file's `Chunk` messages up to its
/// `Commit`, so the disk thread recycles each chunk buffer and drops the bytes
/// until the terminating message - the channel analog of upstream
/// `discard_receive_data()`. Skipping the drain makes the disk loop answer
/// every leftover `Chunk` with a "message without Begin" result; once the
/// bounded result queue fills, the disk thread blocks on it while the network
/// thread blocks on the full file queue, and the transfer stalls until the
/// peer's idle timeout.
///
/// Reaching `Commit` yields the original error, which the main-thread
/// [`crate::pipeline::receiver::PipelinedReceiver`] maps to a per-file partial
/// (permission failure -> IOERR_GENERAL -> RERR_PARTIAL, exit 23) with the
/// upstream sender warning, matching the synchronous receiver
/// (`receiver/transfer/sync.rs` via `delta_apply::discard_delta_stream`). If the
/// channel instead delivers `Shutdown`/`Abort`/disconnect first, that terminal
/// signal is propagated so the disk loop exits, exactly as the write path does.
///
/// upstream: receiver.c:1254-1261 - discard this file's data and continue.
fn discard_file_messages(
    file_rx: &spsc::Receiver<FileMessage>,
    buf_return_tx: &spsc::Sender<Vec<u8>>,
    err: io::Error,
) -> io::Result<CommitResult> {
    loop {
        match file_rx.recv() {
            Ok(
                FileMessage::Chunk(data)
                | FileMessage::MatchedChunk(data)
                | FileMessage::SkipMatched(data),
            ) => {
                // Recycle the buffer for the network thread; drop the bytes.
                let _ = buf_return_tx.try_send(data);
            }
            Ok(FileMessage::Commit { .. }) => {
                return Err(err);
            }
            Ok(FileMessage::Abort { reason }) => {
                return Err(io::Error::other(reason));
            }
            Ok(FileMessage::Shutdown) => {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "disk thread: shutdown received while discarding file",
                ));
            }
            Ok(FileMessage::Begin(_) | FileMessage::WholeFile { .. }) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "disk thread: received Begin while discarding another file",
                ));
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "disk thread: channel disconnected while discarding file",
                ));
            }
        }
    }
}

/// Makes the `--inplace --backup` pre-image copy when required.
///
/// Under `--inplace` the destination is rewritten in place (same inode), so the
/// backup cannot be a rename of the destination - it must be a COPY of the
/// pre-transfer contents taken before the first write. Upstream does this in
/// the generator, on its whole-file/read-batch branch
/// (`generator.c:2280-2301` `copy_file(fname, backupptr, ...)`, keeping
/// `fnamecmp_type == FNAMECMP_FNAME`); this function is oc's mirror of that
/// branch. Upstream's DELTA branch (`generator.c:2371-2399`) instead makes the
/// copy at basis-selection time and retags the basis `FNAMECMP_BACKUP`; oc
/// mirrors that in `find_basis_file_with_config`, which selects the fresh
/// backup as the delta basis - carried here as `begin.xattr_basis` - so this
/// function must NOT run again for that case: re-copying would `O_TRUNC` the
/// very file the network thread is resolving matched blocks from mid-transfer.
/// Because oc refuses `--inplace --partial-dir` (config validation), an
/// inplace basis is otherwise always the destination itself, so
/// `begin.is_inplace` here matches upstream's
/// `inplace && fnamecmp_type == FNAMECMP_FNAME` condition exactly.
///
/// Returns `Ok(None)` (no backup) unless the target is inplace, backup is
/// configured, and `--delay-updates` is off (which stages its own backup during
/// the sweep). `make_backup_copy` further no-ops when the destination is absent.
fn make_inplace_backup(
    begin: &BeginMessage,
    config: &DiskCommitConfig,
) -> io::Result<Option<crate::pipeline::messages::BackupNotice>> {
    if !begin.is_inplace || config.delay_updates {
        return Ok(None);
    }
    let Some(ref backup_config) = config.backup else {
        return Ok(None);
    };
    // upstream: generator.c:2371-2399 - a delta basis that IS the backup file
    // means the generator already wrote the pre-image copy (FNAMECMP_BACKUP)
    // and the "backed up X to Y" notice was already emitted by the request
    // loop. Skip so the backup the delta is being resolved against is never
    // truncated underneath the reader.
    let backup_path = engine::compute_backup_path(
        &backup_config.dest_dir,
        &begin.file_path,
        None,
        backup_config.backup_dir.as_deref(),
        &backup_config.suffix,
    );
    if begin.xattr_basis.as_deref() == Some(backup_path.as_path()) {
        return Ok(None);
    }
    make_backup_copy(&begin.file_path, backup_config, config.backup_env())
        .map(|made| made.map(|(_, notice)| notice))
}

/// Whether this file is written into an existing file rather than a fresh
/// temp: the destination under `--inplace`, or the partial-dir basis of a
/// `one_inplace` update.
///
/// upstream: receiver.c:1283 - `receive_data(..., inplace || one_inplace)`,
/// the `inplace_sizing` argument.
fn writes_in_place(begin: &BeginMessage) -> bool {
    begin.is_inplace || begin.one_inplace_target.is_some()
}

/// Cuts a `one_inplace` output to the received length on its open handle:
/// the partial file it rewrote may be longer than the new data. A sparse
/// output also has its stale basis ranges punched. Runs before verification,
/// as in upstream, so a file that then fails it is left at its received
/// length.
///
/// The `--inplace` destination is sized at commit instead
/// ([`super::commit::commit_file`]).
///
/// `file` is the buffered writer's handle; an in-place write never takes a
/// batched backend ([`make_writer`]), so it is always present here.
///
/// upstream: receiver.c:668-671 - `if (inplace_sizing ...) do_ftruncate(fd,
/// offset)` inside `receive_data()`; fileio.c:47 `sparse_end()`.
fn size_one_inplace_output(
    file: Option<&mut fs::File>,
    begin: &BeginMessage,
    sparse: Option<&SparseFinalize>,
    received_len: u64,
) -> io::Result<()> {
    let Some(file) = file.filter(|_| begin.one_inplace_target.is_some()) else {
        return Ok(());
    };
    match sparse {
        Some(sparse) => finalize_sparse_file(file, sparse),
        None => file.set_len(received_len),
    }
}

/// Cuts a temp output back to its received length when `--preallocate`
/// reserved more than arrived, so no reserved block outlives the transfer
/// beyond end of file. Runs on the open handle before verification, as in
/// upstream.
///
/// Only a non-sparse temp output needs it: an in-place destination is sized at
/// commit ([`super::commit::commit_file`]), a `one_inplace` output by
/// [`size_one_inplace_output`], and a sparse output by its finalize step.
///
/// A failure is not fatal: upstream prints the line as `FERROR_XFER` and the
/// file goes on to verification and commit, so the run ends with code 23.
/// Returns the full `rsyserr` line for the receiver to report.
///
/// upstream: receiver.c:668-671 - `if ((inplace_sizing || preallocated_len >
/// offset) && fd != -1 && !IS_DEVICE(file->mode)) if (do_ftruncate(fd,
/// offset) < 0) rsyserr(FERROR_XFER, errno, "ftruncate failed on %s",
/// full_fname(fname))`.
fn trim_preallocation(
    file: Option<&mut fs::File>,
    begin: &BeginMessage,
    config: &DiskCommitConfig,
    reserved: u64,
    received_len: u64,
) -> Option<(std::path::PathBuf, String)> {
    // `fd != -1` is the open handle; a `--write-devices` target is never cut.
    let file = file.filter(|_| reserved > received_len && !begin.is_device_target)?;
    let error = truncate_seam(file, received_len).err()?;
    let name = crate::full_fname::full_fname_path(&begin.file_path, config.full_fname_paths());
    Some((
        begin.file_path.clone(),
        logging::rsyserr_io(
            "rsync",
            "receiver",
            format_args!("ftruncate failed on {name}"),
            &error,
        ),
    ))
}

#[cfg(not(test))]
fn truncate_seam(file: &fs::File, len: u64) -> io::Result<()> {
    file.set_len(len)
}

/// Test build: honours a fault armed on [`commit_fault::TRUNCATE`] before
/// delegating to the real truncate.
#[cfg(test)]
fn truncate_seam(file: &fs::File, len: u64) -> io::Result<()> {
    match commit_fault::TRUNCATE.take() {
        Some(error) => Err(error),
        None => file.set_len(len),
    }
}

#[cfg(not(test))]
fn fallocate_seam(file: &fs::File, len: u64, keep_size: bool) -> io::Result<u64> {
    fast_io::preallocate(file, len, keep_size)
}

/// Test build: honours a fault armed on [`commit_fault::FALLOCATE`] before
/// delegating to the real reservation.
#[cfg(test)]
fn fallocate_seam(file: &fs::File, len: u64, keep_size: bool) -> io::Result<u64> {
    match commit_fault::FALLOCATE.take() {
        Some(error) => Err(error),
        None => fast_io::preallocate(file, len, keep_size),
    }
}

/// Fault seams for the `--preallocate` syscalls: no filesystem the test suite
/// can rely on refuses `fallocate(2)` or `ftruncate(2)` on a file it just
/// opened, so the next call is told to fail.
///
/// Process-wide because the calls run on the disk thread; nextest runs each
/// test in its own process, so an armed fault cannot leak into another test.
#[cfg(test)]
pub(crate) mod commit_fault {
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    /// An errno armed for the next call through one seam, or for every call.
    pub(crate) struct Fault {
        errno: AtomicI32,
        every_call: AtomicBool,
    }

    impl Fault {
        const fn new() -> Self {
            Self {
                errno: AtomicI32::new(0),
                every_call: AtomicBool::new(false),
            }
        }
    }

    /// The trim of a preallocated overestimate.
    pub(crate) static TRUNCATE: Fault = Fault::new();
    /// The reservation itself.
    pub(crate) static FALLOCATE: Fault = Fault::new();

    impl Fault {
        /// Makes the next call through this seam fail with `errno`.
        #[cfg(target_os = "linux")]
        pub(crate) fn arm(&self, errno: i32) {
            self.errno.store(errno, Ordering::SeqCst);
        }

        /// Makes every call through this seam fail with `errno`.
        #[cfg(target_os = "linux")]
        pub(crate) fn arm_every_call(&self, errno: i32) {
            self.every_call.store(true, Ordering::SeqCst);
            self.arm(errno);
        }

        pub(super) fn take(&self) -> Option<io::Error> {
            let errno = if self.every_call.load(Ordering::SeqCst) {
                self.errno.load(Ordering::SeqCst)
            } else {
                self.errno.swap(0, Ordering::SeqCst)
            };
            (errno != 0).then(|| io::Error::from_raw_os_error(errno))
        }
    }
}

/// Opens the in-place destination, anchored beneath the destination sandbox
/// when the destination lies inside the destination tree.
///
/// upstream: receiver.c:1212-1241 - never truncates; the destination it opens
/// is the delta basis.
#[cfg(unix)]
fn open_inplace_dest(config: &DiskCommitConfig, path: &std::path::Path) -> io::Result<fs::File> {
    match config.backup_env().anchor(path) {
        Some((sandbox, dest_dir, relative)) => {
            fast_io::open_inplace_output_via_sandbox_or_fallback(
                Some(sandbox),
                dest_dir,
                relative,
                path,
                false,
            )
        }
        None => fast_io::open_inplace_output(path, false, fast_io::InplaceResolution::Direct),
    }
}

#[cfg(not(unix))]
fn open_inplace_dest(_config: &DiskCommitConfig, path: &std::path::Path) -> io::Result<fs::File> {
    fast_io::open_inplace_output(path, false, fast_io::InplaceResolution::Direct)
}

/// Prints the file's `-v` name now that its output is open.
///
/// upstream: receiver.c:1254-1264 - the open failure `continue`s before
/// `log_item()`, so only a file whose output opened is named.
fn log_name_after_open(begin: &mut BeginMessage) {
    if let Some(name) = begin.log_name.take() {
        logging::info_log!(Name, 1, "{name}");
    }
}

/// Opens the output file using device write, inplace, or temp+rename strategy.
///
/// # Device targets
///
/// When `begin.is_device_target` is set, the device file is opened with `O_WRONLY`
/// (no create, no truncate). Device files cannot use temp+rename since you cannot
/// rename onto a device node.
///
/// # Inplace mode
///
/// When `begin.is_inplace` is set, the destination file is opened directly for
/// writing (created if absent). No temp file or rename.
///
/// # Upstream Reference
///
/// - `receiver.c`: `write_devices && IS_DEVICE(st.st_mode)` - inplace write to device
/// - `receiver.c:1212-1235`: opens destination directly when inplace
/// - `receiver.c:1236-1241`: recovers a read-only destination via
///   `open_readonly_inplace`
fn open_output_file(
    begin: &BeginMessage,
    config: &DiskCommitConfig,
) -> io::Result<(fs::File, TempFileGuard, bool)> {
    // upstream: receiver.c:1242-1244 - the in-place and device arms both open
    // `fnametmp == fname` and report a failure as `open %s failed`.
    let tag_open = |e: io::Error| attach_commit_op(CommitOp::Open, &begin.file_path, e);
    if begin.is_device_target {
        let file = super::commit::open_dest_for_write(config.backup_env(), &begin.file_path)
            .map_err(tag_open)?;
        // The guard wraps the real device node, not a temp file. A
        // mid-transfer error must NOT unlink it (upstream never unlinks an
        // inplace/device target - receiver.c:1334-1335 gates on !one_inplace), so
        // seed it keep-on-drop.
        Ok((
            file,
            TempFileGuard::keep_dest(begin.file_path.clone()),
            false,
        ))
    } else if let Some(partial) = begin.one_inplace_target.as_deref() {
        // upstream: receiver.c:1212-1241 - the same three-arm chain as
        // --inplace, at partialptr, with every arm walking the path through
        // the ownership check (`secure_recv_open(..., one_inplace)`). A partial
        // dir reached through a symlink owned by an untrusted user is refused
        // with ELOOP after the walk prints its diagnostic.
        let file =
            fast_io::open_inplace_output(partial, false, fast_io::InplaceResolution::OperatorWalk)
                .map_err(|e| attach_commit_op(CommitOp::Open, partial, e))?;
        // The partial file is the basis being rewritten. An error leaves it in
        // place, and the commit renames it onto the destination
        // (receiver.c:1305 `finish_transfer(fname, fnametmp, ...)`).
        Ok((file, TempFileGuard::keep_dest(partial.to_path_buf()), true))
    } else if begin.is_inplace {
        // upstream: receiver.c:1212-1241 - the whole three-arm chain, owned by
        // `fast_io`. The receiver never truncates: the destination it opens IS
        // the delta basis. `Direct` because this is the destination leaf, whose
        // parents the caller has already anchored - not an operator path.
        let mut file = open_inplace_dest(config, &begin.file_path).map_err(tag_open)?;
        // upstream: receiver.c:544-549 - in append mode, seek past existing content
        if begin.append_offset > 0 {
            seek_to_append_offset(&mut file, &begin.file_path, begin.append_offset)?;
        }
        // The guard wraps the real destination file, not a temp file. On a
        // mid-transfer error the guard must LEAVE the partial write in place
        // rather than delete the user's existing file. upstream: receiver.c:1334-1335
        // gates the destination unlink on !one_inplace, so an inplace target is
        // never unlinked; a partial inplace write stays. keep_dest() seeds the
        // guard keep-on-drop so its Drop is a no-op on the error path.
        Ok((
            file,
            TempFileGuard::keep_dest(begin.file_path.clone()),
            false,
        ))
    } else {
        // SEC-1.r: when the dest_dir + sandbox carrier is plumbed, route the
        // temp-file create through `openat(dirfd, leaf, O_WRONLY|O_CREAT|
        // O_EXCL|O_NOFOLLOW, 0o600)` and seed the guard with a sandbox anchor
        // so the Drop unlink uses the same dirfd. The carrier only engages
        // for the default in-destination temp pattern (single component under
        // dest_dir); --temp-dir routing keeps the path-based fallback.
        #[cfg(unix)]
        let (file, guard) = open_tmpfile_sandboxed(
            &begin.file_path,
            config.temp_dir.as_deref(),
            config.sandbox.as_ref(),
            config.dest_dir.as_deref(),
        )?;
        #[cfg(not(unix))]
        let (file, guard) = open_tmpfile(&begin.file_path, config.temp_dir.as_deref())?;
        Ok((file, guard, true))
    }
}

/// Positions an `--append` destination after the bytes it already holds.
///
/// A failure is fatal and tagged [`CommitOp::Seek`](crate::temp_guard::CommitOp::Seek)
/// with the offset sought, for upstream's `lseek of %s returned %s, not %s`
/// (`receiver.c:545-548`).
fn seek_to_append_offset(
    file: &mut fs::File,
    file_path: &std::path::Path,
    offset: u64,
) -> io::Result<()> {
    use std::io::Seek;
    file.seek(io::SeekFrom::Start(offset))
        .map(drop)
        .map_err(|e| {
            crate::temp_guard::attach_commit_op_at(
                crate::temp_guard::CommitOp::Seek,
                file_path,
                offset,
                e,
            )
        })
}

/// What [`maybe_preallocate`] reserved for one file.
struct Preallocation {
    /// The sparse writer's `preallocated_len`: bytes a zero run should punch
    /// rather than seek over.
    sparse_len: u64,
    /// Bytes `fallocate` reserved, `0` when nothing was reserved. A received
    /// length below it is trimmed with [`trim_preallocation`].
    reserved: u64,
    /// The `--preallocate` branch ran, whether or not `fallocate` succeeded;
    /// upstream's `else if (inplace_sizing)` sizing is then skipped
    /// (`receiver.c:492-499`).
    attempted: bool,
    /// The `do_fallocate` warning when `fallocate` failed (`receiver.c:496`).
    warning: Option<Vec<u8>>,
}

/// Sends a `FWARNING` line to the receiver at the point it arises, as upstream
/// prints the `do_fallocate` warning the moment the reservation fails
/// (`receiver.c:495-496`): no later failure of the same file can drop it.
fn report_diagnostic(diagnostics: &DiagnosticSender, warning: Option<Vec<u8>>) {
    if let Some(line) = warning {
        diagnostics.send(protocol::MessageCode::Warning, line);
    }
}

/// Preallocates the destination file to its eventual length under
/// `config.preallocate`.
///
/// Mirrors upstream `receiver.c:491-508`: the preallocation branch gates on
/// `preallocate_files && total_size > 0 && (!inplace_sizing || total_size >
/// size_r)`. A `do_fallocate()` failure warns and continues (`receiver.c:496`),
/// so this never propagates an error - preallocation is a best-effort
/// optimization and its failure must not abort the receive.
///
/// `KEEP_SIZE` is used only without `--sparse`; with it the file is allocated
/// at full size so the sparse writer can punch its zero runs back out
/// (`syscall.c:2807`). `do_fallocate()`'s return becomes the sparse writer's
/// `preallocated_len`, overriding the inplace basis length.
///
/// Deviation: on a failure upstream sets `preallocated_len` to `-1`, so an
/// in-place sparse write seeks over zero runs and leaves stale basis bytes
/// under them. oc keeps the basis length there, so those runs are punched.
/// upstream: receiver.c:495 - preallocated_len = do_fallocate(fd, 0, total_size)
fn maybe_preallocate(
    file: &fs::File,
    config: &DiskCommitConfig,
    begin: &BeginMessage,
    fallback_preallocated_len: u64,
) -> Preallocation {
    let fallback = Preallocation {
        sparse_len: fallback_preallocated_len,
        reserved: 0,
        attempted: false,
        warning: None,
    };
    if !config.preallocate {
        return fallback;
    }
    // upstream: receiver.c:492 - size_r is the existing basis length; only an
    // in-place write reuses it, otherwise the temp file starts empty.
    let existing_len = if writes_in_place(begin) {
        file.metadata().map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    if begin.target_size == 0 || (writes_in_place(begin) && begin.target_size <= existing_len) {
        return fallback;
    }
    match fallocate_seam(file, begin.target_size, !config.use_sparse) {
        Ok(reserved) => Preallocation {
            sparse_len: reserved,
            reserved,
            attempted: true,
            warning: None,
        },
        // upstream: receiver.c:496 - rsyserr(FWARNING, errno, "do_fallocate
        // %s", full_fname(fname)), then the file carries on.
        Err(err) => {
            let mut message = b"do_fallocate ".to_vec();
            message.extend_from_slice(&crate::full_fname::full_fname_bytes(
                &begin.file_path,
                config.full_fname_paths(),
            ));
            Preallocation {
                attempted: true,
                warning: Some(logging::rsyserr_io_bytes(
                    "rsync", "receiver", &message, &err,
                )),
                ..fallback
            }
        }
    }
}

/// Truncates a coalesced whole-file sparse in-place destination to zero and
/// returns the sparse writer's `preallocated_len`.
///
/// The pipelined receiver only emits a `WholeFile` message when the file has no
/// delta basis (`streaming.rs` gates it on `basis_map.is_none()`), so the entire
/// content is rewritten from offset 0 - upstream's `whole_file` condition. When
/// the in-place destination already holds bytes, starting it empty lets the
/// sparse writer seek over interior zero runs instead of punching holes into the
/// pre-existing extent that is about to be discarded. The on-disk result is
/// identical; the truncate just replaces a `PUNCH_HOLE` syscall per zero run with
/// a cheap seek over never-written space.
///
/// Called only when `--preallocate` did not run, upstream's `else if
/// (inplace_sizing)` branch, so a non-zero `preallocated_len` is exactly the
/// in-place basis length; [`maybe_preallocate`] returns 0 for every non-sparse
/// or non-inplace target. Skipped
/// in append mode (`append_offset > 0`), which must keep the existing prefix and
/// which upstream forbids together with `--whole-file` (`options.c:2607-2610`). The
/// truncate is best-effort: on failure the caller keeps the basis length and
/// falls back to punching, which is equally correct.
/// upstream: receiver.c:receive_data - `if (sparse_files > 0 && whole_file &&
/// fd >= 0 && do_ftruncate(fd, 0) == 0) preallocated_len = 0;`
pub(super) fn truncate_for_whole_file_sparse(
    file: &fs::File,
    begin: &BeginMessage,
    preallocated_len: u64,
) -> u64 {
    if begin.append_offset == 0 && preallocated_len > 0 && file.set_len(0).is_ok() {
        0
    } else {
        preallocated_len
    }
}

/// Constructs the per-file [`Writer`] dispatching between batched async
/// submission (io_uring on Linux, IOCP on Windows), the macOS `F_NOCACHE` +
/// `writev` writer, and the buffered fallback.
///
/// Selects a non-buffered backend when (a) the disk thread holds an active
/// batch (Linux/Windows) or the target is macOS, (b) sparse mode is disabled,
/// and (c) the file does not start at a non-zero offset (append mode). Sparse
/// mode requires `Seek`, which none of these writers provide.
///
/// Append mode opens the file and seeks past existing content via
/// [`std::io::Seek::seek`]. The batch writers issue submissions with absolute
/// offsets starting at 0 and ignore the file position, so they would
/// overwrite the existing prefix with zeros. [`fast_io::MacosWriter`]
/// likewise issues writes from the current position without preserving the
/// seek. Append mode therefore always falls back to the buffered writer,
/// which honors the seek via `Write::write_all` on the underlying `File`.
///
/// On macOS, `MacosWriter::from_file` uses `size_hint` to decide whether to
/// set `F_NOCACHE` (only for files >= 1 MiB), preserving the page cache for
/// small files. `size_hint` is the receiver-known target size.
///
/// On the batched paths, `batch.begin_file(file)` registers the file with the
/// backend; the matching `commit_file` happens via [`Writer::finish`].
#[allow(unused_variables)] // batch params are unused on platforms without their backend
pub(super) fn make_writer<'a>(
    file: fs::File,
    write_buf: &'a mut Vec<u8>,
    disk_batch: Option<&'a mut fast_io::IoUringDiskBatch>,
    iocp_batch: Option<&'a mut fast_io::IocpDiskBatch>,
    use_sparse: bool,
    append_offset: u64,
    is_inplace: bool,
    size_hint: u64,
) -> io::Result<Writer<'a>> {
    // In-place updates must use the buffered writer: they seek past matched
    // basis bytes already in the destination (upstream skip_matched, fileio.c:
    // 202-209), and the batched backends submit at their own internally
    // tracked offset and cannot honor an intervening seek. This mirrors
    // upstream, which always drives in-place writes through buffered
    // write_file + lseek rather than any async submission path.
    #[cfg(all(target_os = "linux", feature = "io_uring"))]
    {
        if !use_sparse
            && append_offset == 0
            && !is_inplace
            && let Some(batch) = disk_batch
        {
            batch.begin_file(file)?;
            return Ok(Writer::IoUring { batch });
        }
    }
    #[cfg(all(target_os = "windows", feature = "iocp"))]
    {
        if !use_sparse
            && append_offset == 0
            && !is_inplace
            && let Some(batch) = iocp_batch
        {
            batch.begin_file(file)?;
            return Ok(Writer::Iocp { batch });
        }
    }
    // GCD (`dispatch_io`) writer, preferred over the F_NOCACHE + writev
    // `Macos` writer when the default-off `macos-gcd` feature is enabled.
    // Sparse and append need Seek, which the channel does not provide, so
    // they fall back to the buffered writer below.
    #[cfg(all(target_os = "macos", feature = "macos-gcd"))]
    {
        if !use_sparse && append_offset == 0 && !is_inplace {
            return Ok(Writer::MacosGcd(fast_io::GcdWriter::from_file(file)?));
        }
    }
    #[cfg(target_os = "macos")]
    {
        if !use_sparse && append_offset == 0 && !is_inplace {
            return Ok(Writer::Macos(fast_io::MacosWriter::from_file(
                file, size_hint,
            )));
        }
    }
    // dontcache path: preferred over vmsplice when both are enabled. Lands
    // chunks via pwritev2(RWF_DONTCACHE) so bulk transfers do not evict the
    // page-cache working set, falling back per-chunk to a buffered write when
    // the filesystem rejects the flag. `dontcache_supported()` version-gates
    // the selection up front (RWF_DONTCACHE needs Linux 6.14+) so older
    // kernels skip straight to vmsplice/Buffered instead of burning a failed
    // syscall per file. Sparse and append require Seek, so they keep using
    // Buffered.
    #[cfg(all(target_os = "linux", feature = "dontcache"))]
    {
        if !use_sparse && append_offset == 0 && !is_inplace && fast_io::dontcache_supported() {
            return Ok(Writer::Dontcache(fast_io::DontcacheFileWriter::new(file)?));
        }
    }
    // vmsplice path: only when neither io_uring nor IOCP claimed the file. It
    // gates per-chunk inside VmspliceFileWriter, falling back to plain write
    // for chunks below 64 KiB or with unaligned pointers - the design doc's
    // shape B. Sparse and append require Seek, so they keep using Buffered.
    #[cfg(all(target_os = "linux", feature = "vmsplice"))]
    {
        if !use_sparse && append_offset == 0 && !is_inplace {
            return Ok(Writer::Vmsplice(fast_io::VmspliceFileWriter::new(file)?));
        }
    }
    Ok(Writer::Buffered(ReusableBufWriter::new(file, write_buf)))
}

#[cfg(all(test, unix))]
mod tests;
