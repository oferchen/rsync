//! Execution primitives for local copy operations.

mod cleanup;
mod create_failure;
mod directory;
mod file;
mod iconv;
mod obstacle;
mod reference;
mod sources;
mod special;
mod util;

#[cfg(unix)]
pub(crate) use cleanup::decide_deletion;
pub(crate) use cleanup::{
    decide_and_defer_delayed_deletions, delete_extraneous_entries, delete_named_entry,
    execute_decided_deletion, record_directory_subtree, remove_opened_source_if_requested,
    remove_source_entry_if_requested,
};
pub(crate) use create_failure::{
    full_fname, report as report_generator_failure, report_unread_source_filter,
};
pub(crate) use create_failure::{
    report_link_failure, report_mknod_failure, report_stat_failure, report_symlink_failure,
};
pub(crate) use directory::ChecksumCache;
pub(crate) use directory::ScanRoot;
#[cfg(unix)]
pub(crate) use directory::path_below_anchor;
pub(crate) use directory::{
    EntryOrigin, capture_batch_file_entry, copy_directory_recursive, copy_directory_walk_one_level,
    is_device, is_fifo, prefetch_operand_checksum, wire_order_key,
};
pub(crate) use directory::{ParentVisit, open_listed_parent};
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use file::take_fsync_call_count;
pub use file::{
    BackupCopyError, BackupCopyStep, BackupDirCache, DestinationWriteGuard, PartialFileManager,
    PartialMode, SparseDetectStrategy, SparseDetector, SparseReader, SparseRegion,
    compute_backup_path, copy_pre_image_to_backup, create_backup_dir_parents,
    refuse_backup_over_directory, remove_existing_destination, remove_incomplete_destination,
    trace_make_backup_copy, trace_make_backup_device, trace_make_backup_hlink,
    trace_make_backup_rename, trace_make_backup_symlink,
};
pub(crate) use file::{
    CopyComparison, LiteralLatch, PartialPromotion, SparseWriteState, copy_entry_to_backup,
    copy_file, create_backup_parents, should_skip_copy, skip_matched_sparse,
    system_time_within_window, write_sparse_chunk,
};
#[cfg(test)]
pub(crate) use file::{
    Reservation, files_checksum_match, maybe_preallocate_destination, partial_destination_path,
    temp_name_with_suffix,
};
pub(crate) use iconv::{
    check_convertible, emit_cannot_convert_filename, name_is_convertible,
    transcode_filename_component,
};
pub(crate) use obstacle::{
    MakeWayFor, clear_device_obstacle, clear_directory_obstacle,
    device_destination_blocks_regular_file, link_or_special_blocks_regular_file,
    refuse_populated_directory,
};
pub(crate) use reference::{
    AltCopySource, AltDestBasis, ReferenceDecision, ReferenceQuery, find_compare_dest_symlink,
    find_copy_dest_basis, find_copy_dest_symlink, find_reference_action, reference_attrs_unchanged,
};
pub(crate) use sources::copy_sources;
pub(crate) use special::{
    copy_device, copy_fifo, copy_symlink, copy_symlink_immediate, symlink_target_is_safe,
};
// The backup ladder's SYMLINK tier takes the confined operator-path spelling on
// Unix (`fast_io::operator_symlink_confined`), so this re-export serves only the
// non-Unix fallback in `file::backup` and the Windows symlink cells.
#[cfg(not(unix))]
pub(crate) use special::create_symlink;
pub(crate) use util::{
    destination_directory_metadata, follow_symlink_metadata, follow_transfer_root, non_empty_path,
};
