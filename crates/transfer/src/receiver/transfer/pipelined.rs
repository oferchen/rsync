//! Pipelined receiver transfer driving loop.
//!
//! Drives the two-phase pipelined receive path: phase 1 with the short
//! signature length, phase 2 redo with the full signature length for any file
//! whose phase-1 strong checksum failed. Delegates the per-file pipeline body
//! to `run_pipeline_loop_decoupled` (see `pipeline.rs`).

use std::io::{self, Read, Write};
use std::path::PathBuf;

use logging::{PhaseTimer, debug_log, info_log};
use protocol::codec::{MonotonicNdxWriter, create_ndx_codec};

use crate::pipeline::PipelineConfig;
use crate::pipeline::receiver::DelayedUpdate;
use crate::receiver::stats::TransferStats;
use crate::receiver::{REDO_CHECKSUM_LENGTH, ReceiverContext};

use super::candidate_feed::{CandidateFeed, ChunkedFeed};
use super::mode::ReceiverMode;

impl ReceiverContext {
    /// Runs the pipelined receiver transfer loop.
    ///
    /// Creates directories and symlinks, optionally deletes extraneous files,
    /// builds the candidate list, runs the pipeline loop, handles redo pass,
    /// and finalizes the transfer.
    ///
    /// Phase 1 uses `SHORT_SUM_LENGTH` (2 bytes) for reduced signature overhead.
    /// Phase 2 redo uses `SUM_LENGTH` (16 bytes) for full collision resistance.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:858` - `recv_files()` main loop
    /// - `generator.c:3136-3140` - phase 1 vs phase 2 checksum length
    pub fn run_pipelined<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        pipeline_config: PipelineConfig,
        mut progress: Option<&mut dyn crate::TransferProgressCallback>,
    ) -> io::Result<TransferStats> {
        let _t = PhaseTimer::new("receiver-transfer-pipelined");
        // Buffer itemize rows and flush them once in flist-index order before
        // finalization, so a directory row immediately precedes its children
        // (upstream's single flist-index-order walk, generator.c:3340-3355)
        // rather than oc's two-phase "all dirs, then all files" emission.
        self.defer_itemize = true;
        // Interleave plain `-v` (name-only, no `-i`) client-mode file names
        // with --progress in flist order, matching upstream log_before_transfer
        // (receiver.c:1409-1413). `-i`/`-vi` itemize output is unaffected (it
        // flows through the deferred itemize_rows path). Every non-transfer mode
        // is excluded via the shared `select_mode`, so a mode added there cannot
        // silently acquire the interleaving.
        self.interleave_names = self.config.flags.verbose
            && self.config.connection.client_mode
            && !self.should_emit_itemize()
            && matches!(self.select_mode(), ReceiverMode::Transfer);
        self.progress_active = progress.is_some();
        let (file_count, mut setup) = self.setup_transfer(reader, writer)?;

        // upstream: main.c:1560-1568 - a client handed an empty list skips
        // do_recv() entirely and reports the io_error the end marker carried.
        // Checked before the sub-list fetch below because upstream's own
        // `if (inc_recurse && file_total == 1) recv_additional_file_list()`
        // (main.c:1558-1559) cannot fire with a file_total of 0 either.
        if self.is_empty_client_flist(file_count) {
            return self.finish_empty_client_flist(reader, writer);
        }

        // Materialize the INC_RECURSE sub-list segments the setup no longer
        // drains, so the batched candidate build, delete sweep, and directory
        // passes below see the complete list - each walks the whole `file_list`
        // and cannot classify a still-pending entry (see
        // `delete_pass_flist_complete`). Driven by a flat cursor through
        // `ensure_flat_idx`, the same on-demand primitive the synchronous driver
        // walks (`sync.rs`), so this batch driver now carries an index walk for
        // the segment-boundary reclaim to hang on later; today the walk still
        // runs to completion because those passes need the whole list. When
        // `flist_eof` is already set at entry - every non-INC_RECURSE transfer,
        // and the only live pull path today - `ensure_flat_idx` never touches the
        // reader, so this is a pure in-memory bound scan that leaves `file_list`
        // untouched and reads not one wire byte, byte-identical to the
        // `ensure_all_segments_loaded` drain it replaces.
        // upstream: generator.c:3307-3378 fetches sub-lists on demand.
        let mut flist_ndx_codec = create_ndx_codec(self.protocol.as_u8());
        let mut flat_idx = 0usize;
        while self.ensure_flat_idx(flat_idx, reader, &mut flist_ndx_codec)? {
            flat_idx += 1;
        }

        // upstream: flist.c:3032-3045 - classify the received file list into the
        // per-type tallies so the pulling client reconstructs the `--stats`
        // "Number of files" breakdown (`reg: R, dir: D, link: L, ...`). Without
        // this the client counted every entry as a regular file.
        let (num_dirs, num_symlinks, num_devices, num_specials) = self.file_type_counts();
        let mut stats = TransferStats {
            files_listed: self.received_files_total,
            num_dirs,
            num_symlinks,
            num_devices,
            num_specials,
            entries_received: self.received_files_total as u64,
            io_error: self.flist_reader_io_error() | self.flist_io_error,
            ..Default::default()
        };

        // upstream: generator.c:2762-2763 - --delete-before runs do_delete_pass()
        // before generate_files() walks the list, so the walk stats and itemizes
        // each directory with the mtime the pass left behind.
        if self.delete_pass_is_early() && self.config.deletion.delete_before {
            // upstream: generator.c:362-363 - do_delete_pass()'s first
            // delete_in_dir() pokes a flushing keepalive ahead of its io_error
            // test, before anything is written, so a --timeout push leads with
            // an empty MSG_DATA (io.c:1771-1771). do_delete_pass() returns
            // early under --list-only, and when a dry run left the
            // destination absent (`dry_run > 1`, generator.c:432).
            if !self.config.flags.list_only
                && self.dest_root != crate::receiver::dest_root::DestRoot::DryRunAbsent
            {
                writer.maybe_send_keepalive()?;
            }
            self.run_receiver_delete_pass(
                super::DeletePassPhase::Early,
                &setup.dest_dir,
                #[cfg(unix)]
                setup.sandbox.as_ref(),
                writer,
                &mut stats,
            )?;
        }

        // Decide the plain-`-v` directory NAME lines from the PRE-transfer
        // state, before create_directories applies metadata or child mkdirs
        // bump a parent's mtime. Upstream names a directory only when
        // set_file_attrs() changed it (generator.c:2331-2334); a directory
        // absent pre-transfer is treated as newly created and named.
        let verbose_dir_lines = if self.config.flags.verbose
            && self.config.connection.client_mode
            && !self.should_emit_itemize()
        {
            self.verbose_dir_name_lines(&setup.dest_dir)
        } else {
            Vec::new()
        };

        // upstream: generator.c:2026-2036 - `skip_dir` outlives the directory
        // pass: the files below a directory that could not be made are skipped.
        let mut failed_dirs = crate::receiver::directory::FailedDirectories::new();
        let mut metadata_errors = self.create_directories(
            &setup.dest_dir,
            &setup.metadata_opts,
            setup.acl_cache.as_ref(),
            setup.acl_id_map.as_deref(),
            &mut failed_dirs,
            writer,
            #[cfg(unix)]
            setup.sandbox.as_deref(),
        )?;
        // upstream: generator.c:2096-2110 - make_path() fills in a parent that
        // is still absent after its own file-list entry would have created it.
        // Must follow create_directories: running it first would pre-empt the
        // classified, confined mkdir there and make a real run report an
        // existing directory where its own --dry-run reports a created one.
        self.ensure_relative_parents(
            &setup.dest_dir,
            #[cfg(unix)]
            setup.sandbox.as_deref(),
            &failed_dirs,
            writer,
        );
        let defer_symlinks = self.config.write.delay_symlinks && !self.config.flags.dry_run;
        if !defer_symlinks {
            #[cfg(unix)]
            self.create_symlinks(&setup.dest_dir, setup.sandbox.as_deref(), writer)?;
            #[cfg(not(unix))]
            self.create_symlinks(&setup.dest_dir, writer)?;
        }
        #[cfg(unix)]
        self.create_specials(
            &setup.dest_dir,
            setup.acl_cache.as_ref(),
            setup.acl_id_map.as_deref(),
            setup.sandbox.as_deref(),
            writer,
        )?;
        #[cfg(not(unix))]
        self.create_specials(&setup.dest_dir, writer)?;

        // upstream: generator.c:2157-2163 - missing_args == 2 && file->mode == 0
        // deletes the destination path and skips any creation for the sentinel.
        self.process_missing_args_sentinels(
            &setup.dest_dir,
            #[cfg(unix)]
            setup.sandbox.as_deref(),
            writer,
        )?;

        // upstream: receiver.c:720-721 DEBUG_GTE(RECV, 1)
        debug_log!(Recv, 1, "recv_files({}) starting", file_count);

        // upstream: generator.c:3290-3291 - --delete-during sweeps before the
        // per-file loop (--delete-before already ran above). --delete-after /
        // --delete-delay defer the sweep until after the transfer (see the late
        // call below) so the destination `.rsync-filter` merge files transferred
        // by this run are present and consulted at delete time.
        if self.delete_pass_is_early() && !self.config.deletion.delete_before {
            self.run_receiver_delete_pass(
                super::DeletePassPhase::Early,
                &setup.dest_dir,
                #[cfg(unix)]
                setup.sandbox.as_ref(),
                writer,
                &mut stats,
            )?;
        }

        // Both assigned by every arm of the mode match below.
        // upstream: receiver.c:1050 total_transferred_size, summed with files_transferred.
        let mut files_transferred: usize;
        let mut transferred_file_size: u64;
        let mut bytes_received: u64 = 0;
        let mut literal_data: u64 = 0;
        let mut matched_data: u64 = 0;
        let mut redo_count: usize = 0;
        let mut all_delayed_updates: Vec<DelayedUpdate> = Vec::new();

        // Buffer directory `-v` names under their flist index so each is
        // released immediately before its first child is reached in the
        // transfer loop below (upstream emits the directory row as its flist
        // entry is reached, so a directory precedes its children). Trailing
        // directories with no transferred child flush at end of run.
        if self.interleave_names {
            for (idx, name) in &verbose_dir_lines {
                self.buffer_deferred_name(*idx, format!("{name}\n"));
            }
        }

        // One shared decision (see `mode.rs`) with one shared body per
        // non-transfer mode, so this driver and run_pipelined_incremental cannot
        // drift again. The match is exhaustive by design: a new ReceiverMode
        // variant is a compile error in every driver that does not handle it.
        let mut ndx_read_codec = create_ndx_codec(self.protocol.as_u8());
        let mut ndx_write_codec = MonotonicNdxWriter::new(self.protocol.as_u8());
        match self.select_mode() {
            ReceiverMode::NonTransfer(non_transfer) => {
                let files_to_transfer = self.build_files_to_transfer(
                    writer,
                    &setup.dest_dir,
                    #[cfg(unix)]
                    setup.sandbox.as_deref(),
                    &setup.metadata_opts,
                    Some(&failed_dirs),
                    &mut metadata_errors,
                    &mut stats,
                    setup.acl_cache.as_ref(),
                    setup.acl_id_map.as_deref(),
                )?;
                (files_transferred, transferred_file_size) = self.run_non_transfer_mode(
                    non_transfer,
                    reader,
                    writer,
                    &setup,
                    &files_to_transfer,
                    &mut stats,
                    &mut ndx_read_codec,
                )?;
            }
            ReceiverMode::Transfer => {
                // upstream: generator.c:3340-3355 - generate_files() decides
                // each file in flist order as the receiver consumes earlier
                // ones. The pipeline decides the list a chunk at a time as its
                // window drains, so the candidate state is one chunk, not the
                // whole list.
                let feed = CandidateFeed::Chunked(ChunkedFeed {
                    next: 0,
                    end: self.file_list.len(),
                    failed_dirs: &failed_dirs,
                    stats: &mut stats,
                });
                let redo_config = pipeline_config.clone();
                let redo_indices;
                let delayed;
                // upstream: io.c::write_ndx / read_ndx keep a single
                // connection-wide prev_positive/prev_negative. The phase-2 redo
                // re-requests files (generator.c:3157-3197) through that SAME
                // state, so one codec pair is threaded through both the phase-1
                // and the redo pass. Fresh per-pass codecs would reset the diff
                // base and desync the daemon-sender's NDX decode on the redo.
                (
                    files_transferred,
                    transferred_file_size,
                    bytes_received,
                    literal_data,
                    matched_data,
                    redo_indices,
                    delayed,
                ) = self.run_pipeline_loop_decoupled(
                    reader,
                    writer,
                    pipeline_config,
                    &setup,
                    feed,
                    &mut metadata_errors,
                    false,
                    0,
                    true,
                    &mut progress,
                    &mut ndx_write_codec,
                    &mut ndx_read_codec,
                    true,
                )?;
                all_delayed_updates.extend(delayed);
                // upstream: generate_files() checks every entry before its NDX_DONE
                // (generator.c:3355-3370): those after the last record are checked here.
                self.keepalive_checks_before(self.file_list.len(), writer)?;
                self.finish_request_phase(&mut *reader, writer, &mut ndx_read_codec)?;

                // Phase 2: redo pass for files that failed checksum verification.
                redo_count = redo_indices.len();
                if !redo_indices.is_empty() {
                    setup.checksum_length = REDO_CHECKSUM_LENGTH;

                    // upstream: generator.c:3163 - the phase-2 redo re-enters the
                    // ordinary recv_generator() for the redo index, so the retry
                    // is a full re-request: a re-stat of the destination, the
                    // request itemized against it (generator.c:2874-2880), and a
                    // fresh block signature built from it (generator.c:2906).
                    let mut redo_files: Vec<(usize, PathBuf, u32)> =
                        Vec::with_capacity(redo_indices.len());
                    for &idx in &redo_indices {
                        let Some(entry) = self.file_list.get(idx) else {
                            continue;
                        };
                        let p = entry.path();
                        let file_path = if p.as_os_str() == "." {
                            setup.dest_dir.clone()
                        } else {
                            setup.dest_dir.join(p)
                        };
                        if let Some(iflags) = self.redo_request_iflags(
                            writer,
                            idx,
                            &file_path,
                            &setup.dest_dir,
                            #[cfg(unix)]
                            setup.sandbox.as_deref(),
                        )? {
                            redo_files.push((idx, file_path, iflags));
                        }
                    }

                    let (
                        redo_transferred,
                        redo_transferred_size,
                        redo_bytes,
                        redo_literal,
                        redo_matched,
                        _,
                        redo_delayed,
                    ) = self.run_pipeline_loop_decoupled(
                        reader,
                        writer,
                        redo_config,
                        &setup,
                        CandidateFeed::Ready(redo_files),
                        &mut metadata_errors,
                        true,
                        files_transferred,
                        true,
                        &mut progress,
                        &mut ndx_write_codec,
                        &mut ndx_read_codec,
                        true,
                    )?;

                    files_transferred += redo_transferred;
                    transferred_file_size += redo_transferred_size;
                    bytes_received += redo_bytes;
                    literal_data += redo_literal;
                    matched_data += redo_matched;
                    all_delayed_updates.extend(redo_delayed);
                }
            }
        }

        // When interleaving `-v` names (the plain `-v` client pull), directory
        // names were buffered up front and released in flist order alongside
        // their children in the transfer loop above, so skip this end-of-run
        // block; any trailing directories flush just below via flush_names_all.
        if self.config.flags.verbose
            && self.config.connection.client_mode
            && !self.interleave_names
            && !self.should_emit_itemize()
        {
            for (_idx, name) in &verbose_dir_lines {
                info_log!(Name, 1, "{name}");
            }
        }

        // upstream: receiver.c:948-949 - handle_delayed_updates()
        // renames each delay-updates leader to its final path in phase 2, and
        // only then are followers hard-linked to it. See
        // finalize_delayed_updates_and_hardlinks for the ordering rationale.
        #[cfg(unix)]
        self.finalize_delayed_updates_and_hardlinks(
            &setup.dest_dir,
            setup.sandbox.as_deref(),
            &all_delayed_updates,
            writer,
        )?;
        #[cfg(not(unix))]
        self.finalize_delayed_updates_and_hardlinks(&setup.dest_dir, &all_delayed_updates, writer)?;

        if defer_symlinks {
            #[cfg(unix)]
            self.create_symlinks(&setup.dest_dir, setup.sandbox.as_deref(), writer)?;
            #[cfg(not(unix))]
            self.create_symlinks(&setup.dest_dir, writer)?;
            self.flush_no_transfer_itemize(writer, ndx_write_codec.inner_mut())?;
        }

        // Flush any trailing buffered `-v` directory names (those with no
        // transferred child to release them mid-loop), then drain the deferred
        // itemize rows in flist-index order before the goodbye handshake,
        // matching upstream's single-pass emission ordering.
        self.flush_names_all()?;
        self.flush_itemize_rows(writer)?;
        self.publish_list_only_entries(&mut stats, writer)?;

        // upstream: generate_files() checks every entry before its NDX_DONE
        // (generator.c:3355-3370): those after the last record are checked here.
        self.keepalive_checks_before(self.file_list.len(), writer)?;
        self.finalize_transfer(
            reader,
            writer,
            &mut ndx_read_codec,
            |ctx, reader, writer| {
                ctx.run_late_delete_and_touch_up(
                    reader.take_io_error(),
                    &setup.dest_dir,
                    #[cfg(unix)]
                    setup.sandbox.as_ref(),
                    writer,
                    &mut stats,
                    &failed_dirs,
                )
            },
        )?;

        // upstream: io.c:1852-1857 - io_error |= val on MSG_IO_ERROR from the sender.
        // The sender emits MSG_IO_ERROR (sender.c:910-911) for source files that
        // vanished or could not be opened during its send loop. Fold those bits
        // into the exit-code io_error so the receiver reports 24/23; MSG_NO_SEND
        // alone only skips the file and carries no exit-code bits.
        stats.io_error |= reader.take_io_error();

        // upstream: log.c:606-607 - every MSG_ERROR_XFER read off the wire sets
        // got_xfer_error, the only report an ENOENT source argument produces
        // (flist.c:3033-3036 withholds IOERR_GENERAL for it).
        stats.got_xfer_error = reader.xfer_error_count() > 0
            || logging::xfer_error_reported()
            || self.got_xfer_error.get();

        let total_source_bytes: u64 = self.total_source_size();

        stats.files_transferred = files_transferred;
        stats.transferred_file_size = transferred_file_size;
        stats.bytes_received = bytes_received;
        stats.literal_data = literal_data;
        stats.matched_data = matched_data;
        stats.touched_blocks_4k = self.touched_blocks_4k;
        stats.total_source_bytes = total_source_bytes;
        if !metadata_errors.is_empty() {
            stats.io_error |= crate::generator::io_error_flags::IOERR_GENERAL;
        }
        stats.metadata_errors = metadata_errors;
        stats.redo_count = redo_count;
        // upstream: main.c:883-885 - count the pre-flight-created destination
        // root (FLAG_DIR_CREATED -> ITEM_IS_NEW) as a created dir; oc mkdir's it
        // out-of-band so the dir loop treats it as existing. See the incremental
        // path for the full rationale.
        if self.dest_root == crate::receiver::dest_root::DestRoot::Created {
            self.record_created(protocol::flist::FileType::Directory.to_mode_bits());
        }
        // Fold the per-type created tally (dirs, symlinks, specials, and new
        // regular files) accumulated across the creation and transfer passes
        // into the returned stats so the client reconstructs the "Number of
        // created files" breakdown. upstream: receiver.c:999-1012.
        stats.created_stats = self.created_stats.get();
        // Rejoin the make-room deletions with the sweep's tally; upstream counts
        // both into the same `stats.deleted_*` globals (delete.c:350-365).
        stats.delete_stats = self.effective_del_stats();

        Ok(stats)
    }
}
