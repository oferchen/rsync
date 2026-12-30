//! The requests sent ahead of an answer must fit into what a sender takes while
//! it is blocked on that answer.
//!
//! The thread that writes the requests also reads the answers. The sums of many
//! changed files are larger than a pipe and the sender's input buffer together,
//! so without a limit in bytes both ends wait to write and no file is updated.
//!
//! upstream: the generator writes the requests while the receiver, another
//! process, reads the data (main.c `do_recv()`).

use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::num::{NonZeroU8, NonZeroU32};
use std::path::PathBuf;
use std::rc::Rc;

use protocol::codec::{NdxCodec, create_ndx_codec};
use protocol::flist::FileEntry;

use super::super::{PipelineSetup, ReceiverContext};
use super::support::test_handshake;
use crate::config::ServerConfig;
use crate::delta_apply::ChecksumVerifier;
use crate::generator::ItemFlags;
use crate::pipeline::REQUEST_BYTES_BLOCKING;
use crate::role::ServerRole;

const FILES: usize = 16;
const OLD_LEN: usize = 32 * 1024;
const BLOCK: u32 = 128;

/// Counts what the receiver has written.
struct Requests(Rc<Cell<usize>>);

impl Write for Requests {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.set(self.0.get() + buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Serves one answer after the other and notes how much the receiver had
/// written when it began to read each.
struct Answers {
    answers: Vec<Vec<u8>>,
    current: usize,
    offset: usize,
    written: Rc<Cell<usize>>,
    seen: Rc<RefCell<Vec<usize>>>,
}

impl Read for Answers {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(answer) = self.answers.get(self.current) else {
            return Ok(0);
        };
        if buf.is_empty() {
            return Ok(0);
        }
        if self.offset == 0 {
            self.seen.borrow_mut().push(self.written.get());
        }
        let n = buf.len().min(answer.len() - self.offset);
        buf[..n].copy_from_slice(&answer[self.offset..self.offset + n]);
        self.offset += n;
        if self.offset == answer.len() {
            self.current += 1;
            self.offset = 0;
        }
        Ok(n)
    }
}

/// One answer per file: a single literal.
fn answers(ctx: &ReceiverContext) -> Vec<Vec<u8>> {
    let mut verifier = ChecksumVerifier::new(
        ctx.negotiated_algorithms.as_ref(),
        ctx.protocol,
        ctx.checksum_seed,
        ctx.compat_flags.as_ref(),
    );
    verifier.update(b"new");
    let mut sum = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let sum_len = verifier.finalize_into(&mut sum);
    let mut codec = create_ndx_codec(32);
    (0..FILES)
        .map(|ndx| {
            let mut buf = Vec::new();
            codec.write_ndx(&mut buf, ndx as i32).unwrap();
            buf.extend_from_slice(&(ItemFlags::ITEM_TRANSFER as u16).to_le_bytes());
            buf.extend_from_slice(&[0u8; 16]);
            protocol::write_int(&mut buf, 3).unwrap();
            buf.extend_from_slice(b"new");
            protocol::write_int(&mut buf, 0).unwrap();
            buf.extend_from_slice(&sum[..sum_len]);
            buf
        })
        .collect()
}

#[test]
fn requests_behind_the_answered_one_fit_a_blocked_sender() {
    let config = ServerConfig {
        role: ServerRole::Receiver,
        protocol: protocol::ProtocolVersion::try_from(32u8).unwrap(),
        block_size: NonZeroU32::new(BLOCK),
        ..Default::default()
    };
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);
    let dir = test_support::create_tempdir();
    let name = |ndx: usize| format!("f{ndx:02}");
    let mut files: Vec<(usize, PathBuf, u32)> = Vec::new();
    let mut entries = Vec::new();
    for ndx in 0..FILES {
        let path = dir.path().join(name(ndx));
        std::fs::write(&path, vec![b'o'; OLD_LEN]).expect("old file");
        entries.push(FileEntry::new_file(name(ndx).into(), 3, 0o644));
        files.push((ndx, path, ItemFlags::ITEM_TRANSFER));
    }
    ctx.file_list = entries.into();
    let setup = PipelineSetup {
        dest_dir: dir.path().to_path_buf(),
        metadata_opts: metadata::MetadataOptions::default(),
        checksum_length: NonZeroU8::new(16).expect("nonzero"),
        checksum_algorithm: signature::SignatureAlgorithm::Md4,
        acl_cache: None,
        acl_id_map: None,
        #[cfg(unix)]
        sandbox: None,
    };

    let written = Rc::new(Cell::new(0));
    let seen = Rc::new(RefCell::new(Vec::new()));
    let mut reader = crate::reader::ServerReader::new_plain(Answers {
        answers: answers(&ctx),
        current: 0,
        offset: 0,
        written: Rc::clone(&written),
        seen: Rc::clone(&seen),
    });
    let mut writer = crate::writer::ServerWriter::new_plain(Requests(Rc::clone(&written)));
    let window = ctx.pipeline_config();
    ctx.run_pipeline_loop_decoupled(
        &mut reader,
        &mut writer,
        window,
        &setup,
        crate::receiver::transfer::candidate_feed::CandidateFeed::Ready(files),
        &mut Vec::new(),
        false,
        0,
        true,
        &mut None,
        &mut protocol::codec::MonotonicNdxWriter::new(32),
        &mut protocol::codec::create_ndx_codec(32),
        false,
    )
    .expect("the run ends");
    for ndx in 0..FILES {
        let new = std::fs::read(dir.path().join(name(ndx))).expect("new file");
        assert_eq!(new, b"new", "file {ndx}");
    }

    // All files are alike, so all requests have the same size.
    let request = written.get() / FILES;
    assert!(
        request * (FILES - 1) > 2 * REQUEST_BYTES_BLOCKING,
        "the fixture needs more sums than the limit, a request has {request} bytes"
    );
    let seen = seen.borrow();
    assert_eq!(seen.len(), FILES);
    for (answered, &sent) in seen.iter().enumerate() {
        let unread = sent - request * (answered + 1);
        assert!(
            unread <= REQUEST_BYTES_BLOCKING,
            "{unread} bytes wait behind request {answered}"
        );
    }
    assert!(
        seen[0] > request,
        "requests still go ahead of the first answer"
    );
}

/// WHY: with -X a request also names every attribute whose value the receiver
/// lacks. A file may have thousands, so a size without them lets requests go
/// that do not fit.
#[cfg(unix)]
#[test]
fn the_size_of_a_request_covers_the_attributes_it_asks_for() {
    use protocol::xattr::{XattrEntry, XattrList};

    use crate::transfer_ops::request_bytes;

    let mut config = super::support::test_config();
    config.flags.xattrs = true;
    config.flags.xattrs_level = 1;
    let mut ctx = ReceiverContext::new_for_test(&test_handshake(), config);

    let mut list = XattrList::new();
    for number in 0..500 {
        list.push(XattrEntry::new(
            format!("user.a{number:03}"),
            vec![b'v'; 100],
        ));
    }
    let mut sent = FileEntry::new_file("f".into(), 3, 0o644);
    sent.set_xattr_list(list);
    let mut wire = Vec::new();
    protocol::flist::FileListWriter::new(ctx.protocol())
        .with_preserve_xattrs(true)
        .write_entry(&mut wire, &sent)
        .expect("write entry");
    let mut flist = ctx.build_flist_reader();
    let entry = flist
        .read_entry_with_flist(&mut std::io::Cursor::new(wire), &[])
        .expect("read entry")
        .expect("one entry");
    ctx.flist_reader_cache = Some(flist);

    let size = request_bytes(None, None, false, ctx.received_xattr_list(&entry));
    let request = ctx
        .build_xattr_request(&entry, None)
        .expect("no value is known");
    let mut numbers = Vec::new();
    crate::receiver::write_xattr_request(&mut numbers, &request).expect("write request");

    assert!(numbers.len() >= 500, "the request names all attributes");
    let without = request_bytes(None, None, false, None);
    assert!(
        size >= without + numbers.len(),
        "{size} bytes counted, {without} + {} written",
        numbers.len()
    );
}
