//! File copy orchestration - entry point for single-file transfers.
//!
//! Coordinates pre-copy checks (existing, update, hard-link, reference dirs),
//! dry-run simulation, and the actual transfer pipeline. Mirrors the top-level
//! per-file logic in upstream `receiver.c:recv_files()`.

mod dry_run;
mod existing;
mod links;
mod transfer;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use logging::debug_log;

use crate::existence_gate::DestinationEntry;
use crate::local_copy::{
    CopyContext, DelayedLeader, EntryParent, LocalCopyAction, LocalCopyError, LocalCopyMetadata,
    LocalCopyRecord, report_stat_failure,
};

#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use transfer::take_fsync_call_count;
use transfer::{TransferFlags, execute_transfer, missing_parent_failure};

/// Copies a single file from source to destination.
///
/// Returns `Ok(true)` when the file was processed (transferred, matched, or
/// otherwise kept in the destination).  Returns `Ok(false)` when the file
/// was silently skipped due to size-based filters (`--min-size` /
/// `--max-size`), which is relevant for `--prune-empty-dirs` accounting.
pub(crate) fn copy_file(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    relative: Option<&Path>,
) -> Result<bool, LocalCopyError> {
    context.enforce_timeout()?;
    let record_path = relative
        .map(Path::to_path_buf)
        .or_else(|| source.file_name().map(PathBuf::from))
        .or_else(|| destination.file_name().map(PathBuf::from))
        .unwrap_or_default();
    // upstream: flist.c:1859-1865 - `--copy-devices` streams a device as a
    // regular file, so its readable length (not the zero stat size) drives the
    // size checks, stats, and the copy byte count.
    let device_as_file_size = context.copy_device_as_file_size(source, metadata);
    let file_size = device_as_file_size.unwrap_or(metadata.len());
    debug_log!(
        Send,
        3,
        "copy_file {} ({} bytes)",
        record_path.display(),
        file_size
    );
    context.summary_mut().record_regular_file_total();
    context.summary_mut().record_total_bytes(file_size);

    if context.list_only_enabled() {
        context.record_listed_entry(record_path, LocalCopyAction::MetadataReused, metadata, None);
        return Ok(true);
    }

    place_file(
        context,
        source,
        destination,
        metadata,
        &record_path,
        relative,
        file_size,
    )
}

/// Brings a listed file to `destination`: decides whether it is needed, makes
/// way for it, and links or transfers it. Returns like [`copy_file`].
///
/// Under `--delay-updates` a later name of a hard-linked file is queued before
/// anything is done at its destination, and comes back here once the first
/// name was renamed.
pub(crate) fn place_file(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    record_path: &Path,
    relative: Option<&Path>,
    file_size: u64,
) -> Result<bool, LocalCopyError> {
    let mut metadata_options = context.metadata_options();
    let mode = context.mode();
    let file_type = metadata.file_type();

    #[cfg(all(any(unix, windows), feature = "xattr"))]
    let preserve_xattrs = context.xattrs_enabled();
    #[cfg(all(any(unix, windows), feature = "acl"))]
    let preserve_acls = context.acls_enabled();

    // Reuse the destination lstat gathered by the checksum-mode prefetch when
    // present; otherwise lstat here. This keeps checksum mode at one generator
    // link_stat per destination instead of two. upstream: generator.c:recv_generator().
    let mut parent_refused = false;
    let mut existing_metadata = match context.take_cached_destination_metadata(destination) {
        Some(cached) => Some(cached),
        None if context.entry_parent_pending(destination) => {
            parent_refused = context.refused_pending_parent(destination).is_some();
            None
        }
        None => match fast_io::destination_at::entry_metadata(destination) {
            Ok(existing) => Some(existing),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                // upstream: generator.c:2697-2703 - a stat that fails for any
                // reason but ENOENT (a parent the secure walk refuses) is
                // reported FERROR_XFER and the file skipped.
                let shown = fast_io::refusal_errno::reported_refusal(&error);
                report_stat_failure(context, destination, shown.as_ref().unwrap_or(&error));
                return Ok(true);
            }
        },
    };

    if context.options().fake_super_enabled()
        && let Some(existing) = existing_metadata.take()
    {
        existing_metadata = Some(crate::local_copy::fake_super_destination_stat(
            destination,
            existing,
        )?);
    }

    let mut destination_previously_existed = existing_metadata.is_some();

    // upstream: generator.c:2165-2220 - the `--existing` / `--ignore-existing`
    // gate reads the lstat taken BEFORE either make-way removal
    // (generator.c:2610 / 2959-2965), so a skipped entry leaves any obstacle
    // standing. The skip itself is recorded once the batch iflags are settled.
    let existence_skip = if parent_refused {
        None
    } else {
        context.existence_skip(
            false,
            DestinationEntry::from_optional(existing_metadata.as_ref()),
        )
    };
    // upstream: generator.c:2635-2650 - the size limits `goto cleanup` ahead of
    // the make-way removal at generator.c:2595-2623, so a file they leave out
    // must not cost the destination the directory or device at its name.
    let size_skip = size_limit_skip(context, file_size);
    let makes_way = existence_skip.is_none() && size_skip.is_none();
    if makes_way {
        match context.delayed_leader(source, metadata) {
            // upstream: generator.c:2382 - hard_link_check() makes the name wait
            // (FLAG_HLINK_WAIT) ahead of the make-way removal, and hlink.c:510
            // finish_hard_link() examines the name again.
            Some(DelayedLeader::Staged) => {
                if prepare_parent(context, destination)? {
                    context.defer_hard_link(
                        source,
                        destination,
                        metadata,
                        record_path,
                        relative,
                        file_size,
                    );
                }
                return Ok(true);
            }
            // upstream: receiver.c:770-778 - a file that was not renamed is not
            // reported with send_msg_success(), so its group is left alone.
            Some(DelayedLeader::NotRenamed) => return Ok(true),
            None => {}
        }
    }
    if existing_metadata
        .as_ref()
        .is_some_and(|existing| existing.file_type().is_dir())
        && makes_way
    {
        // upstream: generator.c:2595-2623 recv_generator() - a regular file is
        // arriving over a destination directory. Upstream calls
        // delete_item(fname, mode, del_opts | DEL_FOR_FILE) UNCONDITIONALLY;
        // del_opts carries DEL_RECURSE only under --delete/--force and that
        // flag selects the RECURSION, not the removal (delete.c:296-298 - "If
        // DEL_RECURSE is not set, this just reports emptiness"). So an empty
        // directory is rmdir'd and the file placed with no options at all, and
        // a populated one is refused out loud at exit 23.
        //
        // The number of source operands plays no part. When two operands hold a
        // file and a directory of one name, flist_sort_and_clean() keeps the
        // directory (flist.c:3709-3728); `claim_destination()` applies that
        // rule before the file gets here, except in the runs named below.
        if context.may_clear_another_operands_directory() && !context.force_replacements_enabled() {
            return Ok(true);
        }
        let recurse = context.force_replacements_enabled() || context.options().delete_extraneous();
        if !crate::local_copy::clear_directory_obstacle(
            context,
            destination,
            relative,
            recurse,
            crate::local_copy::MakeWayFor::File,
        )? {
            // upstream: generator.c:2611 `goto cleanup` - this entry is skipped,
            // the rest of the transfer continues, and the run finishes 23.
            return Ok(true);
        }
        // The conflicting directory is gone, so the incoming file is created
        // fresh: upstream sets statret = -1 after the make-room delete
        // (generator.c:2612), so dest_mode() applies new-file permissions and
        // the itemize row reports a creation (`>f+++++++++`) rather than an
        // update against the removed directory.
        destination_previously_existed = false;
        existing_metadata = None;
    }

    // upstream: generator.c:2595-2623 recv_generator() - the DEVICE arm of the
    // same make-way condition:
    //
    //   if (statret == 0 && !(stype == FT_REG || (write_devices && stype == FT_DEVICE)))
    //
    // `--write-devices` is the ONLY thing that keeps a device node standing
    // under an arriving regular file. Without it the node is cleared and an
    // ordinary file is created at that name; with it the node survives and the
    // transfer writes THROUGH it (`receiver.c:1328`).
    //
    // The local executor reached the right destination TYPE by accident in its
    // default shape - temp-file staging renames over whatever is there - but it
    // had no predicate at all, so every write strategy that opens the final
    // name instead (`--inplace`, `--append`, and `--write-devices`'s own
    // implied inplace) wrote through a device the operator never asked to
    // write through. Deciding it here also restores the itemize/stats view:
    // upstream sets `statret = -1` after the removal (generator.c:2612), so the
    // entry reports a creation (`>f+++++++++`, "created files: 1") rather than
    // an update against the node that is no longer there.
    //
    // The existence gate and the size limits run ahead of the removal, so a
    // skipped entry leaves the device standing - the same ordering the directory
    // arm above relies on.
    if existing_metadata.as_ref().is_some_and(|existing| {
        crate::local_copy::device_destination_blocks_regular_file(
            existing,
            context.options().write_devices_enabled(),
        )
    }) && makes_way
    {
        let device_type = existing_metadata.as_ref().map_or_else(
            || metadata.file_type().into(),
            fast_io::EntryMetadata::file_type,
        );
        if !crate::local_copy::clear_device_obstacle(context, destination, relative, device_type)? {
            // upstream: generator.c:2611 `goto cleanup` - this entry is skipped,
            // the rest of the transfer continues, and the run finishes 23.
            return Ok(true);
        }
        // upstream: generator.c:2612-2613 - `statret = -1; stat_errno = ENOENT;`
        destination_previously_existed = false;
        existing_metadata = None;
    }

    // upstream: generator.c:666-667 itemize() - `ITEM_IS_NEW` is decided by
    // the pre-transfer destination stat, which has now settled (including
    // the make-way overrides above). Patch it into the iflags word
    // `begin_batch_file_delta()` already reserved for this file, before any
    // token or `finalize_batch_file_delta()` call reads it. A no-op when
    // batch mode is inactive.
    context.record_batch_is_new(!destination_previously_existed);

    if let Some(skip) = existence_skip {
        existing::record_existence_skip(
            context,
            skip,
            source,
            destination,
            metadata,
            record_path,
            context.sender_options().fake_super_enabled(),
        );
        return Ok(true);
    }

    // upstream: generator.c:2562-2577 recv_generator() - the max-size/min-size
    // filter runs after the "not creating new" (--existing) check at
    // generator.c:2183, so an out-of-range file absent from the destination
    // reports "not creating new file" rather than a size skip.
    //
    // Record the skip as a client event rather than emitting it via `info_log!`
    // so the "%s is over max-size" / "%s is under min-size" notice renders
    // inline in file order during the generator phase, ahead of the final
    // statistics block. Routing an `info_log!` here would drain the notice
    // after the summary (the diagnostic pipeline flushes last), which upstream
    // never does. Return `Ok(false)` regardless so `--prune-empty-dirs`
    // accounting still treats the file as filtered out.
    if let Some(action) = size_skip {
        record_size_skip(
            context,
            source,
            metadata,
            context.sender_options().fake_super_enabled(),
            record_path,
            action,
        );
        return Ok(false);
    }

    // upstream: generator.c:2595-2623 recv_generator() - the remaining entry
    // types of the make-way condition, tested after the size limits. No option
    // keeps a symlink, FIFO or socket under an arriving regular file, so an
    // in-place write can never reach what a symlink points at.
    if let Some(obstacle) = existing_metadata
        .as_ref()
        .filter(|existing| crate::local_copy::link_or_special_blocks_regular_file(existing))
        .map(fast_io::EntryMetadata::file_type)
    {
        if !crate::local_copy::clear_device_obstacle(context, destination, relative, obstacle)? {
            return Ok(true);
        }
        destination_previously_existed = false;
        existing_metadata = None;
        context.record_batch_is_new(true);
    }

    // Dry-run check must precede parent directory preparation: in dry-run mode
    // no filesystem mutations occur, so materializing the parent is
    // unnecessary and would create real directories.
    if mode.is_dry_run() {
        dry_run::handle_dry_run(
            context,
            dry_run::DryRunRequest {
                source,
                destination,
                metadata,
                record_path,
                existing_metadata: existing_metadata.as_ref(),
            },
        )?;
        return Ok(true);
    }

    if !prepare_parent(context, destination)? {
        return Ok(true);
    }

    if existing::handle_update_skip(
        context,
        destination,
        metadata,
        record_path,
        existing_metadata.as_ref(),
    )? {
        return Ok(true);
    }

    // upstream: receiver.c:receive_data() keeps sparse writes active alongside
    // `--preallocate` and `--inplace`: write_sparse() punches holes inside the
    // preallocated / existing extent (guided by preallocated_len) instead of
    // seeking, so those modes still produce sparse output. Append mode is the
    // exception - upstream flips `sparse_files` off during the append pass
    // (receiver.c:1027-1028,1037-1038) so the pre-existing prefix is never hole-punched.
    let use_sparse_writes = context.sparse_enabled() && !context.append_enabled();
    let partial_enabled = context.partial_enabled();
    let inplace_enabled = context.inplace_enabled();
    let checksum_enabled = context.checksum_enabled();
    let size_only_enabled = context.size_only_enabled();
    let ignore_times_enabled = context.ignore_times_enabled();
    let append_allowed = context.append_enabled();
    let append_verify = context.append_verify_enabled();
    let whole_file_enabled = context.whole_file_enabled();
    let compress_enabled = context.compress_enabled();
    let relative_for_link = relative.unwrap_or(record_path);

    // upstream: rsync.c:dest_mode() uses `exists` to apply umask-masked source
    // permissions for new files vs keeping existing permissions for updates.
    metadata_options = metadata_options.with_destination_is_new(!destination_previously_existed);

    let link_outcome = links::process_links(
        context,
        source,
        destination,
        metadata,
        record_path,
        relative_for_link,
        metadata_options.clone(),
        existing_metadata.as_ref(),
        destination_previously_existed,
        file_type,
        size_only_enabled,
        ignore_times_enabled,
        checksum_enabled,
        mode,
        #[cfg(all(unix, feature = "xattr"))]
        preserve_xattrs,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        preserve_acls,
    )?;

    if link_outcome.completed {
        return Ok(true);
    }

    // upstream: generator.c:654-659 - itemize() lights ITEM_REPORT_XATTR only
    // when xattr_diff() finds the destination's attributes differ from the
    // sender's. Capture that here, before the transfer or the metadata apply
    // can write the source attributes onto the destination; comparing after the
    // sync would always report "same" and never report a real drift.
    #[cfg(all(any(unix, windows), feature = "xattr"))]
    let xattrs_changed = preserve_xattrs
        && crate::local_copy::xattrs_differ(
            context.entry_attrs().xattrs.as_ref(),
            destination,
            false,
            context.options().am_root_level(),
            context.filter_program(),
        );
    #[cfg(not(all(any(unix, windows), feature = "xattr")))]
    let xattrs_changed = false;

    let transfer_flags = TransferFlags {
        append_allowed,
        append_verify,
        whole_file_enabled,
        inplace_enabled,
        partial_enabled,
        use_sparse_writes,
        compress_enabled,
        size_only_enabled,
        ignore_times_enabled,
        checksum_enabled,
        #[cfg(all(any(unix, windows), feature = "xattr"))]
        preserve_xattrs,
        xattrs_changed,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        preserve_acls,
        redoing: false,
    };

    execute_transfer(
        context,
        source,
        destination,
        metadata,
        metadata_options,
        record_path,
        existing_metadata.as_ref(),
        destination_previously_existed,
        file_type,
        relative,
        transfer_flags,
        mode,
        link_outcome.copy_source_override,
        link_outcome.reference_basis,
        link_outcome.alt_dest_basis,
    )?;
    Ok(true)
}

/// Makes the parent directory of `destination` ready. Returns `false` when it
/// cannot be used, which has been reported.
fn prepare_parent(context: &mut CopyContext, destination: &Path) -> Result<bool, LocalCopyError> {
    match context.prepare_entry_parent(destination)? {
        EntryParent::Ready => Ok(true),
        EntryParent::Reported => Ok(false),
        // upstream: generator.c:2697-2703 - a stat that fails with ENOENT is a
        // missing file, not an error, so the receiver's own open fails. That
        // failure is reported here without an open: the parent is a symlink
        // that can lead somewhere else by now.
        EntryParent::Refused(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(missing_parent_failure(context, destination, error))
        }
        EntryParent::Refused(error) => {
            report_stat_failure(context, destination, &error);
            Ok(false)
        }
    }
}

/// Reports which size limit, if any, leaves a file of `file_size` bytes out.
///
/// upstream: generator.c:2562-2577 - `--max-size` is tested before `--min-size`.
fn size_limit_skip(context: &CopyContext, file_size: u64) -> Option<LocalCopyAction> {
    if context
        .max_file_size_limit()
        .is_some_and(|limit| file_size > limit)
    {
        Some(LocalCopyAction::SkippedOverMaxSize)
    } else if context
        .min_file_size_limit()
        .is_some_and(|limit| file_size < limit)
    {
        Some(LocalCopyAction::SkippedUnderMinSize)
    } else {
        None
    }
}

/// Records a `--max-size` / `--min-size` skip as a client event.
///
/// Mirrors the `SkippedMissingDestination` recording path so the notice renders
/// inline during the generator phase (before the statistics block) in file
/// order, matching upstream `recv_generator()` which prints the notice via
/// `rprintf(FINFO, ...)` and then `goto cleanup`. upstream: generator.c:2559-2574.
fn record_size_skip(
    context: &mut CopyContext,
    source: &Path,
    metadata: &fs::Metadata,
    fake_super_enabled: bool,
    record_path: &Path,
    action: LocalCopyAction,
) {
    let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
        .virtualize_fake_super(source, fake_super_enabled);
    let total_bytes = Some(metadata_snapshot.len());
    context.record(LocalCopyRecord::new(
        record_path.to_path_buf(),
        action,
        0,
        total_bytes,
        Duration::default(),
        Some(metadata_snapshot),
    ));
}
