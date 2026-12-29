//! File-type-specific copy handlers for source entries.

use std::fs;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::local_copy::{
    CopyContext, LocalCopyAction, LocalCopyArgumentError, LocalCopyError, LocalCopyMetadata,
    LocalCopyPlan, LocalCopyRecord,
};
use crate::local_copy::{is_device, is_fifo};
use ::metadata::MetadataOptions;

use super::super::{
    EntryOrigin, capture_batch_file_entry, copy_device, copy_directory_recursive,
    copy_directory_walk_one_level, copy_fifo, copy_file, copy_symlink, non_empty_path,
    prefetch_operand_checksum, symlink_target_is_safe, transcode_filename_component,
};
use super::destination::{compute_special_target_path, compute_target_path};
use super::metadata::resolve_effective_metadata;
use super::types::SourceProcessingContext;

/// Records a skipped symlink in the copy context.
///
/// Centralizes the "skip symlink" behavior so the main copy loop
/// stays focused on control flow and delegates reporting details.
fn record_skipped_symlink(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &fs::Metadata,
    record_path: Option<&Path>,
) {
    context.summary_mut().record_symlink_total();
    if let Some(relative_path) = record_path {
        match fs::read_link(source_path) {
            Ok(target) => {
                // Same NONREG notice record_skipped_non_regular would emit; only
                // the record differs, since this one carries a link-target
                // snapshot. Without this the notice would exist solely as a
                // verbose-renderer event and never appear at default verbosity.
                context.note_skipped_non_regular(relative_path);
                let metadata_snapshot = LocalCopyMetadata::from_metadata(metadata, Some(target));
                let record = LocalCopyRecord::new(
                    relative_path.to_path_buf(),
                    LocalCopyAction::SkippedNonRegular,
                    0,
                    None,
                    Duration::default(),
                    Some(metadata_snapshot),
                );
                context.record(record);
            }
            Err(_) => {
                context.record_skipped_non_regular(Some(relative_path));
            }
        }
    }
}

/// Lists a parent directory a `--relative` operand implies in the batch and the
/// wire model. A parent whose ACL or xattrs cannot be read is left out, as
/// upstream leaves it out.
///
/// upstream: flist.c:2455-2513 send_implied_dirs(), flist.c:2940-2942 for the
/// `.` of a leading `./`.
pub(super) fn capture_implied_parent(
    context: &mut CopyContext,
    source_dir: &Path,
    destination_dir: &Path,
    relative: &Path,
    metadata: &Metadata,
) -> Result<(), LocalCopyError> {
    if context.batch_writer().is_none() && !context.wire_tally_active() {
        return Ok(());
    }
    if !read_operand_attrs(context, source_dir, metadata, relative) {
        return Ok(());
    }
    let captured = capture_batch_file_entry(
        context,
        source_dir,
        destination_dir,
        relative,
        metadata,
        EntryOrigin::ImpliedParent,
        0,
    );
    context.take_entry_attrs();
    captured
}

/// Reads an operand's ACL and xattrs into the entry slot as the sender half
/// lists it; `false` when the read failed and the operand is dropped.
///
/// upstream: flist.c:2054-2091 send_file_name().
fn read_operand_attrs(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &Metadata,
    name: &Path,
) -> bool {
    match context.read_source_attrs(source_path, metadata, name) {
        Some(attrs) => {
            context.set_entry_attrs(attrs);
            true
        }
        None => false,
    }
}

/// Handles copying a directory source that should have its contents copied.
///
/// This is for sources specified with a trailing slash (copy contents, not
/// the directory itself). Returns true if the source was handled.
pub(super) fn handle_directory_contents_copy(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &Metadata,
    relative_root: Option<&PathBuf>,
    destination_path: &Path,
    root_device: Option<u64>,
) -> Result<bool, LocalCopyError> {
    let recursion_enabled = context.recursive_enabled();
    let dirs_enabled = context.dirs_enabled();

    if let Some(root) = relative_root
        && !context.allows(root.as_path(), true)
    {
        return Ok(true);
    }

    if !recursion_enabled && !dirs_enabled {
        // upstream: flist.c:2976 - `rprintf(FINFO, "skipping directory %s\n",
        // fbuf)`, where `fbuf` is the operand AFTER the `dir`/`fn` split. A
        // trailing-slash operand is split into `dir = <path>` and `fn = "."`
        // (flist.c:2837-2845), so the name upstream prints is a bare `.` - not
        // nothing. Without the fallback the whole line disappeared for every
        // DOTDIR spelling (`dir/`, `dir/.`), which is the one shape this
        // handler exists to serve.
        let skip_relative = relative_root
            .and_then(|root| non_empty_path(root.as_path()))
            .unwrap_or_else(|| Path::new("."));
        context.summary_mut().record_directory_total();
        context.record_skipped_directory(Some(skip_relative));
        return Ok(true);
    }

    let target_root = relative_root.map_or_else(
        || destination_path.to_path_buf(),
        |root| destination_path.join(root),
    );

    // Trailing-slash copy: contents become the transfer root directly,
    // so no extra prefix in the relative path.
    context.set_safety_depth_offset(0);

    // A trailing-slash source is listed as "." (DOTDIR_NAME), but under
    // `--relative` as the directory itself (SLASH_ENDING_NAME).
    // upstream: flist.c:2893-2907 send_file_list()
    let listed_name = relative_root
        .and_then(|root| non_empty_path(root.as_path()))
        .unwrap_or_else(|| Path::new("."));
    if !read_operand_attrs(context, source_path, metadata, listed_name) {
        return Ok(true);
    }
    capture_batch_file_entry(
        context,
        source_path,
        &target_root,
        listed_name,
        metadata,
        EntryOrigin::Operand,
        0,
    )?;

    // upstream: flist.c:3003 - trailing-slash sources (DOTDIR_NAME /
    // SLASH_ENDING_NAME) walk their immediate children even when global
    // recursion is off, so `--files-from` entries like `from/./` and
    // `subsubdir2/` populate the destination with one level of contents.
    context.note_delete_top_dir(&target_root);
    if context.recursive_enabled() {
        copy_directory_recursive(
            context,
            source_path,
            &target_root,
            metadata,
            relative_root.and_then(|root| non_empty_path(root.as_path())),
            root_device,
        )?;
    } else {
        copy_directory_walk_one_level(
            context,
            source_path,
            &target_root,
            metadata,
            relative_root.and_then(|root| non_empty_path(root.as_path())),
            root_device,
        )?;
    }

    Ok(true)
}

/// Handles copying a directory source (the directory itself, not just contents).
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_directory_copy(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &Metadata,
    relative_root: Option<&PathBuf>,
    destination_path: &Path,
    destination_base: &Path,
    destination_behaves_like_directory: bool,
    root_device: Option<u64>,
) -> Result<(), LocalCopyError> {
    let recursion_enabled = context.recursive_enabled();
    let dirs_enabled = context.dirs_enabled();

    let name = source_path.file_name().ok_or_else(|| {
        LocalCopyError::invalid_argument(LocalCopyArgumentError::DirectoryNameUnavailable)
    })?;

    let relative = relative_root
        .cloned()
        .unwrap_or_else(|| PathBuf::from(Path::new(name)));

    if !context.allows(&relative, true) {
        return Ok(());
    }

    if !recursion_enabled && !dirs_enabled {
        context.summary_mut().record_directory_total();
        let record_relative = non_empty_path(relative.as_path());
        context.record_skipped_directory(record_relative);
        return Ok(());
    }

    // upstream: main.c:800 get_local_name() - when `file_total > 1 ||
    // trailing_slash` the destination is treated as a directory and the source
    // directory name is kept as a path component. For a no-trailing-slash
    // directory source `file_total > 1` holds exactly when the directory is
    // non-empty; the orchestrator detects that single-source case, pre-creates
    // the destination root (emitting `created directory <dest>` and counting
    // it, as upstream do_mkdir + FLAG_DIR_CREATED does), and sets
    // `destination_behaves_like_directory`. An empty source directory
    // (file_total == 1) keeps the flag false and is materialised AS the
    // destination (its own name dropped), matching `rsync -r empty n` -> `n/`.
    let target = if destination_behaves_like_directory {
        // upstream: flist.c:2004-2027 + flist.c:1062-1076 - filename is
        // transcoded LOCAL -> wire -> REMOTE; for local-copy this
        // collapses to LOCAL -> REMOTE applied here before joining.
        let converted = transcode_filename_component(name, context.options().iconv());
        destination_base.join(Path::new(&*converted))
    } else {
        destination_path.to_path_buf()
    };

    // Non-trailing-slash copy: the relative path starts with the source
    // directory name, which inflates the depth seen by safe-links checks.
    // Record an offset of 1 so that safety-relative paths exclude it.
    context.set_safety_depth_offset(1);

    if !read_operand_attrs(context, source_path, metadata, &relative) {
        return Ok(());
    }
    // upstream: flist.c:3003-3024 send_file_list() - with `-r` the source
    // directory is sent with FLAG_TOP_DIR | FLAG_CONTENT_DIR, without it a
    // plain name carries neither. Capture it so the batch file matches
    // upstream's wire format.
    let origin = if recursion_enabled {
        EntryOrigin::Operand
    } else {
        EntryOrigin::WithoutContents
    };
    capture_batch_file_entry(
        context,
        source_path,
        &target,
        &relative,
        metadata,
        origin,
        0,
    )?;

    context.note_delete_top_dir(&target);
    copy_directory_recursive(
        context,
        source_path,
        &target,
        metadata,
        non_empty_path(relative.as_path()),
        root_device,
    )?;
    Ok(())
}

/// Handles copying a symlink source.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_symlink_copy(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &Metadata,
    metadata_options: &MetadataOptions,
    record_path: Option<&Path>,
    destination_path: &Path,
    destination_base: &Path,
    name: &std::ffi::OsStr,
    destination_behaves_like_directory: bool,
    prefer_root_destination: bool,
) -> Result<(), LocalCopyError> {
    // upstream: generator.c:1679 list_file_entry() lists every flist entry,
    // so `--list-only` must record the symlink (dry-run only reports it) even
    // when `--links` is off; a real transfer without `--links` still skips it.
    if context.links_enabled()
        || context.list_only_enabled()
        || dereferences_unsafe_operand(context, source_path, record_path)
    {
        let target = compute_special_target_path(
            destination_path,
            destination_base,
            name,
            destination_behaves_like_directory,
            prefer_root_destination,
            context.options().iconv(),
        );

        // --copy-unsafe-links may copy a directory here.
        context.note_delete_top_dir(&target);
        copy_symlink(
            context,
            source_path,
            &target,
            metadata,
            metadata_options,
            record_path,
        )
    } else {
        record_skipped_symlink(context, source_path, metadata, record_path);
        Ok(())
    }
}

/// Reports whether `--copy-unsafe-links` turns this operand symlink into a
/// copy of its referent.
///
/// upstream: flist.c:485-509 readlink_stat() dereferences an unsafe link
/// before `-l` is consulted, so the operand reaches [`copy_symlink`] (which
/// performs the copy) even when links are not preserved.
fn dereferences_unsafe_operand(
    context: &CopyContext,
    source_path: &Path,
    record_path: Option<&Path>,
) -> bool {
    context.copy_unsafe_links_enabled()
        && record_path.is_some_and(|relative| {
            fs::read_link(source_path).is_ok_and(|target| {
                !symlink_target_is_safe(&target, context.strip_safety_prefix(relative))
            })
        })
}

/// Handles copying a FIFO (named pipe) source.
///
/// Returns true if the caller should continue to the next source.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_fifo_copy(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &Metadata,
    metadata_options: &MetadataOptions,
    record_path: Option<&Path>,
    destination_path: &Path,
    destination_base: &Path,
    name: &std::ffi::OsStr,
    destination_behaves_like_directory: bool,
    prefer_root_destination: bool,
) -> Result<bool, LocalCopyError> {
    // upstream: generator.c:1679 list_file_entry() lists FIFOs/sockets in
    // `--list-only` output regardless of `--specials`; a real transfer without
    // `--specials` still skips them.
    if !context.specials_enabled() && !context.list_only_enabled() {
        context.record_skipped_non_regular(record_path);
        return Ok(true);
    }

    let target = compute_special_target_path(
        destination_path,
        destination_base,
        name,
        destination_behaves_like_directory,
        prefer_root_destination,
        context.options().iconv(),
    );

    copy_fifo(
        context,
        source_path,
        &target,
        metadata,
        metadata_options,
        record_path,
    )?;

    Ok(false)
}

/// Handles copying a device node source.
///
/// Returns true if the caller should continue to the next source.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_device_copy(
    context: &mut CopyContext,
    source_path: &Path,
    metadata: &Metadata,
    metadata_options: &MetadataOptions,
    record_path: Option<&Path>,
    destination_path: &Path,
    destination_base: &Path,
    name: &std::ffi::OsStr,
    destination_behaves_like_directory: bool,
    prefer_root_destination: bool,
) -> Result<bool, LocalCopyError> {
    let target = compute_special_target_path(
        destination_path,
        destination_base,
        name,
        destination_behaves_like_directory,
        prefer_root_destination,
        context.options().iconv(),
    );

    if context.copy_devices_as_files_enabled() {
        let _ = copy_file(context, source_path, &target, metadata, record_path)?;
    } else if !context.may_create_devices() && !context.list_only_enabled() {
        // upstream: generator.c:1679 list_file_entry() lists devices in
        // `--list-only` output regardless of `--devices`; a real transfer
        // without `--devices` still skips them.
        //
        // The creation predicate - not the bare `--devices` flag - because
        // upstream also requires `!drop_devices` and a non-zero `am_root`
        // before it will attempt the mknod (generator.c:2031-2033). Skipping
        // here leaves the destination untouched; entering the branch would
        // remove any obstruction first and only then fail.
        context.record_skipped_non_regular(record_path);
        return Ok(true);
    } else {
        copy_device(
            context,
            source_path,
            &target,
            metadata,
            metadata_options,
            record_path,
        )?;
    }

    Ok(false)
}

/// Handles copying a non-directory source (file, symlink, device, FIFO).
pub(super) fn handle_non_directory_source(
    context: &mut CopyContext,
    proc_ctx: &SourceProcessingContext<'_>,
    plan: &LocalCopyPlan,
) -> Result<(), LocalCopyError> {
    let source_path = proc_ctx.source_path;
    let metadata = &proc_ctx.metadata;
    let file_type = proc_ctx.file_type;

    let name = source_path.file_name().ok_or_else(|| {
        LocalCopyError::invalid_argument(LocalCopyArgumentError::FileNameUnavailable)
    })?;

    let relative = proc_ctx
        .relative_root
        .clone()
        .unwrap_or_else(|| PathBuf::from(Path::new(name)));

    let (effective_metadata, effective_type) =
        resolve_effective_metadata(context, source_path, metadata, file_type)?;

    if !context.allows(&relative, effective_type.is_dir()) {
        return Ok(());
    }

    if !read_operand_attrs(context, source_path, &effective_metadata, &relative) {
        return Ok(());
    }

    let prefer_root_destination = proc_ctx.destination_behaves_like_directory
        && context.force_replacements_enabled()
        && !proc_ctx.multiple_sources
        && !plan.destination_spec().force_directory()
        && proc_ctx.relative_parent.is_none()
        && !proc_ctx.source.copy_contents();

    let record_path = non_empty_path(relative.as_path());
    let metadata_options = context.metadata_options();
    let placeholder = placeholder_kind(context, source_path, effective_type)?;

    if effective_type.is_file() && placeholder.is_none() {
        let target = compute_target_path(
            proc_ctx.destination_path,
            &proc_ctx.destination_base,
            name,
            proc_ctx.destination_behaves_like_directory,
            prefer_root_destination,
            false,
            context.options().iconv(),
        );
        // upstream: flist.c:3618-3636 flist_sort_and_clean() - a later
        // duplicate name in the merged multi-source list is dropped ("keep
        // the first one"): the first operand's copy wins and the duplicate is
        // neither transferred, itemized, nor batch-captured.
        if !context.claim_destination(&target) {
            return Ok(());
        }
        prefetch_operand_checksum(context, source_path, effective_metadata.len(), &target);
        // upstream: batch.c - single-file transfers emit flist entry + delta
        // data just like recursive directory transfers.
        if let Some(rel) = record_path {
            capture_batch_file_entry(
                context,
                source_path,
                &target,
                rel,
                &effective_metadata,
                EntryOrigin::Operand,
                0,
            )?;
        }
        context.begin_batch_file_delta()?;
        // upstream: a multi-source `--delete-during` sweep keys off the shared
        // flist so a per-source file lands in the keep list for its parent
        // dir's sweep. Register the file as kept under any deferred deletion
        // queued by an earlier sibling source before the file is written.
        context.register_keep_under_deferred_destination(&target);
        let copied = copy_file(
            context,
            source_path,
            &target,
            &effective_metadata,
            record_path,
        );
        context.clear_checksum_cache();
        copied?;
    } else if effective_type.is_dir() {
        let target = compute_target_path(
            proc_ctx.destination_path,
            &proc_ctx.destination_base,
            name,
            proc_ctx.destination_behaves_like_directory,
            prefer_root_destination,
            true,
            context.options().iconv(),
        );
        context.note_delete_top_dir(&target);
        copy_directory_recursive(
            context,
            source_path,
            &target,
            &effective_metadata,
            non_empty_path(relative.as_path()),
            proc_ctx.root_device,
        )?;
    } else if file_type.is_symlink() && effective_type.is_symlink() {
        // Only preserve as a symlink when --copy-links did NOT resolve the
        // referent. When copy_links is active and the target is a special
        // file (FIFO / device), the effective_type will differ from
        // file_type and we must fall through to the FIFO / device branches.
        handle_symlink_copy(
            context,
            source_path,
            metadata,
            &metadata_options,
            record_path,
            proc_ctx.destination_path,
            &proc_ctx.destination_base,
            name,
            proc_ctx.destination_behaves_like_directory,
            prefer_root_destination,
        )?;
    } else if is_fifo(effective_type) || placeholder == Some(Placeholder::Special) {
        if handle_fifo_copy(
            context,
            source_path,
            &effective_metadata,
            &metadata_options,
            record_path,
            proc_ctx.destination_path,
            &proc_ctx.destination_base,
            name,
            proc_ctx.destination_behaves_like_directory,
            prefer_root_destination,
        )? {
            return Ok(());
        }
    } else if is_device(effective_type) || placeholder == Some(Placeholder::Device) {
        if handle_device_copy(
            context,
            source_path,
            &effective_metadata,
            &metadata_options,
            record_path,
            proc_ctx.destination_path,
            &proc_ctx.destination_base,
            name,
            proc_ctx.destination_behaves_like_directory,
            prefer_root_destination,
        )? {
            return Ok(());
        }
    } else {
        return Err(LocalCopyError::invalid_argument(
            LocalCopyArgumentError::UnsupportedFileType,
        ));
    }

    Ok(())
}

/// The node a regular `--fake-super` placeholder stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placeholder {
    Device,
    Special,
}

/// Classifies a regular operand by the file type its `%stat` records, so a
/// placeholder for a device, FIFO or socket takes the device or special
/// branch, as the directory planner's entries do. `--list-only` and
/// `--copy-devices` keep a device placeholder on the file path.
///
/// upstream: flist.c make_file() -> xattrs.c:1372 x_lstat(),
/// generator.c:2031-2034
fn placeholder_kind(
    context: &CopyContext,
    source: &Path,
    effective_type: std::fs::FileType,
) -> Result<Option<Placeholder>, LocalCopyError> {
    #[cfg(all(unix, feature = "xattr"))]
    {
        const S_IFMT: u32 = 0o170_000;
        if !effective_type.is_file() || context.list_only_enabled() {
            return Ok(None);
        }
        let recorded = crate::local_copy::ensure_fake_super_source_stat(
            context.sender_options().fake_super_enabled(),
            source,
        )?;
        Ok(recorded.and_then(|recorded| match recorded.mode & S_IFMT {
            0o010_000 | 0o140_000 => Some(Placeholder::Special),
            0o060_000 | 0o020_000 if !context.copy_devices_as_files_enabled() => {
                Some(Placeholder::Device)
            }
            _ => None,
        }))
    }
    #[cfg(not(all(unix, feature = "xattr")))]
    {
        let _ = (context, source, effective_type);
        Ok(None)
    }
}
