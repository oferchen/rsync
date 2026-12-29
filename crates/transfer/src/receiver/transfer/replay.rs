//! Local-replay (`--read-batch`) receiver drive.
//!
//! Drives the real receiver off a pre-recorded batch stream. Unlike the
//! network drivers, which plan requests and expect the sender to echo them
//! back in lockstep, a recorded stream is authoritative: upstream's
//! `recv_files()` reads each `NDX + iflags` row off `f_in` and obeys it -
//! non-transfer itemize rows are logged and skipped, transfer rows carry
//! their own recorded sum head and delta tokens (`receiver.c:895-1148`).
//! The record-time generator's choices (which rows to itemize, which data
//! the stream carries) therefore rule the replay. The replaying generator
//! still decides which recorded updates are applied: upstream's receiver
//! reads its requests back from `batch_gen_fd` and skips every recorded
//! update it did not ask for (`receiver.c:819-850`, `:1054-1067`).

use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use logging::{PhaseTimer, debug_log, info_log};
use protocol::codec::{MonotonicNdxWriter, create_ndx_codec};

use metadata::apply_metadata_with_cached_stat;

use engine::CleanupManager;

use crate::delta_apply::ChecksumVerifier;
use crate::receiver::ndx_stream::FlistMarkerSink;
use crate::receiver::replay_error::ReplayStage;
use crate::receiver::stats::TransferStats;
use crate::receiver::wire::{SenderAttrs, SumHead};
use crate::receiver::{PipelineSetup, ReceiverContext, apply_acls_from_receiver_cache};
use crate::temp_guard::TempFileGuard;
#[cfg(not(unix))]
use crate::temp_guard::open_tmpfile;
#[cfg(unix)]
use crate::temp_guard::open_tmpfile_sandboxed;
use crate::token_reader::TokenReader;
#[cfg(unix)]
use crate::transfer_ops::open_usable_basis;
#[cfg(not(unix))]
use crate::transfer_ops::usable_basis;
use crate::transfer_ops::wire_basis::WireBasis;

/// The replaying generator's requests: what upstream's generator writes to
/// `batch_gen_fd` and `gen_wants_ndx()` reads back (`receiver.c:819-850`).
#[derive(Default)]
struct GeneratorWants {
    /// Requested flat indices with their hard-link group, ascending: file
    /// lists arrive in flat-index order and each list's requests are sorted.
    files: Vec<(usize, Option<u32>)>,
    /// How many of `files` the rows have read: upstream's `next_ndx`.
    next: usize,
    /// Hard-link groups with a requested member.
    hlink_groups: HashSet<u32>,
    /// Hard-link groups a recorded row updated.
    hlink_rows: HashSet<u32>,
    /// Requests of hard-linked members the rows went past, settled once the
    /// rows of every list are in (see [`Self::take`]).
    hlink_passed: Vec<(usize, u32)>,
}

impl GeneratorWants {
    fn request(&mut self, flat_idx: usize, entry: &protocol::flist::FileEntry) {
        let group = entry.hardlink_idx();
        self.files.push((flat_idx, group));
        if let Some(group) = group {
            self.hlink_groups.insert(group);
        }
    }

    /// Whether the recorded update for `entry` was asked for. Every request
    /// the rows went past without an update lands in `missed`.
    ///
    /// upstream: receiver.c:819-850 gen_wants_ndx() - requests are read in
    /// order up to the row's index, and each one passed is reported by
    /// no_batched_update() (receiver.c:785-798).
    ///
    /// Deliberate, temporary deviation: a hard-link group is decided as a
    /// whole, where upstream asks per file index. The recording carries the
    /// group's data under the member rsync 3.5.2 transfers (the last), while
    /// oc's generator requests another member, so a per-file check would skip
    /// the group's only data row and leave every member unwritten. For the
    /// same reason a passed request of a hard-linked member is held until
    /// [`Self::settle_hlinks`] and reported only when no row updated its
    /// group. Task 772 makes oc transfer upstream's member; this rule then
    /// reverts to the per-file check.
    fn take(
        &mut self,
        flat_idx: usize,
        entry: &protocol::flist::FileEntry,
        missed: &mut Vec<usize>,
    ) -> bool {
        self.pass_below(flat_idx, missed);
        let requested = self.files.get(self.next).map(|&(idx, _)| idx) == Some(flat_idx);
        if requested {
            self.next += 1;
        }
        let group = entry.hardlink_idx();
        let wanted = requested || group.is_some_and(|g| self.hlink_groups.contains(&g));
        if wanted && let Some(group) = group {
            self.hlink_rows.insert(group);
        }
        wanted
    }

    /// Passes every request below `end`, as a list's `NDX_DONE` does.
    ///
    /// upstream: receiver.c:923-939 - `gen_wants_ndx(first_flist->used +
    /// first_flist->ndx_start)` when a list is done.
    fn pass_below(&mut self, end: usize, missed: &mut Vec<usize>) {
        while let Some(&(idx, group)) = self.files.get(self.next) {
            if idx >= end {
                break;
            }
            self.next += 1;
            match group {
                Some(group) => self.hlink_passed.push((idx, group)),
                None => missed.push(idx),
            }
        }
    }

    /// Reports the passed hard-linked requests whose group no row updated.
    fn settle_hlinks(&mut self, missed: &mut Vec<usize>) {
        let rows = &self.hlink_rows;
        missed.extend(
            self.hlink_passed
                .drain(..)
                .filter(|(_, group)| !rows.contains(group))
                .map(|(idx, _)| idx),
        );
    }
}

/// The replay's redo bookkeeping: which rows it already obeyed and which
/// files failed verification and wait for a recorded resend.
#[derive(Default)]
struct BatchRedo {
    /// Flat indices whose row was obeyed: upstream's `FLAG_FILE_SENT`
    /// (receiver.c:1064, :1499-1500). A later row for one of them is a resend.
    sent: Vec<bool>,
    /// upstream's `batch_redo_list`: files that failed verification, in
    /// failure order (receiver.c:1535-1536).
    queue: std::collections::VecDeque<usize>,
    /// upstream's `redo_ndx`: the entry popped and not yet matched.
    pending: Option<usize>,
}

impl BatchRedo {
    fn was_sent(&self, flat_idx: usize) -> bool {
        self.sent.get(flat_idx).copied().unwrap_or(false)
    }

    fn mark_sent(&mut self, flat_idx: usize) {
        if flat_idx >= self.sent.len() {
            self.sent.resize(flat_idx + 1, false);
        }
        self.sent[flat_idx] = true;
    }

    /// Whether a resend row for `flat_idx` was asked for. Every queued file
    /// the rows went past lands in `missed`.
    ///
    /// upstream: receiver.c:800-817 we_want_redo().
    fn take(&mut self, flat_idx: usize, missed: &mut Vec<usize>) -> bool {
        while self.pending.is_none_or(|idx| idx < flat_idx) {
            if let Some(idx) = self.pending {
                missed.push(idx);
            }
            self.pending = self.queue.pop_front();
            if self.pending.is_none() {
                return false;
            }
        }
        if self.pending == Some(flat_idx) {
            self.pending = None;
            return true;
        }
        false
    }
}

impl ReceiverContext {
    /// Drives the receiver over a recorded batch stream, sender-driven.
    ///
    /// The loop mirrors upstream `recv_files()` under `read_batch`
    /// (`receiver.c:895-1148`): each recorded `NDX + iflags` row is read off
    /// the stream and obeyed. `NDX_DONE` advances the phase
    /// (`receiver.c:917-952`, `max_phase = protocol >= 29 ? 2 : 1`); a row
    /// without `ITEM_TRANSFER` is a metadata-only itemize record and is
    /// skipped (`receiver.c:994-1015`); a transfer row names the flist entry,
    /// and its recorded sum head describes the block layout the recorded
    /// `COPY` tokens reference (`receiver.c:537 read_sum_head` inside
    /// `receive_data`).
    ///
    /// The generator half still runs locally, exactly as upstream's forked
    /// generator does on `--read-batch` (`main.c:674-686`): directories,
    /// symlinks and specials are created, and metadata-only fixes for
    /// up-to-date entries are applied - and its requests decide which recorded
    /// updates are applied (`receiver.c:1054-1067`).
    pub(in crate::receiver) fn run_replay<
        R: Read,
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &mut self,
        reader: crate::reader::ServerReader<R>,
        writer: &mut W,
    ) -> io::Result<TransferStats> {
        let _t = PhaseTimer::new("receiver-transfer-replay");
        // Buffer itemize rows so the generator-half's speculative local rows can
        // be dropped below and only the recorded stream's authoritative rows are
        // flushed, in flist-index order (like run_pipelined). Under a custom
        // `--out-format` the buffered rows are metadata events drained by the
        // dispatch after this returns.
        self.defer_itemize = true;
        let skip_writes = self.config.flags.skip_dest_writes();
        self.replay_stage = ReplayStage::FileList;
        let mut reader = reader;
        let reader = &mut reader;
        let (file_count, setup) = self.setup_transfer(reader, writer)?;

        // upstream: main.c:1560-1568 - a client handed an empty list skips
        // do_recv() entirely; same gate as the network drivers.
        if self.is_empty_client_flist(file_count) {
            return self.finish_empty_client_flist(reader, writer);
        }

        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE));
        let PipelineSetup {
            dest_dir,
            metadata_opts,
            acl_cache,
            acl_id_map,
            #[cfg(unix)]
            sandbox,
            ..
        } = &setup;
        debug_log!(Recv, 1, "recv_files({}) starting", file_count);
        let mut failed_dirs = crate::receiver::directory::FailedDirectories::new();
        let mut generated_segments = 0usize;
        // upstream: main.c:674-683 - the replaying generator writes every index
        // it wants to `batch_gen_fd`, and receiver.c:819-850 gen_wants_ndx()
        // reads them back to decide each recorded row.
        let mut wanted = GeneratorWants::default();
        let (mut metadata_errors, mut stats) = if inc_recurse {
            // upstream: under INC_RECURSE the replaying generator takes each
            // file list as it arrives (generator.c:3307-3378), and the recorded
            // stream carries the sub-lists among the data rows wherever the
            // sender's lookahead put them (sender.c:572-604). The generator
            // half therefore runs per list: the initial list now, each later
            // one as the row loop below receives it.
            let mut metadata_errors = Vec::new();
            let mut stats = TransferStats {
                files_listed: file_count,
                entries_received: file_count as u64,
                ..Default::default()
            };
            self.generate_replay_segments(
                &mut generated_segments,
                &setup,
                &mut failed_dirs,
                writer,
                &mut metadata_errors,
                &mut stats,
                &mut wanted,
            )?;
            (metadata_errors, stats)
        } else {
            let (num_dirs, num_symlinks, num_devices, num_specials) = self.file_type_counts();
            let mut stats = TransferStats {
                files_listed: file_count,
                num_dirs,
                num_symlinks,
                num_devices,
                num_specials,
                entries_received: file_count as u64,
                io_error: self.flist_reader_io_error() | self.flist_io_error,
                ..Default::default()
            };

            // upstream: generator.c:3290-3291 - the --delete-before pass ends
            // before generate_files() makes the first directory. A directory
            // made below a kept symlink would be extraneous where it lies.
            if self.delete_pass_is_early() && self.config.deletion.delete_before {
                self.run_receiver_delete_pass(
                    super::DeletePassPhase::Early,
                    dest_dir,
                    #[cfg(unix)]
                    sandbox.as_ref(),
                    writer,
                    &mut stats,
                )?;
            }

            // Generator half: create directories, symlinks and specials, then the
            // quick-check walk that applies metadata-only fixes for up-to-date
            // entries. upstream runs the real generator locally on --read-batch
            // (main.c:674-686); only its outbound requests go to the dead pipe.
            let mut metadata_errors = self.create_directories(
                dest_dir,
                metadata_opts,
                acl_cache.as_ref(),
                acl_id_map.as_deref(),
                &mut failed_dirs,
                writer,
                #[cfg(unix)]
                sandbox.as_deref(),
            )?;
            self.ensure_relative_parents(
                dest_dir,
                #[cfg(unix)]
                sandbox.as_deref(),
                &failed_dirs,
                writer,
            );
            #[cfg(unix)]
            self.create_symlinks(dest_dir, sandbox.as_deref(), writer)?;
            #[cfg(not(unix))]
            self.create_symlinks(dest_dir, writer)?;
            #[cfg(unix)]
            self.create_specials(
                dest_dir,
                acl_cache.as_ref(),
                acl_id_map.as_deref(),
                sandbox.as_deref(),
                writer,
            )?;
            #[cfg(not(unix))]
            self.create_specials(dest_dir, writer)?;
            self.process_missing_args_sentinels(
                dest_dir,
                #[cfg(unix)]
                sandbox.as_deref(),
                writer,
            )?;

            stats.io_error |= self.flist_reader_io_error() | self.flist_io_error;

            // upstream: generator.c:3290-3295 - --delete-during and the
            // --delete-delay decision belong to the walk; the late modes finish
            // below, exactly as in the network drivers (pipelined.rs).
            if self.delete_pass_is_early() && !self.config.deletion.delete_before {
                self.run_receiver_delete_pass(
                    super::DeletePassPhase::Early,
                    dest_dir,
                    #[cfg(unix)]
                    sandbox.as_ref(),
                    writer,
                    &mut stats,
                )?;
            }

            // Quick-check walk: metadata-only fixes for identical files
            // (upstream generator.c:2726 set_file_attrs) and the request list
            // the row loop consults.
            let requested = self.build_files_to_transfer(
                writer,
                dest_dir,
                #[cfg(unix)]
                sandbox.as_deref(),
                metadata_opts,
                Some(&failed_dirs),
                &mut metadata_errors,
                &mut stats,
                acl_cache.as_ref(),
                acl_id_map.as_deref(),
            )?;
            self.no_transfer_itemize.borrow_mut().clear();
            // The generator half above itemizes against the LOCAL quick-check (it
            // classifies which files it would transfer), but on a replay the
            // recorded stream - not the local plan - decides what is itemized and
            // transferred (upstream drives itemize off the stream iflags:
            // receiver.c:993 maybe_log_item for non-transfer rows, receiver.c:1424
            // log_item for transfer rows). Drop the speculative rows so only the
            // recorded rows emitted in the loop below survive; this is the itemize
            // counterpart of the no_transfer_itemize clear above.
            self.itemize_rows.borrow_mut().clear();
            self.event_rows.borrow_mut().clear();
            self.request_replay_updates(requested, &setup, writer, &mut wanted)?;
            (metadata_errors, stats)
        };
        let mut ndx_read_codec = create_ndx_codec(self.protocol.as_u8());

        // upstream: compat.c:418-420 getenv_nstr() pins every batch to the zlib
        // codec, carried on the compact `-z` flag; there is no negotiated
        // vstring on a replay (compat.c:822 do_negotiated_strings = 0).
        let compression = if self.config.flags.compress {
            Some(protocol::CompressionAlgorithm::Zlib)
        } else {
            self.negotiated_algorithms.map(|n| n.compression)
        };
        let mut token_reader = TokenReader::new(compression, u32::from(self.protocol.as_u8()))?;
        // Trailing whole-file digest length of a recorded delta, for rows whose
        // data is discarded rather than applied.
        let discard_digest_len = ChecksumVerifier::new(
            self.negotiated_algorithms.as_ref(),
            self.protocol,
            self.checksum_seed,
            self.compat_flags.as_ref(),
        )
        .digest_len();
        let mut skip_notice: Vec<u8> = Vec::new();
        let mut redo = BatchRedo::default();
        let mut missed: Vec<usize> = Vec::new();

        self.replay_stage = ReplayStage::WrittenRows;
        if skip_writes {
            self.replay_stage = ReplayStage::Rows;
            self.replay_listed_lists = self.ndx_segments.len();
            // upstream: receiver.c:993 and :1064-1072 - rows and skip notices
            // appear in the order they are read.
            self.defer_itemize = false;
        }
        // upstream: receiver.c:987-989 - without `do_xfers` the recorded xattr
        // values are not read; what they hold is taken for the next row.
        let read_xattrs = self.config.flags.xattrs && !self.config.flags.dry_run;
        let want_xattr_optim = self.protocol.as_u8() >= 31
            && self.compat_flags.is_some_and(|f| {
                !f.contains(protocol::CompatibilityFlags::AVOID_XATTR_OPTIMIZATION)
            });

        let mut files_transferred = 0usize;
        let mut transferred_file_size = 0u64;
        let mut bytes_received = 0u64;
        let mut literal_data = 0u64;
        let mut matched_data = 0u64;

        // upstream: receiver.c:872 - max_phase = protocol >= 29 ? 2 : 1.
        let max_phase: i32 = if self.protocol.as_u8() >= 29 { 2 } else { 1 };
        let mut phase: i32 = 0;

        // upstream: receiver.c:949-960 - with INC_RECURSE each NDX_DONE frees
        // the oldest list still held and, while another remains, does not
        // advance the phase. The lists counted are those received so far: the
        // recording sender echoes a DONE as each list is freed, which can be
        // before the later sub-lists arrive (sender.c:582-602).
        let mut freed_lists = 0usize;
        let mut gap_heads = self.gap_ndx_heads();

        loop {
            // No decline can arrive here: a batch records only the data bytes
            // read_buf() returns (io.c:2303-2305), never a MSG_NO_SEND frame.
            let row = crate::receiver::ndx_stream::read_ndx_and_attrs(
                reader,
                &mut ndx_read_codec,
                self,
                read_xattrs,
                want_xattr_optim,
            )?;
            // A sub-list read with this row is generated before the row is
            // obeyed, as upstream's generator handles a list ahead of its data.
            if inc_recurse && generated_segments < self.ndx_segments.len() {
                self.generate_replay_segments(
                    &mut generated_segments,
                    &setup,
                    &mut failed_dirs,
                    writer,
                    &mut metadata_errors,
                    &mut stats,
                    &mut wanted,
                )?;
                gap_heads = self.gap_ndx_heads();
            }
            let Some((ndx, attrs)) = row else {
                // upstream: receiver.c:923-939 - a done list passes every
                // request still unread in it.
                self.replay_listed_lists = self.ndx_segments.len();
                if inc_recurse && freed_lists < self.ndx_segments.len() {
                    wanted.pass_below(self.segment_end(freed_lists), &mut missed);
                    self.report_no_batched_updates(writer, &mut missed, false)?;
                    freed_lists += 1;
                    if skip_writes {
                        self.replay_freed_lists = freed_lists;
                    }
                    if freed_lists < self.ndx_segments.len() {
                        continue;
                    }
                } else if !inc_recurse {
                    wanted.pass_below(self.file_list.len(), &mut missed);
                    self.report_no_batched_updates(writer, &mut missed, false)?;
                }
                if phase == 0 {
                    wanted.settle_hlinks(&mut missed);
                    self.report_no_batched_updates(writer, &mut missed, false)?;
                }
                // upstream: receiver.c:944-949 - NDX_DONE advances the phase;
                // the loop ends once phase > max_phase.
                phase += 1;
                if phase > max_phase {
                    break;
                }
                debug_log!(Recv, 1, "recv_files phase={}", phase);
                continue;
            };

            // upstream: receiver.c:961-971 - a row naming a cleared entry ends
            // the run. The recording receiver could name what this one cannot.
            if !self.ndx_is_active(ndx) {
                return Err(crate::receiver::ndx_stream::cleared_file_index(ndx));
            }

            if attrs.iflags & SenderAttrs::ITEM_TRANSFER == 0 {
                // upstream: receiver.c:993 maybe_log_item(file, iflags, ...) - a
                // metadata-only itemize row carries no data payload; the local
                // generator half already applied the attribute fixes, so the row
                // is only itemized and consumed. The recorded iflags are
                // authoritative, so re-emit the row here from them. A row may
                // name a segment's parent directory on the segment's gap NDX
                // `ndx_start - 1` (generator.c:3324), which receiver.c:954-961
                // resolves from dir_flist; when the index resolves to neither
                // there is nothing to itemize, so it is only consumed.
                if let Some(flat_idx) = self
                    .wire_to_flat_ndx(ndx)
                    .or_else(|| gap_heads.get(&ndx).copied())
                {
                    let entry = self.file_list[flat_idx].clone();
                    self.count_unwritten_creation(&attrs, &entry);
                    self.apply_non_transfer_echo(
                        writer,
                        dest_dir,
                        metadata_opts,
                        &entry,
                        &attrs,
                        &mut metadata_errors,
                    );
                    let iflags = crate::generator::ItemFlags::from_raw(u32::from(attrs.iflags));
                    self.emit_or_record_named_itemize(
                        writer,
                        flat_idx,
                        &iflags,
                        &entry,
                        attrs.xname.as_deref(),
                    )?;
                    self.report_refused_echo_attrs(writer, &entry, &attrs)?;
                }
                continue;
            }

            let Some(flat_idx) = self.wire_to_flat_ndx(ndx) else {
                // upstream: rsync.c:441-449 - the gap index of a list is no
                // regular file.
                return Err(crate::receiver::ndx_stream::non_regular_transfer_request(
                    ndx,
                    crate::receiver::ndx_stream::StreamRole::Receiver,
                ));
            };
            let file_entry = self.file_list[flat_idx].clone();
            let relative_path = file_entry.path();

            // upstream: receiver.c:1016-1020 - phase 2 carries no transfers.
            if phase == 2 {
                return Err(protocol::protocol_violation(
                    "got transfer request in phase 2 [receiver]",
                ));
            }
            // upstream: receiver.c:1022-1067 - a row for a file already obeyed
            // is a resend, decided by we_want_redo(); any other row by
            // gen_wants_ndx(). An update not asked for still counts as
            // transferred, is announced, and has its data discarded; the
            // destination is left alone.
            let redoing = redo.was_sent(flat_idx);
            let wants = if redoing {
                redo.take(flat_idx, &mut missed)
            } else {
                self.replay_listed_lists = self.ndx_segments.len();
                wanted.take(flat_idx, &file_entry, &mut missed)
            };
            self.report_no_batched_updates(writer, &mut missed, redoing)?;
            if !redoing {
                self.count_unwritten_creation(&attrs, &file_entry);
            }
            if !wants {
                redo.mark_sent(flat_idx);
                files_transferred += 1;
                transferred_file_size += file_entry.size();
                skip_notice.clear();
                skip_notice.extend_from_slice(if redoing {
                    b"(Skipping batched update for resend of \"".as_slice()
                } else {
                    b"(Skipping batched update for \"".as_slice()
                });
                skip_notice.extend_from_slice(relative_path.as_os_str().as_encoded_bytes());
                skip_notice.extend_from_slice(b"\")\n");
                self.emit_info_bytes(writer, &skip_notice)?;
                let discarded = discard_recorded_update(
                    reader,
                    &mut token_reader,
                    self.protocol.as_u8(),
                    discard_digest_len,
                )?;
                literal_data += discarded.literal_bytes;
                matched_data += discarded.matched_bytes;
                continue;
            }

            // upstream: receiver.c:1071-1076 - without do_xfers the row is
            // logged and its data drained off the batch, before anything is
            // backed up, opened or written. The file is not marked as sent
            // there, so a recorded resend of it is skipped as unrequested.
            if self.config.flags.skip_dest_writes() {
                files_transferred += 1;
                transferred_file_size += file_entry.size();
                self.log_replayed_transfer(writer, flat_idx, &attrs, &file_entry)?;
                let discarded = discard_recorded_update(
                    reader,
                    &mut token_reader,
                    self.protocol.as_u8(),
                    discard_digest_len,
                )?;
                literal_data += discarded.literal_bytes;
                matched_data += discarded.matched_bytes;
                continue;
            }

            // upstream: receiver.c:1142-1148 - a transfer row must name a
            // regular file.
            if !file_entry.is_file() {
                return Err(protocol::protocol_violation(format!(
                    "recorded transfer for non-regular file {}",
                    relative_path.display()
                )));
            }

            let file_path = if relative_path.as_os_str() == "." {
                dest_dir.clone()
            } else {
                dest_dir.join(relative_path)
            };
            debug_log!(Recv, 1, "recv_files({})", relative_path.display());

            // upstream: receiver.c:495 receive_data() begins with
            // read_sum_head(f_in) - the recorded head describes the block
            // layout the recorded COPY tokens reference.
            let sum_head = SumHead::read(reader)?;

            // The recorded sum head is the applicator's block layout; the
            // strong sums themselves are not needed to resolve COPY offsets.
            let layout_signature = sum_head.block_signature();

            // upstream: receiver.c:1356-1385 - under --inplace the destination
            // itself is opened (never truncated: it is the delta basis) and the
            // pre-image is backed up by copy first (generator.c:2763-2768);
            // otherwise a temp file is staged and renamed over it.
            let inplace = self.config.write.inplace;
            // A resend has its backup from the first row; the file now holds
            // what failed the check (generator.c check_for_finished_files()).
            if inplace && !redoing {
                self.backup_existing_dest_by_copy(
                    dest_dir,
                    &file_path,
                    metadata_opts,
                    #[cfg(unix)]
                    sandbox.as_deref(),
                )?;
            }
            // upstream: receiver.c:1087-1144 - the recorded fnamecmp_type names
            // the basis. It is resolved after the in-place backup above: a
            // FNAMECMP_BACKUP row's basis is that copy, which upstream's
            // generator makes before the receiver opens it (generator.c:2766).
            let basis_path = self
                .recorded_basis(&attrs, relative_path, &file_path, dest_dir)?
                .unwrap_or_else(|| file_path.clone());
            #[cfg(unix)]
            let basis_file = open_usable_basis(sandbox.as_deref(), dest_dir, &basis_path);
            #[cfg(not(unix))]
            let basis_file =
                usable_basis(&basis_path).and_then(|path| fast_io::open_basis_nofollow(&path).ok());
            let basis_path = basis_file.as_ref().map(|_| basis_path);
            let open_result = if inplace {
                open_inplace_dest(
                    &file_path,
                    relative_path,
                    dest_dir,
                    #[cfg(unix)]
                    sandbox.as_deref(),
                )
                .map(|file| (file, TempFileGuard::keep_dest(file_path.clone())))
            } else {
                // upstream: receiver.c:1392-1395 records the temp with
                // cleanup_set() as it opens it; the abort sweep unlinks it
                // (cleanup.c:219-220), and no temp is opened after the sweep.
                CleanupManager::global().create_swept_temp(
                    || {
                        #[cfg(unix)]
                        let staged = open_tmpfile_sandboxed(
                            &file_path,
                            self.config.temp_dir.as_deref(),
                            sandbox.as_ref(),
                            Some(dest_dir.as_path()),
                        );
                        #[cfg(not(unix))]
                        let staged = open_tmpfile(&file_path, self.config.temp_dir.as_deref());
                        staged
                    },
                    |(_, guard)| guard.swept_unlink(),
                )
            };

            // upstream: receiver.c:1093-1100 - a failed open drains this
            // file's delta off the stream and continues (see sync.rs for the
            // full rationale).
            let (file, mut temp_guard) = match open_result {
                Ok(pair) => pair,
                Err(open_err) if crate::shared::is_signal_shutdown(&open_err) => {
                    return Err(open_err);
                }
                Err(open_err) => {
                    token_reader.reset();
                    crate::delta_apply::discard_delta_stream(
                        reader,
                        &mut token_reader,
                        sum_head.layout(),
                        discard_digest_len,
                    )?;
                    // upstream: receiver.c:1387 "open %s failed" (inplace) vs
                    // receiver.c:487 "mkstemp %s failed" (temp file).
                    let what = if inplace { "open" } else { "mkstemp" };
                    metadata_errors.push((file_path, format!("{what} failed: {open_err}")));
                    self.flist_io_error |= crate::generator::io_error_flags::IOERR_GENERAL;
                    continue;
                }
            };
            if !inplace {
                temp_guard.mark_registered();
            }

            let file_verifier = ChecksumVerifier::new(
                self.negotiated_algorithms.as_ref(),
                self.protocol,
                self.checksum_seed,
                self.compat_flags.as_ref(),
            );

            let config = crate::delta_apply::DeltaApplyConfig {
                sparse: self.config.flags.sparse,
                writer_kind: crate::delta_apply::BasisWriterKind::Standard,
                cow_policy: fast_io::CowPolicy::Auto,
            };

            token_reader.reset();

            // upstream: receiver.c:1297-1298 - a block already at its offset
            // in the file being rewritten is skipped, as skip_matched() does.
            let updating_basis = crate::transfer_ops::updates_basis_in_place(
                false,
                self.config.write.inplace,
                attrs.fnamecmp_type == Some(protocol::FnameCmpType::Backup),
                basis_path.as_deref(),
                file_path.as_path(),
            );
            // upstream: receiver.c:551-572 - under --append the recorded sum
            // head's flength is the kept prefix; the tail is written after it.
            // A redo row runs with append_mode negated (receiver.c:1023-1031).
            let append_offset = if self.config.flags.append && !redoing {
                sum_head.flength()
            } else {
                0
            };
            let mut applicator = crate::delta_apply::DeltaApplicator::with_basis_file(
                file,
                &config,
                file_verifier,
                layout_signature.as_ref(),
                basis_file,
            )?
            .with_updating_basis(updating_basis)
            .starting_at(append_offset, self.config.flags.append_verify)?;

            // upstream: receiver.c:643-647 - a match token with no basis is a
            // protocol error naming the file, as on the network receiver.
            crate::delta_apply::apply_delta_stream(reader, &mut applicator, &mut token_reader)
                .map_err(|error| {
                    if crate::delta_apply::BlockMatchWithoutBasis::is(&error) {
                        // full_fname() prefixes upstream's absolute curr_dir.
                        let root =
                            std::path::absolute(dest_dir).unwrap_or_else(|_| dest_dir.clone());
                        crate::transfer_ops::block_match_without_basis(
                            &self.full_fname(relative_path, Some(&root)),
                        )
                    } else {
                        error
                    }
                })?;
            let (file, result) = match applicator.finish(reader, None) {
                Ok(done) => done,
                Err(e) => {
                    let failure = e.downcast::<crate::delta_apply::VerificationFailure>()?;
                    // upstream: receiver.c:1502-1538 - the update is
                    // discarded (dropping the guard unlinks the temp; an
                    // in-place update is retained), the file is queued for a
                    // recorded resend unless this row was one, and the run
                    // goes on.
                    redo.mark_sent(flat_idx);
                    let result = failure.result;
                    self.record_touched_blocks(result.touched_blocks_4k);
                    bytes_received += result.literal_bytes;
                    literal_data += result.literal_bytes;
                    matched_data += result.bytes_written.saturating_sub(result.literal_bytes);
                    files_transferred += 1;
                    transferred_file_size += file_entry.size();
                    self.report_failed_verification(writer, relative_path, redoing, inplace)?;
                    if !redoing {
                        redo.queue.push_back(flat_idx);
                    }
                    continue;
                }
            };
            redo.mark_sent(flat_idx);
            self.record_touched_blocks(result.touched_blocks_4k);

            if let Some(final_pos) = result.final_pos {
                let expected_size = file_entry.size();
                if final_pos != expected_size {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "sparse file size mismatch for {file_path:?}: \
                             expected {expected_size} bytes, got {final_pos} bytes {}{}",
                            crate::role_trailer::error_location!(),
                            crate::role_trailer::receiver(),
                        ),
                    ));
                }
            }

            let literal_bytes = result.literal_bytes;

            // upstream: receiver.c:696-704 receive_data() - an in-place write
            // truncates the destination to the end offset it reconstructed
            // (the kept prefix plus the bytes written); a failure is
            // reported, not fatal.
            if inplace
                && result.final_pos.is_none()
                && let Err(e) = file.set_len(append_offset + result.bytes_written)
            {
                metadata_errors.push((file_path.clone(), format!("ftruncate failed: {e}")));
            }

            if self.config.write.fsync {
                file.sync_all().map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!(
                            "fsync failed for {file_path:?}: {e} {}{}",
                            crate::role_trailer::error_location!(),
                            crate::role_trailer::receiver()
                        ),
                    )
                })?;
            }
            // upstream: receiver.c:1454-1458 - a failed close is fatal,
            // exit_cleanup(RERR_FILEIO).
            crate::disk_commit::close_received_file(Some(file), temp_guard.path())?;

            if !inplace {
                // upstream: generator.c:2762-2768 - read_batch with make_backups>0
                // still resolves the backup name and preserves the pre-image before
                // the destination is overwritten. Routed through the same
                // commit-tier owner the network commit uses (see
                // `ReceiverContext::backup_existing_dest`).
                self.backup_existing_dest(
                    dest_dir,
                    &file_path,
                    metadata_opts,
                    #[cfg(unix)]
                    sandbox.as_deref(),
                )?;

                // Commit: rename the temp file over the destination through
                // directory descriptors, never by path: the destination side is
                // anchored on the sandbox and an absolute `--temp-dir` side takes
                // the ownership walk (syscall.c:2460-2475 do_rename_at()). A
                // `--temp-dir` on another filesystem takes robust_rename's copy
                // fallback (util1.c:730).
                #[cfg(unix)]
                crate::robust_rename::robust_rename(
                    crate::robust_rename::CommitAnchor {
                        sandbox: sandbox.as_deref(),
                        root: dest_dir,
                        fsync: self.config.write.fsync,
                    },
                    temp_guard.path(),
                    &file_path,
                    None,
                    |old, new| {
                        let old_rel = old.strip_prefix(dest_dir).unwrap_or(old);
                        fast_io::renameat_via_sandbox_or_fallback(
                            sandbox.as_deref(),
                            dest_dir,
                            old_rel,
                            old,
                            dest_dir,
                            relative_path,
                            new,
                            true,
                        )
                    },
                )?;
                #[cfg(not(unix))]
                if let Some(rename_result) =
                    fast_io::try_rename_via_io_uring(temp_guard.path(), &file_path)
                {
                    rename_result?;
                } else {
                    #[cfg(windows)]
                    {
                        crate::temp_guard::commit_rename_no_follow(temp_guard.path(), &file_path)?;
                    }
                    #[cfg(all(not(unix), not(windows)))]
                    {
                        std::fs::rename(temp_guard.path(), &file_path)?;
                    }
                }
                CleanupManager::global().unregister_temp_file(temp_guard.path());
                temp_guard.keep();
            }

            if let Err(meta_err) =
                apply_metadata_with_cached_stat(&file_path, &file_entry, metadata_opts, None)
            {
                metadata_errors.push((file_path.clone(), meta_err.to_string()));
            } else if let Some(xattr_list) = {
                // upstream: xattrs.c:782-797 recv_xattr_request() - the full
                // values the row carried under ITEM_REPORT_XATTR replace the
                // digests the file list holds for them.
                self.record_xattr_values(&file_entry, &attrs.xattr_values);
                self.resolve_xattr_list(&file_entry)
            } {
                let xattr_list = &xattr_list;
                let filter = self.xattr_name_filter().map(|set| {
                    move |name: &str| set.xattr_name_allowed(name, filters::XattrSide::Receiver)
                });
                let filter_ref = filter.as_ref().map(|f| f as &dyn Fn(&str) -> bool);
                if let Err(e) = crate::receiver::apply_xattr_list(
                    &file_path,
                    xattr_list,
                    true,
                    Some(&file_path),
                    filter_ref,
                    Some(dest_dir.as_path()),
                    self.config.am_root(),
                ) {
                    metadata_errors.push((file_path.clone(), e.to_string()));
                }
            }

            if let Err(acl_err) = apply_acls_from_receiver_cache(
                &file_path,
                &file_entry,
                acl_cache.as_ref(),
                acl_id_map.as_deref(),
                !file_entry.is_symlink(),
                Some(dest_dir.as_path()),
                self.config.fake_super,
            ) {
                metadata_errors.push((file_path.clone(), acl_err.to_string()));
            }

            self.log_replayed_transfer(writer, flat_idx, &attrs, &file_entry)?;

            // upstream: hlink.c:510-599 finish_hard_link() links a cluster to
            // the member that completed its transfer. Record the just-committed
            // member as this group's data-holder so create_hardlinks() links the
            // rest to the fresh payload. Which member the batch transferred is
            // stream-dictated - upstream (and oc, post the sorted-last fix) ships
            // it under the sorted-last FLAG_HLINK_LAST member, not necessarily
            // the sorted-first hlink_first one - so the source cannot be inferred
            // from disk presence (a stale pre-existing member would win).
            if file_entry.hlinked()
                && let Some(gnum) = file_entry.hardlink_idx()
                && let Some(tracker) = self.hardlink_tracker.as_mut()
            {
                let _ = tracker.record_leader(gnum, file_path);
            }

            bytes_received += literal_bytes;
            literal_data += literal_bytes;
            matched_data += result.bytes_written.saturating_sub(literal_bytes);
            files_transferred += 1;
            transferred_file_size += file_entry.size();
        }

        // upstream: generator.c:3131 finish_hard_link() itemizes each follower
        // before the phase's NDX_DONE, then the followers are linked.
        let mut ndx_write_codec = MonotonicNdxWriter::new(self.protocol.as_u8());
        // A replay has no sender to echo the rows, so the batches follow one
        // another without a read between them.
        let leaders = self.hardlink_leaders();
        let end = self.file_list.len();
        let mut next = 0;
        while next < end {
            #[cfg(unix)]
            let resume = self.emit_hardlink_follower_itemize(
                writer,
                ndx_write_codec.inner_mut(),
                &leaders,
                next..end,
                dest_dir,
                sandbox.as_deref(),
            )?;
            #[cfg(not(unix))]
            let resume = self.emit_hardlink_follower_itemize(
                writer,
                ndx_write_codec.inner_mut(),
                &leaders,
                next..end,
                dest_dir,
            )?;
            next = resume;
        }
        drop(leaders);

        #[cfg(unix)]
        self.create_hardlinks(dest_dir, sandbox.as_deref(), writer)?;
        #[cfg(not(unix))]
        self.create_hardlinks(dest_dir, writer)?;

        // Drain the recorded stream's accumulated io_error before the late
        // sweep consults `stats.io_error`, mirroring the network drivers
        // (pipelined.rs, upstream generator.c:365-372 gates delete_in_dir on the
        // global io_error). `take_io_error` is destructive and ORs, so the
        // second drain below folds in anything read during finalization without
        // double-counting.
        let sender_io_error = reader.take_io_error();

        // upstream: generator.c:3449-3472 - a replay's generator also ends with
        // the late sweep, the --max-delete report and touch_up_dirs().
        self.run_late_delete_and_touch_up(
            sender_io_error,
            dest_dir,
            #[cfg(unix)]
            sandbox.as_ref(),
            writer,
            &mut stats,
            &failed_dirs,
        )?;

        // upstream: generator.c:2016-2022 - under --list-only the replaying
        // generator lists every entry instead of generating it.
        if self.config.flags.list_only {
            self.list_only_rows = self.collect_list_only_entries_in_range(0..self.file_list.len());
            self.publish_list_only_entries(&mut stats, writer)?;
        }

        // Flush any buffered `-v` names then the deferred itemize rows in
        // flist-index order before the goodbye handshake, matching run_pipelined.
        // Under a custom `--out-format` the rows are metadata events left in
        // `event_rows` for the dispatch to drain and render (batch.rs).
        self.flush_names_all()?;
        self.flush_itemize_rows(writer)?;

        self.finalize_replay(reader, writer, &mut ndx_read_codec)?;

        stats.io_error |= reader.take_io_error();
        if inc_recurse {
            // The list is complete only now that every sub-list has arrived.
            let (num_dirs, num_symlinks, num_devices, num_specials) = self.file_type_counts();
            stats.num_dirs = num_dirs;
            stats.num_symlinks = num_symlinks;
            stats.num_devices = num_devices;
            stats.num_specials = num_specials;
            // upstream: flist.c recv_file_list() counts every received entry,
            // sub-lists included, into stats.num_files.
            stats.files_listed = self.file_list.len();
            stats.entries_received = self.file_list.len() as u64;
            stats.io_error |= self.flist_reader_io_error() | self.flist_io_error;
        }
        stats.got_xfer_error = reader.xfer_error_count() > 0
            || logging::xfer_error_reported()
            || self.got_xfer_error.get();
        stats.files_transferred = files_transferred;
        stats.transferred_file_size = transferred_file_size;
        stats.bytes_received = bytes_received;
        stats.literal_data = literal_data;
        stats.matched_data = matched_data;
        // upstream: main.c:388-398 handle_stats() - the replaying client takes
        // the byte counters and file-list times from the recorded trailer,
        // with read and write swapped as on any client receiver.
        if let Some(sender) = self.sender_stats.as_ref() {
            stats.bytes_sent = sender.total_read;
            stats.bytes_received = sender.total_written;
            stats.flist_buildtime_ms = sender.flist_buildtime_ms.unwrap_or(0);
            stats.flist_xfertime_ms = sender.flist_xfertime_ms.unwrap_or(0);
        }
        stats.touched_blocks_4k = self.touched_blocks_4k;
        stats.total_source_bytes = self.total_source_size();
        if !metadata_errors.is_empty() {
            stats.io_error |= crate::generator::io_error_flags::IOERR_GENERAL;
        }
        stats.metadata_errors = metadata_errors;
        if self.dest_root == crate::receiver::dest_root::DestRoot::Created {
            self.record_created(protocol::flist::FileType::Directory.to_mode_bits());
        }
        stats.created_stats = self.created_stats.get();
        stats.delete_stats = self.effective_del_stats();

        Ok(stats)
    }

    /// Runs the replay's generator half over every file list received since
    /// the last call, one list at a time, in the order the streaming network
    /// driver walks a segment.
    ///
    /// The generator half's itemize rows are speculative - the recorded rows
    /// rule a replay - so each list's are dropped again here, leaving the
    /// recorded rows already buffered by the row loop untouched.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:3307-3378` - each list's directory, `delete_in_dir()`,
    ///   then `recv_generator()` over its entries, as the list arrives.
    /// - `main.c:674-683` - on `--read-batch` that generator runs locally and
    ///   writes the indices it wants to `batch_gen_fd`, which the receiver
    ///   reads back; each list's requests are added to `wanted`.
    #[allow(clippy::too_many_arguments)]
    fn generate_replay_segments<W: Write + crate::writer::MsgInfoSender + ?Sized>(
        &mut self,
        generated: &mut usize,
        setup: &PipelineSetup,
        failed_dirs: &mut crate::receiver::directory::FailedDirectories,
        writer: &mut W,
        metadata_errors: &mut Vec<(std::path::PathBuf, String)>,
        stats: &mut TransferStats,
        wanted: &mut GeneratorWants,
    ) -> io::Result<()> {
        let walk_dirs = !self.config.flags.skip_dest_writes();
        let defer_recorded_rows = std::mem::replace(&mut self.defer_itemize, true);
        while *generated < self.ndx_segments.len() {
            let segment_idx = *generated;
            *generated += 1;
            let range = self.ndx_segments[segment_idx].0..self.segment_end(segment_idx);
            // The rows already buffered are recorded ones; set them aside so
            // this list's speculative rows land in empty buffers and are
            // dropped, then put them back.
            let recorded_rows = std::mem::take(&mut *self.itemize_rows.borrow_mut());
            let recorded_events = std::mem::take(&mut *self.event_rows.borrow_mut());
            let recorded_no_transfer = std::mem::take(&mut *self.no_transfer_itemize.borrow_mut());
            stats.io_error |= self.list_io_error_at(segment_idx) | self.flist_io_error;
            let head = if walk_dirs {
                self.segment_root_head(segment_idx)
            } else {
                None
            };
            if let Some(flist_idx) = head {
                self.walk_streamed_directory(flist_idx, setup, &mut *writer, failed_dirs, stats)?;
            }
            self.delete_in_segment(
                segment_idx,
                &setup.dest_dir,
                #[cfg(unix)]
                setup.sandbox.as_ref(),
                failed_dirs,
                writer,
                stats,
            )?;
            if walk_dirs {
                for flist_idx in range.clone() {
                    if head != Some(flist_idx) && self.file_list[flist_idx].is_dir() {
                        self.walk_streamed_directory(
                            flist_idx,
                            setup,
                            &mut *writer,
                            failed_dirs,
                            stats,
                        )?;
                    }
                }
            }
            self.run_segment_post_passes(range.clone(), setup, failed_dirs, writer)?;
            let walked = self.build_files_to_transfer_in_range(
                range,
                writer,
                &setup.dest_dir,
                #[cfg(unix)]
                setup.sandbox.as_deref(),
                &setup.metadata_opts,
                Some(failed_dirs),
                metadata_errors,
                stats,
                setup.acl_cache.as_ref(),
                setup.acl_id_map.as_deref(),
            );
            *self.itemize_rows.borrow_mut() = recorded_rows;
            *self.event_rows.borrow_mut() = recorded_events;
            *self.no_transfer_itemize.borrow_mut() = recorded_no_transfer;
            self.request_replay_updates(walked?, setup, writer, wanted)?;
        }
        self.defer_itemize = defer_recorded_rows;
        Ok(())
    }

    /// The part of the `--list-only` listing that is out when a replay fails.
    ///
    /// Upstream's receiver holds back the sub-lists it forwards until it next
    /// asks for the generator's requests, which it does for each transfer row
    /// and before it frees a list; `MSG_FLUSH` on the way out leaves them
    /// behind. A list that arrives with the row that is refused is therefore
    /// never listed. The refill of upstream's 32 KiB read buffer flushes them
    /// too; that is not followed here, so a larger batch may list more there.
    ///
    /// A directory is listed at the head of its own sub-list, so one whose
    /// sub-list was not handed over is left out.
    ///
    /// upstream: receiver.c:819-829 gen_wants_ndx(), io.c:2494-2505 io_flush(),
    /// cleanup.c:259-274; generator.c:1936-1943, :3317-3325.
    #[must_use]
    pub fn unfinished_listing(&self) -> Vec<crate::receiver::ListOnlyEntry> {
        if !self.config.flags.list_only || self.replay_listed_lists == 0 {
            return Vec::new();
        }
        let listed = &self.ndx_segments[..self.replay_listed_lists];
        let end = self.segment_end(self.replay_listed_lists - 1);
        let gap_heads = self.gap_ndx_heads();
        let heads: std::collections::HashSet<usize> = listed
            .iter()
            .filter_map(|&(_, ndx_start)| gap_heads.get(&(ndx_start - 1)).copied())
            .collect();
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE));
        let entries = (0..end)
            .filter(|idx| !inc_recurse || !self.file_list[*idx].is_dir() || heads.contains(idx))
            .flat_map(|idx| self.collect_list_only_entries_in_range(idx..idx + 1));
        self.in_generator_walk_order(entries).collect()
    }

    /// Adds the updates this destination asks for to `wanted`, out of the
    /// `candidates` one list's walk admitted.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2016-2022` - `--list-only` lists each entry and returns,
    ///   so no recorded update is asked for.
    /// - `generator.c:2724-2893` - a dry run requests exactly the files a real
    ///   run would.
    /// - `generator.c:2595-2623` - a directory in a file's way that cannot be
    ///   cleared is reported in a dry run too, and the file is not requested.
    fn request_replay_updates<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        mut candidates: Vec<(usize, PathBuf, u32)>,
        setup: &PipelineSetup,
        writer: &mut W,
        wanted: &mut GeneratorWants,
    ) -> io::Result<()> {
        if self.config.flags.list_only {
            return Ok(());
        }
        if self.config.flags.dry_run {
            self.retain_dry_run_transfers(&mut candidates, &setup.metadata_opts);
        }
        for (flat_idx, existing, _) in candidates {
            let entry = &self.file_list[flat_idx];
            if self.config.flags.dry_run
                && !self.dry_run_makes_way(
                    writer,
                    &existing,
                    entry.path(),
                    &setup.dest_dir,
                    #[cfg(unix)]
                    setup.sandbox.as_deref(),
                )?
            {
                continue;
            }
            wanted.request(flat_idx, entry);
        }
        Ok(())
    }

    /// Counts a recorded `ITEM_IS_NEW` row of a run that writes nothing.
    ///
    /// A real replay counts what its generator half creates; that half creates
    /// nothing here, so the recorded rows are the count, as they always are
    /// upstream.
    ///
    /// upstream: receiver.c:999-1013, :1043-1044 - both row kinds bump the created
    /// tallies whether or not `do_xfers` is set.
    fn count_unwritten_creation(&self, attrs: &SenderAttrs, entry: &protocol::flist::FileEntry) {
        if self.config.flags.skip_dest_writes()
            && u32::from(attrs.iflags) & crate::generator::ItemFlags::ITEM_IS_NEW != 0
        {
            self.record_created(entry.mode());
        }
    }

    /// Logs a transferred row the way the client names it: the itemize row
    /// when `-i` or `--out-format` asks for one, else the bare `-v` name.
    ///
    /// upstream: receiver.c:1424 `log_item(log_code, file, iflags, NULL)`, and
    /// :1072 for a dry run - every transferred row is logged locally, regardless
    /// of read_batch (generator.c:685's `!read_batch` guards only the wire
    /// itemize header). The recorded iflags carry the generator's itemize
    /// decision, unless the batch is older than protocol 29 and has none.
    /// rsync.c:868-873 names the file under `-v`.
    fn log_replayed_transfer<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        flat_idx: usize,
        attrs: &SenderAttrs,
        entry: &protocol::flist::FileEntry,
    ) -> io::Result<()> {
        let iflags = attrs.log_flags(self.protocol);
        self.emit_or_record_itemize(writer, flat_idx, &iflags, entry)?;
        if self.config.flags.verbose
            && self.config.connection.client_mode
            && !self.should_emit_itemize()
        {
            info_log!(Name, 1, "{}", entry.path().display());
        }
        Ok(())
    }

    /// Reports each requested update the recorded stream did not carry, and
    /// empties `missed`.
    ///
    /// upstream: receiver.c:785-798 no_batched_update() - an `FERROR_XFER`
    /// line per file, so the run ends with exit 23. Its `MSG_NO_SEND` under
    /// INC_RECURSE is not sent: it only tells upstream's forked generator to
    /// stop waiting for the file, and this replay's generator half has
    /// already finished with it. Deliberate deviation: on an INC_RECURSE
    /// replay rsync 3.5.2 hangs after reporting a requested file (not a
    /// resend); oc completes with exit 23.
    fn report_no_batched_updates<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        missed: &mut Vec<usize>,
        is_redo: bool,
    ) -> io::Result<()> {
        for flat_idx in missed.drain(..) {
            let mut line: Vec<u8> = Vec::new();
            line.extend_from_slice(if is_redo {
                b"(No batched update for resend of \"".as_slice()
            } else {
                b"(No batched update for \"".as_slice()
            });
            line.extend_from_slice(
                self.file_list[flat_idx]
                    .path()
                    .as_os_str()
                    .as_encoded_bytes(),
            );
            line.extend_from_slice(b"\")\n");
            self.emit_error_xfer_line(writer, &line)?;
        }
        Ok(())
    }

    /// Reports a recorded update whose whole-file checksum failed.
    ///
    /// upstream: receiver.c:1511-1533 - `WARNING: ... (may try again)` when
    /// `-v` or `%i` asks for it, or an unconditional `FERROR_XFER` `ERROR:`
    /// line on a resend. A replay keeps no partial file, so the update is
    /// "discarded" unless it was written in place.
    fn report_failed_verification<W: crate::writer::MsgInfoSender + ?Sized>(
        &self,
        writer: &mut W,
        name: &std::path::Path,
        redoing: bool,
        inplace: bool,
    ) -> io::Result<()> {
        let state = logging::VerifyFailure {
            redoing,
            read_batch: true,
            stdout_format_has_i: self.config.flags.info_flags.out_format_forwards_i,
            keep_partial: false,
            has_partial_path: false,
            partial_dir: false,
            inplace,
        };
        let Some((code, text)) = logging::verification_failure(name, state) else {
            return Ok(());
        };
        let line = format!("{text}\n");
        match code {
            logging::LogCode::ErrorXfer => self.emit_error_xfer_line(writer, &line),
            _ => self.emit_warning_line(writer, &line),
        }
    }

    /// Finalizes a replay after the phase `NDX_DONE`s have been consumed by
    /// the row loop: reads the recorded stats trailer, then completes the
    /// pipeline FSM.
    ///
    /// The network `finalize_transfer` cannot be reused here: its
    /// `exchange_phase_done` writes and reads the phase boundary markers
    /// itself, but a sender-driven loop has already consumed them, exactly as
    /// upstream's `recv_files()` does before `handle_stats()` runs
    /// (`main.c:1186-1197`, `main.c:388-395`).
    ///
    /// A replay that writes nothing then checks that the batch ends there
    /// ([`Self::expect_end_of_batch`]).
    fn finalize_replay<R: Read, W: Write + ?Sized>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        writer: &mut W,
        ndx_read_codec: &mut protocol::codec::NdxCodecEnum,
    ) -> io::Result<()> {
        self.pipeline
            .advance_to(crate::transfer_state::TransferPhase::Finalization)
            .map_err(crate::fsm_error)?;

        // upstream: main.c:384-395 - the client receiver reads the sender's
        // recorded byte counters from the trailer.
        if self.config.connection.client_mode {
            self.sender_stats = Some(self.receive_stats(reader)?);
        }
        if self.config.flags.skip_dest_writes() && self.protocol.as_u8() >= 29 {
            self.replay_stage = ReplayStage::Goodbye;
            self.expect_end_of_batch(reader, ndx_read_codec)?;
        }

        writer.flush()?;
        debug_log!(Recv, 1, "recv_files finished");

        self.pipeline
            .advance_to(crate::transfer_state::TransferPhase::Complete)
            .map_err(crate::fsm_error)?;
        Ok(())
    }

    /// Reads on after the statistics until the batch ends, which is how a
    /// replay finishes; anything but the recorded goodbye is refused.
    ///
    /// Bytes are left here when a dry run took skipped xattr values for rows
    /// and lost its place. Upstream makes this read on every replay from
    /// protocol 29 on. A replay that writes files leaves it out: it reads every
    /// row in full, and its files are in place by now.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1213-1223` - "This should only get stopped via a USR2 signal",
    ///   which the generator sends when it is done; the end of the batch only
    ///   makes the read wait for it (`kluge_around_eof`).
    /// - `main.c:978-1009` - `read_final_goodbye()`, which takes a second index
    ///   after an `NDX_DONE` from protocol 31 on.
    fn expect_end_of_batch<R: Read>(
        &mut self,
        reader: &mut crate::reader::ServerReader<R>,
        ndx_read_codec: &mut protocol::codec::NdxCodecEnum,
    ) -> io::Result<()> {
        let mut dones = if self.protocol.supports_extended_goodbye() {
            2
        } else {
            1
        };
        let line = loop {
            match crate::receiver::ndx_stream::read_ndx_and_attrs(
                reader,
                ndx_read_codec,
                self,
                false,
                false,
            ) {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
                Ok(Some((ndx, _))) => {
                    break format!("Invalid packet at end of run ({ndx}) [receiver]");
                }
                Ok(None) => dones -= 1,
            }
            if dones == 0 {
                break "Invalid packet at end of run [receiver]".to_owned();
            }
        };
        Err(protocol::protocol_violation(line))
    }

    /// The basis a recorded transfer row names, or `None` for the destination
    /// itself (`FNAMECMP_FNAME`).
    ///
    /// The recorded `fnamecmp_type` is the record-time generator's choice and
    /// rules the replay like every other recorded field: a delta made against a
    /// partial file or an alternate-basis file applies only to that file. Each
    /// arm is resolved against the replaying invocation's own options, as
    /// upstream's receiver resolves it against its globals, so a replay without
    /// the option that named the basis has no basis for that row.
    ///
    /// # Errors
    ///
    /// A basis-dir index past the replay's `--compare-dest` / `--copy-dest` /
    /// `--link-dest` list is a protocol violation (exit 2), as are the fuzzy
    /// refusals [`WireBasis::resolve`] reports.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:1087` - `partialptr = partial_dir ? partial_dir_fname(fname) : fname`
    /// - `receiver.c:1090-1098` - `FNAMECMP_FNAME`, `FNAMECMP_PARTIAL_DIR`, and
    ///   `FNAMECMP_BACKUP` via `get_backup_name()`
    /// - `receiver.c:1099-1135` - the fuzzy arms, then `basis_dir[fnamecmp_type]`
    ///   or `invalid basis_dir index` past `basis_dir_cnt`
    /// - `options.c:3052-3053` - `--delay-updates` without `--partial-dir` uses `.~tmp~`
    pub(in crate::receiver) fn recorded_basis(
        &self,
        attrs: &SenderAttrs,
        relative_path: &Path,
        file_path: &Path,
        dest_dir: &Path,
    ) -> io::Result<Option<PathBuf>> {
        use protocol::FnameCmpType;
        Ok(match attrs.fnamecmp_type {
            None | Some(FnameCmpType::Fname) => None,
            Some(FnameCmpType::PartialDir) => {
                let partial_dir = match self.config.partial_dir.as_deref() {
                    Some(dir) => Some(dir),
                    None if self.config.write.delay_updates => {
                        Some(Path::new(crate::disk_commit::DELAY_UPDATES_PARTIAL_DIR))
                    }
                    None => None,
                };
                partial_dir.and_then(|dir| crate::temp_guard::partial_dir_fname(file_path, dir))
            }
            Some(FnameCmpType::Backup) => Some(engine::compute_backup_path(
                dest_dir,
                file_path,
                None,
                self.config.backup_dir.as_deref(),
                std::ffi::OsStr::new(self.config.effective_backup_suffix()),
            )),
            Some(FnameCmpType::BasisDir(index)) => {
                let Some(basis_dir) = self.config.reference_directories.get(usize::from(index))
                else {
                    return Err(protocol::protocol_violation(format!(
                        "invalid basis_dir index: {index}."
                    )));
                };
                Some(basis_dir.path.join(relative_path))
            }
            Some(FnameCmpType::Fuzzy(_)) => WireBasis {
                entry_relative_path: relative_path,
                basis_dirs: &self.config.reference_directories,
                fuzzy_level: self.config.flags.fuzzy_level,
            }
            .resolve(attrs.fnamecmp_type, attrs.xname.as_deref(), file_path)?,
        })
    }
}

/// Reads one recorded update - its sum head, tokens and whole-file digest - and
/// drops it, leaving the batch at the next row.
///
/// upstream: receiver.c:731-734 `discard_receive_data()`.
fn discard_recorded_update<R: Read>(
    reader: &mut R,
    token_reader: &mut TokenReader,
    protocol_version: u8,
    digest_len: usize,
) -> io::Result<crate::delta_apply::DiscardedDelta> {
    let sum_head = SumHead::read_echoed(reader, protocol_version, digest_len as u32)?;
    token_reader.reset();
    crate::delta_apply::discard_recorded_delta(reader, token_reader, sum_head.layout(), digest_len)
}

/// Opens the replay destination for an in-place write, anchored beneath the
/// destination sandbox when one is held.
///
/// upstream: receiver.c:1356-1385 - the three-arm in-place open; never
/// truncates, since the destination is the delta basis.
fn open_inplace_dest(
    file_path: &std::path::Path,
    relative_path: &std::path::Path,
    dest_dir: &std::path::Path,
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        fast_io::open_inplace_output_via_sandbox_or_fallback(
            sandbox,
            dest_dir,
            relative_path,
            file_path,
            false,
        )
    }
    #[cfg(not(unix))]
    {
        let _ = (relative_path, dest_dir);
        fast_io::open_inplace_output(file_path, false, fast_io::InplaceResolution::Direct)
    }
}

/// The batch stream of a `--read-batch` replay, stopped by the first shutdown
/// signal.
///
/// upstream: rsync.c:921-927 `sig_int()` - a process that is neither
/// `am_server` nor `am_receiver` calls `exit_cleanup(RERR_SIGNAL)` on the first
/// signal, and a client replaying a batch runs its generator as that process.
/// The replay has no socket for the signal watcher to close, so the check runs
/// before each read of the batch.
pub(in crate::receiver) struct ReplayInput<'a, R> {
    /// The recorded stream, past the batch header.
    pub(in crate::receiver) batch: R,
    /// Bytes read so far, for the report of a stream that ends too early.
    pub(in crate::receiver) bytes_read: &'a std::cell::Cell<u64>,
}

impl<R: Read> Read for ReplayInput<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        crate::shared::check_shutdown()?;
        let n = self.batch.read(buf)?;
        self.bytes_read.set(self.bytes_read.get() + n as u64);
        Ok(n)
    }
}
