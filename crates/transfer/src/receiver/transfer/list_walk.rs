//! The walk over the sub-lists of an INC_RECURSE file list.
//!
//! Upstream's generator writes the requests of one directory and goes on to the
//! next, while its receiver reads the answers (`generate_files()`). It waits
//! only when the next list has not arrived yet, and uses that time to finish the
//! lists behind it (`wait_for_receiver()`). This side is one process, so a
//! [`ListWalk`] carries what is unanswered from one list to the next, and reads
//! answers when the window is full or a later step needs a file finished.
//!
//! # Upstream Reference
//!
//! - generator.c `check_for_finished_files()`
//! - generator.c `generate_files()`

use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use protocol::codec::{MonotonicNdxWriter, NdxCodec};
use protocol::flist::MIN_FILECNT_LOOKAHEAD;

use super::candidate_feed::{Candidate, CandidateFeed, CandidateQueue};
use super::echo_pacing::{EchoPacing, NDX_DONE_FRAME, WINDOW};
use super::mode::ReceiverMode;
use super::request_pass::{PassIo, PassTotals, TransferPass};
use crate::pipeline::PipelineConfig;
use crate::receiver::directory::FailedDirectories;
use crate::receiver::file_list::DirSlot;
use crate::receiver::stats::TransferStats;
use crate::receiver::{PipelineSetup, ReceiverContext};
use crate::shared::TransferDeadline;
use crate::writer::MsgInfoSender;

/// What the walk has asked for and not finished.
#[derive(Clone, Copy, Default)]
pub(super) struct Unfinished {
    /// The lowest wire index with an answer to read, a file to commit or a file
    /// to request again.
    pub(super) first: Option<i32>,
    /// Whether the sender still has to answer a row or a request.
    pub(super) awaits_answer: bool,
    /// Bytes on the way to the sender that those answers will prove read.
    pub(super) bytes: usize,
}

impl ReceiverContext {
    /// The sub-list a wire index belongs to. The index just below a list's first
    /// entry is the row of the directory the list expands.
    pub(super) fn list_of_wire_ndx(&self, ndx: i32) -> usize {
        self.ndx_segments
            .partition_point(|&(_, start)| start - 1 <= ndx)
            .saturating_sub(1)
    }

    /// Bytes of the `NDX_DONE`s written for finished lists and not yet echoed,
    /// with what was written ahead of each.
    pub(super) const fn unechoed_release_bytes(&self) -> usize {
        self.unechoed_bytes
    }

    /// Writes the `NDX_DONE` of every finished list older than `current`, which
    /// lets the sender free it. The echo is read by whichever read meets it.
    ///
    /// A list with work left holds back the ones after it, since the sender frees
    /// its lists in order. So does an `NDX_DONE` that might not fit into the
    /// smallest pipe: the next call writes it. `pending` are the bytes written
    /// since the last request or release; the echo of this one proves them read.
    /// With no answer and no echo to come the `NDX_DONE` goes out whatever they
    /// add up to, as nothing else would make the sender go on. They are then the
    /// messages of the one list before it, or as many of those kept back as fit:
    /// the next ones wait for its echo.
    ///
    /// The sender looks up the file of a `MSG_SUCCESS` in its list, and ends the
    /// run if it has freed that (`successful_send()`). So the queued messages that
    /// may go out leave ahead of an `NDX_DONE`, and while a `MSG_SUCCESS` of the list
    /// may not, neither does the `NDX_DONE`.
    ///
    /// Returns whether to flush: the sender goes on listing only once it has read
    /// these, and few entries are left to work on. Upstream asks for that flush at
    /// the same place, but its maybe_flush_socket() does nothing before the last
    /// list has arrived (`flist_eof`), so this threshold is not upstream's.
    ///
    /// upstream: generator.c check_for_finished_files(), receiver.c recv_files()
    /// for the echo.
    pub(super) fn release_finished_lists<W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        current: usize,
        unfinished: Unfinished,
        pending: &mut usize,
        ndx_write: &mut MonotonicNdxWriter,
        writer: &mut W,
    ) -> io::Result<bool> {
        // The symlinks created after the walk still send rows of these lists.
        let delayed_rows = self.config.write.delay_symlinks && !self.config.flags.dry_run;
        if delayed_rows {
            return Ok(false);
        }
        let mut released = false;
        while self.segments_released_mid_walk < current {
            let next_list = self.ndx_segments[self.segments_released_mid_walk + 1].1 - 1;
            if unfinished.first.is_some_and(|ndx| ndx < next_list)
                || writer.keeps_success_back(next_list)
            {
                break;
            }
            let ahead = unfinished.bytes
                + *pending
                + writer.ready_message_bytes()
                + self.unechoed_release_bytes();
            let sign_to_come = unfinished.awaits_answer || !self.segment_echoes_owed.is_empty();
            let full = writer.keeps_messages_back() || ahead + NDX_DONE_FRAME > WINDOW;
            if sign_to_come && full {
                break;
            }
            writer.bind_messages();
            *pending += writer.take_message_bytes();
            ndx_write.write_ndx_done(&mut *writer)?;
            let bytes = std::mem::take(pending) + NDX_DONE_FRAME;
            self.segment_echoes_owed.push_back(bytes);
            self.unechoed_bytes += bytes;
            self.segments_released_mid_walk += 1;
            released = true;
        }
        Ok(released && !self.flist_eof && {
            let ahead = self.file_list.len() - self.ndx_segments[current].0;
            ahead < MIN_FILECNT_LOOKAHEAD / 2
        })
    }

    /// [`Self::release_finished_lists`] where upstream calls it, after each entry
    /// of a list (generate_files()): before the request of entry `idx`, for the
    /// entries that sent nothing, and with `done` after it.
    ///
    /// Returns whether to flush.
    pub(super) fn release_lists_at<W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        idx: usize,
        done: bool,
        unfinished: Unfinished,
        pending: &mut usize,
        ndx_write: &mut MonotonicNdxWriter,
        writer: &mut W,
    ) -> io::Result<bool> {
        // The row of a list's own directory comes ahead of its first entry.
        if !self.streams_lists || self.released_dir_heads.borrow().contains_key(&idx) {
            return Ok(false);
        }
        let list = self.list_of_wire_ndx(self.flat_to_wire_ndx(idx));
        if !done && self.ndx_segments[list].0 == idx {
            return Ok(false);
        }
        self.release_finished_lists(list, unfinished, pending, ndx_write, writer)
    }

    /// The destination directory whose entries sub-list `segment_idx` holds.
    fn list_dir(&self, segment_idx: usize, dest_dir: &Path) -> Option<PathBuf> {
        let dir_ndx = self.segment_parent_dir_ndx.get(segment_idx).copied()??;
        match self.dir_flist.resolve(dir_ndx)? {
            DirSlot::Active { name, .. } => {
                Some(dest_dir.join(crate::receiver::file_list::strip_leading_slashes(name)))
            }
            DirSlot::Cleared => None,
        }
    }
}

/// The directories whose --delete scan may come upon a file this side is still
/// writing: the --temp-dir, --partial-dir and --backup-dir, and all above them.
///
/// They are known by device and inode, so that no spelling and no symlink hides
/// one, and are looked up once.
///
/// upstream: none - its delete_in_dir() removes such a file and the transfer of
/// it fails.
struct WorkDirs {
    #[cfg(unix)]
    ids: std::collections::HashSet<(u64, u64)>,
    /// Those not looked up yet. One that does not exist holds no file, but the
    /// run may create it, so it stays here.
    unknown: Vec<PathBuf>,
}

impl WorkDirs {
    fn new(ctx: &ReceiverContext, dest_dir: &Path) -> Self {
        let absolute_partial_dir = ctx
            .config
            .partial_dir
            .as_deref()
            .filter(|dir| dir.is_absolute());
        let given = [
            ctx.config.temp_dir.as_deref(),
            absolute_partial_dir,
            ctx.config.backup_dir.as_deref(),
        ];
        Self::of(dest_dir, given.into_iter().flatten())
    }

    /// `given` are the values of the options, taken below `dest_dir` as well as
    /// below the working directory.
    fn of<'a>(dest_dir: &Path, given: impl Iterator<Item = &'a Path>) -> Self {
        let mut unknown = Vec::new();
        for dir in given {
            unknown.push(dest_dir.join(dir));
            if dir.is_relative() {
                unknown.push(dir.to_path_buf());
            }
        }
        Self {
            #[cfg(unix)]
            ids: std::collections::HashSet::new(),
            unknown,
        }
    }

    /// Whether `dir` is one of them.
    #[cfg(unix)]
    fn contains(&mut self, dir: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;

        let id = |path: &Path| {
            std::fs::metadata(path)
                .ok()
                .map(|meta| (meta.dev(), meta.ino()))
        };
        let Self { ids, unknown } = self;
        unknown.retain(|path| match std::fs::canonicalize(path) {
            Ok(real) => {
                ids.extend(real.ancestors().filter_map(id));
                false
            }
            Err(_) => true,
        });
        !ids.is_empty() && id(dir).is_some_and(|scanned| ids.contains(&scanned))
    }

    /// Without a cheap file identity every directory counts as one of them.
    #[cfg(not(unix))]
    fn contains(&mut self, _dir: &Path) -> bool {
        !self.unknown.is_empty()
    }
}

/// The state of one walk.
pub(super) struct ListWalk<'s> {
    setup: &'s PipelineSetup,
    pipeline_config: PipelineConfig,
    mode: ReceiverMode,
    deadline: Option<TransferDeadline>,
    /// The transfer requests, opened with the first one.
    pass: Option<TransferPass<'s>>,
    /// The rows of a run that transfers nothing.
    rows: EchoPacing,
    work_dirs: WorkDirs,
    /// What the closed passes and the row-only modes moved.
    done: PassTotals,
    /// Files requested a second time.
    pub(super) redo_count: usize,
    pub(super) stats: TransferStats,
    pub(super) failed_dirs: FailedDirectories,
    /// The `-v` name lines of directories, by flat index.
    pub(super) dir_lines: Vec<(usize, String)>,
}

impl<'s> ListWalk<'s> {
    pub(super) fn new(
        ctx: &ReceiverContext,
        setup: &'s PipelineSetup,
        pipeline_config: PipelineConfig,
        stats: TransferStats,
    ) -> Self {
        Self {
            setup,
            pipeline_config,
            mode: ctx.select_mode(),
            deadline: ctx.config.stop_at.map(TransferDeadline::from_system_time),
            pass: None,
            rows: EchoPacing::default(),
            work_dirs: WorkDirs::new(ctx, &setup.dest_dir),
            done: PassTotals::default(),
            redo_count: 0,
            stats,
            failed_dirs: FailedDirectories::new(),
            dir_lines: Vec::new(),
        }
    }

    /// Walks every list, then finishes what is left.
    pub(super) fn run<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
    ) -> io::Result<()> {
        let mut segment_idx = 0;
        while self.await_list(ctx, io, segment_idx)? {
            let range = ctx.ndx_segments[segment_idx].0..ctx.segment_end(segment_idx);
            // Deciding who stands in for a skipped leader needs its outcome.
            if self.shares_unfinished_group(ctx, range.clone()) {
                self.finish(ctx, io, segment_idx)?;
            }
            self.limit_messages(ctx, io, segment_idx);
            self.send_kept_back(ctx, io, segment_idx)?;
            let candidates = match self.prepare_list(ctx, io, segment_idx, range.clone()) {
                Ok(candidates) => candidates,
                Err(error) => {
                    // A filter file can end the run here. With file data unread
                    // the close would reset the connection, and the client would
                    // lose the reason.
                    self.settle(ctx, io, segment_idx)?;
                    return Err(error);
                }
            };

            match self.mode {
                ReceiverMode::NonTransfer(mode) => {
                    while io.writer.keeps_messages_back() && self.awaits_answer(ctx) {
                        self.answer(ctx, io, segment_idx)?;
                    }
                    self.limit_messages(ctx, io, segment_idx);
                    io.writer.limit_messages(None);
                    let (files, size) = ctx.run_non_transfer_segment(
                        mode,
                        range.clone(),
                        segment_idx..segment_idx + 1,
                        &mut *io.reader,
                        &mut *io.writer,
                        self.setup,
                        &candidates,
                        &mut self.stats,
                        &mut *io.ndx_write,
                        &mut *io.ndx_read,
                        &mut self.rows,
                    )?;
                    // It has counted its keepalives itself.
                    let _ = io.writer.take_message_bytes();
                    self.done.files += files;
                    self.done.file_size += size;
                }
                ReceiverMode::Transfer => {
                    self.bind_list_messages(ctx, io, segment_idx)?;
                    self.request_list(ctx, io, candidates)?;
                    self.itemize_followers(ctx, io, segment_idx, range.clone())?;
                }
            }
            if !range.is_empty() {
                self.release_lists(ctx, io, segment_idx)?;
            }
            segment_idx += 1;
        }
        self.finish(ctx, io, segment_idx.saturating_sub(1))
    }

    /// Ends the walk and its disk thread. `outcome` is how [`Self::run`] ended.
    pub(super) fn close<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        outcome: io::Result<()>,
    ) -> io::Result<PassTotals> {
        // The reason of a failure must reach the peer.
        io.writer.limit_messages(None);
        match self.pass.take() {
            Some(pass) => {
                let totals = pass.close(ctx, io, outcome)?;
                self.done.add(totals);
            }
            None => outcome?,
        }
        Ok(std::mem::take(&mut self.done))
    }

    /// The work on a list that needs nothing from the sender: its directories,
    /// the deletions in its parent, symlinks and special files, and the decision
    /// which files to request.
    fn prepare_list<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        segment_idx: usize,
        range: Range<usize>,
    ) -> io::Result<Vec<Candidate>> {
        let setup = self.setup;
        // A dry run (and --only-write-batch, which implies it) reports the
        // directories from its plan.
        let walk_dirs = !ctx.config.flags.dry_run;
        // upstream: flist.c:3418-3428 roots the first list at `.`, and
        // generator.c:3317-3325 runs recv_generator() on a list's directory -
        // stat and itemize - before delete_in_dir() changes its mtime.
        // Later heads were itemized from their parent's segment already.
        let early_head = if walk_dirs {
            ctx.segment_root_head(segment_idx)
        } else {
            None
        };
        if let Some(flist_idx) = early_head {
            ctx.walk_streamed_directory(
                flist_idx,
                setup,
                &mut *io.writer,
                &mut self.failed_dirs,
                &mut self.stats,
            )?;
        }

        if self.delete_meets_unsettled(ctx, segment_idx) {
            self.settle(ctx, io, segment_idx)?;
            self.send_kept_back(ctx, io, segment_idx)?;
        }
        // upstream: generator.c:3317-3338 - delete in this sub-list's parent
        // before walking it, empty sub-lists included (every destination entry of
        // an empty source directory is extraneous). The io_error guard inside must
        // see the trailers of the lists up to this one and every MSG_IO_ERROR read
        // so far, as upstream's global does.
        self.stats.io_error |=
            ctx.list_io_error_at(segment_idx) | ctx.flist_io_error | io.reader.take_io_error();
        ctx.delete_in_segment(
            segment_idx,
            &setup.dest_dir,
            #[cfg(unix)]
            setup.sandbox.as_ref(),
            &self.failed_dirs,
            &mut *io.writer,
            &mut self.stats,
        )?;

        // upstream: generator.c:3317-3324 - an empty sub-list still itemizes its
        // directory, so only a segment with no held row is skipped.
        if range.is_empty() && !ctx.segment_has_deferred_head(segment_idx) {
            return Ok(Vec::new());
        }

        // The names are decided BEFORE the directories are created, so each stat
        // is pre-transfer. When interleaving, each waits under its flist index
        // for its first child.
        if ctx.config.flags.verbose
            && ctx.config.connection.client_mode
            && !ctx.should_emit_itemize()
        {
            let lines = ctx.verbose_dir_name_lines_in_range(range.clone(), &setup.dest_dir);
            if ctx.interleave_names {
                for (idx, name) in &lines {
                    ctx.buffer_deferred_name(*idx, format!("{name}\n"));
                }
            }
            self.dir_lines.extend(lines);
        }

        // A directory must exist before its children are written.
        // upstream: generator.c:1773 / :2742 itemize new / existing directory.
        for flist_idx in range.clone() {
            if walk_dirs && early_head != Some(flist_idx) && ctx.file_list[flist_idx].is_dir() {
                ctx.walk_streamed_directory(
                    flist_idx,
                    setup,
                    &mut *io.writer,
                    &mut self.failed_dirs,
                    &mut self.stats,
                )?;
            }
        }

        // upstream: generator.c:3317-3324 - the directory this sub-list expands is
        // itemized ahead of the sub-list's own entries.
        if self.mode == ReceiverMode::Transfer
            && let Some((idx, iflags)) = ctx.release_segment_head_row(segment_idx)
        {
            ctx.no_transfer_itemize
                .borrow_mut()
                .push((idx, iflags as u16));
        }

        // The per-entry passes upstream's recv_generator() runs inline (missing
        // args, symlinks, devices and specials). They run before the list's
        // requests: a server receiver's rows for these entries ride the same
        // request stream (generator.c itemize()), ahead of the list's release.
        ctx.run_segment_post_passes(range.clone(), setup, &self.failed_dirs, &mut *io.writer)?;
        ctx.build_files_to_transfer_in_range(
            range,
            &mut *io.writer,
            &setup.dest_dir,
            #[cfg(unix)]
            setup.sandbox.as_deref(),
            &setup.metadata_opts,
            Some(&self.failed_dirs),
            &mut *io.metadata_errors,
            &mut self.stats,
            setup.acl_cache.as_ref(),
            setup.acl_id_map.as_deref(),
        )
    }

    /// Sends the requests and rows of one list, reading answers only for the room
    /// they need.
    fn request_list<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        candidates: Vec<Candidate>,
    ) -> io::Result<()> {
        let mut feed = CandidateFeed::Ready(candidates);
        let mut queue = CandidateQueue::new();
        let setup = self.setup;
        ctx.fill_candidates(
            &mut feed,
            &mut queue,
            usize::MAX,
            &mut *io.writer,
            setup,
            &mut *io.metadata_errors,
        )?;
        while queue.len() > 0 {
            crate::shared::check_shutdown()?;
            if self
                .deadline
                .as_ref()
                .is_some_and(TransferDeadline::is_reached)
            {
                break;
            }
            let pass = self.open_pass(ctx)?;
            if pass.has_ended() {
                break;
            }
            let slots = pass.free_slots();
            if slots == 0 {
                pass.answer(ctx, io)?;
            } else {
                pass.request(ctx, io, queue.take(slots))?;
            }
        }
        Ok(())
    }

    /// Sends the rows of the list's new hard links, each of which names a leader
    /// that is finished.
    ///
    /// upstream: hlink.c hard_link_check() puts a follower off only while its
    /// leader is in progress; maybe_hard_link() itemizes it.
    fn itemize_followers<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        segment_idx: usize,
        range: Range<usize>,
    ) -> io::Result<()> {
        if !ctx.itemizes_hardlink_followers() {
            return Ok(());
        }
        if self.shares_unfinished_group(ctx, range.clone()) {
            self.finish(ctx, io, segment_idx)?;
        }
        for idx in range {
            let leader = ctx.hardlink_follower_leader(
                idx,
                &ctx.hardlink_leaders(),
                &self.setup.dest_dir,
                #[cfg(unix)]
                self.setup.sandbox.as_deref(),
            );
            if let Some(leader) = leader {
                self.open_pass(ctx)?.follower_row(ctx, io, idx, &leader)?;
            }
        }
        Ok(())
    }

    /// Makes sure list `segment_idx` is here; `false` when there is none. While it
    /// has to wait, it finishes the lists behind.
    ///
    /// upstream: generator.c generate_files() - check_for_finished_files() with
    /// `check_redo`, then wait_for_receiver(), whose read queues a keepalive,
    /// unflushed (io.c perform_io()).
    fn await_list<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        segment_idx: usize,
    ) -> io::Result<bool> {
        while segment_idx >= ctx.ndx_segments.len() && !ctx.flist_eof {
            if !self.finish_step(ctx, io, segment_idx.saturating_sub(1))? {
                ctx.read_list_frame(&mut *io.reader, &mut *io.ndx_read)?;
                io.writer.keepalive_after_read()?;
            }
        }
        Ok(segment_idx < ctx.ndx_segments.len())
    }

    /// Finishes everything asked for so far, the files to request again included.
    fn finish<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<()> {
        while self.finish_step(ctx, io, current)? {}
        Ok(())
    }

    /// Releases the finished lists older than `current` and takes one step towards
    /// finishing the others. Returns `false` when nothing is left to do.
    fn finish_step<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<bool> {
        crate::shared::check_shutdown()?;
        self.release_lists(ctx, io, current)?;
        self.flush(io)?;
        if !self.is_answered() {
            self.answer(ctx, io, current)?;
            return Ok(true);
        }
        if let Some(pass) = &mut self.pass {
            if !pass.is_settled() {
                pass.collect(ctx, io)?;
                return Ok(true);
            }
            let redo = pass.take_redo();
            if !redo.is_empty() {
                self.request_again(ctx, io, redo)?;
                return Ok(true);
            }
        }
        if !io.writer.keeps_messages_back() {
            return Ok(false);
        }
        if self.awaits_answer(ctx) {
            self.answer(ctx, io, current)?;
        } else {
            // No answer to come can prove these read.
            io.writer.limit_messages(None);
            self.flush(io)?;
        }
        Ok(true)
    }

    /// Finishes earlier lists until no message is kept back. Each part of them that
    /// fits into the smallest pipe goes out with a request or a release, whose
    /// answer proves it read.
    ///
    /// upstream: none - its perform_io() goes on reading while it writes messages.
    fn send_kept_back<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<()> {
        while io.writer.keeps_messages_back() && self.finish_step(ctx, io, current)? {}
        Ok(())
    }

    /// Makes the messages of list `current` leave ahead of its rows and requests.
    /// Those that do not fit next to what is unanswered wait for the answers, and
    /// then all go out. What these answers add to the queue stays limited.
    fn bind_list_messages<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<()> {
        let mut left = io.writer.unbound_message_bytes();
        loop {
            left = left.saturating_sub(io.writer.bind_messages());
            if left == 0 {
                return Ok(());
            }
            if self.awaits_answer(ctx) {
                self.answer(ctx, io, current)?;
            } else {
                io.writer.limit_messages(Some(left));
            }
        }
    }

    /// Transfers the files that failed verification a second time, with full
    /// checksums.
    ///
    /// upstream: generator.c - check_for_finished_files() runs
    /// recv_generator() for each such file while its list is still held.
    fn request_again<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        redo: Vec<usize>,
    ) -> io::Result<()> {
        self.redo_count += redo.len();
        let candidates = redo
            .into_iter()
            .map(|idx| {
                let path = self.setup.dest_dir.join(ctx.file_list[idx].path());
                (idx, path, crate::generator::ItemFlags::ITEM_TRANSFER)
            })
            .collect();
        let files_done = self.done.files + self.pass.as_ref().map_or(0, TransferPass::files);
        let mut again = TransferPass::open(
            ctx,
            self.setup,
            self.pipeline_config.clone(),
            true,
            files_done,
        )?;
        // What no answer has proved read yet counts for the first of these requests.
        if let Some(pass) = &mut self.pass {
            std::mem::swap(again.pending_mut(), pass.pending_mut());
        }
        let outcome = ctx.drive_pass(
            &mut again,
            io,
            &mut CandidateFeed::Ready(candidates),
            &mut CandidateQueue::new(),
            false,
        );
        if let Some(pass) = &mut self.pass {
            std::mem::swap(again.pending_mut(), pass.pending_mut());
        }
        let totals = again.close(ctx, io, outcome)?;
        self.done.add(totals);
        Ok(())
    }

    /// Reads every answer and waits until the files are in place.
    fn settle<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<()> {
        self.flush(io)?;
        while !self.is_answered() {
            crate::shared::check_shutdown()?;
            self.answer(ctx, io, current)?;
        }
        match &mut self.pass {
            Some(pass) => pass.collect(ctx, io),
            None => Ok(()),
        }
    }

    /// Whether the --delete scan of list `segment_idx`'s directory could come upon
    /// a file that is not in place yet.
    fn delete_meets_unsettled(&mut self, ctx: &ReceiverContext, segment_idx: usize) -> bool {
        let Some(pass) = &self.pass else {
            return false;
        };
        if pass.is_settled() || !ctx.deletes_during_walk() {
            return false;
        }
        // With -K two lists can go to one directory under different names.
        if ctx.config.flags.keep_dirlinks {
            return true;
        }
        let dest_dir = &self.setup.dest_dir;
        let Some(dir) = ctx.list_dir(segment_idx, dest_dir) else {
            return false;
        };
        pass.unsettled_files()
            .any(|(_, path)| path.parent() == Some(dir.as_path()))
            || self.work_dirs.contains(&dir)
    }

    /// Whether an entry of `range` is a hard link of a file that is not finished.
    fn shares_unfinished_group(&self, ctx: &ReceiverContext, range: Range<usize>) -> bool {
        let Some(pass) = self.pass.as_ref().filter(|_| ctx.config.flags.hard_links) else {
            return false;
        };
        let group = |idx: usize| {
            ctx.file_list
                .get(idx)
                .and_then(protocol::flist::FileEntry::hardlink_idx)
        };
        let unfinished: Vec<u32> = pass.unfinished_files().filter_map(group).collect();
        !unfinished.is_empty()
            && range
                .filter_map(group)
                .any(|gnum| unfinished.contains(&gnum))
    }

    /// Limits the messages of the coming work on list `current`; see
    /// [`TransferPass::begin_list`].
    ///
    /// What is kept back in memory are the messages of one list at most: its rows
    /// and requests wait until they are out.
    fn limit_messages<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) {
        if let Some(pass) = &mut self.pass {
            pass.begin_list(ctx, &mut *io.writer, current);
            return;
        }
        self.rows.wrote(io.writer.take_message_bytes());
        let used = self.rows.written() + ctx.unechoed_release_bytes();
        let limited = self.awaits_answer(ctx) || io.writer.keeps_messages_back();
        io.writer
            .limit_messages(limited.then(|| WINDOW.saturating_sub(used)));
    }

    fn open_pass(&mut self, ctx: &ReceiverContext) -> io::Result<&mut TransferPass<'s>> {
        let pass = match self.pass.take() {
            Some(pass) => pass,
            None => TransferPass::open(
                ctx,
                self.setup,
                self.pipeline_config.clone(),
                false,
                self.done.files,
            )?,
        };
        Ok(self.pass.insert(pass))
    }

    fn unfinished(&self, ctx: &ReceiverContext) -> Unfinished {
        match &self.pass {
            Some(pass) => pass.unfinished(ctx),
            None => self.rows.unfinished(),
        }
    }

    fn is_answered(&self) -> bool {
        self.rows.rows() == 0 && self.pass.as_ref().is_none_or(TransferPass::is_answered)
    }

    /// Whether the sender still has something to answer: a request, a row or the
    /// release of a list.
    fn awaits_answer(&self, ctx: &ReceiverContext) -> bool {
        !self.is_answered() || !ctx.segment_echoes_owed.is_empty()
    }

    /// Reads one answer during the work on list `current`, or with none to come
    /// the next frame, which leads to the echo of a release.
    fn answer<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<()> {
        if let Some(pass) = &mut self.pass {
            return pass.answer(ctx, io);
        }
        if self.rows.rows() == 0 {
            io.writer.flush()?;
            ctx.read_list_frame(&mut *io.reader, &mut *io.ndx_read)?;
        } else {
            ctx.read_row_echo(&mut *io.reader, &mut *io.ndx_read)?;
            self.rows.answered();
        }
        self.limit_messages(ctx, io, current);
        Ok(())
    }

    fn release_lists<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        ctx: &mut ReceiverContext,
        io: &mut PassIo<'_, '_, R, W>,
        current: usize,
    ) -> io::Result<()> {
        let unfinished = self.unfinished(ctx);
        let pending = match &mut self.pass {
            Some(pass) => pass.pending_mut(),
            None => self.rows.pending_mut(),
        };
        if ctx.release_finished_lists(
            current,
            unfinished,
            pending,
            &mut *io.ndx_write,
            &mut *io.writer,
        )? {
            self.flush(io)?;
        }
        self.limit_messages(ctx, io, current);
        Ok(())
    }

    fn flush<R: Read, W: Write + MsgInfoSender + ?Sized>(
        &mut self,
        io: &mut PassIo<'_, '_, R, W>,
    ) -> io::Result<()> {
        match &mut self.pass {
            Some(pass) => pass.flush(&mut *io.writer),
            None => io.writer.flush(),
        }
    }
}

#[cfg(test)]
mod tests;
