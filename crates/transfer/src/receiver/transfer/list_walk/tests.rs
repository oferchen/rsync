//! A walk over many small lists waits for the sender only when it must.
//!
//! The peer here answers what has reached it whenever the receiver waits for
//! input. One wait is therefore one round trip, and a wait that nothing can end
//! fails the test instead of hanging it.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::num::NonZeroU8;
use std::rc::Rc;

use protocol::codec::{NDX_DONE, NDX_FLIST_EOF, NdxCodecEnum, create_ndx_codec};
use protocol::flist::FileEntry;
use protocol::{CompatibilityFlags, MessageCode, MessageHeader, ProtocolVersion};

use super::*;
use crate::config::ServerConfig;
use crate::delta_apply::ChecksumVerifier;
use crate::flags::ParsedServerFlags;
use crate::handshake::HandshakeResult;
use crate::receiver::SenderAttrs;
use crate::role::ServerRole;
use crate::writer::ServerWriter;

const PROTOCOL: u8 = 32;
const DATA: &[u8] = b"payload";

/// A sender that holds back the end of the file list until the receiver has
/// released every list but the last, as one whose lookahead is used up.
struct Sender {
    /// Bytes written by the receiver and not yet flushed.
    held: Vec<u8>,
    /// Frames that reached the sender and that it has not read.
    received: Vec<u8>,
    /// Requests it has read and not answered.
    requested: Vec<u8>,
    /// Answers the receiver has not read.
    answers: Vec<u8>,
    requests: NdxCodecEnum,
    replies: NdxCodecEnum,
    releases: usize,
    releases_before_end: usize,
    /// Files in each list.
    per_list: usize,
    end_sent: bool,
    /// The files whose first copy arrives damaged.
    damaged: Vec<i32>,
    /// Whether it reads no further than to the next request, as one that is
    /// blocked on the answer to the last.
    reads_little: bool,
    removed: Vec<i32>,
    warnings: usize,
    errors: usize,
    waits: usize,
    /// The most bytes that ever waited to be read.
    most_unread: usize,
}

impl Sender {
    fn new(plan: &Plan) -> Self {
        Self {
            held: Vec::new(),
            received: Vec::new(),
            requested: Vec::new(),
            answers: Vec::new(),
            requests: create_ndx_codec(PROTOCOL),
            replies: create_ndx_codec(PROTOCOL),
            releases: 0,
            releases_before_end: plan.lists - 1,
            per_list: plan.per_list(),
            end_sent: false,
            damaged: plan.damaged.iter().map(|&n| plan.wire_ndx(n)).collect(),
            reads_little: plan.reads_little,
            removed: Vec::new(),
            warnings: 0,
            errors: 0,
            waits: 0,
            most_unread: 0,
        }
    }

    /// Answers what has arrived, or with `reads_little` one request.
    fn answer(&mut self) {
        loop {
            while !self.requested.is_empty() {
                self.answer_one();
                if self.reads_little && !self.answers.is_empty() {
                    return;
                }
            }
            if self.received.is_empty() {
                break;
            }
            self.read_frame();
        }
        if !self.end_sent && self.releases >= self.releases_before_end {
            self.end_sent = true;
            self.replies
                .write_ndx(&mut self.answers, NDX_FLIST_EOF)
                .unwrap();
        }
    }

    fn read_frame(&mut self) {
        let header = MessageHeader::decode(&self.received[..4]).expect("whole frames");
        let frame: Vec<u8> = self
            .received
            .drain(..4 + header.payload_len_usize())
            .collect();
        let payload = &frame[4..];
        match header.code() {
            MessageCode::Data => self.requested.extend_from_slice(payload),
            MessageCode::Success => {
                let ndx = i32::from_le_bytes(payload.try_into().expect("one index"));
                // Each list leaves a gap of one index (flist.c flist_new()).
                let list = (ndx as usize - 1) / (self.per_list + 1);
                assert!(
                    self.releases <= list,
                    "the list of file {ndx} is freed already (successful_send())"
                );
                self.removed.push(ndx);
            }
            MessageCode::Warning => self.warnings += 1,
            MessageCode::ErrorXfer => self.errors += 1,
            _ => {}
        }
    }

    fn answer_one(&mut self) {
        let requested = std::mem::take(&mut self.requested);
        let mut input = requested.as_slice();
        let ndx = self.requests.read_ndx(&mut input).expect("whole records");
        if ndx == NDX_DONE {
            self.releases += 1;
            self.replies.write_ndx_done(&mut self.answers).unwrap();
        } else {
            let mut attrs = [0u8; 2];
            input.read_exact(&mut attrs).expect("whole records");
            assert_ne!(u16::from_le_bytes(attrs) & SenderAttrs::ITEM_TRANSFER, 0);
            let mut sum_head = [0u8; 16];
            input.read_exact(&mut sum_head).expect("whole records");
            assert_eq!(sum_head[..4], [0; 4], "no old file, so no block sums");
            self.send_file(ndx, attrs);
        }
        self.requested = input.to_vec();
    }

    fn send_file(&mut self, ndx: i32, attrs: [u8; 2]) {
        self.replies.write_ndx(&mut self.answers, ndx).unwrap();
        self.answers.extend_from_slice(&attrs);
        self.answers.extend_from_slice(&[0; 16]);
        protocol::write_int(&mut self.answers, DATA.len() as i32).unwrap();
        self.answers.extend_from_slice(DATA);
        protocol::write_int(&mut self.answers, 0).unwrap();

        let mut sum = ChecksumVerifier::new(
            None,
            ProtocolVersion::try_from(PROTOCOL).unwrap(),
            0,
            Some(&CompatibilityFlags::INC_RECURSE),
        );
        sum.update(DATA);
        let mut digest = [0; ChecksumVerifier::MAX_DIGEST_LEN];
        let len = sum.finalize_into(&mut digest);
        if let Some(at) = self.damaged.iter().position(|&damaged| damaged == ndx) {
            self.damaged.remove(at);
            digest[0] ^= 1;
        }
        self.answers.extend_from_slice(&digest[..len]);
    }
}

#[derive(Clone)]
struct End(Rc<RefCell<Sender>>);

impl Read for End {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut sender = self.0.borrow_mut();
        if sender.answers.is_empty() {
            assert!(sender.held.is_empty(), "waits with output still held back");
            sender.waits += 1;
            sender.answer();
            assert!(!sender.answers.is_empty(), "both sides wait for ever");
        }
        let n = sender.answers.len().min(buf.len());
        buf[..n].copy_from_slice(&sender.answers[..n]);
        sender.answers.drain(..n);
        Ok(n)
    }
}

impl Write for End {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().held.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut sender = self.0.borrow_mut();
        let held = std::mem::take(&mut sender.held);
        sender.received.extend(held);
        sender.most_unread = sender.most_unread.max(sender.received.len());
        Ok(())
    }
}

/// `lists` lists of one new file each, or of `files_per_list`.
#[derive(Default)]
struct Plan {
    lists: usize,
    files_per_list: Option<usize>,
    /// Every how many files one is in place already, the first included.
    unchanged_every: Option<usize>,
    /// The files whose first copy fails its check.
    damaged: Vec<usize>,
    reads_little: bool,
    /// Bytes added to each file name.
    padding: usize,
    remove_source_files: bool,
    /// Whether the directory of the files is missing, so that none can be written.
    no_parent: bool,
}

impl Plan {
    fn name(&self, n: usize) -> String {
        let parent = if self.no_parent { "gone/" } else { "" };
        format!("{parent}f{n:05}{}", "x".repeat(self.padding))
    }

    fn per_list(&self) -> usize {
        self.files_per_list.unwrap_or(1)
    }

    fn files(&self) -> usize {
        self.lists * self.per_list()
    }

    /// Each list leaves a gap of one index (flist.c flist_new()).
    fn wire_ndx(&self, n: usize) -> i32 {
        (n + n / self.per_list() + 1) as i32
    }
}

struct Walked {
    sender: Rc<RefCell<Sender>>,
    files: usize,
    redo_count: usize,
}

/// The receiver of a push that knows every list of `plan`.
fn context(plan: &Plan) -> ReceiverContext {
    let lists = plan.lists;
    let handshake = HandshakeResult {
        protocol: ProtocolVersion::try_from(PROTOCOL).unwrap(),
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,
        io_timeout: None,
        negotiated_algorithms: None,
        compat_flags: Some(CompatibilityFlags::INC_RECURSE),
        checksum_seed: 0,
    };
    let config = ServerConfig {
        role: ServerRole::Receiver,
        protocol: ProtocolVersion::try_from(PROTOCOL).unwrap(),
        flags: ParsedServerFlags {
            recursive: true,
            remove_source_files: plan.remove_source_files,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = (0..plan.files())
        .map(|n| FileEntry::new_file(plan.name(n).into(), DATA.len() as u64, 0o644))
        .collect::<Vec<_>>()
        .into();
    ctx.ndx_segments = (0..lists)
        .map(|list| list * plan.per_list())
        .map(|first| (first, plan.wire_ndx(first)))
        .collect();
    ctx.segment_parent_dir_ndx = vec![None; lists];
    ctx.flist_eof = false;
    ctx.streams_lists = true;
    ctx
}

/// Walks the lists as the server of a push and checks the copies.
fn walk(plan: &Plan) -> Walked {
    let dest = tempfile::TempDir::new().expect("tempdir");
    if let Some(step) = plan.unchanged_every {
        for n in (0..plan.files()).step_by(step) {
            let mut file = std::fs::File::create(dest.path().join(plan.name(n))).expect("create");
            file.write_all(DATA).expect("write");
            file.set_modified(std::time::UNIX_EPOCH).expect("utimes");
        }
    }
    let mut ctx = context(plan);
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

    let sender = Rc::new(RefCell::new(Sender::new(plan)));
    let mut walk = ListWalk::new(
        &ctx,
        &setup,
        PipelineConfig::default(),
        TransferStats::default(),
    );
    let mut writer = ServerWriter::new_plain(End(Rc::clone(&sender)))
        .activate_multiplex()
        .expect("multiplexed output");
    let mut io = PassIo {
        reader: &mut crate::reader::ServerReader::new_plain(End(Rc::clone(&sender))),
        writer: &mut writer,
        ndx_write: &mut MonotonicNdxWriter::new(PROTOCOL),
        ndx_read: &mut create_ndx_codec(PROTOCOL),
        metadata_errors: &mut Vec::new(),
        progress: &mut None,
    };
    let outcome = walk.run(&mut ctx, &mut io);
    let totals = walk
        .close(&mut ctx, &mut io, outcome)
        .expect("the walk completes");
    writer.flush().expect("the last messages");
    sender.borrow_mut().answer();
    assert_eq!(ctx.segments_released_mid_walk, plan.lists - 1);
    if !plan.no_parent {
        for n in 0..plan.files() {
            let copy = std::fs::read(dest.path().join(plan.name(n))).expect("copied");
            assert_eq!(copy, DATA, "file {n}");
        }
    }
    Walked {
        sender,
        files: totals.files,
        redo_count: walk.redo_count,
    }
}

/// WHY: with a round trip per directory, 500 directories at 20 ms take 10
/// seconds. What replaces it must still fit into the smallest pipe, because this
/// side does not read while it writes.
#[test]
fn lists_do_not_wait_for_each_other() {
    let walked = walk(&Plan {
        lists: 500,
        ..Plan::default()
    });
    let sender = walked.sender.borrow();
    assert_eq!(walked.files, 500);
    assert!(sender.waits <= 20, "{} round trips", sender.waits);
    assert!(sender.most_unread <= 4096, "{}", sender.most_unread);
}

/// WHY: a file that failed its check holds back the release of its list and of
/// every later one. A sender with a full lookahead then sends nothing more, so
/// the file must be requested again before the next list is awaited
/// (generator.c generate_files()).
#[test]
fn a_damaged_file_is_requested_again_before_the_next_list_is_awaited() {
    for damaged in [0, 7, 39] {
        let walked = walk(&Plan {
            lists: 40,
            damaged: vec![damaged],
            ..Plan::default()
        });
        assert_eq!(walked.redo_count, 1, "file {damaged}");
    }
}

/// WHY: a sender that is blocked on a big file reads nothing. The `MSG_SUCCESS`es
/// written between two answers share the pipe with the requests, so together they
/// must fit into the smallest one. None may arrive after the release of its list.
///
/// With `-v` each damaged file has a warning of 290 bytes as well, far more than its
/// request, so those of several lists have to leave in parts.
///
/// upstream: receiver.c recv_files() - a first failure is reported only with
/// `INFO_GTE(NAME, 1) || stdout_format_has_i`
#[test]
fn messages_between_the_answers_fit_into_the_smallest_pipe() {
    let plan = Plan {
        lists: 300,
        damaged: (0..200).collect(),
        reads_little: true,
        padding: 200,
        remove_source_files: true,
        ..Plan::default()
    };
    for verbose in [0, 1] {
        logging::init(logging::VerbosityConfig::from_verbose_level(verbose));
        let walked = walk(&plan);
        let mut sender = walked.sender.borrow_mut();
        assert_eq!(walked.redo_count, 200);
        assert_eq!(
            sender.warnings,
            200 * usize::from(verbose),
            "one warning for each damaged file with -v, none without"
        );
        sender.removed.sort_unstable();
        let all: Vec<i32> = (0..plan.files()).map(|n| plan.wire_ndx(n)).collect();
        assert_eq!(sender.removed, all, "each source is removed once");
        assert!(sender.most_unread <= 4096, "{}", sender.most_unread);
    }
}

/// WHY: with `-vv` a list has a line of its own for a file that is in place, and that
/// line goes ahead of the requests of the list. The warnings of earlier lists that
/// come in while it waits must not leave with it, however many they are.
#[test]
fn the_messages_of_a_list_do_not_take_earlier_warnings_along() {
    logging::init(logging::VerbosityConfig::from_verbose_level(2));
    let plan = Plan {
        lists: 300,
        files_per_list: Some(2),
        unchanged_every: Some(2),
        damaged: (0..600).skip(1).step_by(2).collect(),
        reads_little: true,
        padding: 200,
        ..Plan::default()
    };
    let walked = walk(&plan);
    let sender = walked.sender.borrow();
    assert_eq!(walked.redo_count, 300);
    assert_eq!(sender.warnings, 300);
    assert!(sender.most_unread <= 2 * 4096, "{}", sender.most_unread);
}

/// WHY: a file that cannot be written is not requested again, so only the release
/// of its list can prove its message read. Every message must arrive, and without
/// filling the pipe while the sender writes its next lists.
#[test]
fn errors_of_many_lists_leave_in_parts() {
    for reads_little in [true, false] {
        let plan = Plan {
            lists: 300,
            reads_little,
            padding: 200,
            no_parent: true,
            ..Plan::default()
        };
        let walked = walk(&plan);
        let sender = walked.sender.borrow();
        assert_eq!(sender.errors, plan.files());
        assert!(sender.most_unread <= 4096, "{}", sender.most_unread);
    }
}

/// WHY: the sender frees a list at its `NDX_DONE` and ends the run at a
/// `MSG_SUCCESS` for a file of a freed list. The files of the next list may
/// commit before that `NDX_DONE` is written out, and their messages may be too
/// many to go along.
#[test]
fn a_message_leaves_ahead_of_the_release_that_follows_it() {
    let plan = Plan {
        lists: 3,
        remove_source_files: true,
        ..Plan::default()
    };
    let mut ctx = context(&plan);
    let sender = Rc::new(RefCell::new(Sender::new(&plan)));
    let mut writer = ServerWriter::new_plain(End(Rc::clone(&sender)))
        .activate_multiplex()
        .expect("multiplexed output");
    writer.limit_messages(Some(10));

    ctx.send_source_removals(&mut writer, vec![0]).unwrap();
    let unfinished = Unfinished {
        first: Some(plan.wire_ndx(1)),
        awaits_answer: true,
        bytes: 0,
    };
    ctx.release_finished_lists(
        1,
        unfinished,
        &mut 0,
        &mut MonotonicNdxWriter::new(PROTOCOL),
        &mut writer,
    )
    .unwrap();
    assert_eq!(ctx.segments_released_mid_walk, 1);
    ctx.send_source_removals(&mut writer, vec![1, 1, 1])
        .unwrap();
    assert!(writer.keeps_messages_back());
    writer.flush().unwrap();

    let mut reader = sender.borrow_mut();
    reader.answer();
    assert_eq!(reader.removed, [plan.wire_ndx(0)]);
    assert_eq!(reader.releases, 1);
    drop(reader);

    writer.limit_messages(None);
    writer.flush().unwrap();
    let mut reader = sender.borrow_mut();
    reader.answer();
    assert_eq!(reader.removed.len(), 4, "the others follow");
}

/// WHY: a success message can wait behind a long line for room. Its list may not be
/// released before it, although nothing else holds the list back.
#[test]
fn a_list_is_not_released_before_its_kept_back_success_message() {
    let plan = Plan {
        lists: 2,
        remove_source_files: true,
        ..Plan::default()
    };
    let mut ctx = context(&plan);
    let sender = Rc::new(RefCell::new(Sender::new(&plan)));
    let mut writer = ServerWriter::new_plain(End(Rc::clone(&sender)))
        .activate_multiplex()
        .expect("multiplexed output");
    writer.limit_messages(Some(20));
    writer.send_msg_info(&[b'x'; 40]).unwrap();
    ctx.send_source_removals(&mut writer, vec![0]).unwrap();

    let mut ndx_write = MonotonicNdxWriter::new(PROTOCOL);
    for (room, released) in [(Some(20), 0), (None, 1)] {
        writer.limit_messages(room);
        ctx.release_finished_lists(
            1,
            Unfinished::default(),
            &mut 0,
            &mut ndx_write,
            &mut writer,
        )
        .unwrap();
        assert_eq!(ctx.segments_released_mid_walk, released);
    }
    writer.flush().unwrap();
    let mut reader = sender.borrow_mut();
    reader.answer();
    assert_eq!(reader.removed, [plan.wire_ndx(0)]);
    assert_eq!(reader.releases, 1);
}

/// WHY: with several files in each list, some commit while an earlier list waits
/// for its release. Each source must be removed, none after that release.
#[test]
fn lists_of_several_files_are_released_behind_their_messages() {
    for files_per_list in [2, 5, 8] {
        let plan = Plan {
            lists: 300,
            files_per_list: Some(files_per_list),
            reads_little: true,
            remove_source_files: true,
            ..Plan::default()
        };
        let walked = walk(&plan);
        let mut sender = walked.sender.borrow_mut();
        sender.removed.sort_unstable();
        let all: Vec<i32> = (0..plan.files()).map(|n| plan.wire_ndx(n)).collect();
        assert_eq!(sender.removed, all, "{files_per_list} files in each list");
        assert!(sender.most_unread <= 4096, "{}", sender.most_unread);
    }
}

/// WHY: files that are in place send messages and no request, so no answer shows
/// that the sender has read those. They must not hold back the releases that a
/// sender with a full lookahead waits for. Nor may they fill the pipe while it
/// writes its next lists and reads nothing: this side only reads when it waits.
///
/// A sender that reads little answers one release each time it is waited for, so
/// only the other one shows how many round trips the walk itself needs.
#[test]
fn messages_without_a_request_do_not_hold_back_the_releases() {
    for reads_little in [true, false] {
        let plan = Plan {
            lists: 1_500,
            unchanged_every: Some(1),
            reads_little,
            remove_source_files: true,
            ..Plan::default()
        };
        let walked = walk(&plan);
        let sender = walked.sender.borrow();
        assert_eq!(walked.files, 0);
        assert_eq!(sender.removed.len(), plan.files());
        assert!(sender.most_unread <= 4096, "{}", sender.most_unread);
        assert!(
            reads_little || sender.waits <= 20,
            "{} round trips",
            sender.waits
        );
    }
}

/// WHY: the --delete scan removes what the sender did not list, and so a temp
/// file of this run too. No spelling of the option may hide that the scanned
/// directory is the one the temp files are in, or lies above it.
#[cfg(unix)]
#[test]
fn a_scanned_directory_is_known_under_any_name() {
    let root = tempfile::TempDir::new().expect("tempdir");
    let dest = root.path().join("dest");
    std::fs::create_dir_all(dest.join("a/tmp")).unwrap();
    std::fs::create_dir(dest.join("b")).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(dest.join("a/tmp"), &link).unwrap();

    for work_dir in [
        Path::new("a/tmp"),
        Path::new("b/../a/tmp"),
        link.as_path(),
        &dest.join("a/tmp"),
    ] {
        let mut work_dirs = WorkDirs::of(&dest, std::iter::once(work_dir));
        let mut reaches = |dir: &str| work_dirs.contains(&dest.join(dir));
        assert!(reaches("a/tmp"), "{work_dir:?}");
        assert!(reaches("a"), "{work_dir:?}");
        assert!(!reaches("b"), "{work_dir:?}");
    }

    let mut work_dirs = WorkDirs::of(&dest, std::iter::once(Path::new("b/later")));
    assert!(!work_dirs.contains(&dest.join("b")));
    std::fs::create_dir(dest.join("b/later")).unwrap();
    assert!(
        work_dirs.contains(&dest.join("b")),
        "created during the run"
    );
}
