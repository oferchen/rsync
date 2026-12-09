//! A network-side failure must still collect the outcome of every file the
//! receiver already handed to its disk thread.
//!
//! Upstream's receiver is one process: it writes each file before it reads the
//! next file's bytes, so a fatal error writing file N is the run's exit even
//! when the bytes of file N+1 would have failed too (receiver.c:658-660,
//! cleanup.c:113-117 keeps the first code). oc's disk thread lags the wire, so
//! the network thread can hit its own failure while file N's commit is still
//! queued. These tests park the disk thread (a test-only gate) until the wire
//! runs dry, so the commit result exists only after the network failure.

use std::io::{Cursor, Read};
use std::num::NonZeroU8;
use std::path::PathBuf;

use protocol::codec::{NdxCodec, create_ndx_codec};
use protocol::flist::FileEntry;

use super::super::{PipelineSetup, ReceiverContext};
use super::support::test_handshake;
use crate::config::ServerConfig;
use crate::delta_apply::ChecksumVerifier;
use crate::disk_commit::{close_fault, hold};
use crate::generator::ItemFlags;
use crate::role::ServerRole;

/// Releases the parked disk thread when the sender's stream runs dry, the
/// moment the network side fails.
struct ReleaseAtEof(Cursor<Vec<u8>>);

impl Read for ReleaseAtEof {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        if n == 0 && !buf.is_empty() {
            hold::release();
        }
        Ok(n)
    }
}

/// Lets a parked disk thread go even when an assertion fails first.
struct ReleaseOnDrop;

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        hold::release();
    }
}

fn pull_receiver() -> ReceiverContext {
    let config = ServerConfig {
        role: ServerRole::Receiver,
        protocol: protocol::ProtocolVersion::try_from(32u8).unwrap(),
        ..Default::default()
    };
    ReceiverContext::new_for_test(&test_handshake(), config)
}

/// The sender's complete response for file 0 (one literal run), and nothing
/// for file 1: the connection ends where file 1's header should start.
fn stream_with_one_complete_file(ctx: &ReceiverContext, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut codec = create_ndx_codec(32);
    codec.write_ndx(&mut buf, 0).unwrap();
    buf.extend_from_slice(&(ItemFlags::ITEM_TRANSFER as u16).to_le_bytes());
    buf.extend_from_slice(&[0u8; 16]); // sum head: no basis blocks
    protocol::write_int(&mut buf, payload.len() as i32).unwrap();
    buf.extend_from_slice(payload);
    protocol::write_int(&mut buf, 0).unwrap();
    let sum_len = ChecksumVerifier::new(
        ctx.negotiated_algorithms.as_ref(),
        ctx.protocol,
        ctx.checksum_seed,
        ctx.compat_flags.as_ref(),
    )
    .digest_len();
    buf.extend(std::iter::repeat_n(0u8, sum_len));
    buf
}

/// File 0's close fails while the disk thread is behind the wire, then the
/// connection drops before file 1. Upstream died on file 0's close before it
/// read another byte, so the run ends `RERR_FILEIO` (11) with the close line,
/// not with the later connection error.
///
/// upstream: receiver.c:1296-1300 `close failed on`, exit_cleanup(RERR_FILEIO);
/// cleanup.c:113-117 - the first exit code wins.
#[test]
fn a_fatal_commit_queued_before_a_network_failure_decides_the_exit() {
    let mut ctx = pull_receiver();
    ctx.file_list = vec![
        FileEntry::new_file("a".into(), 7, 0o644),
        FileEntry::new_file("b".into(), 7, 0o644),
    ]
    .into();
    let dir = test_support::create_tempdir();
    let setup = PipelineSetup {
        dest_dir: dir.path().to_path_buf(),
        metadata_opts: metadata::MetadataOptions::default(),
        checksum_length: NonZeroU8::new(16).expect("nonzero"),
        checksum_algorithm: signature::SignatureAlgorithm::Md4,
        acl_cache: None,
        acl_id_map: None,
        sandbox: None,
    };
    let base = ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW;
    let files: Vec<(usize, PathBuf, u32)> = vec![
        (0, dir.path().join("a"), base),
        (1, dir.path().join("b"), base),
    ];
    let stream = stream_with_one_complete_file(&ctx, b"payload");

    let _release = ReleaseOnDrop;
    hold::engage();
    close_fault::arm(fast_io::errno::EIO);
    let mut reader = crate::reader::ServerReader::new_plain(ReleaseAtEof(Cursor::new(stream)));
    let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
    let mut metadata_errors = Vec::new();
    let mut ndx_write_codec = protocol::codec::MonotonicNdxWriter::new(32);
    let mut ndx_read_codec = protocol::codec::create_ndx_codec(32);
    let error = ctx
        .run_pipeline_loop_decoupled(
            &mut reader,
            &mut writer,
            crate::pipeline::PipelineConfig::default(),
            &setup,
            crate::receiver::transfer::candidate_feed::CandidateFeed::Ready(files),
            &mut metadata_errors,
            false,
            0,
            true,
            &mut None,
            &mut ndx_write_codec,
            &mut ndx_read_codec,
            false,
        )
        .expect_err("the run fails");

    assert_eq!(
        crate::error::rerr_for_io_error(&error),
        11,
        "file 0's close failure came first and decides the exit: {error}"
    );
    let (op, _) = crate::temp_guard::commit_op_failure(&error)
        .expect("the exit error is the close failure, not the connection loss");
    assert_eq!(op, crate::temp_guard::CommitOp::Close);
    assert!(!dir.path().join("a").exists());
}
