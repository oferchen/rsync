//! Linux FICLONE ioctl fast path for whole-file copies.
//!
//! `ioctl(FICLONE)` creates a copy-on-write reflink on filesystems that
//! support it (Btrfs, XFS with reflink enabled, bcachefs). Zero data is
//! copied - source and destination share storage blocks until either is
//! modified. The operation is O(1) regardless of file size.
//!
//! The eligibility checks, dispatch, and post-clone bookkeeping evolve as
//! a single concern; the parent `mod.rs` already gates this module on
//! `target_os = "linux"`, so no inner `#![cfg(...)]` is needed.
//!
//! Cross-filesystem, unsupported-filesystem, and read-only-fs failures are
//! mapped to `Ok(false)` so the caller falls through to the generic copy
//! path. A confinement refusal, and any I/O error after a successful
//! reflink, propagates as `LocalCopyError`.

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

/// Returns whether the current transfer satisfies every FICLONE precondition.
///
/// Mirrors the macOS `super::clonefile::eligible` gate: FICLONE preserves
/// the source's data and timestamps verbatim, so any code path that needs
/// delta, sparse handling, inplace writes, compression, bandwidth shaping,
/// staging directories, or xattr filter rules must fall through to the
/// regular copy path. The destination must also be a fresh file - FICLONE
/// fails if it already exists.
pub(super) fn eligible(
    context: &CopyContext,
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

    let transfer_ok = existing_metadata.is_none()
        && whole_file_enabled
        && !inplace_enabled
        && !partial_enabled
        && !use_sparse_writes
        && !compress_enabled
        && !copy_source_override_present
        && !context.has_bandwidth_limiter()
        && !context.delay_updates_enabled()
        && context.temp_directory_path().is_none()
        && context.mover_allowed(crate::local_copy::DataMover::Clone);

    // Unlike macOS clonefile, FICLONE clones data extents only into a freshly
    // created inode - it never copies the source's xattrs, so plain
    // `-a` (no -X) is safe with no post-clone strip: the destination simply
    // starts with none. When -X is set, finalize applies the source xattrs
    // (it runs for this path with flags.preserve_xattrs). The one case a
    // blanket clone cannot reproduce is a selective xattr `--filter`, which
    // still takes the slow path so the filter can be honoured per-attribute.
    let xattr_ok = {
        #[cfg(all(unix, feature = "xattr"))]
        {
            let has_filter_rules = context
                .filter_program()
                .is_some_and(crate::local_copy::filter_program::FilterProgram::has_xattr_rules);
            !has_filter_rules
        }
        #[cfg(not(all(unix, feature = "xattr")))]
        {
            true
        }
    };

    transfer_ok && xattr_ok
}

/// Attempts the FICLONE fast path; returns `true` on success.
///
/// The destination is created through [`fast_io::confined_clone_file`]: the
/// clone writes the final name directly, so its create is the confinement
/// decision and must walk the destination's parent beneath the transfer root
/// like the standard path's temp-file create does. A confinement refusal
/// propagates. FICLONE failures - cross-device (`EXDEV`), unsupported
/// filesystem (`EOPNOTSUPP`), permission, etc. - are mapped to `Ok(false)` so
/// the caller falls through to the generic read/write loop.
///
/// upstream: `receiver.c:434-472` `open_tmpfile()` creates through the held
/// directory descriptor (`do_mkstemp_atfd`); upstream has no reflink path.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_clone(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: MetadataOptions,
    record_path: &Path,
    existing_metadata: Option<&fast_io::EntryMetadata>,
    destination_previously_existed: bool,
    file_type: fs::FileType,
    relative: Option<&Path>,
    mode: LocalCopyExecution,
    flags: TransferFlags,
) -> Result<bool, LocalCopyError> {
    let file_size = metadata.len();

    // Skip the FICLONE ioctl when source and destination live on
    // different filesystems. ioctl(FICLONE) only reflinks within one
    // filesystem and fails with EXDEV across mounts - but not before
    // File::create() has already materialised an empty destination inode that
    // we then have to unlink. Comparing st_dev up front avoids that wasted
    // create/ioctl/unlink round-trip on cross-filesystem copies. The parent's
    // device id is served from the verified-parent cache, so sibling files in
    // one directory do not each re-statx the parent. When the device ids
    // cannot be determined the helper returns None and we fall through to let
    // the clone decide.
    if context.same_filesystem_as_source(source, metadata, destination) == Some(false) {
        return Ok(false);
    }

    // A filesystem known not to reflink (ext4, tmpfs) is answered from the
    // per-mount cache, before the source is opened or anything is created.
    if !fast_io::reflink_may_succeed(destination) {
        return Ok(false);
    }

    // The clone reads the source, so it takes the same confined open as the
    // standard copy path. upstream: sender.c:226-263 sender_open_confined().
    let reader = match context.open_source_content(source) {
        Ok(reader) => reader,
        Err(error) => {
            context
                .summary_mut()
                .record_unopened_source(file_size, !destination_previously_existed);
            return Err(super::super::open::source_open_error(source, error));
        }
    };
    // FICLONE shares data extents only: the new inode keeps its own creation
    // times, so there is nothing to reset when times are not preserved.
    match fast_io::confined_clone_file(
        context.destination_root(),
        &reader,
        destination,
        fast_io::CloneFreshTimes::default(),
    ) {
        Ok(fast_io::CloneAttempt::Cloned) => context.note_cloned_source(&reader),
        // Nothing was left behind: the standard path creates the file.
        Ok(fast_io::CloneAttempt::Unsupported) => return Ok(false),
        Err(error) if super::is_confinement_refusal(&error) => {
            return Err(LocalCopyError::io("copy file", destination, error));
        }
        // Any other create failure falls through: the standard path stages a
        // temp beside the destination and reports its failure per file, as
        // upstream's mkstemp does (receiver.c:486-489).
        Err(_) => return Ok(false),
    }

    let start = Instant::now();

    context.capture_batch_whole_file(source, file_size)?;
    context.finalize_batch_file_delta(source)?;

    context.register_created_path(
        destination,
        CreatedEntryKind::File,
        destination_previously_existed,
    );
    context.record_hard_link(metadata, destination);
    context
        .summary_mut()
        // A whole-file clone/copy is all literal: no signature was
        // consulted, so nothing was matched.
        .record_file(file_size, file_size, crate::local_copy::MATCHED_NONE, None);
    // upstream writes the same bytes through write_file(), crediting every
    // block from offset 0 (fileio.c:269-270).
    context.summary_mut().record_touched_blocks(
        crate::block_touch::BlockTouchTracker::blocks_spanned(0, file_size),
    );
    context
        .summary_mut()
        .record_copy_method(CopyMethodKind::Ficlone);
    context.summary_mut().record_elapsed(start.elapsed());

    let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
        .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
    let total_bytes = Some(metadata_snapshot.len());
    let change_set = LocalCopyChangeSet::for_file(
        metadata,
        existing_metadata,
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
        false,
        #[cfg(all(unix, feature = "xattr"))]
        flags.preserve_xattrs,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        flags.preserve_acls,
    )?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_copy::{LocalCopyErrorKind, LocalCopyOptions};
    use fast_io::platform_copy::{CowSupport, record_probe_outcome};
    use std::os::unix::fs::symlink;

    /// The clone writes the final name with no temp file, so its create is
    /// the only confinement check between the generator's stat and the data
    /// landing. A destination parent swapped for a symlink that leaves the
    /// transfer root after that stat must be refused, with nothing created
    /// behind the link - not followed, and not quietly retried by the
    /// standard path.
    #[test]
    fn a_destination_parent_swapped_for_an_outside_symlink_is_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("dst");
        let outside = temp.path().join("outside");
        let source = temp.path().join("f");
        fs::create_dir(&root).expect("create root");
        fs::create_dir(&outside).expect("create outside");
        fs::write(&source, b"payload").expect("write source");
        symlink(&outside, root.join("sub")).expect("swap in the symlink");
        // Reach the create on any filesystem: the hint only skips the attempt.
        record_probe_outcome(&outside, CowSupport::Yes).expect("force the reflink hint");

        let metadata = fs::metadata(&source).expect("source metadata");
        let destination = root.join("sub/f");
        let mut context = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default(),
            None,
            root,
        );
        let result = try_clone(
            &mut context,
            &source,
            &destination,
            &metadata,
            MetadataOptions::default(),
            Path::new("sub/f"),
            None,
            false,
            metadata.file_type(),
            Some(Path::new("sub/f")),
            LocalCopyExecution::Apply,
            TransferFlags {
                append_allowed: false,
                append_verify: false,
                whole_file_enabled: true,
                inplace_enabled: false,
                partial_enabled: false,
                use_sparse_writes: false,
                compress_enabled: false,
                size_only_enabled: false,
                ignore_times_enabled: false,
                checksum_enabled: false,
                #[cfg(all(any(unix, windows), feature = "xattr"))]
                preserve_xattrs: false,
                xattrs_changed: false,
                #[cfg(all(any(unix, windows), feature = "acl"))]
                preserve_acls: false,
                redoing: false,
            },
        );

        let error = result.expect_err("a symlinked parent leaving the root is refused");
        // The errno, not its text: C libraries word ELOOP differently.
        assert!(
            matches!(
                error.kind(),
                LocalCopyErrorKind::Io { source, .. }
                    if source.raw_os_error() == Some(fast_io::errno::ELOOP)
            ),
            "the refusal is the confinement ELOOP: {error}"
        );
        assert_eq!(
            fs::read_dir(&outside).expect("list outside").count(),
            0,
            "nothing may be created behind the symlink"
        );
    }
}
