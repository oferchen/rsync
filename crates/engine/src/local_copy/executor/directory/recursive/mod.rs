//! Recursive directory copying - orchestrates destination preparation, entry
//! processing, deletion, checksum prefetching, batch capture, and metadata
//! finalization.
//!
//! Mirrors the receiver-side file processing loop in upstream
//! `receiver.c:recv_files()` and the generator-side directory traversal
//! in `generator.c:recv_generator()`.

mod batch;
mod checksum;
mod deletion;
mod destination;
mod dir_metadata;
mod entry;

use std::cell::Cell;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::create_failure::{full_fname, report as report_generator_failure};
use crate::local_copy::overrides::device_identifier;
use crate::local_copy::{
    CopyContext, CreatedEntryKind, DeleteTiming, LocalCopyAction, LocalCopyChangeSet,
    LocalCopyError, LocalCopyMetadata, LocalCopyRecord,
};

pub(crate) use batch::{EntryOrigin, capture_batch_file_entry};
pub(crate) use checksum::{prefetch_directory_checksums, prefetch_operand_checksum};
use deletion::{
    apply_during_transfer_deletions, handle_empty_directory_pruning, handle_post_transfer_deletions,
};
use destination::{DestinationState, check_destination_state, record_existence_skip};
use dir_metadata::{
    DirectoryFinalize, apply_final_directory_metadata, enforce_transfer_root_self_lock,
    keep_preexisting_directory_writable, record_directory_completion,
};
use entry::process_planned_entry;

pub(crate) use dir_metadata::{ParentVisit, open_listed_parent};

use super::planner::{
    apply_pre_transfer_deletions, plan_directory_entries, reorder_hardlink_group_holders,
    report_unstatable_entry,
};
use super::support::read_directory_entries_sorted_reuse;

/// Maximum directory nesting depth the recursive executor descends before
/// returning an error instead of risking a thread stack overflow.
///
/// `copy_directory_recursive_inner` recurses once per directory level with a
/// large per-frame footprint (per-entry closures, the directory plan, metadata
/// snapshots). The safe ceiling is governed by the thread stack size: Windows
/// threads default to 1 MB, which a sufficiently deep tree overflows in debug
/// builds, while Unix threads default to 8 MB. The caps stay far above any
/// realistic directory tree while bounding the worst case below each platform's
/// overflow threshold, mirroring upstream rsync rejecting paths beyond
/// `MAXPATHLEN` (util1.c) rather than recursing unboundedly.
#[cfg(windows)]
const MAX_DIRECTORY_DEPTH: usize = 100;
#[cfg(not(windows))]
const MAX_DIRECTORY_DEPTH: usize = 1000;

/// Recursively copies a directory and its contents from source to destination.
///
/// This is the main entry point for recursive directory copying. It handles:
/// - Destination state checking and preparation
/// - Directory entry planning and filtering
/// - Parallel checksum prefetching (when enabled)
/// - Processing each entry (files, directories, symlinks, etc.)
/// - Post-transfer deletions
/// - Empty directory pruning
/// - Final metadata application
pub(crate) fn copy_directory_recursive(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    relative: Option<&Path>,
    root_device: Option<u64>,
) -> Result<bool, LocalCopyError> {
    copy_directory_recursive_inner(
        context,
        source,
        destination,
        metadata,
        relative,
        root_device,
        ChildWalk::Recursive,
    )
}

/// Copies a `-x` mount-point directory without its contents.
///
/// upstream: flist.c:1786-1787 make_file() clears FLAG_CONTENT_DIR and sets
/// FLAG_MOUNT_DIR, so the receiver creates the directory, and
/// send_if_directory() (flist.c:2184-2185) never lists what is below it.
fn copy_mount_point_directory(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    relative: Option<&Path>,
) -> Result<bool, LocalCopyError> {
    copy_directory_recursive_inner(
        context,
        source,
        destination,
        metadata,
        relative,
        None,
        ChildWalk::Never,
    )
}

/// Walks a directory's immediate children even when global recursion is off.
///
/// Mirrors upstream `flist.c:3090` which honours `(xfer_dirs && name_type != NORMAL_NAME)`
/// to walk one level beneath SLASH_ENDING_NAME / DOTDIR_NAME source arguments
/// (and `--files-from` entries with the corresponding markers). Subdirectories
/// encountered during this one-level walk are NOT recursed into further,
/// matching upstream's `recurse=0` semantics inside `send_directory()`.
pub(crate) fn copy_directory_walk_one_level(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    relative: Option<&Path>,
    root_device: Option<u64>,
) -> Result<bool, LocalCopyError> {
    copy_directory_recursive_inner(
        context,
        source,
        destination,
        metadata,
        relative,
        root_device,
        ChildWalk::OneLevel,
    )
}

/// Which children a directory frame lists.
#[derive(Clone, Copy)]
enum ChildWalk {
    /// Every level, when `--recursive` is on.
    Recursive,
    /// One level even without `--recursive` (upstream flist.c:3090,
    /// `xfer_dirs && name_type != NORMAL_NAME`).
    OneLevel,
    /// None: a `-x` mount point (upstream FLAG_MOUNT_DIR).
    Never,
}

fn copy_directory_recursive_inner(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    metadata: &fs::Metadata,
    relative: Option<&Path>,
    root_device: Option<u64>,
    child_walk: ChildWalk,
) -> Result<bool, LocalCopyError> {
    // Bound recursion depth before allocating this frame's locals or recursing
    // further. The planner builds each child entry's `relative` as the parent's
    // relative path plus the child name, so the component count of `relative`
    // equals the current directory depth - no separate counter need be threaded
    // through the call chain. A too-deep tree returns a typed I/O error
    // (ENAMETOOLONG-equivalent, exit 23 RERR_PARTIAL) which the per-entry loop
    // records and continues past, mirroring upstream rsync's handling of paths
    // that exceed `MAXPATHLEN`, instead of overflowing the thread stack.
    if relative.map_or(0, |rel| rel.components().count()) > MAX_DIRECTORY_DEPTH {
        return Err(LocalCopyError::io(
            "recurse into directory exceeding the nesting limit",
            destination,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("directory nesting exceeds {MAX_DIRECTORY_DEPTH} levels"),
            ),
        ));
    }

    // The directory's own ACL and xattrs, read when it was listed; its
    // children reuse the slot, so the frame keeps them until it finalizes.
    let dir_attrs = context.take_entry_attrs();

    #[cfg(any(
        all(unix, any(feature = "acl", feature = "xattr")),
        all(windows, feature = "acl")
    ))]
    let mode = context.mode();
    #[cfg(not(any(
        all(unix, any(feature = "acl", feature = "xattr")),
        all(windows, feature = "acl")
    )))]
    let _mode = context.mode();

    #[cfg(all(unix, feature = "xattr"))]
    let preserve_xattrs = context.xattrs_enabled();
    #[cfg(all(any(unix, windows), feature = "acl"))]
    let preserve_acls = context.acls_enabled();

    let prune_enabled = context.prune_empty_dirs_enabled();
    // upstream: main.c:754 get_local_name() returns NULL under list_only, so
    // the generator never looks at a destination (generator.c:2016-2021).
    let list_only = context.list_only_enabled();

    let root_device = if context.sender_options().one_file_system_enabled() {
        root_device.or_else(|| device_identifier(source, metadata))
    } else {
        None
    };

    let destination_state = if list_only {
        DestinationState::Ready(None)
    } else {
        match check_destination_state(context, destination, relative) {
            // upstream: generator.c:2153-2154 + 1873-1887 - a stat that fails
            // for any reason but ENOENT leaves the directory to the mkdir,
            // whose failure is reported and the directory's contents skipped.
            Err(error) if error.is_io_error() => {
                if let crate::local_copy::LocalCopyErrorKind::Io { source, .. } = error.kind() {
                    let shown = fast_io::refusal_errno::reported_refusal(source);
                    report_generator_failure(
                        context,
                        &format!("recv_generator: mkdir {} failed", full_fname(destination)),
                        shown.as_ref().unwrap_or(source),
                    );
                    logging::escape::eprint_terminal_fmt(format_args!(
                        "*** Skipping any contents from this failed directory ***"
                    ));
                }
                return Err(error.reported());
            }
            other => other?,
        }
    };
    if let DestinationState::Skipped(skip) = destination_state {
        record_existence_skip(context, skip, metadata, relative);
        return Ok(false);
    }
    let destination_missing = destination_state.is_missing();
    if destination_missing {
        context.note_dry_missing_dir(destination);
    }
    context.note_delete_created_dir(destination);
    // Box the owned metadata so it lives on the heap, not on this stack frame.
    // `copy_directory_recursive_inner` recurses once per directory level; an
    // inline `fs::Metadata` (~80 bytes on Windows) multiplied across a deep
    // tree overflows Windows's 1 MB default thread stack. The boxed pointer is
    // 8 bytes per frame instead.
    let existing_destination_metadata: Option<Box<fast_io::EntryMetadata>> =
        destination_state.existing_metadata().cloned().map(Box::new);

    // upstream: generator.c:2294-2307 - when a directory is freshly created in
    // the destination but present in a `--copy-dest` basis, the generator
    // itemizes it as a local change (`cd` + blank) against the basis instead of
    // a new entry (`cd+++++++++`). The transfer root is materialised by the
    // sources orchestrator before this frame runs, so `destination_missing` is
    // false there even though the row is a creation; gate on whether a creation
    // record will be emitted (`destination_missing` for children, the root's
    // just-created marker for the root).
    let root_just_created = relative.is_none() && context.summary().destination_root_created();
    // Boxed for the same reason as `existing_destination_metadata` above: keep
    // the owned `fs::Metadata` off the per-directory recursion frame.
    let copy_dest_basis: Option<Box<fast_io::EntryMetadata>> =
        if destination_missing || root_just_created {
            // The transfer root has `relative == None`; use an empty path so the
            // basis lookup resolves the copy-dest directory itself.
            let lookup_relative = relative.unwrap_or_else(|| Path::new(""));
            super::super::find_copy_dest_basis(context, destination, lookup_relative)?.map(Box::new)
        } else {
            None
        };

    // The `dest_mode()` exists input for this directory: its stat from before
    // the transfer materialised it. A root the orchestrator just created
    // (`root_just_created`) and a replaced non-directory obstacle both count
    // as fresh - upstream generator.c:2277-2292 resets `statret` to -1 for a
    // deleted obstacle and judges `exists` before its own mkdir.
    let dir_pre_transfer: Option<&fast_io::EntryMetadata> = if root_just_created {
        None
    } else {
        existing_destination_metadata
            .as_deref()
            .filter(|meta| meta.file_type().is_dir())
    };

    let list_start = Instant::now();
    // upstream: flist.c:2349-2350 - the operand's directory is opened through
    // `open_sender_source_path()`, whose held root is re-checked against the
    // identity recorded at flist.c:309-312. A root whose identity changed -
    // e.g. `dir/symlink/..`, which flist.c:2957 `clean_fname()` collapses to a
    // different directory than the one stat'd - fails the scan with ELOOP
    // (flist.c:334-338), reported through the `opendir` arm below.
    let pinned_root_error = context.pinned_anchor_error(source);
    let scans_operand_root = relative.is_none() && context.source_anchor() == Some(source);
    context.set_batch_listing_dir(Some(relative.unwrap_or(Path::new("."))));
    let walks_children = match child_walk {
        ChildWalk::Recursive => context.recursive_enabled(),
        ChildWalk::OneLevel => true,
        ChildWalk::Never => false,
    };
    let (readdir_buf, scan_root) = context.readdir_buf_with_confined_anchor();
    // Seeded here rather than at the entry loop so a failed enumeration can
    // carry its error to the same end-of-frame re-raise the per-entry failures
    // use.
    let mut first_entry_io_error: Option<LocalCopyError> = None;
    // upstream: flist.c:2453-2464 - `send_directory()` emits this directory's
    // own entry and ACL (flist.c:2145-2160) BEFORE it opens the directory, so a
    // failed `opendir()` is an enumeration-only failure: upstream `return`s
    // without descending and the entry it already sent still reaches the
    // receiver, which mkdir's the destination directory and applies its
    // metadata and ACLs. The three arms are:
    //   ENOENT -> `interpret_stat_error()` (flist.c:2305-2315) warns
    //             `directory <name> has vanished` and sets IOERR_VANISHED (24);
    //   ENOTDIR with FLAG_PERHAPS_DIR -> silent return. No counterpart here:
    //             this frame is only entered for a source already stat'd as a
    //             directory, so the "perhaps" flag is never set and ENOTDIR
    //             falls through to the general arm exactly as upstream does
    //             when the flag is clear;
    //   otherwise -> IOERR_GENERAL (23) plus rsyserr `opendir %s failed`.
    // Abandoning the frame here instead would skip `ensure_directory` and
    // `apply_final_directory_metadata`, leaving an unreadable source
    // directory's own permissions/ACLs unapplied and a stale destination ACL
    // entry unrevoked. Continue with no children; the tail re-raises.
    let mut enumeration_failed = false;
    let mut unstatable = Vec::new();
    // upstream: flist.c:3090 - a directory this frame will not walk (no
    // recursion, not a trailing-slash or dot-dir source) is never opened, so an
    // unreadable one is not an error.
    let scan = if !walks_children {
        Ok(Vec::new())
    } else {
        match pinned_root_error {
            Some(error) => Err(LocalCopyError::io("open directory", source, error)),
            None => {
                read_directory_entries_sorted_reuse(source, readdir_buf, scan_root, &mut unstatable)
            }
        }
    };
    let mut entries = match scan {
        Ok(entries) => entries,
        Err(error) => {
            if error.is_vanished_error() {
                logging::escape::eprint_terminal_fmt(format_args!(
                    "directory has vanished: {}",
                    full_fname(source)
                ));
            } else {
                let detail = match error.kind() {
                    crate::local_copy::LocalCopyErrorKind::Io { source, .. } => {
                        crate::local_copy::upstream_io_error(source)
                    }
                    _ => error.to_string(),
                };
                // upstream: flist.c send_directory() - `opendir %s failed`
                // names the directory through full_fname(), so a relative
                // operand is reported prefixed by the working directory.
                let name = if scans_operand_root {
                    operand_root_fname(source)
                } else {
                    full_fname(source)
                };
                logging::escape::eprint_terminal_fmt(format_args!(
                    "rsync: [sender] opendir {name} failed: {detail}"
                ));
                context.listing_source_dir(destination, CopyContext::record_io_error);
            }
            first_entry_io_error = Some(error);
            enumeration_failed = true;
            Vec::new()
        }
    };
    for (path, error) in unstatable {
        let name = path.file_name().map_or(path.as_path(), Path::new);
        let entry_relative = relative.map_or_else(|| name.to_path_buf(), |dir| dir.join(name));
        let vanished = context.listing_source_dir(destination, |context| {
            report_unstatable_entry(context, &path, &entry_relative, error)
        });
        if let Some(vanished) = vanished
            && first_entry_io_error.is_none()
        {
            first_entry_io_error = Some(vanished);
        }
    }
    // upstream: the file list is built once before the receiver mkdir's the
    // destination root, so a destination created inside the source tree (e.g.
    // `rsync -a src src/child`) never appears in the list. oc reads each source
    // directory live, after the destination root is created, so drop the entry
    // that IS the destination root to avoid descending into our own output.
    // A listing creates no destination, so there is nothing to drop.
    if !list_only {
        let destination_root = context.destination_root().to_path_buf();
        entries.retain(|entry| entry.path != destination_root);
    }
    context.record_file_list_generation(list_start.elapsed());
    context.reserve_event_capacity(entries.len());
    context.register_progress();

    let _dir_merge_guard = context.enter_directory(source, relative)?;

    let directory_ready = Cell::new(!destination_missing && !list_only);
    // Set once this directory's mkdir has failed and been reported.
    let directory_failed = Cell::new(false);
    let mut created_directory_on_disk = false;
    let creation_record_pending = destination_missing && relative.is_some();
    let mut record_emitted = false;
    // upstream: main.c:871-880 + generator.c:2289-2290 - when the receiver
    // mkdirs the destination root, `flist->files[0]->flags |= FLAG_DIR_CREATED`
    // and `itemize()` emits `cd+++++++++ ./` for the synthesized "." entry.
    // Synthesize a "." relative path for the root when the destination root
    // was just created so the itemize stream emits `cd+++++++++ ./` ahead of
    // its children, matching upstream's `testsuite/itemize.test` golden.
    // Subsequent runs against an existing destination still see relative=None
    // here, so no record is synthesized and the `-i` output omits the `./`
    // entry as upstream does (test line 74-79).
    // upstream: main.c:871-880 + generator.c:2289-2290 - when the receiver
    // mkdirs the destination root, `flist->files[0]->flags |= FLAG_DIR_CREATED`
    // and `itemize()` emits `cd+++++++++ ./` for the synthesized "." entry.
    // The root flist entry has relative=None here because `non_empty_path("")`
    // returns None upstream of this call. `root_was_just_created` is true when
    // the sources orchestrator already mkdir'd the destination root in this run
    // (signalled via `summary.destination_root_created()`), driving the
    // `cd+++++++++ ./` creation row below.
    let root_was_just_created = root_just_created;
    let metadata_record = if let Some(rel) = relative {
        Some((
            rel.to_path_buf(),
            LocalCopyMetadata::from_metadata(metadata, None),
        ))
    } else {
        // Root frame (relative=None): always carry a "." record so the
        // existing-directory `MetadataReused` emission below fires for the
        // transfer root exactly as it does for child directories. Upstream
        // generator.c:2305-2307 itemizes the "." entry whether or not it
        // changed; the emit gate at generator.c:670-671 prints it when a
        // significant flag is set OR under `INFO_GTE(NAME, 2)`. The CLI
        // renderer suppresses the unchanged "." record unless `-vv`
        // (`emit_unchanged`) is set, so `-i` output still omits the `./` row
        // when the destination already exists (test line 74-79) while `-vv`
        // surfaces it as `.d ./`.
        if destination_missing {
            // The recursive root frame (relative == None) is the transfer-root
            // "." flist entry of a copy-contents transfer, so it counts.
            context.summary_mut().mark_destination_root_created(true);
        }
        Some((
            std::path::PathBuf::from("."),
            LocalCopyMetadata::from_metadata(metadata, None),
        ))
    };

    // upstream: main.c:857-864 + generator.c:2289-2290 - the root directory
    // entry (".") is itemized as `cd+++++++++ ./` when the pre-flight mkdir
    // materialised the destination root. When `ensure_destination_directory`
    // already created the root above this call frame, the per-frame
    // `ensure_directory` closure exits early (directory_ready=true) and the
    // closure's `record(...)` site never fires. Emit the synthetic "."
    // record up-front so it precedes child entries in the event stream.
    if root_was_just_created && let Some((ref rel_path, ref snapshot)) = metadata_record {
        let record = LocalCopyRecord::new(
            rel_path.clone(),
            LocalCopyAction::DirectoryCreated,
            0,
            Some(snapshot.len()),
            Duration::default(),
            Some(snapshot.clone()),
        );
        // upstream: generator.c:2305-2307 - a copy-dest match itemizes the
        // directory against the basis (ITEM_LOCAL_CHANGE, no ITEM_IS_NEW).
        let record = if let Some(basis_meta) = copy_dest_basis.as_deref() {
            record.with_change_set(LocalCopyChangeSet::for_existing_directory(
                metadata,
                basis_meta,
                &context.metadata_options(),
                context.omit_dir_times_enabled(),
                false,
                false,
                context.options().modify_window(),
            ))
        } else {
            record.with_creation(true)
        };
        context.record(record);
        record_emitted = true;
    }

    // upstream: generator.c:2305-2307 - when the destination directory already
    // exists (`statret == 0`), the generator still calls `itemize()` with
    // `iflags=0`; `itemize()` then ORs in `ITEM_REPORT_TIME|PERMS|...` based
    // on the existing-vs-source metadata drift. The emit gate at
    // `generator.c:670-671` then prints the row when any significant flag is
    // set OR when `INFO_GTE(NAME, 2)` is in effect, so unchanged dirs still
    // appear as all-dot `.d` rows under `-vv`.
    //
    // Mirror that here: always emit a `MetadataReused` record for an existing
    // destination directory so the event stream carries the entry. The CLI
    // renderer suppresses records whose `change_set` reports no change unless
    // the context flags `emit_unchanged` (mirroring `INFO_GTE(NAME, 2)`), so
    // non-verbose runs continue to omit unchanged dirs while `-vv` surfaces
    // them as `.d` rows.
    // upstream: generator.c:2305-2365 - for an existing directory the itemize
    // row precedes the child transfer rows, but a `--delete-before`/`during`
    // sweep of that directory's extraneous entries is emitted BEFORE the
    // directory's own row (do_delete_pass runs first for `before`;
    // delete_in_dir() prints `*deleting` ahead of the `.d` row for `during`).
    // A deferred sweep (`--delete-after`/`--delete-delay`, or the multi-source
    // `during`->`after` downgrade) runs at cleanup, so its row order is
    // unaffected. Stash the existing-directory record here and emit it after
    // the pre/during delete passes when the sweep is immediate; emit inline
    // otherwise so ordering relative to children is unchanged.
    let mut pending_existing_dir_record: Option<LocalCopyRecord> = None;
    let defer_dir_record_for_delete = context.options().delete_extraneous()
        && match context.delete_timing() {
            Some(DeleteTiming::Before) => true,
            Some(DeleteTiming::During) => context.during_sweep_immediate(),
            _ => false,
        };
    if !record_emitted
        && let Some((ref rel_path, ref snapshot)) = metadata_record
        && let Some(existing_meta) = existing_destination_metadata.as_deref()
    {
        // upstream: generator.c:646-659 - ACL/xattr drift is computed by
        // `set_acl(NULL, ...)` and `xattr_diff(...)`, both of which compare
        // the actual on-disk attribute payloads. Deviation from upstream: this
        // existing-directory row always leaves the ACL and xattr flags clear,
        // so `-A`/`-X` drift on a directory is not itemized; it stays accurate
        // for the common `-iplrt` case the upstream `itemize.test` golden exercises.
        let change_set = LocalCopyChangeSet::for_existing_directory(
            metadata,
            existing_meta,
            &context.metadata_options(),
            context.omit_dir_times_enabled(),
            false,
            false,
            context.options().modify_window(),
        );
        let record = LocalCopyRecord::new(
            rel_path.clone(),
            LocalCopyAction::MetadataReused,
            0,
            Some(snapshot.len()),
            Duration::default(),
            Some(snapshot.clone()),
        )
        .with_change_set(change_set);
        // Suppress the `ensure_directory` closure's `DirectoryCreated` emission
        // either way; defer the row past an immediate delete sweep so the
        // `*deleting` rows print first (upstream generator.c ordering).
        record_emitted = true;
        if defer_dir_record_for_delete {
            pending_existing_dir_record = Some(record);
        } else {
            context.record(record);
        }
    }

    let mut kept_any = !prune_enabled;

    let mut ensure_directory = |context: &mut CopyContext| -> Result<(), LocalCopyError> {
        if directory_ready.get() {
            return Ok(());
        }
        context.check_shutdown()?;

        if list_only {
            directory_ready.set(true);
            if let Some((ref rel_path, _)) = metadata_record {
                context.record_listed_entry(
                    rel_path.clone(),
                    LocalCopyAction::MetadataReused,
                    metadata,
                    None,
                );
            }
            return Ok(());
        }

        if context.mode().is_dry_run() {
            // upstream: generator.c:2057, :2281-2285 - nothing below a directory
            // the dry run did not create is looked up. Preparing its parent
            // would record a missing or replaced level as a real directory.
            if !context.implied_dirs_enabled()
                && !context.below_dry_missing_dir(destination)
                && let Some(parent) = destination.parent()
            {
                context.prepare_parent_directory(parent)?;
            }
            directory_ready.set(true);
        } else {
            let created = match destination
                .parent()
                .map(|p| context.prepare_parent_directory(p))
            {
                Some(Err(error)) => match context.unusable_parent_cause(&error, destination) {
                    Some(cause) => Err(cause),
                    None if context.report_refused_parent(&error) => {
                        directory_failed.set(true);
                        return Err(error.reported());
                    }
                    None => return Err(error),
                },
                _ if context.implied_dirs_enabled() => fs::create_dir_all(destination),
                _ => fs::create_dir(destination),
            };
            if let Err(error) = created {
                // upstream: generator.c:2309-2323 - the failed mkdir is the
                // directory's own error, reported once; every entry below it
                // is skipped (`skip_dir`) and the run ends RERR_PARTIAL.
                if !directory_failed.replace(true) {
                    let shown = fast_io::refusal_errno::reported_refusal(&error);
                    report_generator_failure(
                        context,
                        &format!("recv_generator: mkdir {} failed", full_fname(destination)),
                        shown.as_ref().unwrap_or(&error),
                    );
                    logging::escape::eprint_terminal_fmt(format_args!(
                        "*** Skipping any contents from this failed directory ***"
                    ));
                }
                return Err(LocalCopyError::io("create directory", destination, error).reported());
            }
            context.register_progress();
            context.register_created_path(destination, CreatedEntryKind::Directory, false);
            directory_ready.set(true);
            created_directory_on_disk = true;
        }

        // upstream: generator.c:recv_generator() - directory records appear
        // BEFORE their children in the itemize output. Emit the record
        // immediately so it precedes child entries in the record stream.
        if !record_emitted && let Some((ref rel_path, ref snapshot)) = metadata_record {
            let record = LocalCopyRecord::new(
                rel_path.clone(),
                LocalCopyAction::DirectoryCreated,
                0,
                Some(snapshot.len()),
                Duration::default(),
                Some(snapshot.clone()),
            );
            // upstream: generator.c:2305-2307 - a copy-dest match itemizes the
            // directory against the basis (ITEM_LOCAL_CHANGE, no ITEM_IS_NEW).
            let record = if let Some(basis_meta) = copy_dest_basis.as_deref() {
                record.with_change_set(LocalCopyChangeSet::for_existing_directory(
                    metadata,
                    basis_meta,
                    &context.metadata_options(),
                    context.omit_dir_times_enabled(),
                    false,
                    false,
                    context.options().modify_window(),
                ))
            } else {
                record.with_creation(true)
            };
            context.record(record);
            record_emitted = true;
        }

        Ok(())
    };

    let apply_metadata = |context: &mut CopyContext| {
        apply_final_directory_metadata(
            context,
            &DirectoryFinalize {
                source,
                destination,
                metadata,
                relative,
                pre_transfer_meta: dir_pre_transfer,
            },
            &dir_attrs,
            #[cfg(any(
                all(unix, any(feature = "acl", feature = "xattr")),
                all(windows, feature = "acl")
            ))]
            mode,
            #[cfg(all(unix, feature = "xattr"))]
            preserve_xattrs,
            #[cfg(all(any(unix, windows), feature = "acl"))]
            preserve_acls,
        )
    };

    // upstream: flist.c:3090 - global recursion off AND not a trailing-slash
    // / DOTDIR source, or a `-x` mount point (flist.c:2184-2185): emit the
    // directory entry only and stop. Trailing-slash sources
    // (`ChildWalk::OneLevel`) fall through to walk one level so upstream's
    // `(xfer_dirs && name_type != NORMAL_NAME)` semantics hold.
    if !walks_children {
        ensure_directory(context)?;
        if let Some(record) = pending_existing_dir_record.take() {
            context.record(record);
        }
        record_directory_completion(context, creation_record_pending, None);
        if !context.mode().is_dry_run() {
            context.check_shutdown()?;
            apply_metadata(context)?;
        }
        // A failed enumeration still has to reach the caller as an I/O error
        // even on this early return, or the run would report success.
        if let Some(error) = first_entry_io_error {
            return Err(error);
        }
        return Ok(true);
    }

    // A directory whose contents could not be enumerated is not known to be
    // empty, so `--prune-empty-dirs` must not withhold its creation: create it
    // now, exactly as it would be created without `-m`, so the metadata/ACL
    // apply at the end of this frame has a destination to write to.
    if !directory_ready.get() && (!prune_enabled || enumeration_failed) {
        ensure_directory(context)?;
    }

    let mut plan = context.listing_source_dir(destination, |context| {
        plan_directory_entries(context, &entries, relative, root_device)
    })?;
    context.set_batch_listing_dir(None);
    // upstream: hlink.c:match_gnums / generator.c:2690-2693 - the last name-sorted
    // member of a hard-link cohort is the transferred data-holder; earlier members
    // follow it as `hf ... => <holder>` aliases. Reorder the plan so the executor's
    // per-inode tracker records the holder first and every alias points at it.
    reorder_hardlink_group_holders(
        context.options().hard_links_enabled() && !list_only,
        !context.reference_directories().is_empty(),
        context.sender_options().fake_super_enabled(),
        destination,
        &mut plan.planned_entries,
    );
    // upstream: main.c:do_recv -> generator.c:3291 do_delete_pass() - the
    // --delete-before sweep runs before generate_files() touches any directory,
    // so it lists and unlinks under the destination's pre-transfer modes; the
    // set_file_attrs() chmod and owner-rwx raise below must not precede it.
    context.check_shutdown()?;
    apply_pre_transfer_deletions(context, destination, relative, &plan)?;
    context.check_shutdown()?;

    // upstream: generator.c:2331-2350 - the generator applies a directory's
    // tweaked mode and re-adds owner-rwx BEFORE writing its contents. For the
    // transfer root ("dst/.") a --chmod that strips owner-execute makes that
    // re-add chmod fail (EACCES) and the root can no longer be entered, so none
    // of its contents transfer and rsync exits 23. Reproduce that self-lock
    // here, before planning or touching the root's contents; other directories
    // are addressed by name and never take this path.
    if relative.is_none()
        && !context.mode().is_dry_run()
        && let Some(error) =
            enforce_transfer_root_self_lock(context, destination, metadata, dir_pre_transfer)?
    {
        return Err(error);
    }

    // upstream: generator.c:2331 - recv_generator() runs set_file_attrs() on
    // the directory before any of its contents, so its refused-attribute lines
    // print first; touch_up_dirs() later re-sets the mtime its contents bumped,
    // silently (generator.c:3090-3098). Under -m upstream's sender drops empty
    // directories, so a pruned frame keeps the apply for after its contents.
    // A self-locking transfer root has already returned above, with the root
    // left at its strict mode exactly as upstream leaves it.
    let metadata_applied_early =
        !prune_enabled && !list_only && !context.mode().is_dry_run() && directory_ready.get();
    if metadata_applied_early {
        apply_metadata(context)?;
    }

    // upstream: generator.c:2331-2350 - the strict dest_mode() chmod
    // (set_file_attrs) and the owner-rwx raise land at the directory's FIRST
    // visit, before any of its contents transfer. A pre-existing destination
    // directory whose on-disk bits deny owner rwx (e.g. 0555) must be raised
    // here or every write into it fails EACCES; apply_final_directory_metadata
    // re-lands the strict mode after the contents and touch_up_dirs restores
    // it last (generator.c:3089-3090).
    if !metadata_applied_early && !context.mode().is_dry_run() {
        keep_preexisting_directory_writable(context, destination, metadata, dir_pre_transfer);
    }

    // upstream: generator.c:2362-2365 - a non-INC_RECURSE `--delete-during`
    // sweep runs while the generator itemizes the directory entry, before it
    // recurses into that directory's children. Emit those `*deleting` rows
    // ahead of the child transfer rows to match upstream's per-directory
    // ordering; deferred timings are handled after the child loop. A
    // `--max-delete` cap never aborts this sweep: refused entries only bump the
    // run's skipped tally (upstream delete.c:307-309).
    context.check_shutdown()?;
    apply_during_transfer_deletions(
        context,
        destination,
        relative,
        plan.deletion_enabled,
        plan.delete_timing,
        &plan.keep_names,
    )?;

    // upstream: generator.c ordering - the existing-directory `.d` row follows
    // any immediate `--delete-before`/`during` sweep of this directory but
    // precedes its child transfer rows. Emit the deferred row now.
    if let Some(record) = pending_existing_dir_record.take() {
        context.record(record);
    }

    let cache = prefetch_directory_checksums(context, &mut plan, destination);
    if !cache.is_empty() {
        context.set_checksum_cache(cache);
    }

    // Reusable buffer for target paths. Seeded once with the destination
    // directory; each entry pushes its name and pops it after use, avoiding
    // a per-entry PathBuf allocation from Path::join.
    let mut target_buf = destination.to_path_buf();

    for planned in &mut plan.planned_entries {
        // upstream: rsync.c:896 sig_int() ends the run between two entries.
        context.check_shutdown()?;
        let result = process_planned_entry(
            context,
            planned,
            &mut target_buf,
            &mut ensure_directory,
            root_device,
        )
        .map_err(|error| error.report_commit_failure(context.destination_root()));
        match result {
            Ok(entry_kept) => {
                if entry_kept {
                    kept_any = true;
                }
            }
            Err(error) if error.is_vanished_error() => {
                // upstream: flist.c:1751 / sender.c:806 - vanished files produce
                // a warning and set IOERR_VANISHED (exit code 24). The bit gates
                // no deletion (generator.c:365 tests only IOERR_GENERAL), and
                // the warning names the vanished file once: a subdirectory
                // frame re-raising its child's vanish must not report itself.
                // full_fname() wraps the path in double quotes (util1.c:1650).
                let error = if error.vanished_path() == Some(planned.entry.path.as_path()) {
                    logging::escape::eprint_terminal_fmt(format_args!(
                        "file has vanished: \"{}\"",
                        planned.entry.path.display()
                    ));
                    error.reported()
                } else {
                    error
                };
                if first_entry_io_error.is_none() {
                    first_entry_io_error = Some(error);
                }
            }
            Err(error) if error.is_io_error() => {
                // upstream: rsync continues transferring remaining entries when
                // individual files fail with I/O errors (permission denied, etc.),
                // regardless of whether --delete is active. The walk already
                // listed this entry, so its failure is a send-time error.
                context.record_transfer_io_error();
                if first_entry_io_error.is_none() {
                    first_entry_io_error = Some(error);
                }
            }
            Err(error) => return Err(error),
        }
    }

    context.clear_checksum_cache();
    context.check_shutdown()?;

    handle_post_transfer_deletions(
        context,
        destination,
        relative,
        plan.deletion_enabled,
        plan.delete_timing,
        &plan.keep_names,
    )?;

    // `kept_any` is false after a failed enumeration only because there was no
    // list to keep anything from - not because the directory is empty. Pruning
    // it would both destroy a directory whose contents were merely unreadable
    // and skip the metadata/ACL apply below, which is the whole point of
    // continuing the frame.
    context.check_shutdown()?;
    if prune_enabled && !kept_any && !enumeration_failed {
        handle_empty_directory_pruning(context, destination, created_directory_on_disk)?;
        if let Some(error) = first_entry_io_error {
            // upstream: flist.c:3769-3819 prunes by the list, and a file that
            // cannot be sent is in it. So the directory was visited, and its
            // refused chmod reported (generator.c:2331-2350). A file that is
            // gone never got into the list.
            if !created_directory_on_disk
                && !error.is_vanished_error()
                && !context.mode().is_dry_run()
            {
                apply_metadata(context)?;
            }
            return Err(error);
        }
        return Ok(false);
    }

    record_directory_completion(context, creation_record_pending, None);

    if !metadata_applied_early && !context.mode().is_dry_run() {
        apply_metadata(context)?;
    }

    // If there were I/O errors during entry processing, propagate the first
    // one now that deletions and metadata finalization have completed.
    if let Some(error) = first_entry_io_error {
        return Err(error);
    }

    Ok(true)
}

/// Names a contents-copy operand's root the way upstream's `opendir` failure
/// does: the lexically cleaned directory with `/.` appended.
///
/// upstream: flist.c:2916-2921 appends `/.` to the operand, flist.c:2970
/// `clean_fname()` collapses `..` lexically, and flist.c:2462 reports the
/// buffer through `full_fname()`.
fn operand_root_fname(path: &Path) -> String {
    let mut cleaned = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if cleaned.file_name().is_some() => {
                cleaned.pop();
            }
            other => cleaned.push(other),
        }
    }
    let quoted = full_fname(&cleaned);
    format!("{}/.\"", &quoted[..quoted.len() - 1])
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::super::planner::{DirectoryPlan, EntryAction, PlannedEntry};
    use super::super::support::DirectoryEntry;
    use super::checksum::collect_file_pairs_for_checksum;
    use test_support::create_tempdir;

    fn create_test_entry(path: PathBuf, file_name: &str, size: u64) -> DirectoryEntry {
        std::fs::write(&path, vec![0u8; size as usize]).expect("create test file");
        let metadata = std::fs::metadata(&path).expect("get metadata");
        DirectoryEntry {
            path,
            file_name: OsString::from(file_name),
            metadata,
            readdir_index: 0,
        }
    }

    #[test]
    fn collect_file_pairs_filters_to_copyfile_actions() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let entry1 = create_test_entry(source_dir.join("file1.txt"), "file1.txt", 100);
        let entry2 = create_test_entry(source_dir.join("file2.txt"), "file2.txt", 200);
        let entry3 = create_test_entry(source_dir.join("dir"), "dir", 0);

        std::fs::write(dest_dir.join("file1.txt"), vec![0u8; 100]).unwrap();
        std::fs::write(dest_dir.join("file2.txt"), vec![0u8; 200]).unwrap();
        std::fs::create_dir(dest_dir.join("dir")).unwrap();

        let entries = [entry1, entry2, entry3];
        let planned: Vec<PlannedEntry> = vec![
            PlannedEntry {
                entry: &entries[0],
                relative: PathBuf::from("file1.txt"),
                action: EntryAction::CopyFile,
                metadata_override: None,
                attrs: Default::default(),
            },
            PlannedEntry {
                entry: &entries[1],
                relative: PathBuf::from("file2.txt"),
                action: EntryAction::CopyFile,
                metadata_override: None,
                attrs: Default::default(),
            },
            PlannedEntry {
                entry: &entries[2],
                relative: PathBuf::from("dir"),
                action: EntryAction::CopyDirectory,
                metadata_override: None,
                attrs: Default::default(),
            },
        ];

        let plan = DirectoryPlan {
            planned_entries: planned,
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };

        let (pairs, _dest_meta) = collect_file_pairs_for_checksum(&plan, &dest_dir, None);

        assert_eq!(pairs.len(), 2);
        assert!(pairs.iter().any(|p| p.source.ends_with("file1.txt")));
        assert!(pairs.iter().any(|p| p.source.ends_with("file2.txt")));
    }

    #[test]
    fn collect_file_pairs_skips_missing_destination() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let entry = create_test_entry(source_dir.join("file.txt"), "file.txt", 100);

        let entries = [entry];
        let planned: Vec<PlannedEntry> = vec![PlannedEntry {
            entry: &entries[0],
            relative: PathBuf::from("file.txt"),
            action: EntryAction::CopyFile,
            metadata_override: None,
            attrs: Default::default(),
        }];

        let plan = DirectoryPlan {
            planned_entries: planned,
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };

        let (pairs, _dest_meta) = collect_file_pairs_for_checksum(&plan, &dest_dir, None);

        assert!(pairs.is_empty());
    }

    #[test]
    fn collect_file_pairs_skips_size_mismatch() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let entry = create_test_entry(source_dir.join("file.txt"), "file.txt", 100);

        std::fs::write(dest_dir.join("file.txt"), vec![0u8; 50]).unwrap();

        let entries = [entry];
        let planned: Vec<PlannedEntry> = vec![PlannedEntry {
            entry: &entries[0],
            relative: PathBuf::from("file.txt"),
            action: EntryAction::CopyFile,
            metadata_override: None,
            attrs: Default::default(),
        }];

        let plan = DirectoryPlan {
            planned_entries: planned,
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };

        let (pairs, _dest_meta) = collect_file_pairs_for_checksum(&plan, &dest_dir, None);

        assert!(pairs.is_empty());
    }

    #[test]
    fn collect_file_pairs_includes_matching_sizes() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let entry = create_test_entry(source_dir.join("file.txt"), "file.txt", 100);

        std::fs::write(dest_dir.join("file.txt"), vec![0u8; 100]).unwrap();

        let entries = [entry];
        let planned: Vec<PlannedEntry> = vec![PlannedEntry {
            entry: &entries[0],
            relative: PathBuf::from("file.txt"),
            action: EntryAction::CopyFile,
            metadata_override: None,
            attrs: Default::default(),
        }];

        let plan = DirectoryPlan {
            planned_entries: planned,
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };

        let (pairs, dest_meta) = collect_file_pairs_for_checksum(&plan, &dest_dir, None);

        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].source_size, 100);
        assert_eq!(pairs[0].destination_size, 100);
        // On unix the single-link regular-file destination lstat is cached for
        // copy_file to reuse, avoiding a second lstat of the same path. There is
        // no portable nlink on non-unix, so the reuse cache is never populated
        // and copy_file fresh-stats instead (matching upstream's per-file lstat
        // and pre-dedup master behaviour).
        #[cfg(unix)]
        {
            let cached = dest_meta
                .get(&dest_dir.join("file.txt"))
                .expect("destination metadata cached");
            assert_eq!(cached.len(), 100);
        }
        #[cfg(not(unix))]
        {
            assert!(dest_meta.is_empty());
        }
    }

    // upstream: generator.c:recv_generator() lstats the destination; a symlink
    // destination is never treated as a regular-file checksum candidate. The
    // nofollow lstat must therefore exclude a symlink dest from both the pair
    // list and the reusable metadata cache, even when it points at a same-size
    // regular file (which a FOLLOW stat would have wrongly accepted).
    #[cfg(unix)]
    #[test]
    fn collect_file_pairs_excludes_symlink_destination() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let entry = create_test_entry(source_dir.join("file.txt"), "file.txt", 100);

        // A same-size regular file the destination symlink points at.
        let referent = dest_dir.join("referent.bin");
        std::fs::write(&referent, vec![0u8; 100]).unwrap();
        std::os::unix::fs::symlink(&referent, dest_dir.join("file.txt")).unwrap();

        let entries = [entry];
        let planned: Vec<PlannedEntry> = vec![PlannedEntry {
            entry: &entries[0],
            relative: PathBuf::from("file.txt"),
            action: EntryAction::CopyFile,
            metadata_override: None,
            attrs: Default::default(),
        }];

        let plan = DirectoryPlan {
            planned_entries: planned,
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };

        let (pairs, dest_meta) = collect_file_pairs_for_checksum(&plan, &dest_dir, None);

        assert!(pairs.is_empty(), "symlink dest is not a checksum candidate");
        assert!(
            !dest_meta.contains_key(&dest_dir.join("file.txt")),
            "symlink dest metadata must not be cached as a regular file"
        );
    }

    // A destination hardlinked to a sibling can have its shared inode's mtime
    // mutated by copy_file when that sibling is updated earlier in the same
    // directory pass, so its pre-pass lstat must NOT be cached for reuse (that
    // would replay a stale mtime and add a phantom itemized time change). The
    // destination still stays a checksum candidate; only the reuse cache skips
    // it, so copy_file performs its own fresh lstat.
    #[cfg(unix)]
    #[test]
    fn collect_file_pairs_excludes_hardlinked_destination_from_cache() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let entry = create_test_entry(source_dir.join("file.txt"), "file.txt", 100);

        // A same-size regular destination with two links (nlink == 2).
        std::fs::write(dest_dir.join("file.txt"), vec![0u8; 100]).unwrap();
        std::fs::hard_link(dest_dir.join("file.txt"), dest_dir.join("alias.txt")).unwrap();

        let entries = [entry];
        let planned: Vec<PlannedEntry> = vec![PlannedEntry {
            entry: &entries[0],
            relative: PathBuf::from("file.txt"),
            action: EntryAction::CopyFile,
            metadata_override: None,
            attrs: Default::default(),
        }];

        let plan = DirectoryPlan {
            planned_entries: planned,
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };

        let (pairs, dest_meta) = collect_file_pairs_for_checksum(&plan, &dest_dir, None);

        assert_eq!(
            pairs.len(),
            1,
            "hardlinked dest is still a checksum candidate"
        );
        assert!(
            !dest_meta.contains_key(&dest_dir.join("file.txt")),
            "hardlinked dest metadata must not be cached (mtime can change mid-pass)"
        );
    }

    /// `--checksum` hashes every candidate, so a candidate behind a link that
    /// leaves the destination means that a file outside is opened and read.
    /// The copy refuses the entry later, which hides that read from its output.
    ///
    /// upstream: syscall.c:3506-3580 `ds_descend()`.
    #[cfg(windows)]
    #[test]
    fn checksums_do_not_read_a_file_behind_a_windows_link() {
        let dir = create_tempdir();
        let source_dir = dir.path().join("src");
        let dest_dir = dir.path().join("dst");
        for parent in [&source_dir, &dest_dir.join("real"), &dir.path().join("out")] {
            std::fs::create_dir_all(parent).unwrap();
        }
        let entry = create_test_entry(source_dir.join("file.txt"), "file.txt", 100);
        std::fs::write(dest_dir.join("real").join("file.txt"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.path().join("out").join("file.txt"), vec![0u8; 100]).unwrap();
        std::os::windows::fs::symlink_dir(r"..\out", dest_dir.join("link")).unwrap();
        fast_io::confinement::set_entered_destination(&dest_dir).unwrap();

        let plan = DirectoryPlan {
            planned_entries: vec![PlannedEntry {
                entry: &entry,
                relative: PathBuf::from("file.txt"),
                action: EntryAction::CopyFile,
                metadata_override: None,
                attrs: Default::default(),
            }],
            keep_names: Vec::new(),
            deletion_enabled: false,
            delete_timing: None,
        };
        let candidates = |name: &str| {
            let (pairs, _) = collect_file_pairs_for_checksum(&plan, &dest_dir.join(name), None);
            pairs.len()
        };

        assert_eq!(candidates("real"), 1, "a file inside is a candidate");
        assert_eq!(candidates("link"), 0, "a file outside would be read");
    }
}
