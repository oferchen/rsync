//! One marker-aware NDX reader shared by every role, mirroring upstream
//! `read_ndx_and_attrs()` (`rsync.c:328-453`).
//!
//! Upstream funnels every NDX read on a live transfer stream through a single
//! function whose loop classifies the value before any attribute byte is
//! touched. The branch order is load-bearing:
//!
//! 1. `ndx >= 0` - a real per-file index; leave the loop (`rsync.c:339-340`).
//! 2. `NDX_DONE` - return immediately, reading **no** attributes
//!    (`rsync.c:341-342`).
//! 3. `NDX_DEL_STATS` - drain the five deletion varints and continue
//!    (`rsync.c:343-348`). This sits *before* the `inc_recurse` gate, so a peer
//!    that never negotiated INC_RECURSE still drains them.
//! 4. `!inc_recurse || am_sender` - any other negative value is a protocol
//!    violation (`rsync.c:349-359`).
//! 5. `NDX_FLIST_EOF` - the sub-list stream ended; set `flist_eof` and continue
//!    (`rsync.c:360-366`).
//! 6. otherwise - `dir_ndx = NDX_FLIST_OFFSET - ndx`, receive that sub-list
//!    segment and continue (`rsync.c:367-386`). A sub-list arriving after the
//!    sender's `NDX_DONE`s have freed every received flist is refused first
//!    (`flist.c:3240-3251`); see [`FlistMarkerSink::all_flists_freed`].
//!
//! After the loop the attribute tail is decoded: `iflags` via `read_shortint`
//! for protocol >= 29 (`rsync.c:389-390`), the basis-type byte on
//! `ITEM_BASIS_TYPE_FOLLOWS` (`rsync.c:409-410`) and the xname vstring on
//! `ITEM_XNAME_FOLLOWS` (`rsync.c:413-415`). That tail lives in
//! [`SenderAttrs::read_iflags`] and [`SenderAttrs::read_names`].
//!
//! # Why a sink trait
//!
//! Steps 3, 5 and 6 mutate state that belongs to the *caller's* role - the
//! receiver's `file_list` / `ndx_segments` / `flist_eof`, or the generator's
//! deletion counters - while the classifier itself owns nothing. Inverting the
//! dependency ([`FlistMarkerSink`]) lets the free function keep the branch
//! order in exactly one place while each role supplies its own effects.
//!
//! # Deliberate omissions
//!
//! - **Nothing is written on the `NDX_FLIST_EOF` branch.** Upstream's
//!   `write_int(f_out, NDX_FLIST_EOF)` (`rsync.c:364`) never reaches a socket:
//!   the sender is rejected by the `rsync.c:349` gate before it can get there,
//!   and the receiver child runs with `sock_f_out = -1; f_out = error_pipe[1]`
//!   (`main.c:1173-1174`), so the marker goes down the error pipe to its own
//!   generator. oc runs the generator and the receiver in one process over one
//!   `file_list`, so there is no peer to forward to.
//! - **No `start_flist_forward()` / `stop_flist_forward()`** (`io.c:1781-1790`).
//!   That teeing exists only because upstream's generator and receiver are
//!   separate processes that each parse their own copy of the sub-list bytes.
//! - **The `dir_ndx` range check** (`rsync.c:368-376`) is not duplicated here;
//!   [`ReceiverContext::receive_one_extra_segment`] already performs it
//!   (mirroring `flist.c:3252-3253`) before appending anything.
//! - **The protocol-29 keep-alive reply** (`rsync.c:394-395`, `if (am_sender)
//!   maybe_send_keepalive(...)`) is not emitted from here. The tolerance half
//!   *is* implemented: [`read_ndx_and_attrs`] consumes the frame and re-enters
//!   its loop. The frame is not dead code: rsync 3.0.9 emits the raw form at
//!   exactly protocol 29 (3.0.9 `io.c:971-986` - `write_int(sock_f_out,
//!   cur_flist->used)` followed by `write_shortint(sock_f_out, ITEM_IS_NEW)`),
//!   and current upstream sends an empty `MSG_DATA` instead
//!   (3.5.3 `io.c:1771`), so the cutoff is rsync 3.1.0 and the reader branch
//!   exists solely for peers <= 3.0.x. oc negotiates down to protocol 28, so
//!   the frame is reachable. Every sink routed here reads as the receiving
//!   side, which upstream answers with silence; the `am_sender` reply lives at
//!   the sender's open-coded request loop
//!   (`generator/transfer/transfer_loop.rs`), which owns a writer.
//! - **The xname `sanitize_path()` pass** (`rsync.c:431-434`) stays with its
//!   current owner, [`SenderAttrs::read_names`]'s basis-xname
//!   sanitizer. The non-regular-file guard (`rsync.c:441-449`) is **not** an
//!   omission: it lives in [`read_ndx_and_attrs`] via
//!   [`FlistMarkerSink::ndx_is_regular_file`], and the sender's open-coded
//!   request loop applies the same guard at its own attrs read
//!   (`generator/transfer/transfer_loop.rs`), sharing
//!   [`non_regular_transfer_request`] so the diagnostic has one owner.

use std::io::{self, Read};
use std::sync::Arc;

use protocol::codec::{NDX_DEL_STATS, NDX_DONE, NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec};
use protocol::stats::DeleteStats;

use super::ReceiverContext;
use super::replay_error::ReplayStage;
use super::wire::SenderAttrs;
use crate::reader::ServerReader;

/// Which side of the connection is reading, mirroring upstream's `am_sender`
/// global and the `who_am_i()` tag in its diagnostics (`log.c:who_am_i()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamRole {
    /// Reading the receiver's replies (upstream `am_sender = 1`).
    Sender,
    /// Reading the sender's echoes (upstream `am_sender = 0`).
    Receiver,
}

impl StreamRole {
    /// Upstream's `am_sender` term in the `rsync.c:349` gate.
    const fn am_sender(self) -> bool {
        matches!(self, Self::Sender)
    }

    /// Upstream's `who_am_i()` for the process reading this stream.
    ///
    /// upstream: rsync.c:1074-1082
    const fn who(self) -> &'static str {
        match self {
            Self::Sender => "sender",
            Self::Receiver => "receiver",
        }
    }
}

/// The state a marker-aware NDX read mutates, inverted out of the classifier.
///
/// Implementors supply the role-specific effects of upstream's `read_loop`
/// branches; [`read_ndx_step`] owns the order in which they are consulted.
pub(crate) trait FlistMarkerSink {
    /// Bookkeeping captured before the NDX read and handed back to the branch
    /// that consumes flist bytes.
    ///
    /// The receiver uses it to snapshot the raw read counter so a sub-list
    /// header or the EOF marker is billed to `flist_size`, exactly as upstream
    /// brackets `recv_file_list()` with `stats.total_read` (`flist.c:3233`,
    /// `flist.c:3437`).
    type FrameMark: Copy;

    /// Which side is reading (upstream `am_sender` / `who_am_i()`).
    fn role(&self) -> StreamRole;

    /// The highest valid file index, for the `(%d - %d)` span upstream prints
    /// on rejection (`rsync.c:350-357`).
    fn last_file_ndx(&self) -> i32;

    /// The lowest index a live file list still owns: the oldest live list's
    /// gap slot, `first_flist->ndx_start - 1`.
    ///
    /// Together with [`Self::last_file_ndx`] it bounds the per-file indices
    /// [`read_ndx_and_attrs`] accepts. Not defaulted for the same reason as
    /// [`Self::ndx_is_active`]: a list released under INC_RECURSE moves the
    /// bound, and only the sink that owns the lists can say where it is.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:1059-1062` - `flist_for_ndx()` computes `first` this way.
    fn first_file_ndx(&self) -> i32;

    /// Whether `ndx` names a *live* entry - upstream's `F_IS_ACTIVE(file)`
    /// test.
    ///
    /// A peer that sends duplicate file-list entries gets one of them
    /// `clear_file()`d by `flist_sort_and_clean()`, which zeroes the basename
    /// and mode but leaves the slot indexable. Upstream refuses a transfer-phase
    /// index naming such a slot rather than dereferencing the cleared struct,
    /// because `f_name()` on it returns NULL.
    ///
    /// This is deliberately **not** defaulted: only a sink that owns a file list
    /// can answer, and a blanket `true` default would silently carry the guard
    /// past every future sink that forgets to override it. Sinks with no list of
    /// their own state that explicitly.
    ///
    /// # Upstream Reference
    ///
    /// - `receiver.c:961-971` - `recv_files()` refuses the inactive entry.
    /// - `sender.c:616-621` - `send_files()` refuses it identically.
    fn ndx_is_active(&self, ndx: i32) -> bool;

    /// Whether `ndx` names a *regular file* - upstream's `S_ISREG` term in the
    /// `ITEM_TRANSFER` guard.
    ///
    /// Consulted by [`read_ndx_and_attrs`] only once the attribute tail has
    /// decoded `ITEM_TRANSFER`; a frame that fails it is a hard protocol error
    /// ([`non_regular_transfer_request`]), never a skip. Like
    /// [`Self::ndx_is_active`], this is deliberately **not** defaulted so a
    /// future sink cannot silently carry the guard past a list it owns. A sink
    /// that cannot resolve the entry - no list of its own, or an index outside
    /// every segment - reports `true`, deferring to the guard that owns range
    /// faults rather than claiming them with the non-regular diagnostic.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:441-449` - `if (iflags & ITEM_TRANSFER)` refuses
    ///   `i < 0 || !S_ISREG(cur_flist->files[i]->mode)`.
    fn ndx_is_regular_file(&self, ndx: i32) -> bool;

    /// Whether `ndx` names a regular file cleared because its name could not be
    /// converted.
    ///
    /// Selects the text of a refusal that happens either way: upstream keeps
    /// the mode of such an entry, so it passes the `S_ISREG` test and is
    /// refused as cleared, while a cleared duplicate has no mode and fails it.
    ///
    /// # Upstream Reference
    ///
    /// - `flist.c:1086-1095` - a failed conversion empties only the name.
    /// - `receiver.c:961-971` - the refusal such an entry reaches.
    fn ndx_is_unnamed_file(&self, _ndx: i32) -> bool {
        false
    }

    /// Captures [`Self::FrameMark`] before the NDX is read.
    fn begin_frame(&mut self) -> Self::FrameMark;

    /// Consumes the deletion counters of an `NDX_DEL_STATS` frame.
    ///
    /// upstream: `rsync.c:344-346` - `read_del_stats(f_in)`, plus
    /// `write_del_stats(f_out)` when `am_sender && am_server`. oc's server
    /// sender emits its counters from its own goodbye sequence rather than from
    /// inside this loop, so the echo is the implementor's business.
    fn on_del_stats(&mut self, stats: &DeleteStats) -> io::Result<()>;

    /// Upstream `inc_recurse`: whether this reader may grow its file list from
    /// the stream at all (`rsync.c:349`).
    ///
    /// Defaults to `false`, which makes every sub-list marker a protocol
    /// violation - the correct answer for a call site outside the lazy
    /// file-list window.
    fn inc_recurse(&self) -> bool {
        false
    }

    /// Records that the sub-list stream has ended (`rsync.c:361`).
    ///
    /// Unreachable unless [`Self::inc_recurse`] is true and the role is the
    /// receiver, because the `rsync.c:349` gate runs first; the default is the
    /// no-lazy-file-list case, which tracks no such flag.
    fn set_flist_eof(&mut self, _mark: Self::FrameMark) {}

    /// Records that the peer's `NDX_DONE` was consumed.
    ///
    /// On an INC_RECURSE receiver each one frees the oldest received flist
    /// (`receiver.c:923-932`), which is what [`Self::all_flists_freed`]
    /// counts. The default is the no-lazy-file-list case, which frees nothing.
    fn on_ndx_done(&mut self) {}

    /// Consumes the peer's `NDX_DONE` as the echo of a per-segment `NDX_DONE`
    /// this side wrote mid-walk, freeing the oldest list, when one is owed.
    ///
    /// Upstream's receiver frees `first_flist` on such an `NDX_DONE` and keeps
    /// reading while lists remain (`receiver.c:923-932`), so the generator never
    /// waits for the echo. The default owes none.
    fn absorb_segment_echo(&mut self) -> bool {
        false
    }

    /// Upstream `inc_recurse && !first_flist`: the sender's `NDX_DONE`s have
    /// freed every received flist, so a further sub-list marker is a protocol
    /// violation (`flist.c:3240-3251`).
    ///
    /// Defaults to `false`; only a receiver that negotiated INC_RECURSE tracks
    /// the frees.
    fn all_flists_freed(&self) -> bool {
        false
    }

    /// Receives one INC_RECURSE sub-list segment framed by the raw marker
    /// `raw_ndx` (`rsync.c:384` - `recv_file_list(f_in, ndx)`).
    ///
    /// Unreachable unless [`Self::inc_recurse`] is true and the role is the
    /// receiver; the default restates the `rsync.c:349` rejection so no call
    /// site can silently grow a list it does not own.
    fn receive_segment<R: Read + ?Sized>(
        &mut self,
        _reader: &mut R,
        raw_ndx: i32,
        _mark: Self::FrameMark,
    ) -> io::Result<()> {
        Err(invalid_file_index(
            raw_ndx,
            self.last_file_ndx(),
            self.role(),
        ))
    }
}

/// A sink for call sites that must never grow a file list.
///
/// Upstream reaches `read_ndx_and_attrs()` from places where `inc_recurse` is
/// off or `am_sender` is set (`main.c:978` `read_final_goodbye()` on the sender
/// being the clearest); there every marker trips the `rsync.c:349` gate. This
/// is that peer expressed as a value.
///
/// Deletion counters are read off the wire (upstream drains them before the
/// gate) and discarded: oc's receiver runs its delete pass inline and reports
/// from `pending_del_stats`, so a peer-supplied echo carries no new information.
pub(crate) struct NoLazyFlist {
    role: StreamRole,
    first_file_ndx: i32,
    last_file_ndx: i32,
    all_flists_freed: bool,
}

impl NoLazyFlist {
    /// Builds the rejecting sink for `role`, whose highest valid file index is
    /// `last_file_ndx`. The lowest is `-1`, a single list's gap slot, until
    /// [`Self::with_first_file_ndx`] says otherwise.
    pub(crate) const fn new(role: StreamRole, last_file_ndx: i32) -> Self {
        Self {
            role,
            first_file_ndx: -1,
            last_file_ndx,
            all_flists_freed: false,
        }
    }

    /// Carries the reader's [`FlistMarkerSink::first_file_ndx`], so a released
    /// INC_RECURSE list stays out of range here too.
    pub(crate) const fn with_first_file_ndx(mut self, first: i32) -> Self {
        self.first_file_ndx = first;
        self
    }

    /// Carries the reader's [`FlistMarkerSink::all_flists_freed`] state, so a
    /// sub-list marker after the final flist was freed gets upstream's
    /// `flist.c:3241` refusal rather than the generic `rsync.c:349` one.
    pub(crate) const fn with_all_flists_freed(mut self, freed: bool) -> Self {
        self.all_flists_freed = freed;
        self
    }
}

impl FlistMarkerSink for NoLazyFlist {
    type FrameMark = ();

    fn role(&self) -> StreamRole {
        self.role
    }

    fn last_file_ndx(&self) -> i32 {
        self.last_file_ndx
    }

    fn first_file_ndx(&self) -> i32 {
        self.first_file_ndx
    }

    fn ndx_is_active(&self, _ndx: i32) -> bool {
        // This sink carries a bound, not a list, so it cannot see a cleared
        // slot. Reporting every index active leaves the decision to the range
        // guard above, which is the only one it has the state to make.
        true
    }

    fn ndx_is_regular_file(&self, _ndx: i32) -> bool {
        // Same as `ndx_is_active`: with no list there is no mode to test, so
        // the guard defers to the owners of what this sink can see.
        true
    }

    fn begin_frame(&mut self) {}

    fn on_del_stats(&mut self, _stats: &DeleteStats) -> io::Result<()> {
        Ok(())
    }

    fn all_flists_freed(&self) -> bool {
        self.all_flists_freed
    }
}

/// One iteration of upstream's `read_loop` (`rsync.c:335-387`).
///
/// Every variant names the branch that produced it so a reordering of
/// [`read_ndx_step`] is observable in tests, not just a behaviour change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NdxStep {
    /// `ndx >= 0`: a per-file index; the loop ends here (`rsync.c:339-340`).
    File(i32),
    /// `NDX_DONE`: phase complete, no attribute tail follows
    /// (`rsync.c:341-342`).
    Done,
    /// `NDX_DONE` echoing a per-segment `NDX_DONE` this receiver wrote mid-walk:
    /// the oldest list was freed and the read loop goes on
    /// (`receiver.c:923-932`).
    SegmentEcho,
    /// `NDX_DEL_STATS`: five deletion varints were drained (`rsync.c:343-348`).
    DelStats,
    /// `NDX_FLIST_EOF`: the sub-list stream ended (`rsync.c:360-366`).
    FlistEof,
    /// A sub-list segment for `dir_ndx` was received (`rsync.c:367-386`).
    Segment(i32),
}

/// Terminal outcome of upstream's `read_loop`: the only two ways out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NdxFrame {
    /// A per-file index whose attribute tail is still on the wire.
    File(i32),
    /// `NDX_DONE`, which upstream returns before reading any attributes.
    Done,
}

/// Builds upstream's `rsync.c:355-357` rejection.
///
/// Upstream's line, `Invalid file index: %d (%d - %d) [%s]`, with `who_am_i()`
/// in the brackets. Tagged as a protocol violation so the exit-code mapper
/// yields `RERR_PROTOCOL` (2), matching `exit_cleanup(RERR_PROTOCOL)` at
/// `rsync.c:358`.
pub(crate) fn invalid_file_index(ndx: i32, last: i32, role: StreamRole) -> io::Error {
    protocol::protocol_violation(format!(
        "Invalid file index: {ndx} ({NDX_DONE} - {last}) [{}]",
        role.who()
    ))
}

/// Builds upstream's `flist_for_ndx()` rejection of an index no live list
/// owns.
///
/// Upstream's line, `File-list index %d not in %d - %d (%s) [%s]`, with
/// `who_am_i()` in the last brackets. Tagged as a protocol violation for
/// `RERR_PROTOCOL` (2).
///
/// # Upstream Reference
///
/// - `rsync.c:1063-1068` - `flist_for_ndx(ndx, "read_ndx_and_attrs")`.
pub(crate) fn file_list_index_not_live(
    ndx: i32,
    first: i32,
    last: i32,
    role: StreamRole,
) -> io::Error {
    protocol::protocol_violation(format!(
        "File-list index {ndx} not in {first} - {last} (read_ndx_and_attrs) [{}]",
        role.who()
    ))
}

/// Builds upstream's cleared-entry rejection.
///
/// Upstream prints the bare `rsync: refusing transfer of cleared file index %d`
/// at both sites, with no role. Tagged as a protocol violation so the
/// exit-code mapper yields `RERR_PROTOCOL` (2), matching
/// `exit_cleanup(RERR_PROTOCOL)` at both sites.
///
/// # Upstream Reference
///
/// - `receiver.c:961-971` - `recv_files()`.
/// - `sender.c:616-621` - `send_files()`.
pub(crate) fn cleared_file_index(ndx: i32) -> io::Error {
    protocol::protocol_violation(format!(
        "rsync: refusing transfer of cleared file index {ndx}"
    ))
}

/// Builds upstream's `rsync.c:444-446` rejection of an `ITEM_TRANSFER` frame
/// that does not name a regular file.
///
/// Upstream's line, `received request to transfer non-regular file: %d [%s]`,
/// with `who_am_i()` in the brackets. Tagged as a protocol violation so the
/// exit-code mapper yields `RERR_PROTOCOL` (2), matching
/// `exit_cleanup(RERR_PROTOCOL)` at `rsync.c:447`.
///
/// Shared by [`read_ndx_and_attrs`] and the sender's open-coded request read
/// (`generator/transfer/transfer_loop.rs`) so the message has a single owner.
pub(crate) fn non_regular_transfer_request(ndx: i32, role: StreamRole) -> io::Error {
    protocol::protocol_violation(format!(
        "received request to transfer non-regular file: {ndx} [{}]",
        role.who()
    ))
}

/// Builds the refusal for a sub-list marker that arrives after the sender's
/// `NDX_DONE`s have freed every received flist.
///
/// Upstream's bare line, with no role. Tagged as a protocol violation so the
/// exit-code mapper yields `RERR_PROTOCOL` (2).
///
/// # Upstream Reference
///
/// - `flist.c:3240-3251` - `recv_file_list()` refuses `dir_ndx >= 0` while
///   `first_flist` is NULL, before touching the stale `dir_flist`.
pub(crate) fn subflist_after_final_flist_freed() -> io::Error {
    protocol::protocol_violation("rsync: refusing sub-flist after final flist was freed")
}

/// Reads and classifies exactly one NDX frame, running the marker side effects
/// through `sink`.
///
/// This is one iteration of upstream's `read_loop`; the branch order is the
/// contract. Callers that want upstream's *whole* loop use
/// [`read_marker_aware_ndx`]; callers that must react to each marker as it
/// lands (the lazy sub-list fetch, which may not over-read past the segment it
/// needed) drive this directly.
///
/// # Upstream Reference
///
/// - `rsync.c:335-387` - `read_loop`
pub(crate) fn read_ndx_step<R, C, S>(
    reader: &mut R,
    ndx_codec: &mut C,
    sink: &mut S,
) -> io::Result<NdxStep>
where
    R: Read + ?Sized,
    C: NdxCodec + ?Sized,
    S: FlistMarkerSink + ?Sized,
{
    let mark = sink.begin_frame();
    let ndx = ndx_codec.read_ndx(reader)?;

    // upstream: rsync.c:339-340 - a real file index leaves the loop.
    if ndx >= 0 {
        return Ok(NdxStep::File(ndx));
    }

    // upstream: rsync.c:341-342 - NDX_DONE returns before any attribute byte.
    if ndx == NDX_DONE {
        // upstream: receiver.c:923-932 - an echo of a segment release frees
        // that list and the loop continues.
        if sink.absorb_segment_echo() {
            return Ok(NdxStep::SegmentEcho);
        }
        sink.on_ndx_done();
        return Ok(NdxStep::Done);
    }

    // upstream: rsync.c:343-348 - drained ahead of the inc_recurse gate below,
    // so a peer without INC_RECURSE still consumes the counters instead of
    // desyncing on them.
    if ndx == NDX_DEL_STATS {
        let stats = DeleteStats::read_from(reader)?;
        sink.on_del_stats(&stats)?;
        return Ok(NdxStep::DelStats);
    }

    // upstream: flist.c:3241 recv_file_list() - `inc_recurse && dir_ndx >= 0`
    // with `first_flist` already NULL. Checked ahead of the rsync.c:349 gate
    // because a phase-boundary sink reports no lazy file list of its own.
    if ndx <= NDX_FLIST_OFFSET && sink.all_flists_freed() {
        return Err(subflist_after_final_flist_freed());
    }

    // upstream: rsync.c:349-359 - every remaining negative value is a file-list
    // marker, which only a receiver inside the INC_RECURSE window may consume.
    if !sink.inc_recurse() || sink.role().am_sender() {
        return Err(invalid_file_index(ndx, sink.last_file_ndx(), sink.role()));
    }

    // upstream: rsync.c:360-366 - flist_eof = 1. See the module docs for why
    // nothing is written back here.
    if ndx == NDX_FLIST_EOF {
        sink.set_flist_eof(mark);
        return Ok(NdxStep::FlistEof);
    }

    // upstream: rsync.c:367-386 - dir_ndx = NDX_FLIST_OFFSET - ndx, then
    // recv_file_list(f_in, ndx). The range check against dir_flist->used
    // (rsync.c:368-376) lives in the sink's segment receiver.
    sink.receive_segment(reader, ndx, mark)?;
    Ok(NdxStep::Segment(NDX_FLIST_OFFSET - ndx))
}

/// Runs upstream's `read_loop` for a call site that reads **no** attribute
/// tail, consuming markers until a per-file index or `NDX_DONE` surfaces.
///
/// oc's phase-boundary and goodbye reads accept only `NDX_DONE`; a per-file
/// index there is a protocol violation the caller reports without ever needing
/// its attributes. Because no `iflags` is decoded, the protocol-29 keep-alive
/// re-entry (`rsync.c:393-398`, predicated on `iflags == ITEM_IS_NEW`) cannot
/// apply to this entry point - that seam belongs to [`read_ndx_and_attrs`].
///
/// # Upstream Reference
///
/// - `rsync.c:335-387` - `read_loop`
pub(crate) fn read_marker_aware_ndx<R, C, S>(
    reader: &mut R,
    ndx_codec: &mut C,
    sink: &mut S,
) -> io::Result<NdxFrame>
where
    R: Read + ?Sized,
    C: NdxCodec + ?Sized,
    S: FlistMarkerSink + ?Sized,
{
    loop {
        match read_ndx_step(reader, ndx_codec, sink)? {
            NdxStep::File(ndx) => return Ok(NdxFrame::File(ndx)),
            NdxStep::Done => return Ok(NdxFrame::Done),
            NdxStep::SegmentEcho | NdxStep::DelStats | NdxStep::FlistEof | NdxStep::Segment(_) => {}
        }
    }
}

/// Upstream `read_ndx_and_attrs()` end to end: the marker loop plus the
/// attribute tail, which `NDX_DONE` deliberately skips.
///
/// `None` is `NDX_DONE`. Returning the attributes only alongside a per-file
/// index is what makes it impossible to consume the two phantom `iflags` bytes
/// that upstream never sends after `NDX_DONE` (`rsync.c:341-342`).
///
/// The attribute read sits **inside** the loop on purpose. Upstream's
/// `read_loop` has a second entry point *after* `iflags` is decoded: the
/// protocol-29 keep-alive branch (`rsync.c:392-397`) `goto`s back into it, and
/// [`NdxAttrsStep::Marker`] is that re-entry.
///
/// # Upstream Reference
///
/// - `rsync.c:328-453` - `read_ndx_and_attrs()`
/// - `rsync.c:335` - the `read_loop:` label this `loop` stands for
pub(crate) fn read_ndx_and_attrs<R, C, S>(
    reader: &mut R,
    ndx_codec: &mut C,
    sink: &mut S,
    preserve_xattrs: bool,
    want_xattr_optim: bool,
) -> io::Result<Option<(i32, SenderAttrs)>>
where
    R: Read + ?Sized,
    C: NdxCodec + ?Sized,
    S: FlistMarkerSink + ?Sized,
{
    loop {
        match read_ndx_and_attrs_step(reader, ndx_codec, sink, preserve_xattrs, want_xattr_optim)? {
            NdxAttrsStep::Item(ndx, attrs) => return Ok(Some((ndx, attrs))),
            NdxAttrsStep::Done => return Ok(None),
            NdxAttrsStep::Marker => {}
        }
    }
}

/// What the sender answered to the receiver's requests.
pub(crate) enum Reply {
    /// The head of a reply: a file index with its attributes.
    Item(i32, SenderAttrs),
    /// The sender declined this file (`MSG_NO_SEND`); no reply follows for it.
    Declined(i32),
    /// The sender's `NDX_DONE`: its phase boundary, whatever is still
    /// outstanding.
    PhaseEnd,
}

/// Reads the head of the next reply to a request.
///
/// This is [`read_ndx_and_attrs`] for a caller that awaits an answer. The
/// sender reports a file it cannot send as a message instead of a reply, so
/// that is looked for before every index and only there: a decline that arrives
/// in the middle of another file's data waits until that file is read.
///
/// # Upstream Reference
///
/// - `io.c:1959-1975` - `MSG_NO_SEND` goes to the generator, which retires the
///   entry by index (`got_flist_entry_status()`, io.c:1319-1370).
/// - `receiver.c:961-971` - `recv_files()` refuses an index whose entry is not
///   `F_IS_ACTIVE` before doing anything else with it.
pub(crate) fn read_reply<R, C, S>(
    reader: &mut ServerReader<R>,
    ndx_codec: &mut C,
    sink: &mut S,
    preserve_xattrs: bool,
    want_xattr_optim: bool,
) -> io::Result<Reply>
where
    R: Read,
    C: NdxCodec + ?Sized,
    S: FlistMarkerSink + ?Sized,
{
    loop {
        if let Some(ndx) = reader.next_declined()? {
            return Ok(Reply::Declined(ndx));
        }
        match read_ndx_and_attrs_step(reader, ndx_codec, sink, preserve_xattrs, want_xattr_optim)? {
            NdxAttrsStep::Item(ndx, attrs) => {
                if !sink.ndx_is_active(ndx) {
                    return Err(cleared_file_index(ndx));
                }
                return Ok(Reply::Item(ndx, attrs));
            }
            NdxAttrsStep::Done => return Ok(Reply::PhaseEnd),
            NdxAttrsStep::Marker => {}
        }
    }
}

/// Outcome of one pass through [`read_ndx_and_attrs`]'s loop.
enum NdxAttrsStep {
    /// A per-file index and its attributes.
    Item(i32, SenderAttrs),
    /// `NDX_DONE`.
    Done,
    /// A marker or keep-alive, consumed; the loop goes round again.
    Marker,
}

/// One pass through [`read_ndx_and_attrs`]'s loop: one NDX frame and, for a
/// per-file index, its attributes and the checks on both.
fn read_ndx_and_attrs_step<R, C, S>(
    reader: &mut R,
    ndx_codec: &mut C,
    sink: &mut S,
    preserve_xattrs: bool,
    want_xattr_optim: bool,
) -> io::Result<NdxAttrsStep>
where
    R: Read + ?Sized,
    C: NdxCodec + ?Sized,
    S: FlistMarkerSink + ?Sized,
{
    let protocol_version = ndx_codec.protocol_version();

    // upstream: rsync.c:335-387 - the marker loop.
    let ndx = match read_ndx_step(reader, ndx_codec, sink)? {
        NdxStep::File(ndx) => ndx,
        NdxStep::Done => return Ok(NdxAttrsStep::Done),
        NdxStep::SegmentEcho | NdxStep::DelStats | NdxStep::FlistEof | NdxStep::Segment(_) => {
            return Ok(NdxAttrsStep::Marker);
        }
    };

    // upstream: rsync.c:389-390 - the index is checked before the fields the
    // flags announce are read.
    let iflags = SenderAttrs::read_iflags(reader, protocol_version)?;

    // upstream: rsync.c:392-397 - the protocol-29 keep-alive frame:
    //   if (protocol_version < 30 && ndx == cur_flist->used && iflags == ITEM_IS_NEW)
    //       goto read_loop;
    // A <=3.0.x peer running --timeout writes `NDX == cur_flist->used`
    // followed by `iflags == ITEM_IS_NEW` as its keep-alive (3.0.9
    // io.c:1041-1056); the frame names no entry and is consumed by
    // re-entering the loop. `last_file_ndx() + 1` is `cur_flist->used`:
    // at protocol < 30 there is no INC_RECURSE, so `ndx_start` is 0 and
    // the highest valid index is `used - 1`. The `if (am_sender)
    // maybe_send_keepalive(...)` reply half (rsync.c:394-395) lives with
    // the sender's open-coded request loop
    // (`generator/transfer/transfer_loop.rs`), the only `am_sender`
    // reader; every sink routed here reads as the receiving side, which
    // upstream answers with silence.
    if protocol_version < 30
        && ndx == sink.last_file_ndx() + 1
        && iflags == SenderAttrs::ITEM_IS_NEW
    {
        return Ok(NdxAttrsStep::Marker);
    }

    // upstream: rsync.c:399 - flist_for_ndx(ndx, "read_ndx_and_attrs")
    // refuses an index outside every live list, including one the
    // receiver's NDX_DONEs have already freed (receiver.c:923-932).
    let (first, last) = (sink.first_file_ndx(), sink.last_file_ndx());
    if ndx < first || ndx > last {
        return Err(file_list_index_not_live(ndx, first, last, sink.role()));
    }

    // upstream: rsync.c:409-436 - the optional basis-type byte and xname.
    let mut attrs = SenderAttrs::read_names(reader, iflags)?;

    // upstream: rsync.c:441-449 - an ITEM_TRANSFER frame must name a
    // regular file: `i = ndx - cur_flist->ndx_start; if (i < 0 ||
    // !S_ISREG(cur_flist->files[i]->mode))` is a hard protocol error on
    // whichever end read the frame, never a skip. The `i < 0` half is a
    // gap/stale index, which no sink resolves to a regular entry; a range
    // fault the sink cannot resolve at all is deferred to the guard that
    // owns it (see `FlistMarkerSink::ndx_is_regular_file`).
    if attrs.iflags & SenderAttrs::ITEM_TRANSFER != 0 && !sink.ndx_is_regular_file(ndx) {
        return Err(if sink.ndx_is_unnamed_file(ndx) {
            cleared_file_index(ndx)
        } else {
            non_regular_transfer_request(ndx, sink.role())
        });
    }

    // upstream: receiver.c:987-989 - read by the caller of
    // read_ndx_and_attrs(), once the row itself is accepted.
    attrs.read_xattr_values(reader, preserve_xattrs, want_xattr_optim)?;

    Ok(NdxAttrsStep::Item(ndx, attrs))
}

/// The receiver's own state is the lazy file-list sink: it owns `file_list`,
/// `ndx_segments`, `flist_eof` and the sub-list decoder, so it delegates
/// straight to [`ReceiverContext::receive_one_extra_segment`] rather than
/// reimplementing segment reception.
impl FlistMarkerSink for ReceiverContext {
    /// The raw-read snapshot bracketing a flist span (`flist.c:3233`).
    type FrameMark = u64;

    fn role(&self) -> StreamRole {
        StreamRole::Receiver
    }

    fn last_file_ndx(&self) -> i32 {
        // upstream: rsync.c:351-354 - `first_flist->prev->ndx_start +
        // first_flist->prev->used - 1`, i.e. the last index of the newest
        // segment, or -1 when no list has been received yet or all are freed.
        if self.replay_freed_lists >= self.ndx_segments.len() {
            return -1;
        }
        let &(flat_start, ndx_start) = self
            .ndx_segments
            .last()
            .expect("initial segment always exists");
        let used = self.file_list.len().saturating_sub(flat_start) as i32;
        ndx_start + used - 1
    }

    fn first_file_ndx(&self) -> i32 {
        // upstream: rsync.c:1059-1062 - `first_flist->ndx_start - 1`. Segments
        // below `first_segment_idx` were freed in lockstep with the sender.
        self.ndx_segments
            .get(self.first_segment_idx.max(self.replay_freed_lists))
            .map_or(0, |&(_, ndx_start)| ndx_start - 1)
    }

    fn ndx_is_active(&self, ndx: i32) -> bool {
        // upstream: receiver.c:961-971 - `recv_files()` tests F_IS_ACTIVE on
        // the entry the peer's index resolves to. An NDX outside every segment
        // is a range fault, not a cleared entry, so it is deferred to the guard
        // that owns that diagnostic rather than reported as cleared here.
        self.wire_to_flat_ndx(ndx)
            .and_then(|flat| self.file_list.get(flat))
            .is_none_or(protocol::flist::FileEntry::is_active)
    }

    fn ndx_is_regular_file(&self, ndx: i32) -> bool {
        // upstream: rsync.c:441-449 - the receiver's half of the ITEM_TRANSFER
        // guard. An index outside every segment is a range fault owned by the
        // caller's echo-ordering check, so only an entry that resolves and is
        // not S_ISREG is reported through the non-regular diagnostic.
        self.wire_to_flat_ndx(ndx)
            .and_then(|flat| self.file_list.get(flat))
            .is_none_or(protocol::flist::FileEntry::is_file)
    }

    fn ndx_is_unnamed_file(&self, ndx: i32) -> bool {
        self.wire_to_flat_ndx(ndx)
            .is_some_and(|flat| self.unnamed_files.contains(&flat))
    }

    fn begin_frame(&mut self) -> u64 {
        // Snapshot before the ndx read: upstream's raw counter ticks on arrival
        // (io.c:1002), so a segment header or the EOF marker is attributed to an
        // adjacent recv_file_list span on any real link. The span is kept only
        // when the frame turns out to be flist traffic; NDX_DONE and per-file
        // replies are transfer-phase frames upstream never counts.
        self.flist_span_start()
    }

    fn on_del_stats(&mut self, _stats: &DeleteStats) -> io::Result<()> {
        // upstream: rsync.c:344 read_del_stats() folds the peer's counters into
        // the global stats. oc's receiver performs its delete pass inline and
        // reports from `pending_del_stats`, so the echoed copy is redundant; it
        // is drained purely to keep the stream aligned.
        Ok(())
    }

    fn inc_recurse(&self) -> bool {
        self.compat_flags
            .is_some_and(|f| f.contains(protocol::CompatibilityFlags::INC_RECURSE))
    }

    fn set_flist_eof(&mut self, mark: u64) {
        // upstream: rsync.c:363-364 - `[%s] flist_eof=1` at DEBUG_GTE(FLIST, 3)
        // when the marker-aware read consumes NDX_FLIST_EOF. Upstream's forked
        // receiver and generator each print a copy (the generator's from
        // io.c:2109); oc reads the stream once, so one line appears.
        protocol::flist::trace_flist_eof(protocol::flist::ProcessRole::Receiver);
        self.flist_eof = true;
        self.flist_span_end(mark);
        // upstream: rsync.c:364 - the receiver writes NDX_FLIST_EOF on to its
        // generator.
        if let Some(point) = self.fork_point() {
            point.forward_data(4);
        }
    }

    fn on_ndx_done(&mut self) {
        self.note_sender_ndx_done();
    }

    fn absorb_segment_echo(&mut self) -> bool {
        let segment = self.segments_released_mid_walk - self.segment_echoes_owed.len();
        let Some(bytes) = self.segment_echoes_owed.pop_front() else {
            return false;
        };
        self.unechoed_bytes -= bytes;
        self.note_sender_ndx_done();
        self.release_segment_locally(segment);
        true
    }

    fn all_flists_freed(&self) -> bool {
        // upstream: receiver.c:923-932 frees one flist per sender NDX_DONE, so
        // `first_flist` is NULL once the frees catch up with the lists received.
        self.inc_recurse() && self.sender_ndx_dones.get() >= self.ndx_segments.len()
    }

    fn receive_segment<R: Read + ?Sized>(
        &mut self,
        reader: &mut R,
        raw_ndx: i32,
        mark: u64,
    ) -> io::Result<()> {
        let after_flist_eof = self.flist_eof;
        let Some(point) = self.fork_point().map(Arc::clone) else {
            self.receive_one_extra_segment(reader, raw_ndx, mark)?;
            // upstream: a dry run's generator keeps no file in progress
            // (generator.c:2866), so past NDX_FLIST_EOF it has freed every
            // list. The receiver still holds one and takes the sub-list; the
            // copy it forwards is refused by the generator (flist.c:3241).
            if after_flist_eof
                && self.config.flags.dry_run
                && self.replay_stage == ReplayStage::Rows
            {
                self.replay_stage = ReplayStage::ListForwardedTooLate;
                return Err(subflist_after_final_flist_freed());
            }
            return Ok(());
        };
        // upstream: rsync.c:382-386 - start_flist_forward() writes the dir
        // index as a 4-byte int, then read_buf() copies every byte the
        // sub-list decoder consumes to the generator (io.c:2302-2323).
        let mut counted = CountedRead {
            inner: reader,
            count: 0,
        };
        let received = self.receive_one_extra_segment(&mut counted, raw_ndx, mark);
        point.forward_data(4 + counted.count);
        received.map(|_| ())
    }
}

/// Counts the bytes a sub-list read consumes: the payload upstream's receiver
/// forwards to its generator.
struct CountedRead<'a, R: ?Sized> {
    inner: &'a mut R,
    count: u64,
}

impl<R: Read + ?Sized> Read for CountedRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
