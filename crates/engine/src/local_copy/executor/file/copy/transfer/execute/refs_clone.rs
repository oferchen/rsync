//! Windows ReFS block clone for whole-file copies.
//!
//! On a ReFS volume a new file can share the blocks of its source until one of
//! the two is written, whatever the size. Everything else, and a clone that is
//! refused, takes the standard copy path.

use std::fs;
use std::path::Path;
use std::time::Instant;

use ::metadata::MetadataOptions;

use crate::local_copy::{
    CopyContext, CopyMethodKind, CreatedEntryKind, LocalCopyAction, LocalCopyChangeSet,
    LocalCopyError, LocalCopyExecution, LocalCopyMetadata, LocalCopyRecord,
};

use super::super::TransferFlags;
use super::super::finalize::finalize_guard_and_metadata;

/// Whether this transfer may be a clone: a new, non-empty file whose bytes
/// nothing has to see, written straight to its name.
pub(super) fn eligible(
    context: &CopyContext,
    metadata: &fs::Metadata,
    existing_metadata: Option<&fast_io::EntryMetadata>,
    flags: TransferFlags,
    copy_source_override_present: bool,
) -> bool {
    let TransferFlags {
        whole_file_enabled,
        inplace_enabled,
        partial_enabled,
        use_sparse_writes,
        compress_enabled,
        ..
    } = flags;

    existing_metadata.is_none()
        && metadata.len() > 0
        && whole_file_enabled
        && !inplace_enabled
        && !partial_enabled
        && !use_sparse_writes
        && !compress_enabled
        && !copy_source_override_present
        && !context.has_bandwidth_limiter()
        && !context.delay_updates_enabled()
        && context.temp_directory_path().is_none()
        && context.reflink_enabled()
        && context.mover_allowed(crate::local_copy::DataMover::Clone)
}

/// Attempts the clone; `false` when the standard path has to copy the file.
/// Nothing is left behind then.
///
/// The destination is created in its open directory, as the standard path does
/// it, and the source is read through the same open. The clone is a new file:
/// it has its own times and carries no named streams.
///
/// upstream: `receiver.c:413-451` `open_tmpfile()` creates through the held
/// directory descriptor; upstream has no reflink path.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_clone(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: MetadataOptions,
    record_path: &Path,
    destination_previously_existed: bool,
    file_type: fs::FileType,
    relative: Option<&Path>,
    mode: LocalCopyExecution,
    flags: TransferFlags,
) -> Result<bool, LocalCopyError> {
    if !fast_io::entry_fs::clones_files_into(destination) {
        return Ok(false);
    }
    let start = Instant::now();
    let file_size = metadata.len();
    let reader = match context.open_source_content(source) {
        Ok(reader) => reader,
        Err(error) => {
            context
                .summary_mut()
                .record_unopened_source(file_size, !destination_previously_existed);
            return Err(super::super::open::source_open_error(source, error));
        }
    };
    // The standard path meets the same refusal of a link or of the create, and
    // reports it.
    if !matches!(fast_io::entry_fs::clone_new(&reader, destination), Ok(true)) {
        return Ok(false);
    }

    context.capture_batch_whole_file(source, file_size)?;
    context.finalize_batch_file_delta(source)?;

    context.register_created_path(
        destination,
        CreatedEntryKind::File,
        destination_previously_existed,
    );
    context.record_hard_link_for_path(source, metadata, destination);
    context
        .summary_mut()
        // A whole-file clone is all literal: no signature was consulted, so
        // nothing was matched.
        .record_file(file_size, file_size, crate::local_copy::MATCHED_NONE, None);
    // upstream writes the same bytes through write_file(), crediting every
    // block from offset 0 (fileio.c:251-252).
    context.summary_mut().record_touched_blocks(
        crate::block_touch::BlockTouchTracker::blocks_spanned(0, file_size),
    );
    context
        .summary_mut()
        .record_copy_method(CopyMethodKind::ReFsReflink);
    context.summary_mut().record_elapsed(start.elapsed());

    let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
        .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
    let total_bytes = Some(metadata_snapshot.len());
    let change_set = LocalCopyChangeSet::for_file(
        metadata,
        None,
        &metadata_options,
        destination_previously_existed,
        true,
        flags.xattrs_changed,
        flags.acls_enabled(),
        context.options().modify_window(),
    );
    context.record(
        LocalCopyRecord::new(
            record_path.to_path_buf(),
            LocalCopyAction::DataCopied,
            file_size,
            total_bytes,
            start.elapsed(),
            Some(metadata_snapshot),
        )
        .with_change_set(change_set)
        .with_creation(true),
    );

    finalize_guard_and_metadata(
        context,
        None,
        destination,
        metadata,
        metadata_options,
        mode,
        source,
        record_path,
        relative,
        file_type,
        destination_previously_existed,
        false,
        &mut None,
        None,
        #[cfg(feature = "acl")]
        flags.preserve_acls,
    )?;

    Ok(true)
}
