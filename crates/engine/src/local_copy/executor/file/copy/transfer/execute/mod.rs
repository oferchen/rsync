//! Main file transfer orchestration.
//!
//! Hosts [`execute_transfer_once`], the central function that drives a single
//! file copy pass: skip detection, backup, append-mode resume, delta signature,
//! writer-strategy selection (direct, inplace, temp-file), buffer allocation,
//! data copy, and post-transfer bookkeeping. The `verify_redo` module wraps it
//! to supply the second pass an `--append-verify` failure requires.
//!
//! # Submodules
//!
//! - `skip` - quick-check skip detection and metadata-only reuse recording
//! - `clonefile` - macOS APFS clonefile fast path (whole-file CoW)
//! - `ficlone` - Linux FICLONE fast path (whole-file CoW on Btrfs/XFS/bcachefs)
//! - `iouring` - Linux io_uring registered-buffer data-write fast path
//! - `wincopy` - Windows `CopyFileExW` / ReFS reflink fast path

#[cfg(target_os = "macos")]
mod clonefile;

/// Whether a failed CoW clone was refused by the destination's confinement walk
/// (a symlinked parent, `ELOOP`), which must propagate rather than fall back.
///
/// Every other failure is the clone failing to create the destination. The
/// standard copy path then stages its temp beside the destination and reports
/// that failure per file, as upstream reports its mkstemp (`receiver.c:486-489`);
/// upstream has no clone fast path to fail differently.
#[cfg(any(target_os = "macos", target_os = "linux", all(test, unix)))]
fn is_confinement_refusal(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(fast_io::errno::ELOOP)
}

/// Removes what a failed copy left behind.
///
/// A file cannot be copied onto itself. The destination is then the source, and
/// removing it could destroy the only copy. The file identity decides, because
/// two paths can name one file. Without an identity the file stays.
#[cfg(any(test, windows))]
fn remove_failed_copy(source: &Path, destination: &Path) {
    let file = |path| fast_io::same_fs::file_identity(path).map(|id| (id.volume_id, id.file_index));
    if let (Some(kept), Some(left)) = (file(source), file(destination))
        && kept != left
    {
        let _ = fs::remove_file(destination);
    }
}

#[cfg(test)]
mod failed_copy_tests {
    use super::remove_failed_copy;
    use std::fs;

    /// The destination can be the source under another path or as a hard link.
    #[test]
    fn the_cleanup_never_removes_the_source() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source = temp.path().join("source");
        fs::write(&source, "only copy").expect("write source");
        fs::create_dir(temp.path().join("dir")).expect("create directory");

        remove_failed_copy(&source, &source);
        let detour = temp.path().join("dir").join("..").join("source");
        remove_failed_copy(&source, &detour);
        assert_eq!(fs::read(&source).expect("source stays"), b"only copy");

        let link = temp.path().join("link");
        fs::hard_link(&source, &link).expect("hard link");
        remove_failed_copy(&source, &link);
        assert_eq!(fs::read(&link).expect("link stays"), b"only copy");
        assert_eq!(fs::read(&source).expect("source stays"), b"only copy");
    }

    #[test]
    fn the_cleanup_removes_an_unfinished_destination() {
        let temp = tempfile::tempdir().expect("temp dir");
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::write(&source, "whole").expect("write source");
        fs::write(&destination, "wh").expect("write destination");

        remove_failed_copy(&source, &destination);
        assert!(!destination.exists());
        assert_eq!(fs::read(&source).expect("source stays"), b"whole");
    }
}

#[cfg(all(test, unix))]
mod clone_fallback_tests {
    use super::is_confinement_refusal;
    use std::io;

    /// A clone that cannot create its destination falls through to the
    /// standard copy, which reports the failure per file like upstream.
    #[test]
    fn a_failed_clone_create_falls_through_to_the_standard_copy() {
        for errno in [
            fast_io::errno::EACCES,
            fast_io::errno::EPERM,
            fast_io::errno::EROFS,
            fast_io::errno::ENOSPC,
            fast_io::errno::EEXIST,
        ] {
            assert!(
                !is_confinement_refusal(&io::Error::from_raw_os_error(errno)),
                "errno {errno} must fall through to the standard copy"
            );
        }
    }

    /// A refused symlinked parent is a confinement decision and propagates.
    #[test]
    fn a_refused_symlink_parent_propagates() {
        assert!(is_confinement_refusal(&io::Error::from_raw_os_error(
            fast_io::errno::ELOOP
        )));
    }
}
#[cfg(target_os = "linux")]
mod ficlone;
#[cfg(all(target_os = "linux", feature = "iouring-data-writes"))]
mod iouring;
mod skip;
#[cfg(target_os = "windows")]
mod wincopy;

use std::fs;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use logging::{debug_log, info_log};

use ::metadata::MetadataOptions;

use crate::fuzzy::{FuzzyMatcher, trace_fuzzy_basis_selected};
use crate::local_copy::{
    CopyContext, CopyMethodKind, CreatedEntryKind, DeltaBasis, InplaceBackup, LocalCopyAction,
    LocalCopyChangeSet, LocalCopyError, LocalCopyExecution, LocalCopyMetadata, LocalCopyRecord,
};

use super::super::super::append::{AppendMode, determine_append_mode};
use super::super::super::comparison::{
    append_sum_head, block_sum_length, build_basis_signature, build_delta_signature,
};
use super::super::super::compute_backup_path;
use super::super::super::guard::{DestinationWriteGuard, remove_incomplete_destination};
use super::super::super::preallocate::{Reservation, maybe_preallocate_destination};
use super::finalize::finalize_guard_and_metadata;
use super::open::{open_alt_basis_source, source_open_error};
use super::write_strategy::{WriteStrategy, open_destination_writer, select_write_strategy};
use super::{TransferFlags, TransferOutcome};
use crate::local_copy::executor::{
    AltCopySource, AltDestBasis, full_fname, report_generator_failure,
};
use crate::local_copy::overrides::set_output_length;

use skip::try_skip_up_to_date;

/// Executes the data transfer for a single regular file.
///
/// This is the core transfer function that handles all write strategies
/// (append, inplace, temp-file, direct-write) and integrates delta transfer
/// when a usable basis file exists at the destination. The caller is
/// responsible for pre-checks (dry-run, size filters, link processing).
#[allow(clippy::too_many_arguments)]
pub(in crate::local_copy) fn execute_transfer_once(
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
    flags: TransferFlags,
    mode: LocalCopyExecution,
    copy_source_override: Option<AltCopySource>,
    // When `Some`, the copy reconstructs the file from a `--copy-dest` basis.
    // The transfer itemizes as a local change (`c`) compared against the basis
    // rather than a network transfer (`>`).
    // upstream: generator.c:1489 try_dests_reg() -
    // itemize(..., ITEM_LOCAL_CHANGE, ...).
    reference_basis: Option<PathBuf>,
    // A basis-directory file that matched nothing but is the delta basis for
    // the missing destination (generator.c:1505, :2636-2640).
    alt_dest_basis: Option<AltDestBasis>,
) -> Result<TransferOutcome, LocalCopyError> {
    #[cfg(not(all(unix, any(feature = "xattr", feature = "acl"))))]
    let _ = mode;

    let TransferFlags {
        append_allowed,
        append_verify,
        whole_file_enabled,
        inplace_enabled,
        partial_enabled,
        use_sparse_writes,
        compress_enabled,
        size_only_enabled: _,
        ignore_times_enabled: _,
        checksum_enabled: _,
        // Read straight off `flags` at the record site below, which needs it
        // after the transfer has run.
        xattrs_changed: _,
        // Consumed by the standard-path finalize call below on Unix; on
        // Windows the `CopyFileExW` fast path reconciles ADS itself, so this
        // field is unused in the standard path there.
        #[cfg(all(unix, feature = "xattr"))]
        preserve_xattrs,
        #[cfg(all(windows, feature = "xattr"))]
            preserve_xattrs: _,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        preserve_acls,
        redoing,
    } = flags;

    // upstream: flist.c:1859-1865 - stream a `--copy-devices` device as a
    // regular file of its readable byte length instead of the zero stat size.
    let device_as_file_size = context.copy_device_as_file_size(source, metadata);
    let file_size = device_as_file_size.unwrap_or(metadata.len());

    if let Some(existing) = existing_metadata
        && try_skip_up_to_date(
            context,
            source,
            destination,
            metadata,
            &metadata_options,
            record_path,
            existing,
            &flags,
            mode,
        )?
    {
        return Ok(TransferOutcome::Complete);
    }

    // When the exact destination is absent and --fuzzy is active, look for a
    // similarly-named file in the destination directory to serve as the delta
    // basis. upstream: generator.c:2181-2209 - when `statret != 0 &&
    // fuzzy_basis`, `find_fuzzy()` selects the closest-named candidate and the
    // generator uses it as `fnamecmp` (the delta basis) instead of sending the
    // whole file.
    //
    // A `--partial-dir` leaf that already exists as a regular file is upstream's
    // `partialptr`: the generator makes it `fnamecmp` (`FNAMECMP_PARTIAL_DIR`),
    // the delta basis, ahead of the destination AND any fuzzy candidate, and the
    // receiver rewrites the reconstruction into that same leaf in place
    // (`one_inplace`). Compute it once here so the basis selection below, the
    // in-place write strategy, and the delta loop all agree on the one file.
    // upstream: generator.c:2648-2655 + 2270-2274, receiver.c:1294-1296.
    let one_inplace_partial_file =
        super::write_strategy::one_inplace_partial_file(context, destination);
    let partial_dir_basis: Option<(&Path, fast_io::EntryMetadata)> = match one_inplace_partial_file
    {
        Some(ref leaf) if !whole_file_enabled => {
            fast_io::destination_at::symlink_metadata_secure(leaf)
                .ok()
                .map(|meta| (leaf.as_path(), meta))
        }
        _ => None,
    };

    // upstream: generator.c:2629-2640 - the alt-dest scan runs before the
    // partial-dir and fuzzy lookups. A `--partial-dir` leaf still replaces it as
    // `fnamecmp` (:2752-2756), and a found basis sets `statret = 0`, which
    // skips the fuzzy search (:2657).
    let alt_dest_basis = alt_dest_basis.filter(|_| {
        !whole_file_enabled && existing_metadata.is_none() && partial_dir_basis.is_none()
    });

    let fuzzy_basis = if !whole_file_enabled
        && existing_metadata.is_none()
        && partial_dir_basis.is_none()
        && alt_dest_basis.is_none()
    {
        // upstream: generator.c:934 compares against the source file's mtime
        // (whole seconds) for the fuzzy size/modtime fast-path.
        let target_mtime = metadata.modified().ok().map(system_time_to_unix_secs);
        find_fuzzy_basis(
            context,
            destination,
            relative,
            file_type,
            file_size,
            target_mtime,
        )
    } else {
        None
    };

    // The first pass may have left a destination of another length: an in-place
    // or `--partial` update of a source that shrank. Only the basis and
    // the old length come from the new look; the caller's stat still decides the
    // final mode.
    // upstream: generator.c:3163 - the redo runs recv_generator(), which stats
    // the destination again.
    let retained = match existing_metadata {
        Some(_) if redoing => match fast_io::destination_at::symlink_metadata(destination) {
            Ok(found) => Some(found),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(LocalCopyError::io(
                    "inspect existing destination",
                    destination.to_path_buf(),
                    error,
                ));
            }
        },
        _ => None,
    };
    let standing_metadata = if redoing {
        retained.as_ref()
    } else {
        existing_metadata
    };

    // Build delta signature BEFORE backup renames the destination away.
    // upstream: receiver.c - the basis file must be read while it still exists
    // at the destination path. If backup runs first, the rename causes ENOENT
    // which is_vanished_error() misclassifies as a source vanish (exit 24).
    let delta_signature = if !whole_file_enabled {
        let block_size = context.block_size_override();
        let algorithm = context.options().transfer_checksum_algorithm();
        let sum_length = block_sum_length(redoing);
        match partial_dir_basis {
            // upstream: generator.c:2752-2756 `prepare_to_open` - `partialptr`
            // overrides both the destination and any fuzzy basis as `fnamecmp`.
            Some((leaf, ref meta)) => {
                build_delta_signature(leaf, meta, block_size, algorithm, sum_length)?
            }
            None => match standing_metadata {
                Some(existing) if existing.is_file() => {
                    build_delta_signature(destination, existing, block_size, algorithm, sum_length)?
                }
                _ => match (&alt_dest_basis, &fuzzy_basis) {
                    (Some(basis), _) => build_basis_signature(
                        &basis.path,
                        &basis.metadata,
                        block_size,
                        algorithm,
                        sum_length,
                        DeltaBasis::AltDest,
                    )?,
                    (None, Some((path, meta))) => build_delta_signature(
                        path,
                        &fast_io::EntryMetadata::from(meta.clone()),
                        block_size,
                        algorithm,
                        sum_length,
                    )?,
                    (None, None) => None,
                },
            },
        }
    } else {
        None
    };

    // Track where the old destination ended up after a potential backup rename.
    // When --backup renames the basis file away, the delta transfer must read
    // matched blocks from the backup location instead of the original destination.
    // upstream: receiver.c - the basis fd is opened before make_backup() runs;
    // here we track the new path because we cannot hold the fd across the
    // temp-file/inplace writer setup.
    //
    // A fuzzy basis is likewise a file separate from the (absent) destination:
    // the writer creates a fresh destination while matched blocks are read from
    // the fuzzy candidate, so seed the override with its path.
    let mut delta_basis_override: Option<PathBuf> = alt_dest_basis
        .as_ref()
        .map(|basis| basis.path.clone())
        .or_else(|| fuzzy_basis.as_ref().map(|(path, _)| path.clone()));
    // Set when the delta is built against the `--inplace --backup` copy, the
    // basis upstream calls FNAMECMP_BACKUP.
    let mut backup_is_basis = false;
    // The first pass has already made the backup and, in these modes, left its
    // failed update under the destination's name: a second backup would replace
    // the good one with it.
    // upstream: generator.c:3149 `make_backups = -make_backups` ("avoid dup
    // backup w/inplace") and receiver.c:1025-1026 (`keep_partial && !partial_dir`,
    // "prevents double backup").
    let backup_made = redoing
        && (inplace_enabled
            || (partial_enabled && context.options().partial_directory_path().is_none()));
    let mut older_backup_replaced = false;
    if let Some(existing) = existing_metadata
        && !backup_made
    {
        // upstream: generator.c:2763,2806 - under --inplace, --backup COPIES the
        // pre-image aside (preserving the destination inode for the in-place
        // rewrite) rather than renaming the destination away. Only a regular-file
        // inplace update qualifies; every other entry keeps the rename path.
        let inplace_regular_backup = inplace_enabled
            && existing.is_file()
            && context.options().backup_enabled()
            && !context.mode().is_dry_run();
        if inplace_regular_backup {
            // upstream: generator.c:2806-2825 - the delta is built against the
            // backup copy (`fnamecmp_type = FNAMECMP_BACKUP`) while the
            // destination inode is rewritten in place; receiver.c:1100-1102
            // reads matched blocks from that backup. A backup name that cannot
            // be cleared or created skips the file (`goto cleanup`).
            match context.backup_existing_entry_copy(destination)? {
                InplaceBackup::Copied(backup_path) => {
                    if delta_signature.is_some() {
                        delta_basis_override = Some(backup_path);
                        backup_is_basis = true;
                    }
                }
                InplaceBackup::Vanished => {}
                InplaceBackup::Refused => return Ok(TransferOutcome::Complete),
            }
        } else {
            // upstream: rsync.c:957 - `make_backup(fname, False)` tries a
            // hard link into the backup area before renaming.
            match context.backup_existing_entry(
                destination,
                relative,
                existing.file_type(),
                false,
                "receiver",
            ) {
                Ok(made) => older_backup_replaced = made,
                Err(error) if context.delay_updates_enabled() => {
                    context.settle_delayed_backup(error)?;
                    return Ok(TransferOutcome::Complete);
                }
                // upstream: rsync.c:958-959 - `if (!ok)
                // exit_cleanup(RERR_FILEIO)`; the walk's
                // `report_commit_failure()` turns the tagged error into it.
                Err(error) => return Err(error),
            }
            // When a rename moved the basis file, delta transfer must read
            // matched blocks from the backup location. The delta signature is
            // only built for regular files, so this condition is sufficient.
            // upstream: receiver.c:1100-1102 (FNAMECMP_BACKUP).
            if delta_signature.is_some()
                && context.options().backup_enabled()
                && !context.mode().is_dry_run()
            {
                delta_basis_override = Some(compute_backup_path(
                    context.destination_root(),
                    destination,
                    None,
                    context.options().backup_directory(),
                    context.options().backup_suffix(),
                ));
            }
        }
    }

    // A non-regular source that is NOT a `--copy-devices` device (a FIFO,
    // socket, or a device without `--copy-devices`) is materialised as an empty
    // placeholder. A `--copy-devices` device (`device_as_file_size.is_some()`)
    // instead falls through to the generic read/write loop below, which streams
    // its `file_size` bytes just like a regular file (upstream sender.c:831-838).
    if !file_type.is_file() && device_as_file_size.is_none() {
        // A placeholder write carries no appended tail and no whole-file
        // checksum, so it can never fail verification.
        return super::special::copy_special_as_regular_file(
            context,
            source,
            destination,
            metadata,
            metadata_options,
            record_path,
            existing_metadata,
            destination_previously_existed,
            file_type,
            relative,
            mode,
            flags,
        )
        .map(|()| TransferOutcome::Complete);
    }

    // Fast path: macOS clonefile for new whole-file copies. Skipped for
    // `--copy-devices` devices, whose contents must be read/streamed (clonefile
    // clones extents by stat length, which is 0 for a device).
    #[cfg(target_os = "macos")]
    if device_as_file_size.is_none()
        && clonefile::eligible(
            context,
            existing_metadata,
            flags,
            copy_source_override.is_some(),
        )
        && clonefile::try_clone(
            context,
            source,
            destination,
            metadata,
            metadata_options.clone(),
            record_path,
            existing_metadata,
            destination_previously_existed,
            file_type,
            relative,
            mode,
            flags,
        )?
    {
        return Ok(TransferOutcome::Complete);
    }

    // Fast path: Windows CopyFileExW / ReFS reflink for new whole-file copies.
    // Without this branch the executor falls into the generic read/write loop
    // which on Windows degenerates into a synchronous 256 KiB ReadFile/WriteFile
    // copy. The dispatcher hands large files COPY_FILE_NO_BUFFERING and
    // attempts FSCTL_DUPLICATE_EXTENTS_TO_FILE on ReFS volumes first.
    #[cfg(target_os = "windows")]
    if device_as_file_size.is_none()
        && wincopy::eligible(
            context,
            existing_metadata,
            flags,
            copy_source_override.is_some(),
        )
        && wincopy::try_copy(
            context,
            source,
            destination,
            metadata,
            metadata_options.clone(),
            record_path,
            existing_metadata,
            destination_previously_existed,
            file_type,
            relative,
            mode,
            flags,
        )?
    {
        return Ok(TransferOutcome::Complete);
    }

    // Fast path: Linux FICLONE reflink for new whole-file copies on Btrfs,
    // XFS (reflink enabled), and bcachefs. Cross-filesystem / unsupported-fs
    // failures degrade to the generic read/write loop transparently.
    #[cfg(target_os = "linux")]
    if device_as_file_size.is_none()
        && ficlone::eligible(
            context,
            existing_metadata,
            flags,
            copy_source_override.is_some(),
        )
        && ficlone::try_clone(
            context,
            source,
            destination,
            metadata,
            metadata_options.clone(),
            record_path,
            existing_metadata,
            destination_previously_existed,
            file_type,
            relative,
            mode,
            flags,
        )?
    {
        return Ok(TransferOutcome::Complete);
    }

    let mut reader = match context.open_source_content(source) {
        Ok(reader) => reader,
        Err(error) => {
            context
                .summary_mut()
                .record_unopened_source(file_size, !destination_previously_existed);
            return Err(source_open_error(source, error));
        }
    };

    // The number of bytes to actually move, as opposed to `file_size`, which is
    // the length the scan recorded and which every decision above is made from.
    //
    // upstream: sender.c - `do_fstat` on the OPENED handle, then `map_file` and
    // `match_sums` size the transfer from `st.st_size`. A file appended to
    // between the file-list scan and the send - a live log, say - is therefore
    // sent whole; the recorded length is a basis for DECISIONS, never a ceiling
    // on the transfer. Reading it as a ceiling truncates the destination
    // silently, because the copy loop stops as soon as it has moved that many
    // bytes.
    //
    // `--copy-devices` is the one case that must keep the recorded value: a
    // device is streamed as `file_size` bytes (upstream sender.c:831-838) while
    // its own `st_size` is 0, so fstat here would bound the copy to nothing.
    let transfer_size = match device_as_file_size {
        Some(size) => size,
        None => {
            let opened = reader
                .metadata()
                .map_err(|error| LocalCopyError::io("copy file", source, error))?;
            context.note_opened_source(&opened);
            opened.len()
        }
    };
    let append_mode = determine_append_mode(
        append_allowed,
        append_verify,
        &mut reader,
        source,
        destination,
        existing_metadata,
        file_size,
    )?;

    // upstream: receiver.c - skip when dest >= source size in append mode
    if matches!(append_mode, AppendMode::Skip) {
        context.record_hard_link_for_path(source, metadata, destination);
        context.summary_mut().record_regular_file_matched();
        let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
            .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
        let total_bytes = Some(metadata_snapshot.len());
        context.record(LocalCopyRecord::new(
            record_path.to_path_buf(),
            LocalCopyAction::MetadataReused,
            0,
            total_bytes,
            Duration::default(),
            Some(metadata_snapshot),
        ));
        return Ok(TransferOutcome::Complete);
    }

    // `verify_failed` is upstream's `recv_ok == 0` for this file, decided before
    // the append rather than after it because the local executor can compare the
    // two prefixes directly. The append still runs: upstream retains the result
    // and re-deltas it in phase 2 (receiver.c:1514-1519, generator.c:3136-3182).
    let mut verify_failed = false;
    let append_offset = match append_mode {
        AppendMode::Append {
            offset,
            verify_failed: failed,
        } => {
            debug_log!(
                Send,
                2,
                "appending to {}: resuming at offset {}",
                record_path.display(),
                offset
            );
            verify_failed = failed;
            offset
        }
        AppendMode::Disabled | AppendMode::Skip => 0,
    };
    if append_offset > 0 {
        reader
            .seek(SeekFrom::Start(append_offset))
            .map_err(|error| LocalCopyError::io("copy file", source, error))?;
        // upstream: generator.c:2904-2915 - the append head describes the kept
        // prefix and carries no sums; the sender echoes it into the batch.
        let head = append_sum_head(
            append_offset,
            context.block_size_override(),
            context.options().transfer_checksum_algorithm(),
            block_sum_length(redoing),
        )?;
        context.record_batch_append(head, source, append_offset, append_verify)?;
    }

    // Discard the pre-computed delta signature when appending - delta transfer
    // is not applicable in append mode.
    let delta_signature = if append_offset > 0 {
        None
    } else {
        delta_signature
    };
    // A batch reader resolves the basis from the recorded type, so a delta
    // built against the partial-dir leaf or a fuzzy match must say so, or the
    // replay applies its blocks to the destination.
    // upstream: generator.c:2877-2882, sender.c:483-494.
    if delta_signature.is_some() {
        if partial_dir_basis.is_some() {
            context.record_batch_basis(protocol::FnameCmpType::PartialDir, &[])?;
        } else if backup_is_basis {
            context.record_batch_basis(protocol::FnameCmpType::Backup, &[])?;
        } else if let Some(basis) = alt_dest_basis.as_ref() {
            context.record_batch_basis(protocol::FnameCmpType::BasisDir(basis.index), &[])?;
        } else if existing_metadata.is_none_or(|existing| !existing.is_file())
            && let Some((path, _)) = fuzzy_basis.as_ref()
        {
            let xname = path.file_name().unwrap_or_default().as_encoded_bytes();
            context.record_batch_basis(protocol::FnameCmpType::Fuzzy(0), xname)?;
        }
    }

    // The override is the alt-basis file `basis_stat` chose (`--copy-dest`, or
    // `--link-dest` at match level 2). It is opened again here through the
    // alt-basis opener, so a name swapped after the check is not followed.
    // upstream: util1.c:480-527 copy_file() - owner_walk_parent() then
    // openat(O_RDONLY | O_NOFOLLOW). A failed open prints `open %s`
    // (FERROR_XFER), copy_altdest_file() adds `copy_file %s => %s` under
    // INFO_GTE(COPY, 1) (generator.c:1044), and recv_generator() then transfers
    // the file from the source (generator.c:1480-1487, :2631-2642).
    let mut copy_source_override = copy_source_override;
    let mut reference_basis = reference_basis;
    let opened_override = match copy_source_override.as_ref() {
        Some(override_source) => match open_alt_basis_source(override_source) {
            Ok(file) => Some(file),
            Err(error) => {
                report_generator_failure(
                    context,
                    &format!("open {}", full_fname(override_source.path())),
                    &error,
                );
                info_log!(
                    Copy,
                    1,
                    "copy_file {} => {}: {}",
                    override_source.path().display(),
                    destination.display(),
                    logging::upstream_errno_text(&error)
                );
                None
            }
        },
        None => None,
    };
    if opened_override.is_none() {
        copy_source_override = None;
        reference_basis = None;
    }
    let (mut reader, copy_source) = match (opened_override, copy_source_override.as_ref()) {
        (Some(file), Some(override_source)) => (file, override_source.path()),
        _ => (reader, source),
    };
    if copy_source_override.is_some() && append_offset > 0 {
        reader
            .seek(SeekFrom::Start(append_offset))
            .map_err(|error| LocalCopyError::io("copy file", copy_source, error))?;
    }

    let delay_updates_enabled = context.delay_updates_enabled();
    let mut guard = None;
    let mut staging_path: Option<PathBuf> = None;

    // `one_inplace_partial_file` (the `--partial-dir` leaf, upstream's
    // `partialptr`) was resolved once above where the delta basis is selected;
    // it is both the basis name and, under `one_inplace`, the file the
    // reconstruction is written into. upstream: generator.c:2649-2655 +
    // receiver.c:1294.
    let strategy = select_write_strategy(
        append_offset,
        inplace_enabled,
        partial_enabled,
        delay_updates_enabled,
        existing_metadata.is_some(),
        context.temp_directory_path().is_some(),
        one_inplace_partial_file.is_some(),
        destination,
    );
    // upstream: receiver.c:1386-1390 registers no cleanup name for a file
    // written in place, so an aborted transfer keeps what it wrote there
    // (cleanup.c:216 only unlinks `cleanup_fname`, the temp file).
    let writes_in_place = matches!(strategy, WriteStrategy::Append | WriteStrategy::Inplace);

    // Opt-in (`iouring-data-writes`): route eligible whole-file writes through the io_uring
    // registered-buffer path.
    #[cfg(all(target_os = "linux", feature = "iouring-data-writes"))]
    if iouring::eligible(
        context,
        strategy,
        delta_signature.is_some(),
        flags,
        append_offset,
        file_size,
    ) && iouring::try_dispatch(
        context,
        &mut reader,
        source,
        copy_source,
        destination,
        metadata,
        metadata_options.clone(),
        record_path,
        existing_metadata,
        destination_previously_existed,
        file_type,
        relative,
        mode,
        flags,
    )? {
        return Ok(TransferOutcome::Complete);
    }

    let mut writer = open_destination_writer(
        context,
        destination,
        record_path,
        append_offset,
        partial_enabled,
        strategy,
        one_inplace_partial_file.as_deref(),
        &mut guard,
        &mut staging_path,
    )?;

    // The length of the regular file being written in place, upstream's `size_r`
    // under `inplace_sizing`; `None` for a new file and for a device.
    // upstream: receiver.c:1416 passes `inplace || one_inplace`.
    let mut in_place_len = match strategy {
        WriteStrategy::Inplace | WriteStrategy::Append => standing_metadata
            .filter(|existing| existing.is_file())
            .map(fast_io::EntryMetadata::len),
        WriteStrategy::InplacePartialDir => {
            let target = one_inplace_partial_file.as_deref().unwrap_or(destination);
            let opened = writer
                .metadata()
                .map_err(|error| LocalCopyError::io("copy file", target, error))?;
            Some(opened.len())
        }
        _ => None,
    };
    let rewrites_whole = delta_signature.is_none()
        && matches!(
            strategy,
            WriteStrategy::Inplace | WriteStrategy::InplacePartialDir
        );
    // upstream: receiver.c:527-530 - "The most compatible way to create a sparse
    // file is to start with no length." Upstream does so even when the
    // destination is the source, and then loses everything past the data it has
    // already read. That file keeps its contents here, and its zero runs are
    // punched as they are for a delta.
    if rewrites_whole
        && whole_file_enabled
        && use_sparse_writes
        && in_place_len.is_some()
        && fast_io::same_fs::same_open_file(&reader, &writer) == Some(false)
        && set_output_length(&writer, 0).is_ok()
    {
        in_place_len = Some(0);
    }

    let preallocate_target = guard
        .as_ref()
        .map_or(destination, |existing_guard| existing_guard.staging_path());
    // upstream: receiver.c:521 - preallocated_len records how much of the file
    // has reserved blocks so a later sparse zero run inside that extent is
    // punched into a hole rather than seeked over (which would leave the
    // preallocated blocks allocated). Under --sparse the reservation must span
    // the file's size for the punch to reach it, so the sparse setting selects
    // the reservation upstream makes.
    // upstream: syscall.c:3143 - `sparse_files <= 0` selects FALLOC_FL_KEEP_SIZE.
    // upstream: receiver.c:518 - in place, only a file that grows is reserved
    // (`!inplace_sizing || total_size > size_r`).
    let mut preallocated_len = maybe_preallocate_destination(
        &mut writer,
        preallocate_target,
        file_size,
        append_offset.max(in_place_len.unwrap_or(0)),
        context
            .preallocate_enabled()
            .then(|| Reservation::for_sparse(use_sparse_writes)),
    )?;
    // upstream: receiver.c:525-533 - the inplace branch (`preallocated_len =
    // size_r`) is an `else if` reached only when the preallocate branch
    // (receiver.c:518) did NOT run. A non-zero reservation above IS that branch
    // having run, so leave it alone. Otherwise an interior zero run inside the
    // old contents must be punched; seeking over it would leave old bytes. A
    // file emptied above has none left, so its zero runs are plain holes.
    if preallocated_len == 0 {
        preallocated_len = in_place_len.unwrap_or(0);
    }

    // Acquire the copy buffer lazily: paths that move no bytes through it
    // (empty files, fully-resumed append) never allocate. Files that do read
    // and write take a pool-default-sized buffer via `acquire_from`, whose
    // thread-local cache reuses one buffer across sequential files on a worker
    // thread. This keeps copy-buffer allocations O(worker threads) rather than
    // O(files), the churn a per-file `acquire_controlled_from` produced by
    // requesting a file-size-adaptive size that never matched the pool default.
    let copy_bytes_remaining = file_size.saturating_sub(append_offset);
    let needs_buffer = copy_bytes_remaining > 0 || delta_signature.is_some();
    let mut pool_guard = if needs_buffer && context.use_buffer_pool() {
        Some(super::super::super::super::super::BufferPool::acquire_from(
            context.buffer_pool(),
        ))
    } else {
        None
    };
    let mut direct_buffer = if needs_buffer && pool_guard.is_none() {
        vec![0u8; super::super::super::super::super::adaptive_buffer_size(file_size)]
    } else {
        Vec::new()
    };
    let buffer: &mut [u8] = if let Some(ref mut guard) = pool_guard {
        guard.as_mut_slice()
    } else {
        &mut direct_buffer
    };

    let start = Instant::now();

    // When a backup RENAME moved the basis file (non-inplace --backup) or a
    // fuzzy basis is used, point the delta transfer at that separate location so
    // it reads matched blocks from there while the writer builds a fresh
    // destination. Under `--inplace --backup` the destination is instead copied
    // aside (inode preserved) and rewritten in place, and the delta reads its
    // matched blocks from that copy.
    //
    // A `one_inplace` `--partial-dir` update overrides both: the leaf IS the
    // basis and IS the writer's file (the InplacePartialDir strategy opened it,
    // untruncated when a delta exists), so the reconstruction reads and rewrites
    // it in place exactly as upstream's `updating_basis_or_equiv` path does
    // (receiver.c:1296). The basis is therefore NOT separate from the writer.
    let delta_basis = match one_inplace_partial_file {
        Some(ref leaf) => leaf.as_path(),
        None => delta_basis_override.as_deref().unwrap_or(destination),
    };
    // The basis role decides the delta loop's two in-place flags.
    // - upstream: receiver.c:1296 `one_inplace` sets `updating_basis_or_equiv`,
    //   so a `--partial-dir` leaf the InplacePartialDir writer holds open is
    //   rewritten in place even without the `--inplace` flag.
    // - The `--inplace --backup` copy is a basis separate from the in-place
    //   writer (sender.c:688-689, receiver.c:1298).
    // - Any other separate basis (renamed backup, fuzzy) sits beside a freshly
    //   created destination with nothing to skip over.
    let basis_role = if one_inplace_partial_file.is_some() {
        DeltaBasis::UpdatedInPlace
    } else if backup_is_basis {
        DeltaBasis::BackupOfInPlace
    } else if alt_dest_basis.is_some() && delta_signature.is_some() {
        DeltaBasis::AltDest
    } else if delta_basis_override.is_none() && context.inplace_enabled() {
        DeltaBasis::UpdatedInPlace
    } else {
        DeltaBasis::Separate
    };
    // Snapshot the short-read counter so the check below sees only THIS
    // pass's report, not one an earlier file already recorded.
    let source_read_events_before = context.source_read_events();
    context.arm_literal_latch(
        guard
            .as_ref()
            .and_then(DestinationWriteGuard::pending_promotion),
    );
    // The backup above has already replaced the older one. Stopping now would
    // lose that one although the file was not updated, so the kernel copy of
    // this file runs to its end and the run stops before its next change.
    // upstream: rsync.c:956-962 finish_transfer() makes the backup after the
    // copy; once #9077 does that here too, this exception goes (#9328).
    let kernel_stop: fn() -> bool = if older_backup_replaced {
        || false
    } else {
        fast_io::signal::shutdown_requested
    };
    #[cfg(test)]
    crate::local_copy::overrides::run_content_copy_hook(destination);
    let copy_result = context.copy_file_contents(
        &mut reader,
        &mut writer,
        buffer,
        use_sparse_writes,
        compress_enabled,
        whole_file_enabled,
        source,
        delta_basis,
        record_path,
        delta_signature.as_ref(),
        transfer_size,
        append_offset,
        preallocated_len,
        start,
        basis_role,
        kernel_stop,
    );
    // upstream: receiver.c:696-704 - "inplace: New data could be shorter than
    // old data." Only a copy that ran to its end is cut, so an interrupted one
    // keeps the rest of the old file. The sparse writer and the delta loop set
    // the length themselves.
    if let Ok(outcome) = &copy_result
        && rewrites_whole
        && !use_sparse_writes
        && in_place_len.is_some()
    {
        let written = outcome.literal_bytes();
        if !cut_to_written_length(context, &writer, destination, written) {
            context.note_undelivered(destination);
        }
    }
    if context.take_literal_latch()
        && let Some(existing_guard) = guard.as_mut()
    {
        existing_guard.note_literal();
    }

    // On Linux, keep writer alive for fd-based metadata (fchmod/fchown/futimens).
    // On macOS/APFS, fd-based metadata shifts cost to close(), so drop early.
    #[cfg(target_os = "linux")]
    let mut writer_for_metadata: Option<fs::File> = Some(writer);
    #[cfg(not(target_os = "linux"))]
    let mut writer_for_metadata: Option<fs::File> = {
        drop(writer);
        None
    };

    let staging_path_for_links = guard
        .as_ref()
        .map(|existing_guard| existing_guard.staging_path().to_path_buf())
        .or_else(|| staging_path.take());

    let outcome = match copy_result {
        Ok(outcome) => {
            // A short source read during this pass means the staged bytes end
            // in a stale tail: the copy stopped at the shrunken source's new
            // EOF but everything already written came from the longer
            // pre-shrink content. Committing that publishes an inconsistent
            // destination, so discard the staged result exactly like the
            // error path below and hand the file back to `execute_transfer`
            // for one bounded redo. The diagnostic and the exit-23 flags were
            // already recorded by `note_short_source_read`, and they stay
            // recorded whether or not the redo lands.
            //
            // upstream: the sender corrupts the whole-file checksum on a read
            // error (match.c:509-522), so the receiver fails verification,
            // unlinks the temp file (receiver.c:1495 `do_unlink_at(fnametmp)`)
            // and requests the phase-2 resend (receiver.c:1534-1537).
            if context.source_read_events() != source_read_events_before {
                drop(writer_for_metadata.take());
                if let Some(guard) = guard.take() {
                    guard.discard();
                }
                // Mirror the error path: a partial-mode discard() finalised
                // the temp onto its partial destination (upstream's retained
                // partial, receiver.c:1478-1493); a plain new file is removed.
                if existing_metadata.is_none() && !partial_enabled {
                    remove_incomplete_destination(destination);
                }
                return Ok(TransferOutcome::SourceChanged);
            }

            if let Err(timeout_error) = context.enforce_time_limits() {
                drop(writer_for_metadata.take());
                if let Some(guard) = guard.take() {
                    guard.abort();
                }
                // In --partial/--partial-dir mode discard() finalised the temp
                // onto its partial destination; removing it here would defeat
                // the whole point of keeping the partial.
                if existing_metadata.is_none() && !partial_enabled {
                    remove_incomplete_destination(destination);
                }
                return Err(timeout_error);
            }

            // Batch capture: for whole-file transfers (no delta), capture the
            // entire file content as token literals. Delta transfers already
            // capture ops inline in flush_literal_chunk/copy_matched_block.
            // upstream: match.c:match_sums() - whole-file path writes literals.
            if delta_signature.is_none() {
                // upstream: match.c:485-488 - an append sends only the tail as literal.
                context.finish_read_loop_whole_file(file_size.saturating_sub(append_offset));
            }

            // Write the token end marker to the batch file for this file.
            // upstream: token.c:simple_send_token() with token=-1 writes 0.
            context.finalize_batch_file_delta(source)?;

            outcome.with_compressed_bytes(context.compressed_file_bytes(compress_enabled))
        }
        Err(error) => {
            drop(writer_for_metadata.take());
            if let Some(guard) = guard.take() {
                guard.abort();
            }
            if existing_metadata.is_none() && !partial_enabled && !writes_in_place {
                remove_incomplete_destination(destination);
            }
            return Err(error);
        }
    };

    context.register_created_path(
        destination,
        CreatedEntryKind::File,
        destination_previously_existed,
    );

    let hard_link_path = if delay_updates_enabled {
        staging_path_for_links.as_deref().unwrap_or(destination)
    } else {
        destination
    };
    context.record_hard_link(metadata, hard_link_path);

    let elapsed = start.elapsed();

    // EMA throughput sample feeds dynamic buffer sizing.
    if context.use_buffer_pool() {
        let pool = context.buffer_pool();
        pool.record_transfer(outcome.literal_bytes() as usize, elapsed);
    }

    let compressed_bytes = outcome.compressed_bytes();
    context.summary_mut().record_file(
        file_size,
        outcome.literal_bytes(),
        outcome.matched_bytes(),
        compressed_bytes,
    );
    context
        .summary_mut()
        .record_copy_method(CopyMethodKind::Standard);
    context.summary_mut().record_elapsed(elapsed);
    // upstream: only receive_data() -> write_file() credits touched blocks
    // (fileio.c:269-270). A --copy-dest / match-level-2 --link-dest basis copy
    // is upstream's copy_altdest_file() -> copy_file() (generator.c:1035), which
    // writes through full_write() and is never counted.
    if copy_source_override.is_none() {
        context
            .summary_mut()
            .record_touched_blocks(outcome.touched_blocks());
    }

    let mut metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, None)
        .virtualize_fake_super(source, context.sender_options().fake_super_enabled());
    if let Some(size) = device_as_file_size {
        metadata_snapshot = metadata_snapshot.virtualize_copy_device_as_file(size);
    }
    let total_bytes = Some(metadata_snapshot.len());
    let wrote_data = outcome.literal_bytes() > 0 || append_offset > 0;

    // upstream: generator.c:1489 try_dests_reg() - a `--copy-dest` reconstruction
    // itemizes the attribute columns against the alternate basis (`sxp->st`), not the
    // (absent) prior destination, and never sets ITEM_IS_NEW. Comparing source
    // against the basis with `destination_previously_existed = true` keeps the
    // size/time/perm slots blank when the source already matched the basis.
    let basis_metadata = match reference_basis.as_deref() {
        Some(path) => match fs::symlink_metadata(path) {
            Ok(meta) => Some(fast_io::EntryMetadata::from(meta)),
            Err(error) => {
                return Err(LocalCopyError::io(
                    "inspect reference basis",
                    path.to_path_buf(),
                    error,
                ));
            }
        },
        None => None,
    };
    let is_reference_copy = basis_metadata.is_some();
    let change_set = LocalCopyChangeSet::for_file_with_checksum(
        metadata,
        if is_reference_copy {
            basis_metadata.as_ref()
        } else {
            existing_metadata
        },
        &metadata_options,
        is_reference_copy || destination_previously_existed,
        wrote_data && !is_reference_copy,
        flags.xattrs_changed,
        flags.acls_enabled(),
        flags.checksum_enabled,
        context.options().modify_window(),
    );
    // upstream: generator.c itemizes a recreated --fake-super device with
    // ITEM_REPORT_CHANGE ('c') when its %stat rdev/type differs from the
    // destination's, even though the placeholder bytes are identical. The node
    // is recreated, so ITEM_REPORT_TIME is set too - rendered 'T' when times
    // are not preserved (the mtime is reset to the transfer time).
    #[cfg(all(unix, feature = "xattr"))]
    let change_set = if metadata_options.fake_super_enabled()
        && destination_previously_existed
        && super::super::super::comparison::fake_super_stat_differs(
            ::metadata::load_fake_super(source).ok().flatten().as_ref(),
            destination,
        ) {
        let change_set = change_set.with_checksum_changed(true);
        if metadata_options.times() {
            change_set
        } else {
            change_set.with_time_change(Some(crate::local_copy::TimeChange::TransferTime))
        }
    } else {
        change_set
    };
    let action = if is_reference_copy {
        LocalCopyAction::ReferenceCopied
    } else {
        LocalCopyAction::DataCopied
    };
    context.record(
        LocalCopyRecord::new(
            record_path.to_path_buf(),
            action,
            outcome.literal_bytes(),
            total_bytes,
            elapsed,
            Some(metadata_snapshot),
        )
        .with_change_set(change_set)
        .with_creation(!is_reference_copy && !destination_previously_existed),
    );

    if let Err(timeout_error) = context.enforce_time_limits() {
        drop(writer_for_metadata.take());
        if existing_metadata.is_none() {
            remove_incomplete_destination(destination);
        }
        return Err(timeout_error);
    }

    // upstream: receiver.c:1495-1522 - a pass that failed verification unlinks
    // its temp file ("discarded") but leaves an in-place update where it is
    // ("retained"); both are resent in phase 2 with full-width sums.
    if outcome.verification_failed() {
        if let Some(guard) = guard.take() {
            drop(writer_for_metadata.take());
            guard.discard();
            if existing_metadata.is_none() && !partial_enabled {
                remove_incomplete_destination(destination);
            }
            return Ok(TransferOutcome::ChecksumMismatch);
        }
        verify_failed = true;
    }

    finalize_guard_and_metadata(
        context,
        guard,
        destination,
        metadata,
        metadata_options,
        mode,
        source,
        record_path,
        relative,
        file_type,
        destination_previously_existed,
        delay_updates_enabled,
        &mut writer_for_metadata,
        existing_metadata,
        verify_failed,
        #[cfg(all(unix, feature = "xattr"))]
        preserve_xattrs,
        #[cfg(all(any(unix, windows), feature = "acl"))]
        preserve_acls,
    )?;

    // upstream: receiver.c:1416 - `recv_ok = receive_data(...)` compares the
    // sender's whole-file checksum against the receiver's. The local executor
    // reduces that comparison to the pre-append prefix comparison recorded in
    // `verify_failed` (see `determine_append_mode`), because both sides sum the
    // same appended tail.
    Ok(if verify_failed {
        TransferOutcome::VerificationFailed
    } else {
        TransferOutcome::Complete
    })
}

/// Sets the length of a file that was written in place, through the descriptor
/// the data went to, and returns whether that worked.
///
/// A refusal is one line for this file: the run goes on, the file still gets
/// its attributes, and the exit code becomes 23.
///
/// upstream: receiver.c:700-704 - `rsyserr(FERROR_XFER, errno, "ftruncate
/// failed on %s", full_fname(fname))`, with no `goto` after it.
pub(super) fn cut_to_written_length(
    context: &mut CopyContext,
    writer: &fs::File,
    destination: &Path,
    written: u64,
) -> bool {
    if let Err(error) = set_output_length(writer, written) {
        logging::escape::eprint_terminal_fmt(format_args!(
            "rsync: [receiver] ftruncate failed on {}: {}",
            full_fname(destination),
            crate::local_copy::upstream_io_error(&error)
        ));
        context.record_create_error();
        return false;
    }
    true
}

/// Finds a fuzzy delta basis for `destination` when the exact destination is
/// absent and `--fuzzy` is active.
///
/// Scans the destination directory for the closest similarly-named regular
/// file, reusing the shared [`FuzzyMatcher`] scorer. On a hit, emits the
/// `--debug=FUZZY` selection line and returns the candidate's path and
/// metadata so the caller can build a delta signature against it.
///
/// upstream: generator.c:912 - `find_fuzzy()` selects the basis and the
/// generator announces `"fuzzy basis selected for %s: %s"` at
/// `DEBUG_GTE(FUZZY, 1)` before using it as `fnamecmp`.
fn find_fuzzy_basis(
    context: &CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    file_type: fs::FileType,
    file_size: u64,
    target_mtime: Option<i64>,
) -> Option<(PathBuf, fs::Metadata)> {
    if context.fuzzy_level_enabled() == 0 || !file_type.is_file() {
        return None;
    }

    let target_name = destination.file_name()?;
    let dest_dir = destination.parent()?;

    let matcher = FuzzyMatcher::with_level(context.fuzzy_level_enabled());
    let candidate = matcher.find_fuzzy_basis(target_name, dest_dir, file_size, target_mtime)?;

    let meta = fs::symlink_metadata(&candidate.path).ok()?;
    if !meta.is_file() {
        return None;
    }

    // upstream: generator.c:2201-2207 - announce the selected basis at FUZZY,1
    // as `"fuzzy basis selected for %s: %s"`, where the target is `fname` (the
    // relative transfer path) and the basis is `f_name(fuzzy_file)` - the
    // basis's relative flist name, not an absolute filesystem path. The basis
    // shares the target's directory, so its relative name is the target's
    // parent joined with the candidate basename.
    let target_rel = relative.unwrap_or(destination);
    let target_display = target_rel.display().to_string();
    let basis_display = match (target_rel.parent(), candidate.path.file_name()) {
        (Some(parent), Some(basis_name)) if !parent.as_os_str().is_empty() => {
            parent.join(basis_name).display().to_string()
        }
        (_, Some(basis_name)) => Path::new(basis_name).display().to_string(),
        (_, None) => candidate.path.display().to_string(),
    };
    trace_fuzzy_basis_selected(&target_display, &basis_display);

    Some((candidate.path, meta))
}

/// Converts a [`std::time::SystemTime`] to whole seconds since the Unix epoch
/// for the fuzzy size/modtime fast-path comparison. upstream: generator.c:934
/// `same_time(fp->modtime, 0, file->modtime, 0)`.
fn system_time_to_unix_secs(time: std::time::SystemTime) -> i64 {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(delta) => delta.as_secs() as i64,
        Err(err) => -(err.duration().as_secs() as i64),
    }
}
