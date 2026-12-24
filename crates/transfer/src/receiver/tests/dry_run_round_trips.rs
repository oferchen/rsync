//! A dry run does not wait for the sender once per file.
//!
//! The peer here answers whatever has reached it each time the receiver waits
//! for input, so each wait is one round trip.
//!
//! # Upstream Reference
//!
//! - `generator.c:2917-2919` - the rows and the `NDX_DONE` after them go out
//!   without a wait.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::num::NonZeroU8;
use std::rc::Rc;
use std::time::Duration;

use protocol::codec::create_ndx_codec;
use protocol::flist::FileEntry;

use super::super::stats::TransferStats;
use super::super::transfer::mode::NonTransferMode;
use super::super::{PipelineSetup, ReceiverContext};
use super::support::test_handshake_with_protocol;
use crate::config::ServerConfig;
use crate::flags::ParsedServerFlags;
use crate::role::ServerRole;
use crate::writer::MsgInfoSender;

/// The peer of one dry run.
#[derive(Default)]
struct Peer {
    /// Bytes written by the receiver and not yet flushed.
    held: Vec<u8>,
    /// Bytes that reached the peer and are not answered.
    received: Vec<u8>,
    /// Answers the receiver has not read.
    answers: Vec<u8>,
    round_trips: usize,
    /// Flushes that had bytes to write.
    writes: usize,
    /// The most bytes that were ever unanswered.
    most_unanswered: usize,
    written: usize,
    /// Bytes of answers the receiver has read.
    read: usize,
    /// The most bytes of rows and keepalives, with their frame headers, that
    /// the receiver could not know to be read.
    most_on_the_way: usize,
    lull: Option<Duration>,
    /// Rows written before each keepalive check that was due.
    pokes: Vec<usize>,
}

impl Peer {
    /// The answer to a row proves that everything before the row was read.
    fn note_what_is_on_the_way(&mut self) {
        let answered = self.read / ROW;
        let rows = self.written / ROW - answered;
        let keepalives = self.pokes.iter().filter(|&&rows| rows >= answered).count();
        let bytes = rows * (FRAME_HEADER + ROW) + keepalives * FRAME_HEADER;
        self.most_on_the_way = self.most_on_the_way.max(bytes);
    }
}

#[derive(Clone, Default)]
struct End(Rc<RefCell<Peer>>);

impl Read for End {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut peer = self.0.borrow_mut();
        if peer.answers.is_empty() {
            assert!(peer.held.is_empty(), "waits with rows still held back");
            peer.round_trips += 1;
            // An echo repeats the row (sender.c:351 write_ndx_and_attrs()).
            // The newest row stays unanswered, as with openrsync.
            let newest = peer.received.len() - ROW;
            assert!(newest > 0, "waits for the answer to the newest row");
            peer.answers = peer.received.drain(..newest).collect();
        }
        let n = peer.answers.len().min(buf.len());
        buf[..n].copy_from_slice(&peer.answers[..n]);
        peer.answers.drain(..n);
        peer.read += n;
        Ok(n)
    }
}

impl Write for End {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut peer = self.0.borrow_mut();
        peer.held.extend_from_slice(buf);
        peer.written += buf.len();
        peer.note_what_is_on_the_way();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut peer = self.0.borrow_mut();
        peer.writes += usize::from(!peer.held.is_empty());
        let held = std::mem::take(&mut peer.held);
        peer.received.extend(held);
        peer.most_unanswered = peer.most_unanswered.max(peer.received.len());
        Ok(())
    }
}

impl MsgInfoSender for End {
    fn keepalive_lull(&self) -> Option<Duration> {
        self.0.borrow().lull
    }

    fn maybe_send_keepalive(&mut self) -> io::Result<bool> {
        let mut peer = self.0.borrow_mut();
        let rows = peer.written / ROW;
        peer.pokes.push(rows);
        peer.note_what_is_on_the_way();
        Ok(true)
    }
}

/// Bytes of a protocol 29 row: a 4-byte index and the item flags.
const ROW: usize = 6;
/// Bytes in front of each row, and all of a keepalive.
const FRAME_HEADER: usize = 4;

/// Runs the rows of a dry run of `files` new files. Returns the peer's record
/// and the rows left unanswered for the end mark.
fn dry_run(files: usize) -> (End, usize) {
    dry_run_with_lull(files, None)
}

/// [`dry_run`] with the allowed lull of a `--timeout`.
fn dry_run_with_lull(files: usize, lull: Option<Duration>) -> (End, usize) {
    let dest = tempfile::TempDir::new().expect("tempdir");
    let config = ServerConfig {
        role: ServerRole::Receiver,
        protocol: protocol::ProtocolVersion::try_from(29).unwrap(),
        flags: ParsedServerFlags {
            dry_run: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ctx = ReceiverContext::new_for_test(&test_handshake_with_protocol(29), config);
    ctx.config.connection.client_mode = true;
    let names: Vec<String> = (0..files).map(|n| format!("f{n:05}")).collect();
    ctx.file_list = names
        .iter()
        .map(|name| FileEntry::new_file(name.into(), 4, 0o644))
        .collect::<Vec<_>>()
        .into();
    let setup = PipelineSetup {
        dest_dir: dest.path().to_path_buf(),
        metadata_opts: metadata::MetadataOptions::default(),
        checksum_length: NonZeroU8::new(2).expect("nonzero"),
        checksum_algorithm: signature::SignatureAlgorithm::Md4,
        acl_cache: None,
        acl_id_map: None,
        #[cfg(unix)]
        sandbox: None,
    };
    let candidates: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(idx, name)| (idx, dest.path().join(name), 0))
        .collect();
    let mut end = End::default();
    end.0.borrow_mut().lull = lull;
    let mut reader = crate::reader::ServerReader::new_plain(end.clone());
    let (transferred, _) = ctx
        .run_non_transfer_mode(
            NonTransferMode::DryRun,
            &mut reader,
            &mut end,
            &setup,
            &candidates,
            &mut TransferStats::default(),
            &mut create_ndx_codec(29),
        )
        .expect("the dry run completes");
    assert_eq!(transferred, files);
    (end, ctx.dry_run_echoes)
}

/// WHY: with a round trip per file, 500 files at 20 ms take 10 seconds. The
/// window that replaces it must still fit into the smallest pipe.
#[test]
fn rows_wait_once_per_window() {
    let (end, _) = dry_run(500);
    let peer = end.0.borrow();
    assert!(peer.round_trips <= 2, "{} round trips", peer.round_trips);
    assert!(peer.most_unanswered <= 4096, "{}", peer.most_unanswered);
}

/// WHY: a full window that frees room for one row at a time makes each later
/// row a write of its own, one system call per file.
#[test]
fn rows_are_written_in_groups() {
    let (end, _) = dry_run(10_000);
    let peer = end.0.borrow();
    assert!(peer.writes <= 60, "{} writes", peer.writes);
    assert!(peer.most_unanswered <= 4096, "{}", peer.most_unanswered);
}

/// WHY: openrsync answers the newest row only when the next one arrives. The
/// peer here fails the run when the receiver waits for that answer.
#[test]
fn the_answer_to_the_newest_row_is_left_to_the_end_mark() {
    for files in [1, 2, 5, 10_000] {
        let (_, unanswered) = dry_run(files);
        assert!(unanswered >= 1, "{files} files");
    }
}

/// WHY: with `--timeout` the sender gives up when it hears nothing. The checks
/// are due at the first entry and then every five lulls' worth of entries
/// (generator.c:2829, :2904-2913).
#[test]
fn keepalive_checks_keep_their_rows() {
    let (end, _) = dry_run_with_lull(25, Some(Duration::from_secs(2)));
    assert_eq!(end.0.borrow().pokes, [1, 11, 21]);
}

/// WHY: keepalives fill the same pipe as the rows. When they are not counted,
/// a write can block while the peer waits for its answers to be read.
#[test]
fn rows_and_keepalives_fit_into_the_smallest_pipe() {
    let (end, _) = dry_run_with_lull(5_000, Some(Duration::from_secs(2)));
    let peer = end.0.borrow();
    assert!(peer.pokes.len() >= 500, "{} keepalives", peer.pokes.len());
    assert!(peer.most_on_the_way <= 4096, "{}", peer.most_on_the_way);
}
