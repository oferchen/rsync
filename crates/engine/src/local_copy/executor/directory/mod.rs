//! Directory traversal, planning, and recursive copy execution.

mod planner;
mod recursive;
mod support;

mod parallel_checksum;

pub(crate) use parallel_checksum::{ChecksumCache, pair_checksums_match};
pub(crate) use recursive::BatchPrescan;
pub(crate) use recursive::capture_batch_file_entry;
pub(crate) use recursive::copy_directory_recursive;
pub(crate) use recursive::copy_directory_walk_one_level;
pub(crate) use recursive::link_waiting_hard_links;
#[cfg(test)]
pub(crate) use recursive::{
    PrescanPolicy, last_peak_listed_entries, set_before_waiting_link, set_prescan_policy,
};
pub(crate) use support::{ScanRoot, is_device, is_fifo, wire_order_key};
