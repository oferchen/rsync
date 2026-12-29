//! File-list surface: receiving raw and incremental file lists, sender
//! attribute decoding, sum-head wire format, NDX-segment conversion, id
//! lists, directory creation, the receiver-side filter chain that gates
//! deletions, and the per-segment parent-directory table INC_RECURSE feeds.
//!
//! Split into per-concern submodules to keep each file focused and within
//! the 650-line cap:
//!
//! - [`wire_attrs`] - `SumHead` and `SenderAttrs` wire-format coverage.
//! - [`id_lists`] - `receive_id_lists` gating by owner/group/numeric-ids.
//! - [`segment_reclaim`] - `reclaim_oldest_segment` freeing finished
//!   INC_RECURSE segments.
//! - [`incremental_directories`] - higher-level incremental flow:
//!   `create_directory_incremental` and pipelined-incremental compile checks.
//! - [`filter_chain`] - receiver-side filter chain that protects entries
//!   from deletion.
//! - [`proto_io_error`] - protocol 28/29 trailing `io_error` int after
//!   the file-list end marker.
//! - [`xfer_error`] - `got_xfer_error`: a `MSG_ERROR_XFER` frame on an empty
//!   file list is the only report a missing source argument produces.
//! - [`receive_counters`] - `--stats` type tallies and total size bumped as
//!   entries arrive, so released INC_RECURSE segments do not change them.
//! - [`ndx_convert`] - `flat_to_wire_ndx` / `wire_to_flat_ndx` counters
//!   and round-trip coverage.
//! - [`dedup`] - receiver duplicate-clean pass (`flist_sort_and_clean` step 2)
//!   that removes duplicate received names, keeping the upstream survivor.
//! - [`segment_parent`] - each INC_RECURSE segment's parent `dir_flist`
//!   index and the parent's post-downgrade content flag.
//! - [`segment_delete`] - per-directory `--delete` over INC_RECURSE segments:
//!   the one-sub-list keep-set, upstream's gates, and the run-wide
//!   `--max-delete` budget, delete tally and I/O-error guard.
//! - [`delete_timing`] - early vs late (`--delete-after` / `--delete-delay`)
//!   delete-pass scheduling and the dest-side `.rsync-filter` protection
//!   invariant that makes deferral load-bearing.
//! - [`delete_backup`] - `--backup` / `--backup-dir` preservation of each
//!   extraneous file victim before the receiver's delete pass unlinks it,
//!   across the immediate, delayed, and capped removal sites.
//! - [`delete_devices`] - which destination filesystems `-x --delete` may list.
//! - [`crtime_wire`] - receiver-side decoding of the `--crtimes` file-list
//!   field, whose omission desynchronised the whole entry stream.
//! - [`iconv_wire_order`] - regression coverage for the receiver-side
//!   `--iconv` ordering invariant (file_list stays in sender wire-emit
//!   order, never re-sorted on local-charset bytes).
//! - [`parent_check`] - without INC_RECURSE, an entry whose parent directory
//!   is not in the list aborts the transfer (generator.c:1730-1752).

mod crtime_wire;
mod dedup;
#[cfg(unix)]
mod delete_backup;
#[cfg(unix)]
mod delete_devices;
mod delete_timing;
mod filter_chain;
mod filter_recheck;
mod flist_size;
#[cfg(feature = "iconv")]
mod iconv_wire_order;
mod id_lists;
mod implied_recheck;
mod incremental_directories;
mod missing_args_sentinel;
mod ndx_convert;
mod parent_check;
mod proto_io_error;
mod receive_counters;
mod segment_delete;
mod segment_parent;
mod segment_reclaim;
mod wire_attrs;
mod xfer_error;

use std::io::Cursor;

use super::super::ReceiverContext;
use super::support::{test_config, test_handshake};

#[test]
fn receiver_context_creation() {
    let handshake = test_handshake();
    let config = test_config();
    let ctx = ReceiverContext::new_for_test(&handshake, config);

    assert_eq!(ctx.protocol().as_u8(), 32);
    assert!(ctx.file_list().is_empty());
}

#[test]
fn receiver_empty_file_list() {
    let handshake = test_handshake();
    let config = test_config();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Empty file list (just the end marker)
    let data = [0u8];
    let mut cursor = Cursor::new(&data[..]);

    let count = ctx.receive_file_list(&mut cursor).unwrap();
    assert_eq!(count, 0);
    assert!(ctx.file_list().is_empty());
}

#[test]
fn receiver_single_file() {
    use protocol::flist::{FileEntry, FileListWriter};

    let handshake = test_handshake();
    let config = test_config();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);

    // Create a proper file list using FileListWriter for protocol 32
    let mut data = Vec::new();
    let mut writer = FileListWriter::new(handshake.protocol);

    let entry = FileEntry::new_file("test.txt".into(), 100, 0o644);
    writer.write_entry(&mut data, &entry).unwrap();
    writer.write_end(&mut data, None).unwrap();

    let mut cursor = Cursor::new(&data[..]);
    let count = ctx.receive_file_list(&mut cursor).unwrap();

    assert_eq!(count, 1);
    assert_eq!(ctx.file_list().len(), 1);
    assert_eq!(ctx.file_list()[0].name(), "test.txt");
}
