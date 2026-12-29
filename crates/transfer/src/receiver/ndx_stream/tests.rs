//! Branch-order tests for the shared marker-aware NDX reader.
//!
//! Every case here pins a specific line of upstream's `read_loop`
//! (`rsync.c:335-453`). They are written so that *reordering* the branches
//! fails them, not merely changing what each branch does: the `NDX_DEL_STATS`
//! cases run against a sink whose `inc_recurse` is off, which only passes while
//! `rsync.c:343-348` is evaluated ahead of the `rsync.c:349` gate, and the
//! `NDX_DONE` case asserts the reader position so a stray attribute read is
//! visible.
//!
//! Wire bytes are built with the same encoders the receiver's other wire-parity
//! tests use (`create_ndx_codec` for framing, `FileListWriter` for sub-list
//! entries).

use std::ffi::OsString;
use std::io::Cursor;
use std::path::PathBuf;

use protocol::codec::{
    NDX_DEL_STATS, NDX_DONE, NDX_FLIST_EOF, NDX_FLIST_OFFSET, NdxCodec, NdxCodecEnum,
    create_ndx_codec,
};
use protocol::flist::{FileEntry, FileListWriter};
use protocol::stats::DeleteStats;
use protocol::{CompatibilityFlags, ProtocolVersion};

use super::*;
use crate::config::ServerConfig;
use crate::handshake::HandshakeResult;
use crate::receiver::file_list::DirFlist;
use crate::role::ServerRole;

const PROTOCOL: u8 = 32;

/// Protocol-32 receiver config with no flags set.
fn test_config() -> ServerConfig {
    ServerConfig {
        role: ServerRole::Receiver,
        protocol: ProtocolVersion::try_from(PROTOCOL).unwrap(),
        flag_string: "-logDtpre.".to_owned(),
        args: vec![OsString::from(".")],
        ..Default::default()
    }
}

/// Protocol-32 handshake carrying `flags`.
fn test_handshake(flags: Option<CompatibilityFlags>) -> HandshakeResult {
    HandshakeResult {
        protocol: ProtocolVersion::try_from(PROTOCOL).unwrap(),
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,
        io_timeout: None,
        negotiated_algorithms: None,
        compat_flags: flags,
        checksum_seed: 0,
    }
}

/// An INC_RECURSE receiver that has already seen `dirs` level-1 directories,
/// so their `dir_ndx` values pass the fail-closed range check.
fn inc_recurse_receiver(dirs: &[&str]) -> ReceiverContext {
    let mut ctx = ReceiverContext::new_for_test(
        &test_handshake(Some(CompatibilityFlags::INC_RECURSE)),
        test_config(),
    );
    ctx.dir_flist = DirFlist::with_active(dirs.iter().copied());
    ctx
}

/// Appends one sub-list segment for `dir_ndx` (header + entries + end marker).
fn push_segment(wire: &mut Vec<u8>, codec: &mut NdxCodecEnum, dir_ndx: i32, entries: &[&str]) {
    let protocol = ProtocolVersion::try_from(PROTOCOL).unwrap();
    let mut writer = FileListWriter::new(protocol);
    codec
        .write_ndx(wire, NDX_FLIST_OFFSET - dir_ndx)
        .expect("segment header encodes");
    for name in entries {
        let mut entry = FileEntry::new_file(PathBuf::from(*name), 8, 0o100644);
        entry.set_mtime(1_700_000_000, 0);
        writer.write_entry(wire, &entry).expect("entry encodes");
    }
    writer.write_end(wire, None).expect("end marker encodes");
}

/// Appends a per-file echo: NDX plus the two-byte protocol >= 29 `iflags` word.
fn push_file_echo(wire: &mut Vec<u8>, codec: &mut NdxCodecEnum, ndx: i32, iflags: u16) {
    codec.write_ndx(wire, ndx).expect("file ndx encodes");
    wire.extend_from_slice(&iflags.to_le_bytes());
}

/// Appends an `NDX_DEL_STATS` frame carrying `stats`.
fn push_del_stats(wire: &mut Vec<u8>, codec: &mut NdxCodecEnum, stats: &DeleteStats) {
    codec
        .write_ndx(wire, NDX_DEL_STATS)
        .expect("del-stats marker encodes");
    stats.write_to(wire).expect("del-stats varints encode");
}

/// A sub-list marker arriving BETWEEN two per-file echoes is consumed in full;
/// only the file indices surface to the caller.
///
/// WHY: upstream `rsync.c:367-386` handles the marker inside `read_loop` and
/// `continue`s, so the sender may interleave sub-list traffic with per-file
/// echoes at any point. A reader that surfaced the marker (or that decoded its
/// leading `0xFF` byte as an `iflags` word) would desync the transfer stream.
#[test]
fn segment_between_file_echoes_is_consumed_and_never_surfaces() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    // Wire 0 is the initial list's gap slot; the sub-list lands at 2..=3.
    push_file_echo(&mut wire, &mut codec, 0, 0);
    push_segment(&mut wire, &mut codec, 0, &["d0/a.txt", "d0/b.txt"]);
    push_file_echo(&mut wire, &mut codec, 3, 0);

    let mut ctx = inc_recurse_receiver(&["d0"]);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let (first, _) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut ctx, false, false)
        .expect("first echo decodes")
        .expect("a per-file index, not NDX_DONE");
    assert_eq!(first, 0);
    assert_eq!(ctx.file_list().len(), 0, "no segment consumed yet");

    let (second, _) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut ctx, false, false)
        .expect("the interleaved segment is consumed, then the next echo decodes")
        .expect("a per-file index, not NDX_DONE");
    assert_eq!(second, 3, "only file NDXs surface");
    assert_eq!(
        ctx.file_list().len(),
        2,
        "the interleaved sub-list was appended as a side effect"
    );
    assert!(!ctx.flist_eof);
}

/// `NDX_FLIST_EOF` mid-transfer sets `flist_eof` and does not surface.
///
/// WHY: upstream `rsync.c:360-366` sets the flag and `continue`s - it never
/// leaves the loop - so the caller's next value must be the following frame.
/// The receiver relies on this flag to stop pulling segments; surfacing the
/// marker instead would strand the lazy fetch loop.
#[test]
fn flist_eof_sets_the_flag_and_continues() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    codec.write_ndx(&mut wire, NDX_FLIST_EOF).unwrap();
    push_file_echo(&mut wire, &mut codec, 0, 0);

    let mut ctx = inc_recurse_receiver(&["d0"]);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let (ndx, _) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut ctx, false, false)
        .expect("the terminator is consumed, then the echo decodes")
        .expect("a per-file index, not NDX_DONE");
    assert_eq!(ndx, 0);
    assert!(ctx.flist_eof, "NDX_FLIST_EOF must set flist_eof");
}

/// Sub-list `dir_ndx` values are NOT monotonic and NOT contiguous.
///
/// WHY: upstream's sender walks its dir_flist while *appending* newly
/// discovered subdirectories to it (`flist.c:2278-2284` `add_dirs_to_tree()`), so an `-a` pull of a
/// nested tree interleaves level-1 directories with their children. A measured
/// upstream oracle produced the header sequence `1, 9, 2, 10, 3, 11`. The
/// range check (`rsync.c:368-376` / `flist.c:3252-3253`) is the ONLY constraint:
/// any validation that assumed ordering or contiguity would reject a legitimate
/// upstream stream.
#[test]
fn non_monotonic_dir_ndx_sequence_is_accepted() {
    const OBSERVED: [i32; 6] = [1, 9, 2, 10, 3, 11];

    let dirs: Vec<String> = (0..12).map(|i| format!("d{i}")).collect();
    let dir_refs: Vec<&str> = dirs.iter().map(String::as_str).collect();

    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    for dir_ndx in OBSERVED {
        let entry = format!("d{dir_ndx}/f.txt");
        push_segment(&mut wire, &mut codec, dir_ndx, &[entry.as_str()]);
    }
    codec.write_ndx(&mut wire, NDX_FLIST_EOF).unwrap();

    let mut ctx = inc_recurse_receiver(&dir_refs);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let mut seen = Vec::new();
    loop {
        match read_ndx_step(&mut reader, &mut read_codec, &mut ctx).expect("segment decodes") {
            NdxStep::Segment(dir_ndx) => seen.push(dir_ndx),
            NdxStep::FlistEof => break,
            other => panic!("unexpected frame {other:?}"),
        }
    }

    assert_eq!(
        seen,
        OBSERVED.to_vec(),
        "every out-of-order dir_ndx must be accepted in arrival order"
    );
    assert_eq!(ctx.file_list().len(), OBSERVED.len());
}

/// `NDX_DEL_STATS` is drained even by a reader whose `inc_recurse` is off.
///
/// WHY: upstream evaluates the `NDX_DEL_STATS` branch (`rsync.c:343-348`)
/// BEFORE the `!inc_recurse || am_sender` gate (`rsync.c:349`). Moving the gate
/// ahead of it would make a plain non-incremental peer abort on a frame it is
/// required to consume, and would desync the five varints that follow.
#[test]
fn del_stats_is_drained_before_the_inc_recurse_gate() {
    let stats = DeleteStats {
        files: 4,
        dirs: 3,
        symlinks: 2,
        devices: 1,
        specials: 5,
    };
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_del_stats(&mut wire, &mut codec, &stats);
    codec.write_ndx(&mut wire, NDX_DONE).unwrap();

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 5);
    assert!(!sink.inc_recurse(), "the gate term under test is off");

    let mut reader = Cursor::new(wire.clone());
    let mut read_codec = create_ndx_codec(PROTOCOL);
    assert_eq!(
        read_ndx_step(&mut reader, &mut read_codec, &mut sink).unwrap(),
        NdxStep::DelStats
    );
    assert_eq!(
        read_ndx_step(&mut reader, &mut read_codec, &mut sink).unwrap(),
        NdxStep::Done
    );
    assert_eq!(
        reader.position() as usize,
        wire.len(),
        "the five deletion varints must be fully consumed"
    );
}

/// The sender drains `NDX_DEL_STATS` too, and hands the counters to its sink.
///
/// WHY: `rsync.c:343-348` runs before `rsync.c:349`, so `am_sender` does not
/// exempt the sender from draining. This is what lets the generator accumulate
/// the receiver's deletion counts during `read_final_goodbye()`
/// (`main.c:978`).
#[test]
fn sender_drains_del_stats_and_receives_the_counters() {
    /// Records every drained frame so the ordering claim is observable.
    struct RecordingSink(Vec<DeleteStats>);

    impl FlistMarkerSink for RecordingSink {
        type FrameMark = ();

        fn role(&self) -> StreamRole {
            StreamRole::Sender
        }

        fn last_file_ndx(&self) -> i32 {
            9
        }

        fn first_file_ndx(&self) -> i32 {
            -1
        }

        fn ndx_is_active(&self, _ndx: i32) -> bool {
            // No file list here; the cleared-entry test is exercised by the
            // sinks that own one.
            true
        }

        fn ndx_is_regular_file(&self, _ndx: i32) -> bool {
            // No file list here; the non-regular guard is exercised by the
            // sinks that own one.
            true
        }

        fn begin_frame(&mut self) {}

        fn on_del_stats(&mut self, stats: &DeleteStats) -> io::Result<()> {
            self.0.push(*stats);
            Ok(())
        }

        // The sender reports INC_RECURSE truthfully; `am_sender` is what
        // rejects markers (see `marker_rejected_by_sender_with_upstream_text`).
        fn inc_recurse(&self) -> bool {
            true
        }
    }

    let stats = DeleteStats {
        files: 7,
        dirs: 1,
        symlinks: 0,
        devices: 0,
        specials: 2,
    };
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_del_stats(&mut wire, &mut codec, &stats);
    codec.write_ndx(&mut wire, NDX_DONE).unwrap();

    let mut sink = RecordingSink(Vec::new());
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    assert_eq!(
        read_marker_aware_ndx(&mut reader, &mut read_codec, &mut sink).unwrap(),
        NdxFrame::Done
    );
    assert_eq!(sink.0, vec![stats], "the drained counters reach the sink");
}

/// `NDX_DONE` returns without consuming the attribute tail.
///
/// WHY: upstream `rsync.c:341-342` returns from inside the loop, *before* the
/// `read_shortint()` at `rsync.c:389`. A combined read-ndx-and-iflags helper
/// swallows two bytes the peer never sent, which shifts every subsequent frame.
/// The reader position is asserted so the regression is caught even though the
/// returned value would look correct.
#[test]
fn ndx_done_reads_no_attribute_tail() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    codec.write_ndx(&mut wire, NDX_DONE).unwrap();
    let done_len = wire.len() as u64;
    // Two bytes that a buggy reader would swallow as `iflags`.
    wire.extend_from_slice(&[0xAB, 0xCD]);

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 0);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    assert!(
        read_ndx_and_attrs(&mut reader, &mut read_codec, &mut sink, false, false)
            .unwrap()
            .is_none(),
        "NDX_DONE yields no attributes"
    );
    assert_eq!(
        reader.position(),
        done_len,
        "NDX_DONE must not consume the two trailing iflags bytes"
    );
}

/// A per-file index still reads its attribute tail.
///
/// WHY: guards the split in [`SenderAttrs::read_attrs_after_ndx`] against the
/// opposite regression - skipping `rsync.c:389-438` for a real index would
/// leave `iflags` on the wire.
#[test]
fn file_ndx_reads_its_attribute_tail() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_file_echo(&mut wire, &mut codec, 2, SenderAttrs::ITEM_TRANSFER);
    let total = wire.len() as u64;

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 9);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let (ndx, attrs) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut sink, false, false)
        .unwrap()
        .expect("a per-file index");
    assert_eq!(ndx, 2);
    assert_eq!(attrs.iflags, SenderAttrs::ITEM_TRANSFER);
    assert_eq!(reader.position(), total, "the iflags word must be consumed");
}

/// The sender rejects a file-list marker with upstream's wording.
///
/// WHY: `rsync.c:349-359` - `if (!inc_recurse || am_sender) ... "Invalid file
/// index: %d (%d - %d) [%s]" ... exit_cleanup(RERR_PROTOCOL)`. The sender never
/// consumes sub-list traffic; only the receiver inside the INC_RECURSE window
/// may. The sink below reports `inc_recurse = true`, so a passing test proves
/// the `am_sender` term is what rejects, not the capability term.
#[test]
fn marker_rejected_by_sender_with_upstream_text() {
    /// A sender with INC_RECURSE genuinely negotiated.
    struct IncRecurseSender;

    impl FlistMarkerSink for IncRecurseSender {
        type FrameMark = ();

        fn role(&self) -> StreamRole {
            StreamRole::Sender
        }

        fn last_file_ndx(&self) -> i32 {
            5
        }

        fn first_file_ndx(&self) -> i32 {
            -1
        }

        fn ndx_is_active(&self, _ndx: i32) -> bool {
            // No file list here; the cleared-entry test is exercised by the
            // sinks that own one.
            true
        }

        fn ndx_is_regular_file(&self, _ndx: i32) -> bool {
            // No file list here; the non-regular guard is exercised by the
            // sinks that own one.
            true
        }

        fn begin_frame(&mut self) {}

        fn on_del_stats(&mut self, _stats: &DeleteStats) -> io::Result<()> {
            Ok(())
        }

        fn inc_recurse(&self) -> bool {
            true
        }
    }

    for marker in [NDX_FLIST_EOF, NDX_FLIST_OFFSET] {
        let mut wire = Vec::new();
        let mut codec = create_ndx_codec(PROTOCOL);
        codec.write_ndx(&mut wire, marker).unwrap();

        let mut reader = Cursor::new(wire);
        let mut read_codec = create_ndx_codec(PROTOCOL);
        let err = read_ndx_step(&mut reader, &mut read_codec, &mut IncRecurseSender)
            .expect_err("the sender must reject every file-list marker");

        assert_eq!(
            err.to_string(),
            format!("Invalid file index: {marker} (-1 - 5) [sender]"),
            "the who_am_i() tag must name the sender"
        );
        assert!(
            err.get_ref()
                .and_then(|e| e.downcast_ref::<protocol::ProtocolViolation>())
                .is_some(),
            "rejection must map to RERR_PROTOCOL, got {err:?}"
        );
    }
}

/// A receiver outside the INC_RECURSE window rejects markers by the
/// `!inc_recurse` term.
///
/// WHY: the same `rsync.c:349` gate has two terms. This pins the first one, so
/// dropping it would let a phase-boundary or goodbye read silently grow a file
/// list it does not own.
#[test]
fn marker_rejected_by_receiver_without_inc_recurse() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    codec.write_ndx(&mut wire, NDX_FLIST_OFFSET).unwrap();

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 11);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);
    let err = read_ndx_step(&mut reader, &mut read_codec, &mut sink)
        .expect_err("a no-lazy-flist sink must reject markers");

    assert_eq!(
        err.to_string(),
        format!("Invalid file index: {NDX_FLIST_OFFSET} (-1 - 11) [receiver]")
    );
}

/// The receiver's `last_file_ndx` tracks the newest segment, matching upstream's
/// `first_flist->prev->ndx_start + first_flist->prev->used - 1`
/// (`rsync.c:351-354`).
#[test]
fn receiver_last_file_ndx_matches_upstream_span() {
    let ctx = inc_recurse_receiver(&["d0"]);
    // INC_RECURSE starts numbering at 1 (flist.c:3606), so an empty list has no
    // valid index and reports one below the first.
    assert_eq!(FlistMarkerSink::last_file_ndx(&ctx), 0);

    let mut ctx = inc_recurse_receiver(&["d0"]);
    for i in 0..3 {
        ctx.file_list
            .push(FileEntry::new_file(format!("f{i}").into(), 1, 0o100644));
    }
    assert_eq!(FlistMarkerSink::last_file_ndx(&ctx), 3);
}

/// A `ReceiverContext` whose handshake carried no INC_RECURSE flag rejects a
/// sub-list marker by the same `!inc_recurse` term.
///
/// WHY: the pipelined response driver hands its own `ReceiverContext` to
/// [`read_ndx_and_attrs`], so the `rsync.c:349` gate is data-driven there rather
/// than hardcoded by the sink type. Should `inc_recurse()` ever stop consulting
/// the negotiated flags, a peer that never advertised INC_RECURSE could grow the
/// receiver's file list from the transfer stream. This is the negative half of
/// `segment_between_file_echoes_is_consumed_and_never_surfaces`.
#[test]
fn receiver_without_negotiated_inc_recurse_rejects_markers() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    codec.write_ndx(&mut wire, NDX_FLIST_OFFSET).unwrap();

    let mut ctx = ReceiverContext::new_for_test(&test_handshake(None), test_config());
    assert!(
        !FlistMarkerSink::inc_recurse(&ctx),
        "no INC_RECURSE flag was negotiated"
    );

    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);
    let err = read_ndx_step(&mut reader, &mut read_codec, &mut ctx)
        .expect_err("a receiver outside the INC_RECURSE window must reject markers");

    assert_eq!(
        err.to_string(),
        format!("Invalid file index: {NDX_FLIST_OFFSET} (-1 - -1) [receiver]")
    );
    assert!(ctx.file_list().is_empty(), "no segment may be absorbed");
}

/// An INC_RECURSE receiver whose file list holds one symlink (wire NDX 1) and
/// one regular file (wire NDX 2).
fn receiver_with_symlink_then_file() -> ReceiverContext {
    let mut ctx = inc_recurse_receiver(&["d0"]);
    ctx.file_list.push(FileEntry::new_symlink(
        PathBuf::from("link"),
        0o777,
        PathBuf::from("target"),
    ));
    ctx.file_list
        .push(FileEntry::new_file(PathBuf::from("f.txt"), 1, 0o100644));
    ctx
}

/// An `ITEM_TRANSFER` frame naming a non-regular entry is a hard protocol
/// error with upstream's wording.
///
/// WHY: upstream `rsync.c:441-449` - once the attribute tail has decoded
/// `ITEM_TRANSFER`, `i < 0 || !S_ISREG(cur_flist->files[i]->mode)` prints
/// `received request to transfer non-regular file: %d [%s]` and aborts with
/// `exit_cleanup(RERR_PROTOCOL)`. A reader that surfaced the frame instead
/// would let a hostile sender steer the transfer machinery at a symlink or
/// directory entry.
#[test]
fn item_transfer_frame_for_non_regular_entry_is_refused_with_upstream_wording() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_file_echo(&mut wire, &mut codec, 1, SenderAttrs::ITEM_TRANSFER);

    let mut ctx = receiver_with_symlink_then_file();
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let err = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut ctx, false, false)
        .expect_err("an ITEM_TRANSFER frame naming a symlink must be refused");
    assert_eq!(
        err.to_string(),
        "received request to transfer non-regular file: 1 [receiver]",
        "the who_am_i() tag must name the receiver"
    );
    assert!(
        err.get_ref()
            .and_then(|e| e.downcast_ref::<protocol::ProtocolViolation>())
            .is_some(),
        "rejection must map to RERR_PROTOCOL, got {err:?}"
    );
}

/// NON-VACUITY COMPANION: the same frame naming the REGULAR entry passes the
/// guard and surfaces normally.
#[test]
fn item_transfer_frame_for_regular_entry_passes_the_guard() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_file_echo(&mut wire, &mut codec, 2, SenderAttrs::ITEM_TRANSFER);

    let mut ctx = receiver_with_symlink_then_file();
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let (ndx, attrs) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut ctx, false, false)
        .expect("a regular-file frame decodes")
        .expect("a per-file index, not NDX_DONE");
    assert_eq!(ndx, 2);
    assert_eq!(attrs.iflags, SenderAttrs::ITEM_TRANSFER);
}

/// The guard is gated on `ITEM_TRANSFER`: an itemize-only frame naming the
/// symlink is NOT refused.
///
/// WHY: upstream's `rsync.c:441` predicate is `iflags & ITEM_TRANSFER`.
/// Non-transfer echoes legitimately name directories and symlinks (attribute
/// rows, hardlink followers); refusing them would abort every `-i` run over a
/// tree with non-regular entries.
#[test]
fn non_transfer_frame_for_non_regular_entry_is_not_refused() {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_file_echo(&mut wire, &mut codec, 1, 0);

    let mut ctx = receiver_with_symlink_then_file();
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTOCOL);

    let (ndx, attrs) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut ctx, false, false)
        .expect("an itemize-only frame naming a symlink decodes")
        .expect("a per-file index, not NDX_DONE");
    assert_eq!(ndx, 1);
    assert_eq!(attrs.iflags, 0);
}

/// A protocol-29 keep-alive frame is consumed and the loop re-enters, so only
/// the following real frame surfaces.
///
/// WHY: upstream `rsync.c:392-397` - `if (protocol_version < 30 && ndx ==
/// cur_flist->used && iflags == ITEM_IS_NEW) goto read_loop`. A <=3.0.x peer
/// running `--timeout` emits exactly this frame as its keep-alive (3.0.9
/// io.c:1041-1056); a reader that surfaced it would hand the caller an
/// out-of-range index and abort a healthy session.
#[test]
fn proto29_keepalive_frame_is_consumed_and_the_stream_continues() {
    const PROTO29: u8 = 29;
    // `NoLazyFlist::new(_, 4)` reports last_file_ndx == 4, so the keep-alive
    // NDX (`cur_flist->used`) is 5.
    let mut codec = create_ndx_codec(PROTO29);
    let mut wire = Vec::new();
    push_file_echo(&mut wire, &mut codec, 5, SenderAttrs::ITEM_IS_NEW);
    push_file_echo(&mut wire, &mut codec, 2, SenderAttrs::ITEM_TRANSFER);

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 4);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTO29);

    let (ndx, attrs) = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut sink, false, false)
        .expect("the keep-alive is consumed, then the real echo decodes")
        .expect("a per-file index, not NDX_DONE");
    assert_eq!(ndx, 2, "only the real frame may surface");
    assert_eq!(attrs.iflags, SenderAttrs::ITEM_TRANSFER);
}

/// A keep-alive frame followed by `NDX_DONE` yields `None`: the frame carries
/// no entry at all.
#[test]
fn proto29_keepalive_frame_then_done_yields_none() {
    const PROTO29: u8 = 29;
    let mut codec = create_ndx_codec(PROTO29);
    let mut wire = Vec::new();
    push_file_echo(&mut wire, &mut codec, 5, SenderAttrs::ITEM_IS_NEW);
    codec.write_ndx(&mut wire, NDX_DONE).unwrap();

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 4);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTO29);

    assert!(
        read_ndx_and_attrs(&mut reader, &mut read_codec, &mut sink, false, false)
            .unwrap()
            .is_none(),
        "the keep-alive must vanish into the loop, leaving NDX_DONE"
    );
}

/// EXACT-EQUALITY CONTROL: upstream's predicate is `iflags == ITEM_IS_NEW`,
/// not a bit test. The same NDX with any extra flag bit is a real frame, so it
/// reaches flist_for_ndx() and is refused as one past the list (rsync.c:399)
/// instead of vanishing into the loop.
#[test]
fn proto29_keepalive_shape_with_extra_flag_bits_is_not_a_keepalive() {
    const PROTO29: u8 = 29;
    let mut codec = create_ndx_codec(PROTO29);
    let mut wire = Vec::new();
    push_file_echo(
        &mut wire,
        &mut codec,
        5,
        SenderAttrs::ITEM_IS_NEW | SenderAttrs::ITEM_LOCAL_CHANGE,
    );

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 4);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTO29);

    let err = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut sink, false, false)
        .expect_err("a real frame one past the list");
    assert_not_live(&err, 5, -1, 4);
}

/// PROTOCOL CONTROL: the branch is gated on `protocol_version < 30`. The
/// identically shaped frame at protocol 30 is a real frame, refused by
/// flist_for_ndx() rather than consumed as a keep-alive.
#[test]
fn proto30_frame_with_keepalive_shape_is_not_consumed() {
    const PROTO30: u8 = 30;
    let mut codec = create_ndx_codec(PROTO30);
    let mut wire = Vec::new();
    push_file_echo(&mut wire, &mut codec, 5, SenderAttrs::ITEM_IS_NEW);

    let mut sink = NoLazyFlist::new(StreamRole::Receiver, 4);
    let mut reader = Cursor::new(wire);
    let mut read_codec = create_ndx_codec(PROTO30);

    let err = read_ndx_and_attrs(&mut reader, &mut read_codec, &mut sink, false, false)
        .expect_err("a real protocol-30 frame one past the list");
    assert_not_live(&err, 5, -1, 4);
}

/// An INC_RECURSE receiver holding two segments: `d0`'s files at wire 1..=2
/// and the sub-list `sub`'s file at wire 4 (gap slot 3).
fn receiver_with_two_segments() -> ReceiverContext {
    let mut ctx = inc_recurse_receiver(&["d0"]);
    for name in ["a", "b"] {
        ctx.file_list
            .push(FileEntry::new_file(PathBuf::from(name), 1, 0o100644));
    }
    ctx.ndx_segments.push((2, 4));
    ctx.file_list
        .push(FileEntry::new_file(PathBuf::from("sub/c"), 1, 0o100644));
    ctx
}

/// Encodes one per-file frame: `ndx` followed by empty iflags.
fn item_frame(ndx: i32) -> Vec<u8> {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    codec.write_ndx(&mut wire, ndx).unwrap();
    wire.extend_from_slice(&0u16.to_le_bytes());
    wire
}

fn read_item(ctx: &mut ReceiverContext, ndx: i32) -> io::Result<Option<(i32, SenderAttrs)>> {
    let mut reader = Cursor::new(item_frame(ndx));
    let mut read_codec = create_ndx_codec(PROTOCOL);
    read_ndx_and_attrs(&mut reader, &mut read_codec, ctx, false, false)
}

fn assert_not_live(err: &io::Error, ndx: i32, first: i32, last: i32) {
    assert_eq!(
        err.to_string(),
        format!("File-list index {ndx} not in {first} - {last} (read_ndx_and_attrs) [receiver]")
    );
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::ProtocolViolation,
            >
        ),
        "must map to RERR_PROTOCOL (2)"
    );
}

/// Every live index, both gap slots included, reads back; one past the newest
/// list is upstream's flist_for_ndx() refusal (rsync.c:399, rsync.c:1063-1068).
#[test]
fn receiver_reads_every_live_index_and_refuses_one_past_the_newest_list() {
    let mut ctx = receiver_with_two_segments();
    for ndx in [0, 1, 2, 3, 4] {
        let got = read_item(&mut ctx, ndx).expect("a live index");
        assert_eq!(got.map(|(n, _)| n), Some(ndx));
    }
    let err = read_item(&mut ctx, 5).expect_err("past the newest list");
    assert_not_live(&err, 5, 0, 4);
}

/// Once the receiver's NDX_DONE has freed the first list, its indices are
/// gone (receiver.c:923-932 flist_free(first_flist)): a peer naming one gets
/// the refusal instead of an entry whose storage was released. The next
/// list's gap slot stays live because it belongs to that list.
#[test]
fn receiver_refuses_an_index_in_a_released_segment() {
    let mut ctx = receiver_with_two_segments();
    ctx.release_segment_locally(0);
    assert_eq!(FlistMarkerSink::first_file_ndx(&ctx), 3);
    for ndx in [0, 1, 2] {
        let err = read_item(&mut ctx, ndx).expect_err("a freed list");
        assert_not_live(&err, ndx, 3, 4);
    }
    assert!(read_item(&mut ctx, 3).is_ok(), "the live list's gap slot");
    assert!(read_item(&mut ctx, 4).is_ok(), "the live list's entry");
}

/// The phase-boundary sink carries the same lower bound, so a released list
/// stays refused on every read path.
#[test]
fn no_lazy_flist_sink_carries_the_released_window() {
    let sink = NoLazyFlist::new(StreamRole::Receiver, 4).with_first_file_ndx(3);
    assert_eq!(FlistMarkerSink::first_file_ndx(&sink), 3);
    assert_eq!(
        FlistMarkerSink::first_file_ndx(&NoLazyFlist::new(StreamRole::Receiver, 4)),
        -1
    );
}

/// One row for `ndx` that announces a basis name of `len` bytes, followed by
/// `held` bytes of it, read by a receiver whose list ends at wire index 3.
fn read_named_row(ndx: i32, len: u16, held: usize) -> io::Result<Option<(i32, SenderAttrs)>> {
    let mut wire = Vec::new();
    let mut codec = create_ndx_codec(PROTOCOL);
    push_segment(&mut wire, &mut codec, 0, &["d0/a.txt", "d0/b.txt"]);
    push_file_echo(&mut wire, &mut codec, ndx, SenderAttrs::ITEM_XNAME_FOLLOWS);
    let [high, low] = len.to_be_bytes();
    wire.extend_from_slice(&[0x80 | high, low]);
    wire.resize(wire.len() + held, b'n');
    let mut ctx = inc_recurse_receiver(&["d0"]);
    read_ndx_and_attrs(
        &mut Cursor::new(wire),
        &mut create_ndx_codec(PROTOCOL),
        &mut ctx,
        false,
        false,
    )
}

/// A push or pull receiver decodes a row in upstream's order: the index is
/// refused before the name is read (rsync.c:392-436), so a damaged row reports
/// its first fault. Both refusals end the run with RERR_PROTOCOL.
#[test]
fn a_row_is_refused_for_its_index_before_its_name() {
    for (ndx, len, line) in [
        (9, 4096, "File-list index 9 not in"),
        (3, 4096, "over-long vstring received (4096 > 4095)"),
    ] {
        let err = read_named_row(ndx, len, 0).expect_err("refused");
        assert!(err.to_string().contains(line), "{err}");
        assert_eq!(crate::error::rerr_for_io_error(&err), 2, "{err}");
    }
    let (ndx, attrs) = read_named_row(3, 4095, 4095)
        .expect("the longest name that fits is read")
        .expect("a row");
    assert_eq!((ndx, attrs.xname.map(|name| name.len())), (3, Some(4095)));
}

/// upstream: generator.c:2866 - a dry run keeps no file in progress, so its
/// generator has freed every list once NDX_FLIST_EOF is in and refuses a later
/// one (flist.c:3241). Without the dry run the list is still accepted.
#[test]
fn a_dry_run_replay_refuses_a_list_after_the_last() {
    for dry_run in [true, false] {
        let mut wire = Vec::new();
        let mut codec = create_ndx_codec(PROTOCOL);
        codec.write_ndx(&mut wire, NDX_FLIST_EOF).unwrap();
        push_segment(&mut wire, &mut codec, 0, &["d0/a.txt"]);
        push_file_echo(&mut wire, &mut codec, 2, 0);
        let mut ctx = inc_recurse_receiver(&["d0"]);
        ctx.config.flags.dry_run = dry_run;
        ctx.replay_stage = ReplayStage::Rows;
        let row = read_ndx_and_attrs(
            &mut Cursor::new(wire),
            &mut create_ndx_codec(PROTOCOL),
            &mut ctx,
            false,
            false,
        );
        assert_eq!(row.is_err(), dry_run);
        assert_eq!(
            ctx.replay_stage == ReplayStage::ListForwardedTooLate,
            dry_run
        );
    }
}
