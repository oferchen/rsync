//! Directory traversal, planning, and recursive copy execution.

mod planner;
mod recursive;
mod support;

mod parallel_checksum;

pub(crate) use parallel_checksum::{ChecksumCache, pair_checksums_match};
pub(crate) use recursive::copy_directory_recursive;
pub(crate) use recursive::copy_directory_walk_one_level;
pub(crate) use recursive::prefetch_operand_checksum;
pub(crate) use recursive::{
    EntryOrigin, ParentVisit, capture_batch_file_entry, open_listed_parent,
};
#[cfg(unix)]
pub(crate) use support::path_below_anchor;
pub(crate) use support::{ScanRoot, is_device, is_fifo, wire_order_key};
