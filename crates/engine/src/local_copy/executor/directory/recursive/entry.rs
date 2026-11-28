//! Single planned entry processing during directory recursion.
//!
//! Dispatches each [`PlannedEntry`] to the appropriate copy handler based on
//! its [`EntryAction`]. Mirrors the per-entry dispatch in upstream
//! `generator.c:recv_generator()`.
use std::path::{Path, PathBuf};

use logging::info_log;

use crate::local_copy::{
    CopyContext, LocalCopyError, copy_device, copy_fifo, copy_file, copy_symlink,
};

use super::super::super::non_empty_path;
use super::super::super::transcode_filename_component;
use super::super::planner::{EntryAction, PlannedEntry};
use super::batch::{ListedEntry, capture_batch_file_entry, itemize_batch_entry};
use super::copy_directory_recursive;
use crate::local_copy::batch_order::{Follower, WaitingMember};

/// Processes a single planned entry during directory recursion.
///
/// This handles all entry types: directories, files, symlinks, FIFOs, and devices.
/// Returns `true` if this entry should count as "kept" for pruning purposes.
///
/// `target_buf` is a reusable buffer pre-seeded with the destination directory
/// path. Each call pushes the entry name, uses the resulting path, then pops it
/// back, avoiding a per-entry `PathBuf` allocation from `Path::join`.
pub(super) fn process_planned_entry(
    context: &mut CopyContext,
    planned: &mut PlannedEntry<'_>,
    target_buf: &mut PathBuf,
    ensure_directory: &mut impl FnMut(&mut CopyContext) -> Result<(), LocalCopyError>,
    root_device: Option<u64>,
) -> Result<bool, LocalCopyError> {
    let attrs = std::mem::take(&mut planned.attrs);
    let listed = planned.listed.take();
    let planned = &*planned;
    let entry_metadata = planned.metadata();
    let record_relative = non_empty_path(planned.relative.as_path());

    // Handle skip actions first (no directory creation, batch capture, or
    // target-path computation needed).
    match planned.action {
        EntryAction::SkipExcluded => return Ok(false),
        EntryAction::SkipNonRegular => {
            if entry_metadata.file_type().is_symlink() {
                context.summary_mut().record_symlink_total();
            }
            context.record_skipped_non_regular(record_relative);
            // upstream: flist.c:flist_sort_and_clean() prunes empty dirs against
            // the built flist, which still holds non-regular entries (symlinks,
            // FIFOs, devices) even when their preservation flag (-l/-D) is off.
            // The generator only skips transferring them later
            // (generator.c:2109-2114 "skipping non-regular file"), so the entry
            // still reprieves its parent directory from pruning and the (empty)
            // parent is created. Ensure the directory exists and count it as
            // kept so `--prune-empty-dirs` does not over-prune the parent.
            ensure_directory(context)?;
            return Ok(true);
        }
        EntryAction::SkipMountPoint => {
            // upstream: flist.c:1722-1725 - INFO_GTE(MOUNT, 1) gates
            // `rprintf(FINFO, "[%s] skipping mount-point dir %s", who_am_i(), thisname)`
            // when `--one-file-system` (`-xx`) prunes a cross-device directory.
            // The role prefix (`[sender]`) is added downstream by the renderer.
            info_log!(
                Mount,
                1,
                "skipping mount-point dir {}",
                planned.entry.path.display()
            );
            context.record_skipped_mount_point(record_relative);
            return Ok(false);
        }
        _ => {}
    }

    // upstream: flist.c:2004-2027 (sender) + flist.c:1062-1076 (receiver) -
    // the receiver opens the file with the iconv-converted name. For
    // local-copy the two contexts compose to LOCAL -> REMOTE; apply that
    // transcoding here before joining onto the destination directory.
    let file_name = &planned.entry.file_name;
    let dest_name = transcode_filename_component(file_name, context.options().iconv());
    target_buf.push(Path::new(&*dest_name));

    context.set_entry_attrs(attrs);
    let result = dispatch_copy_action(
        context,
        planned,
        listed,
        target_buf,
        entry_metadata,
        record_relative,
        ensure_directory,
        root_device,
    );

    target_buf.pop();
    context.take_entry_attrs();
    result
}

/// Dispatches the copy action for a planned entry after the target path
/// has been pushed onto `target_buf`. Extracted so that the caller can
/// unconditionally pop the buffer regardless of success or failure.
#[allow(clippy::too_many_arguments)]
fn dispatch_copy_action(
    context: &mut CopyContext,
    planned: &PlannedEntry<'_>,
    listed: Option<ListedEntry>,
    target_buf: &mut Path,
    entry_metadata: &std::fs::Metadata,
    record_relative: Option<&Path>,
    ensure_directory: &mut impl FnMut(&mut CopyContext) -> Result<(), LocalCopyError>,
    root_device: Option<u64>,
) -> Result<bool, LocalCopyError> {
    // upstream: flist.c:3618-3636 flist_sort_and_clean() - a later duplicate
    // name in the merged multi-source list is dropped ("Otherwise keep the
    // first one"): the first operand's copy wins and the duplicate is neither
    // transferred, itemized, counted, nor batch-captured. oc walks each
    // operand separately, so a later operand's non-directory entry landing on
    // an already-produced destination is skipped here. Same-named directories
    // are NOT skipped: their contents merge, exactly as upstream keeps the
    // one merged directory entry. Returns kept=true - the destination entry
    // exists (the first operand's copy), so the parent is not empty for
    // `--prune-empty-dirs`.
    if !matches!(planned.action, EntryAction::CopyDirectory)
        && !context.claim_destination(target_buf)
    {
        return Ok(true);
    }

    // All copy actions share: ensure parent directory exists + capture to batch
    ensure_directory(context)?;
    let source = planned.entry.path.as_path();
    if let Some(listed) = listed {
        itemize_batch_entry(context, target_buf, listed, planned.entry.readdir_index);
    } else if let Some(rel_path) = record_relative {
        capture_batch_file_entry(
            context,
            source,
            target_buf,
            rel_path,
            entry_metadata,
            false,
            planned.entry.readdir_index,
        )?;
    }
    let relative = Some(planned.relative.as_path());

    match planned.action {
        EntryAction::CopyDirectory => copy_directory_recursive(
            context,
            source,
            target_buf,
            entry_metadata,
            relative,
            root_device,
        ),
        EntryAction::CopyFile | EntryAction::CopyDeviceAsFile => copy_group_member(
            context,
            source,
            target_buf,
            entry_metadata,
            relative,
            record_relative,
        ),
        EntryAction::CopySymlink => {
            let metadata_options = context.metadata_options();
            copy_symlink(
                context,
                source,
                target_buf,
                entry_metadata,
                &metadata_options,
                relative,
            )?;
            Ok(true)
        }
        EntryAction::CopyFifo => {
            let metadata_options = context.metadata_options();
            copy_fifo(
                context,
                source,
                target_buf,
                entry_metadata,
                &metadata_options,
                relative,
            )?;
            Ok(true)
        }
        EntryAction::CopyDevice => {
            let metadata_options = context.metadata_options();
            copy_device(
                context,
                source,
                target_buf,
                entry_metadata,
                &metadata_options,
                relative,
            )?;
            Ok(true)
        }
        // Skip variants already handled above
        EntryAction::SkipExcluded | EntryAction::SkipNonRegular | EntryAction::SkipMountPoint => {
            unreachable!()
        }
    }
}

/// The confined destination `lstat` for a hard-link group member:
/// `Some(None)` when the name is missing, `None` on any other error, which
/// the member's copy then meets and reports itself.
fn member_destination_stat(destination: &Path) -> Option<Option<fast_io::EntryMetadata>> {
    match fast_io::destination_at::symlink_metadata(destination) {
        Ok(stat) => Some(Some(stat)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// Copies a member handled in this step, reusing the stat its check took.
/// A parked member never comes here: its link later stats afresh.
fn copy_checked_member(
    context: &mut CopyContext,
    destination_stat: Option<Option<fast_io::EntryMetadata>>,
    source: &Path,
    destination: &Path,
    metadata: &std::fs::Metadata,
    relative: Option<&Path>,
) -> Result<bool, LocalCopyError> {
    if let Some(stat) = destination_stat {
        context.hand_member_destination_stat(destination, stat);
    }
    let copied = copy_file(context, source, destination, metadata, relative);
    context.drop_member_destination_stat();
    copied
}

/// Copies one regular file that may belong to a hard-link group: parked,
/// linked, or processed as the generator decides for it.
///
/// upstream: generator.c:1980-1982 hard_link_check(), generator.c:2253-2259
fn copy_group_member(
    context: &mut CopyContext,
    source: &Path,
    target_buf: &Path,
    entry_metadata: &std::fs::Metadata,
    relative: Option<&Path>,
    record_relative: Option<&Path>,
) -> Result<bool, LocalCopyError> {
    use protocol::flist::HardLinkStep;
    // A processed file's NDX + iflags + sum_head preamble goes to the batch
    // delta buffer ahead of its token data (begin_batch_file_delta).
    // Only a group member's step reads the destination, so other files cost
    // no lstat; a member's copy in this step reuses the one taken here.
    let member = context.batch_hlink_is_member();
    let destination_stat = if member {
        member_destination_stat(target_buf)
    } else {
        None
    };
    let exists = member
        && (matches!(destination_stat, Some(Some(_)))
            || crate::local_copy::executor::hard_link_member_has_basis(
                context,
                target_buf,
                record_relative,
                entry_metadata,
            ));
    match context.batch_hlink_step(target_buf, exists) {
        Some(HardLinkStep::Park | HardLinkStep::Join) => {
            // upstream: generator.c:2255-2257 and hlink.c:336-353 -
            // the member is left until a member carrying the group's
            // data finishes; nothing is created for it yet.
            let attrs = context.take_entry_attrs();
            context.wait_batch_hlink_member(WaitingMember {
                source: source.to_path_buf(),
                destination: target_buf.to_path_buf(),
                metadata: entry_metadata.clone(),
                relative: relative.map(Path::to_path_buf),
                attrs,
                follower: Follower::default(),
            });
            Ok(true)
        }
        Some(HardLinkStep::Link { to }) => {
            let copied = context.without_batch_capture(|context| {
                copy_checked_member(
                    context,
                    destination_stat,
                    source,
                    target_buf,
                    entry_metadata,
                    relative,
                )
            })?;
            context.record_batch_hlink_linked(to)?;
            Ok(copied)
        }
        Some(HardLinkStep::Process) => {
            context.begin_batch_file_delta()?;
            let linked = context.summary().hard_links_created();
            let copied = copy_checked_member(
                context,
                destination_stat,
                source,
                target_buf,
                entry_metadata,
                relative,
            )?;
            // The live copy linked this member to one copied earlier,
            // so its data comes from the source here.
            if context.summary().hard_links_created() > linked {
                context.record_batch_from_source(source, entry_metadata)?;
            }
            context.note_batch_hlink_processed();
            Ok(copied)
        }
        None => {
            context.begin_batch_file_delta()?;
            let copied = copy_file(context, source, target_buf, entry_metadata, relative)?;
            context.keep_batch_hlink_member(None);
            Ok(copied)
        }
    }
}

/// Links the hardlink members whose group's data is now in place: after the
/// entry at traversal index `after`, or every member left at the end of the
/// walk. Each is copied as the walk would copy it, which links it to the
/// member that carries the data.
///
/// upstream: hlink.c:510-570 finish_hard_link(), via generator.c:2906
/// check_for_finished_files() and generator.c:2932-2937
pub(crate) fn link_waiting_hard_links(
    context: &mut CopyContext,
    after: Option<usize>,
) -> Result<(), LocalCopyError> {
    let walked = context.batch_entry_index();
    for (carrier, member) in context.take_batch_hlinks_to_link(after.is_none()) {
        let WaitingMember {
            source,
            destination,
            metadata,
            relative,
            attrs,
            follower,
        } = member;
        context.resume_batch_hlink_member(follower);
        context.set_entry_attrs(attrs);
        #[cfg(test)]
        before_waiting_link(&destination);
        let result = context.without_batch_capture(|context| {
            copy_file(
                context,
                &source,
                &destination,
                &metadata,
                relative.as_deref(),
            )
        });
        context.take_entry_attrs();
        result?;
        context.record_batch_hlink_follower(carrier, after)?;
    }
    context.resume_batch_entry_index(walked);
    Ok(())
}

/// What a test runs just before a parked member is linked.
#[cfg(test)]
pub(crate) type WaitingLinkHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    static BEFORE_WAITING_LINK: std::cell::RefCell<Option<WaitingLinkHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Sets what this thread runs just before each parked member is linked.
#[cfg(test)]
pub(crate) fn set_before_waiting_link(hook: Option<WaitingLinkHook>) {
    BEFORE_WAITING_LINK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(test)]
fn before_waiting_link(destination: &Path) {
    BEFORE_WAITING_LINK.with(|cell| {
        if let Some(hook) = cell.borrow_mut().as_mut() {
            hook(destination);
        }
    });
}
