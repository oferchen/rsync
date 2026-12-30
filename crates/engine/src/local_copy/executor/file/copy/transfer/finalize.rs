//! Guard commit and metadata finalization for file transfers.
//!
//! After a file transfer completes, the destination must be finalized: the
//! staging guard is either committed (renamed to the final path) or deferred
//! for batch updates, and file metadata is applied. This module handles both
//! the guarded (temp-file) and unguarded (inplace/direct) code paths.

use std::fs;
use std::path::Path;

use logging::debug_log;

use ::metadata::MetadataOptions;

use crate::local_copy::{
    CopyContext, DeferredUpdate, FinalizeMetadataParams, LocalCopyError, LocalCopyExecution,
    MetadataPathContext, OwnedPathContext,
};

use super::super::super::guard::DestinationWriteGuard;

/// Commits or defers a destination guard, applying metadata as appropriate.
///
/// When `delay_updates_enabled` is true, the guard is registered for deferred
/// commit. Otherwise the guard is committed immediately and metadata is applied.
/// If no guard is present (inplace path), metadata is applied directly to
/// `destination`.
///
/// `pre_transfer_meta` is the destination's metadata captured before the
/// temp-file rename. It mirrors upstream's `stat_mode` argument to
/// `rsync.c:dest_mode()` and lets the apply path chmod a fresh temp file
/// back to the destination's prior permission bits (`-p`/`--chmod` paths
/// already drive their own chmod chain).
///
/// `verify_failed` marks an in-place update whose whole-file check failed: it
/// stays where it is for the second pass, without times and without removing
/// the source.
#[allow(clippy::too_many_arguments)]
pub(in crate::local_copy) fn finalize_guard_and_metadata(
    context: &mut CopyContext,
    guard: Option<DestinationWriteGuard>,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: MetadataOptions,
    mode: LocalCopyExecution,
    source: &Path,
    record_path: &Path,
    relative: Option<&Path>,
    file_type: fs::FileType,
    destination_previously_existed: bool,
    delay_updates_enabled: bool,
    writer_for_metadata: &mut Option<fs::File>,
    pre_transfer_meta: Option<&fast_io::EntryMetadata>,
    verify_failed: bool,
    #[cfg(all(unix, feature = "xattr"))] preserve_xattrs: bool,
    #[cfg(all(any(unix, windows), feature = "acl"))] preserve_acls: bool,
) -> Result<(), LocalCopyError> {
    let relative_for_removal = Some(record_path.to_path_buf());
    if let Some(mut guard) = guard {
        if delay_updates_enabled {
            drop(writer_for_metadata.take());
            // upstream: receiver.c:1478-1491 - a delayed update is published into
            // the --partial-dir first and only renamed onto its real name by
            // handle_delayed_updates() after the walk. Staging here (rather than
            // simply holding the temp back) is what creates the partial dir, and
            // `--partial-dir` with `--delay-updates` is always set: options.c
            // substitutes `.~tmp~` when the operator named none.
            guard.stage_into_partial_dir()?;
            let destination_path = guard.final_path().to_path_buf();
            let update = DeferredUpdate::new(
                guard,
                metadata.clone(),
                metadata_options,
                mode,
                OwnedPathContext {
                    source: source.to_path_buf(),
                    relative: relative_for_removal,
                    file_type,
                    destination_previously_existed,
                },
                destination_path,
                context.take_entry_attrs(),
                context.late_start_dir(),
                #[cfg(all(unix, feature = "xattr"))]
                preserve_xattrs,
                #[cfg(all(any(unix, windows), feature = "acl"))]
                preserve_acls,
            );
            context.register_deferred_update(update);
        } else {
            let destination_path = guard.final_path().to_path_buf();
            debug_log!(
                Io,
                3,
                "renaming temp file to {}",
                destination_path.display()
            );
            let cross_device = guard.commit()?;
            #[cfg(all(test, target_os = "linux"))]
            crate::local_copy::overrides::run_after_commit_hook(&destination_path);
            // After a cross-device commit the destination is a new inode created
            // by fs::copy - any open fd still refers to the now-unlinked temp
            // file. Invalidate it so metadata is applied via path-based syscalls
            // on the actual destination.
            // upstream: receiver.c:finish_transfer() - set_file_attrs() always
            // operates on the final destination path after rename/copy.
            if cross_device {
                drop(writer_for_metadata.take());
            }
            #[allow(unused_mut)] // REASON: mutated on unix for with_file()
            let mut params = FinalizeMetadataParams::new(
                metadata,
                metadata_options,
                mode,
                MetadataPathContext {
                    source,
                    relative: relative_for_removal.as_deref(),
                    file_type,
                    destination_previously_existed,
                },
                #[cfg(all(unix, feature = "xattr"))]
                preserve_xattrs,
                #[cfg(all(any(unix, windows), feature = "acl"))]
                preserve_acls,
            )
            .with_pre_transfer_meta(pre_transfer_meta);
            #[cfg(unix)]
            if let Some(ref w) = *writer_for_metadata {
                params = params.with_file(w);
            }
            context.apply_metadata_and_finalize(destination_path.as_path(), params)?;
            drop(writer_for_metadata.take());
        }
    } else {
        #[allow(unused_mut)] // REASON: mutated on unix for with_file()
        let mut params = FinalizeMetadataParams::new(
            metadata,
            metadata_options,
            mode,
            MetadataPathContext {
                source,
                relative,
                file_type,
                destination_previously_existed,
            },
            #[cfg(all(unix, feature = "xattr"))]
            preserve_xattrs,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls,
        )
        .with_pre_transfer_meta(pre_transfer_meta)
        .with_verify_failed(verify_failed);
        #[cfg(unix)]
        if let Some(ref w) = *writer_for_metadata {
            params = params.with_file(w);
        }
        context.apply_metadata_and_finalize(destination, params)?;
        drop(writer_for_metadata.take());
    }
    Ok(())
}
