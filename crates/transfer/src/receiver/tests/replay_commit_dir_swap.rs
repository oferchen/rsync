//! A `--read-batch` commit renames through the destination's directory
//! descriptors, so a directory swapped for a symlink while the row is read
//! does not lead the file out of the destination.
//!
//! upstream: syscall.c:2126-2190 do_rename_at() - an absolute `--temp-dir`
//! side takes the ownership walk, the destination side stays beneath the
//! destination.

use std::fs;
use std::io::{self, Cursor, Read};
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use protocol::ProtocolVersion;
use protocol::codec::{NDX_DONE, NdxCodec, ProtocolCodec, create_ndx_codec, create_protocol_codec};
use protocol::flist::{FileEntry, FileListWriter};

use super::super::ReceiverContext;
use super::support::test_handshake;
use crate::config::ServerConfig;
use crate::delta_apply::ChecksumVerifier;
use crate::generator::ItemFlags;
use crate::role::ServerRole;

/// Serves the recorded stream one byte at a time and swaps `dir` for a symlink
/// to `target` right before the byte at `swap_at`, so no buffering can move the
/// swap to another point of the stream.
struct SwapDirAt {
    stream: Cursor<Vec<u8>>,
    swap_at: u64,
    temp_dir: PathBuf,
    dir: PathBuf,
    moved_to: PathBuf,
    target: PathBuf,
    temps_at_swap: usize,
}

impl Read for SwapDirAt {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stream.position() == self.swap_at && !buf.is_empty() {
            self.temps_at_swap = fs::read_dir(&self.temp_dir)?.count();
            fs::rename(&self.dir, &self.moved_to)?;
            symlink(&self.target, &self.dir)?;
        }
        let one = buf.len().min(1);
        self.stream.read(&mut buf[..one])
    }
}

/// Records a transfer of `d/f` and returns the stream with the offset of the
/// row's whole-file sum: the temp is open and complete there, and the rename
/// has not run.
fn recorded_transfer_of_d_f(ctx: &ReceiverContext, payload: &[u8]) -> (Vec<u8>, u64) {
    let proto = ctx.protocol();
    let mut stream = Vec::new();
    let mut flist = FileListWriter::new(proto);
    for entry in [
        FileEntry::new_directory("d".into(), 0o755),
        FileEntry::new_file("d/f".into(), payload.len() as u64, 0o644),
    ] {
        flist.write_entry(&mut stream, &entry).unwrap();
    }
    flist.write_end(&mut stream, None).unwrap();

    let mut ndx = create_ndx_codec(proto.as_u8());
    ndx.write_ndx(&mut stream, 1).unwrap();
    let iflags = ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW;
    stream.extend_from_slice(&(iflags as u16).to_le_bytes());
    stream.extend_from_slice(&[0u8; 16]); // sum head: no basis blocks
    protocol::write_int(&mut stream, payload.len() as i32).unwrap();
    stream.extend_from_slice(payload);
    protocol::write_int(&mut stream, 0).unwrap();

    let sum_at = stream.len() as u64;
    let mut verifier = ChecksumVerifier::new(
        ctx.negotiated_algorithms.as_ref(),
        ctx.protocol,
        ctx.checksum_seed,
        ctx.compat_flags.as_ref(),
    );
    verifier.update(payload);
    let mut digest = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let len = verifier.finalize_into(&mut digest);
    stream.extend_from_slice(&digest[..len]);

    for _ in 0..3 {
        ndx.write_ndx(&mut stream, NDX_DONE).unwrap();
    }
    let stats = create_protocol_codec(proto.as_u8());
    for _ in 0..5 {
        stats.write_stat(&mut stream, 0).unwrap();
    }
    ndx.write_ndx(&mut stream, NDX_DONE).unwrap();
    (stream, sum_at)
}

/// Replays a transfer of `d/f` with an outside `--temp-dir`, swapping `d` for a
/// symlink to `target` before the commit. Returns the fixture root.
fn replay_with_d_swapped_for(target: &str) -> tempfile::TempDir {
    let root = test_support::create_tempdir();
    let dest = root.path().join("dest");
    let temp_dir = root.path().join("tmpd");
    for dir in [
        &dest,
        &temp_dir,
        &dest.join("e"),
        &root.path().join("outside"),
    ] {
        fs::create_dir(dir).unwrap();
    }
    let mut config = ServerConfig {
        role: ServerRole::Receiver,
        protocol: ProtocolVersion::try_from(32u8).unwrap(),
        args: vec![dest.as_os_str().to_owned()],
        temp_dir: Some(temp_dir.clone()),
        ..Default::default()
    };
    config.connection.client_mode = true;
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    let (stream, swap_at) = recorded_transfer_of_d_f(&ctx, b"payload");
    let mut reader = SwapDirAt {
        stream: Cursor::new(stream),
        swap_at,
        temp_dir,
        dir: dest.join("d"),
        moved_to: root.path().join("moved"),
        target: PathBuf::from(target),
        temps_at_swap: 0,
    };

    let outcome = ctx.run_local_replay(&mut reader, None);

    assert_eq!(
        reader.temps_at_swap, 1,
        "the swap must fall between the temp's creation and its rename: {outcome:?}"
    );
    root
}

/// `d` leads out of the destination when the row is committed: rsync 3.5.2
/// refuses the rename, so nothing may appear behind the link.
#[test]
fn a_replay_commit_does_not_follow_a_swapped_dir_out_of_the_destination() {
    let root = replay_with_d_swapped_for("../outside");

    assert_eq!(
        fs::read_dir(root.path().join("outside")).unwrap().count(),
        0,
        "the replayed file must not land behind the symlink"
    );
}

/// The counterpart: a symlink that stays inside the destination is followed,
/// which also proves that the recorded stream does reach the commit.
#[test]
fn a_replay_commit_follows_a_swapped_dir_inside_the_destination() {
    let root = replay_with_d_swapped_for("e");

    assert_eq!(fs::read(root.path().join("dest/e/f")).unwrap(), b"payload");
}
