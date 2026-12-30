//! Deletion helpers for extraneous or source entries.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use logging::{debug_log, info_log};
use rayon::prelude::*;

use std::sync::Arc;

/// Minimum number of deletion candidates in a single destination directory
/// before the per-entry filter matching switches to a rayon `par_iter`.
///
/// Mirrors the codebase's `PARALLEL_STAT_THRESHOLD = 64` convention: below
/// this count the serial path avoids rayon's fork/join overhead; above it the
/// pure `allows_deletion` decisions are computed across worker threads. The
/// threshold does not affect the decision SET or emission ORDER - only WHERE
/// the matching runs.
const PARALLEL_DELETION_MATCH_THRESHOLD: usize = 64;

use super::{full_fname, report_generator_failure};
use crate::delete::{
    DeleteContext, DeleteEntry, DeleteEntryKind, DeleteFailure, DeleteFs, DeletePlan,
    DeletePlanMap, EMITTER_PARTIAL_EXIT_CODE, MountBoundary, RealDeleteFs,
};
use crate::local_copy::{
    CopyContext, LocalCopyAction, LocalCopyError, LocalCopyErrorKind, LocalCopyRecord,
    RemovalParentError, StartDir,
};

/// Normalizes a filename for cross-platform comparison.
///
/// On macOS, converts NFD (decomposed) filenames to NFC (composed) so that
/// names from `read_dir` (which returns NFD on HFS+/APFS) match names from
/// the source file list (typically NFC from Linux). On all other platforms
/// this returns the input as-is.
#[cfg(target_os = "macos")]
fn normalize_filename_for_compare(name: &OsStr) -> OsString {
    apple_fs::normalize_filename(name)
}

/// No-op on non-macOS platforms - direct byte comparison is correct.
#[cfg(not(target_os = "macos"))]
fn normalize_filename_for_compare(name: &OsStr) -> OsString {
    name.to_os_string()
}

/// Whether a destination directory sits on a different filesystem than the
/// transfer root - a mount point the `--one-file-system` delete pass must
/// preserve. Pure device-id comparison, dependency-inverted from the stat call
/// site so the decision is unit-testable with synthetic device ids (mounting a
/// real filesystem in a test is impractical).
///
/// # Upstream Reference
///
/// - `flist.c:1778` - `one_file_system && st.st_dev != filesystem_dev` sets
///   `FLAG_MOUNT_DIR` on the dest dirlist entry.
/// - `generator.c:398` - `delete_in_dir()` skips a `FLAG_MOUNT_DIR` directory.
#[cfg(unix)]
fn crosses_mount_boundary(boundary: MountBoundary, entry_dev: u64) -> bool {
    !boundary.admits(entry_dev)
}

/// Whether `path` (a destination entry of type `file_type`) is a mount point the
/// delete pass must preserve under `--one-file-system`.
///
/// Only directories can be mount points (upstream restricts `FLAG_MOUNT_DIR` to
/// `S_ISDIR`). A `None` boundary (no `-x`) short-circuits to `false` so the
/// common delete pass is unchanged and pays no extra `stat`.
///
/// The entry is looked up where it would be removed: through `held` when its
/// directory is held, else below the directory the run entered.
///
/// # Errors
///
/// The `lstat` failed, so nothing is known about the entry and it must stay.
/// [`report_unstatable_entry`] says so.
#[cfg(unix)]
fn is_delete_mount_point(
    boundary_dev: Option<MountBoundary>,
    held: &HeldDir,
    path: &Path,
    file_type: impl Into<fast_io::EntryFileType>,
) -> io::Result<bool> {
    Ok(bounded_dir_device(boundary_dev, held, path, file_type)?
        .is_some_and(|(boundary, dev)| crosses_mount_boundary(boundary, dev)))
}

/// The boundary and the device of `path`, or `None` when there is no boundary
/// or `path` is not a directory.
#[cfg(unix)]
fn bounded_dir_device(
    boundary_dev: Option<MountBoundary>,
    held: &HeldDir,
    path: &Path,
    file_type: impl Into<fast_io::EntryFileType>,
) -> io::Result<Option<(MountBoundary, u64)>> {
    let Some(boundary) = boundary_dev else {
        return Ok(None);
    };
    if !file_type.into().is_dir() {
        return Ok(None);
    }
    let metadata = held.symlink_metadata(path)?;
    Ok(
        crate::local_copy::overrides::destination_device(path, &metadata)
            .map(|dev| (boundary, dev)),
    )
}

/// Non-unix no-op: without POSIX device ids there is no mount-point boundary to
/// enforce, so no destination entry is ever treated as a mount point.
#[cfg(not(unix))]
fn is_delete_mount_point(
    _boundary_dev: Option<MountBoundary>,
    _held: &HeldDir,
    _path: &Path,
    _file_type: impl Into<fast_io::EntryFileType>,
) -> io::Result<bool> {
    Ok(false)
}

/// Reports an entry of the delete pass whose `lstat` failed. The entry is left
/// alone, and the error stops later deletions. One that is gone needs no report.
///
/// upstream: flist.c:1755-1758 `make_file()` - `io_error |= IOERR_GENERAL` and
/// `readlink_stat(%s) failed`; the entry never enters the dirlist.
fn report_unstatable_entry(context: &mut CopyContext, path: &Path, error: &io::Error) {
    if error.kind() == io::ErrorKind::NotFound {
        return;
    }
    report_generator_failure(
        context,
        &format!("readlink_stat({}) failed", full_fname(path)),
        error,
    );
    context.record_delete_listing_error();
}

/// Whether the delete pass's listing leaves out the mount points it meets.
///
/// upstream: flist.c:1778-1786 - under `-xx`, `make_file()` drops a directory on
/// another filesystem before it looks at any filter; a single `-x` lists it with
/// `FLAG_MOUNT_DIR`.
pub(super) fn listing_omits_mount_points(context: &CopyContext) -> bool {
    context.options().one_file_system_level() >= 2
}

/// Whether `path` is a mount point that the listing leaves out.
///
/// Such a directory is neither entered nor removed, and it does not mark its
/// parent as non-empty: the parent's own `rmdir` meets it. An entry that
/// cannot be looked up stays listed, and the check before its removal reports it.
/// So does one that only a closed boundary refuses ([`MountBoundary::lists`]).
#[cfg(unix)]
pub(super) fn is_unlisted_mount_point(
    context: &CopyContext,
    boundary_dev: Option<MountBoundary>,
    path: &Path,
    file_type: fs::FileType,
) -> bool {
    listing_omits_mount_points(context)
        && matches!(
            bounded_dir_device(boundary_dev, &HeldDir::default(), path, file_type),
            Ok(Some((boundary, dev))) if !boundary.lists(dev)
        )
}

/// No device ids to compare: nothing is left out.
#[cfg(not(unix))]
pub(super) fn is_unlisted_mount_point(
    _context: &CopyContext,
    _boundary_dev: Option<MountBoundary>,
    _path: &Path,
    _file_type: fs::FileType,
) -> bool {
    false
}

/// Whether the directory at `path`, which stands in the way of another file
/// type, may be a mount point under `--one-file-system`.
///
/// It is compared with its own parent directory, not with
/// `make_room_device()`: that can be the destination root's filesystem, and an
/// ordinary directory below a mount point differs from it. A directory that
/// cannot be looked up may be one, so nothing in it is deleted.
///
/// rsync 3.5.2 has no such check: delete.c:201-211 looks at the children only,
/// so it empties the mounted directory and then fails to remove it.
#[cfg(unix)]
pub(super) fn may_be_mount_point(context: &CopyContext, path: &Path) -> bool {
    if !context.one_file_system_enabled() {
        return false;
    }
    let device = |path: &Path, metadata: io::Result<fast_io::EntryMetadata>| {
        crate::local_copy::overrides::destination_device(path, &metadata.ok()?)
    };
    let own = device(path, fast_io::destination_at::symlink_metadata(path));
    let parent = fast_io::destination_at::directory_of(path)
        .and_then(|parent| device(parent, fast_io::destination_at::metadata(parent)));
    own.is_none() || own != parent
}

/// No device ids to compare: nothing is a mount point.
#[cfg(not(unix))]
pub(super) fn may_be_mount_point(_context: &CopyContext, _path: &Path) -> bool {
    false
}

/// upstream: flist.c:1781-1784 - `[%s] skipping mount-point dir %s`; the
/// generator lists what it deletes.
pub(super) fn note_unlisted_mount_point(name: &Path) {
    info_log!(
        Mount,
        1,
        "[generator] skipping mount-point dir {}",
        name.display()
    );
}

/// Deletes entries in `destination` that are not in `source_entries`.
///
/// The `source_entries` parameter accepts any slice of types convertible to `&OsStr`,
/// including `&[OsString]` (owned) and `&[&OsString]` (borrowed), avoiding allocation
/// when borrowing from an existing data structure.
///
/// # Implementation path
///
/// Routes through [`delete_extraneous_entries_via_emitter`] so the
/// [`crate::delete::DeleteEmitter`] is the live unlink path for every
/// `--delete-*` timing mode.
pub(crate) fn delete_extraneous_entries<S: AsRef<OsStr>>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    source_entries: &[S],
) -> Result<(), LocalCopyError> {
    // upstream: generator.c:365-372 delete_in_dir() holds the one I/O-error
    // gate and tests it for every directory, so a listing failure in one sweep
    // stops each later one. The --delete-after pass also counts send-time
    // errors (do_delete_pass() runs once io_error holds MSG_IO_ERROR).
    let blocked = if context.delete_timing() == Some(crate::local_copy::DeleteTiming::After) {
        context.after_pass_blocked_by_io_error()
    } else {
        context.delete_pass_blocked_by_io_error()
    };
    if blocked {
        return Ok(());
    }
    // The `parallel-delete-consumer` feature opts into the parallel consumer.
    // `RealDeleteFs` is passed by value so the parallel consumer's
    // `Sync + Send + 'static` bound is satisfied; the sequential path is
    // unaffected because it takes the dispatcher generically by value too.
    delete_extraneous_entries_via_emitter(
        context,
        destination,
        relative,
        source_entries,
        RealDeleteFs::new(context.options().am_root_nonzero()),
    )
}

/// Emitter-backed deletion: computes the per-directory plan, hands it to
/// a fresh [`crate::delete::DeleteEmitter`], and threads the existing
/// per-entry bookkeeping (filter checks, `--max-delete`, partial-dir
/// protection, backup, summary, [`LocalCopyRecord`]) around the emitter
/// dispatch.
///
/// The emitter is the SOLE caller of [`DeleteFs`] methods, satisfying the
/// single-emitter invariant from
/// `docs/design/parallel-deterministic-delete.md` section 2.3. The
/// surrounding bookkeeping must never call `fs::remove_*` directly.
///
/// `fs` is parameterised so tests can substitute
/// [`crate::delete::RecordingDeleteFs`] and observe the unlink sequence
/// without touching the filesystem.
fn delete_extraneous_entries_via_emitter<S: AsRef<OsStr>, F>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    source_entries: &[S],
    fs: F,
) -> Result<(), LocalCopyError>
where
    F: DeleteFs + Copy + Sync + Send + 'static,
{
    // Route through the leaf-granular serial executor when any condition
    // holds; the wholesale `remove_dir_all` emitter below cannot serve them:
    //
    // 1. `--max-delete`: the cap must count every filesystem entry actually
    //    removed, including the leaves inside an extraneous directory, and stop
    //    mid-traversal once the limit is reached. The emitter removes an
    //    extraneous directory wholesale and counts it as a single deletion,
    //    silently exceeding the cap for directory subtrees. The leaf executor
    //    matches upstream delete.c:307/353 (guard-before-delete,
    //    increment-on-success).
    // 2. `--one-file-system`: a mount point nested inside an otherwise-doomed
    //    subtree must be preserved, but `remove_dir_all` recurses across the
    //    mount boundary and destroys it (data loss). The leaf executor checks
    //    the device boundary at every recursion level (see `remove_entry_capped`
    //    / `is_delete_mount_point`), so it never removes across a mount. With no
    //    `--max-delete` the cap is absent, so `cap_reached` is always false and
    //    the pass never reports a limit hit.
    // 3. `--backup`: every extraneous file must be backed up before removal
    //    (upstream delete.c:323-343 `make_backup` inside `delete_item`, invoked
    //    for each entry `delete_dir_contents` recurses over). The emitter peels
    //    a directory wholesale with `remove_dir_all`, which never backs up the
    //    contents - a silent data-loss gap. The leaf executor recurses
    //    depth-first and calls `delete_leaf`, which backs up each file, matching
    //    upstream's per-entry recursion.
    if context.options().max_deletion_limit().is_some()
        || context.one_file_system_enabled()
        || context.options().backup_enabled()
    {
        return delete_extraneous_entries_capped(context, destination, relative, source_entries);
    }

    // Phase 1: scan the destination directory, compute extras, and
    // produce a single-directory DeletePlan in upstream emission order.
    // The plan respects partial-dir protection and allows_deletion filter
    // rules before publication so the emitter sees only the entries that
    // should actually unlink.
    let plan = match build_plan_for_directory(context, destination, relative, source_entries)? {
        Some(plan) => plan,
        None => return Ok(()),
    };

    execute_delete_plan(context, destination, relative, plan, fs)
}

/// Runs the per-entry side effects and the emitter unlink for an already-built
/// [`DeletePlan`]. Shared by the immediate `--delete`/`--delete-before`/
/// `--delete-after` path (which builds the plan right before executing) and the
/// `--delete-delay` deferred path (which built the plan at decision time -
/// during the transfer, while the destination merge files were still absent -
/// and only executes here).
fn execute_delete_plan<F>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    plan: DeletePlan,
    fs: F,
) -> Result<(), LocalCopyError>
where
    F: DeleteFs + Copy + Sync + Send + 'static,
{
    // Under --one-file-system the wholesale `remove_dir_all` emitter must not
    // run at all: it would recurse across a mount boundary nested inside a
    // doomed subtree and destroy the mounted filesystem. Under --backup it would
    // peel a directory's contents without backing them up (upstream
    // delete.c:323-343 backs up every entry `delete_dir_contents` recurses
    // over). Route the already-built plan through the leaf executor, which
    // preserves a mount, pins its parent, and backs up each file before removal.
    // The immediate `--delete*` modes reach the leaf executor via the dispatch
    // in `delete_extraneous_entries_via_emitter`; this guard covers the deferred
    // `--delete-delay` plan, whose decided extras are consumed here rather than
    // rescanned.
    // A filter that keeps something inside an extraneous directory routes the
    // same way: each child meets the filters on its own and a protected one
    // keeps the directory (delete.c:151-265 delete_dir_contents, through the
    // is_excluded() check in get_dirlist()), where the emitter's
    // `remove_dir_all` would take it too.
    if context.one_file_system_enabled()
        || context.options().backup_enabled()
        || plan_keeps_a_descendant(context, destination, relative, &plan)
    {
        return remove_plan_capped(context, destination, relative, &plan);
    }

    for chunk in split_after_directories(plan) {
        context.check_shutdown()?;
        execute_delete_chunk(context, destination, relative, chunk, fs)?;
    }
    Ok(())
}

/// Splits `plan` so each chunk ends with an extraneous directory, keeping
/// emission order.
///
/// upstream: generator.c:392-418 delete_in_dir() finishes delete_item() on one
/// extraneous entry, subtree included, before it looks at the next, and
/// delete.c:256 frees each listing once its directory is done. Running the
/// side effects, emitter and row commit per chunk holds one doomed subtree at
/// a time instead of the whole sweep; plain files stay batched so they share
/// one held directory.
fn split_after_directories(plan: DeletePlan) -> Vec<DeletePlan> {
    let mut chunks = Vec::new();
    let mut chunk = Vec::new();
    for entry in plan.extras {
        let closes_chunk = matches!(entry.kind, DeleteEntryKind::Dir);
        chunk.push(entry);
        if closes_chunk {
            chunks.push(DeletePlan::from_extras(
                plan.directory.clone(),
                std::mem::take(&mut chunk),
            ));
        }
    }
    if !chunk.is_empty() {
        chunks.push(DeletePlan::from_extras(plan.directory, chunk));
    }
    chunks
}

/// Runs the side effects, the emitter and the row commit for one chunk of a
/// directory's extras; see [`split_after_directories`].
fn execute_delete_chunk<F>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    plan: DeletePlan,
    fs: F,
) -> Result<(), LocalCopyError>
where
    F: DeleteFs + Sync + Send + 'static,
{
    // Build a single-directory DeleteContext, observe the segment so the cursor
    // yields the directory, publish the plan directly into the context's map,
    // and drain via emit_one.
    //
    // The cursor root must equal the plan's directory key so
    // `cursor.next_ready()` yields a path that `plans.take()` resolves to the
    // published plan. `DeleteContext::new` would leave the cursor at the empty
    // relative path; use `with_cursor_root` to seat it on the absolute
    // destination the plan is keyed on.
    // Run side-effects (records, summary, backup) BEFORE dispatch so the
    // dry-run path is observably identical to a live unlink. Then
    // (unless dry-run) hand the plan to the emitter for the actual
    // syscalls.
    let DeleteSideEffects {
        kept,
        mut rows,
        listings,
    } = apply_delete_side_effects(context, destination, relative, plan)?;
    if context.mode().is_dry_run() {
        commit_deletion_rows(context, &listings, rows, &[]);
        return Ok(());
    }
    // A directory a failed listing keeps is emptied entry by entry below;
    // the emitter's wholesale removal would stop at the unlistable child.
    let plans_map = Arc::new(DeletePlanMap::new());
    listings.publish(&plans_map, |entry| {
        kept.contains(&transfer_name(
            destination,
            relative,
            Path::new(&entry.name),
        ))
    });
    let ctx = DeleteContext::with_cursor_root(
        plans_map,
        destination.to_path_buf(),
        destination.to_path_buf(),
        true,
    );
    // `observe_directory` is called with an empty child list because the
    // single-directory cleanup path has no parent segment to enumerate;
    // the receiver pipeline drives the segment-observation hook in the
    // multi-segment delete flow.
    ctx.observe_directory(destination.to_path_buf(), &[]);

    let mut failures =
        remove_pinned_victims(&fs, destination, relative, &kept, &listings, &mut rows);
    let outcome = ctx.emit_one(fs).map_err(|error| {
        LocalCopyError::io("emit delete plan", destination.to_path_buf(), error)
    })?;
    let stopped = outcome.stopped || fast_io::signal::shutdown_requested();
    if stopped {
        // The entries a stop left in place are neither deleted nor failed, so
        // only the ones that are gone get a row.
        // upstream: delete.c:352 - delete_item() logs after the removal.
        rows.retain(|row| match row {
            DeletionRow::NotEmpty(_) => false,
            DeletionRow::Deleted { entry, .. } => {
                let path = destination_path(destination, relative, &listings.name(*entry));
                fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            }
        });
    }
    // The emitter never aborts on a per-entry errno; a swallowed
    // unlink/rmdir error surfaces as exit code 23 in the outcome. Fold
    // it into the copy context so the run finishes RERR_PARTIAL while the
    // pass keeps deleting the rest of the tree (upstream delete.c:201-384
    // FERROR_XFER + `io_error |= IOERR_GENERAL`).
    if outcome.exit_code == EMITTER_PARTIAL_EXIT_CODE || !failures.is_empty() {
        context.record_delete_io_error();
    }
    failures.extend(outcome.failures);
    let failed: Vec<PathBuf> = failures
        .iter()
        .map(|failure| transfer_name(destination, relative, &failure.path))
        .collect();
    commit_deletion_rows(context, &listings, rows, &failed);
    for (failure, name) in failures.iter().zip(&failed) {
        report_delete_failure(failure.is_dir, name, &failure.error);
    }
    for directory in &outcome.not_empty {
        report_non_empty_dir(&transfer_name(destination, relative, directory));
    }

    if stopped {
        return Err(LocalCopyError::interrupted());
    }
    Ok(())
}

/// Removes, one at a time and in walk order, the recorded victims inside each
/// directory a failed listing keeps. A directory whose removal finds it
/// non-empty becomes a `cannot delete non-empty directory` row in place.
/// Returns the removals that failed otherwise. A shutdown signal ends the loop
/// early; the caller then drops the rows of the entries that are still there.
///
/// upstream: delete.c:201-265 delete_dir_contents() deletes every listed
/// child through delete_item() and leaves the directory; delete.c:369-372
/// reports an rmdir that met ENOTEMPTY as a non-empty directory.
fn remove_pinned_victims<F: DeleteFs>(
    fs: &F,
    destination: &Path,
    relative: Option<&Path>,
    kept: &[PathBuf],
    listings: &Listings,
    rows: &mut [DeletionRow],
) -> Vec<DeleteFailure> {
    let mut failures = Vec::new();
    if kept.is_empty() {
        return failures;
    }
    for row in rows.iter_mut() {
        if fast_io::signal::shutdown_requested() {
            break;
        }
        let DeletionRow::Deleted { entry, kind } = *row else {
            continue;
        };
        let name = listings.name(entry);
        if !kept.iter().any(|dir| name.starts_with(dir)) {
            continue;
        }
        let path = destination_path(destination, relative, &name);
        let is_dir = kind == DeleteEntryKind::Dir;
        let result = match kind {
            DeleteEntryKind::Dir => fs.rmdir(&path),
            DeleteEntryKind::Symlink => fs.unlink_symlink(&path),
            DeleteEntryKind::File => fs.unlink_file(&path),
            DeleteEntryKind::Device | DeleteEntryKind::Special => fs.unlink_device(&path),
        };
        match result {
            Ok(()) => {}
            Err(error) if is_dir && error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                *row = DeletionRow::NotEmpty(entry);
            }
            Err(error) => failures.push(DeleteFailure {
                path,
                is_dir,
                error,
            }),
        }
    }
    failures
}

/// `--delete-delay` decision hook: computes the delete plan for `destination`
/// during the transfer walk (so the persistent delete-filter chain reflects the
/// DURING state - the destination's per-dir merge files have not been copied
/// yet) and defers the concrete plan for execution after the transfer.
///
/// upstream: generator.c:412 `delete_during == 2` calls `remember_delete(fp, ...)`
/// from inside `delete_in_dir` - the decision (including
/// `change_local_filter_dir`) happens during the walk, only the unlink is
/// postponed to `do_delayed_deletions()` (generator.c:3450). Deciding at flush
/// time instead would wrongly consult the by-then-present merge files.
pub(crate) fn decide_and_defer_delayed_deletions<S: AsRef<OsStr>>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    source_entries: &[S],
) -> Result<(), LocalCopyError> {
    if let Some(plan) = decide_deletion(context, destination, relative, source_entries)? {
        context.defer_decided_deletion(
            destination.to_path_buf(),
            relative.map(Path::to_path_buf),
            plan,
        );
    }
    Ok(())
}

/// Lists `destination` and decides what a `--delete-delay` run removes from it
/// later. `None` when nothing in it may be deleted.
///
/// upstream: generator.c:412-414 - `delete_in_dir()` with `delete_during == 2`.
pub(crate) fn decide_deletion<S: AsRef<OsStr>>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    source_entries: &[S],
) -> Result<Option<DeletePlan>, LocalCopyError> {
    if context.delete_pass_blocked_by_io_error() {
        return Ok(None);
    }
    build_plan_for_directory(context, destination, relative, source_entries)
}

/// Executes a `--delete-delay` plan decided during the walk. Mirrors
/// [`execute_delete_plan`] with the real filesystem dispatcher; the plan already
/// encodes the during-time filter decision, so no directory rescan or filter
/// re-evaluation happens here.
pub(crate) fn execute_decided_deletion(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    plan: DeletePlan,
) -> Result<(), LocalCopyError> {
    execute_delete_plan(
        context,
        destination,
        relative,
        plan,
        RealDeleteFs::new(context.options().am_root_nonzero()),
    )
}

/// Leaf-granular, serial deletion path used whenever `--max-delete` or
/// `--one-file-system` is active.
///
/// The emitter path counts an extraneous directory as a single deletion and
/// removes its subtree with `remove_dir_all`, so a directory holding N files
/// costs one unit against the cap even though N+1 filesystem entries vanish.
/// That undercount lets a small `--max-delete` value silently remove an
/// unbounded number of files, and the wholesale removal also recurses across a
/// mount boundary that `--one-file-system` must not cross. This path instead
/// walks every candidate depth-first, checks the cap before each individual
/// unlink, and checks the device boundary before recursing into any directory
/// (see `remove_entry_capped`), counting only successful deletions - exactly
/// mirroring upstream `delete.c:delete_item`/`delete_dir_contents` where
/// `stats.deleted_files` is compared against `max_delete` before every entry
/// and incremented only on a successful removal (`delete.c:307` guard,
/// `delete.c:353` increment), and a mount point pins its parent
/// (`delete.c:206-214`). With no `--max-delete` the cap is absent, so
/// `cap_reached` is always false and the pass never reports a limit hit.
///
/// The global running count is `context.summary().items_deleted()`, which the
/// per-entry side effects already maintain across directories, so the cap is
/// enforced consistently over the whole transfer, not just one directory.
fn delete_extraneous_entries_capped<S: AsRef<OsStr>>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    source_entries: &[S],
) -> Result<(), LocalCopyError> {
    let plan = match build_plan_for_directory(context, destination, relative, source_entries)? {
        Some(plan) => plan,
        None => return Ok(()),
    };
    remove_plan_capped(context, destination, relative, &plan)
}

/// Removes the victims of `plan` leaf by leaf under the `--max-delete` cap and
/// the `--one-file-system` boundary.
fn remove_plan_capped(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    plan: &DeletePlan,
) -> Result<(), LocalCopyError> {
    // --one-file-system boundary device threaded through the recursion so a
    // mount point nested inside a doomed subtree is preserved and pins its
    // parent, matching upstream delete.c:206-214. `build_plan_for_directory`
    // already excluded direct-child mounts, so this guards the deeper levels.
    let boundary_dev = context.removal_boundary(destination);

    // Entries are visited in upstream `delete_in_dir` emission order (the
    // reverse-sorted order `sort_by_name` locks in) so the prefix that
    // survives when the cap trips matches upstream's traversal.
    let mut skipped = 0u64;
    for entry in &plan.extras {
        let name_path = PathBuf::from(entry.name.as_os_str());
        let path = destination.join(&name_path);
        let entry_relative = match relative {
            Some(base) => base.join(&name_path),
            None => name_path,
        };
        remove_top_entry_capped(
            context,
            &path,
            &entry_relative,
            &mut skipped,
            Reach::TopLevel,
            boundary_dev,
            Some(entry.kind),
        )?;
    }

    // upstream: delete.c:307-309 - a capped entry only bumps `skipped_deletes`;
    // the transfer continues and generator.c:3454-3457 reports the total once.
    context.record_skipped_deletes(skipped);
    Ok(())
}

/// Orders two directory children the way upstream `get_dirlist` sorts them
/// for a delete pass: protocol-29 `f_name_cmp` places non-directories before
/// directories (t_ITEM before t_PATH, upstream: flist.c:3906), then by name.
/// Callers `reverse()` the sorted slice to reproduce upstream's reverse
/// dirlist iteration (`for (i = dirlist->used; i--; )`, delete.c:201 /
/// generator.c:394), so directories are visited first, then files - the
/// order that decides which entries survive a `--max-delete` cap and the
/// order deletion log lines are emitted.
fn cmp_child_delete_order(a: (&OsStr, bool), b: (&OsStr, bool)) -> std::cmp::Ordering {
    a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0))
}

/// How upstream reaches an entry removed under the `--max-delete` cap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// A top-level extraneous entry: `delete_in_dir()` calls `delete_item()`
    /// without `DEL_DIR_IS_EMPTY` (generator.c:407-416), so a directory the cap
    /// left populated is not counted in `skipped`.
    TopLevel,
    /// A child met while `delete_dir_contents()` empties a directory; it reaches
    /// `delete_item(..., DEL_DIR_IS_EMPTY)` (delete.c:241), so a cap-saturated
    /// non-empty directory is counted.
    Nested,
    /// A `--delete-missing-args` entry: `delete_item()` runs before
    /// `DEL_NO_UID_WRITE` is computed (generator.c:2157-2162, :2190-2192).
    MissingArg,
}

/// The mode `DEL_NO_UID_WRITE` sets on an entry, decided from its listing:
/// `Some(mode | S_IWUSR)` when the entry lacks the owner write bit, this
/// process owns it and `am_root` is zero, else `None`. `am_root` is the
/// non-zero test, so `--super` and `--fake-super` withhold the grant too.
///
/// upstream: generator.c:409 / delete.c:229 - `!(fp->mode & S_IWUSR) &&
/// !am_root && fp->flags & FLAG_OWNED_BY_US` on the mode `get_dirlist()` read
/// with `lstat`; flist.c:1972 sets `FLAG_OWNED_BY_US` when `st_uid ==
/// our_uid`, and the chmod is given `fp->mode | S_IWUSR`.
pub(crate) fn owner_write_grant(metadata: &fs::Metadata, am_root: bool) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        owner_write_mode(metadata.mode(), metadata.uid(), am_root)
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, am_root);
        None
    }
}

#[cfg(unix)]
fn owner_write_mode(mode: u32, uid: u32, am_root: bool) -> Option<u32> {
    let owned = uid == ::metadata::identity::effective_uid();
    (mode & 0o200 == 0 && !am_root && owned).then_some(mode | 0o200)
}

/// Sets the `grant` [`owner_write_grant`] decided on `path` before it is
/// emptied or removed. A dry run changes nothing, and the result is not
/// checked: a refused chmod resurfaces as the removal's own error.
/// `relative` is `path` below the transfer root.
///
/// upstream: delete.c:62-69 `del_chmod()` (through the held directory when
/// there is one), reached from delete.c:229-230 and delete.c:291-292;
/// syscall.c:4483 returns early under `dry_run`.
pub(crate) fn grant_owner_write_before_delete(
    context: &CopyContext,
    held: &HeldDir,
    path: &Path,
    relative: &Path,
    grant: Option<u32>,
) {
    #[cfg(unix)]
    if let Some(mode) = grant
        && !context.mode().is_dry_run()
    {
        let _ = held.chmod(path, relative, mode);
    }
    #[cfg(not(unix))]
    let _ = (context, held, path, relative, grant);
}

/// Whether a listing that failed, wholly or for one child, keeps its
/// directory. After `get_dirlist()` comes back short, upstream still tries the
/// directory's rmdir; a real one fails with ENOTEMPTY, but a dry run's
/// "succeeds", so the directory is reported deleted.
///
/// upstream: delete.c:171-173 (`!dirlist->used` -> DR_SUCCESS), delete.c:321
/// rmdir, syscall.c `do_rmdir()` returning 0 under `dry_run`.
fn failed_listing_keeps_dir(context: &CopyContext) -> bool {
    !context.mode().is_dry_run()
}

/// One child of a directory the delete pass lists, typed by its own `lstat`.
struct ListedChild {
    name: OsString,
    file_type: fs::FileType,
    owner_write_grant: Option<u32>,
}

/// A listed child's type and [`owner_write_grant`], or its `lstat` error.
type ChildStat = io::Result<(fs::FileType, Option<u32>)>;

/// Directory entries stat'ed per parallel batch: enough to keep every rayon
/// worker busy, small enough that the transient `DirEntry` buffer stays flat
/// however large the directory is.
const STAT_BATCH: usize = 4096;

/// Lists `dir`'s children with an `lstat` of each, made through the open
/// directory, handing each to `each` in readdir order. Returns `false` when a
/// child could not be stat'ed, so `dir` cannot be emptied.
///
/// The stats are independent reads, so each batch runs them on rayon; reports
/// and callbacks stay sequential and in order.
///
/// upstream: get_dirlist() -> send_directory() -> make_file() lstats every
/// name; flist.c:1755-1758 drops one whose `readlink_stat` fails after
/// `readlink_stat(...) failed` with `io_error |= IOERR_GENERAL`.
fn stat_children(
    context: &mut CopyContext,
    dir: &Path,
    mut read_dir: fs::ReadDir,
    mut each: impl FnMut(&mut CopyContext, ListedChild),
) -> Result<bool, LocalCopyError> {
    let mut complete = true;
    let am_root = context.options().am_root_nonzero();
    loop {
        let batch = read_dir
            .by_ref()
            .take(STAT_BATCH)
            .collect::<io::Result<Vec<fs::DirEntry>>>()
            .map_err(|error| LocalCopyError::io("read extraneous directory entry", dir, error))?;
        if batch.is_empty() {
            return Ok(complete);
        }
        let stats: Vec<(OsString, ChildStat)> = batch
            .into_par_iter()
            .map(|entry| {
                let stat = entry
                    .metadata()
                    .map(|metadata| (metadata.file_type(), owner_write_grant(&metadata, am_root)));
                (entry.file_name(), stat)
            })
            .collect();
        for (name, stat) in stats {
            context.enforce_timeout()?;
            match stat {
                Ok((file_type, owner_write_grant)) => each(
                    context,
                    ListedChild {
                        name,
                        file_type,
                        owner_write_grant,
                    },
                ),
                Err(error) => {
                    complete &= error.kind() == io::ErrorKind::NotFound;
                    report_unstatable_entry(context, &dir.join(&name), &error);
                }
            }
        }
    }
}

/// An entry the capped walk removes, typed by the `lstat` that listed it.
struct Victim<'a> {
    path: &'a Path,
    relative: &'a Path,
    file_type: fast_io::EntryFileType,
    owner_write_grant: Option<u32>,
}

/// `lstat`s an entry of a directory that was listed.
///
/// On Windows it is found the way the listing found it, also behind a link that
/// leaves the destination. rsync lists such an entry too and has its removal
/// refused, `delete_file: unlink(%s) failed`; [`RealDeleteFs`] makes that check.
/// [`fast_io::destination_at::symlink_metadata`] would refuse the lookup there.
fn listed_metadata(path: &Path) -> io::Result<fast_io::EntryMetadata> {
    #[cfg(windows)]
    {
        fs::symlink_metadata(path).map(fast_io::EntryMetadata::Std)
    }
    #[cfg(not(windows))]
    {
        fast_io::destination_at::symlink_metadata(path)
    }
}

/// `lstat`s a top-level entry in the directory the run entered and removes it
/// through the capped walk; an entry that vanished first is left alone.
///
/// `listed_as` is the kind the listing gave the entry, `None` for one that was
/// not listed. The mount check belongs to the listing and only looks at
/// directories, so one that was listed as something else is not entered. Its
/// `unlink` fails and is reported, as upstream's does: delete.c:345 goes by the
/// listed mode.
fn remove_top_entry_capped(
    context: &mut CopyContext,
    path: &Path,
    relative: &Path,
    skipped: &mut u64,
    reach: Reach,
    boundary_dev: Option<MountBoundary>,
    listed_as: Option<DeleteEntryKind>,
) -> Result<(), LocalCopyError> {
    let metadata = match listed_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            report_unstatable_entry(context, path, &error);
            return Ok(());
        }
    };
    if metadata.is_dir() && listed_as.is_some_and(|kind| !matches!(kind, DeleteEntryKind::Dir)) {
        if !context.mode().is_dry_run()
            && let Err(error) = RealDeleteFs::default().unlink_file(path)
        {
            step_over_delete_failure(context, false, relative, &error);
        }
        return Ok(());
    }
    #[cfg(unix)]
    let owner_write_grant = owner_write_mode(
        metadata.mode(),
        metadata.uid(),
        context.options().am_root_nonzero(),
    );
    #[cfg(not(unix))]
    let owner_write_grant = None;
    let victim = Victim {
        path,
        relative,
        file_type: metadata.file_type(),
        owner_write_grant,
    };
    remove_entry_capped(
        context,
        &HeldDir::default(),
        victim,
        skipped,
        reach,
        boundary_dev,
    )?;
    Ok(())
}

/// Recursively removes one extraneous entry under the `--max-delete` cap,
/// returning `true` when the entry was fully removed and `false` when it (or
/// part of its subtree) was left in place because the cap was reached.
///
/// Mirrors upstream `delete_item`: a directory first has its contents peeled
/// depth-first (`delete_dir_contents`, reverse-sorted iteration), then the
/// now-empty directory is itself subject to the same guard before its own
/// removal. `skipped` accumulates the count reported to the user, matching
/// upstream's `skipped_deletes` (`delete.c:308`).
///
/// `reach` says how upstream arrives at the entry; see [`Reach`].
///
/// `held` is the open parent directory `path` is removed through, when the
/// caller is emptying one.
fn remove_entry_capped(
    context: &mut CopyContext,
    held: &HeldDir,
    victim: Victim<'_>,
    skipped: &mut u64,
    reach: Reach,
    boundary_dev: Option<MountBoundary>,
) -> Result<bool, LocalCopyError> {
    context.enforce_timeout()?;
    let Victim {
        path,
        relative: entry_relative,
        file_type,
        owner_write_grant,
    } = victim;

    // upstream: generator.c:398 / delete.c:206-214 - a mount point is never
    // deleted and pins its enclosing directory as non-empty. Under
    // --one-file-system a directory on another device than the delete pass is
    // on is that mount point: preserve it and return `false` so the caller
    // leaves the parent in place. The check runs at every recursion level, so a
    // mount nested inside a doomed subtree pins the whole ancestor chain. A
    // top-level victim was checked when its directory was listed: upstream's
    // delete_item() does not look again, and a --delete-delay replay runs under
    // another boundary than the listing did. A missing argument was never
    // listed, and generator.c:2157-2161 does not check it either. Under -xx the
    // listing left the mount point out, so none arrives here.
    let mount_point = match reach {
        Reach::Nested => is_delete_mount_point(boundary_dev, held, path, file_type),
        _ => Ok(false),
    };
    let mount_point = match mount_point {
        Ok(mount_point) => mount_point,
        // The entry is left out of the listing; the rmdir of its directory
        // finds what is still there.
        Err(error) => {
            report_unstatable_entry(context, path, &error);
            return Ok(true);
        }
    };
    if mount_point {
        // upstream: delete.c:206-211 - inside delete_dir_contents() the mount
        // point is only a DEBUG_GTE(DEL, 1) note.
        debug_log!(
            Del,
            1,
            "mount point, {}, pins parent directory",
            entry_relative.display()
        );
        return Ok(false);
    }

    // upstream: generator.c:409-410 sets DEL_NO_UID_WRITE for a top-level
    // entry and delete.c:229-230 chmods each child, both before the
    // delete.c:307 cap check; generator.c:2161 deletes a missing argument
    // without it.
    if reach != Reach::MissingArg {
        grant_owner_write_before_delete(context, held, path, entry_relative, owner_write_grant);
    }

    if file_type.is_dir() {
        let Some(all_children_removed) =
            remove_children_capped(context, path, entry_relative, skipped, boundary_dev)?
        else {
            return Ok(true);
        };
        if !all_children_removed {
            // Contents survived because the cap was reached, so the directory
            // cannot be removed. upstream: delete.c:261 prints this once per
            // non-empty directory without flagging an I/O error. upstream
            // delete.c:261 prints the transfer-relative name (`f_name`), not the
            // absolute destination path.
            info_log!(
                Nonreg,
                1,
                "cannot delete non-empty directory: {}",
                entry_relative.display().to_string().replace('\\', "/")
            );
            // upstream: delete.c:294-303 - a top-level directory that kept
            // something goes to check_ret: no rmdir, and no count against the
            // cap.
            if reach != Reach::Nested {
                return Ok(false);
            }
            // upstream: delete.c:232-244 - a nested one still reaches
            // delete_item() with DEL_DIR_IS_EMPTY. That counts it once the cap
            // is spent and otherwise tries the rmdir, which names it again on
            // ENOTEMPTY and fails the run on any other error, such as EBUSY for
            // a mount point. The parent stays non-empty whatever comes back.
            if cap_reached(context) {
                *skipped = skipped.saturating_add(1);
            } else {
                delete_leaf(context, held, path, entry_relative, file_type)?;
            }
            return Ok(false);
        }

        // The directory is empty; it is itself a deletion subject to the cap.
        if cap_reached(context) {
            *skipped = skipped.saturating_add(1);
            return Ok(false);
        }
        return delete_leaf(context, held, path, entry_relative, file_type);
    }

    // Regular file, symlink, device, or special: a single deletion.
    if cap_reached(context) {
        *skipped = skipped.saturating_add(1);
        return Ok(false);
    }
    delete_leaf(context, held, path, entry_relative, file_type)
}

/// The directory being emptied, held open so each child goes with one
/// `unlinkat` against it instead of a fresh walk of its whole path.
///
/// upstream: delete.c:50-77 `del_held_dfd()` / `del_unlink()`; the directory
/// is held by `delete_dir_contents()` at delete.c:190-200.
#[derive(Default)]
pub(crate) struct HeldDir {
    #[cfg(unix)]
    fd: Option<std::os::fd::OwnedFd>,
}

impl HeldDir {
    /// `lstat`s the child `path` through the held descriptor, or below the
    /// directory the run entered when nothing is held.
    #[cfg(unix)]
    fn symlink_metadata(&self, path: &Path) -> io::Result<fast_io::EntryMetadata> {
        use std::os::fd::AsFd;
        match (&self.fd, path.file_name()) {
            (Some(dir), Some(name)) => {
                fast_io::fstatat_nofollow(dir.as_fd(), name).map(fast_io::EntryMetadata::At)
            }
            _ => fast_io::destination_at::symlink_metadata(path),
        }
    }

    /// Holds `path` open. Holds nothing when confinement is opted out or the
    /// open is refused; removals then go by full path and refuse on their own,
    /// as upstream's `-1` from `open_dir_secure()` does.
    fn open(path: &Path) -> Self {
        #[cfg(unix)]
        let fd = RealDeleteFs::default().open_dir(path).ok().flatten();
        #[cfg(not(unix))]
        let _ = path;
        Self {
            #[cfg(unix)]
            fd,
        }
    }

    /// Sets `mode` on the child `path` of the held directory through the held
    /// descriptor, or by path when nothing is held; `relative` is `path`
    /// below the transfer root, which picks `do_chmod_at()`'s arm.
    ///
    /// upstream: delete.c:62-69 `del_chmod()`.
    #[cfg(unix)]
    fn chmod(&self, path: &Path, relative: &Path, mode: u32) -> io::Result<()> {
        use std::os::fd::AsFd;
        match (&self.fd, path.file_name()) {
            (Some(dir), Some(name)) => RealDeleteFs::chmod_at(dir.as_fd(), name, mode),
            _ => {
                let in_root = relative.parent().is_none_or(|p| p.as_os_str().is_empty());
                RealDeleteFs::chmod(path, in_root, mode)
            }
        }
    }

    /// Removes the child `path` of the held directory.
    ///
    /// A non-directory that fails through the held descriptor is retried by
    /// full path (upstream delete.c:71-77 `del_unlink`); a directory is not
    /// (delete.c:321).
    fn remove(&self, path: &Path, file_type: impl Into<fast_io::EntryFileType>) -> io::Result<()> {
        let file_type = file_type.into();
        let fs = RealDeleteFs::default();
        #[cfg(unix)]
        if let (Some(dir), Some(name)) = (&self.fd, path.file_name()) {
            use std::os::fd::AsFd;
            if file_type.is_dir() {
                return fs.rmdir_at(dir.as_fd(), name);
            }
            let held = if file_type.is_symlink() {
                fs.unlink_symlink_at(dir.as_fd(), name)
            } else {
                fs.unlink_file_at(dir.as_fd(), name)
            };
            if held.is_ok() {
                return held;
            }
        }
        if file_type.is_dir() {
            fs.rmdir(path)
        } else if file_type.is_symlink() {
            fs.unlink_symlink(path)
        } else {
            fs.unlink_file(path)
        }
    }
}
/// Whether a filter keeps an entry inside one of `plan`'s extraneous
/// directories. Only then must they be emptied one checked child at a time;
/// otherwise the wholesale removal deletes exactly what upstream would.
fn plan_keeps_a_descendant(
    context: &CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    plan: &DeletePlan,
) -> bool {
    if !context.deletion_filters_active() {
        return false;
    }
    plan.extras
        .iter()
        .filter(|entry| matches!(entry.kind, DeleteEntryKind::Dir))
        .any(|entry| {
            let name = Path::new(&entry.name);
            let entry_relative =
                relative.map_or_else(|| name.to_path_buf(), |base| base.join(name));
            subtree_keeps_an_entry(context, &destination.join(name), &entry_relative)
        })
}

/// Whether a filter keeps any entry below `path`, named `relative` for
/// filter matching.
fn subtree_keeps_an_entry(context: &CopyContext, path: &Path, relative: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    // upstream: delete.c:165 - the directory's own merge files judge its
    // children (push_local_filters).
    let Ok(_merge_rules) = context.enter_destination_for_deletion(path, Some(relative)) else {
        return true;
    };
    entries.flatten().any(|entry| {
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let child = relative.join(entry.file_name());
        !context.allows_deletion(&child, is_dir)
            || (is_dir && subtree_keeps_an_entry(context, &entry.path(), &child))
    })
}

/// Reports a removal the capped delete pass could not make and records it
/// for the exit code; the pass keeps deleting siblings and the transfer goes
/// on (upstream: delete.c:373-376, `DR_FAILURE` never aborts the pass).
/// Returns `false`, the entry's "not removed" result.
fn step_over_delete_failure(
    context: &mut CopyContext,
    is_dir: bool,
    entry_relative: &Path,
    error: &io::Error,
) -> bool {
    report_delete_failure(is_dir, entry_relative, error);
    context.record_delete_io_error();
    false
}
/// Rebuilds the transfer-relative name of `path`, an entry under the cleaned
/// `destination` whose own transfer-relative name is `relative`.
fn transfer_name(destination: &Path, relative: Option<&Path>, path: &Path) -> PathBuf {
    let name = path.strip_prefix(destination).unwrap_or(path);
    relative.map_or_else(|| name.to_path_buf(), |base| base.join(name))
}

/// Inverse of [`transfer_name`]: the on-disk path of a transfer name.
fn destination_path(destination: &Path, relative: Option<&Path>, name: &Path) -> PathBuf {
    let tail = relative
        .and_then(|base| name.strip_prefix(base).ok())
        .unwrap_or(name);
    destination.join(tail)
}
/// Reports a doomed directory the delete pass could not list and raises the
/// general I/O error that stops every later deletion unless
/// `--ignore-errors` is given. Returns `false` for a directory that vanished,
/// which upstream passes over silently.
///
/// upstream: flist.c:2453-2462 send_directory() - `io_error |=
/// IOERR_GENERAL; rsyserr(FERROR_XFER, errno, "opendir %s failed", ...)`
/// unless errno is ENOENT; generator.c:365-372 delete_in_dir() then skips.
fn report_unlistable_dir(context: &mut CopyContext, path: &Path, error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::NotFound {
        return false;
    }
    report_generator_failure(
        context,
        &format!("opendir {} failed", full_fname(path)),
        error,
    );
    context.record_delete_listing_error();
    true
}

/// Reports a filter file at the destination that exists but could not be read.
/// No directory is swept after that. Any other error is returned.
///
/// upstream: exclude.c:1721-1741 goes on without the rules. Here the files that
/// they may protect stay, and the run exits 23.
fn report_unreadable_filter_file(
    context: &mut CopyContext,
    error: LocalCopyError,
) -> Result<(), LocalCopyError> {
    let LocalCopyErrorKind::Io {
        action,
        path,
        source,
    } = error.kind()
    else {
        return Err(error);
    };
    report_generator_failure(
        context,
        &format!("failed to {action} {}", full_fname(path)),
        source,
    );
    context.record_unknown_delete_rules();
    Ok(())
}

/// Prints upstream's notice for a directory that keeps some of its contents.
///
/// upstream: delete.c:260-262 / delete.c:369-371 - FINFO with the
/// transfer-relative name, shown at the default verbosity; NONREG is oc's info
/// category present at verbose level 0.
fn report_non_empty_dir(name: &Path) {
    info_log!(
        Nonreg,
        1,
        "cannot delete non-empty directory: {}",
        name.display().to_string().replace('\\', "/")
    );
}

/// Prints upstream's diagnostic for an entry the delete pass could not remove.
///
/// upstream: delete.c:373-375 - `rsyserr(FERROR_XFER, errno, "delete_file:
/// %s(%s) failed", what, fbuf)`, from the generator, with the
/// transfer-relative name.
fn report_delete_failure(is_dir: bool, name: &Path, error: &io::Error) {
    logging::escape::eprint_terminal_fmt(format_args!(
        "rsync: [generator] delete_file: {}({}) failed: {}",
        if is_dir { "rmdir" } else { "unlink" },
        name.display().to_string().replace('\\', "/"),
        crate::local_copy::upstream_io_error(error),
    ));
}

/// Peels `path`'s children depth-first under the `--max-delete` cap, in
/// upstream's reverse-sorted delete order, returning `Some(false)` when any
/// child survived and `None` when `path` vanished before it could be read.
///
/// upstream: delete.c:151-263 `delete_dir_contents()` - each child reaches
/// `delete_item(..., DEL_DIR_IS_EMPTY)` and so the `delete.c:307` cap.
fn remove_children_capped(
    context: &mut CopyContext,
    path: &Path,
    entry_relative: &Path,
    skipped: &mut u64,
    boundary_dev: Option<MountBoundary>,
) -> Result<Option<bool>, LocalCopyError> {
    // Peel the directory's contents depth-first in upstream reverse-sorted
    // order before considering the directory itself.
    let read_dir = match fs::read_dir(path) {
        Ok(read_dir) => read_dir,
        // upstream: delete.c:169-173 - a directory that cannot be listed counts
        // as empty, so its own rmdir comes next and reports what it meets.
        Err(error) => {
            let reported = report_unlistable_dir(context, path, &error);
            return Ok(reported.then_some(true));
        }
    };
    let mut children = Vec::new();
    // A child that could not be stat'ed is reported and left out; the rmdir
    // finds it still there.
    let _complete = stat_children(context, path, read_dir, |context, child| {
        if is_unlisted_mount_point(
            context,
            boundary_dev,
            &path.join(&child.name),
            child.file_type,
        ) {
            note_unlisted_mount_point(&entry_relative.join(&child.name));
        } else {
            children.push(child);
        }
    })?;
    // upstream: delete.c:165 - push_local_filters() loads this directory's
    // own merge files before its children are judged; the guard pops them.
    let _merge_rules = match context.enter_destination_for_deletion(path, Some(entry_relative)) {
        Ok(rules) => rules,
        Err(error) => {
            report_unreadable_filter_file(context, error)?;
            return Ok(Some(false));
        }
    };
    // Peel contents in upstream's reverse-sorted delete order so the
    // prefix that survives when `--max-delete` trips matches upstream.
    children.sort_unstable_by(|a, b| {
        cmp_child_delete_order(
            (&a.name, a.file_type.is_dir()),
            (&b.name, b.file_type.is_dir()),
        )
    });
    children.reverse();
    // upstream: delete.c:174-200 - an empty listing returns before the
    // directory is held; a dry run removes nothing, so it holds nothing.
    let held = if children.is_empty() || context.mode().is_dry_run() {
        HeldDir::default()
    } else {
        HeldDir::open(path)
    };

    let mut all_children_removed = true;
    for child in children {
        let child_path = path.join(&child.name);
        let child_relative = entry_relative.join(&child.name);
        // upstream: delete.c:168-170 - get_dirlist() leaves out a child the
        // filters protect, and counts it so the directory stays non-empty.
        if !context.allows_deletion(&child_relative, child.file_type.is_dir()) {
            all_children_removed = false;
            continue;
        }
        let victim = Victim {
            path: &child_path,
            relative: &child_relative,
            file_type: child.file_type.into(),
            owner_write_grant: child.owner_write_grant,
        };
        if !remove_entry_capped(context, &held, victim, skipped, Reach::Nested, boundary_dev)? {
            all_children_removed = false;
        }
    }

    Ok(Some(all_children_removed))
}

/// Empties a directory obstacle under the `--max-delete` cap so the caller's
/// make-room `rmdir` can proceed, returning `false` when the cap left a child
/// standing.
///
/// The children are ordinary capped deletions - `delete_dir_contents()` strips
/// `DEL_MAKE_ROOM` before it recurses (`delete.c:186`) - so they are logged,
/// counted against the run-wide limit, and every one the cap refuses joins the
/// run's `skipped_deletes`. The obstacle node itself stays exempt.
///
/// # Upstream Reference
///
/// - `delete.c:186` - `flags & ~(DEL_RECURSE|DEL_MAKE_ROOM|DEL_NO_UID_WRITE)`
/// - `delete.c:307-308` - the cap, with `skipped_deletes++`
pub(crate) fn clear_make_room_contents_capped(
    context: &mut CopyContext,
    destination: &Path,
    relative: &Path,
) -> Result<bool, LocalCopyError> {
    let boundary_dev = context.make_room_boundary(destination);
    let mut skipped = 0u64;
    let cleared =
        remove_children_capped(context, destination, relative, &mut skipped, boundary_dev)?
            .unwrap_or(true);
    context.record_skipped_deletes(skipped);
    Ok(cleared)
}

/// Removes the destination entry at `path`, emptying a directory first, the
/// way upstream's `delete_item()` does under `DEL_RECURSE`: each removal is
/// itemized and counted, the `--max-delete` cap is spent leaf by leaf, and a
/// refusal joins the run's `skipped_deletes`.
///
/// # Upstream Reference
///
/// - `delete.c:276-375` - `delete_item()`
/// - `generator.c:2157-2163` - the `--delete-missing-args` caller
pub(crate) fn delete_named_entry(
    context: &mut CopyContext,
    path: &Path,
    relative: &Path,
) -> Result<(), LocalCopyError> {
    let boundary_dev = context.make_room_boundary(path);
    let mut skipped = 0u64;
    remove_top_entry_capped(
        context,
        path,
        relative,
        &mut skipped,
        Reach::MissingArg,
        boundary_dev,
        None,
    )?;
    context.record_skipped_deletes(skipped);
    Ok(())
}

/// Returns `true` when the running deletion count has reached the configured
/// `--max-delete` limit. upstream: delete.c:307 `stats.deleted_files >= max_delete`.
fn cap_reached(context: &CopyContext) -> bool {
    context
        .options()
        .max_deletion_limit()
        .is_some_and(|limit| context.summary().items_deleted() >= limit)
}

/// Runs the per-entry side effects (backup, itemize log, [`LocalCopyRecord`],
/// summary counter) and issues the actual removal for one leaf. Increments the
/// global deletion count via `record_deletion` so the cap sees the update.
///
/// Kept in lockstep with [`apply_delete_side_effects`] for a single entry; the
/// recursion in [`remove_entry_capped`] supplies the per-leaf walk that
/// [`record_directory_subtree`] provides on the uncapped path.
///
/// Returns `false` when the removal failed: the failure is reported and the
/// pass goes on, so the caller leaves the parent in place.
fn delete_leaf(
    context: &mut CopyContext,
    held: &HeldDir,
    path: &Path,
    entry_relative: &Path,
    file_type: fast_io::EntryFileType,
) -> Result<bool, LocalCopyError> {
    // Before the backup, so no entry is left with neither original nor backup
    // reported.
    context.check_shutdown()?;
    let is_dir = file_type.is_dir();

    // upstream: delete.c:323 - back up an extraneous file before deletion only
    // when `backup_dir || !is_backup_file(fbuf)`.
    if !context.mode().is_dry_run()
        && !is_dir
        && let Some(name) = path.file_name()
        && context.options().should_backup_before_delete(name)
    {
        // The backup renames the entry by its path, so a link that leaves the
        // destination is refused before it. The removal below refuses by itself.
        #[cfg(windows)]
        if let Err(error) = fast_io::destination_at::resolve_entry(path)
            && fast_io::is_symlink_refusal(&error)
        {
            return Ok(step_over_delete_failure(
                context,
                false,
                entry_relative,
                &error,
            ));
        }
        // upstream: delete.c:325 - the delete pass calls `make_backup(fbuf,
        // True)`, skipping the hard-link tier since the item is unlinked
        // outright right after regardless of which strategy placed it.
        if context
            .backup_before_delete(path, Some(entry_relative), file_type)?
            .is_some()
        {
            return Ok(false);
        }
    }

    // A directory can survive its own delete when in-place suffix backups
    // (`--backup` without `--backup-dir`) renamed its contents to `name~`,
    // leaving it non-empty. Upstream `delete_dir_contents` reports this as the
    // benign `DR_NOT_EMPTY` (delete.c:261): print the notice, keep the
    // directory, do not flag an I/O error or count a deletion. The rmdir must
    // therefore run before the deletion is recorded so the `*deleting` event is
    // only emitted for a directory that is actually removed.
    if is_dir {
        if !context.mode().is_dry_run() {
            match held.remove(path, file_type) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) if is_dir_not_empty(&error) => {
                    // upstream delete.c:261 prints the transfer-relative name
                    // (`f_name`), not the absolute destination path.
                    info_log!(
                        Nonreg,
                        1,
                        "cannot delete non-empty directory: {}",
                        entry_relative.display().to_string().replace('\\', "/")
                    );
                    // upstream: delete.c:368-372 - DR_NOT_EMPTY keeps the parent.
                    return Ok(false);
                }
                Err(error) => {
                    return Ok(step_over_delete_failure(
                        context,
                        true,
                        entry_relative,
                        &error,
                    ));
                }
            }
        }
    } else if !context.mode().is_dry_run() {
        // A vanished entry is a benign no-op (upstream ENOENT path).
        if let Err(error) = held.remove(path, file_type)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Ok(step_over_delete_failure(
                context,
                false,
                entry_relative,
                &error,
            ));
        }
    }

    context
        .summary_mut()
        .record_deletion(classify_kind(file_type));
    context.record(
        LocalCopyRecord::new(
            entry_relative.to_path_buf(),
            LocalCopyAction::EntryDeleted,
            0,
            None,
            Duration::default(),
            None,
        )
        .with_directory(is_dir),
    );
    context.register_progress();
    Ok(true)
}

/// Whether an `rmdir` error means the directory was left non-empty (upstream
/// `DR_NOT_EMPTY`). ENOTEMPTY is 39 on Linux and 66 on BSD/macOS; the raw errno
/// check keeps this platform-independent without a libc dependency.
pub(super) fn is_dir_not_empty(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::DirectoryNotEmpty
        || matches!(error.raw_os_error(), Some(39 | 66))
}

/// Builds the per-directory [`DeletePlan`] used by
/// [`delete_extraneous_entries_via_emitter`]. Returns `None` when
/// `destination` does not exist (e.g. removed between traversal and
/// dispatch); the caller treats that as a no-op, matching upstream's
/// continue-on-vanished behaviour. Also `None` when a filter file that counts
/// for `destination` could not be read.
fn build_plan_for_directory<S: AsRef<OsStr>>(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    source_entries: &[S],
) -> Result<Option<DeletePlan>, LocalCopyError> {
    // upstream: generator.c:375 delete_in_dir() - the delete pass calls
    // `change_local_filter_dir(fbuf, F_DEPTH(file))` with the destination
    // directory so the receiver applies any per-dir merge rules found in the
    // directory being scanned, INHERITING an ancestor directory's rules into
    // subdirectories (exclude.c:900 keeps them in `lp->head`). Advancing the
    // persistent, depth-keyed delete-filter chain keeps ancestor frames alive
    // (rather than popping each directory's rules immediately), which is what
    // lets a parent `.rsync-filter` protect a subdirectory's entries. During a
    // `--delete-during`/`--delete-before` sweep the destination merge files are
    // not present yet, so the loaded frames are empty and protect nothing -
    // matching upstream, hence the manual's `--delete-after` recommendation.
    if let Err(error) = context.sync_delete_filter_chain(destination, relative) {
        report_unreadable_filter_file(context, error)?;
        return Ok(None);
    }

    if !context.enter_delete_dir(destination) {
        return Ok(None);
    }

    let mut keep: HashSet<OsString> = source_entries
        .iter()
        .map(|s| normalize_filename_for_compare(s.as_ref()))
        .collect();
    // upstream: flist.c:2827 send_file_list() folds EVERY source operand into
    // one flist, so delete_in_dir() (generator.c:2362-2365) can never remove an
    // entry a sibling operand supplies. oc walks each source live; the sources
    // orchestrator pre-computes the sibling contributions per destination
    // directory, and every plan builder folds them into the keep set here -
    // the one owner for that predicate.
    keep.extend(
        context
            .cross_source_keep_for(destination)
            .iter()
            .map(|name| normalize_filename_for_compare(name)),
    );

    let read_dir = match fs::read_dir(destination) {
        Ok(iter) => iter,
        Err(error) => {
            report_unlistable_dir(context, destination, &error);
            return Ok(None);
        }
    };

    let protected_partial_dir_name: Option<OsString> = context
        .partial_directory_path()
        .filter(|p| p.is_relative())
        .and_then(|p| p.file_name())
        .map(OsStr::to_os_string);

    // `None` unless `-x` is active, so the common delete pass is unaffected.
    let boundary_dev = context.delete_pass_device().map(MountBoundary::new);
    let omits_mount_points = listing_omits_mount_points(context);

    // Phase A (serial): scan the destination in readdir order and collect the
    // candidates that survive the cheap keep / partial-dir filters. The filter
    // decision (`allows_deletion`) is deferred to Phase B so it can be batched.
    // readdir order is preserved through every phase so the max-delete limit and
    // debug logging observe the exact same sequence as the original serial loop.
    let mut candidates: Vec<DeletionCandidate> = Vec::new();
    for entry in read_dir {
        context.enforce_timeout()?;
        let entry = entry
            .map_err(|error| LocalCopyError::io("read destination entry", destination, error))?;
        let name = entry.file_name();
        let normalized_name = normalize_filename_for_compare(&name);

        if omits_mount_points
            && let Ok(file_type) = entry.file_type()
            && is_unlisted_mount_point(context, boundary_dev, &entry.path(), file_type)
        {
            note_unlisted_mount_point(&relative.unwrap_or(Path::new("")).join(&name));
            continue;
        }
        if keep.contains(&normalized_name) {
            continue;
        }
        if let Some(ref protected) = protected_partial_dir_name
            && normalized_name == *protected
        {
            continue;
        }

        let name_path = PathBuf::from(name.as_os_str());
        let entry_relative = match relative {
            Some(base) => base.join(&name_path),
            None => name_path.clone(),
        };
        // upstream: generator.c:407 - a missing argument is in the file list,
        // so the pass leaves its name to the visit of the argument.
        if context.is_missing_operand(&entry_relative) {
            continue;
        }
        let file_type = entry.file_type().map_err(|error| {
            LocalCopyError::io(
                "inspect extraneous destination entry",
                destination.join(&name_path),
                error,
            )
        })?;

        // upstream: generator.c:398-403 delete_in_dir() skips a dest directory
        // flagged FLAG_MOUNT_DIR ("cannot delete mount point"). Under
        // --one-file-system a destination directory on a different device than
        // the scanned one is that mount point: exclude it from the plan so it
        // is neither unlinked nor `remove_dir_all`'d. Its parent is the
        // source-present scanned directory, which is never a deletion candidate,
        // so the parent is left in place (delete.c:206-214 parent pinning).
        let path = destination.join(&name_path);
        let mount_point =
            match is_delete_mount_point(boundary_dev, &HeldDir::default(), &path, file_type) {
                Ok(mount_point) => mount_point,
                Err(error) => {
                    // upstream: flist.c:1723-1730 - a filter that keeps the name
                    // is asked before the error is reported.
                    if context.allows_deletion(&entry_relative, false)
                        && context.allows_deletion(&entry_relative, true)
                    {
                        report_unstatable_entry(context, &path, &error);
                    }
                    continue;
                }
            };
        if mount_point {
            info_log!(
                Mount,
                1,
                "cannot delete mount point: {}",
                entry_relative.display()
            );
            continue;
        }

        let is_dir = file_type.is_dir();
        candidates.push(DeletionCandidate {
            name,
            entry_relative,
            file_type,
            is_dir,
        });
    }

    // Phase B (parallel above threshold): compute the pure `allows_deletion`
    // decision for every candidate against an immutable, Send + Sync snapshot
    // of the directory's filter chain. The closure captures ONLY the snapshot
    // (no Rc/RefCell CopyContext), so it is safe to run on rayon workers.
    // `par_iter().map().collect()` preserves index order, keeping decisions
    // aligned with the readdir-order candidates for Phase C.
    let snapshot = context.deletion_filter_snapshot();
    let allowed: Vec<bool> = if candidates.len() >= PARALLEL_DELETION_MATCH_THRESHOLD {
        candidates
            .par_iter()
            .map(|candidate| {
                snapshot.allows_deletion(candidate.entry_relative.as_path(), candidate.is_dir)
            })
            .collect()
    } else {
        candidates
            .iter()
            .map(|candidate| {
                snapshot.allows_deletion(candidate.entry_relative.as_path(), candidate.is_dir)
            })
            .collect()
    };

    // Phase C (serial): apply the decisions in readdir order. Filter-protected
    // entries log and are dropped; the rest join the plan. The final
    // `sort_by_name` fixes the wire emission order. The `--max-delete` cap is
    // NOT applied here: it is enforced at leaf granularity during execution by
    // `delete_extraneous_entries_capped` (upstream counts every removed entry,
    // not just the top-level ones), so this plan carries the full extraneous
    // set for the directory.
    let mut plan = DeletePlan::new(destination.to_path_buf());
    for (candidate, allowed) in candidates.into_iter().zip(allowed) {
        if !allowed {
            debug_log!(
                Filter,
                2,
                "filter protected {} from deletion",
                candidate.entry_relative.display()
            );
            continue;
        }

        plan.push(DeleteEntry::new(
            candidate.name,
            classify_kind(candidate.file_type),
        ));
    }
    plan.sort_by_name();
    Ok(Some(plan))
}

/// A destination entry that survived the cheap keep / partial-dir filters and
/// awaits the `allows_deletion` decision in [`build_plan_for_directory`].
///
/// Holds only `Send` data so a slice of candidates can be matched in parallel.
struct DeletionCandidate {
    name: OsString,
    entry_relative: PathBuf,
    file_type: fs::FileType,
    is_dir: bool,
}

/// Mirrors the upstream classification table used by
/// `crate::delete::extras::compute_extras`: regular files, dirs,
/// symlinks, devices, FIFOs/sockets each fall into their own
/// [`DeleteEntryKind`] bucket; anything else collapses to `File`.
fn classify_kind(file_type: impl Into<fast_io::EntryFileType>) -> DeleteEntryKind {
    let file_type = file_type.into();
    if file_type.is_symlink() {
        return DeleteEntryKind::Symlink;
    }
    if file_type.is_dir() {
        return DeleteEntryKind::Dir;
    }
    if file_type.is_file() {
        return DeleteEntryKind::File;
    }
    #[cfg(unix)]
    {
        if file_type.is_block_device() || file_type.is_char_device() {
            return DeleteEntryKind::Device;
        }
        if file_type.is_fifo() || file_type.is_socket() {
            return DeleteEntryKind::Special;
        }
    }
    DeleteEntryKind::File
}

/// Runs the per-entry side effects (backup, summary counter, itemize
/// log, [`LocalCopyRecord`]) for every entry in `plan`. Runs BEFORE the
/// emitter dispatches so dry-run output and event ordering match upstream
/// rsync byte-for-byte.
///
/// Directories recurse into their contents so per-entry counters match
/// upstream's `delete_in_dir` walk (one count per leaf, mirroring
/// `target/interop/upstream-src/rsync-3.5.3/generator.c:346-421`).
///
/// Every directory the walk lists is kept once, as a shared [`Listing`]; the
/// rows name entries by position in it and the emitter drains the same plan,
/// so no name is copied (upstream: delete.c:151-265 delete_dir_contents keeps
/// one dirlist per directory and deletes from it).
fn apply_delete_side_effects(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    plan: DeletePlan,
) -> Result<DeleteSideEffects, LocalCopyError> {
    let mut kept = Vec::new();
    let mut rows = Vec::new();
    let mut listings = Listings::default();
    let top = listings.push(plan, relative.map_or_default(Path::to_path_buf));
    let chunk = listings.plan(top);
    for (index, entry) in chunk.extras.iter().enumerate() {
        // The loop ends instead of failing, so an entry whose backup already
        // took it away still gets its row; the emitter then stops at once.
        if fast_io::signal::shutdown_requested() {
            break;
        }
        let at = EntryRef {
            listing: top,
            entry: index,
        };
        let name_path = PathBuf::from(entry.name.as_os_str());
        let path = destination.join(&name_path);
        let entry_relative = match relative {
            Some(base) => base.join(&name_path),
            None => name_path,
        };
        let is_dir = matches!(entry.kind, DeleteEntryKind::Dir);

        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(LocalCopyError::io(
                    "inspect extraneous destination entry",
                    path.clone(),
                    error,
                ));
            }
        };
        let file_type = metadata.file_type();
        // upstream: generator.c:409-410 - a top-level entry we own but cannot
        // write gets u+w (DEL_NO_UID_WRITE) before delete_item() empties,
        // backs up or removes it.
        grant_owner_write_before_delete(
            context,
            &HeldDir::default(),
            &path,
            &entry_relative,
            owner_write_grant(&metadata, context.options().am_root_nonzero()),
        );

        if is_dir {
            // Reusable buffers for recursive subtree traversal - avoids
            // per-entry Path::join allocations inside the recursion.
            let mut subtree_path = path.clone();
            let mut subtree_relative = entry_relative.clone();
            let mark = listings.len();
            let complete = match collect_directory_subtree(
                context,
                &mut subtree_path,
                &mut subtree_relative,
                &mut rows,
                &mut listings,
            ) {
                Err(error) if matches!(error.kind(), LocalCopyErrorKind::Interrupted) => break,
                other => other?,
            };
            if !complete {
                listings.withhold_from(mark);
                rows.push(DeletionRow::NotEmpty(at));
                kept.push(entry_relative);
                continue;
            }
        }

        // upstream: delete.c:323 - back up an extraneous file before deletion
        // only when `backup_dir || !is_backup_file(fbuf)`. A name that already
        // ends in the backup suffix is unlinked directly (no re-backup to
        // `<name><suffix><suffix>`); the emitter below performs that unlink.
        if !context.mode().is_dry_run()
            && context
                .options()
                .should_backup_before_delete(entry.name.as_os_str())
        {
            // upstream: delete.c:325 - prefer_rename=True; the item is
            // unlinked outright right after, so skip the hard-link tier.
            if context
                .backup_before_delete(&path, Some(entry_relative.as_path()), file_type)?
                .is_some()
            {
                kept.push(entry_relative);
                continue;
            }
        }
        rows.push(DeletionRow::Deleted {
            entry: at,
            kind: classify_kind(file_type),
        });
    }
    Ok(DeleteSideEffects {
        kept,
        rows,
        listings,
    })
}

/// What [`apply_delete_side_effects`] hands to the emitter dispatch.
struct DeleteSideEffects {
    /// Directories a failed listing keeps, transfer-relative.
    kept: Vec<PathBuf>,
    /// Held-back output rows in upstream walk order.
    rows: Vec<DeletionRow>,
    /// The chunk's own plan first, then one per listed doomed directory.
    listings: Listings,
}

/// One directory's entries, shared between the rows that name them and the
/// emitter that removes them.
struct Listing {
    plan: Arc<DeletePlan>,
    /// Transfer-relative name of `plan.directory`.
    relative: PathBuf,
    /// Whether the emitter removes from this listing. A listing under a
    /// directory a failed listing keeps is read only for its rows.
    publish: bool,
}

/// The listings of one chunk, in the order the walk made them.
#[derive(Default)]
struct Listings(Vec<Listing>);

impl Listings {
    fn push(&mut self, plan: DeletePlan, relative: PathBuf) -> usize {
        self.0.push(Listing {
            plan: Arc::new(plan),
            relative,
            publish: true,
        });
        self.0.len() - 1
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn plan(&self, listing: usize) -> Arc<DeletePlan> {
        Arc::clone(&self.0[listing].plan)
    }

    /// Keeps every listing from `mark` on away from the emitter.
    fn withhold_from(&mut self, mark: usize) {
        for listing in &mut self.0[mark..] {
            listing.publish = false;
        }
    }

    /// Transfer-relative name of `entry`, built when its row is printed.
    fn name(&self, entry: EntryRef) -> PathBuf {
        let listing = &self.0[entry.listing];
        listing
            .relative
            .join(&listing.plan.extras[entry.entry].name)
    }

    /// Hands each publishable listing to the emitter by reference. The
    /// chunk's own plan leaves out the entries `kept` names; only that
    /// failure path copies names.
    fn publish(&self, map: &DeletePlanMap, kept: impl Fn(&DeleteEntry) -> bool) {
        for (index, listing) in self.0.iter().enumerate() {
            if !listing.publish {
                continue;
            }
            let plan = &listing.plan;
            if index == 0 && plan.extras.iter().any(&kept) {
                let extras = plan.extras.iter().filter(|e| !kept(e)).cloned().collect();
                map.insert(DeletePlan::from_extras(plan.directory.clone(), extras));
            } else {
                map.insert(Arc::clone(plan));
            }
        }
    }
}

/// Position of one entry: its listing, then its index in that plan.
#[derive(Clone, Copy)]
struct EntryRef {
    listing: usize,
    entry: usize,
}

/// One line of the delete pass, held back until the removals it describes
/// are done so rows and notices keep upstream's depth-first walk order.
#[derive(Clone, Copy)]
enum DeletionRow {
    /// `deleting <name>`, printed only if the removal of the entry succeeded.
    Deleted {
        entry: EntryRef,
        kind: DeleteEntryKind,
    },
    /// `cannot delete non-empty directory: <name>` (upstream: delete.c:260-262).
    NotEmpty(EntryRef),
}

/// Records each held-back deletion whose removal did not fail, in walk order.
///
/// upstream: delete.c:delete_item() logs `deleting <name>` and bumps the
/// deletion stats only after do_unlink()/do_rmdir() succeeds; a failed removal
/// prints its error instead.
fn commit_deletion_rows(
    context: &mut CopyContext,
    listings: &Listings,
    rows: Vec<DeletionRow>,
    failed: &[PathBuf],
) {
    for row in rows {
        let (entry, kind) = match row {
            DeletionRow::NotEmpty(entry) => {
                report_non_empty_dir(&listings.name(entry));
                continue;
            }
            DeletionRow::Deleted { entry, kind } => (entry, kind),
        };
        let relative = listings.name(entry);
        if failed.contains(&relative) {
            continue;
        }
        context.summary_mut().record_deletion(kind);
        context.record(
            LocalCopyRecord::new(
                relative,
                LocalCopyAction::EntryDeleted,
                0,
                None,
                Duration::default(),
                None,
            )
            .with_directory(kind == DeleteEntryKind::Dir),
        );
        context.register_progress();
    }
}

/// Recurses through `dir_path`'s contents, emitting per-leaf records and
/// summary counters before the emitter wipes the directory via
/// `remove_dir_all`. Matches upstream's per-entry counting in
/// `delete_in_dir`.
///
/// Uses `PathBuf::push`/`pop` on reusable buffers to avoid per-entry
/// allocations from `Path::join` in the recursive traversal.
///
/// Returns `false` when a directory in the subtree could not be listed. Such
/// a directory and its ancestors keep their unlisted contents, so they are
/// reported as non-empty instead of deleted (upstream: delete.c:260-262).
pub(crate) fn record_directory_subtree(
    context: &mut CopyContext,
    path_buf: &mut PathBuf,
    relative_buf: &mut PathBuf,
) -> Result<bool, LocalCopyError> {
    let mut rows = Vec::new();
    let mut listings = Listings::default();
    let listed =
        collect_directory_subtree(context, path_buf, relative_buf, &mut rows, &mut listings)?;
    commit_deletion_rows(context, &listings, rows, &[]);
    Ok(listed)
}

/// Walks `dir_path`'s contents in upstream `delete_in_dir` order, appending a
/// held-back row per entry to `rows`; see [`record_directory_subtree`].
///
/// Each listed directory becomes one [`Listing`] the rows point into, so the
/// emitter removes the subtree from this one listing instead of listing it
/// again (upstream: delete.c:151-265 delete_dir_contents lists a directory once
/// and deletes from that list).
fn collect_directory_subtree(
    context: &mut CopyContext,
    path_buf: &mut PathBuf,
    relative_buf: &mut PathBuf,
    rows: &mut Vec<DeletionRow>,
    listings: &mut Listings,
) -> Result<bool, LocalCopyError> {
    let read_dir = match fs::read_dir(path_buf.as_path()) {
        Ok(iter) => iter,
        Err(error) => {
            let reported = report_unlistable_dir(context, path_buf, &error);
            return Ok(!reported || !failed_listing_keeps_dir(context));
        }
    };
    // Read the children straight into the plan's entries, then order them the
    // way upstream `delete_in_dir` walks a directory (reverse of
    // `get_dirlist`'s sorted order), so the emitted `*deleting` lines match
    // upstream byte-for-byte.
    //
    // upstream: delete.c:229-230 - a child we own but cannot write gets u+w
    // before it is entered or removed, through the directory
    // delete_dir_contents() holds. The grant adds no read or search
    // permission, so making it while listing leaves the same tree as making it
    // just before each removal, and it also reaches a child whose own listing
    // later fails.
    let mut extras: Vec<DeleteEntry> = Vec::new();
    let mut held: Option<HeldDir> = None;
    let mut listed = stat_children(context, path_buf, read_dir, |context, child| {
        if child.owner_write_grant.is_some() && !context.mode().is_dry_run() {
            let held = held.get_or_insert_with(|| HeldDir::open(path_buf));
            grant_owner_write_before_delete(
                context,
                held,
                &path_buf.join(&child.name),
                &relative_buf.join(&child.name),
                child.owner_write_grant,
            );
        }
        extras.push(DeleteEntry::new(child.name, classify_kind(child.file_type)));
    })? || !failed_listing_keeps_dir(context);
    let is_dir = |entry: &DeleteEntry| entry.kind == DeleteEntryKind::Dir;
    extras.sort_unstable_by(|a, b| {
        cmp_child_delete_order((&a.name, is_dir(a)), (&b.name, is_dir(b)))
    });
    extras.reverse();
    let listing = listings.push(
        DeletePlan::from_extras(path_buf.clone(), extras),
        relative_buf.clone(),
    );
    let plan = listings.plan(listing);

    for (index, entry) in plan.extras.iter().enumerate() {
        let at = EntryRef {
            listing,
            entry: index,
        };
        path_buf.push(&entry.name);
        relative_buf.push(&entry.name);
        if is_dir(entry)
            && !collect_directory_subtree(context, path_buf, relative_buf, rows, listings)?
        {
            rows.push(DeletionRow::NotEmpty(at));
            listed = false;
        } else {
            rows.push(DeletionRow::Deleted {
                entry: at,
                kind: entry.kind,
            });
        }
        relative_buf.pop();
        path_buf.pop();
    }
    Ok(listed)
}

/// Removes the source entry after a successful copy when `--remove-source-files`
/// is active, applying upstream's `successful_send` safety guards first.
///
/// Mirrors upstream `successful_send()` (sender.c:410). Before unlinking the
/// source the guards run in order:
///
/// 1. **Re-stat** the source (`do_lstat`). A vanished source (`ENOENT`) is the
///    benign "already removed" no-op; any other stat failure is a soft
///    `RERR_PARTIAL` (exit 23) error that leaves the source in place.
/// 2. **Destination inode** (Unix): refuse to remove the source when it is the
///    very inode just written to the destination (a local same-file transfer),
///    which would otherwise delete the freshly written destination.
/// 3. **Changed file**: refuse to remove a source whose size or modification
///    time changed since it was copied (`recorded`), so a file the user
///    modified mid-transfer is never removed.
/// 4. **Other file** (Unix): refuse to remove a file that is not the one that
///    was copied, by device and inode. rsync 3.5.2 has no such guard.
///
/// Directories are never removed (upstream only removes files). A guard refusal
/// or an unlink failure records a soft error so the run finishes `RERR_PARTIAL`
/// (exit 23) without aborting, mirroring upstream's `FERROR_XFER` ->
/// `got_xfer_error`. No-ops in dry-run mode.
///
/// # Upstream Reference
///
/// - `sender.c:410` `successful_send()`
/// - `log.c:607` / `main.c:1904` `got_xfer_error` -> `RERR_PARTIAL`
pub(crate) fn remove_source_entry_if_requested(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    recorded: &fs::Metadata,
    record_path: Option<&Path>,
    file_type: fs::FileType,
) -> Result<(), LocalCopyError> {
    let start = context.start_dir();
    remove_opened_source_if_requested(
        context,
        source,
        destination,
        recorded,
        None,
        &start,
        record_path,
        file_type,
    )
}

/// As [`remove_source_entry_if_requested`], for an entry whose data was read
/// from the file `opened`; with `None` the listed file is the one compared.
/// `start` is where the names of the entry's operand start.
#[allow(clippy::too_many_arguments)]
pub(crate) fn remove_opened_source_if_requested(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    recorded: &fs::Metadata,
    opened: Option<fast_io::InodeId>,
    start: &StartDir,
    record_path: Option<&Path>,
    file_type: fs::FileType,
) -> Result<(), LocalCopyError> {
    if !context.remove_source_files_enabled() || context.mode().is_dry_run() {
        return Ok(());
    }
    context.check_shutdown()?;

    // Unlike upstream: receiver.c:1504 sends MSG_SUCCESS for a file whose final
    // ftruncate failed, and the sender removes the only good copy. The failure
    // was reported when it happened.
    if context.is_undelivered(destination) {
        return Ok(());
    }

    let target = match RemovalTarget::resolve(context, source, start) {
        Ok(target) => target,
        // upstream: sender.c:427-428, flist.c:710-718 - a start directory that
        // cannot be entered is reported whatever the error, ENOENT too, and the
        // file is left alone.
        Err(RemovalParentError::ChangeDir(dir, error)) => {
            let dir = crate::local_copy::change_dir_diagnostic_name(&dir);
            logging::escape::eprint_terminal_fmt(format_args!(
                "rsync: [sender] change_dir \"{}\" failed: {}",
                dir.display(),
                crate::local_copy::upstream_io_error(&error),
            ));
            context.record_sender_remove_error();
            return Ok(());
        }
        Err(RemovalParentError::Resolve(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        // upstream: sender.c:436-440,473-474 - a parent that cannot be resolved
        // is reported and nothing is removed.
        Err(RemovalParentError::Resolve(error)) => {
            logging::escape::eprint_terminal_fmt(format_args!(
                "rsync: [sender] sender failed to secure-open-parent {}: {}",
                context.listed_name(source, start, record_path).display(),
                crate::local_copy::upstream_io_error(&error),
            ));
            context.record_sender_remove_error();
            return Ok(());
        }
    };

    // upstream: sender.c:441-443 - re-stat the source before removing it,
    // through the link under --copy-links.
    let follow = context.sender_options().copy_links_enabled();
    let current = match target.stat(follow) {
        Ok(metadata) => metadata,
        // upstream: sender.c:472-473 - ENOENT is the benign "already removed" case.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        // upstream: sender.c:444-445,190-191 - any other re-lstat failure is an
        // FERROR_XFER: leave the source in place and finish RERR_PARTIAL (23).
        Err(error) => {
            logging::escape::eprint_terminal_fmt(format_args!(
                "rsync: [sender] sender failed to re-lstat {}: {}",
                context.listed_name(source, start, record_path).display(),
                crate::local_copy::upstream_io_error(&error),
            ));
            context.record_sender_remove_error();
            return Ok(());
        }
    };

    // upstream: sender.c:159 - directories are never removed. Prefer the
    // freshly-stat'd type; fall back to the copy-time type only if it is a dir.
    let _ = file_type;
    if current.file_type().is_dir() {
        return Ok(());
    }

    // upstream: sender.c:448-455 - refuse removal when the source is the very
    // inode just written to the destination (local_server num_dev_ino_buf).
    #[cfg(unix)]
    {
        if let Ok(destination_meta) = fs::symlink_metadata(destination)
            && is_destination_inode(&current, &destination_meta)
        {
            logging::escape::eprint_terminal_fmt(format_args!(
                "ERROR: Skipping sender remove of destination file: {}",
                context.listed_name(source, start, record_path).display()
            ));
            context.record_sender_remove_error();
            return Ok(());
        }
    }
    #[cfg(not(unix))]
    let _ = destination;

    // upstream: sender.c:457-466 - refuse to remove a source that changed size
    // or modification time since it was copied.
    if source_identity_changed(recorded, &current) {
        logging::escape::eprint_terminal_fmt(format_args!(
            "ERROR: Skipping sender remove for changed file: {}",
            context.listed_name(source, start, record_path).display()
        ));
        context.record_sender_remove_error();
        return Ok(());
    }

    // Unlike upstream: a file of the same size and time that took the name
    // since was never copied. Off Unix a file has no identity to compare.
    #[cfg(not(unix))]
    let _ = opened;
    #[cfg(unix)]
    if !target.is_still(
        opened.or_else(|| fast_io::InodeId::of(recorded)),
        &current,
        fast_io::is_fuse,
    ) {
        logging::escape::eprint_terminal_fmt(format_args!(
            "ERROR: Skipping sender remove for changed file: {}",
            context.listed_name(source, start, record_path).display()
        ));
        context.record_sender_remove_error();
        return Ok(());
    }

    // upstream: sender.c:468 - do_unlink(fname) once every guard passed.
    match target.unlink() {
        Ok(()) => {
            info_log!(Remove, 1, "removing source {}", source.display());
            context.summary_mut().record_source_removed();
            if let Some(path) = record_path {
                context.record(LocalCopyRecord::new(
                    path.to_path_buf(),
                    LocalCopyAction::SourceRemoved,
                    0,
                    None,
                    Duration::default(),
                    None,
                ));
            }
            context.register_progress();
            Ok(())
        }
        // upstream: sender.c:471-472 - ENOENT after the guards is still benign.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        // upstream: sender.c:469,190-191 - a failed unlink is an FERROR_XFER:
        // record the soft error so the run finishes RERR_PARTIAL (23).
        Err(error) => {
            logging::escape::eprint_terminal_fmt(format_args!(
                "rsync: [sender] sender failed to remove {}: {}",
                context.listed_name(source, start, record_path).display(),
                crate::local_copy::upstream_io_error(&error),
            ));
            context.record_sender_remove_error();
            Ok(())
        }
    }
}

/// The source entry a removal acts on: its parent directory and leaf name, so
/// the entry checked is the entry removed.
#[cfg(unix)]
struct RemovalTarget {
    parent: std::os::fd::OwnedFd,
    leaf: OsString,
}

#[cfg(unix)]
impl RemovalTarget {
    fn resolve(
        context: &mut CopyContext,
        source: &Path,
        start: &StartDir,
    ) -> Result<Self, RemovalParentError> {
        let (parent, leaf) = context.source_removal_parent(source, start)?;
        Ok(Self { parent, leaf })
    }

    fn stat(&self, follow: bool) -> io::Result<fast_io::EntryMetadata> {
        use std::os::fd::AsFd;
        let dir = self.parent.as_fd();
        if follow {
            fast_io::fstatat_follow(dir, &self.leaf)
        } else {
            fast_io::fstatat_nofollow(dir, &self.leaf)
        }
        .map(fast_io::EntryMetadata::At)
    }

    /// Whether `current` is the file `copied`. On a FUSE file system, which may
    /// renumber a file, the size and time compared before are all there is.
    fn is_still(
        &self,
        copied: Option<fast_io::InodeId>,
        current: &fast_io::EntryMetadata,
        on_fuse: fn(std::os::fd::BorrowedFd<'_>) -> bool,
    ) -> bool {
        use std::os::fd::AsFd;
        copied
            .zip(fast_io::InodeId::of_entry(current))
            .is_some_and(|(copied, now)| copied.is_still(now, || on_fuse(self.parent.as_fd())))
    }

    fn unlink(&self) -> io::Result<()> {
        use std::os::fd::AsFd;
        fast_io::unlinkat(self.parent.as_fd(), &self.leaf, fast_io::UnlinkFlags::File)
    }
}

/// Windows has no `*at` family, so the entry is named by path.
#[cfg(not(unix))]
struct RemovalTarget(PathBuf);

#[cfg(not(unix))]
impl RemovalTarget {
    #[allow(clippy::unnecessary_wraps)]
    fn resolve(
        _context: &mut CopyContext,
        source: &Path,
        _start: &StartDir,
    ) -> Result<Self, RemovalParentError> {
        Ok(Self(source.to_path_buf()))
    }

    fn stat(&self, follow: bool) -> io::Result<fast_io::EntryMetadata> {
        if follow {
            fs::metadata(&self.0)
        } else {
            fs::symlink_metadata(&self.0)
        }
        .map(Into::into)
    }

    fn unlink(&self) -> io::Result<()> {
        fs::remove_file(&self.0)
    }
}

/// Returns true when a freshly re-stat'd source no longer matches the identity
/// recorded when it was copied, mirroring the changed-file guard in upstream
/// `successful_send`: size, whole-second mtime, and sub-second mtime compared
/// only when the recorded timestamp carried nanoseconds (upstream gates the
/// nsec compare on `NSEC_BUMP`, i.e. a transmitted `FLAG_MOD_NSEC`).
///
/// upstream: sender.c:457-466
#[cfg(unix)]
fn source_identity_changed(recorded: &fs::Metadata, current: &fast_io::EntryMetadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    recorded.len() != current.len()
        || recorded.mtime() != current.mtime()
        || (recorded.mtime_nsec() != 0 && recorded.mtime_nsec() != current.mtime_nsec())
}

/// Returns true when the re-stat'd source shares the destination's device and
/// inode - i.e. the source *is* the file just written to the destination, so
/// removing it would delete the destination.
///
/// upstream: sender.c:449-454 `(int64)st.st_dev == IVAL64(num_dev_ino_buf, 4)`
#[cfg(unix)]
fn is_destination_inode(source: &fast_io::EntryMetadata, destination: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    source.dev() == destination.dev() && source.ino() == destination.ino()
}

/// Non-Unix changed-file guard: compares size and the full-precision
/// modification time. `recorded` and `current` are both the untouched source at
/// different instants, so an equality compare never spuriously fires.
///
/// upstream: sender.c:457-466
#[cfg(not(unix))]
fn source_identity_changed(recorded: &fs::Metadata, current: &fast_io::EntryMetadata) -> bool {
    if recorded.len() != current.len() {
        return true;
    }
    match (recorded.modified(), current.modified()) {
        (Ok(recorded_mtime), Ok(current_mtime)) => recorded_mtime != current_mtime,
        _ => false,
    }
}

#[cfg(all(test, unix))]
mod sender_remove_guard_tests {
    use super::{RemovalTarget, is_destination_inode, source_identity_changed};
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;
    use std::fs;

    #[test]
    fn unchanged_source_is_removable() {
        // Data safety: a source that still matches its copy-time identity is the
        // one we transferred, so upstream successful_send unlinks it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        fs::write(&path, b"data").expect("write");
        let recorded = fs::symlink_metadata(&path).expect("stat");
        let current = fs::symlink_metadata(&path).expect("stat");
        assert!(!source_identity_changed(&recorded, &current.into()));
    }

    #[test]
    fn grown_source_is_not_removed() {
        // Data safety: the file grew after it was copied; removing it now would
        // destroy bytes we never sent (sender.c:457 st_size compare).
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        fs::write(&path, b"data").expect("write");
        let recorded = fs::symlink_metadata(&path).expect("stat");
        fs::write(&path, b"data-and-more").expect("grow");
        let current = fs::symlink_metadata(&path).expect("stat");
        assert!(source_identity_changed(&recorded, &current.into()));
    }

    #[test]
    fn retouched_source_is_not_removed() {
        // Data safety: same size but a newer mtime means the file was rewritten
        // in place; upstream refuses the remove (sender.c:457 st_mtime compare).
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("f");
        fs::write(&path, b"data").expect("write");
        set_file_mtime(&path, FileTime::from_unix_time(1_600_000_000, 0)).expect("set mtime");
        let recorded = fs::symlink_metadata(&path).expect("stat");
        set_file_mtime(&path, FileTime::from_unix_time(1_700_000_000, 0)).expect("set mtime");
        let current = fs::symlink_metadata(&path).expect("stat");
        assert!(source_identity_changed(&recorded, &current.into()));
    }

    /// A FUSE file system may renumber a file while it exists, so other numbers
    /// refuse the removal everywhere else, and always on another device.
    #[test]
    fn renumbered_source_is_removable_only_on_fuse() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("f"), b"data").expect("write");
        let target = RemovalTarget {
            parent: fs::File::open(dir.path()).expect("open").into(),
            leaf: "f".into(),
        };
        let current = target.stat(false).expect("stat");
        let now = fast_io::InodeId::of_entry(&current).expect("identity");
        let renumbered = fast_io::InodeId {
            ino: now.ino ^ 1,
            ..now
        };
        let elsewhere = fast_io::InodeId {
            dev: now.dev ^ 1,
            ..now
        };

        assert!(target.is_still(Some(now), &current, |_| false));
        assert!(target.is_still(Some(renumbered), &current, |_| true));
        assert!(!target.is_still(Some(renumbered), &current, |_| false));
        assert!(!target.is_still(Some(elsewhere), &current, |_| true));
        assert!(!target.is_still(None, &current, |_| true));
    }

    #[test]
    fn hardlinked_source_and_destination_share_inode() {
        // Data safety: when the destination is a hard link to the source they
        // share dev/ino, so upstream refuses the sender remove that would
        // otherwise delete the destination (sender.c:448-455).
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("src");
        let destination = dir.path().join("dst");
        fs::write(&source, b"data").expect("write");
        fs::hard_link(&source, &destination).expect("hardlink");
        let source_meta = fs::symlink_metadata(&source).expect("stat src");
        let dest_meta = fs::symlink_metadata(&destination).expect("stat dst");
        assert!(is_destination_inode(&source_meta.into(), &dest_meta));
    }

    #[test]
    fn distinct_files_do_not_share_inode() {
        // A normal transfer writes a separate destination inode, so the guard
        // must not fire and the source removal proceeds.
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("src");
        let destination = dir.path().join("dst");
        fs::write(&source, b"data").expect("write src");
        fs::write(&destination, b"data").expect("write dst");
        let source_meta = fs::symlink_metadata(&source).expect("stat src");
        let dest_meta = fs::symlink_metadata(&destination).expect("stat dst");
        assert!(!is_destination_inode(&source_meta.into(), &dest_meta));
    }
}

#[cfg(all(test, unix))]
mod mount_boundary_tests {
    use super::*;
    use crate::local_copy::overrides::with_device_id_override;

    /// Mount-point data-loss protection: under `--one-file-system` the delete
    /// pass must never remove a destination directory on a different filesystem
    /// than the transfer root. Deleting one would recurse across the mount
    /// boundary and destroy a mounted filesystem absent from the source - the
    /// exact `rsync -ax --delete src/ dst/` data loss upstream guards against
    /// ("cannot delete mount point").
    ///
    /// The boundary decision is a pure `st_dev` comparison, so it is verified
    /// here with synthetic device ids: an entry on the transfer-root device is
    /// an ordinary deletion candidate; an entry on any other device is a mount
    /// point that must be preserved.
    ///
    /// upstream: flist.c:1778 (`st.st_dev != filesystem_dev` -> FLAG_MOUNT_DIR),
    /// generator.c:398 (delete_in_dir skips it).
    #[test]
    fn mount_boundary_predicate_distinguishes_devices() {
        const ROOT_DEV: u64 = 0x10;
        assert!(
            !crosses_mount_boundary(MountBoundary::new(ROOT_DEV), ROOT_DEV),
            "an entry on the transfer-root device must remain deletable",
        );
        assert!(
            crosses_mount_boundary(MountBoundary::new(ROOT_DEV), 0x20),
            "an entry on a foreign device is a mount point and must be preserved",
        );
        assert!(
            crosses_mount_boundary(MountBoundary::new(ROOT_DEV), 0),
            "device 0 still differs from the boundary and must be preserved",
        );
    }

    /// The mount check looks only at entries listed as directories. One that
    /// was listed as a file and is a directory at its removal was not checked,
    /// so it is not entered.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_was_listed_as_a_file_is_not_emptied() {
        use crate::local_copy::{LocalCopyExecution, LocalCopyOptions};

        for (kind, emptied) in [(DeleteEntryKind::File, false), (DeleteEntryKind::Dir, true)] {
            let temp = tempfile::tempdir().expect("tempdir");
            let entry = temp.path().join("x");
            fs::create_dir(&entry).expect("directory");
            fs::write(entry.join("inside"), "keep").expect("file");
            let mut context = CopyContext::new(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default(),
                None,
                temp.path().to_path_buf(),
            );
            remove_top_entry_capped(
                &mut context,
                &entry,
                Path::new("x"),
                &mut 0,
                Reach::TopLevel,
                None,
                Some(kind),
            )
            .expect("a refusal is reported, not raised");
            assert_eq!(!entry.join("inside").exists(), emptied, "{kind:?}");
        }
    }

    /// Nothing is known about an entry whose `lstat` fails, so the check must
    /// not answer "not a mount point", which would let the entry be deleted.
    #[test]
    fn an_entry_that_cannot_be_looked_up_is_not_cleared_for_deletion() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir_type = fs::symlink_metadata(temp.path()).expect("stat").file_type();
        let missing = temp.path().join("missing");
        let answer = is_delete_mount_point(
            Some(MountBoundary::new(1)),
            &HeldDir::default(),
            &missing,
            dir_type,
        );
        assert_eq!(
            answer.expect_err("no answer").kind(),
            io::ErrorKind::NotFound
        );
    }

    /// The planner-level decision function `is_delete_mount_point` - the exact
    /// gate `build_plan_for_directory` and `remove_entry_capped` consult -
    /// exercised with injected device ids via `with_device_id_override` so no
    /// real mount is needed. A foreign-device directory is a mount point (kept);
    /// a same-device directory is an ordinary extraneous entry (deletable); a
    /// non-directory is never a mount point even on a foreign device; and with
    /// no boundary (`-x` off) nothing is treated as a mount point.
    #[test]
    fn is_delete_mount_point_excludes_only_foreign_device_dirs() {
        const ROOT_DEV: u64 = 0x1;
        const FOREIGN_DEV: u64 = 0x2;

        let tmp = tempfile::tempdir().expect("tempdir");
        let same_dir = tmp.path().join("same_dir");
        let mnt_dir = tmp.path().join("mnt");
        let foreign_file = tmp.path().join("file");
        fs::create_dir(&same_dir).expect("same_dir");
        fs::create_dir(&mnt_dir).expect("mnt_dir");
        fs::write(&foreign_file, b"x").expect("file");

        // Report `mnt` and `file` on a foreign device, everything else on root.
        with_device_id_override(
            |path, _meta| {
                let foreign = path.file_name().is_some_and(|n| n == "mnt" || n == "file");
                Some(if foreign { FOREIGN_DEV } else { ROOT_DEV })
            },
            || {
                let same_ft = fs::symlink_metadata(&same_dir).unwrap().file_type();
                let mnt_ft = fs::symlink_metadata(&mnt_dir).unwrap().file_type();
                let file_ft = fs::symlink_metadata(&foreign_file).unwrap().file_type();

                // `-x` off (no boundary): never a mount point, deletion proceeds.
                assert!(
                    !is_delete_mount_point(None, &HeldDir::default(), &mnt_dir, mnt_ft)
                        .expect("stat"),
                    "with no boundary nothing is a mount point",
                );
                // Foreign-device directory: a mount point, preserved.
                assert!(
                    is_delete_mount_point(
                        Some(MountBoundary::new(ROOT_DEV)),
                        &HeldDir::default(),
                        &mnt_dir,
                        mnt_ft
                    )
                    .expect("stat"),
                    "a foreign-device directory must be treated as a mount point",
                );
                // Same-device directory: ordinary extraneous entry, deletable.
                assert!(
                    !is_delete_mount_point(
                        Some(MountBoundary::new(ROOT_DEV)),
                        &HeldDir::default(),
                        &same_dir,
                        same_ft
                    )
                    .expect("stat"),
                    "a same-device directory must remain deletable",
                );
                // A non-directory on a foreign device is not a mount point:
                // upstream restricts FLAG_MOUNT_DIR to S_ISDIR (flist.c:1788).
                assert!(
                    !is_delete_mount_point(
                        Some(MountBoundary::new(ROOT_DEV)),
                        &HeldDir::default(),
                        &foreign_file,
                        file_ft
                    )
                    .expect("stat"),
                    "only directories can be mount points",
                );
            },
        );
    }
}

#[cfg(test)]
mod pinned_victim_tests {
    use super::*;

    /// One listing per name, keyed on its parent, so each row resolves back
    /// to the name it was built from.
    fn rows(root: &Path, names: &[&str]) -> (Listings, Vec<DeletionRow>) {
        let mut listings = Listings::default();
        let rows = names
            .iter()
            .map(|name| {
                let name = Path::new(name);
                let parent = name.parent().unwrap_or(Path::new(""));
                let leaf = name.file_name().expect("leaf").to_os_string();
                let file_type = fs::symlink_metadata(root.join(name))
                    .expect("stat")
                    .file_type();
                let extras = vec![DeleteEntry::new(leaf, classify_kind(file_type))];
                let listing = listings.push(
                    DeletePlan::from_extras(root.join(parent), extras),
                    parent.to_path_buf(),
                );
                DeletionRow::Deleted {
                    entry: EntryRef { listing, entry: 0 },
                    kind: classify_kind(file_type),
                }
            })
            .collect();
        (listings, rows)
    }

    #[test]
    fn destination_path_inverts_transfer_name() {
        let destination = Path::new("/dst/sub");
        for relative in [None, Some(Path::new("sub"))] {
            let on_disk = destination.join("x/y");
            let name = transfer_name(destination, relative, &on_disk);
            assert_eq!(destination_path(destination, relative, &name), on_disk);
        }
    }

    /// The wholesale removal of a kept directory stops at whichever child it
    /// cannot open first, so a sibling that sorts after it in readdir order
    /// survived while its `deleting` row printed. Each victim must go on its
    /// own (upstream: delete.c:201-265 delete_dir_contents()).
    #[test]
    fn a_kept_directory_loses_each_recorded_victim() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("x/locked")).expect("mkdir");
        fs::write(root.join("x/locked/f"), "d").expect("write");
        fs::write(root.join("x/sib"), "y").expect("write");
        fs::create_dir(root.join("x/empty")).expect("mkdir");
        let (listings, mut rows) = rows(root, &["x/locked", "x/sib", "x/empty"]);
        if let DeletionRow::Deleted { entry, .. } = rows[0] {
            rows[0] = DeletionRow::NotEmpty(entry);
        }

        let failures = remove_pinned_victims(
            &RealDeleteFs::default(),
            root,
            None,
            &[PathBuf::from("x")],
            &listings,
            &mut rows,
        );

        assert!(failures.is_empty(), "{failures:?}");
        assert!(!root.join("x/sib").exists());
        assert!(!root.join("x/empty").exists());
        assert!(root.join("x/locked/f").exists());
    }

    /// Rows outside a kept directory belong to the emitter and stay untouched.
    #[test]
    fn victims_outside_a_kept_directory_are_left_to_the_emitter() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        fs::create_dir(root.join("x")).expect("mkdir");
        fs::write(root.join("other"), "o").expect("write");
        let (listings, mut rows) = rows(root, &["other"]);

        let failures = remove_pinned_victims(
            &RealDeleteFs::default(),
            root,
            None,
            &[PathBuf::from("x")],
            &listings,
            &mut rows,
        );

        assert!(failures.is_empty());
        assert!(root.join("other").exists());
    }

    /// A subdirectory that still holds an entry is named non-empty in its own
    /// place in the walk (upstream: delete.c:369-372).
    #[test]
    fn a_subdirectory_left_non_empty_becomes_a_not_empty_row() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        fs::create_dir_all(root.join("x/sub")).expect("mkdir");
        fs::write(root.join("x/sub/stays"), "s").expect("write");
        let (listings, mut rows) = rows(root, &["x/sub"]);

        let failures = remove_pinned_victims(
            &RealDeleteFs::default(),
            root,
            None,
            &[PathBuf::from("x")],
            &listings,
            &mut rows,
        );

        assert!(failures.is_empty(), "{failures:?}");
        assert!(
            matches!(rows[0], DeletionRow::NotEmpty(at) if listings.name(at) == Path::new("x/sub"))
        );
    }
}

#[cfg(all(test, unix))]
mod held_dir_tests {
    use super::*;

    fn file_type(path: &Path) -> fs::FileType {
        fs::symlink_metadata(path).expect("stat").file_type()
    }

    /// The point of holding the directory: a child goes through it without
    /// walking the path again (upstream: delete.c:190-200 + del_unlink).
    #[test]
    fn children_go_through_the_held_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("doomed");
        fs::create_dir_all(dir.join("sub")).expect("mkdir");
        fs::write(dir.join("f"), "x").expect("write");
        let held = HeldDir::open(&dir);
        assert!(held.fd.is_some(), "an in-tree directory is held");

        for name in ["f", "sub"] {
            let child = dir.join(name);
            held.remove(&child, file_type(&child)).expect("remove");
            assert!(!child.exists(), "{name} survived");
        }
    }

    /// upstream del_unlink (delete.c:71-77): when the held descriptor cannot
    /// remove a non-directory, the full path is tried. The held directory here
    /// is a different one, so only the path fallback can remove the file.
    #[test]
    fn a_file_the_held_directory_misses_is_removed_by_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let elsewhere = tmp.path().join("elsewhere");
        let dir = tmp.path().join("doomed");
        fs::create_dir(&elsewhere).expect("mkdir");
        fs::create_dir(&dir).expect("mkdir");
        let child = dir.join("f");
        fs::write(&child, "x").expect("write");

        HeldDir::open(&elsewhere)
            .remove(&child, file_type(&child))
            .expect("the path fallback removes it");
        assert!(!child.exists());
    }

    /// A directory gets no fallback: upstream delete.c:321 picks the held rmdir
    /// or the path one, never both.
    #[test]
    fn a_directory_the_held_directory_misses_is_not_retried_by_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let elsewhere = tmp.path().join("elsewhere");
        let child = tmp.path().join("doomed/sub");
        fs::create_dir(&elsewhere).expect("mkdir");
        fs::create_dir_all(&child).expect("mkdir");

        let error = HeldDir::open(&elsewhere)
            .remove(&child, file_type(&child))
            .expect_err("the held rmdir misses and is final");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(child.is_dir());
    }

    /// Holding nothing (dry run, empty listing, opt-out) removes by path.
    #[test]
    fn an_unheld_directory_removes_by_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let child = tmp.path().join("f");
        fs::write(&child, "x").expect("write");
        HeldDir::default()
            .remove(&child, file_type(&child))
            .expect("remove");
        assert!(!child.exists());
    }
}

#[cfg(all(test, unix))]
mod nested_plan_tests {
    use std::os::fd::BorrowedFd;

    use super::*;
    use crate::delete::{DeleteEvent, RecordingDeleteFs};
    use crate::local_copy::{LocalCopyExecution, LocalCopyOptions};

    /// Refuses its first call and raises the shutdown flag in it.
    #[derive(Debug)]
    struct RefuseThenStop;

    impl RefuseThenStop {
        fn refuse<T>() -> io::Result<T> {
            fast_io::signal::mark_shutdown();
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        }
    }

    impl DeleteFs for RefuseThenStop {
        fn unlink_file(&self, _: &Path) -> io::Result<()> {
            Self::refuse()
        }
        fn rmdir(&self, _: &Path) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_symlink(&self, _: &Path) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_device(&self, _: &Path) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_special(&self, _: &Path) -> io::Result<()> {
            Self::refuse()
        }
        fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_file_at(&self, _: BorrowedFd<'_>, _: &OsStr) -> io::Result<()> {
            Self::refuse()
        }
        fn rmdir_at(&self, _: BorrowedFd<'_>, _: &OsStr) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_symlink_at(&self, _: BorrowedFd<'_>, _: &OsStr) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_device_at(&self, _: BorrowedFd<'_>, _: &OsStr) -> io::Result<()> {
            Self::refuse()
        }
        fn unlink_special_at(&self, _: BorrowedFd<'_>, _: &OsStr) -> io::Result<()> {
            Self::refuse()
        }
        fn remove_dir_all_at(
            &self,
            _: BorrowedFd<'_>,
            _: &OsStr,
        ) -> io::Result<fast_io::UnlinkResidue> {
            Self::refuse()
        }
    }

    /// A deletion that failed before the signal counts as failed, on the
    /// sequential drain (2 entries) and on the parallel one (64); the entries
    /// the stop left in place get no row.
    ///
    /// upstream: delete.c:374-375 - delete_item() reports the failure at once.
    #[test]
    fn a_stop_keeps_the_failure_before_it() {
        for entries in [2, 64] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dst = tmp.path().to_path_buf();
            for index in 0..entries {
                fs::write(dst.join(format!("f{index:02}")), "x").expect("write");
            }
            let options = LocalCopyOptions::default().delete(true);
            let mut context =
                CopyContext::new(LocalCopyExecution::Apply, options, None, dst.clone());

            let result = delete_extraneous_entries_via_emitter(
                &mut context,
                &dst,
                None,
                &[] as &[&str],
                RefuseThenStop,
            );
            fast_io::signal::reset_shutdown_for_testing();

            let error = result.expect_err("the signal ends the pass");
            assert!(matches!(error.kind(), LocalCopyErrorKind::Interrupted));
            assert!(
                context.io_error_requires_partial_exit(),
                "{entries} entries: the failure was lost"
            );
            assert_eq!(context.summary().items_deleted(), 0);
        }
    }

    /// upstream generator.c:392-418 finishes one extraneous entry before the
    /// next, so a chunk closes after each directory while a run of files
    /// stays together.
    #[test]
    fn chunks_close_after_each_extraneous_directory() {
        let entry = |name: &str, kind| DeleteEntry::new(OsString::from(name), kind);
        let plan = DeletePlan::from_extras(
            PathBuf::from("/dst"),
            vec![
                entry("f1", DeleteEntryKind::File),
                entry("d1", DeleteEntryKind::Dir),
                entry("f2", DeleteEntryKind::File),
                entry("f3", DeleteEntryKind::Symlink),
                entry("d2", DeleteEntryKind::Dir),
                entry("f4", DeleteEntryKind::File),
            ],
        );
        let names: Vec<Vec<String>> = split_after_directories(plan)
            .into_iter()
            .map(|chunk| {
                assert_eq!(chunk.directory, PathBuf::from("/dst"));
                chunk
                    .extras
                    .into_iter()
                    .map(|e| e.name.to_string_lossy().into_owned())
                    .collect()
            })
            .collect();
        assert_eq!(
            names,
            [vec!["f1", "d1"], vec!["f2", "f3", "d2"], vec!["f4"]]
        );
    }

    /// upstream delete.c:151-265 `delete_dir_contents` lists a doomed directory
    /// once and deletes from that listing. The side-effect pass already lists
    /// it, so the emitter must drain that listing entry by entry; a single
    /// `remove_dir_all` event would mean the directory is listed a second time.
    #[test]
    fn a_doomed_directory_is_drained_from_its_first_listing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(dst.join("doomed/sub")).expect("mkdir");
        for file in ["doomed/a", "doomed/b", "doomed/sub/c"] {
            fs::write(dst.join(file), "x").expect("write");
        }

        let options = LocalCopyOptions::default().delete(true);
        let mut context = CopyContext::new(LocalCopyExecution::Apply, options, None, dst.clone());
        let recorder: &'static RecordingDeleteFs = Box::leak(Box::new(RecordingDeleteFs::new()));
        delete_extraneous_entries_via_emitter(&mut context, &dst, None, &[] as &[&str], recorder)
            .expect("delete pass");

        let event = |name: &str, kind| DeleteEvent {
            path: PathBuf::from(name),
            kind,
        };
        // Reverse listing order, recursing into a directory before its older
        // siblings (delete.c:200-241).
        assert_eq!(
            recorder.events(),
            vec![
                event("c", DeleteEntryKind::File),
                event("sub", DeleteEntryKind::Dir),
                event("b", DeleteEntryKind::File),
                event("a", DeleteEntryKind::File),
                event("doomed", DeleteEntryKind::Dir),
            ],
        );
    }
    /// upstream generator.c:409-410 and delete.c:229-230 chmod an owned
    /// directory u+w (DEL_NO_UID_WRITE) before emptying it, so a doomed tree
    /// whose directories lack the owner write bit is still removed.
    #[cfg(unix)]
    #[test]
    fn a_doomed_directory_without_owner_write_is_emptied() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        fs::create_dir_all(dst.join("doomed/sub")).expect("mkdir");
        fs::write(dst.join("doomed/f"), "x").expect("write");
        fs::write(dst.join("doomed/sub/g"), "x").expect("write");
        for dir in ["doomed/sub", "doomed"] {
            fs::set_permissions(dst.join(dir), fs::Permissions::from_mode(0o555)).expect("chmod");
        }

        let options = LocalCopyOptions::default().delete(true);
        let mut context = CopyContext::new(LocalCopyExecution::Apply, options, None, dst.clone());
        delete_extraneous_entries_via_emitter(
            &mut context,
            &dst,
            None,
            &[] as &[&str],
            RealDeleteFs::default(),
        )
        .expect("delete pass");

        assert!(!dst.join("doomed").exists(), "doomed tree left behind");
    }

    #[cfg(unix)]
    fn read_only_doomed_tree(dst: &Path) {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(dst.join("doomed/sub")).expect("mkdir");
        fs::write(dst.join("doomed/f"), "x").expect("write");
        fs::write(dst.join("doomed/sub/g"), "x").expect("write");
        for dir in ["doomed/sub", "doomed"] {
            fs::set_permissions(dst.join(dir), fs::Permissions::from_mode(0o555)).expect("chmod");
        }
    }

    /// The `--max-delete` walk grants owner write the same way
    /// (generator.c:409-410, delete.c:229-230): rsync 3.5.2 removes the whole
    /// read-only tree under a cap it does not reach.
    #[cfg(unix)]
    #[test]
    fn a_capped_pass_empties_a_doomed_directory_without_owner_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        read_only_doomed_tree(&dst);

        let options = LocalCopyOptions::default()
            .delete(true)
            .max_deletions(Some(100));
        let mut context = CopyContext::new(LocalCopyExecution::Apply, options, None, dst.clone());
        delete_extraneous_entries_via_emitter(
            &mut context,
            &dst,
            None,
            &[] as &[&str],
            RealDeleteFs::default(),
        )
        .expect("delete pass");

        assert!(!dst.join("doomed").exists(), "doomed tree left behind");
    }

    /// A dry run never chmods (syscall.c:4483 returns before the call).
    #[cfg(unix)]
    #[test]
    fn a_capped_dry_run_leaves_owner_write_off() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dst = tmp.path().join("dst");
        read_only_doomed_tree(&dst);

        let options = LocalCopyOptions::default()
            .delete(true)
            .max_deletions(Some(100));
        let mut context = CopyContext::new(LocalCopyExecution::DryRun, options, None, dst.clone());
        delete_extraneous_entries_via_emitter(
            &mut context,
            &dst,
            None,
            &[] as &[&str],
            RealDeleteFs::default(),
        )
        .expect("delete pass");

        for dir in ["doomed", "doomed/sub"] {
            let mode = fs::metadata(dst.join(dir))
                .expect("stat")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o555, "{dir} mode changed by a dry run");
        }
    }

    /// Whether the delete pass may chmod: upstream sets `DEL_NO_UID_WRITE` only
    /// when `!am_root` (generator.c:409, delete.c:229).
    #[cfg(unix)]
    fn grants_owner_write() -> bool {
        !rustix::process::geteuid().is_root()
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path)
            .expect("stat")
            .permissions()
            .mode()
            & 0o7777
    }

    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    #[cfg(unix)]
    fn run_delete_pass(
        dst: &Path,
        execution: LocalCopyExecution,
        cap: Option<u64>,
    ) -> CopyContext<'_> {
        let options = LocalCopyOptions::default().delete(true).max_deletions(cap);
        let mut context = CopyContext::new(execution, options, None, dst.to_path_buf());
        delete_extraneous_entries_via_emitter(
            &mut context,
            dst,
            None,
            &[] as &[&str],
            RealDeleteFs::default(),
        )
        .expect("delete pass");
        context
    }

    /// The u+w grant lands on the inode, so a hard link kept outside the
    /// destination shows it: rsync 3.5.2 leaves the kept name 0644 after
    /// deleting a 0444 link (delete.c:229-230 chmods each listed child), on
    /// the uncapped and the capped walk alike.
    #[cfg(unix)]
    #[test]
    fn a_deleted_read_only_hard_link_leaves_its_kept_name_owner_writable() {
        for cap in [None, Some(100)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let (dst, kept) = (tmp.path().join("dst"), tmp.path().join("kept"));
            fs::create_dir_all(dst.join("d")).expect("mkdir");
            fs::write(&kept, "x").expect("write");
            chmod(&kept, 0o444);
            fs::hard_link(&kept, dst.join("d/h")).expect("link");

            run_delete_pass(&dst, LocalCopyExecution::Apply, cap);

            assert!(!dst.join("d").exists(), "cap {cap:?}: d left behind");
            let expected = if grants_owner_write() { 0o644 } else { 0o444 };
            assert_eq!(mode_of(&kept), expected, "cap {cap:?}");
        }
    }

    /// A child is granted u+w when its parent lists it, before its own listing
    /// is tried. rsync 3.5.2 therefore leaves an unreadable doomed directory at
    /// 0200 and its 0555 parent at 0755, both kept because the listing failed.
    #[cfg(unix)]
    #[test]
    fn an_unlistable_doomed_directory_keeps_the_grant_from_its_listing() {
        for cap in [None, Some(100)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dst = tmp.path().join("dst");
            fs::create_dir_all(dst.join("p/e")).expect("mkdir");
            fs::write(dst.join("p/e/f"), "x").expect("write");
            chmod(&dst.join("p/e"), 0o000);
            chmod(&dst.join("p"), 0o555);

            run_delete_pass(&dst, LocalCopyExecution::Apply, cap);

            if grants_owner_write() {
                assert_eq!(mode_of(&dst.join("p")), 0o755, "cap {cap:?}");
                assert_eq!(mode_of(&dst.join("p/e")), 0o200, "cap {cap:?}");
                chmod(&dst.join("p/e"), 0o700);
            } else {
                assert!(
                    !dst.join("p").exists(),
                    "cap {cap:?}: root lists and removes p"
                );
            }
        }
    }

    /// A dry run's rmdir "succeeds" (syscall.c `do_rmdir` under `dry_run`), so
    /// rsync 3.5.2 reports a directory it could not list as deleted rather than
    /// as non-empty - and changes no mode.
    #[cfg(unix)]
    #[test]
    fn a_dry_run_counts_an_unlistable_doomed_directory_as_deleted() {
        for cap in [None, Some(100)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dst = tmp.path().join("dst");
            fs::create_dir_all(dst.join("d")).expect("mkdir");
            fs::write(dst.join("d/f"), "x").expect("write");
            chmod(&dst.join("d"), 0o000);

            let context = run_delete_pass(&dst, LocalCopyExecution::DryRun, cap);

            assert_eq!(context.summary().deleted_dirs(), 1, "cap {cap:?}");
            assert_eq!(mode_of(&dst.join("d")), 0o000, "cap {cap:?}");
            chmod(&dst.join("d"), 0o700);
        }
    }

    /// Lists `dst/d`'s child `s` as an owned directory without u+w, then swaps
    /// it for a symlink to `outside` (0555) before the grant runs, and returns
    /// `(dst/d, outside)`.
    #[cfg(unix)]
    fn swapped_child_fixture(tmp: &Path) -> (PathBuf, PathBuf) {
        let dir = tmp.join("dst/d");
        let outside = tmp.join("outside");
        fs::create_dir_all(dir.join("s")).expect("mkdir");
        fs::create_dir_all(&outside).expect("mkdir outside");
        chmod(&outside, 0o555);
        fs::remove_dir(dir.join("s")).expect("rmdir");
        std::os::unix::fs::symlink(&outside, dir.join("s")).expect("symlink");
        (dir, outside)
    }

    /// The mode the listing gave `s` in [`swapped_child_fixture`]: an owned
    /// directory at 0555, so the grant is `S_IFDIR | 0755`.
    #[cfg(unix)]
    const LISTED_DIR_GRANT: u32 = 0o040_755;

    #[cfg(unix)]
    fn apply_context(dir: &Path) -> CopyContext<'_> {
        CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().delete(true),
            None,
            dir.to_path_buf(),
        )
    }

    // CVE-2026-29518: a symlink swapped in after the listing must not carry the
    // u+w grant out of the destination. upstream: delete.c:62-69 del_chmod ->
    // do_chmod_atfd -> do_fchmodat_nofollow, which refuses a symlink leaf.
    #[cfg(unix)]
    #[test]
    fn the_grant_through_a_held_directory_never_follows_a_swapped_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, outside) = swapped_child_fixture(tmp.path());
        let context = apply_context(&dir);
        let held = HeldDir::open(&dir);
        assert!(
            held.fd.is_some(),
            "the directory must be held for this route"
        );

        grant_owner_write_before_delete(
            &context,
            &held,
            &dir.join("s"),
            Path::new("d/s"),
            Some(LISTED_DIR_GRANT),
        );

        assert_eq!(mode_of(&outside), 0o555, "grant followed the symlink");
    }

    // With nothing held, a name below a subdirectory of the destination goes
    // through do_chmod_at's confined arm: secure_relative_dirfd() on the
    // parent, then do_fchmodat_nofollow() on the leaf, which refuses a symlink
    // (syscall.c:2336-2352). The swapped-in link is not followed.
    #[cfg(unix)]
    #[test]
    fn the_grant_by_path_below_a_subdirectory_never_follows_a_swapped_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, outside) = swapped_child_fixture(tmp.path());
        let context = apply_context(&dir);

        grant_owner_write_before_delete(
            &context,
            &HeldDir::default(),
            &dir.join("s"),
            Path::new("d/s"),
            Some(LISTED_DIR_GRANT),
        );

        assert_eq!(mode_of(&outside), 0o555, "grant followed the symlink");
    }

    // A name directly in the destination root has no slash, so do_chmod_at
    // hands it to do_chmod() (syscall.c:2333-2335): lchmod first, and chmod -
    // which follows - only where lchmod reports ENOTSUP, as Linux does for a
    // symlink. Elsewhere lchmod changes the link itself and the target keeps
    // its mode.
    #[cfg(unix)]
    #[test]
    fn the_grant_by_path_in_the_destination_root_follows_a_symlink_only_without_lchmod() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (dir, outside) = swapped_child_fixture(tmp.path());
        let context = apply_context(&dir);

        grant_owner_write_before_delete(
            &context,
            &HeldDir::default(),
            &dir.join("s"),
            Path::new("s"),
            Some(LISTED_DIR_GRANT),
        );

        let granted = mode_of(&outside);
        chmod(&outside, 0o755);
        let expected = if cfg!(target_os = "linux") {
            0o755
        } else {
            0o555
        };
        assert_eq!(granted, expected);
    }

    // The chmod is given the listed mode with S_IWUSR added (delete.c:229-230
    // `fp->mode | S_IWUSR`); a mode change made after the listing is not read
    // back, on either route.
    #[cfg(unix)]
    #[test]
    fn the_grant_sets_the_listed_mode_not_the_current_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("dst/d");
        fs::create_dir_all(&dir).expect("mkdir");
        let context = apply_context(&dir);
        for (held, name) in [(HeldDir::open(&dir), "h"), (HeldDir::default(), "p")] {
            let file = dir.join(name);
            fs::write(&file, "x").expect("write");
            chmod(&file, 0o444);
            let grant = owner_write_grant(&fs::symlink_metadata(&file).expect("stat"), false);
            chmod(&file, 0o400);

            grant_owner_write_before_delete(
                &context,
                &held,
                &file,
                &Path::new("d").join(name),
                grant,
            );

            assert_eq!(mode_of(&file), 0o644, "{name}");
        }
    }

    // DEL_NO_UID_WRITE needs a mode without S_IWUSR and am_root == 0
    // (generator.c:409, delete.c:229); --super and --fake-super make am_root
    // non-zero, so they withhold the grant like root does.
    #[cfg(unix)]
    #[test]
    fn owner_write_grant_follows_the_upstream_test() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("f");
        fs::write(&file, "x").expect("write");
        let listed = |mode| {
            chmod(&file, mode);
            fs::symlink_metadata(&file).expect("stat")
        };

        assert_eq!(owner_write_grant(&listed(0o444), false), Some(0o100_644));
        assert_eq!(owner_write_grant(&listed(0o444), true), None);
        assert_eq!(owner_write_grant(&listed(0o644), false), None);
    }
}
