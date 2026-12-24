//! Device node (block and character) copy with hard-link deduplication.
//!
//! Recreates block and character device nodes at the destination using
//! `mknod(2)`, with optional hard-link deduplication to earlier devices.
//!
//! upstream: receiver.c - device node handling, syscall.c:do_mknod()

use crate::local_copy::report_link_failure;
use crate::local_copy::report_mknod_failure;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::link_special_from_link_dest;
#[cfg(all(any(unix, windows), feature = "acl"))]
use crate::local_copy::apply_source_acls_if_requested;
use crate::local_copy::remove_existing_destination;
#[cfg(all(unix, feature = "xattr"))]
use crate::local_copy::sync_xattrs_if_requested;
use crate::local_copy::{
    CopyContext, CreatedEntryKind, LocalCopyAction, LocalCopyChangeSet, LocalCopyError,
    LocalCopyMetadata, LocalCopyRecord, overrides::create_hard_link,
    remove_source_entry_if_requested,
};
#[cfg(unix)]
use ::metadata::create_device_node_with_fake_super;
use ::metadata::{MetadataOptions, apply_file_metadata_with_options};

/// Copies a device node (block or character) from source to destination.
///
/// Handles hard-link deduplication, `--existing`, directory replacement via
/// `--force`, backup, and dry-run mode.
/// upstream: receiver.c - device node handling
pub(crate) fn copy_device(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: &MetadataOptions,
    relative: Option<&Path>,
) -> Result<(), LocalCopyError> {
    context.enforce_timeout()?;
    let mode = context.mode();
    let file_type = metadata.file_type();
    // upstream: flist.c make_file() -> xattrs.c:1372 x_lstat() - a
    // --fake-super placeholder stands for the device its %stat records.
    let source_stat = crate::local_copy::fake_super_source_stat(
        source,
        metadata,
        context.sender_options().fake_super_enabled(),
    )?;
    #[cfg(all(unix, feature = "xattr"))]
    let preserve_xattrs = context.xattrs_enabled();
    #[cfg(all(any(unix, windows), feature = "acl"))]
    let preserve_acls = context.acls_enabled();
    #[cfg(not(all(unix, feature = "xattr")))]
    let _ = context;
    #[cfg(not(all(any(unix, windows), feature = "acl")))]
    let _ = mode;

    let record_path = relative
        .map(Path::to_path_buf)
        .or_else(|| destination.file_name().map(PathBuf::from));

    context.summary_mut().record_device_total();

    if context.list_only_enabled() {
        if let Some(path) = record_path {
            context.record_listed_entry(path, LocalCopyAction::DeviceCopied, metadata, None);
        }
        return Ok(());
    }

    // upstream: generator.c:608-613 / 563-569 - a replace itemize reports
    // ITEM_REPORT_XATTR / ITEM_REPORT_ACL when those features are active and the
    // basis differs. Mirror the enabled flags across all platforms so the
    // recreate change-set is derivable without cfg branching at the record site.
    // upstream: generator.c:608-613 - itemize() lights ITEM_REPORT_XATTR from
    // xattr_diff(), not from `preserve_xattrs`. Compare here, before the node is
    // unlinked and recreated, so the diff sees the destination that the row
    // reports against.
    #[cfg(all(unix, feature = "xattr"))]
    let itemize_xattrs = preserve_xattrs
        && crate::local_copy::xattrs_differ(
            context.entry_attrs().xattrs.as_ref(),
            destination,
            false,
            context.options().am_root_level(),
            context.filter_program(),
        );
    #[cfg(not(all(unix, feature = "xattr")))]
    let itemize_xattrs = false;
    #[cfg(all(any(unix, windows), feature = "acl"))]
    let itemize_acls = preserve_acls;
    #[cfg(not(all(any(unix, windows), feature = "acl")))]
    let itemize_acls = false;

    let stat = super::special_destination_stat(
        context,
        destination,
        metadata_options.fake_super_enabled(),
    )?;
    if super::skip_by_existence_gate(context, &stat, record_path.as_deref(), || {
        LocalCopyMetadata::from_metadata(metadata, None)
    }) {
        return Ok(());
    }
    let super::DestinationStat {
        existing: mut existing_metadata,
        failure: stat_failure,
    } = stat;
    let destination_previously_existed = existing_metadata.is_some();

    if existing_metadata
        .as_ref()
        .is_some_and(|existing| existing.file_type().is_dir())
    {
        // upstream: generator.c:2512-2526 atomic_create() - `dir_in_the_way`
        // forces `skip_atomic`, so a directory obstacle takes the
        // `delete_item()` arm whether or not --backup is set, and `del_opts`
        // carries DEL_RECURSE only under --delete/--force. That flag selects
        // the RECURSION, not the removal: an empty directory is rmdir'd and the
        // device node placed with no options at all, and a populated one is
        // refused out loud at exit 23. Upstream never aborts the run for an
        // obstacle, so there is no argument error here.
        let recurse = context.force_replacements_enabled() || context.options().delete_extraneous();
        if !crate::local_copy::clear_directory_obstacle(
            context,
            destination,
            relative,
            recurse,
            crate::local_copy::MakeWayFor::Device,
        )? {
            // upstream: generator.c:2526 `return 0` - atomic_create() creates
            // nothing, the caller skips this entry, and the run finishes 23.
            return Ok(());
        }
        existing_metadata = None;
    }

    // upstream: generator.c:2089-2092 - a device whose destination already
    // holds another device (same FT_DEVICE bucket) is recreated rather than
    // treated as new; quick_check_ok() (generator.c:674-679) compares st_rdev
    // to decide. Snapshot the existing device and its rdev-difference before
    // removal so the itemize change-set renders `cDc.T.` for a replace instead
    // of `cD+++++++++` for a genuine create. A non-device existing entry
    // (regular file, symlink) matches upstream's statret = -1 path and stays a
    // fresh creation.
    #[cfg(unix)]
    let (replaced_device, replaced_content_differs) =
        match existing_metadata.as_ref().filter(|existing| {
            let existing_type = existing.file_type();
            existing_type.is_block_device() || existing_type.is_char_device()
        }) {
            Some(existing) => (
                Some(existing.clone()),
                source_stat.rdev() != existing.rdev(),
            ),
            None => (None, false),
        };
    #[cfg(not(unix))]
    let (replaced_device, replaced_content_differs): (Option<fast_io::EntryMetadata>, bool) =
        (None, false);

    // hard-link dedupe source (from earlier copies)
    let mut existing_hard_link_target = context.existing_hard_link_target(metadata);

    let parent = context.prepare_entry_parent(destination)?;
    if !mode.is_dry_run()
        && super::creation_refused(
            context,
            destination,
            metadata,
            parent,
            stat_failure,
            |context, error| report_mknod_failure(context, destination, error),
        )
    {
        return Ok(());
    }

    if mode.is_dry_run() {
        if existing_hard_link_target.is_some() {
            context.summary_mut().record_hard_link();
        } else {
            context.summary_mut().record_device();
        }

        if let Some(path) = &record_path {
            let metadata_snapshot = super::special_snapshot(metadata, &source_stat, None);
            let total_bytes = Some(metadata_snapshot.len());
            let action = if existing_hard_link_target.is_some() {
                LocalCopyAction::HardLink
            } else {
                LocalCopyAction::DeviceCopied
            };
            let record = LocalCopyRecord::new(
                path.clone(),
                action.clone(),
                0,
                total_bytes,
                Duration::default(),
                Some(metadata_snapshot),
            );
            // upstream: generator.c:621 itemize() sets ITEM_IS_NEW (statret < 0)
            // so log.c:768-772 fills slots 2-10 with `+` for a device the
            // receiver newly materialises. A device replacing another device is
            // itemized as a local change (`cDc.T.`) instead; the generator runs
            // itemize() even under --dry-run.
            let record = if matches!(action, LocalCopyAction::DeviceCopied)
                && let Some(existing) = replaced_device.as_ref()
            {
                let change_set = LocalCopyChangeSet::for_recreated_device(
                    &source_stat,
                    existing,
                    metadata_options,
                    context.options().modify_window(),
                    replaced_content_differs,
                    itemize_xattrs,
                    itemize_acls,
                );
                record.with_creation(false).with_change_set(change_set)
            } else {
                record.with_creation(!destination_previously_existed)
            };
            context.record(record);
        }

        context.register_progress();
        remove_source_entry_if_requested(
            context,
            source,
            destination,
            metadata,
            record_path.as_deref(),
            file_type,
        )?;
        return Ok(());
    }

    // upstream: generator.c:2073-2096 + quick_check_ok (generator.c:713
    // compares st_rdev) - a device whose destination already holds a device
    // (the one FT_DEVICE bucket, block or char) with the SAME rdev is applied
    // in place via set_file_attrs and itemized `iflags=0` (`.D...`), never
    // removed and recreated. A differing rdev falls through to the
    // atomic_create recreate below. Mirror that (as symlink.rs does for a same-target symlink)
    // so a metadata-only change is a `.D` MetadataReused, not a `cD` recreate.
    #[cfg(unix)]
    {
        if existing_hard_link_target.is_none()
            && let Some(existing) = replaced_device.as_ref()
            && !replaced_content_differs
        {
            let attrs = apply_file_metadata_with_options(destination, metadata, metadata_options);
            context.settle_set_file_attrs("generator", attrs)?;
            // A placeholder source carries its own record, which the
            // attribute step does not know about.
            // upstream: rsync.c set_file_attrs() -> xattrs.c set_stat_xattr()
            #[cfg(feature = "xattr")]
            crate::local_copy::store_effective_fake_super_if_requested(
                metadata_options,
                context.sender_options().fake_super_enabled(),
                source,
                destination,
                metadata,
            )?;
            #[cfg(feature = "xattr")]
            sync_xattrs_if_requested(
                preserve_xattrs,
                mode,
                context.entry_attrs().xattrs.as_ref(),
                destination,
                true,
                context.filter_program(),
                Some(context.destination_root()),
                context.options().am_root_level(),
            )?;
            #[cfg(feature = "acl")]
            apply_source_acls_if_requested(
                preserve_acls,
                context.options().fake_super_sides(),
                mode,
                source,
                context.entry_attrs(),
                destination,
                true,
                Some(context.destination_root()),
            )?;
            context.record_hard_link(metadata, destination);

            if let Some(path) = &record_path {
                // upstream: generator.c:2096 itemize(..., 0, ...) - a
                // quick-check-ok device sets no ITEM_LOCAL_CHANGE / ITEM_IS_NEW,
                // only the attribute report bits, so the row renders `.D...p...`.
                let change_set = LocalCopyChangeSet::for_file(
                    &source_stat,
                    Some(existing),
                    metadata_options,
                    true,
                    false,
                    false,
                    false,
                    context.options().modify_window(),
                );
                let metadata_snapshot = super::special_snapshot(metadata, &source_stat, None);
                let total_bytes = Some(metadata_snapshot.len());
                context.record(
                    LocalCopyRecord::new(
                        path.clone(),
                        LocalCopyAction::MetadataReused,
                        0,
                        total_bytes,
                        Duration::default(),
                        Some(metadata_snapshot),
                    )
                    .with_change_set(change_set),
                );
            }

            context.register_progress();
            remove_source_entry_if_requested(
                context,
                source,
                destination,
                metadata,
                record_path.as_deref(),
                file_type,
            )?;
            return Ok(());
        }
    }

    if let Some(existing) = existing_metadata.take() {
        // upstream: generator.c:2521 atomic_create() - `make_backup(fname,
        // skip_atomic)` with `skip_atomic` false here, so the hard-link tier
        // runs before the rename.
        context.backup_existing_entry(
            destination,
            relative,
            existing.file_type(),
            false,
            "generator",
        )?;
        remove_existing_destination(destination)?;
    }

    // upstream: generator.c:1242-1353 try_dests_non() - a `--link-dest` basis
    // device matching the source (same FT_DEVICE bucket, same st_rdev, unchanged
    // attrs) is hard-linked into place and itemized `hD` + blank rather than
    // recreated. Only applies when creating fresh (no device is being replaced).
    if !destination_previously_existed {
        let link_relative = relative
            .or(record_path.as_deref())
            .unwrap_or_else(|| Path::new(""));
        if !link_relative.as_os_str().is_empty()
            && let Some(basis) =
                context.link_dest_special_target(link_relative, &source_stat, metadata_options)?
        {
            // A destination that refuses the link falls through to creating the
            // device node from the source, as upstream's `-3` return does.
            if link_special_from_link_dest(
                context,
                source,
                destination,
                metadata,
                &source_stat,
                &basis,
                record_path.as_deref(),
                file_type,
                destination_previously_existed,
                true,
            )? {
                return Ok(());
            }
        }
    }

    // try to materialise as hard link to an earlier device we created
    if let Some(link_source) = existing_hard_link_target.take() {
        // upstream: log.c:760-774 - the `%L` field renders ` => leader` for a
        // hard-linked non-symlink. Capture the leader's destination-relative
        // path before the match may move `link_source` back on EXDEV so the
        // itemize row can emit `hD+++++++++ alias => leader`.
        let leader_display = link_source
            .strip_prefix(context.destination_root())
            .ok()
            .map(std::path::Path::to_path_buf);
        match create_hard_link(&link_source, destination) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                remove_existing_destination(destination)?;
                if let Err(link_error) = create_hard_link(&link_source, destination) {
                    // upstream: hlink.c:500-501 - rsyserr(FERROR_XFER, errno,
                    // "link %s => %s failed", ...) and the entry is skipped.
                    report_link_failure(context, destination, &link_source, &link_error);
                    context.register_progress();
                    return Ok(());
                }
            }
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(code) if code == crate::local_copy::CROSS_DEVICE_ERROR_CODE
                ) =>
            {
                // fall back to creating device below
                existing_hard_link_target = Some(link_source);
            }
            Err(error) => {
                report_link_failure(context, destination, &link_source, &error);
                context.register_progress();
                return Ok(());
            }
        }

        if existing_hard_link_target.is_none() {
            let attrs = apply_file_metadata_with_options(destination, metadata, metadata_options);
            context.settle_set_file_attrs("generator", attrs)?;
            // The follower shares the leader's inode, so the attribute step's
            // record of the placeholder's own stat would replace the device's.
            // upstream: hlink.c finish_hard_link() -> rsync.c set_file_attrs()
            // -> xattrs.c set_stat_xattr() with the follower's flist stat.
            #[cfg(all(unix, feature = "xattr"))]
            if metadata_options.fake_super_enabled() {
                store_fake_super_for_local_metadata(destination, &source_stat)?;
            }
            #[cfg(all(unix, feature = "xattr"))]
            sync_xattrs_if_requested(
                preserve_xattrs,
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
                preserve_acls,
                context.options().fake_super_sides(),
                mode,
                source,
                context.entry_attrs(),
                destination,
                true,
                Some(context.destination_root()),
            )?;

            context.record_hard_link(metadata, destination);
            context.summary_mut().record_hard_link();
            if let Some(path) = &record_path {
                let leader_display =
                    leader_display.filter(|relative| relative.as_path() != path.as_path());
                let metadata_snapshot =
                    super::special_snapshot(metadata, &source_stat, leader_display);
                let total_bytes = Some(metadata_snapshot.len());
                context.record(
                    LocalCopyRecord::new(
                        path.clone(),
                        LocalCopyAction::HardLink,
                        0,
                        total_bytes,
                        Duration::default(),
                        Some(metadata_snapshot),
                    )
                    // upstream: hlink.c:246-249 itemize(..., ITEM_LOCAL_CHANGE, ...)
                    // ORs in ITEM_IS_NEW when the destination did not exist, so a
                    // freshly hard-linked device alias renders `hD+++++++++`.
                    .with_creation(!destination_previously_existed),
                );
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
                record_path.as_deref(),
                file_type,
            )?;
            return Ok(());
        }
    }

    // On non-Unix targets the receiver cannot materialise a device node, so
    // the post-creation bookkeeping is skipped rather than recording a
    // success for an inode that was never written.
    #[cfg(not(unix))]
    {
        let _ = (metadata_options, destination_previously_existed);
        logging::escape::eprint_terminal_line(&format_skip_device_message(destination));
        if let Some(path) = &record_path {
            let metadata_snapshot = super::special_snapshot(metadata, &source_stat, None);
            let total_bytes = Some(metadata_snapshot.len());
            context.record(LocalCopyRecord::new(
                path.clone(),
                LocalCopyAction::SkippedNonRegular,
                0,
                total_bytes,
                Duration::default(),
                Some(metadata_snapshot),
            ));
        }
        context.register_progress();
    }

    #[cfg(unix)]
    {
        // create the actual device node, or a 0600 placeholder when
        // --fake-super is active (mirrors upstream
        // syscall.c:do_mknod()'s am_root < 0 branch).
        let fake_super = metadata_options.fake_super_enabled();
        if let Err(error) = create_device_node_with_fake_super(destination, metadata, fake_super) {
            // upstream: generator.c:2564-2565 - rsyserr(FERROR_XFER, e,
            // "mknod %s failed", ...) and the entry is skipped.
            report_mknod_failure(context, destination, &error.into_parts().2);
            context.register_progress();
            return Ok(());
        }

        context.register_created_path(
            destination,
            CreatedEntryKind::Device,
            destination_previously_existed,
        );

        let attrs = apply_file_metadata_with_options(destination, metadata, metadata_options);
        context.settle_set_file_attrs("generator", attrs)?;
        #[cfg(feature = "xattr")]
        sync_xattrs_if_requested(
            preserve_xattrs,
            mode,
            context.entry_attrs().xattrs.as_ref(),
            destination,
            true,
            context.filter_program(),
            Some(context.destination_root()),
            context.options().am_root_level(),
        )?;
        #[cfg(feature = "acl")]
        apply_source_acls_if_requested(
            preserve_acls,
            context.options().fake_super_sides(),
            mode,
            source,
            context.entry_attrs(),
            destination,
            true,
            Some(context.destination_root()),
        )?;

        // Under fake-super, capture the would-be device's mode/uid/gid/rdev
        // in the rsync.%stat xattr so the destination can be restored later.
        // This is the read-side complement of `apply_ownership_via_fake_super`
        // for the local-copy path, where we have a full `fs::Metadata` rather
        // than a wire-protocol `FileEntry`.
        // upstream: xattrs.c:set_stat_xattr() under am_root < 0
        #[cfg(feature = "xattr")]
        if metadata_options.fake_super_enabled() {
            store_fake_super_for_local_metadata(destination, &source_stat)?;
        }

        context.record_hard_link(metadata, destination);
        context.summary_mut().record_device();

        if let Some(path) = &record_path {
            let metadata_snapshot = super::special_snapshot(metadata, &source_stat, None);
            let total_bytes = Some(metadata_snapshot.len());
            let record = LocalCopyRecord::new(
                path.clone(),
                LocalCopyAction::DeviceCopied,
                0,
                total_bytes,
                Duration::default(),
                Some(metadata_snapshot),
            );
            let record = if let Some(existing) = replaced_device.as_ref() {
                // upstream: generator.c:2132-2137 - a device replacing another
                // device of the same FT_DEVICE bucket recreates it and itemizes
                // via ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE (`cDc.T.`), not
                // ITEM_IS_NEW. Derive the change-set from the rdev comparison.
                let change_set = LocalCopyChangeSet::for_recreated_device(
                    &source_stat,
                    existing,
                    metadata_options,
                    context.options().modify_window(),
                    replaced_content_differs,
                    itemize_xattrs,
                    itemize_acls,
                );
                record.with_creation(false).with_change_set(change_set)
            } else {
                // upstream: generator.c:621 itemize() sets ITEM_IS_NEW
                // (statret < 0) so log.c:768-772 fills slots 2-10 with `+` for a
                // device the receiver newly materialises via do_mknod(). A
                // non-device existing entry hits upstream's statret = -1 path and
                // is likewise itemized as new.
                record.with_creation(true)
            };
            context.record(record);
        }

        context.register_progress();
        remove_source_entry_if_requested(
            context,
            source,
            destination,
            metadata,
            record_path.as_deref(),
            file_type,
        )?;
    }
    Ok(())
}

/// Builds the skip-with-warn message for a device entry the Windows receiver
/// cannot materialise.
///
/// Exposed for regression tests so they can assert the wording without
/// capturing stderr. Design note: `docs/design/windows-device-file-strategy.md`.
#[cfg(not(unix))]
pub(crate) fn format_skip_device_message(destination: &Path) -> String {
    format!(
        "skipping device entry \"{path}\": Windows targets cannot create device nodes [receiver]",
        path = destination.display(),
    )
}

/// Stores the would-be device/special metadata in the `rsync.%stat` xattr.
///
/// Encodes mode (with `S_IFMT` bits), uid, gid, and rdev so a later
/// fake-super read can faithfully reconstruct the original node.
/// upstream: xattrs.c:set_stat_xattr()
#[cfg(all(unix, feature = "xattr"))]
fn store_fake_super_for_local_metadata(
    destination: &Path,
    source_stat: &fast_io::EntryMetadata,
) -> Result<(), LocalCopyError> {
    use ::metadata::{FakeSuperStat, store_fake_super};

    let stat = FakeSuperStat::from_entry_metadata(source_stat);
    store_fake_super(destination, &stat).map_err(|error| {
        LocalCopyError::io(
            "store fake-super metadata",
            destination.to_path_buf(),
            error,
        )
    })
}
