//! Transfer orchestration for the receiver role.
//!
//! Provides the `run`, `run_pipelined`, and `run_pipelined_incremental`
//! entry points plus the common `setup_transfer` initialization. The driving
//! loops live in their own submodules:
//!
//! - `pipelined` - decoupled two-phase pipeline used by `run_pipelined`.
//! - `pipelined_incremental` - same as `pipelined` plus incremental directory
//!   creation and failed-dir tracking.
//! - `setup` - common multiplex/filter/file-list setup.
//! - `phases` - protocol phase exchange and goodbye handshake.
//! - `candidates` - candidate-file selection for the pipelined paths.
//! - `pipeline` - the inner `run_pipeline_loop_decoupled` plus dry-run loop.
//! - `mode` - the single drive-mode decision both pipelined drivers share, plus
//!   the one implementation of every mode that moves no file data.

pub(in crate::receiver) mod candidate_feed;
mod candidates;
mod echo_attrs;
mod echo_pacing;
pub(in crate::receiver) mod mode;
mod phases;
mod pipeline;
mod pipelined;
mod pipelined_incremental;
mod replay;
mod setup;

pub(in crate::receiver) use pipeline::Settled;
pub(in crate::receiver) use setup::{dir_merge_config_from_wire, parse_wire_filters_for_receiver};

use std::io::{self, Read, Write};
use std::path::Path;

use logging::{debug_log, info_log};

use crate::disk_commit::{BackupConfig, BackupEnv, make_backup, make_backup_copy};
use crate::pipeline::receiver::DelayedUpdate;
use crate::receiver::ReceiverContext;
use crate::receiver::replay_error::ReplayStreamError;
use crate::receiver::stats::TransferStats;

impl ReceiverContext {
    /// Runs the receiver role to completion.
    ///
    /// Orchestrates the full receive operation: file list reception, signature
    /// generation, delta application, and metadata finalization.
    ///
    /// The incremental sub-list receiver is selected at RUNTIME on the negotiated
    /// `CF_INC_RECURSE`, not at build time: incremental recursion is a
    /// per-connection protocol property, so one binary must serve both a peer that
    /// negotiated it and one that did not. When INC_RECURSE is negotiated the
    /// transfer is driven by
    /// [`run_pipelined_incremental`](Self::run_pipelined_incremental), which itself
    /// chooses its lazy per-segment path via `should_stream_incremental` (a genuine
    /// multi-segment sub-list stream) or its batch body otherwise. A transfer that
    /// never negotiated INC_RECURSE keeps the plain
    /// [`run_pipelined`](Self::run_pipelined) receiver, byte-for-byte as before.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1002` - `recv_files()` main reception loop
    /// - `main.c:1288-1328` - `do_recv()` orchestration
    /// - `compat.c:765` - `inc_recurse` is read from the negotiated compat flags,
    ///   the same runtime signal gated on here.
    pub fn run<R: Read, W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        progress: Option<&mut dyn crate::TransferProgressCallback>,
    ) -> io::Result<TransferStats> {
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE));
        if inc_recurse {
            self.run_pipelined_incremental(
                reader,
                writer,
                crate::pipeline::PipelineConfig::default(),
                progress,
            )
        } else {
            self.run_pipelined(
                reader,
                writer,
                crate::pipeline::PipelineConfig::default(),
                progress,
            )
        }
    }

    /// Drives the receiver off a pre-recorded batch stream instead of a live
    /// peer, mirroring upstream's `--read-batch` receive.
    ///
    /// Upstream opens the batch file and hands its descriptor to the ordinary
    /// receiving client as `f_in`, pointing the generator's `f_out` at one end
    /// of a self-pipe whose read end is never drained (`main.c:670-686`). The
    /// receiver then reads the recorded file list and delta stream exactly as
    /// it would off a socket - `do_recv()` is unchanged - while its outbound
    /// requests and signatures fall into the dead-end pipe. Because the batch
    /// file was never framed, upstream also skips `io_start_multiplex_in()` for
    /// it (`main.c:1499-1506`, gated on `!read_batch`).
    ///
    /// This is the enabling mechanism for routing `--read-batch` through the
    /// real receiver rather than the native replay fork. It reproduces both
    /// halves of that model:
    ///
    /// - `batch_input` is wrapped as an undemultiplexed (`Plain`)
    ///   `ServerReader` `f_in`, and the
    ///   `local_replay` flag it sets keeps it Plain by
    ///   suppressing input-multiplex activation.
    /// - a [`DiscardSink`](crate::writer::DiscardSink) stands in for the
    ///   generator's consumer-less `f_out`, swallowing every request, signature
    ///   block, and `MSG_*` frame.
    ///
    /// The caller supplies a `ReceiverContext` already primed from the batch
    /// header - protocol, compat flags, and checksum seed are fed separately -
    /// so this method owns only the drive. It never touches the network path,
    /// which leaves `local_replay` at its `false` default and stays
    /// byte-identical.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:670-686` - `read_batch` sets `f_in = batch_fd` and points
    ///   `f_out` at a self-pipe with no live consumer.
    /// - `main.c:1499-1506` - the `!read_batch` gate that leaves the batch
    ///   `f_in` unmultiplexed.
    /// - `main.c:1527` - `do_recv(f_in, f_out, local_name)` drives the real
    ///   receiver over that batch `f_in`.
    pub fn run_local_replay<R: Read>(
        &mut self,
        batch_input: R,
        progress: Option<&mut dyn crate::TransferProgressCallback>,
    ) -> io::Result<TransferStats> {
        // upstream: main.c:1499 `!read_batch` keeps the batch f_in unmultiplexed.
        self.local_replay = true;
        // The sender-driven replay drive reports no per-file progress
        // (upstream's replay generator writes progress into a dead pipe);
        // the parameter is kept so the signature matches the other drivers.
        let _ = progress;
        let bytes_read = std::cell::Cell::new(0);
        let input = replay::ReplayInput {
            batch: batch_input,
            bytes_read: &bytes_read,
        };
        let reader = crate::reader::ServerReader::new_plain(input);
        let mut sink = crate::writer::DiscardSink::new();
        self.run_replay(reader, &mut sink).map_err(|error| {
            ReplayStreamError::wrap(
                error,
                self.replay_stage,
                self.protocol.as_u8(),
                bytes_read.get(),
            )
        })
    }

    /// True when this receiver is a *client* that was handed an empty file
    /// list, i.e. every requested source path failed to be listed (missing
    /// source, unreadable directory, everything filtered out).
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1523-1532` - `client_run()` gates the entire receive on
    ///   `if (flist && flist->used > 0)`. With no entries it takes the `else`
    ///   arm (`handle_stats(-1); output_summary();`) and returns without ever
    ///   calling `do_recv()`.
    /// - `main.c:1038-1044` - the peer sender bailed out at
    ///   `if (!flist || flist->used == 0) exit_cleanup(0)` (mirrored in
    ///   `generator::transfer::orchestrator`), so it never reads an ndx, never
    ///   writes its stats trailer, and never joins the goodbye handshake.
    ///
    /// Client-side only, exactly as upstream: `do_server_recv()` has no such
    /// gate and calls `do_recv()` unconditionally (`main.c:1329-1377`).
    pub(in crate::receiver) const fn is_empty_client_flist(&self, file_count: usize) -> bool {
        file_count == 0 && self.config.connection.client_mode
    }

    /// Ends a client receive that was handed an empty file list, without
    /// entering the transfer loop or the finalization exchange.
    ///
    /// Mirrors the `else` arm of `main.c:1529-1532`: no ndx is written, no
    /// stats trailer is read, and the goodbye handshake is skipped, because the
    /// peer sender already exited. Reading for any of them would block until
    /// the connection died, which is how this surfaced - the client reported
    /// `failed to fill whole buffer` (exit 12) instead of the summary.
    ///
    /// The returned stats carry every `io_error` bit the sender managed to
    /// deliver before it exited, from both wire encodings upstream uses:
    ///
    /// - the file-list end marker, when the peer negotiated a safe incremental
    ///   file list (`flist.c:2836-2845` -> `write_end_of_flist(f, 1)`), and
    /// - a `MSG_IO_ERROR` frame otherwise (`flist.c:2881-2883`), which arrives
    ///   interleaved with the list itself and has therefore already been folded
    ///   into the reader by the time the list ends - exactly how upstream's
    ///   global `io_error` picks it up before `client_run()` tests the list.
    ///
    /// `cleanup.c:236-237` turns `IOERR_GENERAL` into exit 23 (`RERR_PARTIAL`),
    /// while a genuinely empty-but-clean list still exits 0. Byte counters stay
    /// at whatever this process itself observed, matching `handle_stats(-1)`,
    /// which skips the wire read for `f < 0 && !am_sender` (`main.c:388-389`).
    pub(in crate::receiver) fn finish_empty_client_flist<R: Read, W: Write + ?Sized>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
    ) -> io::Result<TransferStats> {
        // upstream: exit_cleanup() -> io_flush(FULL_FLUSH); nothing more is
        // written to the peer after this point.
        writer.flush()?;

        self.pipeline
            .advance_to(crate::transfer_state::TransferPhase::Finalization)
            .map_err(crate::fsm_error)?;
        self.pipeline
            .advance_to(crate::transfer_state::TransferPhase::Complete)
            .map_err(crate::fsm_error)?;

        Ok(TransferStats {
            io_error: self.flist_reader_io_error() | self.flist_io_error | reader.take_io_error(),
            // upstream: log.c:586-587 - an empty list is exactly what a missing
            // source argument produces, and `flist.c:2759` leaves io_error clear
            // for it, so the MSG_ERROR_XFER frames read while draining the list
            // are the only evidence the run must exit 23.
            got_xfer_error: reader.xfer_error_count() > 0 || logging::xfer_error_reported(),
            ..TransferStats::default()
        })
    }

    /// Finalizes a completed transfer's delayed updates and hardlink followers,
    /// in the order upstream mandates.
    ///
    /// `handle_delayed_updates` runs first, renaming every `--delay-updates`
    /// leader out of the `.~tmp~` partial-dir to its final path; only then does
    /// `create_hardlinks` link followers to those leaders. Running the hardlink
    /// pass first would target a leader still staged under `.~tmp~` - `ENOENT`
    /// (a fatal transfer error) or a stale pre-existing inode with the wrong
    /// content.
    ///
    /// This is the single ordering site shared by both pipelined drivers
    /// (`run_pipelined` and `run_pipelined_incremental`) so they cannot drift
    /// apart.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:755-756` - `handle_delayed_updates()` at `phase == 2`.
    /// - `receiver.c:594-595` - only after the delayed rename does
    ///   `send_msg_success()` drive `finish_hard_link()` (`hlink.c:510`,
    ///   `generator.c:3131`) to link the leader's followers.
    pub(in crate::receiver) fn finalize_delayed_updates_and_hardlinks<W>(
        &mut self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
        all_delayed_updates: &[DelayedUpdate],
        writer: &mut W,
    ) -> io::Result<()>
    where
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    {
        if !all_delayed_updates.is_empty() {
            let backup_cfg = if self.config.flags.backup {
                Some(crate::disk_commit::BackupConfig {
                    dir_cache: std::sync::Arc::clone(&self.backup_dir_cache),
                    dest_dir: dest_dir.to_path_buf(),
                    backup_dir: self.config.backup_dir.clone(),
                    suffix: self.config.effective_backup_suffix().into(),
                })
            } else {
                None
            };
            // A delayed rename that fails (e.g. EACCES under a Landlock
            // sandbox without ACCESS_FS_REFER on kernels 5.13-5.18) sets
            // IOERR_GENERAL so the transfer exits 23 (RERR_PARTIAL) instead
            // of reporting success while the file was never updated.
            // The ladder reads the destination sandbox, the root it is anchored
            // on, and the metadata options applied to a `--backup-dir` parent
            // created on demand - the same three the disk-commit path supplies.
            // Upstream reaches them as file-scope globals that `make_backup()`
            // (backup.c:980) consults directly; [`BackupEnv`] is oc's explicit
            // spelling of that ambient state.
            let metadata_opts = self.build_metadata_options();
            let env = BackupEnv {
                #[cfg(unix)]
                sandbox,
                #[cfg(unix)]
                dest_dir: Some(dest_dir),
                metadata_opts: Some(&metadata_opts),
                fsync: self.config.write.fsync,
            };
            let sweep = handle_delayed_updates(
                all_delayed_updates,
                backup_cfg,
                env,
                self.config.partial_dir.as_deref(),
            );
            for (update, error) in &sweep.failed {
                // The file never reached its name, so nothing links to it.
                self.hardlink_verified
                    .borrow_mut()
                    .remove(update.file_index);
                // A diagnostic that cannot be delivered must not abort the
                // transfer; upstream's rwrite() ignores the write result too.
                let _ = self.emit_error_xfer_line(
                    writer,
                    self.delayed_rename_failure_line(dest_dir, update, error),
                );
            }
            self.flist_io_error |= sweep.io_error();
            // upstream: receiver.c:777-778 - the confirmation a staged file
            // withheld at commit time goes out only for the renames that landed.
            for &renamed in &sweep.renamed {
                self.note_hardlink_verified(renamed);
            }
            self.send_source_removals(writer, sweep.renamed)?;
        }

        #[cfg(unix)]
        self.create_hardlinks(dest_dir, sandbox, writer)?;
        #[cfg(not(unix))]
        self.create_hardlinks(dest_dir, writer)?;

        Ok(())
    }

    /// Renders upstream's failed delayed-rename line, or its line for a backup
    /// name that is both a directory and a suffixed backup.
    ///
    /// The destination goes through `full_fname()`; the staged name is printed
    /// as `partial_dir_fname()` returns it, relative to the destination root
    /// for the default `.~tmp~` and verbatim for an absolute `--partial-dir`.
    ///
    /// upstream: receiver.c:770-772 - `rsyserr(FERROR_XFER, errno, "rename
    /// failed for %s (from %s)", full_fname(fname), partialptr)`.
    fn delayed_rename_failure_line(
        &self,
        dest_dir: &Path,
        update: &DelayedUpdate,
        error: &io::Error,
    ) -> String {
        if let Some(line) = self.backup_collision_line(error) {
            return line;
        }
        let relative = |path: &Path| path.strip_prefix(dest_dir).unwrap_or(path).to_path_buf();
        format!(
            "rsync: [receiver] rename failed for {} (from {}): {}\n",
            self.full_fname(&relative(&update.final_path), Some(dest_dir)),
            fast_io::plain_path(&relative(&update.staging)).display(),
            logging::upstream_errno_text(error)
        )
    }

    /// Backs up an existing destination file before the commit overwrites it,
    /// routing through the shared [`make_backup`] tier so the local-replay
    /// (`run_replay`) commit reuses the one owner
    /// the pipelined/delayed-update commit already uses, instead of each holding
    /// its own copy of the backup-then-rename block.
    ///
    /// No-op unless `--backup` is active; [`make_backup`] itself no-ops when the
    /// destination file does not exist. On a successful backup emits upstream's
    /// `INFO_GTE(BACKUP, 1)` "backed up X to Y" line; the per-mechanism
    /// `--debug=BACKUP` traces are emitted inside [`make_backup`].
    ///
    /// # Upstream Reference
    ///
    /// - `backup.c:make_backup()` - the hardlink/rename/copy backup tier.
    /// - `generator.c:2762-2768` - `read_batch` with `make_backups > 0` still
    ///   resolves the backup name and preserves the pre-image before overwrite.
    pub(in crate::receiver) fn backup_existing_dest(
        &self,
        dest_dir: &Path,
        file_path: &Path,
        metadata_opts: &metadata::MetadataOptions,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<()> {
        if !self.config.flags.backup {
            return Ok(());
        }
        let (backup_config, env) = self.backup_target(
            dest_dir,
            metadata_opts,
            #[cfg(unix)]
            sandbox,
        );
        if let Some(notice) = make_backup(file_path, &backup_config, env)? {
            // upstream: backup.c:975-976 - INFO_GTE(BACKUP, 1) "backed up X to Y".
            info_log!(
                Backup,
                1,
                "backed up {} to {}",
                notice.original.display(),
                notice.backup.display()
            );
        }
        Ok(())
    }

    /// The backup naming and commit environment shared by both backup forms.
    fn backup_target<'a>(
        &self,
        dest_dir: &'a Path,
        metadata_opts: &'a metadata::MetadataOptions,
        #[cfg(unix)] sandbox: Option<&'a fast_io::DirSandbox>,
    ) -> (BackupConfig, BackupEnv<'a>) {
        let backup_config = BackupConfig {
            dir_cache: std::sync::Arc::clone(&self.backup_dir_cache),
            dest_dir: dest_dir.to_path_buf(),
            backup_dir: self.config.backup_dir.clone(),
            suffix: self.config.effective_backup_suffix().into(),
        };
        let env = BackupEnv {
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            dest_dir: Some(dest_dir),
            metadata_opts: Some(metadata_opts),
            fsync: self.config.write.fsync,
        };
        (backup_config, env)
    }

    /// Preserves the pre-image of an in-place destination by copying it to its
    /// backup name before the first write, so the destination inode itself is
    /// rewritten.
    ///
    /// upstream: generator.c:2763-2768 - with `--inplace` the backup is a
    /// copy (`make_backup(fname, True)`), not the rename the temp-file path
    /// uses; backup.c:975-976 prints "backed up X to Y" under INFO(BACKUP).
    pub(in crate::receiver) fn backup_existing_dest_by_copy(
        &self,
        dest_dir: &Path,
        file_path: &Path,
        metadata_opts: &metadata::MetadataOptions,
        #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<()> {
        if !self.config.flags.backup {
            return Ok(());
        }
        let (backup_config, env) = self.backup_target(
            dest_dir,
            metadata_opts,
            #[cfg(unix)]
            sandbox,
        );
        if let Some((_, notice)) = make_backup_copy(file_path, &backup_config, env)? {
            info_log!(
                Backup,
                1,
                "backed up {} to {}",
                notice.original.display(),
                notice.backup.display()
            );
        }
        Ok(())
    }

    /// True when the delete pass has work to do at the EARLY site, before the
    /// per-file transfer loop.
    ///
    /// Covers `--delete-before` and `--delete-during` (each an immediate sweep
    /// here) and `--delete-delay` (which *decides* its victim set here, deferring
    /// the unlink to the late site - upstream generator.c:2791-2805 calls
    /// `delete_in_dir()` during the walk, and `delete_during == 2` records the
    /// victim via `remember_delete()` rather than unlinking). `--delete-after`
    /// alone does nothing early. The phase dispatch in
    /// [`run_receiver_delete_pass`](Self::run_receiver_delete_pass) picks
    /// immediate-vs-collect per mode.
    ///
    /// upstream: generator.c:2762-2763 (`delete_before` -> `do_delete_pass()` up
    /// front), generator.c:3326-3338 (`delete_during` / `delete_during == 2`
    /// decide as each directory is entered during the loop).
    pub(in crate::receiver) fn delete_pass_is_early(&self) -> bool {
        self.config.flags.delete && !self.config.deletion.delete_after
    }

    /// True when the delete pass has work to do at the LATE site, after the
    /// per-file transfer loop.
    ///
    /// Covers `--delete-after` (an immediate sweep here, once every destination
    /// `.rsync-filter` merge file has landed so its protect rules apply) AND
    /// `--delete-delay` (which *executes* the victims it decided early). Both are
    /// the upstream `late_delete` modes (`delete_during == 2 || delete_after`).
    ///
    /// `--delete-delay`'s split is load-bearing: upstream decides during the walk
    /// (deferring only the unlink) so it DELETES a per-dir-merge-protected entry
    /// exactly as `--delete-during` does (verified vs upstream 3.4.4 over SSH),
    /// yet the unlink and `*deleting` output happen after the whole transfer -
    /// so a mid-transfer abort leaves the stale file in place.
    ///
    /// upstream: generator.c:2922-2924 - `do_delayed_deletions()` (delay) and
    /// `do_delete_pass()` (after) both run after `generate_files()` finishes.
    pub(in crate::receiver) fn delete_pass_is_late(&self) -> bool {
        self.config.flags.delete && self.config.deletion.late_delete
    }

    /// True when the delete passes may trust `file_list` as the complete
    /// keep-set: every announced file list has been received and no received
    /// segment has been reclaimed.
    ///
    /// Both delete phases build their keep-set from a whole `file_list` walk
    /// (`run_immediate_delete_pass` / `collect_delayed_deletions`). An entry
    /// that has not arrived yet - or whose heap data was freed by
    /// `reclaim_oldest_segment` - cannot protect its destination file, so a
    /// sweep over an incomplete list would classify still-pending files as
    /// extraneous and unlink them. Upstream never tests this at delete time;
    /// its call sites make it true by construction:
    ///
    /// - `compat.c:176-182` `set_allow_inc_recurse()` - `--delete-before` and
    ///   `--delete-after` on the receiving side disable INC_RECURSE outright,
    ///   so both `do_delete_pass()` sites (`generator.c:3290-3291` before the
    ///   walk, `generator.c:3451-3452` after it) only ever sweep against an
    ///   eagerly built, complete list.
    /// - `generator.c:3317-3338` - the per-directory `delete_in_dir()` under
    ///   INC_RECURSE runs exactly when `cur_flist` IS that directory's fully
    ///   received segment, and its keep-set probe is scoped to that segment
    ///   (`generator.c:408` `flist_find_ignore_dirness(cur_flist, fp)`).
    /// - `generator.c:3373-3382` + `generator.c:3449-3450` - the closing
    ///   `delete_in_dir(NULL, ..)` and `do_delayed_deletions()` run only after
    ///   the `do {..} while (cur_flist->next)` loop consumed every list; its
    ///   inner wait breaks on `cur_flist->next || flist_eof`
    ///   (`generator.c:3375`), so both sites are downstream of `flist_eof`
    ///   (`flist.c:118` - "all the file-lists are now known").
    ///
    /// The oc translation of that invariant: without INC_RECURSE the single
    /// list arrives whole and is complete by construction (`receive.rs` sets
    /// `flist_eof` right after the initial receive); with INC_RECURSE the
    /// terminating `NDX_FLIST_EOF` must have been read (`flist_eof`), and in
    /// both regimes no segment may have been reclaimed
    /// (`first_segment_idx == 0`) since reclaim frees the very names the
    /// keep-set is built from. The batch drivers satisfy it by materializing
    /// every segment first; the streaming INC_RECURSE driver never sweeps the
    /// whole list and deletes per segment instead (`delete_in_segment`).
    pub(in crate::receiver) fn delete_pass_flist_complete(&self) -> bool {
        let inc_recurse = crate::receiver::ndx_stream::FlistMarkerSink::inc_recurse(self);
        (!inc_recurse || self.flist_eof) && self.first_segment_idx == 0
    }

    /// Runs the destination delete pass for `phase` and folds its results into
    /// `stats`. Called once at the early site (before the per-file loop) and once
    /// at the late site (after it, before finalize); the mode decides what each
    /// phase actually does:
    ///
    /// | mode | early | late |
    /// |------|-------|------|
    /// | `--delete-before` / `--delete-during` | immediate sweep | - |
    /// | `--delete-after` | - | immediate sweep |
    /// | `--delete-delay` | remember victims | remove them |
    ///
    /// `--delete-delay` defers whatever else is set: a `--max-delete` cap or a
    /// `--one-file-system` boundary is applied as each remembered entry is
    /// removed (delete.c:307, delete.c:206), not while it is remembered.
    ///
    /// Under `--list-only` no phase does anything: listing never changes the
    /// destination.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:431-433` - `do_delete_pass()` returns under `list_only`
    /// - `generator.c:425` - `do_delete_pass()` tree sweep (before/after)
    /// - `generator.c:346` - `delete_in_dir()` per-directory candidate check
    /// - `generator.c:226` - `remember_delete()` records a delay victim
    /// - `generator.c:3443` - `do_delayed_deletions()` unlinks delay victims
    /// - `exclude.c:974` - `change_local_filter_dir()` reloads dest `.rsync-filter`
    pub(in crate::receiver) fn run_receiver_delete_pass<W>(
        &mut self,
        phase: DeletePassPhase,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
        stats: &mut TransferStats,
    ) -> io::Result<()>
    where
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    {
        // upstream: generator.c:431-433 do_delete_pass() returns at once under
        // list_only - a listing only prints the file list, and the one-operand
        // form lists into the current directory, which a sweep would empty.
        if self.config.flags.list_only {
            return Ok(());
        }

        // Every phase but the `--delete-delay` execution builds its keep-set
        // from the whole `file_list`, so sweeping before every segment has
        // landed - or after one was reclaimed - would delete files a later or
        // freed segment still lists. That is a driver bug, not a peer or
        // filesystem condition, so it aborts the transfer rather than risking
        // the unlink. The delay execution only replays victims decided earlier
        // (upstream generator.c:3449-3450 `do_delayed_deletions()` reads the
        // deldelay buffer, never the file list), so it needs no complete list.
        let scans_whole_list = phase == DeletePassPhase::Early || self.config.deletion.delete_after;
        if scans_whole_list && !self.delete_pass_flist_complete() {
            return Err(io::Error::other(format!(
                "whole-list delete pass over an incomplete file list \
                 (flist_eof={}, first_segment_idx={}) {}{}",
                self.flist_eof,
                self.first_segment_idx,
                crate::role_trailer::error_location!(),
                crate::role_trailer::receiver()
            )));
        }

        // The I/O-error guard withholds decisions, not replays: upstream tests
        // it in delete_in_dir() (generator.c:365-372), where a delay victim is
        // recorded, while do_delayed_deletions() (generator.c:317-339) unlinks
        // every record unconditionally.
        if scans_whole_list && self.io_error_blocks_deletion(stats.io_error, writer) {
            return Ok(());
        }

        // `--delete-delay` (`delete_during == 2`): late_delete without the
        // `delete_after` decision-deferral.
        let delay = self.config.deletion.late_delete && !self.config.deletion.delete_after;

        match phase {
            DeletePassPhase::Early => {
                if delay {
                    // upstream: generator.c:406 remember_delete() records each
                    // victim during the walk; the unlink is deferred.
                    let (victims, io_bits) = self.collect_delayed_deletions(
                        dest_dir,
                        #[cfg(unix)]
                        sandbox,
                        writer,
                    )?;
                    stats.io_error |= io_bits;
                    self.delayed_delete_victims = victims;
                } else {
                    self.run_immediate_delete_pass(
                        dest_dir,
                        #[cfg(unix)]
                        sandbox,
                        writer,
                        stats,
                    )?;
                }
            }
            DeletePassPhase::Late => {
                // upstream: generator.c:3449-3452 - the late sweep follows the
                // generate loop, so its deletion rows print after every name
                // and itemize row; release the deferred client rows first.
                self.flush_names_all()?;
                self.flush_itemize_rows(writer)?;
                if self.config.deletion.delete_after {
                    self.run_immediate_delete_pass(
                        dest_dir,
                        #[cfg(unix)]
                        sandbox,
                        writer,
                        stats,
                    )?;
                } else if delay {
                    // upstream: generator.c:3449-3450 do_delayed_deletions()
                    // unlinks the remembered victims after the whole transfer
                    // has completed.
                    let (delete_stats, io_bits) = if self.delete_pass_uses_serial_executor() {
                        self.execute_remembered_deletions(
                            dest_dir,
                            #[cfg(unix)]
                            sandbox,
                            writer,
                        )?
                    } else {
                        let victims = std::mem::take(&mut self.delayed_delete_victims);
                        let (delete_stats, io_bits, removed) = self.execute_delayed_deletions(
                            dest_dir,
                            #[cfg(unix)]
                            sandbox,
                            &victims,
                            writer,
                        )?;
                        self.record_daemon_log_deletions(removed);
                        (delete_stats, io_bits)
                    };
                    stats.io_error |= io_bits;
                    stats.delete_stats = delete_stats;
                    // Carry the per-type counters into the receiver context so the
                    // goodbye handshake can emit NDX_DEL_STATS to the peer sender.
                    // upstream: generator.c:3461-3464 - late write_del_stats().
                    self.pending_del_stats = delete_stats;
                }
            }
        }
        Ok(())
    }

    /// Runs the late delete site and the directory touch-up that follows it.
    ///
    /// Must run after the sender's final `NDX_DONE` has been read (see
    /// `finalize_transfer`): `sender_io_error` carries the sender's
    /// `MSG_IO_ERROR` bits, which it writes just before that `NDX_DONE`
    /// (sender.c:909-918) and which the receiver folds into `io_error`
    /// (io.c:1852-1859) before the generator's late sweep consults
    /// `delete_in_dir()`'s guard (generator.c:365-372).
    ///
    /// The sweep runs only after every file (including each destination
    /// `.rsync-filter` and any `--delay-updates` staged file) has landed, so
    /// per-directory merge protect rules apply at delete time
    /// (generator.c:3449-3452). `touch_up_dirs` follows so parent mtimes the
    /// deletions changed are re-applied (generator.c:3472-3474).
    pub(in crate::receiver) fn run_late_delete_and_touch_up<W>(
        &mut self,
        sender_io_error: i32,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
        stats: &mut TransferStats,
        failed_dirs: &crate::receiver::directory::FailedDirectories,
    ) -> io::Result<()>
    where
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    {
        stats.io_error |= sender_io_error;
        if self.delete_pass_is_late() {
            self.run_receiver_delete_pass(
                DeletePassPhase::Late,
                dest_dir,
                #[cfg(unix)]
                sandbox,
                writer,
                stats,
            )?;
        }
        self.settle_delete_limit(writer, stats);
        self.touch_up_dirs(
            dest_dir,
            #[cfg(unix)]
            sandbox.map(|held| &**held),
            writer,
            failed_dirs,
        );
        Ok(())
    }

    /// Reports the run's `--max-delete` refusals once and folds the outcome
    /// into `stats`.
    ///
    /// upstream: generator.c:3454-3459 - after the `--delete-after` sweep and
    /// before `touch_up_dirs()`, one warning carries every sweep's and every
    /// make-room's `skipped_deletes`.
    fn settle_delete_limit<W>(&self, writer: &mut W, stats: &mut TransferStats)
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        let skipped = self.skipped_deletes.get();
        stats.io_error |= self.finish_delete_limit(writer, skipped);
        stats.delete_limit_exceeded = skipped > 0;
    }

    /// True when a general I/O error withholds deletion, printing the notice
    /// the first time.
    ///
    /// upstream: generator.c:365-372 delete_in_dir() - if the sender hit a
    /// general I/O error while scanning the source, its file list may be
    /// incomplete, so deleting dest files that merely never got listed would
    /// lose data. Every later deletion is skipped and the notice printed once
    /// (the static `already_warned`), unless `--ignore-errors` was given.
    pub(in crate::receiver) fn io_error_blocks_deletion<W>(
        &self,
        io_error: i32,
        writer: &mut W,
    ) -> bool
    where
        W: crate::writer::MsgInfoSender + ?Sized,
    {
        use crate::generator::io_error_flags::IOERR_GENERAL;

        let io_error = io_error | self.delete_io_error.get();
        if io_error & IOERR_GENERAL == 0 || self.config.deletion.ignore_errors {
            return false;
        }
        if !self.io_error_delete_warning_emitted.replace(true) {
            // upstream: log.c:rwrite() - a server frames the FINFO notice
            // as MSG_INFO for the client; only a client prints it locally.
            // A level-0 event: no `--info` setting hides it, only `--quiet`.
            if self.config.connection.client_mode {
                info_log!(Misc, 0, "IO error encountered -- skipping file deletion");
            } else {
                let _ = writer.send_msg_info(b"IO error encountered -- skipping file deletion\n");
            }
        }
        true
    }

    /// True for the delete modes that delete per directory during the walk:
    /// `--delete-during` (plain `--delete` at protocol 30+) and
    /// `--delete-delay`. Upstream's `delete_during` (1 or 2).
    ///
    /// upstream: compat.c:177-182 keeps `--delete-before` / `--delete-after`
    /// off an INC_RECURSE receiver, so these are the only modes such a walk
    /// sees.
    fn deletes_during_walk(&self) -> bool {
        self.config.flags.delete
            && !self.config.deletion.delete_before
            && !self.config.deletion.delete_after
    }

    /// Deletes the extraneous entries of INC_RECURSE segment `segment_idx`'s
    /// parent directory, as that segment is about to be walked.
    ///
    /// The segment is the directory's complete sub-list, so the keep-set built
    /// from it alone classifies every destination entry exactly (see
    /// `DeleteScope::Dir`). `--delete-delay` records the victims for the late
    /// site instead of unlinking them.
    /// Deletions accumulate across segments into the `NDX_DEL_STATS` counters
    /// and one `--max-delete` budget; the driver settles the budget once, after
    /// the walk, through `finish_delete_limit`.
    ///
    /// `stats.io_error` must already hold the bits of the file lists up to this
    /// segment (`list_io_error_at`) and every `MSG_IO_ERROR` bit read so far,
    /// as upstream's global does when `delete_in_dir()` tests it.
    ///
    /// The gates run in upstream's order: the mode (`delete_during`,
    /// `!list_only`), a parent directory that exists (`FLAG_MISSING_DIR`), the
    /// parent's `FLAG_CONTENT_DIR`, then inside `delete_in_dir()` the keepalive
    /// poke and the `IOERR_GENERAL` guard.
    ///
    /// # Errors
    ///
    /// Fails without deleting anything when `segment_idx` is not a resident,
    /// received segment: its names were never read or were already reclaimed,
    /// so no keep-set can be built.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3317-3335` - `delete_in_dir()` for `cur_flist`'s parent.
    /// - `generator.c:346-417` - `delete_in_dir()`.
    pub(in crate::receiver) fn delete_in_segment<W>(
        &mut self,
        segment_idx: usize,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        failed_dirs: &crate::receiver::directory::FailedDirectories,
        writer: &mut W,
        stats: &mut TransferStats,
    ) -> io::Result<()>
    where
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    {
        use crate::receiver::directory::deletion::DeleteScope;
        use crate::receiver::file_list::DirSlot;

        // upstream: generator.c:3328 `delete_during && dry_run < 2 && !list_only`.
        if !self.deletes_during_walk() || self.config.flags.list_only {
            return Ok(());
        }
        if segment_idx < self.first_segment_idx || segment_idx >= self.ndx_segments.len() {
            return Err(io::Error::other(format!(
                "per-directory delete for segment {segment_idx} outside the resident \
                 segments {}..{} {}{}",
                self.first_segment_idx,
                self.ndx_segments.len(),
                crate::role_trailer::error_location!(),
                crate::role_trailer::receiver()
            )));
        }
        // upstream: generator.c:3317-3318 - only a list with a parent.
        let Some(dir_ndx) = self.segment_parent_dir_ndx[segment_idx] else {
            return Ok(());
        };
        let Some(DirSlot::Active {
            name,
            content_dir,
            top_dir,
        }) = self.dir_flist.resolve(dir_ndx)
        else {
            return Ok(());
        };
        let (content_dir, top_dir) = (*content_dir, *top_dir);
        let dir = crate::receiver::file_list::strip_leading_slashes(name).to_path_buf();
        // upstream: generator.c:3328 `!(fp->flags & FLAG_MISSING_DIR)` - the
        // parent could not be created, so there is nothing to scan.
        if failed_dirs.failed_ancestor(&dir).is_some() {
            return Ok(());
        }
        // upstream: generator.c:3329-3337 - a non-content parent only gets
        // change_local_filter_dir(); the scan reloads merge files per directory.
        if !content_dir {
            return Ok(());
        }
        // upstream: generator.c:362-363 - the keepalive precedes the io_error test.
        writer.maybe_send_keepalive_once_written()?;
        if self.io_error_blocks_deletion(stats.io_error, writer) {
            return Ok(());
        }

        let scope = DeleteScope::Dir {
            dir: &dir,
            top_dir,
            range: self.ndx_segments[segment_idx].0..self.segment_end(segment_idx),
        };
        let collect_only = self.config.deletion.late_delete;
        let budget_used = u64::from(self.effective_del_stats().total());
        let (delete_stats, skipped, io_bits, victims) = self.run_delete_scan(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
            collect_only,
            &scope,
            budget_used,
        )?;
        stats.io_error |= io_bits;
        if collect_only {
            // upstream: generator.c:413-414 remember_delete() for --delete-delay.
            self.delayed_delete_victims.extend(victims);
        }
        // upstream: delete.c:350-365 - one global stats.deleted_* tally feeds
        // the single NDX_DEL_STATS frame (main.c:250-262).
        self.pending_del_stats.merge(&delete_stats);
        self.add_skipped_deletes(skipped);
        Ok(())
    }

    /// Immediate delete sweep: scan, unlink, emit, and fold the stats into
    /// `stats`. Used by `--delete-before` / `--delete-during` / `--delete-after`.
    fn run_immediate_delete_pass<W>(
        &mut self,
        dest_dir: &Path,
        #[cfg(unix)] sandbox: Option<&std::sync::Arc<fast_io::DirSandbox>>,
        writer: &mut W,
        stats: &mut TransferStats,
    ) -> io::Result<()>
    where
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    {
        let (delete_stats, io_bits) = self.delete_extraneous_files(
            dest_dir,
            #[cfg(unix)]
            sandbox,
            writer,
        )?;
        stats.io_error |= io_bits;
        stats.delete_stats = delete_stats;
        // Carry the per-type counters into the receiver context so the goodbye
        // handshake can emit NDX_DEL_STATS to the peer sender.
        // upstream: generator.c:2889-2894 - write_del_stats() emission.
        self.pending_del_stats = delete_stats;
        Ok(())
    }
}

/// Which side of the per-file transfer loop a
/// [`run_receiver_delete_pass`](ReceiverContext::run_receiver_delete_pass) call
/// sits on. The mode decides what work each phase performs (see that method).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::receiver) enum DeletePassPhase {
    /// Before the per-file transfer loop (upstream `do_delete_pass()` /
    /// `delete_in_dir()` during the walk).
    Early,
    /// After the per-file transfer loop (upstream `do_delayed_deletions()` /
    /// late `do_delete_pass()`).
    Late,
}

/// Renames a delayed-sweep file, through the ownership walk where one exists.
///
/// Unix issues `renameat` for the same reason [`sweep_create_dir_all`] issues
/// `mkdirat`: the worker's seccomp allowlist omits the legacy `rename(2)` that
/// glibc's `rename()` lowers to on x86_64.
#[cfg(unix)]
fn sweep_rename(old_path: &Path, new_path: &Path) -> io::Result<()> {
    fast_io::operator_rename_confined(old_path, new_path, true)
}

#[cfg(not(unix))]
fn sweep_rename(old_path: &Path, new_path: &Path) -> io::Result<()> {
    std::fs::rename(old_path, new_path)
}

/// Renames all delayed-update files from their staging paths to their final
/// destinations, removing each emptied staging directory as it goes.
///
/// Mirrors upstream `receiver.c:749-780 handle_delayed_updates()` which
/// iterates `delayed_bits`, renames each file from its `partial_dir_fname()`
/// path to the final destination, and calls `handle_partial_dir(PDIR_DELETE)`.
///
/// `partial_dir` is the configured `--partial-dir` and decides whether that
/// last step does anything at all: upstream skips the rmdir entirely for an
/// absolute value. [`engine::remove_partial_dir`] owns the rule.
///
/// When `backup_config` is `Some`, backs up the existing destination file
/// before the rename (upstream: `receiver.c:581 make_backup(fname, False)`).
///
/// A failure does not abort the sweep - remaining files are still renamed -
/// but the two failure kinds part company, exactly as upstream's do:
///
/// - A failed BACKUP skips the staged rename for that file
///   (`receiver.c:755` - `if (make_backups > 0 && !make_backup(fname, False))
///   continue;`). Renaming anyway would overwrite the very pre-image the
///   backup was meant to preserve, leaving no copy of it anywhere. The
///   diagnostic `make_backup()` prints is `FERROR`, which carries no
///   exit-code bit (log.c:605-610), so the run's status is unchanged -
///   measured against rsync 3.5.1.
/// - A failed RENAME is `rsyserr(FERROR_XFER, ...)` (`receiver.c:770-773`),
///   which sets `got_xfer_error` and forces exit 23 (`RERR_PARTIAL`). The
///   failure is returned in [`DelayedSweep::failed`] for the caller to report
///   to the peer, and [`DelayedSweep::io_error`] carries the bit
///   (log.c:585-591, cleanup.c:229-237, main.c:1842-1843).
///
/// The rename half matters on Linux kernels 5.13-5.18: those have Landlock but
/// lack `LANDLOCK_ACCESS_FS_REFER` (added in 5.19), so the cross-directory
/// rename out of the `.~tmp~` staging dir is denied with `EACCES` under a
/// sandbox. Without the reported failure the file would silently not be
/// updated while the process still exited 0 - silent data loss.
///
/// Only a file whose rename landed is listed in [`DelayedSweep::renamed`]:
/// that is the `MSG_SUCCESS` upstream sends from inside the loop
/// (`receiver.c:777-778`), and withholding it for a skipped or failed entry is
/// what keeps `--remove-source-files` from unlinking the only copy.
pub(in crate::receiver) fn handle_delayed_updates(
    delayed: &[DelayedUpdate],
    backup_config: Option<crate::disk_commit::BackupConfig>,
    env: BackupEnv<'_>,
    partial_dir: Option<&Path>,
) -> DelayedSweep {
    // Mirrors upstream's got_xfer_error: a failed rename here is a transfer
    // error that must yield exit 23 (RERR_PARTIAL), not a silent 0. A failed
    // backup is upstream's FERROR-only path and contributes no bit.
    let mut sweep = DelayedSweep::default();

    for update in delayed {
        let (staging_path, final_path) = (&update.staging, &update.final_path);
        // upstream: receiver.c:755 - `if (make_backups > 0 && !make_backup(fname,
        // False)) continue;`. This is the SAME `make_backup(fname, False)` that
        // `finish_transfer()` calls (rsync.c:766), so the sweep is a second
        // CALLER of the ladder, never a second implementation of it. Routing it
        // here inherits every tier upstream has: the hard-link tier
        // (backup.c:492-499), the confined rename, and the cross-device
        // `copy_file()` fallback (backup.c:957 `make_backup: COPY`).
        //
        // A rename-only backup here fails on exactly the shape the copy tier
        // exists for - a `--backup-dir` on another filesystem. The `EXDEV`
        // aborts the backup, the upstream skip below leaves the staged file in
        // the partial dir, and the run still exits 0: the destination silently
        // keeps its pre-transfer contents. Measured against rsync 3.5.0 over a
        // daemon push with the backup dir on a separate mount.
        if let Some(ref bc) = backup_config {
            // upstream: backup.c:807 - `x_lstat(fname, ...) < 0` returns 3
            // ("nothing to keep"), which is truthy, so an absent destination is
            // a success that still renames. `make_backup` mirrors that as
            // `Ok(None)`.
            match make_backup(final_path, bc, env) {
                Ok(Some(notice)) => {
                    // upstream: backup.c:975-976 - INFO_GTE(BACKUP, 1)
                    // `rprintf(FINFO, "backed up %s to %s\n", fname, buf)` on the
                    // `success:` label, whichever mechanism ran. The ladder
                    // already emitted the matching DEBUG_GTE(BACKUP, 1)
                    // HLINK/RENAME/COPY trace for the tier it actually took;
                    // the sweep must not name a mechanism of its own.
                    info_log!(
                        Backup,
                        1,
                        "backed up {} to {}",
                        notice.original.display(),
                        notice.backup.display()
                    );
                }
                Ok(None) => {}
                // upstream: rsync 3.5.3 backup.c backup_suffix_collision() is
                // FERROR_XFER, so this skipped file does lift the exit code.
                Err(e)
                    if matches!(
                        crate::temp_guard::commit_op_failure(&e),
                        Some((crate::temp_guard::CommitOp::BackupCollision, _))
                    ) =>
                {
                    sweep.failed.push((update.clone(), e));
                    continue;
                }
                Err(e) => {
                    // upstream: receiver.c:755 - `!make_backup(...)` skips
                    // straight to the next delayed entry. The staged file stays
                    // in the partial dir and the destination keeps its
                    // pre-transfer contents, so the pre-image the backup could
                    // not preserve is not destroyed instead.
                    //
                    // No io_error bit: make_backup() reports through FERROR,
                    // which log.c:605-610 routes to stderr without setting
                    // got_xfer_error, so upstream still exits 0 here.
                    eprintln!(
                        "rsync: backup failed for {}: {}",
                        fast_io::plain_path(final_path).display(),
                        logging::upstream_errno_text(&e)
                    );
                    continue;
                }
            }
        }

        // upstream: receiver.c:583-585 - DEBUG_GTE(RECV, 1) rename notice
        debug_log!(
            Recv,
            1,
            "renaming {} to {}",
            fast_io::plain_path(staging_path).display(),
            fast_io::plain_path(final_path).display()
        );

        // upstream: receiver.c:589 - do_rename(partialptr, fname)
        if let Err(e) = sweep_rename(staging_path, final_path) {
            // upstream: rsyserr(FERROR_XFER, ...) sets got_xfer_error ->
            // RERR_PARTIAL (exit 23). On kernels 5.13-5.18 the Landlock
            // sandbox lacks ACCESS_FS_REFER, so this cross-dir rename is
            // denied with EACCES; the caller reports it so the file's absence
            // is visible via a non-zero exit rather than silently skipped.
            sweep.failed.push((update.clone(), e));
            continue;
        }

        // upstream: receiver.c:777-778 - send_msg_success(fname, ndx), on the
        // rename's success branch only.
        sweep.renamed.push(update.file_index);

        // upstream: receiver.c:779 - handle_partial_dir(partialptr, PDIR_DELETE)
        // fires per file on the rename's success branch rather than as a
        // deferred sweep over the distinct parents. That ordering is what makes
        // the unchecked rmdir correct when two entries stage in one directory:
        // the first call fails harmlessly on the still-occupied directory and
        // the second succeeds.
        #[cfg(unix)]
        crate::robust_rename::remove_partial_dir(env.commit_anchor(), partial_dir, staging_path);
        #[cfg(not(unix))]
        engine::remove_partial_dir(partial_dir, staging_path);
    }

    sweep
}

/// Outcome of a [`handle_delayed_updates`] sweep.
#[derive(Debug, Default)]
pub(in crate::receiver) struct DelayedSweep {
    /// Flat file indices whose staged file reached its final path, in sweep
    /// order: the `MSG_SUCCESS` confirmations owed to the sender.
    pub(in crate::receiver) renamed: Vec<usize>,
    /// Entries whose final rename failed or whose backup name was refused,
    /// with the error, for the caller to report; each one stays in its partial
    /// dir.
    pub(in crate::receiver) failed: Vec<(DelayedUpdate, io::Error)>,
}

impl DelayedSweep {
    /// `IOERR_GENERAL` when any entry failed, else 0.
    pub(in crate::receiver) fn io_error(&self) -> i32 {
        if self.failed.is_empty() {
            0
        } else {
            crate::generator::io_error_flags::IOERR_GENERAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;

    use protocol::ProtocolVersion;
    use protocol::flist::FileListWriter;

    use crate::config::ServerConfig;
    use crate::handshake::HandshakeResult;
    use crate::role::ServerRole;

    /// A staged entry for sweep tests that never inspect the confirmation index.
    fn staged_update(staging: PathBuf, final_path: PathBuf) -> DelayedUpdate {
        DelayedUpdate {
            staging,
            final_path,
            file_index: 0,
        }
    }

    /// Builds a protocol-32 client-mode receiver context, the shape a
    /// `--read-batch` client presents to `run_local_replay`.
    fn replay_client_ctx() -> ReceiverContext {
        let handshake = HandshakeResult {
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(32u8).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![std::ffi::OsString::from(".")],
            ..Default::default()
        };
        // upstream: the batch is applied by the receiving *client*, so the
        // empty-list short-circuit (main.c:1529-1532) is reachable.
        config.connection.client_mode = true;
        ReceiverContext::new_for_test(&handshake, config)
    }

    /// `run_local_replay` drives the real receiver to completion off a plain,
    /// pre-recorded (Cursor) `f_in` paired with the discard sink - no live peer,
    /// no multiplex framing - mirroring upstream's `do_recv()` over `batch_fd`.
    ///
    /// WHY: this is the whole point of approach A. A recorded batch is a
    /// one-way stream with nothing to answer the generator's requests; feeding
    /// it as a Plain `ServerReader` and swallowing the outbound frames in a
    /// [`DiscardSink`](crate::writer::DiscardSink) must let the ordinary
    /// receiver run to a clean finish. A trivial empty file list exercises the
    /// full setup path (Plain f_in, no filter read, flist decode) and returns
    /// through `finish_empty_client_flist` without touching the disk or the
    /// wire - so a green result proves the input mode is wired, not that a
    /// stub returned early.
    #[test]
    fn run_local_replay_drives_empty_recorded_stream_to_completion() {
        let mut ctx = replay_client_ctx();

        // A recorded stream that carries only an (empty) file list - the
        // minimal complete batch body an upstream `--write-batch` of nothing
        // would produce.
        let mut recorded = Vec::new();
        let writer = FileListWriter::new(ctx.protocol());
        writer.write_end(&mut recorded, None).unwrap();

        let stats = ctx
            .run_local_replay(Cursor::new(recorded), None)
            .expect("empty recorded batch must replay to completion");

        assert_eq!(
            stats.files_listed, 0,
            "an empty recorded file list yields no listed files"
        );
        assert_eq!(
            stats.files_transferred, 0,
            "no delta data is applied for an empty recorded batch"
        );
        // The mechanism must have kept the batch f_in unmultiplexed the whole
        // way through (upstream main.c:1499 `!read_batch`).
        assert!(!ctx.should_activate_input_multiplex());
    }

    /// The `local_replay` flag suppresses input-multiplex activation even at a
    /// protocol that would otherwise demux, and leaves the network default
    /// untouched.
    ///
    /// WHY: upstream gates every `io_start_multiplex_in(f_in)` on `!read_batch`
    /// (main.c:1499-1506) because the batch file was never framed. Without the
    /// gate the receiver would try to demux raw batch bytes as `MSG_DATA`
    /// frames and desync immediately.
    #[test]
    fn local_replay_flag_keeps_f_in_plain_at_protocol_32() {
        let mut ctx = replay_client_ctx();
        // Default (network) path: proto-32 client activates multiplex.
        assert!(ctx.should_activate_input_multiplex());
        ctx.local_replay = true;
        assert!(
            !ctx.should_activate_input_multiplex(),
            "a recorded batch f_in must stay Plain (upstream !read_batch)"
        );
    }

    /// Builds a client-mode receiver `ServerConfig` at `proto`, the shape a
    /// `--read-batch` client hands to [`ReceiverContext::for_batch_replay`].
    fn replay_config(proto: u8) -> ServerConfig {
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: ProtocolVersion::try_from(proto).unwrap(),
            flag_string: "-logDtpre.".to_owned(),
            args: vec![std::ffi::OsString::from(".")],
            ..Default::default()
        };
        config.connection.client_mode = true;
        config
    }

    /// [`for_batch_replay`](ReceiverContext::for_batch_replay) pins the
    /// receiver's negotiated state from the batch header's protocol, checksum
    /// seed, and compat varint - not from a live handshake.
    ///
    /// WHY: this is the A2 seam. Upstream's `--read-batch` skips negotiation and
    /// reads the recorded protocol/compat/seed back from the batch fd
    /// (`compat.c` `setup_protocol()` under `read_batch`; the values
    /// `io.c:2694-2697` teed at capture). The replay receiver must run against
    /// the SAME protocol/seed/compat the batch was recorded under or its
    /// file-list decode and basis checksums desync. The header is round-tripped
    /// through the batch reader's own [`BatchHeader::read_from`] so the parse is
    /// the single source of truth, then asserted on the built context: the seed
    /// lands in the field every basis/signature site reads
    /// (context.rs `build_flist_reader`), the
    /// protocol is pinned, and each compat bit is applied.
    #[test]
    fn for_batch_replay_pins_protocol_seed_and_compat_from_header() {
        use engine::batch::BatchHeader;
        use protocol::CompatibilityFlags;

        // A proto-32 batch recorded with two compat bits and a distinctive seed.
        let bits =
            CompatibilityFlags::INC_RECURSE.bits() | CompatibilityFlags::SYMLINK_TIMES.bits();
        let seed = 0x0BAD_F00D_u32 as i32;
        let mut written = BatchHeader::new(32, seed);
        written.compat_flags = Some(bits as i32);

        // Recorded, then parsed by the batch reader (the one source of truth).
        let mut recorded = Vec::new();
        written.write_to(&mut recorded).unwrap();
        let header = BatchHeader::read_from(&mut Cursor::new(recorded)).unwrap();

        let ctx = ReceiverContext::for_batch_replay(&header, replay_config(32))
            .expect("a supported batch header must build a replay context");

        assert_eq!(
            ctx.protocol(),
            ProtocolVersion::try_from(32u8).unwrap(),
            "the header's protocol version must pin the receiver's protocol"
        );
        assert_eq!(
            ctx.checksum_seed, seed,
            "the header's checksum seed must seed the receiver's basis checksums"
        );
        let compat = ctx
            .compat_flags()
            .expect("proto >= 30 records a compat varint");
        assert!(
            compat.contains(CompatibilityFlags::INC_RECURSE)
                && compat.contains(CompatibilityFlags::SYMLINK_TIMES),
            "every recorded compat bit must be applied to the replay receiver"
        );
    }

    /// A batch recorded below protocol 30 carries no compat varint, so the
    /// replay receiver's compat state is absent - never a phantom zero.
    ///
    /// WHY: upstream writes the compat varint only for protocol >= 30
    /// (`io.c:2695-2696`), and [`BatchHeader::read_from`] mirrors that by
    /// reading it only then. `for_batch_replay` must carry that `None` through
    /// (leaving `compat_flags()` `None`, exactly as a legacy live negotiation
    /// would) while still pinning the recorded protocol and seed.
    #[test]
    fn for_batch_replay_below_protocol_30_has_no_compat() {
        use engine::batch::BatchHeader;

        let seed = 0x0051_5EED_i32;
        let written = BatchHeader::new(29, seed);
        assert!(
            written.compat_flags.is_none(),
            "a proto-29 header records no compat varint"
        );

        let mut recorded = Vec::new();
        written.write_to(&mut recorded).unwrap();
        let header = BatchHeader::read_from(&mut Cursor::new(recorded)).unwrap();

        let ctx = ReceiverContext::for_batch_replay(&header, replay_config(29))
            .expect("a proto-29 batch header must build a replay context");

        assert_eq!(ctx.protocol(), ProtocolVersion::try_from(29u8).unwrap());
        assert_eq!(ctx.checksum_seed, seed);
        assert!(
            ctx.compat_flags().is_none(),
            "no compat varint below proto 30 must leave compat state absent"
        );
    }

    /// A context built by `for_batch_replay` drives the real receiver to a clean
    /// finish off the recorded stream, proving the header-seeded protocol
    /// actually feeds a live receive - not just the accessors.
    ///
    /// WHY: A2 is only wired if the seeded state survives all the way through a
    /// real drive. The header is parsed off the front of the recorded stream and
    /// the remaining bytes (an empty file list, the minimal complete batch body)
    /// stream straight into [`run_local_replay`](ReceiverContext::run_local_replay)
    /// as `f_in` - exactly the A3 shape, one parse feeding both the setup and the
    /// drive. A green empty-list finish through `finish_empty_client_flist`
    /// confirms the pinned protocol decoded the recorded flist, unmultiplexed.
    #[test]
    fn for_batch_replay_drives_recorded_stream_to_completion() {
        use engine::batch::BatchHeader;

        let seed = 0x1234_5678_i32;
        let written = BatchHeader::new(32, seed);

        // Header followed by an empty recorded file list, in one stream.
        let mut recorded = Vec::new();
        written.write_to(&mut recorded).unwrap();
        FileListWriter::new(ProtocolVersion::try_from(32u8).unwrap())
            .write_end(&mut recorded, None)
            .unwrap();

        // The batch reader consumes the header; the same cursor then feeds the
        // flist body to the receiver.
        let mut cursor = Cursor::new(recorded);
        let header = BatchHeader::read_from(&mut cursor).unwrap();
        let mut ctx = ReceiverContext::for_batch_replay(&header, replay_config(32))
            .expect("a supported batch header must build a replay context");

        assert_eq!(ctx.checksum_seed, seed, "the seed must be pinned pre-drive");

        let stats = ctx
            .run_local_replay(cursor, None)
            .expect("the header-seeded receiver must replay to completion");

        assert_eq!(stats.files_listed, 0);
        assert_eq!(stats.files_transferred, 0);
        assert_eq!(
            ctx.protocol(),
            ProtocolVersion::try_from(32u8).unwrap(),
            "the pinned protocol must survive the drive"
        );
        assert!(
            !ctx.should_activate_input_multiplex(),
            "a header-seeded batch f_in must stay Plain (upstream !read_batch)"
        );
    }

    /// The recorded stream, not the local generator's plan, decides what is
    /// transferred: a batch whose delta stream carries no update for a file
    /// the replaying destination lacks must replay to a clean no-op finish.
    ///
    /// WHY: upstream's `--read-batch` receiver obeys the stream
    /// (`receiver.c:895-952` reads each recorded row; the replaying
    /// generator's own requests fall into a dead-end pipe, `main.c:674-686`).
    /// The record-time generator saw an up-to-date destination and requested
    /// nothing, so the batch body is just the phase `NDX_DONE`s, the stats
    /// trailer, and the goodbye. A lockstep request/echo drive would plan a
    /// request for the missing file and then die reading `NDX_DONE` with the
    /// request outstanding - which is exactly how re-routing this through the
    /// network pipeline fails. This is the dispatch-shape pin for the
    /// sender-driven replay loop.
    #[test]
    fn run_local_replay_obeys_recorded_stream_not_local_plan() {
        use protocol::codec::{ProtocolCodec, create_protocol_codec};
        use protocol::flist::FileEntry;

        let dest = test_support::create_tempdir();
        let proto = ProtocolVersion::try_from(32u8).unwrap();

        let handshake = HandshakeResult {
            protocol: proto,
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: proto,
            flag_string: "-logDtpre.".to_owned(),
            args: vec![dest.path().as_os_str().to_owned()],
            ..Default::default()
        };
        config.connection.client_mode = true;
        let mut ctx = ReceiverContext::new_for_test(&handshake, config);

        // Recorded body: a one-file flist, then no transfer rows at all -
        // three phase NDX_DONEs (receiver.c:872 max_phase = 2), the sender's
        // five varlong30 stats (main.c:384-395), and the goodbye NDX_DONE.
        let mut recorded = Vec::new();
        let mut flist_writer = FileListWriter::new(proto);
        let entry = FileEntry::new_file("absent.txt".into(), 42, 0o644);
        flist_writer.write_entry(&mut recorded, &entry).unwrap();
        flist_writer.write_end(&mut recorded, None).unwrap();
        recorded.extend_from_slice(&[0x00, 0x00, 0x00]);
        let stats_codec = create_protocol_codec(proto.as_u8());
        for _ in 0..5 {
            stats_codec.write_stat(&mut recorded, 0).unwrap();
        }
        recorded.push(0x00);

        let stats = ctx
            .run_local_replay(Cursor::new(recorded), None)
            .expect("a recorded no-op batch must replay to completion");

        assert_eq!(stats.files_listed, 1, "the recorded flist has one entry");
        assert_eq!(
            stats.files_transferred, 0,
            "no recorded transfer row means no file is materialised"
        );
        assert!(
            !dest.path().join("absent.txt").exists(),
            "the replay must not invent an update the batch does not carry"
        );
    }

    /// An INC_RECURSE recording carries one `NDX_DONE` per flist segment
    /// ahead of the phase markers; the replay must consume the segment echoes
    /// without advancing the phase, or the stats trailer is read misaligned.
    ///
    /// WHY: this is how `--read-batch` of an upstream multi-directory batch
    /// regressed. The recording sender echoes an `NDX_DONE` for every
    /// remaining flist segment (`sender.c:260-268`) before its phase-end
    /// markers, and upstream's receiver consumes each by freeing
    /// `first_flist` and continuing WITHOUT a phase advance
    /// (`receiver.c:730-750`). A replay loop that counts every `NDX_DONE` as
    /// a phase transition leaves the loop early, decodes the segment echoes
    /// as the head of the stats trailer, and dies with an unexpected EOF
    /// ("failed to fill whole buffer") on the trailer's final varlong. Two
    /// segments make the smallest discriminating stream: one echo plus three
    /// phase markers. Distinct stat values prove the trailer was read at the
    /// right offset, not merely without error.
    #[test]
    fn run_local_replay_consumes_inc_recurse_segment_done_echoes() {
        use protocol::CompatibilityFlags;
        use protocol::codec::{
            NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec, ProtocolCodec, create_ndx_codec,
            create_protocol_codec,
        };
        use protocol::flist::FileEntry;

        use crate::receiver::file_list::DirFlist;

        let dest = test_support::create_tempdir();
        let proto = ProtocolVersion::try_from(32u8).unwrap();

        let handshake = HandshakeResult {
            protocol: proto,
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: Some(CompatibilityFlags::INC_RECURSE),
            checksum_seed: 0,
        };
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: proto,
            flag_string: "-logDtpre.".to_owned(),
            args: vec![dest.path().as_os_str().to_owned()],
            ..Default::default()
        };
        config.connection.client_mode = true;
        let mut ctx = ReceiverContext::new_for_test(&handshake, config);
        // Stand in for an initial flist that carried the segment's parent
        // directory, so the sub-list's dir_ndx 0 passes the fail-closed
        // range check (flist.c:3252-3255).
        ctx.dir_flist = DirFlist::with_active(["sub"]);

        // Recorded body: initial flist (one file), one sub-list segment
        // (NDX_FLIST_OFFSET header + entry + end), the NDX_FLIST_EOF
        // terminator, then the trailer exactly as a two-segment upstream
        // recording lays it out: FOUR NDX_DONEs (one segment-free echo +
        // three phase markers), five varlong30 stats, and the goodbye byte
        // that upstream leaves unread.
        let mut recorded = Vec::new();
        let mut flist_writer = FileListWriter::new(proto);
        let entry = FileEntry::new_file("top.txt".into(), 42, 0o644);
        flist_writer.write_entry(&mut recorded, &entry).unwrap();
        flist_writer.write_end(&mut recorded, None).unwrap();

        let mut seg_codec = create_ndx_codec(proto.as_u8());
        seg_codec
            .write_ndx(&mut recorded, NDX_FLIST_OFFSET)
            .unwrap();
        let mut seg_writer = FileListWriter::new(proto);
        let mut sub_entry = FileEntry::new_file("sub/inner.txt".into(), 8, 0o644);
        sub_entry.set_mtime(1_700_000_000, 0);
        seg_writer.write_entry(&mut recorded, &sub_entry).unwrap();
        seg_writer.write_end(&mut recorded, None).unwrap();
        seg_codec.write_ndx(&mut recorded, NDX_FLIST_EOF).unwrap();

        recorded.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        let stats_codec = create_protocol_codec(proto.as_u8());
        for value in [11, 22, 33, 44, 55] {
            stats_codec.write_stat(&mut recorded, value).unwrap();
        }
        recorded.push(0x00);

        let stats = ctx
            .run_local_replay(Cursor::new(recorded), None)
            .expect("segment-echo NDX_DONEs must not exhaust the phase count");

        assert_eq!(
            ctx.file_list().len(),
            2,
            "the sub-list segment must be materialized alongside the initial entry"
        );
        assert_eq!(stats.files_transferred, 0, "no transfer rows are recorded");
        let sender = ctx
            .sender_stats()
            .expect("a client replay reads the recorded stats trailer");
        assert_eq!(
            (sender.total_read, sender.total_written, sender.total_size),
            (11, 22, 33),
            "the stats trailer must be decoded at its recorded offset"
        );
        assert_eq!(sender.flist_buildtime_ms, Some(44));
        assert_eq!(sender.flist_xfertime_ms, Some(55));
    }

    /// A recorded itemize row on a list's gap NDX (`ndx_start - 1`) names the
    /// directory that list expands, and the replay must itemize it.
    ///
    /// WHY: under INC_RECURSE the record-time generator itemizes a directory
    /// only as the parent of its list, on `ndx = cur_flist->ndx_start - 1`
    /// (generator.c:3317-3324); for the first list rooted at `.` that is NDX 0
    /// (flist.c:3417-3429). Upstream's replaying receiver resolves it to
    /// `dir_flist->files[cur_flist->parent_ndx]` (receiver.c:954-961). The gap
    /// NDX lies outside every segment, so a replay that only maps in-segment
    /// NDXs drops the row: `--read-batch` of an upstream push into an
    /// INC_RECURSE receiver lost the root's `.d..t...... ./` line.
    #[test]
    fn run_local_replay_itemizes_list_parent_on_gap_ndx() {
        use protocol::CompatibilityFlags;
        use protocol::codec::{
            NDX_DONE, NDX_FLIST_EOF, NdxCodec, ProtocolCodec, create_ndx_codec,
            create_protocol_codec,
        };
        use protocol::flist::FileEntry;

        use crate::generator::ItemFlags;

        let dest = test_support::create_tempdir();
        let proto = ProtocolVersion::try_from(32u8).unwrap();
        let handshake = HandshakeResult {
            protocol: proto,
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: Some(CompatibilityFlags::INC_RECURSE),
            checksum_seed: 0,
        };
        let mut config = ServerConfig {
            role: ServerRole::Receiver,
            protocol: proto,
            flag_string: "-logDtpre.".to_owned(),
            args: vec![dest.path().as_os_str().to_owned()],
            ..Default::default()
        };
        config.connection.client_mode = true;
        config.flags.times = true;
        config.flags.info_flags.itemize = true;
        config.flags.info_flags.out_format_active = true;
        let mut ctx = ReceiverContext::new_for_test(&handshake, config);

        // One list rooted at `.`: `.` is NDX 1 and dir_flist 0, so the
        // list's parent row goes out on gap NDX 0.
        let mut recorded = Vec::new();
        let mut flist_writer = FileListWriter::new(proto);
        let mut root = FileEntry::new_directory(".".into(), 0o755);
        root.set_mtime(1_600_000_000, 0);
        let mut inner = FileEntry::new_file("inner.txt".into(), 8, 0o644);
        inner.set_mtime(1_700_000_000, 0);
        for entry in [&root, &inner] {
            flist_writer.write_entry(&mut recorded, entry).unwrap();
        }
        flist_writer.write_end(&mut recorded, None).unwrap();
        let mut row_codec = create_ndx_codec(proto.as_u8());
        row_codec.write_ndx(&mut recorded, NDX_FLIST_EOF).unwrap();

        // The parent row, then the segment-free echo that falls through to
        // phase 1, and the two remaining phase markers.
        row_codec.write_ndx(&mut recorded, 0).unwrap();
        recorded.extend_from_slice(&(ItemFlags::ITEM_REPORT_TIME as u16).to_le_bytes());
        for _ in 0..3 {
            row_codec.write_ndx(&mut recorded, NDX_DONE).unwrap();
        }
        let stats_codec = create_protocol_codec(proto.as_u8());
        for _ in 0..5 {
            stats_codec.write_stat(&mut recorded, 0).unwrap();
        }
        recorded.push(0x00);

        ctx.run_local_replay(Cursor::new(recorded), None)
            .expect("a gap-NDX parent row must replay to completion");

        let rows: Vec<_> = ctx
            .drain_event_rows()
            .into_iter()
            .map(|row| (row.name, row.itemize))
            .collect();
        assert_eq!(
            rows,
            vec![(PathBuf::from("."), ".d..t......".to_owned())],
            "the recorded gap-NDX row must itemize the list's parent directory"
        );
    }

    /// Verifies the delayed rename sweep moves files from staging paths to
    /// final destinations, matching upstream `receiver.c:456-484`.
    #[test]
    fn handle_delayed_updates_renames_staged_files() {
        let dir = test_support::create_tempdir();
        let staging_dir = dir.path().join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();

        // Create two staged files.
        let staged_a = staging_dir.join("a.txt");
        let staged_b = staging_dir.join("b.txt");
        fs::write(&staged_a, b"content-a").unwrap();
        fs::write(&staged_b, b"content-b").unwrap();

        let final_a = dir.path().join("a.txt");
        let final_b = dir.path().join("b.txt");

        let delayed = vec![
            staged_update(staged_a.clone(), final_a.clone()),
            staged_update(staged_b.clone(), final_b.clone()),
        ];

        handle_delayed_updates(&delayed, None, BackupEnv::default(), None);

        // Files should be at final paths.
        assert_eq!(fs::read_to_string(&final_a).unwrap(), "content-a");
        assert_eq!(fs::read_to_string(&final_b).unwrap(), "content-b");

        // Staging paths should no longer exist.
        assert!(!staged_a.exists());
        assert!(!staged_b.exists());

        // The empty .~tmp~ directory should have been cleaned up.
        assert!(
            !staging_dir.exists(),
            "empty .~tmp~ dir should be removed after sweep"
        );
    }

    /// Verifies that the sweep cleans up the `.~tmp~` directory even when
    /// it contained multiple files across different parent directories.
    #[test]
    fn handle_delayed_updates_cleans_multiple_staging_dirs() {
        let dir = test_support::create_tempdir();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();

        let tmp1 = dir.path().join(".~tmp~");
        let tmp2 = sub.join(".~tmp~");
        fs::create_dir(&tmp1).unwrap();
        fs::create_dir(&tmp2).unwrap();

        let staged1 = tmp1.join("f1.txt");
        let staged2 = tmp2.join("f2.txt");
        fs::write(&staged1, b"one").unwrap();
        fs::write(&staged2, b"two").unwrap();

        let final1 = dir.path().join("f1.txt");
        let final2 = sub.join("f2.txt");

        let delayed = vec![
            staged_update(staged1, final1.clone()),
            staged_update(staged2, final2.clone()),
        ];

        handle_delayed_updates(&delayed, None, BackupEnv::default(), None);

        assert_eq!(fs::read_to_string(&final1).unwrap(), "one");
        assert_eq!(fs::read_to_string(&final2).unwrap(), "two");
        assert!(!tmp1.exists());
        assert!(!tmp2.exists());
    }

    /// An ABSOLUTE `--partial-dir` must survive the sweep.
    ///
    /// upstream: `util1.c:1723-1724` - `handle_partial_dir(fname, PDIR_DELETE)`
    /// returns immediately when `*partial_dir == '/'`, so `receiver.c:779` never
    /// rmdir's an operator-named absolute staging directory. Measured against
    /// real rsync 3.5.0 over a daemon push with `-a --delay-updates
    /// --partial-dir=/pdir`: upstream leaves a pre-existing `/pdir` in place,
    /// while oc removed it. The directory is reserved across runs and generally
    /// exists before the transfer starts, so removing it destroys operator
    /// state that is not ours to touch.
    #[test]
    fn absolute_partial_dir_survives_the_delayed_update_sweep() {
        let dir = test_support::create_tempdir();
        // An absolute --partial-dir is one path for the whole transfer, not one
        // per destination directory - so the configured value and the staging
        // directory are the same thing.
        let partial_dir = dir.path().join("pdir");
        fs::create_dir(&partial_dir).unwrap();
        let staged = partial_dir.join("f.txt");
        fs::write(&staged, b"payload").unwrap();
        let final_path = dir.path().join("f.txt");
        handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            None,
            BackupEnv::default(),
            Some(partial_dir.as_path()),
        );
        assert_eq!(fs::read_to_string(&final_path).unwrap(), "payload");
        assert!(
            partial_dir.is_dir(),
            "an absolute --partial-dir must outlive the transfer (util1.c:1724)"
        );
    }
    /// Non-vacuity companion for
    /// [`absolute_partial_dir_survives_the_delayed_update_sweep`]: the same
    /// fixture with a RELATIVE `--partial-dir` must still be swept away.
    ///
    /// Without this the pin would also hold if the sweep had simply stopped
    /// removing anything at all, which is a different bug in the other
    /// direction - upstream does rmdir a relative partial-dir, because it is
    /// created beside each destination file and belongs to that file's
    /// transfer.
    #[test]
    fn relative_partial_dir_is_removed_by_the_delayed_update_sweep() {
        let dir = test_support::create_tempdir();
        let partial_dir = dir.path().join("pdir");
        fs::create_dir(&partial_dir).unwrap();
        let staged = partial_dir.join("f.txt");
        fs::write(&staged, b"payload").unwrap();
        let final_path = dir.path().join("f.txt");
        handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            None,
            BackupEnv::default(),
            Some(Path::new("pdir")),
        );
        assert_eq!(fs::read_to_string(&final_path).unwrap(), "payload");
        assert!(
            !partial_dir.exists(),
            "an emptied relative --partial-dir is rmdir'd (util1.c:1748)"
        );
    }
    /// Verifies the sweep continues past a rename failure (matching upstream
    /// which logs the error but does not abort) AND flags the failure so the
    /// transfer exits 23 rather than silently reporting success.
    ///
    /// WHY: on kernels 5.13-5.18 the Landlock sandbox lacks
    /// `ACCESS_FS_REFER`, so the cross-directory rename out of `.~tmp~` is
    /// denied with `EACCES`. A rename returning any error models that case;
    /// swallowing it (no io_error, exit 0) would be silent data loss - the
    /// file the user asked to update would simply not be updated.
    #[test]
    fn handle_delayed_updates_flags_error_on_rename_failure() {
        use crate::generator::io_error_flags::IOERR_GENERAL;

        let dir = test_support::create_tempdir();
        let staging_dir = dir.path().join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();

        // Create one valid staged file and one that points to a missing source.
        let staged_good = staging_dir.join("good.txt");
        fs::write(&staged_good, b"good").unwrap();
        let staged_bad = PathBuf::from("/nonexistent/path/.~tmp~/bad.txt");

        let final_good = dir.path().join("good.txt");
        let final_bad = PathBuf::from("/nonexistent/path/bad.txt");

        let delayed = vec![
            staged_update(staged_bad, final_bad),
            staged_update(staged_good.clone(), final_good.clone()),
        ];

        // Should not panic or abort, but must report the failed rename.
        let io_error =
            handle_delayed_updates(&delayed, None, BackupEnv::default(), None).io_error();

        assert_eq!(
            io_error & IOERR_GENERAL,
            IOERR_GENERAL,
            "a failed delayed rename must set IOERR_GENERAL so the transfer \
             exits 23 (RERR_PARTIAL) instead of silently reporting success"
        );

        // The good file should still be renamed successfully (sweep continues).
        assert_eq!(fs::read_to_string(&final_good).unwrap(), "good");
        assert!(!staged_good.exists());
    }

    /// Records every `MSG_SUCCESS` NDX the receiver sends.
    #[derive(Default)]
    struct SuccessRecorder(Vec<i32>);

    impl Write for SuccessRecorder {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl crate::writer::MsgInfoSender for SuccessRecorder {
        fn send_msg_success(&mut self, ndx: i32) -> io::Result<()> {
            self.0.push(ndx);
            Ok(())
        }
    }

    /// Stages `name` under `dest/.~tmp~` and returns its sweep entry.
    fn stage(dest: &Path, name: &str, file_index: usize) -> DelayedUpdate {
        let staging = dest.join(".~tmp~").join(name);
        fs::create_dir_all(staging.parent().unwrap()).unwrap();
        fs::write(&staging, name).unwrap();
        DelayedUpdate {
            staging,
            final_path: dest.join(name),
            file_index,
        }
    }

    /// `--remove-source-files --delay-updates`: the sender may unlink a source
    /// only once its staged copy has been renamed into place.
    ///
    /// The first entry's final rename fails (its target is a non-empty
    /// directory, so `rename(2)` refuses with `EISDIR`/`ENOTEMPTY`), the second
    /// lands. Exactly one `MSG_SUCCESS` must go out, for the second file: a
    /// confirmation for the first would make the sender delete the only copy
    /// of a file that never reached the destination. The failed entry stays
    /// staged and the run is flagged for exit 23, as upstream's.
    ///
    /// upstream: receiver.c:768-780 - `rsyserr(FERROR_XFER, ...)` on a failed
    /// `do_rename_at()`, `send_msg_success(fname, ndx)` only on its else branch.
    #[test]
    fn a_failed_delayed_rename_withholds_its_source_removal() {
        use crate::generator::io_error_flags::IOERR_GENERAL;

        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let blocked = stage(dest, "blocked", 0);
        let landed = stage(dest, "landed", 1);
        fs::create_dir_all(dest.join("blocked").join("occupant")).unwrap();

        let mut ctx = replay_client_ctx();
        ctx.config.flags.remove_source_files = true;
        ctx.ndx_segments = vec![(0, 1)];
        let mut writer = SuccessRecorder::default();

        ctx.finalize_delayed_updates_and_hardlinks(
            dest,
            #[cfg(unix)]
            None,
            &[blocked.clone(), landed],
            &mut writer,
        )
        .expect("a failed rename is per-file, not fatal");

        assert_eq!(writer.0, vec![2], "only the landed file may be confirmed");
        assert_eq!(ctx.flist_io_error & IOERR_GENERAL, IOERR_GENERAL);
        assert!(
            ctx.got_xfer_error.get(),
            "the failure is an FERROR_XFER, which forces exit 23"
        );
        assert_eq!(fs::read_to_string(dest.join("landed")).unwrap(), "landed");
        assert_eq!(
            fs::read_to_string(&blocked.staging).unwrap(),
            "blocked",
            "the unrenamed file must survive in the partial dir"
        );
    }

    /// The failed-rename line carries upstream's exact wording: the
    /// destination through `full_fname()`, the staged name relative to the
    /// destination root, then the errno text.
    ///
    /// upstream: receiver.c:770-772; oracle `rsync 3.5.1` push into an
    /// immutable destination file printed
    /// `rsync: [receiver] rename failed for "/w/dst/a" (from .~tmp~/a):
    /// Operation not permitted (1)`.
    #[cfg(unix)]
    #[test]
    fn a_failed_delayed_rename_is_reported_in_upstreams_words() {
        let ctx = replay_client_ctx();
        let dest = Path::new("/w/dst");
        let update = DelayedUpdate {
            staging: dest.join(".~tmp~/a"),
            final_path: dest.join("a"),
            file_index: 0,
        };

        let line = ctx.delayed_rename_failure_line(dest, &update, &io::Error::from_raw_os_error(1));

        assert_eq!(
            line,
            "rsync: [receiver] rename failed for \"/w/dst/a\" (from .~tmp~/a): \
             Operation not permitted (1)\n"
        );
    }

    /// Without `--remove-source-files` a landed rename confirms nothing: the
    /// sweep's confirmations drive the source unlink only.
    #[test]
    fn a_landed_delayed_rename_is_silent_without_remove_source_files() {
        let dir = test_support::create_tempdir();
        let dest = dir.path();
        let landed = stage(dest, "landed", 0);

        let mut ctx = replay_client_ctx();
        ctx.ndx_segments = vec![(0, 1)];
        let mut writer = SuccessRecorder::default();

        ctx.finalize_delayed_updates_and_hardlinks(
            dest,
            #[cfg(unix)]
            None,
            &[landed],
            &mut writer,
        )
        .unwrap();

        assert!(writer.0.is_empty());
        assert!(dest.join("landed").exists());
    }

    /// The generator confirms an entry it settled without a transfer exactly
    /// where upstream's `recv_generator()` reaches `return_with_success`.
    ///
    /// `--remove-source-files` moves a tree, so a source the destination
    /// already holds must go too; `--remove-sent-files` keeps it and gives up
    /// only what this run sent or a symlink it made. A dry run and a
    /// batch-only run changed nothing on the receiving side, so neither may
    /// confirm anything: the sender would delete the only copy.
    ///
    /// upstream: generator.c:2735-2740 (`remove_source_files != 1`, then
    /// `if (!dry_run) send_msg_success()`), generator.c:2460-2464 (a made
    /// symlink, either spelling), io.c:1286 (`write_batch < 0`).
    #[test]
    fn the_generator_confirms_a_settled_entry_as_upstream_does() {
        #[derive(Clone, Copy, Default)]
        struct Mode {
            remove_source: bool,
            remove_sent: bool,
            dry_run: bool,
            only_write_batch: bool,
        }
        const SOURCE: Mode = Mode {
            remove_source: true,
            remove_sent: false,
            dry_run: false,
            only_write_batch: false,
        };
        const SENT: Mode = Mode {
            remove_sent: true,
            ..SOURCE
        };
        let off = Mode::default();
        let dry = Mode {
            dry_run: true,
            ..SOURCE
        };
        let batch_only = Mode {
            only_write_batch: true,
            ..SOURCE
        };
        for (mode, settled, confirmed, what) in [
            (
                SOURCE,
                Settled::InPlace,
                true,
                "--remove-source-files, in place",
            ),
            (
                SOURCE,
                Settled::SymlinkCreated,
                true,
                "--remove-source-files, symlink made",
            ),
            (
                SENT,
                Settled::InPlace,
                false,
                "--remove-sent-files, in place",
            ),
            (
                SENT,
                Settled::SymlinkCreated,
                true,
                "--remove-sent-files, symlink made",
            ),
            (off, Settled::InPlace, false, "no removal asked for"),
            (
                off,
                Settled::SymlinkCreated,
                false,
                "no removal asked for, symlink made",
            ),
            (dry, Settled::InPlace, false, "dry run"),
            (dry, Settled::SymlinkCreated, false, "dry run, symlink made"),
            (batch_only, Settled::InPlace, false, "--only-write-batch"),
        ] {
            let mut ctx = replay_client_ctx();
            ctx.config.flags.remove_source_files = mode.remove_source;
            ctx.config.flags.remove_sent_files = mode.remove_sent;
            ctx.config.flags.dry_run = mode.dry_run;
            ctx.config.flags.only_write_batch = mode.only_write_batch;
            // The second sub-list starts at wire NDX 5 (one gap slot).
            ctx.ndx_segments = vec![(0, 1), (3, 5)];
            let mut writer = SuccessRecorder::default();

            ctx.send_generator_success(&mut writer, 4, settled).unwrap();

            let expected: &[i32] = if confirmed { &[6] } else { &[] };
            assert_eq!(writer.0, expected, "{what}");
        }
    }

    /// Verifies a fully successful sweep returns 0, so a clean
    /// `--delay-updates` finalization leaves the exit code untouched.
    #[test]
    fn handle_delayed_updates_success_returns_zero() {
        let dir = test_support::create_tempdir();
        let staging_dir = dir.path().join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();

        let staged = staging_dir.join("a.txt");
        fs::write(&staged, b"content").unwrap();
        let final_path = dir.path().join("a.txt");

        let io_error = handle_delayed_updates(
            &[staged_update(staged, final_path)],
            None,
            BackupEnv::default(),
            None,
        )
        .io_error();

        assert_eq!(
            io_error, 0,
            "a successful sweep must not flag any I/O error"
        );
    }

    /// Verifies the sweep handles an empty delayed list gracefully and
    /// reports no error.
    #[test]
    fn handle_delayed_updates_empty_is_noop() {
        assert_eq!(
            handle_delayed_updates(&[], None, BackupEnv::default(), None).io_error(),
            0
        );
    }

    /// Verifies that `handle_delayed_updates` backs up a pre-existing
    /// destination file before renaming the staged file into place when a
    /// `BackupConfig` is supplied.
    ///
    /// This is the receiver-side equivalent of upstream
    /// `receiver.c:581-582 make_backup(fname, False)` -> `backup.c:make_backup`
    /// which renames the existing file out of the way and emits the
    /// `backed up X to Y` info_log via `INFO_GTE(BACKUP, 1)` at
    /// `backup.c:975-976`. Upstream `testsuite/backup.test:43,56` greps for
    /// that exact line under `--info=BACKUP --delay-updates` so the rename
    /// must fire before the staged file replaces the destination.
    #[test]
    fn handle_delayed_updates_backs_up_existing_destination() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"new-content").unwrap();

        let final_path = dest_root.join("name1");
        fs::write(&final_path, b"old-content").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from("~"),
        };

        handle_delayed_updates(
            &[staged_update(staged.clone(), final_path.clone())],
            Some(backup_config),
            BackupEnv::default(),
            None,
        );

        assert_eq!(
            fs::read_to_string(&final_path).unwrap(),
            "new-content",
            "staged file must replace destination after backup"
        );
        // upstream: backup.c::get_backup_name() appends the configured
        // suffix even when backup_dir is set. `compute_backup_path` mirrors
        // that semantic (see `compute_backup_path_with_backup_dir` in
        // engine::local_copy::tests::executor_file_operations).
        let backup_path = backup_root.join("name1~");
        assert_eq!(
            fs::read_to_string(&backup_path).unwrap(),
            "old-content",
            "pre-existing destination must be renamed into backup-dir before \
             the staged file is renamed into place"
        );
        assert!(!staged.exists(), "staging file should be moved out");
        assert!(
            !staging_dir.exists(),
            "empty .~tmp~ dir should be removed after sweep"
        );
    }

    /// Verifies the backup step is skipped when no existing destination is
    /// present, matching upstream `backup.c:make_backup()` which returns
    /// early when `lstat(fname)` reports `ENOENT`.
    #[test]
    fn handle_delayed_updates_no_backup_when_dest_missing() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"only-content").unwrap();

        let final_path = dest_root.join("name1");

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from("~"),
        };

        handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            Some(backup_config),
            BackupEnv::default(),
            None,
        );

        assert_eq!(fs::read_to_string(&final_path).unwrap(), "only-content");
        assert!(
            !backup_root.join("name1").exists(),
            "no backup file should be created when destination did not exist"
        );
    }

    /// Mirrors upstream `testsuite/backup.test:27-33` (`--no-whole-file
    /// --backup` without `--backup-dir`). With `backup_dir = None` and a
    /// `~` suffix, the existing destination must be renamed alongside the
    /// original (`name1` -> `name1~`), and the staged update must land at
    /// the original path. Upstream emits `backed up name1 to name1~`.
    #[test]
    fn handle_delayed_updates_backs_up_in_place_with_suffix_only() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"new-content").unwrap();

        let final_path = dest_root.join("name1");
        fs::write(&final_path, b"old-content").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: None,
            suffix: OsString::from("~"),
        };

        handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            Some(backup_config),
            BackupEnv::default(),
            None,
        );

        assert_eq!(
            fs::read_to_string(&final_path).unwrap(),
            "new-content",
            "staged file must replace destination after in-place backup"
        );
        let backup_path = dest_root.join("name1~");
        assert_eq!(
            fs::read_to_string(&backup_path).unwrap(),
            "old-content",
            "pre-existing destination must be renamed to <name><suffix> in \
             the same directory when no --backup-dir is set"
        );
    }

    /// Mirrors upstream `testsuite/backup.test:38-45` (`--backup-dir=bakdir`
    /// with nested source path `deep/name1`). The backup hierarchy must
    /// mirror the source layout: `deep/name1` -> `bakdir/deep/name1~`.
    /// Upstream's `copy_valid_path()` creates missing parents; oc-rsync's
    /// `handle_delayed_updates` relies on `create_dir_all(parent)` for the
    /// same effect.
    #[test]
    fn handle_delayed_updates_creates_intermediate_backup_dirs() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();

        let deep_dest = dest_root.join("deep");
        fs::create_dir(&deep_dest).unwrap();
        let final_path = deep_dest.join("name1");
        fs::write(&final_path, b"old-content").unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"new-content").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from("~"),
        };

        handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            Some(backup_config),
            BackupEnv::default(),
            None,
        );

        let backup_path = backup_root.join("deep").join("name1~");
        assert!(
            backup_path.exists(),
            "backup_dir must mirror the source hierarchy: {} should exist",
            backup_path.display()
        );
        assert_eq!(
            fs::read_to_string(&backup_path).unwrap(),
            "old-content",
            "nested backup must carry the pre-existing destination content"
        );
        assert_eq!(
            fs::read_to_string(&final_path).unwrap(),
            "new-content",
            "staged file must reach the nested destination path"
        );
    }

    /// The `--delay-updates` sweep must reach the cross-device tier of the
    /// backup ladder, not just its rename tier.
    ///
    /// upstream: `receiver.c:755` `handle_delayed_updates()` calls the same
    /// `make_backup(fname, False)` as `finish_transfer()` (rsync.c:956), so a
    /// `--backup-dir` on another mount takes `copy_file()` + unlink
    /// (`backup.c:957` `make_backup: COPY`) exactly as it does on the ordinary
    /// commit path.
    ///
    /// Measured against rsync 3.5.0 over a daemon push with the backup dir on a
    /// separate filesystem: upstream updates the destination and writes the
    /// backup; oc's rename-only sweep took `EXDEV`, failed the backup, skipped
    /// the staged rename per upstream's own rule, and still exited 0 - so the
    /// destination silently kept its pre-transfer contents. [`ForceExdev`]
    /// reproduces that mount boundary without a second filesystem.
    ///
    /// ⚠ This cell guards the TIER, not the ROUTING. `ForceExdev` is an
    /// instrument on the ladder's own syscalls, so a sweep that never enters
    /// the ladder is unaffected by it and this test passes anyway - measured.
    /// `handle_delayed_updates_backup_clears_an_obstructed_backup_parent` is
    /// the cell that witnesses the routing.
    #[test]
    fn handle_delayed_updates_backup_crosses_a_device_boundary() {
        use crate::disk_commit::{BackupConfig, ForceExdev};
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();

        let final_path = dest_root.join("name1");
        fs::write(&final_path, b"pre-image").unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"new-content").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from("~"),
        };

        let io_error = {
            let _exdev = ForceExdev::new();
            handle_delayed_updates(
                &[staged_update(staged, final_path.clone())],
                Some(backup_config),
                BackupEnv::default(),
                None,
            )
            .io_error()
        };

        let backup_path = backup_root.join("name1~");
        assert_eq!(
            fs::read_to_string(&backup_path).ok().as_deref(),
            Some("pre-image"),
            "the copy tier must carry the pre-image across the device boundary"
        );
        assert_eq!(
            fs::read_to_string(&final_path).unwrap(),
            "new-content",
            "a cross-device backup must not suppress the staged rename"
        );
        assert_eq!(
            io_error, 0,
            "a successful sweep contributes no io_error bit"
        );
    }

    /// Witnesses that the sweep enters the shared ladder at all.
    ///
    /// A non-directory standing where a `--backup-dir` subdirectory must go is
    /// cleared by upstream's `copy_valid_path()` (`backup.c:63-440`), which
    /// `get_backup_name()` runs inside `make_backup()` - so it applies to the
    /// `--delay-updates` sweep exactly as it does to `finish_transfer()`. oc
    /// reaches it through `create_backup_path_parents`.
    ///
    /// The sweep's own `create_dir_all` had no such step: it reports
    /// `AlreadyExists` for that shape, which fails the backup, which skips the
    /// staged rename - so the destination is left un-updated and the run still
    /// exits 0. That makes this the discriminating cell: it fails on any
    /// implementation that does not route through the ladder, where the
    /// cross-device cell above cannot.
    #[test]
    fn handle_delayed_updates_backup_clears_an_obstructed_backup_parent() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();
        // A regular file where `bak/deep/` has to be created.
        fs::write(backup_root.join("deep"), b"obstruction").unwrap();

        let deep_dest = dest_root.join("deep");
        fs::create_dir(&deep_dest).unwrap();
        let final_path = deep_dest.join("name1");
        fs::write(&final_path, b"pre-image").unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"new-content").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from("~"),
        };

        let io_error = handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            Some(backup_config),
            BackupEnv::default(),
            None,
        )
        .io_error();

        assert_eq!(
            fs::read_to_string(backup_root.join("deep").join("name1~"))
                .ok()
                .as_deref(),
            Some("pre-image"),
            "the obstruction must be cleared and the pre-image kept beneath it"
        );
        assert_eq!(
            fs::read_to_string(&final_path).unwrap(),
            "new-content",
            "an obstructed backup parent must not suppress the staged rename"
        );
        assert_eq!(
            io_error, 0,
            "a successful sweep contributes no io_error bit"
        );
    }

    /// Mirrors upstream `testsuite/backup.test:43` regex `backed up $fn
    /// to .*/$fn$` - when `--backup-dir` is set and `--suffix` is left at
    /// its `--backup-dir` default (empty string), the backup path has NO
    /// suffix appended. Upstream's `stringjoin(rel, remainder, fname,
    /// backup_suffix, NULL)` collapses to just `bakdir/path/name` when
    /// `backup_suffix == ""`.
    #[test]
    fn handle_delayed_updates_backup_dir_with_empty_suffix() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();
        let staged = staging_dir.join("name1");
        fs::write(&staged, b"new-content").unwrap();

        let final_path = dest_root.join("name1");
        fs::write(&final_path, b"old-content").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from(""),
        };

        handle_delayed_updates(
            &[staged_update(staged, final_path.clone())],
            Some(backup_config),
            BackupEnv::default(),
            None,
        );

        let suffixed = backup_root.join("name1~");
        assert!(
            !suffixed.exists(),
            "empty suffix must NOT append `~` (would diverge from upstream \
             default when --backup-dir is set without explicit --suffix)"
        );
        let backup_path = backup_root.join("name1");
        assert_eq!(
            fs::read_to_string(&backup_path).unwrap(),
            "old-content",
            "with empty suffix, backup path is bakdir/<name> verbatim"
        );
        assert_eq!(fs::read_to_string(&final_path).unwrap(), "new-content");
    }

    /// Mirrors upstream `testsuite/backup.test:28,42,55` which iterate
    /// `for fn in deep/name1 deep/name2; do ...` - a single `--backup`
    /// invocation must back up every modified file in one delayed-updates
    /// sweep, with each backup honoring its own source path.
    #[test]
    fn handle_delayed_updates_backs_up_multiple_files_in_one_sweep() {
        use crate::disk_commit::BackupConfig;
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let dest_root = dir.path();
        let backup_root = dest_root.join("bak");
        fs::create_dir(&backup_root).unwrap();

        let staging_dir = dest_root.join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();

        let final_a = dest_root.join("name1");
        let final_b = dest_root.join("name2");
        fs::write(&final_a, b"old-a").unwrap();
        fs::write(&final_b, b"old-b").unwrap();

        let staged_a = staging_dir.join("name1");
        let staged_b = staging_dir.join("name2");
        fs::write(&staged_a, b"new-a").unwrap();
        fs::write(&staged_b, b"new-b").unwrap();

        let backup_config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_root.to_path_buf(),
            backup_dir: Some(backup_root.clone()),
            suffix: OsString::from("~"),
        };

        handle_delayed_updates(
            &[
                staged_update(staged_a, final_a.clone()),
                staged_update(staged_b, final_b.clone()),
            ],
            Some(backup_config),
            BackupEnv::default(),
            None,
        );

        assert_eq!(fs::read_to_string(&final_a).unwrap(), "new-a");
        assert_eq!(fs::read_to_string(&final_b).unwrap(), "new-b");
        assert_eq!(
            fs::read_to_string(backup_root.join("name1~")).unwrap(),
            "old-a",
            "every file in the sweep must be backed up independently"
        );
        assert_eq!(
            fs::read_to_string(backup_root.join("name2~")).unwrap(),
            "old-b",
            "every file in the sweep must be backed up independently"
        );
    }

    /// Verifies that staged files in `.~tmp~/` persist as valid partials when
    /// the sweep is never called (simulating an interrupted transfer).
    ///
    /// This is the core invariant for `--delay-updates` interrupt safety:
    /// on interrupt, `handle_delayed_updates()` is skipped (the `?` operator
    /// propagates the error before reaching the sweep call in `pipelined.rs`),
    /// leaving staged files intact for the next resume attempt.
    ///
    /// upstream: receiver.c:755-756 - handle_delayed_updates() only after
    /// successful completion of both transfer phases.
    #[test]
    fn interrupt_skips_sweep_files_persist_in_staging() {
        let dir = test_support::create_tempdir();
        let staging_dir = dir.path().join(".~tmp~");
        fs::create_dir(&staging_dir).unwrap();

        // Create staged files as if commit_file() placed them there.
        let staged_a = staging_dir.join("a.txt");
        let staged_b = staging_dir.join("b.txt");
        fs::write(&staged_a, b"staged-a").unwrap();
        fs::write(&staged_b, b"staged-b").unwrap();

        let final_a = dir.path().join("a.txt");
        let final_b = dir.path().join("b.txt");

        // Do NOT call handle_delayed_updates - simulating interrupt.
        // Verify files remain in staging.
        assert!(staged_a.exists(), "staged file a must persist");
        assert!(staged_b.exists(), "staged file b must persist");
        assert!(!final_a.exists(), "final path a must not exist");
        assert!(!final_b.exists(), "final path b must not exist");

        // Verify the staged content is valid (usable for resume).
        assert_eq!(fs::read(&staged_a).unwrap(), b"staged-a");
        assert_eq!(fs::read(&staged_b).unwrap(), b"staged-b");

        // Now verify that a subsequent resume (calling the sweep) works.
        let delayed = vec![
            staged_update(staged_a, final_a.clone()),
            staged_update(staged_b, final_b.clone()),
        ];
        handle_delayed_updates(&delayed, None, BackupEnv::default(), None);

        assert!(final_a.exists());
        assert!(final_b.exists());
        assert_eq!(fs::read_to_string(&final_a).unwrap(), "staged-a");
        assert_eq!(fs::read_to_string(&final_b).unwrap(), "staged-b");
    }

    /// A delayed file whose backup name is both a directory and a suffixed
    /// backup is skipped with upstream's line and exit 23; the staged file, the
    /// old file and the older backup all stay.
    ///
    /// upstream: rsync 3.5.3 receiver.c `handle_delayed_updates()` -
    /// `continue`, after backup.c `backup_suffix_collision()` printed at
    /// `FERROR_XFER`.
    #[test]
    fn delayed_sweep_reports_a_refused_backup_name_and_goes_on() {
        let dir = test_support::create_tempdir();
        let base = dir.path();
        let (dest_dir, backup_dir) = (base.join("dest"), base.join("bak"));
        fs::create_dir_all(backup_dir.join("a.d")).unwrap();
        fs::create_dir_all(dest_dir.join("staged")).unwrap();
        fs::write(backup_dir.join("a.d/x.d"), b"older backup").unwrap();
        let updates = ["a", "b"].map(|name| {
            fs::write(dest_dir.join(name), b"old").unwrap();
            let staged = dest_dir.join("staged").join(name);
            fs::write(&staged, b"newer data").unwrap();
            staged_update(staged, dest_dir.join(name))
        });
        let backup_config = crate::disk_commit::BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.clone(),
            backup_dir: Some(backup_dir.clone()),
            suffix: ".d".into(),
        };

        let sweep =
            handle_delayed_updates(&updates, Some(backup_config), BackupEnv::default(), None);

        assert_ne!(sweep.io_error(), 0, "the skipped file lifts the exit code");
        let [(update, error)] = sweep.failed.as_slice() else {
            panic!("only `a` is refused: {:?}", sweep.failed);
        };
        assert_eq!(update.final_path, dest_dir.join("a"));
        let line = replay_client_ctx().delayed_rename_failure_line(&dest_dir, update, error);
        assert!(
            line.ends_with("a.d\" is both a directory and a suffixed backup name\n"),
            "{line}"
        );
        assert_eq!(fs::read(dest_dir.join("a")).unwrap(), b"old");
        assert_eq!(fs::read(&updates[0].staging).unwrap(), b"newer data");
        assert_eq!(
            fs::read(backup_dir.join("a.d/x.d")).unwrap(),
            b"older backup"
        );
        assert_eq!(fs::read(dest_dir.join("b")).unwrap(), b"newer data");
        assert_eq!(fs::read(backup_dir.join("b.d")).unwrap(), b"old");
    }

    /// The delayed sweep is a second CALLER of the backup ladder, so it must
    /// hand the ladder the receiver's destination anchor - not a default,
    /// unanchored [`BackupEnv`].
    ///
    /// Every other sweep test in this module passes `BackupEnv::default()`, so
    /// none of them can tell a threaded env from a dropped one. This one can:
    /// the destination root PATH is swapped for a symlink to an out-of-tree
    /// directory after the [`fast_io::DirSandbox`] pinned its dirfd (program
    /// order, no threads, no sleeps), which makes the two wirings differ by
    /// observable PLACEMENT. Anchored, the pre-image is linked into the pinned
    /// directory; unanchored, the path-based resolver follows the swap and the
    /// pre-image leaves the tree.
    ///
    /// upstream: `receiver.c:755` - `if (make_backups > 0 && !make_backup(fname,
    /// False)) continue;`. This is the same `make_backup()` `finish_transfer()`
    /// calls, and `make_backup()` (`backup.c:980-993`) raises
    /// `operator_path_resolve` for its whole body whichever caller entered it.
    #[cfg(unix)]
    #[test]
    fn delayed_sweep_threads_the_destination_anchor_into_the_backup_ladder() {
        use std::ffi::OsString;

        let dir = test_support::create_tempdir();
        let staging = fs::canonicalize(dir.path()).expect("canon");

        let dest_dir = staging.join("dest");
        let pinned = staging.join("dest.pinned");
        let outside = staging.join("outside");
        fs::create_dir(&dest_dir).unwrap();
        fs::create_dir(&outside).unwrap();

        // Pin the real destination inode BEFORE the swap.
        let sandbox = fast_io::DirSandbox::open_root(&dest_dir).expect("sandbox");
        fs::rename(&dest_dir, &pinned).expect("move the real dest aside");
        std::os::unix::fs::symlink(&outside, &dest_dir).expect("plant the dest symlink");

        // The pre-transfer destination lives in the pinned tree; the decoy is
        // what the receiver's stored path string reaches through the swap.
        let final_path = dest_dir.join("payload.bin");
        fs::write(pinned.join("payload.bin"), b"pre-transfer bytes").unwrap();
        fs::write(outside.join("payload.bin"), b"decoy outside the tree").unwrap();

        let staged_dir = staging.join("staged");
        fs::create_dir(&staged_dir).unwrap();
        let staged_path = staged_dir.join("payload.bin");
        fs::write(&staged_path, b"replacement bytes, a different length").unwrap();

        let backup_config = crate::disk_commit::BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.clone(),
            backup_dir: None,
            suffix: OsString::from("~"),
        };
        let env = BackupEnv {
            sandbox: Some(&sandbox),
            dest_dir: Some(&dest_dir),
            metadata_opts: None,
            fsync: false,
        };

        let io_error = handle_delayed_updates(
            &[staged_update(staged_path, final_path)],
            Some(backup_config),
            env,
            None,
        )
        .io_error();
        assert_eq!(io_error, 0, "the sweep itself must succeed");

        assert!(
            !outside.join("payload.bin~").exists(),
            "the sweep must not carry the pre-image out of tree through the \
             swapped destination root"
        );
        let anchored_backup = pinned.join("payload.bin~");
        assert!(
            anchored_backup.exists(),
            "the sweep must pass the destination anchor to make_backup; with a \
             default BackupEnv the backup follows the swap instead"
        );
        assert_eq!(
            fs::read(&anchored_backup).unwrap(),
            b"pre-transfer bytes",
            "the backup must carry the destination's pre-transfer bytes verbatim"
        );

        // Non-vacuity: the sweep really did run its rename, so "the backup is
        // in the pinned directory" cannot be passing because nothing happened.
        assert_eq!(
            fs::read(outside.join("payload.bin")).unwrap(),
            b"replacement bytes, a different length",
            "the delayed rename must still land after a successful backup"
        );
    }

    /// The receiver entry point that OWNS the anchor must put it in the
    /// [`BackupEnv`] it builds: `finalize_delayed_updates_and_hardlinks`
    /// receives `dest_dir` and the destination `sandbox` as parameters, and
    /// those are exactly what the ladder needs.
    ///
    /// Same swapped-root fixture as
    /// [`delayed_sweep_threads_the_destination_anchor_into_the_backup_ladder`],
    /// one level up: that cell pins the sweep passing its `env` on to
    /// `make_backup`, this one pins the caller constructing a real `env` from
    /// its own arguments instead of a default. Both are needed - either half
    /// alone can be dropped without the other cell noticing.
    ///
    /// upstream: `receiver.c:755-756` - `handle_delayed_updates()` runs at
    /// `phase == 2` inside the receiver, with the same ambient
    /// `operator_path_resolve` state `make_backup()` sets for itself
    /// (`backup.c:980-993`).
    #[cfg(unix)]
    #[test]
    fn delayed_update_finalizer_builds_the_backup_env_from_its_anchor() {
        let dir = test_support::create_tempdir();
        let staging = fs::canonicalize(dir.path()).expect("canon");

        let dest_dir = staging.join("dest");
        let pinned = staging.join("dest.pinned");
        let outside = staging.join("outside");
        fs::create_dir(&dest_dir).unwrap();
        fs::create_dir(&outside).unwrap();

        let sandbox = fast_io::DirSandbox::open_root(&dest_dir).expect("sandbox");
        fs::rename(&dest_dir, &pinned).expect("move the real dest aside");
        std::os::unix::fs::symlink(&outside, &dest_dir).expect("plant the dest symlink");

        let final_path = dest_dir.join("payload.bin");
        fs::write(pinned.join("payload.bin"), b"pre-transfer bytes").unwrap();
        fs::write(outside.join("payload.bin"), b"decoy outside the tree").unwrap();

        let staged_dir = staging.join("staged");
        fs::create_dir(&staged_dir).unwrap();
        let staged_path = staged_dir.join("payload.bin");
        fs::write(&staged_path, b"replacement bytes, a different length").unwrap();

        let mut ctx = replay_client_ctx();
        ctx.config.flags.backup = true;

        let mut writer = crate::writer::DiscardSink::new();
        ctx.finalize_delayed_updates_and_hardlinks(
            &dest_dir,
            Some(&sandbox),
            &[staged_update(staged_path, final_path)],
            &mut writer,
        )
        .expect("the delayed-update finalizer must complete");

        assert!(
            !outside.join("payload.bin~").exists(),
            "the finalizer must not let the pre-image leave the tree through \
             the swapped destination root"
        );
        let anchored_backup = pinned.join("payload.bin~");
        assert!(
            anchored_backup.exists(),
            "the finalizer must build the BackupEnv from the dest_dir and \
             sandbox it was handed, not a default one"
        );
        assert_eq!(
            fs::read(&anchored_backup).unwrap(),
            b"pre-transfer bytes",
            "the backup must carry the destination's pre-transfer bytes verbatim"
        );

        // Non-vacuity: the finalizer really did sweep, so the placement
        // assertion is not passing on an untouched fixture.
        assert_eq!(
            fs::read(outside.join("payload.bin")).unwrap(),
            b"replacement bytes, a different length",
            "the delayed rename must still land after a successful backup"
        );
    }
}
