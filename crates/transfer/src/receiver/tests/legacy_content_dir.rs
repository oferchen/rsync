//! Below protocol 30 the receiver infers content dirs from `--recursive`.
//!
//! upstream: flist.c:1486-1505 `recv_file_entry()` - an `XMIT_TOP_DIR` entry
//! sets `in_del_hier = recurse`, and only while it holds are the directories
//! after it content dirs. `--delete` sweeps content dirs only, so a `-d`
//! receiver that took every directory as content would empty the
//! subdirectories a protocol-29 sender listed without their contents.

use std::io::Cursor;

use protocol::flist::{FileEntry, FileListWriter};

use super::super::ReceiverContext;
use super::support::{test_config, test_handshake_with_protocol};

/// Decodes `.` (top dir) and `sub` through the receiver's own flist reader at
/// protocol 29 and returns `sub`'s content-dir flag.
fn sub_is_content_dir(recursive: bool) -> bool {
    let handshake = test_handshake_with_protocol(29);
    let mut config = test_config();
    config.protocol = handshake.protocol;
    config.flags.recursive = recursive;
    config.flags.dirs = !recursive;
    let ctx = ReceiverContext::new_for_test(&handshake, config);

    let mut root = FileEntry::new_directory(".".into(), 0o040755);
    root.set_top_dir(true);
    let sub = FileEntry::new_directory("sub".into(), 0o040755);
    let mut wire = Vec::new();
    let mut writer = FileListWriter::new(ctx.protocol());
    writer.write_entry(&mut wire, &root).expect("write root");
    writer.write_entry(&mut wire, &sub).expect("write sub");
    writer.write_end(&mut wire, None).expect("write end");

    let mut reader = ctx.build_flist_reader();
    let mut cursor = Cursor::new(wire);
    let mut decoded = Vec::new();
    while let Some(entry) = reader
        .read_entry_with_flist(&mut cursor, &decoded)
        .expect("decode entry")
    {
        decoded.push(entry);
    }
    assert!(
        decoded[0].content_dir(),
        "the top dir is always a content dir"
    );
    decoded[1].content_dir()
}

#[test]
fn dirs_receiver_does_not_sweep_a_listed_subdirectory() {
    assert!(
        !sub_is_content_dir(false),
        "-d below protocol 30: `sub` must not be a content dir (in_del_hier = recurse = 0)"
    );
}

#[test]
fn recursive_receiver_sweeps_subdirectories() {
    assert!(
        sub_is_content_dir(true),
        "-r below protocol 30: `sub` is inside the delete hierarchy"
    );
}
