//! Copy logic for FIFOs, devices, and symbolic links.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::existence_gate::{DestinationEntry, ExistenceSkip};
use crate::local_copy::{
    CopyContext, CreatedEntryKind, EntryParent, LocalCopyAction, LocalCopyError, LocalCopyMetadata,
    LocalCopyRecord, overrides::create_hard_link, remove_existing_destination,
    remove_source_entry_if_requested, report_link_failure,
};

mod device;
mod fifo;
mod symlink;

pub(crate) use device::copy_device;
pub(crate) use fifo::copy_fifo;
pub(crate) use symlink::{copy_symlink, copy_symlink_immediate, symlink_target_is_safe};
// Outside this module `create_symlink` serves only the non-Unix backup
// fallback: on Unix the backup ladder's SYMLINK tier takes the confined
// operator-path spelling (`fast_io::operator_symlink_confined`) instead.
#[cfg(not(unix))]
pub(crate) use symlink::create_symlink;

/// What the confined `lstat` of a symlink's, device's or special's destination
/// found.
struct DestinationStat {
    /// The entry at the destination, `None` when there is none or it could not
    /// be examined.
    existing: Option<fast_io::EntryMetadata>,
    /// Why the destination could not be examined, for any reason but its
    /// absence. A `--keep-dirlinks` symlink that leaves the destination tree
    /// refuses with `ELOOP`.
    failure: Option<io::Error>,
}

/// Stats the destination of a symlink, device or special through the confined
/// walk.
///
/// A failure is not the entry's error yet: upstream carries on as if nothing
/// were there, and the creation then fails through the same walk. The caller
/// passes it to [`creation_refused`] at the point where it would create.
///
/// upstream: generator.c:1782-1783 recv_generator() - `statret =
/// gen_entry_stat(...)`, a `do_lstat_at()` (syscall.c:2471)
fn destination_stat(context: &CopyContext, destination: &Path) -> DestinationStat {
    let looked_up = if context.entry_parent_pending(destination) {
        None
    } else {
        Some(fast_io::destination_at::symlink_metadata_secure(
            destination,
        ))
    };
    match looked_up {
        None => DestinationStat {
            existing: None,
            failure: context.refused_pending_parent(destination),
        },
        Some(Ok(existing)) => DestinationStat {
            existing: Some(existing),
            failure: None,
        },
        Some(Err(error)) => DestinationStat {
            existing: None,
            failure: (error.kind() != io::ErrorKind::NotFound).then_some(error),
        },
    }
}

/// [`destination_stat`] of a device or special, which folds a `--fake-super`
/// placeholder's `%stat` so that it answers with the type, mode and rdev it
/// stands for.
///
/// upstream: generator.c:1782 gen_entry_stat() -> xattrs.c:1372 x_lstat()
fn special_destination_stat(
    context: &CopyContext,
    destination: &Path,
    fake_super: bool,
) -> Result<DestinationStat, LocalCopyError> {
    let mut stat = destination_stat(context, destination);
    if fake_super && let Some(existing) = stat.existing.take() {
        stat.existing = Some(crate::local_copy::fake_super_destination_stat(
            destination,
            existing,
        )?);
    }
    Ok(stat)
}

/// Settles whether an entry can be created, returning `true` when it cannot:
/// its directory failed, or `failure` is what the confined walk answered for
/// it. The failure is then reported as the failed creation and nothing is
/// backed up, removed or created. A later name of a hard-link group reports
/// the failed `link` first.
///
/// upstream: generator.c:2507-2582 atomic_create() - every step resolves the
/// parent through the same walk as the stat, so the step that creates fails;
/// hlink.c:486-487 `link %s => %s failed`
fn creation_refused(
    context: &mut CopyContext,
    destination: &Path,
    metadata: &fs::Metadata,
    parent: EntryParent,
    failure: Option<io::Error>,
    report: impl FnOnce(&mut CopyContext, &io::Error),
) -> bool {
    let error = match (parent, failure) {
        (EntryParent::Reported, _) => return true,
        (EntryParent::Refused(error), _) | (EntryParent::Ready, Some(error)) => error,
        (EntryParent::Ready, None) => return false,
    };
    if let Some(leader) = context.existing_hard_link_target(metadata) {
        report_link_failure(context, destination, &leader, &error);
    }
    report(context, &error);
    context.register_progress();
    true
}

/// The record of a device or special, typed by its folded source stat so a
/// `--fake-super` placeholder itemizes as the node it stands for, including
/// a hard-link follower that names its leader in `link_target`.
fn special_snapshot(
    metadata: &fs::Metadata,
    source_stat: &fast_io::EntryMetadata,
    link_target: Option<PathBuf>,
) -> LocalCopyMetadata {
    #[cfg(unix)]
    let recorded = Some(::metadata::FakeSuperStat::from_entry_metadata(source_stat));
    #[cfg(not(unix))]
    let recorded = {
        let _ = source_stat;
        None
    };
    LocalCopyMetadata::from_metadata(metadata, link_target)
        .virtualize_fake_super_stat(recorded.as_ref())
}

/// Applies the `--existing` / `--ignore-existing` gate to a symlink, FIFO,
/// socket or device node and records the skip, returning `true` when the entry
/// is skipped.
///
/// upstream: generator.c:1794-1843 recv_generator() - both gates read the
/// destination `lstat` taken before any obstacle removal, so an
/// `--ignore-existing` skip leaves a destination of any type standing and an
/// `--existing` skip never follows a removal. `--existing` asks for `ENOENT`
/// (`stat_errno`), so a stat that failed otherwise skips nothing.
fn skip_by_existence_gate(
    context: &mut CopyContext,
    stat: &DestinationStat,
    record_path: Option<&Path>,
    snapshot: impl FnOnce() -> LocalCopyMetadata,
) -> bool {
    if stat.failure.is_some() {
        return false;
    }
    let entry = DestinationEntry::from_optional(stat.existing.as_ref());
    let Some(skip) = context.existence_skip(false, entry) else {
        return false;
    };
    if let Some(path) = record_path {
        let snapshot = snapshot();
        let action = match skip {
            ExistenceSkip::NotCreatingNew => LocalCopyAction::SkippedMissingDestination,
            ExistenceSkip::Exists => LocalCopyAction::SkippedExisting,
        };
        context.record(LocalCopyRecord::new(
            path.to_path_buf(),
            action,
            0,
            Some(snapshot.len()),
            Duration::default(),
            Some(snapshot),
        ));
    }
    true
}

/// Attempts a `--link-dest` basis hard link, reporting whether it succeeded.
///
/// Returns `Ok(false)` when the destination refuses to create the link, leaving
/// the caller to materialise the entry from the source instead. Upstream treats
/// *any* `do_link_at()` failure that way rather than selecting "cannot
/// hard-link" errnos, because the errno does not carry that distinction:
/// `link(2)` documents `EPERM` both for a filesystem without hard-link support
/// and for an ordinary permission refusal, and FUSE reports `ENOSYS` for the
/// same condition. Failures that are genuinely fatal (`ENOSPC`, `EDQUOT`,
/// `EROFS`) surface again when the caller creates the node, so nothing is
/// silently swallowed.
///
/// upstream: generator.c:1306-1329 try_dests_non() - a failed `do_link_at()`
/// sets `cannot_hardlink = 1; match_level = 2;` and returns `-3`, which makes
/// the caller create the entry, landing where a build without
/// `CAN_HARDLINK_SYMLINK` / `CAN_HARDLINK_SPECIAL` already lands.
fn try_hard_link_basis(
    context: &mut CopyContext,
    basis: &Path,
    destination: &Path,
) -> Result<bool, LocalCopyError> {
    let mut attempted_commit = false;
    loop {
        match create_hard_link(basis, destination) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                remove_existing_destination(destination)?;
                return Ok(create_hard_link(basis, destination).is_ok());
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && context.delay_updates_enabled()
                    && !attempted_commit =>
            {
                context.commit_deferred_update_for(basis)?;
                attempted_commit = true;
            }
            Err(_) => return Ok(false),
        }
    }
}

/// Hard-links a `--link-dest` basis device or special node into place, recording
/// an exact-match `hD`/`hS` itemize row with blank attribute slots.
///
/// Returns `false` when the destination refused the link, so the caller creates
/// the node from the source instead (see [`try_hard_link_basis`]).
///
/// upstream: generator.c:1295-1339 try_dests_non() match_level 3 - the basis is
/// hard-linked via `do_link_at()` and itemized with
/// `ITEM_LOCAL_CHANGE|ITEM_XNAME_FOLLOWS|ITEM_MATCHED` and an empty xname, which
/// log.c:701-744 renders as `h` in position 0 with every attribute slot
/// collapsed to a space because nothing changed relative to the basis.
#[allow(clippy::too_many_arguments)]
pub(super) fn link_special_from_link_dest(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    source_stat: &fast_io::EntryMetadata,
    basis: &Path,
    record_path: Option<&Path>,
    file_type: fs::FileType,
    destination_previously_existed: bool,
    is_device: bool,
) -> Result<bool, LocalCopyError> {
    if !try_hard_link_basis(context, basis, destination)? {
        return Ok(false);
    }

    context.record_hard_link(metadata, destination);
    context.summary_mut().record_hard_link();
    if is_device {
        context.summary_mut().record_device();
    } else {
        context.summary_mut().record_fifo();
    }

    if let Some(path) = record_path {
        let metadata_snapshot = special_snapshot(metadata, source_stat, None);
        let total_bytes = Some(metadata_snapshot.len());
        // The hard-linked node shares the basis inode, so it matches the source
        // exactly: no `with_creation`, empty change-set, so log.c:773-782
        // collapses the attribute slots to spaces (`hD`/`hS` + blank).
        context.record(LocalCopyRecord::new(
            path.to_path_buf(),
            LocalCopyAction::HardLink,
            0,
            total_bytes,
            Duration::default(),
            Some(metadata_snapshot),
        ));
    }

    context.register_created_path(
        destination,
        CreatedEntryKind::HardLink,
        destination_previously_existed,
    );
    context.register_progress();
    remove_source_entry_if_requested(
        context,
        source,
        destination,
        metadata,
        record_path,
        file_type,
    )?;
    Ok(true)
}
