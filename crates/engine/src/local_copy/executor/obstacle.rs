//! The local-copy path's make-way decisions: a DIRECTORY standing where a
//! regular file, symlink, FIFO, socket, or device node has to be written, and a
//! symlink, FIFO, socket or DEVICE node standing where a regular file has to be
//! written.
//!
//! All are the same upstream condition read at different disjuncts. The
//! directory, symlink, FIFO and socket cases are the `stype != FT_REG` half
//! (see [`link_or_special_blocks_regular_file`]); the device case is the
//! `write_devices && stype == FT_DEVICE` half, which is the only thing that
//! keeps a non-regular destination standing at all, and is documented on
//! [`device_destination_blocks_regular_file`].
//!
//! Upstream reaches this decision from two call sites, and neither of them
//! gates the removal on an option:
//!
//! ```text
//! generator.c:2595-2623            (a regular file is arriving)
//! if (statret == 0 && !(stype == FT_REG || (write_devices && stype == FT_DEVICE))) {
//!         if (delete_item(fname, sx.st.st_mode, del_opts | DEL_FOR_FILE) != 0)
//!                 goto cleanup;
//!         statret = -1;
//!
//! generator.c:2959-2965            (atomic_create(), a symlink/device/special)
//! if (make_backups > 0 && !dir_in_the_way) {
//!         if (!make_backup(fname, skip_atomic))
//!                 return 0;
//! } else if (skip_atomic) {
//!         int del_opts = delete_mode || force_delete ? DEL_RECURSE : 0;
//!         if (delete_item(fname, sxp->st.st_mode, del_opts | del_for_flag) != 0)
//!                 return 0;
//! }
//! ```
//!
//! `del_opts` carries `DEL_RECURSE` only under `--delete` / `--force`, and
//! `DEL_RECURSE` selects the RECURSION, not the removal: `delete_item()` runs
//! either way and `delete_dir_contents()` "just reports emptiness" when the flag
//! is clear (`delete.c:296-298`). So an EMPTY directory obstacle is `rmdir`'d
//! and the replacement placed at exit 0 with no options at all, and a POPULATED
//! one is refused OUT LOUD - `cannot delete non-empty directory` on stdout,
//! `could not make way for new <noun>` on stderr, that one entry skipped, and
//! the run finishing `RERR_PARTIAL` (23) with every other entry transferred.
//!
//! oc's local-copy executor gated the whole removal on `--force` / `--delete`
//! instead, so without them a regular file arriving over a destination
//! directory was dropped in silence at exit 0, and a symlink or special aborted
//! the run with an oc-only argument error that has no upstream analogue.
//!
//! `dir_in_the_way` also forces `skip_atomic` (`generator.c:2951-2954`), which
//! is why the `make_backup` arm above is unreachable for a directory in EITHER
//! mode. `delete_item()` then splits the same way one level down - the `rmdir`
//! arm at `delete.c:312-321`, the `make_backup`/`unlink` arm in the `else` at
//! `delete.c:322-347` - so the directory NODE is never backed up. Its CONTENTS
//! are: the `DEL_RECURSE` peel calls `delete_item()` per child, and that child
//! takes the `make_backup` arm under `--backup`. With a `--backup-dir` the
//! children move out and the `rmdir` then succeeds; with a plain `~` suffix they
//! are renamed in place, the directory never empties, and upstream refuses at 23
//! even though `--force` was given. Both are measured cells, not readings.
//!
//! # Upstream Reference
//!
//! - `generator.c:2595-2623` - the `DEL_FOR_FILE` removal ahead of a regular-file transfer
//! - `generator.c:2951-2965` - `atomic_create()`'s `dir_in_the_way` / `skip_atomic` / `del_opts`
//! - `delete.c:293-304` - `delete_dir_contents()` reached first for a directory
//! - `delete.c:312-321` - the `rmdir` arm
//! - `delete.c:368-377` - the `ENOTEMPTY` / `rsyserr` / `ENOENT` split
//! - `delete.c:381-397` - `could not make way for %s %s: %s` at `FERROR_XFER`
//! - `log.c:606-607` - `case FERROR_XFER: got_xfer_error = 1;`
//! - `cleanup.c:236-237` - `got_xfer_error` lifts a zero exit to `RERR_PARTIAL`

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::cleanup::{
    HeldDir, clear_make_room_contents_capped, grant_owner_write_before_delete, is_dir_not_empty,
    is_unlisted_mount_point, listing_omits_mount_points, may_be_mount_point,
    note_unlisted_mount_point, owner_write_grant,
};
use crate::local_copy::{CopyContext, LocalCopyError};

/// The kind of item the local-copy executor is clearing the way for.
///
/// Names the `DEL_FOR_*` flag upstream ORs into `delete_item`'s flags, which
/// selects the noun in the `could not make way for new %s: %s` diagnostic.
/// Upstream picks it from the *new* entry's type, not the obstacle's.
///
/// # Upstream Reference
///
/// - `delete.c:386-393` - the `DEL_MAKE_ROOM` switch that picks the noun
#[derive(Clone, Copy)]
pub(crate) enum MakeWayFor {
    /// upstream `DEL_FOR_FILE` - `"regular file"`.
    File,
    /// upstream `DEL_FOR_SYMLINK` - `"symlink"`.
    Symlink,
    /// upstream `DEL_FOR_DEVICE` - `"device file"`.
    Device,
    /// upstream `DEL_FOR_SPECIAL` - `"special file"`.
    Special,
}

impl MakeWayFor {
    /// upstream: `delete.c:386-390` - the `desc` assigned per `DEL_FOR_*`.
    const fn description(self) -> &'static str {
        match self {
            Self::File => "regular file",
            Self::Symlink => "symlink",
            Self::Device => "device file",
            Self::Special => "special file",
        }
    }
}

/// Removes a directory standing where `make_way_for` has to be written.
///
/// Returns `Ok(true)` when the path is clear and the caller may create the
/// replacement, `Ok(false)` when the obstacle survived - the caller then skips
/// that entry, exactly as upstream's `goto cleanup` / `return 0` does, and the
/// run finishes `RERR_PARTIAL` (23) with every other entry transferred.
///
/// `recurse` is upstream's `DEL_RECURSE`: `delete_mode || force_delete`. It
/// selects whether the contents are peeled first, never whether the `rmdir` is
/// attempted.
pub(crate) fn clear_directory_obstacle(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    recurse: bool,
    make_way_for: MakeWayFor,
) -> Result<bool, LocalCopyError> {
    // upstream: delete.c:293-304 - `delete_item()` calls
    // `delete_dir_contents()` FIRST for a directory, and a DR_NOT_EMPTY from
    // there short-circuits the `rmdir` entirely. The emptiness probe is a
    // `get_dirlist()` readdir (delete.c:170-177), not an errno, so it still
    // refuses under `--dry-run` - where the `rmdir` itself would have returned
    // 0 without touching anything (`syscall.c do_rmdir_at()`'s `if (dry_run)
    // return 0`).
    if !peel_or_probe(context, destination, relative, recurse)? {
        report_not_empty(destination, relative);
        report_make_way_failure(context, destination, relative, make_way_for);
        return Ok(false);
    }

    if context.mode().is_dry_run() {
        context.register_progress();
        return Ok(true);
    }

    match fs::remove_dir(destination) {
        Ok(()) => {
            context.register_progress();
            Ok(true)
        }
        // upstream: delete.c:377-378 - an ENOENT failure maps to DR_SUCCESS.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            context.register_progress();
            Ok(true)
        }
        Err(error) => {
            if is_dir_not_empty(&error) {
                // upstream: delete.c:369-371 - the SECOND site the same notice
                // comes from. A `--backup` peel renames each child in place, so
                // `delete_dir_contents()` returns DR_SUCCESS and only the rmdir
                // errno reveals that the directory refilled itself.
                report_not_empty(destination, relative);
            } else {
                // upstream: delete.c:373-375 - rsyserr(FERROR_XFER, errno,
                // "delete_file: %s(%s) failed", what, fbuf). The obstacle is cleared by
                // the generator (atomic_create -> delete_item), so who_am_i() is
                // `generator`.
                logging::escape::eprint_terminal_fmt(format_args!(
                    "rsync: [generator] delete_file: rmdir({}) failed: {}",
                    display_name(destination, relative),
                    crate::local_copy::upstream_io_error(&error),
                ));
            }
            report_make_way_failure(context, destination, relative, make_way_for);
            Ok(false)
        }
    }
}

/// Runs `delete_dir_contents()`: the emptiness probe when `recurse` is clear,
/// the itemize-and-peel when it is set.
///
/// Returns `false` for upstream's `DR_NOT_EMPTY`, which the caller turns into
/// the notice plus the make-way refusal without ever reaching the `rmdir`.
///
/// # Upstream Reference
///
/// - `delete.c:170-178` - `get_dirlist()`, then `if (!dirlist->used) goto done`
/// - `delete.c:175-178` - `if (!(flags & DEL_RECURSE)) { ret = DR_NOT_EMPTY; goto done; }`
fn peel_or_probe(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    recurse: bool,
) -> Result<bool, LocalCopyError> {
    // upstream: generator.c:2190-2192 sets DEL_NO_UID_WRITE for an obstacle we
    // own but cannot write, and delete.c:291-292 chmods it before the
    // emptiness check.
    if let Ok(metadata) = fs::symlink_metadata(destination) {
        grant_owner_write_before_delete(
            context,
            &HeldDir::default(),
            destination,
            relative.unwrap_or(Path::new("")),
            owner_write_grant(&metadata, context.options().am_root_nonzero()),
        );
    }
    // A mount point can never be removed, so its files would be lost for
    // nothing: it is only probed, as without DEL_RECURSE.
    if !recurse || may_be_mount_point(context, destination) {
        let listing = probe_directory(context, destination, relative)?;
        for name in &listing.unlisted_mount_points {
            note_unlisted_mount_point(name);
        }
        return Ok(listing.is_empty);
    }

    // upstream: delete.c:307 - each child is capped like a delete-pass victim,
    // and delete.c:201-211 - a child that is a `--one-file-system` mount point
    // (FLAG_MOUNT_DIR, flist.c:1778) is never entered and pins the obstacle.
    // The leaf walk enforces both, so it empties the obstacle whenever either
    // `--max-delete` or `-x` is in force, as the delete passes do.
    if context.options().max_deletion_limit().is_some() || context.one_file_system_enabled() {
        let display = relative.map_or_else(
            || destination.file_name().map_or_default(PathBuf::from),
            Path::to_path_buf,
        );
        return clear_make_room_contents_capped(context, destination, &display);
    }

    // upstream: delete.c:201-244 - the children are reported like delete-pass
    // deletions (DEL_MAKE_ROOM is stripped for them) while the directory node
    // itself stays silent.
    context.record_make_room_contents(destination, relative)?;
    if !context.mode().is_dry_run() {
        clear_contents(context, destination, relative)?;
    }
    Ok(true)
}

/// Refuses a populated directory when `recurse` (`DEL_RECURSE`) is clear.
///
/// Returns `true` after printing `cannot delete non-empty directory: %s` when
/// `directory` has entries and must be kept; the caller then leaves it alone
/// and the run still succeeds.
///
/// # Upstream Reference
///
/// - `delete.c:175-178` - without `DEL_RECURSE`, any entry is `DR_NOT_EMPTY`
/// - `delete.c:260-263` - the notice, with no error and no exit-code change
pub(crate) fn refuse_populated_directory(
    context: &CopyContext,
    directory: &Path,
    relative: Option<&Path>,
    recurse: bool,
) -> Result<bool, LocalCopyError> {
    if recurse {
        return Ok(false);
    }
    let listing = probe_directory(context, directory, relative)?;
    if listing.is_empty {
        // The caller's removal lists the directory again and names them then.
        return Ok(false);
    }
    for name in &listing.unlisted_mount_points {
        note_unlisted_mount_point(name);
    }
    report_not_empty(directory, relative);
    Ok(true)
}
/// What [`probe_directory`] found.
struct Probe {
    /// Nothing is listed; a mount point left out does not count.
    is_empty: bool,
    /// Transfer-relative names of the mount points left out under `-xx`.
    unlisted_mount_points: Vec<PathBuf>,
}

/// Lists `directory` to see whether it holds anything.
///
/// A directory that vanished counts as empty: upstream maps the `ENOENT` that
/// follows to `DR_SUCCESS` (`delete.c:377-378`).
///
/// upstream: delete.c:170-178 tests `dirlist->used`, which has no entry for a
/// mount point under `-xx` (flist.c:1778-1786).
fn probe_directory(
    context: &CopyContext,
    directory: &Path,
    relative: Option<&Path>,
) -> Result<Probe, LocalCopyError> {
    let mut probe = Probe {
        is_empty: true,
        unlisted_mount_points: Vec::new(),
    };
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(probe),
        Err(error) => return Err(LocalCopyError::io("read directory", directory, error)),
    };
    let omits_mount_points = listing_omits_mount_points(context);
    let boundary_dev = context
        .make_room_device(directory)
        .map(crate::delete::MountBoundary::new);
    for entry in entries {
        let entry =
            entry.map_err(|error| LocalCopyError::io("read directory", directory, error))?;
        if omits_mount_points
            && let Ok(file_type) = entry.file_type()
            && is_unlisted_mount_point(context, boundary_dev, &entry.path(), file_type)
        {
            let base = relative.unwrap_or_else(|| {
                Path::new(directory.file_name().unwrap_or(directory.as_os_str()))
            });
            probe
                .unlisted_mount_points
                .push(base.join(entry.file_name()));
            continue;
        }
        probe.is_empty = false;
        if !omits_mount_points {
            break;
        }
    }
    Ok(probe)
}

/// Emits `cannot delete non-empty directory: %s`.
///
/// `FINFO` carries no `INFO_GTE` gate at either upstream site, so it prints at
/// default verbosity and is suppressed only by `--quiet`; level 0 keeps
/// `info_gte` trivially true and leaves the quiet check to the renderer.
///
/// # Upstream Reference
///
/// - `delete.c:260-263` - the `delete_dir_contents()` site
/// - `delete.c:369-371` - the `rmdir`-errno site
fn report_not_empty(destination: &Path, relative: Option<&Path>) {
    logging::info_log!(
        Del,
        0,
        "cannot delete non-empty directory: {}",
        display_name(destination, relative)
    );
}

/// Emits `could not make way for new %s: %s` and records the transfer error.
///
/// The line is `FERROR_XFER`, which sets `got_xfer_error` and so lifts a zero
/// exit to `RERR_PARTIAL` (23) without aborting the run.
///
/// # Upstream Reference
///
/// - `delete.c:381-397` - the `DEL_MAKE_ROOM` block reached via `check_ret`
fn report_make_way_failure(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    make_way_for: MakeWayFor,
) {
    logging::escape::eprint_terminal_fmt(format_args!(
        "could not make way for new {}: {}",
        make_way_for.description(),
        display_name(destination, relative),
    ));
    context.record_make_way_error();
}

/// Reports whether an existing DEVICE destination has to be cleared before a
/// regular file's contents are written over it.
///
/// This is the `write_devices && stype == FT_DEVICE` half of upstream's
/// make-way condition. `--write-devices` is the ONLY thing that keeps a device
/// node standing under an arriving regular file: without it the node is an
/// obstacle like any other and `delete_item()` clears it, after which the
/// transfer creates an ordinary file at that name.
///
/// The predicate is keyed on the DESTINATION, never on the entry being sent -
/// `--write-devices` streams a REGULAR source file into an existing device, so
/// the entry describes a regular file by construction. That is the same keying
/// the receiver pipeline uses (`crates/transfer/.../candidates.rs`), and it is
/// why a `--write-devices` predicate cannot be derived from the source at all.
///
/// The metadata handed in is the destination `lstat`, so a symlink is judged as
/// a symlink and never as the device it points at.
///
/// # Upstream Reference
///
/// - `generator.c:2595` - `if (statret == 0 && !(stype == FT_REG || (write_devices && stype == FT_DEVICE)))`
/// - `rsync.h:1459` - `#define IS_DEVICE(mode) (S_ISCHR(mode) || S_ISBLK(mode))`
#[cfg(unix)]
pub(crate) fn device_destination_blocks_regular_file(
    metadata: &fast_io::EntryMetadata,
    write_devices: bool,
) -> bool {
    let file_type = metadata.file_type();
    (file_type.is_block_device() || file_type.is_char_device()) && !write_devices
}

/// Windows variant: there are no device nodes to write through, so this arm of
/// the make-way condition never fires.
#[cfg(not(unix))]
pub(crate) fn device_destination_blocks_regular_file(
    _metadata: &fast_io::EntryMetadata,
    _write_devices: bool,
) -> bool {
    false
}

/// Reports whether a destination entry is a symlink, FIFO or socket, which a
/// regular file never writes to or through.
///
/// Unlike a device, no option keeps such an entry: upstream's condition spares
/// only `FT_REG` and, under `--write-devices`, `FT_DEVICE`. Directories and
/// devices are decided by the caller's own arms. The metadata is the
/// destination `lstat`, so a symlink is judged as the link it is.
///
/// # Upstream Reference
///
/// - `generator.c:2595` - `if (statret == 0 && !(stype == FT_REG || (write_devices && stype == FT_DEVICE)))`
pub(crate) fn link_or_special_blocks_regular_file(metadata: &fast_io::EntryMetadata) -> bool {
    let file_type = metadata.file_type();
    #[cfg(unix)]
    let special = file_type.is_fifo() || file_type.is_socket();
    #[cfg(not(unix))]
    let special = false;
    file_type.is_symlink() || special
}

/// Removes a symlink, FIFO, socket or device node standing where a regular
/// file has to be written.
///
/// Returns `Ok(true)` when the path is clear and the caller may create the
/// replacement, `Ok(false)` when the node survived - the caller then skips that
/// entry, exactly as upstream's `goto cleanup` does, and the run finishes
/// `RERR_PARTIAL` (23) with every other entry transferred.
///
/// This is `delete_item()`'s NON-directory arm, which differs from the
/// directory arm in two ways that both matter here: the node is backed up
/// rather than unlinked when `--backup` is on, and the backup prefers an
/// outright RENAME (`make_backup(fbuf, True)`) instead of the hard-link tier
/// the generator's own `make_backup(fname, False)` uses - a hard link would
/// leave the device standing at the destination and the transfer would write
/// through it after all.
///
/// The unlink resolves the parent beneath the pinned destination, so a parent
/// directory swapped for a symlink cannot turn it on a file outside the tree.
///
/// # Upstream Reference
///
/// - `generator.c:2610` - `delete_item(fname, sx.st.st_mode, del_opts | DEL_FOR_FILE)`
/// - `delete.c:322-347` - the `make_backup(fbuf, True)` / `del_unlink()` split
/// - `delete.c:373-377` - the `rsyserr` / `ENOENT` outcome split
/// - `syscall.c:1250-1306` `do_unlink_at()` - `if (dry_run) return 0`, then the
///   parent through `secure_relative_dirfd()`
pub(crate) fn clear_device_obstacle(
    context: &mut CopyContext,
    destination: &Path,
    relative: Option<&Path>,
    file_type: impl Into<fast_io::EntryFileType>,
) -> Result<bool, LocalCopyError> {
    // upstream: syscall.c do_unlink_at() returns 0 without touching anything
    // under --dry-run, so delete_item() reports DR_SUCCESS and the generator
    // still resets `statret` - the node survives the run but is itemized as a
    // creation.
    if context.mode().is_dry_run() {
        context.register_progress();
        return Ok(true);
    }

    // upstream: delete.c:323 - `make_backups > 0 && !(flags & DEL_FOR_BACKUP)
    // && (backup_dir || !is_backup_file(fbuf))`.
    let name = destination.file_name().map_or_else(
        || destination.as_os_str().to_os_string(),
        OsStr::to_os_string,
    );
    if context.options().should_backup_before_delete(&name) {
        // upstream: delete.c delete_item() - a failed make_backup() is
        // DR_FAILURE: the node stays.
        if context
            .backup_before_delete(destination, relative, file_type)?
            .is_some()
        {
            report_make_way_failure(context, destination, relative, MakeWayFor::File);
            return Ok(false);
        }
    }

    // upstream: delete.c:325-345 - whichever arm ran, the node is gone by the
    // time delete_item() reports DR_SUCCESS; a rename already removed it, which
    // is the `ok == 2` fall-through to `del_unlink()` collapsing to ENOENT.
    match fast_io::destination_at::remove_file_secure(destination) {
        Ok(()) => {
            context.register_progress();
            Ok(true)
        }
        // upstream: delete.c:377-378 - an ENOENT failure maps to DR_SUCCESS.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            context.register_progress();
            Ok(true)
        }
        Err(error) => {
            // upstream: delete.c:373-375 - rsyserr(FERROR_XFER, errno,
            // "delete_file: %s(%s) failed", what, fbuf).
            logging::escape::eprint_terminal_fmt(format_args!(
                "rsync: [generator] delete_file: unlink({}) failed: {}",
                display_name(destination, relative),
                crate::local_copy::upstream_io_error(&error),
            ));
            report_make_way_failure(context, destination, relative, MakeWayFor::File);
            Ok(false)
        }
    }
}

/// Renders the transfer-relative name upstream's `f_name()` would print, not
/// the absolute destination path.
fn display_name(destination: &Path, relative: Option<&Path>) -> String {
    relative
        .map(Path::to_path_buf)
        .or_else(|| destination.file_name().map(PathBuf::from))
        .unwrap_or_else(|| destination.to_path_buf())
        .display()
        .to_string()
        .replace('\\', "/")
}

/// Peels a directory obstacle's contents the way `delete_dir_contents()` does.
///
/// Each child reaches `delete_item()` in turn, so a non-directory child takes
/// the `make_backup` arm under `--backup` rather than being unlinked. That is
/// what makes a `--backup-dir` run empty the directory (the children move out)
/// and a plain-suffix run fail to (`child` becomes `child~` in place) - the
/// caller's `rmdir` then reports whichever happened.
///
/// A sub-directory that survives its own `rmdir` for the same reason is left
/// standing rather than raised: upstream's `DR_NOT_EMPTY` is not a failure, and
/// the caller's `rmdir` of the parent is what turns it into the operator-facing
/// refusal.
///
/// # Upstream Reference
///
/// - `delete.c:151-263` - `delete_dir_contents()`
/// - `delete.c:322-347` - the `make_backup` / `unlink` arm `delete_item()` takes per child
fn clear_contents(
    context: &mut CopyContext,
    directory: &Path,
    relative: Option<&Path>,
) -> Result<(), LocalCopyError> {
    // Read the whole directory before mutating it: an in-place `--backup`
    // renames `child` to `child~` inside this very directory, and a live
    // `ReadDir` may or may not hand the new name back depending on the
    // filesystem.
    let mut children = Vec::new();
    match fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry
                    .map_err(|error| LocalCopyError::io("read directory", directory, error))?;
                let file_type = entry.file_type().map_err(|error| {
                    LocalCopyError::io("inspect directory entry", directory, error)
                })?;
                children.push((entry.file_name(), entry.path(), file_type));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(LocalCopyError::io("read directory", directory, error)),
    }

    for (name, path, file_type) in children {
        let child_relative = relative.map(|parent| parent.join(&name));
        if file_type.is_dir() {
            clear_contents(context, &path, child_relative.as_deref())?;
            // DR_NOT_EMPTY here is benign; the parent's rmdir reports it.
            match fs::remove_dir(&path) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound || is_dir_not_empty(&error) => {}
                Err(error) => {
                    return Err(LocalCopyError::io("remove existing directory", path, error));
                }
            }
            continue;
        }

        // upstream: delete.c:323 - `make_backups > 0 && !(flags &
        // DEL_FOR_BACKUP) && (backup_dir || !is_backup_file(fbuf))`.
        if context.options().should_backup_before_delete(&name) {
            // upstream: delete.c:325 - `make_backup(fbuf, True)`; the item is
            // unlinked outright right after whichever strategy placed the
            // backup, so the hard-link tier is skipped.
            if context
                .backup_before_delete(&path, child_relative.as_deref(), file_type)?
                .is_some()
            {
                // The child stays, so the caller's rmdir finds the directory
                // populated and refuses the replacement.
                continue;
            }
        }

        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(LocalCopyError::io(
                    "remove existing destination",
                    path,
                    error,
                ));
            }
        }
    }

    Ok(())
}

#[cfg(all(test, unix))]
mod device_predicate_tests {
    use super::{
        CopyContext, clear_device_obstacle, device_destination_blocks_regular_file,
        link_or_special_blocks_regular_file,
    };
    use std::fs;
    use std::os::unix::fs::FileTypeExt;
    use std::path::{Path, PathBuf};

    /// A character device every Unix has, read only for its `Metadata`: the
    /// predicate is a pure function of the destination's file type.
    const CHAR_DEVICE: &str = "/dev/null";

    fn char_device_metadata() -> Option<fs::Metadata> {
        let meta = fs::symlink_metadata(CHAR_DEVICE).ok()?;
        meta.file_type().is_char_device().then_some(meta)
    }

    /// upstream: `generator.c:2595` - without `write_devices` an `FT_DEVICE`
    /// destination fails the keep condition, so `delete_item()` clears it.
    #[test]
    fn a_device_destination_is_an_obstacle_without_write_devices() {
        let Some(meta) = char_device_metadata() else {
            eprintln!("SKIP: {CHAR_DEVICE} is not a character device on this host");
            return;
        };
        assert!(device_destination_blocks_regular_file(
            &fast_io::EntryMetadata::from(meta),
            false
        ));
    }

    /// The other half of the same line: `write_devices && stype == FT_DEVICE`
    /// keeps the node so the transfer can write through it.
    #[test]
    fn write_devices_stops_a_device_destination_being_an_obstacle() {
        let Some(meta) = char_device_metadata() else {
            eprintln!("SKIP: {CHAR_DEVICE} is not a character device on this host");
            return;
        };
        assert!(!device_destination_blocks_regular_file(
            &fast_io::EntryMetadata::from(meta),
            true
        ));
    }

    /// `stype == FT_REG` is the first disjunct, so a regular destination is
    /// never this arm's obstacle - with or without the flag. Without this cell
    /// a predicate that always returned `true` would pass the two above while
    /// deleting every destination it was asked to update.
    #[test]
    fn a_regular_destination_is_never_this_arms_obstacle() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("regular");
        fs::write(&path, b"payload").expect("write regular destination");
        let meta = fs::symlink_metadata(&path).expect("stat regular destination");

        assert!(!device_destination_blocks_regular_file(
            &fast_io::EntryMetadata::from(meta.clone()),
            false
        ));
        assert!(!device_destination_blocks_regular_file(
            &fast_io::EntryMetadata::from(meta),
            true
        ));
    }
    /// A symlink, FIFO and socket are obstacles; a regular file is not, and a
    /// directory and a device belong to the caller's other arms.
    #[test]
    fn only_links_fifos_and_sockets_are_this_arms_obstacles() {
        let temp = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| temp.path().join(name);
        fs::write(at("regular"), b"payload").expect("write regular");
        fs::create_dir(at("directory")).expect("create directory");
        std::os::unix::fs::symlink("regular", at("link")).expect("create symlink");
        let _socket = std::os::unix::net::UnixListener::bind(at("socket")).expect("bind socket");
        let blocks = |path: PathBuf| {
            link_or_special_blocks_regular_file(&fast_io::EntryMetadata::from(
                fs::symlink_metadata(path).expect("lstat"),
            ))
        };

        assert!(blocks(at("link")));
        assert!(blocks(at("socket")));
        assert!(!blocks(at("regular")));
        assert!(!blocks(at("directory")));
        assert!(!blocks(PathBuf::from(CHAR_DEVICE)));
    }

    /// The parent of the entry was swapped for a symlink out of the destination
    /// after the destination was entered: the unlink must be refused, not run on
    /// the same name outside.
    ///
    /// upstream: `syscall.c:1298` - `do_unlink_at()` opens the parent with
    /// `secure_relative_dirfd()`.
    #[test]
    fn a_swapped_parent_does_not_redirect_the_unlink() {
        use crate::local_copy::{LocalCopyExecution, LocalCopyOptions};

        struct Unpin;
        impl Drop for Unpin {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let dest = temp.path().join("dst");
        let outside = temp.path().join("outside");
        fs::create_dir(&dest).expect("create dst");
        fs::create_dir(&outside).expect("create outside");
        std::os::unix::fs::symlink("elsewhere", outside.join("entry")).expect("plant entry");
        std::os::unix::fs::symlink(&outside, dest.join("sub")).expect("swap parent");
        let anchor = fast_io::operator_open_destination(&dest).expect("open dst");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dst");
        let _unpin = Unpin;
        let mut context = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default(),
            None,
            dest.clone(),
        );
        let file_type = fs::symlink_metadata(outside.join("entry"))
            .expect("lstat entry")
            .file_type();

        let cleared = clear_device_obstacle(
            &mut context,
            &dest.join("sub/entry"),
            Some(Path::new("sub/entry")),
            file_type,
        )
        .expect("a refusal is reported, not raised");

        assert!(!cleared, "the entry must be skipped");
        assert!(
            fs::symlink_metadata(outside.join("entry")).is_ok(),
            "the entry outside the destination must survive"
        );
    }
}
