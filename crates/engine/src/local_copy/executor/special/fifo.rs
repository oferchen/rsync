//! FIFO (named pipe) copy with hard-link deduplication.
//!
//! Recreates FIFOs at the destination using `mkfifo(3)`, with optional
//! hard-link deduplication to earlier FIFOs.
//!
//! upstream: receiver.c - FIFO handling, syscall.c:do_mknod()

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
use ::metadata::{
    MetadataOptions, apply_file_metadata_if_changed, apply_file_metadata_with_options,
};

/// Copies a FIFO (named pipe) from source to destination.
///
/// Handles hard-link deduplication, `--existing`, directory replacement via
/// `--force`, backup, and dry-run mode.
/// upstream: receiver.c - FIFO handling
pub(crate) fn copy_fifo(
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
    // --fake-super placeholder stands for the FIFO or socket its %stat records.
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

    context.summary_mut().record_fifo_total();

    if context.list_only_enabled() {
        if let Some(path) = record_path {
            context.record_listed_entry(path, LocalCopyAction::FifoCopied, metadata, None);
        }
        return Ok(());
    }

    // upstream: generator.c:608-613 / 563-569 - a replace itemize reports
    // ITEM_REPORT_XATTR / ITEM_REPORT_ACL when those features are active and the
    // basis differs. Surface the enabled flags on all platforms so the recreate
    // change-set is derivable without cfg branching at the record site.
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
        // FIFO or socket placed with no options at all, and a populated one is
        // refused out loud at exit 23. Upstream never aborts the run for an
        // obstacle, so there is no argument error here.
        let recurse = context.force_replacements_enabled() || context.options().delete_extraneous();
        if !crate::local_copy::clear_directory_obstacle(
            context,
            destination,
            relative,
            recurse,
            crate::local_copy::MakeWayFor::Special,
        )? {
            // upstream: generator.c:2526 `return 0` - atomic_create() creates
            // nothing, the caller skips this entry, and the run finishes 23.
            return Ok(());
        }
        existing_metadata = None;
    }

    // upstream: generator.c:2089-2092 - a special file (FIFO/socket) whose
    // destination already holds another special of the same FT_SPECIAL bucket is
    // recreated rather than treated as new; quick_check_ok() (generator.c:670-673)
    // compares the `_S_IFMT` bits (FIFO vs socket). Snapshot the existing special
    // and whether its type differs before removal so the itemize change-set can
    // render `cSc.T.` for a differing replace instead of `cS+++++++++` for a
    // create. A non-special existing entry matches upstream's statret = -1 path
    // and stays a fresh creation.
    #[cfg(unix)]
    let (replaced_special, replaced_content_differs) = {
        let source_type = source_stat.file_type();
        match existing_metadata.as_ref().filter(|existing| {
            let existing_type = existing.file_type();
            existing_type.is_fifo() || existing_type.is_socket()
        }) {
            Some(existing) => {
                let existing_type = existing.file_type();
                let differs = source_type.is_fifo() != existing_type.is_fifo()
                    || source_type.is_socket() != existing_type.is_socket();
                (Some(existing.clone()), differs)
            }
            None => (None, false),
        }
    };
    #[cfg(not(unix))]
    let (replaced_special, replaced_content_differs): (Option<fast_io::EntryMetadata>, bool) =
        (None, false);

    // could be deduped to an earlier FIFO we created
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
            context.summary_mut().record_fifo();
        }

        if let Some(path) = &record_path {
            let metadata_snapshot = super::special_snapshot(metadata, &source_stat, None);
            let total_bytes = Some(metadata_snapshot.len());
            let action = if existing_hard_link_target.is_some() {
                LocalCopyAction::HardLink
            } else {
                LocalCopyAction::FifoCopied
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
            // so log.c:768-772 fills slots 2-10 with `+` for a FIFO/socket the
            // receiver newly materialises. A special replacing a differing
            // special is itemized as a local change instead; the generator runs
            // itemize() even under --dry-run.
            let record = if matches!(action, LocalCopyAction::FifoCopied)
                && let Some(existing) = replaced_special.as_ref()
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

    // upstream: generator.c:2073-2096 - a special whose destination already
    // holds a special of the SAME `_S_IFMT` bucket quick-checks equal
    // (quick_check_ok, generator.c:671): the generator applies attributes
    // in place via set_file_attrs and itemizes `iflags=0` (`.S...`), never
    // removing and recreating the node. Only a differing type falls through to
    // the atomic_create recreate below. Mirror that (as symlink.rs does for a
    // same-target symlink) so a metadata-only change is a `.S` MetadataReused,
    // not a `cS` recreate.
    if existing_hard_link_target.is_none()
        && let Some(existing) = replaced_special.as_ref()
        && !replaced_content_differs
    {
        let attrs = apply_file_metadata_with_options(destination, metadata, metadata_options);
        context.settle_set_file_attrs("generator", attrs)?;
        // A placeholder source carries its own record, which the attribute
        // step does not know about.
        // upstream: rsync.c set_file_attrs() -> xattrs.c set_stat_xattr()
        #[cfg(all(unix, feature = "xattr"))]
        crate::local_copy::store_effective_fake_super_if_requested(
            metadata_options,
            context.sender_options().fake_super_enabled(),
            source,
            destination,
            metadata,
        )?;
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

        if let Some(path) = &record_path {
            // upstream: generator.c:2096 itemize(..., 0, ...) - a quick-check-ok
            // special sets no ITEM_LOCAL_CHANGE / ITEM_IS_NEW, only the attribute
            // report bits, so the row renders `.S...p...`, not `cS`.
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

    #[cfg(unix)]
    let fake_super = metadata_options.fake_super_enabled();
    #[cfg(unix)]
    let skips_socket = std::os::unix::fs::FileTypeExt::is_socket(&file_type)
        && !fake_super
        && relative.is_some_and(::metadata::socket_creation_unsupported);

    // What stands at the name stays when no socket can take its place. A
    // directory was cleared above.
    // upstream: generator.c:2512-2562 - atomic_create() tries a temporary name
    // before it replaces an entry that is not a directory
    #[cfg(unix)]
    if skips_socket && existing_metadata.is_some() && existing_hard_link_target.is_none() {
        logging::warn_log!("{}", ::metadata::format_skipped_socket_message(destination));
        return Ok(());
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
        if let Err(error) = remove_replaced_entry(destination) {
            report_mknod_failure(context, destination, &error);
            context.register_progress();
            return Ok(());
        }
    }

    // upstream: generator.c:1242-1353 try_dests_non() - a `--link-dest` basis
    // special matching the source (same FT_SPECIAL bucket, same `_S_IFMT`,
    // unchanged attrs) is hard-linked into place and itemized `hS` + blank
    // rather than recreated. Only applies when creating fresh.
    if !destination_previously_existed {
        let link_relative = relative
            .or(record_path.as_deref())
            .unwrap_or_else(|| Path::new(""));
        if !link_relative.as_os_str().is_empty()
            && let Some(basis) =
                context.link_dest_special_target(link_relative, &source_stat, metadata_options)?
        {
            // A destination that refuses the link falls through to creating the
            // FIFO from the source, as upstream's `-3` return does.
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
                false,
            )? {
                return Ok(());
            }
        }
    }

    // try to hard-link to an earlier FIFO we made
    if let Some(link_source) = existing_hard_link_target.take() {
        // upstream: log.c:760-774 - the `%L` field renders ` => leader` for a
        // hard-linked non-symlink. Capture the leader's destination-relative
        // path before the match may move `link_source` back on EXDEV so the
        // itemize row can emit `hS+++++++++ alias => leader`.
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
                // degrade to "recreate fifo" below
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
                    // freshly hard-linked FIFO alias renders `hS+++++++++`.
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

    // A socket the platform cannot create race-safely is SKIPPED with a
    // warning, not turned into a transfer error: a socket inode is only a
    // placeholder, so upstream keeps going and still exits 0.
    // upstream: generator.c:2549-2564 - atomic_create()'s do_mknod_at failure
    // arm returns 0 for S_ISSOCK with EOPNOTSUPP/ENOSYS after rprintf(FWARNING).
    #[cfg(unix)]
    if skips_socket {
        logging::warn_log!("{}", ::metadata::format_skipped_socket_message(destination));
        return Ok(());
    }

    // actually create a FIFO, or a 0600 placeholder when --fake-super is
    // active (mirrors upstream syscall.c:do_mknod()'s am_root < 0 branch).
    #[cfg(unix)]
    {
        let created = create_fifo_or_socket(
            context.destination_root(),
            destination,
            metadata,
            fake_super,
        );
        if let Err(error) = created {
            // Only a new name may be skipped with a clear exit code: an entry
            // that made way above is gone, while upstream still has it here.
            // upstream: generator.c:2551-2562 - the S_ISSOCK arm
            if std::os::unix::fs::FileTypeExt::is_socket(&file_type)
                && !destination_previously_existed
                && matches!(
                    error.raw_os_error(),
                    Some(fast_io::errno::EOPNOTSUPP | fast_io::errno::ENOSYS)
                )
            {
                logging::warn_log!("{}", ::metadata::format_skipped_socket_message(destination));
                return Ok(());
            }
            // upstream: generator.c:2564-2565 - rsyserr(FERROR_XFER, e,
            // "mknod %s failed", ...) and the entry is skipped.
            report_mknod_failure(context, destination, &error);
            context.register_progress();
            return Ok(());
        }
    }
    #[cfg(not(unix))]
    {
        // Windows / non-Unix: no FIFO support in this crate path.
        // Create an empty file so the caller sees a tangible result and the rest of the
        // metadata application doesn’t fail.
        fs::File::create(destination)
            .map_err(|error| LocalCopyError::io("create fifo placeholder", destination, error))?;
    }

    context.register_created_path(
        destination,
        CreatedEntryKind::Fifo,
        destination_previously_existed,
    );

    // upstream: rsync.c:set_file_attrs() chmods only when the freshly created
    // node's permission bits differ from the source (`!BITS_EQUAL`). do_mknod()
    // already created the FIFO with the source mode, so the perms match and the
    // chmod is skipped. Skipping it is not merely an optimisation: under
    // fakeroot a `mknod(S_IFIFO)` node is a regular inode carrying a faked type,
    // and any chmod - even one masked to the permission bits - rewrites that
    // faked type back to a regular file. Comparing against the just-created node
    // (rather than an unconditional apply) mirrors upstream and preserves the
    // FIFO type.
    // upstream: generator.c:2133 - the generator's set_file_attrs() on the
    // created node.
    let attrs = if let Ok(created_metadata) = fs::symlink_metadata(destination) {
        apply_file_metadata_if_changed(
            destination,
            metadata,
            &fast_io::EntryMetadata::from(created_metadata),
            metadata_options,
        )
    } else {
        apply_file_metadata_with_options(destination, metadata, metadata_options)
    };
    context.settle_set_file_attrs("generator", attrs)?;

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

    // Under fake-super, capture the would-be FIFO/socket's mode/uid/gid in
    // the rsync.%stat xattr so the destination can be restored later.
    // upstream: xattrs.c:set_stat_xattr() under am_root < 0
    #[cfg(all(unix, feature = "xattr"))]
    if metadata_options.fake_super_enabled() {
        store_fake_super_for_local_metadata(destination, &source_stat)?;
    }

    context.record_hard_link(metadata, destination);
    context.summary_mut().record_fifo();

    if let Some(path) = &record_path {
        let metadata_snapshot = super::special_snapshot(metadata, &source_stat, None);
        let total_bytes = Some(metadata_snapshot.len());
        let record = LocalCopyRecord::new(
            path.clone(),
            LocalCopyAction::FifoCopied,
            0,
            total_bytes,
            Duration::default(),
            Some(metadata_snapshot),
        );
        let record = if let Some(existing) = replaced_special.as_ref() {
            // upstream: generator.c:2132-2137 - a special replacing a differing
            // special of the same FT_SPECIAL bucket recreates it and itemizes via
            // ITEM_LOCAL_CHANGE|ITEM_REPORT_CHANGE, not ITEM_IS_NEW. Derive the
            // change-set from the `_S_IFMT` comparison.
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
            // upstream: generator.c:621 itemize() sets ITEM_IS_NEW (statret < 0)
            // so log.c:768-772 fills slots 2-10 with `+` for a FIFO/socket the
            // receiver newly materialises via do_mknod(). A non-special existing
            // entry hits upstream's statret = -1 path and is likewise new.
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
    Ok(())
}

/// Creates the FIFO or socket that `metadata` describes, or its `--fake-super`
/// placeholder, beneath the confined parent of `destination`.
///
/// upstream: syscall.c:1461-1596 do_mknod_at()
#[cfg(unix)]
fn create_fifo_or_socket(
    root: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    fake_super: bool,
) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    // A copy to a file name has no root above the name: it is top-level.
    let (dest_dir, relative) = match destination.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => (root, relative),
        _ => (
            destination.parent().unwrap_or_else(|| Path::new("")),
            Path::new(destination.file_name().unwrap_or_default()),
        ),
    };
    let mode_bits = metadata.permissions().mode() & 0o777;
    let mode = if metadata.file_type().is_socket() {
        ::metadata::socket_mknod_mode(mode_bits)
    } else {
        ::metadata::fifo_mknod_mode(mode_bits)
    };
    ::metadata::create_node_beneath(None, dest_dir, relative, destination, mode, 0, fake_super)
}

/// Removes the entry that a FIFO or socket replaces, beneath the pinned
/// destination: a directory swapped for a symlink must not lead the removal to
/// a file outside. An entry that is gone already is no error.
///
/// upstream: syscall.c:846-905 do_unlink_at()
fn remove_replaced_entry(destination: &Path) -> io::Result<()> {
    match fast_io::destination_at::remove_file_secure(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Stores the would-be FIFO/socket metadata in the `rsync.%stat` xattr.
///
/// Encodes mode (with `S_IFMT` bits), uid, and gid so a later fake-super
/// read can faithfully reconstruct the original node.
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, symlink};
    use std::os::unix::net::UnixListener;

    /// The pin is process-global; nextest gives each test its own process.
    struct Unpin;

    impl Drop for Unpin {
        fn drop(&mut self) {
            fast_io::confinement::clear_destination_root();
        }
    }

    /// The state after `dst/sub` was swapped for a symlink during the run.
    struct Swapped {
        base: std::path::PathBuf,
        dest: std::path::PathBuf,
        outside: std::path::PathBuf,
        _unpin: Unpin,
        _temp: tempfile::TempDir,
    }

    impl Swapped {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let base = fs::canonicalize(temp.path()).expect("canonicalize");
            let (dest, outside) = (base.join("dst"), base.join("out"));
            fs::create_dir(&dest).expect("create dst");
            fs::create_dir(&outside).expect("create out");
            fs::write(outside.join("e"), "kept").expect("outside file");
            symlink("../out", dest.join("sub")).expect("swap directory");
            let anchor = fast_io::operator_open_destination(&dest).expect("open dst");
            fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dst");
            Self {
                base,
                dest,
                outside,
                _unpin: Unpin,
                _temp: temp,
            }
        }
    }

    /// The directory was swapped after the old entry was looked up and before
    /// it was removed: the file of that name outside stays. Inside, the entry
    /// goes, and a missing one is no error.
    #[test]
    fn a_swapped_directory_does_not_lead_the_removal_outside() {
        let tree = Swapped::new();
        let error = remove_replaced_entry(&tree.dest.join("sub/e"))
            .expect_err("the link leaves the destination");
        assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP), "{error}");
        assert_eq!(
            fs::read(tree.outside.join("e")).expect("outside file"),
            b"kept"
        );

        let inside = tree.dest.join("real");
        fs::create_dir(&inside).expect("directory");
        fs::write(inside.join("e"), "old").expect("old entry");
        remove_replaced_entry(&inside.join("e")).expect("removed");
        assert!(!inside.join("e").exists());
        remove_replaced_entry(&inside.join("e")).expect("gone already");
    }

    /// The outside file must stay, for a real node and for a placeholder.
    ///
    /// rsync 3.5.2 creates the node in the directory it holds open
    /// (`syscall.c:1525-1572`), so it never touches the link's target.
    #[test]
    fn a_swapped_directory_does_not_lead_the_node_outside() {
        let tree = Swapped::new();
        let (base, dest, outside) = (&tree.base, &tree.dest, &tree.outside);
        drop(UnixListener::bind(base.join("socket")).expect("bind"));
        let status = std::process::Command::new("mkfifo")
            .arg(base.join("fifo"))
            .status();
        assert!(status.expect("run mkfifo").success());
        for source in ["socket", "fifo"] {
            let stat = fs::symlink_metadata(base.join(source)).expect("source");
            assert_eq!(stat.file_type().is_socket(), source == "socket");
            for fake_super in [false, true] {
                for name in ["e", "new"] {
                    let path = dest.join("sub").join(name);
                    let error = create_fifo_or_socket(dest, &path, &stat, fake_super)
                        .expect_err("the link leaves the destination");
                    let cell = format!("{source} {name} fake_super={fake_super}: {error}");
                    assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP), "{cell}");
                    assert_eq!(fs::read(outside.join("e")).expect(&cell), b"kept");
                    assert!(fs::symlink_metadata(outside.join("new")).is_err(), "{cell}");
                }
            }
        }
    }
}
