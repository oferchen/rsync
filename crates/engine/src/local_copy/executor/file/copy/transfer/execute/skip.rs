//! Skip-detection and metadata-only completion paths.
//!
//! Houses the two helpers that allow `execute_transfer` to bail out before
//! opening the source for read: the quick-check comparator and the metadata
//! reuse recorder. Both paths run when the source and destination already
//! hold identical content, so the only remaining work is metadata sync and
//! event recording.

use std::fs;
use std::path::Path;
use std::time::Duration;

use ::metadata::MetadataOptions;

#[cfg(all(any(unix, windows), feature = "acl"))]
use crate::local_copy::apply_source_acls_if_requested;
#[cfg(all(unix, feature = "xattr"))]
use crate::local_copy::sync_xattrs_if_requested;

use crate::local_copy::{
    CopyContext, LocalCopyAction, LocalCopyChangeSet, LocalCopyError, LocalCopyExecution,
    LocalCopyMetadata, LocalCopyRecord,
};

use super::super::super::super::comparison::{CopyComparison, should_skip_copy};
use super::super::TransferFlags;

/// Checks if the destination is already up-to-date and can be skipped.
///
/// When the file is in-sync, applies metadata and records a `MetadataReused`
/// action. Returns `true` if the transfer should be skipped.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_skip_up_to_date(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: &MetadataOptions,
    record_path: &Path,
    existing: &fast_io::EntryMetadata,
    flags: &TransferFlags,
    #[allow(unused_variables)] // REASON: used on unix with feature "xattr"
    mode: LocalCopyExecution,
) -> Result<bool, LocalCopyError> {
    let prefetched_match = if flags.checksum_enabled {
        context.lookup_checksum(source)
    } else {
        None
    };

    // upstream: generator.c:667-690 `quick_check_ok()` FT_REG - the up-to-date
    // decision reads exactly four knobs: size, `always_checksum` (-c),
    // `size_only`, `ignore_times` (-I), then mtime. `make_backups` is NOT among
    // them; its only uses in generator.c are the backup actions themselves
    // (:2281, :2328, :2477) and the phase-2 duplicate-backup guard (:2659, :2686).
    // Deciding to transfer because a backup was requested would read both files
    // that upstream never opens.
    #[cfg_attr(not(all(unix, feature = "xattr")), allow(unused_mut))]
    let mut skip = should_skip_copy(CopyComparison {
        source_path: source,
        source: metadata,
        destination_path: destination,
        destination: existing,
        size_only: flags.size_only_enabled,
        ignore_times: flags.ignore_times_enabled,
        checksum: flags.checksum_enabled,
        checksum_algorithm: context.options().checksum_algorithm(),
        modify_window: context.options().modify_window(),
        prefetched_match,
    });

    // upstream: generator.c:705-708 `quick_check_ok()` FT_DEVICE compares
    // st_rdev against MAKEDEV(F_RDEV_P(file)) for devices. A
    // --fake-super placeholder can have identical content and mtime while its
    // %stat encodes a different device, so force a transfer when the encoded
    // node changed.
    // upstream: xattrs.c:x_lstat() reads the source %stat once; the
    // comparison and the skip record share it.
    let source_stat = (skip && metadata_options.fake_super_enabled())
        .then(|| ::metadata::load_fake_super(source).ok().flatten())
        .flatten();
    #[cfg(all(unix, feature = "xattr"))]
    if skip
        && metadata_options.fake_super_enabled()
        && super::super::super::super::comparison::fake_super_stat_differs(
            source_stat.as_ref(),
            destination,
        )
    {
        skip = false;
    }

    if !skip {
        return Ok(false);
    }

    record_metadata_only_skip(
        context,
        source,
        destination,
        metadata,
        metadata_options,
        record_path,
        existing,
        flags,
        mode,
        source_stat.as_ref(),
    )?;

    Ok(true)
}

/// Records a metadata-only skip outcome and applies destination metadata.
///
/// Used by the up-to-date quick check. The caller has already established
/// that the source and destination are content-identical, so the only
/// remaining work is to sync metadata, xattrs, ACLs, and emit the
/// `MetadataReused` event.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_metadata_only_skip(
    context: &mut CopyContext,
    #[allow(unused_variables)] // REASON: used on unix with feature "xattr"
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: &MetadataOptions,
    record_path: &Path,
    existing: &fast_io::EntryMetadata,
    flags: &TransferFlags,
    #[allow(unused_variables)] // REASON: used on unix with feature "xattr"
    mode: LocalCopyExecution,
    source_stat: Option<&::metadata::FakeSuperStat>,
) -> Result<(), LocalCopyError> {
    // upstream: rsync.c:672-676 - rprintf(FCLIENT, "%s is uptodate\n", fname)
    // at INFO_GTE(NAME, 2) when a quick-check or content-equal path reuses
    // the existing destination instead of transferring. The CLI renders this
    // line from the MetadataReused event so it lands ahead of the summary
    // (matching upstream's in-line FCLIENT emission); the diagnostic queue
    // drains after the summary, so emitting via info_log! here would race the
    // banner+totals ordering. Keep the record-based render as the single
    // source of truth.
    // upstream: generator.c:2288 - the generator's set_file_attrs() on an
    // up-to-date file.
    let attrs = ::metadata::apply_file_metadata_if_changed(
        destination,
        metadata,
        existing,
        metadata_options,
    );
    context.settle_set_file_attrs("generator", attrs)?;

    #[cfg(all(unix, feature = "xattr"))]
    sync_xattrs_if_requested(
        flags.preserve_xattrs,
        mode,
        context.entry_attrs().xattrs.as_ref(),
        destination,
        true,
        context.filter_program(),
        Some(context.destination_root()),
        context.options().am_root_level(),
    )?;
    #[cfg(all(any(unix, windows), feature = "acl"))]
    apply_source_acls_if_requested(
        flags.preserve_acls,
        context.options().fake_super_sides(),
        mode,
        source,
        context.entry_attrs(),
        destination,
        true,
        Some(context.destination_root()),
    )?;

    context.record_hard_link_for_path(source, metadata, destination);
    context.summary_mut().record_regular_file_matched();
    let metadata_snapshot =
        LocalCopyMetadata::from_metadata(metadata, None).virtualize_fake_super_stat(source_stat);
    let total_bytes = Some(metadata_snapshot.len());
    let change_set = LocalCopyChangeSet::for_file(
        metadata,
        Some(existing),
        metadata_options,
        true,
        false,
        flags.xattrs_changed,
        flags.acls_enabled(),
        context.options().modify_window(),
    );
    context.record(
        LocalCopyRecord::new(
            record_path.to_path_buf(),
            LocalCopyAction::MetadataReused,
            0,
            total_bytes,
            Duration::default(),
            Some(metadata_snapshot),
        )
        .with_change_set(change_set),
    );

    Ok(())
}
