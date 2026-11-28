#![allow(clippy::module_name_repetitions)]

//! File list (flist) encoding and decoding for the rsync protocol.
//!
//! When rsync transfers files, it first exchanges a file list containing metadata
//! for all entries to be synchronized. This module implements the wire format for
//! reading and writing these file list entries.
//!
//! # Wire Format Overview
//!
//! Each file entry is encoded in the order of upstream `flist.c:send_file_entry()`:
//! 1. Transmit flags (one byte, a 16-bit value for protocol 28+ with
//!    `XMIT_EXTENDED_FLAGS`, or a varint when `xfer_flags_as_varint` is negotiated)
//! 2. Path bytes with common prefix compression (reuses prefix from previous entry)
//! 3. Hard-link leader index (protocol 30+ followers; an abbreviated follower ends here)
//! 4. File size (`varlong30`)
//! 5. Modification time, nanoseconds and creation time (conditionally, based on flags)
//! 6. Mode bits, then access time (conditionally, based on flags)
//! 7. UID/GID, with optional names (conditionally, based on flags and protocol options)
//! 8. Device/rdev for devices and, before protocol 31, specials (conditionally)
//! 9. Symlink target (for symlinks)
//! 10. Hard-link dev/ino (protocol < 30) and the file checksum (`--checksum`)
//!
//! # Example
//!
//! ```
//! use protocol::flist::{FileEntry, FileType};
//!
//! let entry = FileEntry::new_file("test.txt".into(), 1024, 0o644);
//! assert_eq!(entry.name(), "test.txt");
//! assert_eq!(entry.size(), 1024);
//! assert_eq!(entry.file_type(), FileType::Regular);
//! ```

mod accessor;
mod batched_writer;
mod dir_tree;
mod dual;
mod entry;
mod find;
mod flags;
mod growth;
mod hardlink;
mod incremental;
mod intern;
mod name_cmp;
mod read;
mod sort;
mod state;
mod sublist_plan;
mod sublist_stream;
mod trace;
mod wire_mode;
mod wire_path;
mod write;

pub use accessor::FileEntryAccessor;
pub use batched_writer::{BatchConfig, BatchStats, BatchedFileListWriter};
pub use dir_tree::{DirTreeError, DirectoryTree};
pub use dual::DualFileList;
pub use entry::{FileEntry, FileType};
pub use find::flist_find_name;
pub use flags::{FileFlags, XMIT_HLINK_FIRST, XMIT_HLINKED, XMIT_SAME_RDEV_PRE28, XMIT_TOP_DIR};
pub use growth::{FLIST_START_LARGE, FlistGrowth};
pub use hardlink::{
    DevIno, HardLinkGroups, HardLinkStep, HardlinkEntry, HardlinkLookup, HardlinkTable,
    trace_found_flist_match, trace_hashtable_for_dev, trace_leader_is, trace_looking_for_leader,
    trace_virtual_first, trace_waiting_for,
};
pub use incremental::{
    FinalizationResult, FinalizationStats, IncrementalFileList, IncrementalFileListBuilder,
    IncrementalFileListIter, OrphanEntry, ReadyEntryAction, StreamingFileList,
    process_ready_entries, process_ready_entry,
};
pub use intern::PathInterner;
pub use name_cmp::{f_name_cmp, f_name_cmp_components, name_cmp_eq};
#[cfg(feature = "tokio-transfer")]
pub use read::read_entry_with_flist_async;
pub use read::{EntryStep, FileListReader, read_file_entry};
pub use sort::{
    CleanResult, apply_permutation_in_place, compare_file_entries, compare_file_entries_pre29,
    flist_clean, sort_and_clean_file_list, sort_file_list,
};
pub use state::{FileListCompressionState, FileListStats};
pub use sublist_plan::{MIN_FILECNT_LOOKAHEAD, SubList, SubListLookahead, SubListPlan};
pub use sublist_stream::{StreamedList, SubListPlanError, SubListPlanner};
pub use trace::{
    ProcessRole, output_flist, trace_file_list_sent, trace_flist_eof, trace_make_file,
    trace_received_names, trace_receiving_flist_for_dir, trace_recv_file_list_done,
    trace_recv_file_name, trace_send_file_list_done,
};
pub use wire_mode::{from_wire_mode, to_wire_mode};
pub use write::{FileListWriter, PreserveFlags, write_file_entry};
