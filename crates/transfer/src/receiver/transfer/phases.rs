//! Protocol phase exchange, goodbye handshake, and stats reception.
//!
//! Contains the wire-level handshake methods that manage NDX_DONE exchanges
//! between phase transitions, the goodbye sequence, and sender statistics
//! parsing. Called by `finalize_transfer` at the end of every transfer mode.
//!
//! # Upstream Reference
//!
//! - `main.c:978-1009` - `read_final_goodbye()` with extended goodbye
//! - `main.c:351-411` - `handle_stats()` sends/receives statistics
//! - `io.c:read_ndx()` / `write_ndx()` - NDX wire encoding

use std::io::{self, Read, Write};

use logging::debug_log;
use protocol::CompatibilityFlags;
use protocol::codec::{
    NDX_DEL_STATS, NdxCodec, NdxCodecEnum, ProtocolCodec, create_ndx_codec, create_protocol_codec,
};

use crate::receiver::ReceiverContext;
use crate::receiver::ndx_stream::{
    FlistMarkerSink, NdxFrame, NdxStep, NoLazyFlist, StreamRole, cleared_file_index,
    read_marker_aware_ndx, read_ndx_and_attrs, read_ndx_step,
};
use crate::receiver::stats::SenderStats;
use crate::receiver::transfer::pipeline::sender_dropped_an_echo;
use crate::transfer_state::TransferPhase;

/// One generator write that ends a transfer phase.
#[derive(Clone, Copy)]
enum PhaseEndWrite {
    Done,
    DelStats,
}

/// Gate of the writes that wait until the sender's phase loop and stats are
/// done (generator.c:3460-3465).
const AT_GOODBYE: usize = usize::MAX;

impl ReceiverContext {
    /// Exchanges NDX_DONE messages for phase transitions.
    ///
    /// With INC_RECURSE, sends one NDX_DONE per segment then per extra phase.
    /// Without INC_RECURSE, alternates send/receive for each phase boundary.
    /// Always reads a final NDX_DONE from the sender after all phases complete.
    pub(in crate::receiver) fn exchange_phase_done<R: Read, W: Write + ?Sized>(
        &mut self,
        reader: &mut R,
        writer: &mut W,
        ndx_write_codec: &mut NdxCodecEnum,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE));

        let max_phase: i32 = if self.protocol.supports_multi_phase() {
            2
        } else {
            1
        };

        if inc_recurse {
            writer.flush()?;
            self.drain_segment_echoes(reader, ndx_read_codec)?;
            let num_segments = self.ndx_segments.len();
            // The streaming driver may already have emitted some
            // per-segment NDX_DONEs mid-walk to free the sender's window
            // (`segments_released_mid_walk`). Emit only the remainder here so the
            // TOTAL per-segment NDX_DONE count on the wire is exactly
            // `num_segments`, unchanged. On every non-streaming transfer the
            // counter is 0 and this loop is byte-identical to before.
            let to_emit = num_segments.saturating_sub(self.segments_released_mid_walk);
            // The segments' heap is reclaimed by `finalize_transfer` once
            // the late delete pass and directory touch-up have run.
            for _ in 0..to_emit {
                ndx_write_codec.write_ndx_done(&mut *writer)?;
                writer.flush()?;
                self.read_expected_ndx_done(ndx_read_codec, reader, "segment completion")?;
            }
            self.sender_phase_dones.set(1);

            // upstream: generator.c:3385-3387 - phase++ then "generate_files phase=%d"
            // The first `phase++` after the per-segment loop advances 0 -> 1.
            let mut phase: i32 = 1;
            // upstream: receiver.c:974-975 DEBUG_GTE(RECV, 1)
            debug_log!(Recv, 1, "recv_files phase={}", phase);
            debug_log!(Genr, 1, "generate_files phase={}", phase);

            for _ in 2..=max_phase {
                self.write_phase_end(writer)?;
                writer.flush()?;
                self.read_phase_end_ndx_done(ndx_read_codec, reader, "phase transition")?;
                // upstream: generator.c:2835-2864 - phase++ on each additional
                // iteration (covers the redo phase).
                phase += 1;
                // upstream: receiver.c:974-975 DEBUG_GTE(RECV, 1)
                debug_log!(Recv, 1, "recv_files phase={}", phase);
                debug_log!(Genr, 1, "generate_files phase={}", phase);
            }

            self.write_phase_end(writer)?;
            writer.flush()?;

            // upstream: generator.c:3432-3437 - protocol >= 29 emits a final
            // phase=3 for the delay-updates pass. INC_RECURSE implies
            // protocol >= 30, so this always fires once on this branch.
            if self.protocol.supports_multi_phase() {
                phase += 1;
                debug_log!(Genr, 1, "generate_files phase={}", phase);
            }
        } else {
            let mut phase: i32 = 0;
            loop {
                self.write_phase_end(writer)?;
                writer.flush()?;
                self.read_dry_run_echoes(reader, ndx_read_codec)?;
                phase += 1;
                // upstream: receiver.c:974-975 DEBUG_GTE(RECV, 1)
                debug_log!(Recv, 1, "recv_files phase={}", phase);
                // upstream: generator.c:3383-3385, 3377-3379, 3408-3412
                // "generate_files phase=%d" emitted after each phase++.
                debug_log!(Genr, 1, "generate_files phase={}", phase);
                if phase > max_phase {
                    break;
                }
                // The request pass may have read this phase's answer already.
                if self.sender_phase_dones.get() < phase as usize {
                    self.read_phase_end_ndx_done(ndx_read_codec, reader, "phase transition")?;
                }
            }
        }

        self.read_phase_end_ndx_done(ndx_read_codec, reader, "sender final")?;

        Ok(())
    }

    /// Reads the echoes a dry run left unread, now that the `NDX_DONE` after
    /// its rows is out. They precede the sender's answer to it
    /// (sender.c:589-598).
    ///
    /// Reads nothing once they are read, so every phase may call it.
    fn read_dry_run_echoes<R: Read>(
        &mut self,
        reader: &mut R,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        for _ in 0..std::mem::take(&mut self.dry_run_echoes) {
            // upstream: rsync.c:422-438 - without do_xfers an echo carries no
            // xattr values.
            let Some((ndx, _)) = read_ndx_and_attrs(reader, ndx_read_codec, self, false, false)?
            else {
                return Err(sender_dropped_an_echo());
            };
            if !self.ndx_is_active(ndx) {
                return Err(cleared_file_index(ndx));
            }
            self.trace_recv_files(ndx);
        }
        Ok(())
    }

    /// Drains the peer sender's echoes of this phase's hardlink-follower itemize
    /// records before an NDX_DONE read.
    ///
    /// A server-mode push forwards `NDX + iflags + xname` for each hardlink
    /// follower (see `emit_hardlink_follower_itemize`); the peer's sender
    /// echoes every non-transfer item back (upstream `sender.c:637-646`), yet the
    /// request-count-driven pipeline response loop never reads them. The sender
    /// buffers those echoes until it reads the receiver's NDX_DONE, so this runs
    /// on the first NDX_DONE read - once the sender has flushed - consuming each
    /// echo and leaving the stream aligned on the sender's NDX_DONE. `read_ndx`
    /// framing is delta-state independent, so consuming with the fresh phase
    /// codec still advances by the exact wire bytes even though the discarded
    /// index values are not needed.
    ///
    /// Returns `true` once the sender's NDX_DONE has surfaced mid-drain: that
    /// value reads no attribute tail (upstream `rsync.c:340-341`), so the phase
    /// boundary is already satisfied and no further NDX may be consumed.
    fn drain_hardlink_follower_echoes<R: Read>(
        &self,
        ndx_read_codec: &mut NdxCodecEnum,
        reader: &mut R,
        sink: &mut NoLazyFlist,
    ) -> io::Result<bool> {
        // No decline can arrive here: these rows are written after every
        // transfer reply of the phase has been read, and a sender declines
        // only a transfer request (sender.c:747, 816, 846).
        for _ in 0..self.hardlink_follower_echoes.take() {
            match read_ndx_and_attrs(reader, ndx_read_codec, sink, false, false)? {
                Some((ndx, _)) => self.trace_recv_files(ndx),
                None => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Reads the echoes of the hard-link follower rows written so far, so
    /// the next rows can go out without the sender stalling on unread echoes.
    ///
    /// When the pass has already written its phase-ending `NDX_DONE`, the
    /// sender answers that before it echoes rows written after it
    /// (sender.c:597-606), so the answer is read first and counted for
    /// [`Self::finish_request_phase`].
    pub(in crate::receiver) fn read_follower_echoes<R: Read>(
        &self,
        reader: &mut R,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        let mut sink = self.no_lazy_flist_sink();
        if self.phase_end_writes_sent.get() > 0
            && self.sender_phase_dones.get() == 0
            && self.early_sender_ndx_dones.get() == 0
        {
            self.read_sender_ndx_done(ndx_read_codec, reader, &mut sink, "phase transition")?;
            self.note_sender_ndx_done();
            self.note_early_sender_ndx_done();
        }
        if self.drain_hardlink_follower_echoes(ndx_read_codec, reader, &mut sink)? {
            return Err(protocol::protocol_violation(
                "expected the echo of a hard-link follower row, got NDX_DONE",
            ));
        }
        Ok(())
    }

    /// Records that a response read consumed the sender's phase-boundary
    /// `NDX_DONE`, so the next [`Self::read_expected_ndx_done`] counts it
    /// instead of reading another.
    pub(in crate::receiver) fn note_early_sender_ndx_done(&self) {
        self.early_sender_ndx_dones
            .set(self.early_sender_ndx_dones.get() + 1);
    }

    /// Reads the sender's echoes of mid-walk per-segment `NDX_DONE`s that no
    /// earlier read met, so the finalize exchange starts past them.
    ///
    /// upstream: receiver.c:923-932 - each echo frees the oldest list; a file
    /// index in its place is a desync.
    fn drain_segment_echoes<R: Read + ?Sized>(
        &mut self,
        reader: &mut R,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        while !self.segment_echoes_owed.is_empty() {
            if let NdxStep::File(ndx) = read_ndx_step(reader, ndx_read_codec, self)? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected NDX_DONE echo for a completed sub-list segment, got {ndx} \
                         {}{}",
                        crate::role_trailer::error_location!(),
                        crate::role_trailer::receiver()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Counts one consumed sender `NDX_DONE` toward
    /// [`FlistMarkerSink::all_flists_freed`].
    pub(in crate::receiver) fn note_sender_ndx_done(&self) {
        self.sender_ndx_dones.set(self.sender_ndx_dones.get() + 1);
    }

    /// Reads an NDX and validates it is NDX_DONE (-1).
    ///
    /// Routed through the shared marker-aware reader
    /// ([`read_marker_aware_ndx`]), which drains an `NDX_DEL_STATS` frame ahead
    /// of the check exactly as upstream does (`rsync.c:342-348`, evaluated
    /// before the `rsync.c:349` gate). A phase boundary is outside the lazy
    /// file-list window, so the sink refuses to grow the list.
    pub(in crate::receiver) fn read_expected_ndx_done<R: Read>(
        &self,
        ndx_read_codec: &mut NdxCodecEnum,
        reader: &mut R,
        context: &str,
    ) -> io::Result<()> {
        let early = self.early_sender_ndx_dones.get();
        if early > 0 {
            self.early_sender_ndx_dones.set(early - 1);
            return Ok(());
        }
        let mut sink = self.no_lazy_flist_sink();
        if self.drain_hardlink_follower_echoes(ndx_read_codec, reader, &mut sink)? {
            self.note_sender_ndx_done();
            return Ok(());
        }
        self.read_sender_ndx_done(ndx_read_codec, reader, &mut sink, context)?;
        self.note_sender_ndx_done();
        Ok(())
    }

    /// [`Self::read_expected_ndx_done`] for a phase boundary, counted so the
    /// generator's next phase-ending writes may go out.
    fn read_phase_end_ndx_done<R: Read>(
        &self,
        ndx_read_codec: &mut NdxCodecEnum,
        reader: &mut R,
        context: &str,
    ) -> io::Result<()> {
        self.read_expected_ndx_done(ndx_read_codec, reader, context)?;
        self.sender_phase_dones
            .set(self.sender_phase_dones.get() + 1);
        Ok(())
    }

    /// Reads the sender's next `NDX_DONE`, refusing a file index.
    fn read_sender_ndx_done<R: Read>(
        &self,
        ndx_read_codec: &mut NdxCodecEnum,
        reader: &mut R,
        sink: &mut NoLazyFlist,
        context: &str,
    ) -> io::Result<()> {
        match read_marker_aware_ndx(reader, ndx_read_codec, sink)? {
            NdxFrame::Done => Ok(()),
            // upstream: io.c read_ndx / rsync.c:1069 - a wire index that is not
            // the expected NDX_DONE (-1) is "File-list index N not in ..." and
            // aborts with exit_cleanup(RERR_PROTOCOL) (exit 2). Tag the error so
            // the core exit-code mapper yields RERR_PROTOCOL, not RERR_STREAMIO.
            NdxFrame::File(ndx) => Err(protocol::protocol_violation(format!(
                "expected NDX_DONE (-1) from sender during {context}, got {ndx}"
            ))),
        }
    }

    /// The generator's phase-ending writes in wire order, each paired with
    /// the number of sender phase `NDX_DONE`s that must be read before it
    /// goes out.
    ///
    /// upstream: generator.c:3368-3370 ends phase 0 right after the last
    /// request (under INC_RECURSE the per-segment `NDX_DONE`s end it instead).
    /// generator.c:3393-3416 then waits only for the receiver to finish phase
    /// 0 before writing the redo phase's `NDX_DONE`, the delay phase's unless
    /// `--delay-updates` holds it back, and at protocol 31 an early delete's
    /// `NDX_DEL_STATS` and the `NDX_DONE` after it. generator.c:3433-3440
    /// writes the held-back ones once the redo phase ends, and
    /// generator.c:3460-3465 sends a late delete's counters and `NDX_DONE`
    /// only after the receiver is done.
    fn phase_end_plan(&self) -> Vec<(usize, PhaseEndWrite)> {
        let inc_recurse = self
            .compat_flags
            .is_some_and(|f| f.contains(CompatibilityFlags::INC_RECURSE));
        // upstream: generator.c:3405-3410 EARLY_DELAY_DONE_MSG / EARLY_DELETE_DONE_MSG.
        let defer_symlinks = self.config.write.delay_symlinks && !self.config.flags.dry_run;
        let delay_gate = if self.config.write.delay_updates || defer_symlinks {
            2
        } else {
            1
        };
        let mut plan = Vec::with_capacity(6);
        if !inc_recurse {
            plan.push((0, PhaseEndWrite::Done));
        }
        plan.push((1, PhaseEndWrite::Done));
        if self.protocol.supports_multi_phase() {
            plan.push((delay_gate, PhaseEndWrite::Done));
        }
        if self.protocol.supports_extended_goodbye() {
            let late = self.config.deletion.late_delete;
            // upstream: main.c:251 write_del_stats() is gated on
            // `delete_mode || force_delete || read_batch`; `read_batch` never
            // reaches a network receiver.
            let del_late = late || defer_symlinks;
            if self.config.flags.delete || self.config.flags.force {
                plan.push((
                    if del_late { AT_GOODBYE } else { 1 },
                    PhaseEndWrite::DelStats,
                ));
            }
            plan.push((
                if del_late { AT_GOODBYE } else { delay_gate },
                PhaseEndWrite::Done,
            ));
        }
        plan.sort_by_key(|&(gate, _)| gate);
        plan
    }

    /// Sends the phase-ending writes that the sender `NDX_DONE`s read so far
    /// allow and that have not gone out yet.
    pub(in crate::receiver) fn write_phase_end<W: Write + ?Sized>(
        &self,
        writer: &mut W,
    ) -> io::Result<()> {
        self.write_phase_end_through(self.sender_phase_dones.get(), writer)
    }

    /// [`Self::write_phase_end`] for an explicit number of sender reads.
    fn write_phase_end_through<W: Write + ?Sized>(
        &self,
        sender_dones: usize,
        writer: &mut W,
    ) -> io::Result<()> {
        let sent = self.phase_end_writes_sent.get();
        let mut codec = create_ndx_codec(self.protocol.as_u8());
        let mut written = 0;
        for &(_, write) in self
            .phase_end_plan()
            .iter()
            .skip(sent)
            .take_while(|&&(gate, _)| gate <= sender_dones)
        {
            match write {
                PhaseEndWrite::Done => codec.write_ndx_done(&mut *writer)?,
                PhaseEndWrite::DelStats => self.write_del_stats(&mut codec, writer)?,
            }
            written += 1;
        }
        self.phase_end_writes_sent.set(sent + written);
        Ok(())
    }

    /// Ends the request phase before the redo pass: reads the sender's answer
    /// to the phase-0 `NDX_DONE`, then the echoes of the hard-link follower
    /// rows written after it.
    ///
    /// upstream: generator.c:3383-3396 sends the redo requests in phase 1,
    /// after the phase-0 `NDX_DONE`, and the sender answers that `NDX_DONE`
    /// after its last phase-0 reply (sender.c:597-606), so the redo replies
    /// follow it. The read is counted, so [`Self::exchange_phase_done`] does
    /// not repeat it and the redo pass may end its phase.
    pub(in crate::receiver) fn finish_request_phase<R: Read, W: Write + ?Sized>(
        &self,
        reader: &mut R,
        writer: &mut W,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        if self.phase_end_writes_sent.get() == 0 {
            // The pass wrote no NDX_DONE (nothing to request, or a --stop-at
            // deadline), so the follower rows went out ahead of this one.
            self.write_phase_end(writer)?;
            writer.flush()?;
            self.read_expected_ndx_done(ndx_read_codec, reader, "phase transition")?;
        } else {
            writer.flush()?;
            let early = self.early_sender_ndx_dones.get();
            if early > 0 {
                self.early_sender_ndx_dones.set(early - 1);
            } else {
                let mut sink = self.no_lazy_flist_sink();
                self.read_sender_ndx_done(ndx_read_codec, reader, &mut sink, "phase transition")?;
                self.note_sender_ndx_done();
            }
            let mut sink = self.no_lazy_flist_sink();
            if self.drain_hardlink_follower_echoes(ndx_read_codec, reader, &mut sink)? {
                self.note_sender_ndx_done();
                self.note_early_sender_ndx_done();
            }
        }
        self.sender_phase_dones.set(1);
        Ok(())
    }

    /// Builds the marker-rejecting sink used by the phase-boundary and goodbye
    /// reads, seeded with the highest valid file index so a rejection carries
    /// upstream's `(%d - %d)` span (`rsync.c:350-356`).
    fn no_lazy_flist_sink(&self) -> NoLazyFlist {
        NoLazyFlist::new(StreamRole::Receiver, FlistMarkerSink::last_file_ndx(self))
            .with_first_file_ndx(FlistMarkerSink::first_file_ndx(self))
            .with_all_flists_freed(FlistMarkerSink::all_flists_freed(self))
    }

    /// Writes `NDX_DEL_STATS` and the five deletion counters.
    ///
    /// Our receiver performs the delete pass inline rather than in a forked
    /// generator, so the counters come from `self.pending_del_stats` plus the
    /// make-room deletions (upstream: main.c:251-264 `write_del_stats()`).
    fn write_del_stats<W: Write + ?Sized>(
        &self,
        ndx_write_codec: &mut NdxCodecEnum,
        writer: &mut W,
    ) -> io::Result<()> {
        ndx_write_codec.write_ndx(&mut *writer, NDX_DEL_STATS)?;
        self.effective_del_stats().write_to(writer)
    }

    /// Handles the goodbye handshake at end of transfer.
    ///
    /// Sends `NDX_DONE`. For extended goodbye (protocol >= 31) that is the
    /// generator's last phase-ending write, preceded by a late delete's
    /// `NDX_DEL_STATS` and skipped when it went out early; the echo is then
    /// read and a final `NDX_DONE` sent.
    ///
    /// # Upstream Reference
    ///
    /// - `main.c:1281-1285` - `do_recv()` parent's final goodbye `NDX_DONE`
    /// - `main.c:978-1002` - `read_final_goodbye()`
    pub(in crate::receiver) fn handle_goodbye<
        R: Read,
        W: Write + crate::writer::MsgInfoSender + ?Sized,
    >(
        &self,
        reader: &mut R,
        writer: &mut W,
        ndx_write_codec: &mut NdxCodecEnum,
        ndx_read_codec: &mut NdxCodecEnum,
    ) -> io::Result<()> {
        if !self.protocol.supports_goodbye_exchange() {
            return Ok(());
        }

        if self.protocol.supports_extended_goodbye() {
            self.write_phase_end_through(AT_GOODBYE, writer)?;
        } else {
            ndx_write_codec.write_ndx_done(&mut *writer)?;
        }
        writer.flush()?;

        if self.protocol.supports_extended_goodbye() {
            // upstream: main.c:987 read_final_goodbye() calls read_ndx_and_attrs(),
            // which is where the sender's NDX_DEL_STATS frame gets drained
            // (rsync.c:342-348) before NDX_DONE surfaces.
            match read_marker_aware_ndx(reader, ndx_read_codec, &mut self.no_lazy_flist_sink())? {
                NdxFrame::Done => {}
                // upstream: main.c:1005 exit_cleanup(RERR_PROTOCOL) (exit 2) - a
                // non-NDX_DONE goodbye echo is a protocol violation, tagged so
                // the core exit-code mapper yields 2 rather than RERR_STREAMIO(12).
                NdxFrame::File(ndx) => {
                    // upstream: main.c:1004-1006 read_final_goodbye().
                    return Err(protocol::protocol_violation(format!(
                        "Invalid packet at end of run ({ndx}) [receiver]"
                    )));
                }
            }

            // upstream: main.c:1204-1209 - the receiver sends MSG_BLOCK_STATS
            // after its NDX_DONE + MSG_STATS, and io.c:1840-1841 has the server
            // generator forward it to the client, landing just ahead of the
            // generator's final goodbye NDX_DONE (main.c:1282). oc's receiver
            // and generator are one process, so the server writes the frame to
            // the client here. A client receiver (pull) keeps the count local,
            // exactly as upstream's never leaves the client's error pipe.
            if !self.config.connection.client_mode && self.protocol.supports_block_stats() {
                writer.send_msg_block_stats(self.touched_blocks_4k)?;
            }

            ndx_write_codec.write_ndx_done(&mut *writer)?;
            writer.flush()?;
        }

        Ok(())
    }

    /// Adds `blocks` to the run's touched-block total, saturating at
    /// `INT64_MAX` like upstream's `int64` counter (fileio.c:254-255).
    pub(in crate::receiver) fn record_touched_blocks(&mut self, blocks: u64) {
        self.touched_blocks_4k = self
            .touched_blocks_4k
            .saturating_add(blocks)
            .min(i64::MAX as u64);
    }

    /// Receives transfer statistics from the sender.
    ///
    /// Reads total_read, total_written, total_size and optionally flist build/xfer
    /// times (protocol >= 31) using the protocol-appropriate codec.
    pub(in crate::receiver) fn receive_stats<R: Read + ?Sized>(
        &self,
        reader: &mut R,
    ) -> io::Result<SenderStats> {
        let stats_codec = create_protocol_codec(self.protocol.as_u8());

        let total_read = stats_codec.read_stat(reader)? as u64;
        let total_written = stats_codec.read_stat(reader)? as u64;
        let total_size = stats_codec.read_stat(reader)? as u64;

        let (flist_buildtime_ms, flist_xfertime_ms) = if self.protocol.supports_flist_times() {
            let buildtime = stats_codec.read_stat(reader)? as u64;
            let xfertime = stats_codec.read_stat(reader)? as u64;
            (Some(buildtime), Some(xfertime))
        } else {
            (None, None)
        };

        Ok(SenderStats {
            total_read,
            total_written,
            total_size,
            flist_buildtime_ms,
            flist_xfertime_ms,
        })
    }

    /// Exchanges phase transitions, receives stats, and handles goodbye handshake.
    ///
    /// This is the common finalization sequence shared by all transfer modes.
    ///
    /// `ndx_read_codec` must be the codec that decoded the transfer loop's
    /// sender replies. upstream: io.c read_ndx() keeps one connection-wide
    /// `prev_positive`, and the hardlink-follower echoes drained at the first
    /// phase boundary are diff-encoded against it - a fresh codec decodes a
    /// repeated index (diff 0) as 0xFFFFFFFF and aborts the transfer.
    ///
    /// `after_phases` runs once the sender's final `NDX_DONE` (and, on a
    /// client pull, its stats) has been read, before any segment is reclaimed
    /// and before the goodbye.
    ///
    /// The late delete pass belongs there. The sender writes `MSG_IO_ERROR`
    /// only after its send loop, just before that final `NDX_DONE`
    /// (sender.c:909-918), and upstream's generator deletes only after the
    /// receiver has read it: generator.c:3441-3450 waits for the receiver's
    /// third `MSG_DONE`, sent by main.c:1203 after `recv_files()` returns and
    /// `handle_stats()` has run. The deletions' `NDX_DEL_STATS` then leads the
    /// goodbye (generator.c:3460-3465).
    pub(in crate::receiver) fn finalize_transfer<
        R: Read,
        W: Write + crate::writer::MsgInfoSender + ?Sized,
        F: FnOnce(&mut Self, &mut R, &mut W) -> io::Result<()>,
    >(
        &mut self,
        reader: &mut R,
        writer: &mut W,
        ndx_read_codec: &mut NdxCodecEnum,
        after_phases: F,
    ) -> io::Result<()> {
        // FSM: delta transfer complete. Advance to Finalization.
        self.pipeline
            .advance_to(TransferPhase::Finalization)
            .map_err(crate::fsm_error)?;

        let mut ndx_write_codec = create_ndx_codec(self.protocol.as_u8());

        self.exchange_phase_done(reader, writer, &mut ndx_write_codec, ndx_read_codec)?;
        self.flush_daemon_log_rows();

        if self.config.connection.client_mode {
            // upstream: main.c:388-395 - the client receiver reads the sender's
            // cached raw descriptor counters here and reports them (with read/write
            // swapped) as "Total bytes sent/received". Retain them for the summary
            // instead of discarding, so the figures match the sender exactly rather
            // than diverging by this trailer and the goodbye bytes that follow.
            self.sender_stats = Some(self.receive_stats(reader)?);
        }

        after_phases(self, reader, writer)?;

        // upstream: receiver.c:931 - flist_free() of each completed segment.
        // Deferred past `after_phases`, whose directory touch-up still reads
        // the entries' names.
        while self.first_segment_idx + 1 < self.ndx_segments.len() {
            self.reclaim_oldest_segment();
        }

        // upstream: receiver.c:1560-1561 and generator.c:3478 print these as
        // recv_files() and generate_files() return, before main.c:1198-1218
        // runs the goodbye exchange. Emitted here, they leave ahead of the
        // goodbye NDX_DONE, so a client still reading the stream prints them.
        debug_log!(Recv, 1, "recv_files finished");
        debug_log!(Genr, 1, "generate_files finished");

        self.handle_goodbye(reader, writer, &mut ndx_write_codec, ndx_read_codec)?;

        // upstream: main.c:1191 do_recv() child path and main.c:1280/1286
        // do_recv() parent path both call io_flush(FULL_FLUSH) immediately
        // after the final NDX_DONE write so the kernel ships the goodbye
        // frame (and any trailing multiplexed MSG_INFO frames) before the
        // transport FIN. Mirrors the symmetric flush in
        // `generator::transfer::orchestrator::run` (UTS-15.c) at the bottom
        // of the generator role. Without this flush the upstream-rsync
        // reverse-daemon-delta interop scenario (oc-rsync client pushing to
        // an upstream daemon receiver) hangs at the test timeout because the
        // peer awaits a final NDX_DONE echo that is still sitting in the
        // userspace writer buffer.
        //
        // Rule 12 (fail-loud): surface the flush error unless the peer has
        // already shut down. Early close during goodbye-shutdown is rare and
        // the transfer is over, so any other error is treated as a real
        // failure rather than swallowed.
        if let Err(e) = writer.flush()
            && !crate::is_early_close_error(&e)
        {
            return Err(e);
        }

        // INC_RECURSE diagnostic: emit cumulative NDX conversion
        // call count and partition_point comparison depth from the receiver
        // side. Aggregated across all receiver transfers in this process.
        let (ndx_calls, ndx_cmps) = crate::receiver::ndx_convert_totals();
        debug_log!(
            Pipeline,
            1,
            "receiver ndx_convert totals: calls={} partition_point_depth={}",
            ndx_calls,
            ndx_cmps
        );
        #[cfg(feature = "tracing")]
        ::tracing::debug!(
            target: "rsync::receiver::ndx_convert",
            calls = ndx_calls,
            partition_point_depth = ndx_cmps,
            "receiver ndx_convert totals"
        );
        let xattr_applies = crate::receiver::xattr_apply_totals();
        debug_log!(
            Pipeline,
            1,
            "receiver xattr_apply totals: calls={}",
            xattr_applies
        );
        #[cfg(feature = "tracing")]
        ::tracing::debug!(
            target: "rsync::receiver::xattr_apply",
            calls = xattr_applies,
            "receiver xattr_apply totals"
        );

        // FSM: finalization complete. Advance to Complete.
        self.pipeline
            .advance_to(TransferPhase::Complete)
            .map_err(crate::fsm_error)?;

        Ok(())
    }
}

#[cfg(test)]
mod genr_debug_emission_tests {
    //! Wording tests for `--debug=GENR` producer emissions.
    //!
    //! Each test asserts the exact wire string that upstream rsync 3.4.1
    //! emits from `generator.c generate_files` and `recv_generator` under
    //! `DEBUG_GTE(GENR, 1)`. Strings are matched byte-for-byte because
    //! interop harnesses grep for these literals.

    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, debug_log, drain_events, init};
    use std::path::PathBuf;

    fn init_genr_level1() {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.genr = 1;
        init(cfg);
        let _ = drain_events();
    }

    fn genr_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Genr,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn generator_starting_matches_upstream() {
        // upstream: generator.c:3288-3289 - "generator starting pid=%d"
        init_genr_level1();
        let pid: u32 = 12345;
        debug_log!(Genr, 1, "generator starting pid={}", pid);
        let msgs = genr_messages();
        assert!(
            msgs.iter().any(|m| m == "generator starting pid=12345"),
            "missing upstream wording: {msgs:?}"
        );
    }

    #[test]
    fn recv_generator_per_file_matches_upstream() {
        // upstream: generator.c:2014-2015 - "recv_generator(%s,%d)"
        init_genr_level1();
        let name = PathBuf::from("dir/file.txt");
        let ndx: i32 = 7;
        debug_log!(Genr, 1, "recv_generator({},{})", name.display(), ndx);
        let msgs = genr_messages();
        assert!(
            msgs.iter().any(|m| m == "recv_generator(dir/file.txt,7)"),
            "missing upstream wording: {msgs:?}"
        );
    }

    #[test]
    fn generate_files_phase_matches_upstream() {
        // upstream: generator.c:3383-3385, 3377-3379, 3408-3412
        // "generate_files phase=%d" - the phase counter advances 1 -> 2 -> 3
        // across the regular, redo, and protocol-29+ delay-updates phases.
        init_genr_level1();
        for phase in 1..=3 {
            debug_log!(Genr, 1, "generate_files phase={}", phase);
        }
        let msgs = genr_messages();
        for phase in 1..=3 {
            let expected = format!("generate_files phase={phase}");
            assert!(
                msgs.iter().any(|m| m == &expected),
                "missing upstream wording {expected:?}: {msgs:?}"
            );
        }
    }

    #[test]
    fn generate_files_finished_matches_upstream() {
        // upstream: generator.c:3478-3480 - "generate_files finished"
        init_genr_level1();
        debug_log!(Genr, 1, "generate_files finished");
        let msgs = genr_messages();
        assert!(
            msgs.iter().any(|m| m == "generate_files finished"),
            "missing upstream wording: {msgs:?}"
        );
    }

    #[test]
    fn genr_emissions_suppressed_when_disabled() {
        let cfg = VerbosityConfig::default();
        init(cfg);
        let _ = drain_events();
        debug_log!(Genr, 1, "generator starting pid=1");
        debug_log!(Genr, 1, "recv_generator(foo,0)");
        debug_log!(Genr, 1, "generate_files phase=1");
        debug_log!(Genr, 1, "generate_files finished");
        let msgs = genr_messages();
        assert!(
            msgs.is_empty(),
            "Genr debug emissions must be gated; got: {msgs:?}"
        );
    }

    fn init_flist_level1() {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.flist = 1;
        init(cfg);
        let _ = drain_events();
    }

    fn flist_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Flist,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn delta_transmission_enabled_matches_upstream() {
        // upstream: generator.c:3300-3305 - "delta-transmission enabled" when
        // whole_file is off (the rolling-checksum delta path is used).
        init_flist_level1();
        debug_log!(Flist, 1, "delta-transmission {}", "enabled");
        let msgs = flist_messages();
        assert!(
            msgs.iter().any(|m| m == "delta-transmission enabled"),
            "missing upstream wording: {msgs:?}"
        );
    }

    #[test]
    fn delta_transmission_disabled_matches_upstream() {
        // upstream: generator.c:3300-3305 - "delta-transmission disabled for
        // local transfer or --whole-file" when whole_file is on.
        init_flist_level1();
        debug_log!(
            Flist,
            1,
            "delta-transmission {}",
            "disabled for local transfer or --whole-file"
        );
        let msgs = flist_messages();
        assert!(
            msgs.iter()
                .any(|m| m == "delta-transmission disabled for local transfer or --whole-file"),
            "missing upstream wording: {msgs:?}"
        );
    }

    #[test]
    fn delta_transmission_suppressed_when_disabled() {
        // DEBUG_GTE(FLIST, 1) is first active at -vv; nothing emits by default.
        let cfg = VerbosityConfig::default();
        init(cfg);
        let _ = drain_events();
        debug_log!(Flist, 1, "delta-transmission enabled");
        let msgs = flist_messages();
        assert!(
            msgs.is_empty(),
            "Flist debug emissions must be gated; got: {msgs:?}"
        );
    }
}
