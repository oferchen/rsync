//! Hard-link deduplication and reference directory (`--link-dest`, `--copy-dest`,
//! `--compare-dest`) handling for file copies.
//!
//! Attempts to satisfy a file transfer via hard link or reference copy before
//! falling back to a full data transfer.
//!
//! upstream: generator.c - hard_link_one(), do_hard_links logic
//! upstream: generator.c - find_fuzzy(), compare_dest handling

use crate::local_copy::report_link_failure;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use logging::info_log;

use crate::local_copy::overrides::create_hard_link;
use crate::local_copy::{
    AltCopySource, AltDestBasis, CopyContext, CreatedEntryKind, LocalCopyAction,
    LocalCopyChangeSet, LocalCopyError, LocalCopyExecution, LocalCopyMetadata, LocalCopyRecord,
    ReferenceDecision, ReferenceQuery, find_reference_action, reference_attrs_unchanged,
    remove_source_entry_if_requested,
};

#[cfg(all(any(unix, windows), feature = "acl"))]
use crate::local_copy::apply_source_acls_if_requested;
#[cfg(all(unix, feature = "xattr"))]
use crate::local_copy::sync_xattrs_if_requested;

use ::metadata::MetadataOptions;
use ::metadata::apply_file_metadata_with_options;

use super::super::super::super::CROSS_DEVICE_ERROR_CODE;
use super::super::guard::remove_existing_destination;

/// Returns `true` when `destination` is already hardlinked to `target`.
///
/// Compares the identity of both, on Unix (device, inode) and on Windows
/// (volume, file index). Where one cannot be read the result is `false`, and
/// the link is made again.
///
/// upstream: hlink.c - `hard_link_check()` skips re-creation when the
/// destination inode already matches the source group leader.
fn is_already_hardlinked(destination: &Path, target: &Path) -> bool {
    let Some(dest_id) = fast_io::same_fs::file_identity(destination) else {
        return false;
    };
    let Some(target_id) = fast_io::same_fs::file_identity(target) else {
        return false;
    };
    dest_id.volume_id == target_id.volume_id && dest_id.file_index == target_id.file_index
}

/// Result of hard-link and reference-directory processing for a file.
pub(super) struct LinkOutcome {
    pub(super) copy_source_override: Option<AltCopySource>,
    /// When set, the pending copy reconstructs the file from this
    /// `--copy-dest` basis and must itemize as a local change (`c`) compared
    /// against the basis rather than as a network transfer (`>`).
    pub(super) reference_basis: Option<PathBuf>,
    /// A basis-directory file the delta is built against when the destination
    /// is missing and no candidate matched the source.
    pub(super) alt_dest_basis: Option<AltDestBasis>,
    pub(super) completed: bool,
}

/// Attempts hard-link deduplication and reference directory lookups before
/// falling back to a full file copy.
///
/// Returns `completed: true` when the file was fully handled (linked or
/// skipped), or `completed: false` with an optional `copy_source_override`
/// when the caller should proceed with a data copy.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_links(
    context: &mut CopyContext<'_>,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    record_path: &Path,
    relative_for_link: &Path,
    metadata_options: MetadataOptions,
    existing_metadata: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
    file_type: fs::FileType,
    size_only_enabled: bool,
    ignore_times_enabled: bool,
    checksum_enabled: bool,
    mode: LocalCopyExecution,
    #[cfg(all(unix, feature = "xattr"))] preserve_xattrs: bool,
    #[cfg(all(any(unix, windows), feature = "acl"))] preserve_acls: bool,
) -> Result<LinkOutcome, LocalCopyError> {
    #[cfg(not(all(unix, any(feature = "xattr", feature = "acl"))))]
    let _ = mode;

    let mut copy_source_override: Option<AltCopySource> = None;
    let mut reference_basis: Option<PathBuf> = None;
    let mut alt_dest_basis: Option<AltDestBasis> = None;

    // Whether `-X` xattr preservation is active, used both to evaluate a
    // link-dest basis's match_level and to seed reference-directory queries.
    let preserve_xattrs_flag = {
        #[cfg(all(unix, feature = "xattr"))]
        {
            preserve_xattrs
        }
        #[cfg(not(all(unix, feature = "xattr")))]
        {
            false
        }
    };

    // 1. --link-dest style linking
    let link_dest_basis = context.link_dest_target(
        relative_for_link,
        source,
        metadata,
        size_only_enabled,
        ignore_times_enabled,
        checksum_enabled,
    )?;
    let mut is_basis_already = false;
    let mut basis_to_link = None;
    if let Some(link_target) = link_dest_basis {
        // upstream: generator.c:1110-1235 try_dests_reg() - a LINK_DEST candidate
        // that passes the quick-check (data matches) is hard-linked only when its
        // preserved attributes also match the source (match_level 3). When the
        // attributes differ (match_level 2) upstream does NOT hard-link: it falls
        // through to try_a_copy -> copy_altdest_file(), copying the basis contents
        // into a fresh destination inode and reapplying the source attributes via
        // set_file_attrs. Hard-linking a match_level-2 file would share the basis
        // inode, so reapplying the differing attrs (e.g. a changed -X value under
        // --fake-super) would corrupt the basis and leave the file carrying an
        // extra hard link.
        let attrs_match = reference_attrs_unchanged(
            &link_target,
            source,
            metadata,
            &metadata_options,
            context.options().modify_window(),
            preserve_xattrs_flag,
        );
        // On Unix a match_level-2 basis is routed through the same reference-copy
        // path used by --copy-dest. The non-Unix stub cannot evaluate the
        // fake-super/xattr channel (it returns false), so it keeps the legacy
        // hard-link-then-reapply flow rather than degrading every match to a copy.
        #[cfg(unix)]
        if !attrs_match {
            return Ok(LinkOutcome {
                copy_source_override: Some(AltCopySource::unchecked(link_target.clone())),
                reference_basis: Some(link_target),
                alt_dest_basis: None,
                completed: false,
            });
        }

        // upstream: generator.c try_dests_reg() - a destination that is the
        // basis file already ends the search with -1. It is not linked again and
        // is found up to date below, as without --link-dest.
        is_basis_already =
            destination_previously_existed && is_already_hardlinked(destination, &link_target);
        if !is_basis_already {
            basis_to_link = Some((link_target, attrs_match));
        }
    }
    if let Some((link_target, attrs_match)) = basis_to_link {
        // match_level 3 (Unix): data and attributes both match - hard-link the
        // basis. Non-Unix: hard-link and reapply metadata below.
        let mut attempted_commit = false;
        loop {
            match fast_io::entry_fs::hard_link(&link_target, destination) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    remove_existing_destination(destination)?;
                    fast_io::entry_fs::hard_link(&link_target, destination).map_err(
                        |link_error| {
                            LocalCopyError::io(
                                "create hard link",
                                destination.to_path_buf(),
                                link_error,
                            )
                        },
                    )?;
                    break;
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && context.delay_updates_enabled()
                        && !attempted_commit =>
                {
                    context.commit_deferred_update_for(&link_target)?;
                    attempted_commit = true;
                    continue;
                }
                Err(error) => {
                    return Err(LocalCopyError::io(
                        "create hard link",
                        destination.to_path_buf(),
                        error,
                    ));
                }
            }
        }

        // No notice is emitted for a link made from an alt-dest basis.
        // `hlink.c:251` belongs to maybe_hard_link(), the -H COHORT path, which
        // names the in-transfer group leader by its relative realname.
        // --link-dest goes through a DIFFERENT upstream function -
        // hard_link_one(file, fname, oldname, terse) at hlink.c:475-492 - which
        // prints nothing on success and only rsyserr()s on failure. Its caller
        // try_dests_reg() (generator.c) then itemizes with an EMPTY xname, so
        // the itemize row is the only output upstream produces here.

        // upstream: hlink.c:489-508 / generator.c:1159-1174 - a `--link-dest`
        // cluster member is linked from the basis, so it ends up sharing the
        // same inode as its already-placed in-transfer leader. `maybe_hard_link`
        // then takes the same-inode branch, itemizing with an empty xname and
        // emitting `"%s is uptodate"` at NAME>=2: the row is suppressed at plain
        // `-i` but shown blank with a `=> leader` trailer under `-vv`. Thread the
        // leader through the symlink_target slot for the `%L` trailer and flag
        // the record uptodate so the plain-`-i` gate drops it.
        let leader_display = context
            .existing_hard_link_target(metadata)
            .and_then(|leader| {
                leader
                    .strip_prefix(context.destination_root())
                    .map(std::path::Path::to_path_buf)
                    .ok()
                    .filter(|relative| relative != record_path)
            });
        context.record_hard_link(metadata, destination);
        context.summary_mut().record_hard_link();
        let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, leader_display)
            .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
        let total_bytes = Some(metadata_snapshot.len());
        context.record(
            LocalCopyRecord::new(
                record_path.to_path_buf(),
                LocalCopyAction::HardLink,
                0,
                total_bytes,
                Duration::default(),
                Some(metadata_snapshot),
            )
            // A `--link-dest` hardlink reproduces the basis file exactly, so it
            // is reported as `"<path> is uptodate"` under `-vv` and suppressed at
            // plain `-i` - the same gate as an already-shared-inode alias.
            .with_hardlink_uptodate(true),
        );
        context.register_created_path(
            destination,
            CreatedEntryKind::HardLink,
            destination_previously_existed,
        );
        remove_source_entry_if_requested(
            context,
            source,
            destination,
            metadata,
            Some(record_path),
            file_type,
        )?;
        // upstream: generator.c:1151 try_dests_reg() - at match_level 3 the
        // file is only hard-linked; set_file_attrs runs *only* under --atimes.
        // Rewriting metadata unconditionally would, under --fake-super, write a
        // `user.rsync.%stat` xattr onto the shared basis inode that upstream never
        // creates. On Unix a match_level-2 basis (attrs differ) is handled by the
        // reference-copy path above, so `attrs_match` is always true here; the
        // non-Unix stub cannot evaluate attrs, so it reapplies as before.
        if !attrs_match || metadata_options.atimes() {
            // upstream: generator.c:1176 - the generator's set_file_attrs().
            let attrs = apply_file_metadata_with_options(destination, metadata, &metadata_options);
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
        }
        return Ok(LinkOutcome {
            copy_source_override: None,
            reference_basis: None,
            alt_dest_basis: None,
            completed: true,
        });
    }

    // 2. link to an already-copied inode we cached
    if let Some(existing_target) = context.existing_hard_link_target_for_path(source, metadata) {
        // upstream: hlink.c - hard_link_check() skips re-creation when the
        // destination already shares the same inode as the group leader.
        // Without this check, an up-to-date hardlink emits `hf+++++++++`
        // and unnecessarily removes + re-creates the destination entry.
        if is_already_hardlinked(destination, &existing_target) {
            if let Some(existing) = existing_metadata {
                // upstream: generator.c:2288 - the generator's set_file_attrs()
                // on an up-to-date file.
                let attrs = ::metadata::apply_file_metadata_if_changed(
                    destination,
                    metadata,
                    existing,
                    &metadata_options,
                );
                context.settle_set_file_attrs("generator", attrs)?;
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
            context.share_undelivered(&existing_target, destination);
            context.record_hard_link_for_path(source, metadata, destination);
            context.summary_mut().record_regular_file_matched();
            let total_bytes = Some(metadata.len());
            let mut change_set = LocalCopyChangeSet::for_file(
                metadata,
                existing_metadata,
                &metadata_options,
                true,
                false,
                {
                    #[cfg(all(unix, feature = "xattr"))]
                    {
                        preserve_xattrs
                    }
                    #[cfg(not(all(unix, feature = "xattr")))]
                    {
                        false
                    }
                },
                {
                    #[cfg(all(any(unix, windows), feature = "acl"))]
                    {
                        preserve_acls
                    }
                    #[cfg(not(all(any(unix, windows), feature = "acl")))]
                    {
                        false
                    }
                },
                context.options().modify_window(),
            );
            // upstream: hlink.c:246-249 + generator.c:570-573 - the hardlink
            // leader-reuse path emits `itemize(..., ITEM_LOCAL_CHANGE, ...)`,
            // and ITEM_REPORT_TIME fires whenever the leader's source mtime
            // differs from the existing destination alias's mtime, even
            // without `-t` (`preserve_mtimes`). Without `-t` upstream's
            // glyph is `T` (TransferTime).
            if !metadata_options.times()
                && let Some(existing) = existing_metadata
                && metadata.modified().ok() != existing.modified().ok()
            {
                change_set =
                    change_set.with_time_change(Some(crate::local_copy::TimeChange::TransferTime));
            }
            // upstream: hlink.c:246-249 - when the destination already
            // shares the source group leader's inode, `maybe_hard_link()`
            // calls `itemize(fname, file, ndx, statret, sxp,
            // ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS, 0, "")` with an
            // empty xname. `log.c:675-689` skips the `%L` `=> %s` suffix
            // when the xname is empty, so the upstream `-i` row for an
            // already-linked alias is `hf<dots>` with no trailer (line
            // 122 of `testsuite/itemize.test`: `hf$allspace foo/extra`).
            // Pass `None` for the symlink_target so the `%L` placeholder
            // renders to the empty string, matching that behaviour.
            //
            // Tagging the record as HardLink keeps position 0 at 'h'
            // instead of '.'; omitting `.with_creation(true)` keeps
            // positions 2-10 as deltas instead of `+++++++++`.
            let reuse_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
                .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
            context.record(
                LocalCopyRecord::new(
                    record_path.to_path_buf(),
                    LocalCopyAction::HardLink,
                    0,
                    total_bytes,
                    Duration::default(),
                    Some(reuse_snapshot),
                )
                .with_change_set(change_set)
                // upstream: hlink.c:246-249 - when the destination already
                // shares the source group leader's inode, the generator
                // emits `"%s is uptodate"` at INFO_GTE(NAME, 2). Mark the
                // record so the CLI verbose renderer prints that suffix
                // instead of the bare path.
                .with_hardlink_uptodate(true),
            );
            remove_source_entry_if_requested(
                context,
                source,
                destination,
                metadata,
                Some(record_path),
                file_type,
            )?;
            return Ok(LinkOutcome {
                copy_source_override: None,
                reference_basis: None,
                alt_dest_basis: None,
                completed: true,
            });
        }

        let mut attempted_commit = false;
        loop {
            match create_hard_link(&existing_target, destination) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    remove_existing_destination(destination)?;
                    if let Err(link_error) = create_hard_link(&existing_target, destination) {
                        // upstream: hlink.c:500-501 - rsyserr(FERROR_XFER, errno,
                        // "link %s => %s failed", ...) and the entry is skipped.
                        report_link_failure(context, destination, &existing_target, &link_error);
                        #[cfg(unix)]
                        let can_recover = matches!(
                            link_error.raw_os_error(),
                            Some(fast_io::errno::EMLINK | fast_io::errno::EXDEV)
                        );
                        #[cfg(not(unix))]
                        let can_recover = false;
                        if can_recover {
                            // upstream 3.5.2: hlink.c:478,581-595 (RsyncProject/rsync#741) -
                            // fall back to transferring a regular file and re-root the group.
                            context.record_hard_link(metadata, destination);
                            return Ok(LinkOutcome {
                                copy_source_override: None,
                                reference_basis: None,
                                alt_dest_basis: None,
                                completed: false,
                            });
                        }
                        context.register_progress();
                        return Ok(LinkOutcome {
                            copy_source_override: None,
                            reference_basis: None,
                            alt_dest_basis: None,
                            completed: true,
                        });
                    }
                    break;
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && context.delay_updates_enabled()
                        && !attempted_commit =>
                {
                    context.commit_deferred_update_for(&existing_target)?;
                    attempted_commit = true;
                    continue;
                }
                Err(error) => {
                    report_link_failure(context, destination, &existing_target, &error);
                    #[cfg(unix)]
                    let can_recover = matches!(
                        error.raw_os_error(),
                        Some(fast_io::errno::EMLINK | fast_io::errno::EXDEV)
                    );
                    #[cfg(not(unix))]
                    let can_recover = false;
                    if can_recover {
                        // upstream 3.5.2: hlink.c:478,581-595 (RsyncProject/rsync#741) -
                        // fall back to transferring a regular file and re-root the group.
                        context.record_hard_link(metadata, destination);
                        return Ok(LinkOutcome {
                            copy_source_override: None,
                            reference_basis: None,
                            alt_dest_basis: None,
                            completed: false,
                        });
                    }
                    context.register_progress();
                    return Ok(LinkOutcome {
                        copy_source_override: None,
                        reference_basis: None,
                        alt_dest_basis: None,
                        completed: true,
                    });
                }
            }
        }

        context.share_undelivered(&existing_target, destination);

        // The alias notice is NOT emitted here. upstream hard_link_one()
        // (hlink.c:236-252) picks exactly one of two notices and the choice is
        // enforced by an early return: a destination that already shares the
        // leader's dev+ino prints `"%s is uptodate"` at INFO_GTE(NAME, 2) and
        // returns (hlink.c:238-241), so it never reaches the
        // `"%s => %s"` arrow that the freshly-linked branch prints at
        // INFO_GTE(NAME, 1) (hlink.c:251). The two are mutually exclusive for
        // one alias, and the arrow names the leader by its RELATIVE `realname`,
        // not an absolute path.
        //
        // The client renderer owns both notices and already mirrors that
        // structure - `is uptodate` for an up-to-date alias and `=> <leader>`
        // for a freshly-linked one, keyed on the same distinction. Emitting
        // from here as well produced a second, absolute-path copy of a line the
        // renderer had already written correctly.

        // upstream: hlink.c:510-560 finish_hard_link() - every alias in a cohort
        // is linked against the group's data-holder (`our_name` stays fixed for
        // the whole `F_HL_PREV` walk), so all aliases itemize `=> <holder>` (a
        // star), never chaining to the most recently created alias. The holder is
        // already recorded in the tracker (it was transferred first), so a
        // follower must NOT overwrite that mapping with its own path; doing so
        // would point later followers at this alias instead of the holder.
        context.summary_mut().record_hard_link();
        // upstream: hlink.c:246-249 + log.c:760-774 - thread the leader's
        // relative path through the snapshot's `symlink_target` slot so the
        // `%L` placeholder emits the upstream `=> %s` suffix. Strip the
        // destination root so the path is relative.
        let link_target_display = existing_target
            .strip_prefix(context.destination_root())
            .map_or_else(|_| existing_target.clone(), std::path::Path::to_path_buf);
        let metadata_snapshot =
            LocalCopyMetadata::from_metadata(metadata, Some(link_target_display))
                .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
        let total_bytes = Some(metadata_snapshot.len());
        // upstream: hlink.c:246-249 - `itemize(..., ITEM_LOCAL_CHANGE, ...)`
        // is emitted whether the alias was created from scratch or the
        // existing inode was reused. Build a change_set so the attribute
        // slots reflect the real deltas (mtime / perms / etc.) instead of
        // collapsing to all-dots-or-spaces.
        //
        // upstream: generator.c:1179-1183 - the itemize for a hardlinked alias
        // is computed with `statret = 1` against the group leader's stat
        // (`sxp->st`), not a (possibly absent) prior destination. Comparing the
        // source against the leader (`existing_target`) keeps the size/time/perm
        // columns blank when the alias is identical to its leader, even though
        // the alias path itself is being created this run. Fall back to the
        // prior-destination comparison when the leader stat is unavailable.
        let leader_metadata = fast_io::destination_at::symlink_metadata(&existing_target).ok();
        let (compare_against, compare_existed) = match leader_metadata.as_ref() {
            Some(leader) => (Some(leader), true),
            None => (existing_metadata, destination_previously_existed),
        };
        let mut change_set = LocalCopyChangeSet::for_file(
            metadata,
            compare_against,
            &metadata_options,
            compare_existed,
            false,
            {
                #[cfg(all(unix, feature = "xattr"))]
                {
                    preserve_xattrs
                }
                #[cfg(not(all(unix, feature = "xattr")))]
                {
                    false
                }
            },
            {
                #[cfg(all(any(unix, windows), feature = "acl"))]
                {
                    preserve_acls
                }
                #[cfg(not(all(any(unix, windows), feature = "acl")))]
                {
                    false
                }
            },
            context.options().modify_window(),
        );
        // upstream: generator.c:570-573 - ITEM_REPORT_TIME fires for the
        // hardlink-create path when the source mtime differs from the
        // existing destination alias, even without `-t`. Use `TransferTime`
        // (`T`) to mirror the `testsuite/itemize.test` golden at line 78.
        if !metadata_options.times()
            && let Some(existing) = existing_metadata
            && metadata.modified().ok() != existing.modified().ok()
        {
            change_set =
                change_set.with_time_change(Some(crate::local_copy::TimeChange::TransferTime));
        }
        let mut record = LocalCopyRecord::new(
            record_path.to_path_buf(),
            LocalCopyAction::HardLink,
            0,
            total_bytes,
            Duration::default(),
            Some(metadata_snapshot),
        )
        .with_change_set(change_set);
        // upstream: hlink.c:224-258 maybe_hard_link() - a freshly linked
        // follower is itemized through atomic_create() with the follower's
        // *own* statret, which is < 0 when its destination did not yet exist.
        // log.c:768-772 then sets ITEM_IS_NEW, filling attribute slots 2-10
        // with '+' so the row renders `hf+++++++++`. The already-shared-inode
        // (uptodate) alias is handled by the `is_already_hardlinked` branch
        // above and stays blank, so only a genuinely new follower is marked
        // created here.
        //
        // upstream: hlink.c:307 hard_link_check() - before that itemize,
        // when the follower's own destination is absent (statret < 0) and an
        // alt-dest basis is configured (`basis_dir[0] != NULL`), the follower's
        // name is quick_check_ok()'d against the --copy-dest/--link-dest tree.
        // A match bumps statret to 1, so the itemize above never sets
        // ITEM_IS_NEW and the follower renders blank (`hf          `) - mirroring
        // the leader that was itself satisfied from the alt-dest tree
        // (generator.c:1073-1198 try_dests_reg). Mark the follower created only
        // when its destination is new AND no alt-dest basis satisfies it, so a
        // fresh local group still renders `hf+++++++++`.
        let matched_from_dests = !context.reference_directories().is_empty()
            && find_reference_action(
                context,
                ReferenceQuery {
                    destination,
                    relative: record_path,
                    source,
                    metadata,
                    size_only: size_only_enabled,
                    ignore_times: ignore_times_enabled,
                    checksum: checksum_enabled,
                    metadata_options: &metadata_options,
                    preserve_xattrs: preserve_xattrs_flag,
                    delta_basis_wanted: false,
                },
            )?
            .is_some();
        if !destination_previously_existed && !matched_from_dests {
            record = record.with_creation(true);
        }
        context.record(record);
        context.register_created_path(
            destination,
            CreatedEntryKind::HardLink,
            destination_previously_existed,
        );
        remove_source_entry_if_requested(
            context,
            source,
            destination,
            metadata,
            Some(record_path),
            file_type,
        )?;
        return Ok(LinkOutcome {
            copy_source_override: None,
            reference_basis: None,
            alt_dest_basis: None,
            completed: true,
        });
    }

    // 3. reference directory lookup
    if !is_basis_already
        && !context.reference_directories().is_empty()
        && !record_path.as_os_str().is_empty()
        && let Some(decision) = find_reference_action(
            context,
            ReferenceQuery {
                destination,
                relative: record_path,
                source,
                metadata,
                size_only: size_only_enabled,
                ignore_times: ignore_times_enabled,
                checksum: checksum_enabled,
                metadata_options: &metadata_options,
                preserve_xattrs: preserve_xattrs_flag,
                delta_basis_wanted: existing_metadata.is_none() && !context.whole_file_enabled(),
            },
        )?
    {
        match decision {
            ReferenceDecision::Skip(basis) => {
                // upstream: generator.c:1191,1143-1145 / rsync.c:828 - "is uptodate"
                // emitted at INFO_GTE(NAME, 2) when a reference-directory match
                // means no transfer is needed. Rendered by the CLI from the
                // MetadataReused event (cli::frontend::progress::render) so
                // the line lands ahead of the totals; emitting it via
                // info_log! would route it through the post-summary
                // diagnostic drain and break upstream ordering.
                //
                // upstream: generator.c:1336 - a `--compare-dest` match itemizes
                // `.f` against the compare basis (`sxp->st`), so the attribute
                // columns reflect drift vs the basis, not the absent
                // destination. Compare source against the basis with
                // `destination_previously_existed = true` so identical files
                // stay blank.
                //
                // upstream: generator.c:1152-1156 - the `find_exact_for_existing`
                // unlink sits ABOVE the `alt_dest_type == LINK_DEST` branch, so an
                // exact (match_level 3) basis clears a pre-existing destination for
                // `--compare-dest` too, not only for `--link-dest`. That is the
                // point of `--compare-dest`: the file lives in the reference tree,
                // so the destination keeps only what differs, and leaving a
                // redundant copy behind would defeat it. `find_exact_for_existing`
                // is `statret == 0` at the call site (generator.c:2156) - i.e.
                // exactly "the destination already exists".
                //
                // upstream: generator.c:1156 `goto got_nothing_for_ya` - a failed
                // unlink (other than ENOENT, which `remove_existing_destination`
                // already tolerates) abandons the basis match entirely, so the file
                // transfers normally instead of being reported up to date over a
                // destination that is still sitting there. Falling out of this arm
                // without a `copy_source_override` is exactly that outcome.
                let destination_cleared =
                    existing_metadata.is_none() || remove_existing_destination(destination).is_ok();
                if destination_cleared {
                    context.summary_mut().record_regular_file_matched();
                    let basis_metadata = fast_io::destination_at::symlink_metadata(&basis)
                        .map_err(|error| {
                            LocalCopyError::io("inspect compare-dest basis", basis.clone(), error)
                        })?;
                    let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
                        .virtualize_fake_super(
                            source,
                            context.sender_options().fake_super_enabled(),
                        );
                    let total_bytes = Some(metadata_snapshot.len());
                    let change_set = LocalCopyChangeSet::for_file(
                        metadata,
                        Some(&basis_metadata),
                        &metadata_options,
                        true,
                        false,
                        {
                            #[cfg(all(unix, feature = "xattr"))]
                            {
                                preserve_xattrs
                            }
                            #[cfg(not(all(unix, feature = "xattr")))]
                            {
                                false
                            }
                        },
                        {
                            #[cfg(all(any(unix, windows), feature = "acl"))]
                            {
                                preserve_acls
                            }
                            #[cfg(not(all(any(unix, windows), feature = "acl")))]
                            {
                                false
                            }
                        },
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
                    context.register_progress();
                    remove_source_entry_if_requested(
                        context,
                        source,
                        destination,
                        metadata,
                        Some(record_path),
                        file_type,
                    )?;
                    return Ok(LinkOutcome {
                        copy_source_override: None,
                        reference_basis: None,
                        alt_dest_basis: None,
                        completed: true,
                    });
                }
            }
            ReferenceDecision::Basis(basis) => {
                // upstream: generator.c:2201-2205 - the level-1 file becomes
                // `fnamecmp`; the data still comes from the source.
                alt_dest_basis = Some(basis);
            }
            ReferenceDecision::Copy(source) => {
                // upstream: generator.c:1200-1209 - copy_altdest_file() copies
                // the basis into place and itemizes as ITEM_LOCAL_CHANGE (`c`).
                // The copy still flows through the transfer pipeline via
                // `copy_source_override`; `reference_basis` flags the record so
                // it is attributed to the basis instead of a network transfer.
                reference_basis = Some(source.path().to_path_buf());
                copy_source_override = Some(source);
            }
            ReferenceDecision::Link(path) => {
                if existing_metadata.is_some() {
                    remove_existing_destination(destination)?;
                }

                let link_result = create_hard_link(&path, destination);
                let mut degrade_to_copy = false;
                match link_result {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        remove_existing_destination(destination)?;
                        create_hard_link(&path, destination).map_err(|link_error| {
                            LocalCopyError::io(
                                "create hard link",
                                destination.to_path_buf(),
                                link_error,
                            )
                        })?;
                    }
                    Err(error)
                        if matches!(
                            error.raw_os_error(),
                            Some(code) if code == CROSS_DEVICE_ERROR_CODE
                        ) =>
                    {
                        degrade_to_copy = true;
                    }
                    Err(error) => {
                        return Err(LocalCopyError::io(
                            "create hard link",
                            destination.to_path_buf(),
                            error,
                        ));
                    }
                }

                if degrade_to_copy {
                    // upstream: generator.c:1200 try_a_copy - a cross-device
                    // hard-link failure falls back to copy_altdest_file(), which
                    // still itemizes as a local change (`c`).
                    reference_basis = Some(path.clone());
                    copy_source_override = Some(AltCopySource::unchecked(path));
                } else if copy_source_override.is_none() {
                    // upstream: generator.c:1176 - the generator's set_file_attrs().
                    let attrs =
                        apply_file_metadata_with_options(destination, metadata, &metadata_options);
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
                    // The destination is hardlinked to `path`, so all
                    // destinations sharing this reference share one inode.
                    // ACLs live on the inode (NTFS DACL on Windows, POSIX
                    // ACL on Unix), so the leader's write populates the
                    // shared inode and followers inherit for free.
                    //
                    // upstream: hlink.c::hard_link_check returns 1 for
                    // followers; generator.c:1943-1945 exits before
                    // set_file_attrs() so set_acl() is never invoked on a
                    // follower alias.
                    #[cfg(all(any(unix, windows), feature = "acl"))]
                    if context.register_acl_cohort_leader(&path) {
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
                    }
                    // upstream: hlink.c:236 - "%s => %s" at INFO_GTE(NAME, 1)
                    // when a hard link is created from a reference directory.
                    info_log!(Name, 1, "{} => {}", record_path.display(), path.display());
                    context.record_hard_link(metadata, destination);
                    context.summary_mut().record_hard_link();
                    let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
                        .virtualize_fake_super(
                            source,
                            context.sender_options().fake_super_enabled(),
                        );
                    let total_bytes = Some(metadata_snapshot.len());
                    context.record(LocalCopyRecord::new(
                        record_path.to_path_buf(),
                        LocalCopyAction::HardLink,
                        0,
                        total_bytes,
                        Duration::default(),
                        Some(metadata_snapshot),
                    ));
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
                        Some(record_path),
                        file_type,
                    )?;
                    return Ok(LinkOutcome {
                        copy_source_override: None,
                        reference_basis: None,
                        alt_dest_basis: None,
                        completed: true,
                    });
                }
            }
        }
    }

    Ok(LinkOutcome {
        copy_source_override,
        reference_basis,
        alt_dest_basis,
        completed: false,
    })
}

#[cfg(test)]
mod tests {
    //! Pinning tests for `--info=NAME` level 1/2 emissions in the local-copy
    //! link path. Strings are matched byte-for-byte against upstream rsync.
    //!
    //! upstream: log.c log_item / send_directory NAME emissions
    //! upstream: hlink.c:251 ("=>"), generator.c:1191/1305 ("is uptodate").

    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, info_log, init};

    fn init_name_level(level: u8) {
        let mut cfg = VerbosityConfig::default();
        cfg.info.name = level;
        init(cfg);
        let _ = drain_events();
    }

    fn name_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    flag: InfoFlag::Name,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn local_copy_hard_link_emission_matches_upstream() {
        // upstream: hlink.c:236 - "%s => %s" at INFO_GTE(NAME, 1)
        init_name_level(1);
        info_log!(Name, 1, "{} => {}", "out/file.txt", "ref/file.txt");
        let msgs = name_messages();
        assert!(
            msgs.iter().any(|m| m == "out/file.txt => ref/file.txt"),
            "missing upstream hardlink => wording: {msgs:?}"
        );
    }

    #[test]
    fn local_copy_uptodate_emission_matches_upstream() {
        // upstream: rsync.c:824-828 - "%s is uptodate" at INFO_GTE(NAME, 2)
        init_name_level(2);
        info_log!(Name, 2, "{} is uptodate", "out/file.txt");
        let msgs = name_messages();
        assert!(
            msgs.iter().any(|m| m == "out/file.txt is uptodate"),
            "missing upstream `is uptodate` wording: {msgs:?}"
        );
    }

    #[test]
    fn local_copy_uptodate_suppressed_below_level_two() {
        // upstream: rsync.c:824 - INFO_GTE(NAME, 2) gates the emission
        init_name_level(1);
        info_log!(Name, 2, "{} is uptodate", "out/file.txt");
        assert!(
            name_messages().is_empty(),
            "uptodate emission must be gated at NAME level 2"
        );
    }

    /// Windows-only regression test: the `--copy-dest` Link branch hardlinks
    /// every cohort follower to the same reference inode. On NTFS the DACL
    /// lives on the MFT record, so each `SetSecurityInfo` call writes to
    /// the shared inode regardless of which alias was opened.
    ///
    /// The cohort gate routes the write through the first call only instead of
    /// once per follower; followers inherit through the inode.
    ///
    /// upstream: hlink.c::hard_link_check returns 1 for followers so the
    /// generator never calls `set_file_attrs()` -> `set_acl()` on a
    /// follower alias.
    #[cfg(target_os = "windows")]
    #[test]
    fn copy_dest_link_branch_dacl_writes_once_per_cohort() {
        use std::path::Path;

        use crate::local_copy::HardLinkTracker;

        let mut tracker = HardLinkTracker::new();
        let reference = Path::new(r"C:\ref\leader.bin");
        let followers: [&Path; 5] = [
            Path::new(r"C:\dst\f1.bin"),
            Path::new(r"C:\dst\f2.bin"),
            Path::new(r"C:\dst\f3.bin"),
            Path::new(r"C:\dst\f4.bin"),
            Path::new(r"C:\dst\f5.bin"),
        ];

        let mut dacl_writes = 0_usize;
        for _follower in followers {
            // Mirrors the production gate in `process_links` at the
            // `ReferenceDecision::Link` branch.
            if tracker.register_acl_cohort_leader(reference) {
                dacl_writes += 1;
            }
        }

        assert_eq!(
            dacl_writes, 1,
            "5-link cohort must trigger exactly one DACL write (was: {dacl_writes})"
        );
    }
}
