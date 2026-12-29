//! Backup of an existing non-regular destination entry before it is replaced.
//!
//! When `--backup` is set and the receiver is about to replace an existing
//! symlink, FIFO, socket, or device node with a fresh one from the file list,
//! upstream's generator preserves the old entry to the backup location before
//! creating the replacement. Without this pass oc-rsync would unlink the old
//! entry outright, silently losing the user's prior data.
//!
//! # Upstream Reference
//!
//! - `generator.c:2946-2967` `atomic_create()` - for a symlink/device/special
//!   replacing an existing item (`del_for_flag`), calls `make_backup(fname, ...)`
//!   before creating the new node; only when `--backup` is off does it fall
//!   through to `delete_item()`.
//! - `backup.c:757-791` `link_or_rename()` - hard-links the existing item into
//!   the backup area (the `DEBUG_GTE(BACKUP, 1)` "HLINK" success line), falling
//!   back to `rename(2)` ("RENAME") when the link cannot be made (cross-device
//!   or a filesystem/type that cannot be hard-linked). Upstream's default
//!   `atomic_create` (no `--temp-dir`) passes `prefer_rename = 0`, so the
//!   hard-link path is tried first for symlinks and specials on platforms that
//!   define `CAN_HARDLINK_SYMLINK` / `CAN_HARDLINK_SPECIAL`.
//! - `backup.c:975-976` - `INFO_GTE(BACKUP, 1)` "backed up %s to %s".

#[cfg(any(unix, windows))]
use std::ffi::OsStr;
#[cfg(any(unix, windows))]
use std::fs;
#[cfg(any(unix, windows))]
use std::io;
#[cfg(any(unix, windows))]
use std::path::Path;

#[cfg(any(unix, windows))]
use metadata::MetadataOptions;

use super::delete_failure::{DeleteFailure, DeleteStep};
#[cfg(any(unix, windows))]
use crate::receiver::ReceiverContext;

/// What the backup of an entry that is deleted or replaced needs from the options.
#[derive(Default)]
pub(in crate::receiver) struct BackupOptions {
    /// The attributes a new backup directory and a copied backup take over.
    pub(in crate::receiver) metadata: MetadataOptions,
    /// Whether `--fsync` syncs a copied backup.
    pub(in crate::receiver) fsync: bool,
}

impl ReceiverContext {
    /// The options for the backups of this session.
    pub(in crate::receiver) fn backup_options(&self) -> BackupOptions {
        BackupOptions {
            metadata: self.build_metadata_options(),
            fsync: self.config.write.fsync,
        }
    }
}

/// Which mechanism moved the existing entry into the backup area.
#[cfg(any(unix, windows))]
enum BackupPlacement {
    /// Hard-linked (upstream `link_or_rename` "HLINK" branch). The original
    /// still exists as a second link and must be unlinked by the caller path
    /// (done inside the method) before the replacement node is created.
    Hardlinked,
    /// Renamed (upstream "RENAME" fallback). The original path is now free.
    Renamed,
    /// Recreated as a symlink on a different filesystem after both the
    /// hard-link and the rename failed cross-device (upstream copy tier
    /// "SYMLINK" branch, `backup.c:919-923`). The original was already
    /// unlinked while recreating, so the path is free.
    // Only the `#[cfg(unix)]` cross-device copy tier constructs this; the
    // variant stays visible so `report_backup`/placement matches compile on
    // every platform.
    #[cfg_attr(not(unix), allow(dead_code))]
    CopiedSymlink,
    /// Recreated as a FIFO, socket, or device node on a different filesystem
    /// after both the hard-link and the rename failed cross-device (upstream
    /// copy tier "DEVICE" branch, `backup.c:911-914`). The original was
    /// already unlinked while recreating, so the path is free.
    #[cfg_attr(not(unix), allow(dead_code))]
    CopiedNode,
    /// A regular file copied because it could not be renamed (upstream copy tier
    /// "COPY" branch). The original is still there: the caller unlinks it now
    /// that the copy is complete.
    CopiedFile,
}

/// Places `existing` into `backup_path`, mirroring upstream `link_or_rename`.
///
/// With `prefer_rename = false` the hard-link tier runs first and the rename is
/// the fallback; with `prefer_rename = true` the whole link tier is skipped and
/// the entry is renamed straight into the backup area.
///
/// upstream: `backup.c:761` - `if (!prefer_rename)` gates the entire
/// `do_link_at` tier, so `make_backup(fbuf, True)` (the `--delete` caller,
/// `delete.c:325`) goes directly to `do_rename_at` and reports RENAME.
/// upstream: `backup.c:770-789` - `do_link_at` then `do_rename_at`. A
/// pre-existing backup (`EEXIST`) is removed and the link retried
/// (`backup.c:857-870`).
///
/// Backup parents are created through upstream's `copy_valid_path`
/// (backup.c:518-528 `get_backup_name` -> :360-481 `copy_valid_path`): under
/// `--backup-dir` (`backup_dir` is `Some`) each freshly-created subdirectory
/// inherits its source directory's attributes and any non-directory obstruction
/// is cleared before it is recreated as a directory, via the shared
/// [`engine::create_backup_dir_parents`] helper. Without `--backup-dir`
/// (`backup_dir` is `None`) the backup lands alongside the destination whose
/// parent already exists, so upstream runs no `copy_valid_path` (backup.c:487)
/// and a plain `create_dir_all` suffices - byte-identical to the prior path.
#[cfg(any(unix, windows))]
#[allow(clippy::too_many_arguments)]
fn place_existing_backup(
    existing: &Path,
    backup_path: &Path,
    prefer_rename: bool,
    dest_dir: &Path,
    backup_dir: Option<&Path>,
    suffix: &OsStr,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> io::Result<BackupPlacement> {
    if let Some(parent) = backup_path.parent() {
        match backup_dir {
            // upstream: backup.c:518-528 get_backup_name -> copy_valid_path -
            // with --backup-dir every new subdirectory inherits its source
            // dir's attrs and any non-directory obstruction is cleared before
            // it is recreated as a directory.
            Some(backup_dir) => {
                engine::create_backup_dir_parents(
                    dest_dir,
                    backup_dir,
                    suffix,
                    parent,
                    &backup_opts.metadata,
                    backup_dir_cache,
                    confined_create_dir_all,
                )?;
            }
            // upstream: backup.c:487 - without --backup-dir the parent already
            // exists next to the destination and no copy_valid_path runs.
            None if parent.exists() => {}
            None => confined_create_dir_all(parent)?,
        }
    }

    // upstream: rsync 3.5.3 backup.c `make_backup_inner()` - a directory at a
    // suffixed backup name is refused, not removed.
    place_by_tiers(existing, backup_path, prefer_rename, backup_opts).map_err(|error| {
        engine::refuse_backup_over_directory(backup_dir, suffix, backup_path)
            .err()
            .unwrap_or(error)
    })
}

/// Tries the hard-link, rename and copy tiers in turn; see
/// [`place_existing_backup`].
#[cfg(any(unix, windows))]
fn place_by_tiers(
    existing: &Path,
    backup_path: &Path,
    prefer_rename: bool,
    backup_opts: &BackupOptions,
) -> io::Result<BackupPlacement> {
    // upstream: backup.c:761 - the caller's `prefer_rename` suppresses the
    // hard-link tier entirely. Renaming is atomic, so the victim never exists
    // under two names the way a link+unlink pair would leave it.
    if prefer_rename {
        return rename_or_copy_existing(existing, backup_path, backup_opts);
    }

    // upstream: backup.c:776 - a failed link sends a non-regular entry
    // straight to the copy tier; only a regular file is renamed instead.
    let is_regular = is_regular_file(existing);
    match confined_hard_link(existing, backup_path) {
        Ok(()) => Ok(BackupPlacement::Hardlinked),
        // upstream: backup.c:857-870 - remove a stale backup and retry.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let _ = confined_remove_backup(backup_path);
            match confined_hard_link(existing, backup_path) {
                Ok(()) => Ok(BackupPlacement::Hardlinked),
                Err(_) => after_failed_link(existing, backup_path, is_regular, backup_opts),
            }
        }
        Err(_) => after_failed_link(existing, backup_path, is_regular, backup_opts),
    }
}

/// Continues the backup ladder after the hard-link tier failed.
///
/// upstream: `backup.c:776` `link_or_rename()` - `if (!S_ISREG(...))
/// return 0`, so only a regular file reaches `do_rename_at`; symlinks and
/// specials fall through to the copy tier in `make_backup_inner()`.
#[cfg(unix)]
fn after_failed_link(
    existing: &Path,
    backup_path: &Path,
    is_regular: bool,
    backup_opts: &BackupOptions,
) -> io::Result<BackupPlacement> {
    if is_regular {
        rename_or_copy_existing(existing, backup_path, backup_opts)
    } else {
        copy_existing_cross_device(existing, backup_path)
    }
}

/// Windows has no copy tier for non-regular entries, so the rename is the
/// only remaining tier.
#[cfg(windows)]
fn after_failed_link(
    existing: &Path,
    backup_path: &Path,
    _is_regular: bool,
    backup_opts: &BackupOptions,
) -> io::Result<BackupPlacement> {
    rename_or_copy_existing(existing, backup_path, backup_opts)
}

// upstream: backup.c:980-994 `make_backup()` runs the whole ladder under
// `operator_path_resolve = 1`, so every syscall below resolves the backup
// path with the ownership walk: a foreign-owned symlink component (or, in a
// non-chrooted daemon, a leaf outside the module) is refused with `ELOOP`.

#[cfg(unix)]
fn confined_hard_link(existing: &Path, backup_path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(errno) = FORCE_LINK_ERRNO.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    fast_io::operator_link_confined(existing, backup_path)
}

#[cfg(windows)]
fn confined_hard_link(existing: &Path, backup_path: &Path) -> io::Result<()> {
    fast_io::hard_link(existing, backup_path)
}

#[cfg(unix)]
fn confined_remove_backup(backup_path: &Path) -> io::Result<()> {
    fast_io::operator_remove_file_confined(backup_path)
}

#[cfg(windows)]
fn confined_remove_backup(backup_path: &Path) -> io::Result<()> {
    fs::remove_file(backup_path)
}

#[cfg(unix)]
fn confined_create_dir_all(path: &Path) -> io::Result<()> {
    // upstream: backup.c:412 copy_valid_path() and util1.c:242 make_path()
    // both `do_mkdir_at(..., ACCESSPERMS)` - 0777 less the umask.
    fast_io::operator_create_dir_all_confined(path, 0o777)
}

#[cfg(windows)]
fn confined_create_dir_all(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// Renames `existing` to `backup_path`, falling back to recreating the node
/// when the rename fails.
///
/// upstream: `backup.c:847-872` `make_backup_inner()` - once
/// `link_or_rename()` returns 0, for any errno, rsync makes a copy:
/// `copy_file()` for regular files, or recreates the node via
/// `do_symlink_at`/`do_mknod_at` for symlinks and specials
/// (`backup.c:911-923`), then `keep_backup` unlinks the source.
#[cfg(any(unix, windows))]
fn rename_or_copy_existing(
    existing: &Path,
    backup_path: &Path,
    backup_opts: &BackupOptions,
) -> io::Result<BackupPlacement> {
    match rename_existing(existing, backup_path) {
        Ok(()) => Ok(BackupPlacement::Renamed),
        Err(_) if is_regular_file(existing) => {
            copy_regular_file(existing, backup_path, backup_opts)
        }
        // What this tier cannot copy keeps the rename's error as its reason.
        #[cfg(unix)]
        Err(renamed) => copy_existing_cross_device(existing, backup_path).map_err(|copied| {
            if copied.kind() == io::ErrorKind::Unsupported {
                renamed
            } else {
                copied
            }
        }),
        #[cfg(windows)]
        Err(e) => Err(e),
    }
}

#[cfg(any(unix, windows))]
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Copies the regular file `existing` to `backup_path`, where no rename could move
/// it, and leaves it in place, so that a copy that fails loses nothing.
///
/// The backup is created private, and gets its owner, times and mode at the end.
///
/// upstream: rsync 3.5.3 backup.c `make_backup_inner()` - `copy_file()`, then
/// `set_file_attrs()`, and it returns 2: delete.c `delete_item_with_stat()` unlinks
/// the file.
#[cfg(any(unix, windows))]
fn copy_regular_file(
    existing: &Path,
    backup_path: &Path,
    backup_opts: &BackupOptions,
) -> io::Result<BackupPlacement> {
    use crate::temp_guard::{CommitOp, attach_commit_op_between};

    let copied = engine::copy_pre_image_to_backup(existing, backup_path, backup_opts.fsync);
    let old = copied.map_err(|failure| {
        attach_commit_op_between(
            CommitOp::BackupCopy,
            existing,
            Some(backup_path),
            failure.error,
        )
    })?;
    // A refused attribute leaves a private backup, which is still a backup.
    let options = backup_opts.metadata.clone().for_backup();
    let _ = ::metadata::apply_backup_metadata(backup_path, &old, &options);
    Ok(BackupPlacement::CopiedFile)
}

#[cfg(all(unix, not(test)))]
fn rename_existing(existing: &Path, backup_path: &Path) -> io::Result<()> {
    fast_io::operator_rename_confined(existing, backup_path, true)
}

#[cfg(windows)]
fn rename_existing(existing: &Path, backup_path: &Path) -> io::Result<()> {
    fs::rename(existing, backup_path)
}

// Test-only fault injection, mirroring `disk_commit::process::commit`'s
// `ForceExdev`: the guard makes `rename_existing` fail with a chosen errno so
// the copy-tier fallback is reachable without a real failing filesystem.
#[cfg(all(unix, test))]
thread_local! {
    static FORCE_RENAME_ERRNO: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    static FORCE_LINK_ERRNO: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// Test-only RAII guard that forces [`confined_hard_link`] to fail with `errno`.
#[cfg(all(unix, test))]
pub(super) struct ForceLinkErrno;

#[cfg(all(unix, test))]
impl ForceLinkErrno {
    pub(super) fn new(errno: i32) -> Self {
        FORCE_LINK_ERRNO.with(|c| c.set(Some(errno)));
        Self
    }
}

#[cfg(all(unix, test))]
impl Drop for ForceLinkErrno {
    fn drop(&mut self) {
        FORCE_LINK_ERRNO.with(|c| c.set(None));
    }
}

#[cfg(all(unix, test))]
fn rename_existing(existing: &Path, backup_path: &Path) -> io::Result<()> {
    if let Some(errno) = FORCE_RENAME_ERRNO.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    fast_io::operator_rename_confined(existing, backup_path, true)
}

/// Test-only RAII guard that forces [`rename_existing`] to fail with `errno`.
#[cfg(all(unix, test))]
pub(super) struct ForceRenameErrno;

#[cfg(all(unix, test))]
impl ForceRenameErrno {
    pub(super) fn new(errno: i32) -> Self {
        FORCE_RENAME_ERRNO.with(|c| c.set(Some(errno)));
        Self
    }
}

#[cfg(all(unix, test))]
impl Drop for ForceRenameErrno {
    fn drop(&mut self) {
        FORCE_RENAME_ERRNO.with(|c| c.set(None));
    }
}

/// Copy tier for a non-regular entry: recreates the symlink, FIFO, socket,
/// or device node at `backup_path`, then unlinks the original.
///
/// upstream: `backup.c:911-923` `make_backup()` copy tier - `do_mknod_at` for
/// devices/specials (SYMLINK/DEVICE traces) and `do_symlink_at` for symlinks.
/// Each node is created through the ownership walk, so a swapped
/// attacker-symlink parent is refused rather than written through.
#[cfg(unix)]
fn copy_existing_cross_device(existing: &Path, backup_path: &Path) -> io::Result<BackupPlacement> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let meta = fs::symlink_metadata(existing)?;
    let file_type = meta.file_type();
    let placement = if file_type.is_symlink() {
        // upstream: backup.c:919-923 - do_symlink_at recreates the link target.
        let target = fs::read_link(existing)?;
        fast_io::operator_symlink_confined(&target, backup_path)?;
        BackupPlacement::CopiedSymlink
    } else if file_type.is_fifo()
        || file_type.is_socket()
        || file_type.is_block_device()
        || file_type.is_char_device()
    {
        // upstream: backup.c:819-822 - IS_SPECIAL/IS_DEVICE -> do_mknod_at.
        fast_io::operator_mknod_confined(backup_path, meta.mode(), meta.rdev(), false)?;
        BackupPlacement::CopiedNode
    } else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot back up unsupported non-regular file across filesystems",
        ));
    };
    // upstream: keep_backup unlinks the source once the copy tier recreates it.
    fast_io::operator_remove_file_confined(existing)?;
    Ok(placement)
}

/// Emits the `--debug=BACKUP` mechanism trace and the `--info=BACKUP` notice
/// for a completed backup of `existing` to `backup_path`, both relative to
/// `dest_dir` so the wording matches upstream `testsuite/backup.test`.
#[cfg(any(unix, windows))]
fn report_backup(
    placement: &BackupPlacement,
    existing: &Path,
    backup_path: &Path,
    dest_dir: &Path,
) {
    let existing_display = fast_io::plain_path(existing).display().to_string();
    match placement {
        // upstream: backup.c:771-772 - DEBUG_GTE(BACKUP, 1) HLINK success.
        BackupPlacement::Hardlinked => engine::trace_make_backup_hlink(&existing_display),
        // upstream: backup.c:786-787 - DEBUG_GTE(BACKUP, 1) RENAME success.
        BackupPlacement::Renamed => engine::trace_make_backup_rename(&existing_display),
        // upstream: backup.c:922-923 - DEBUG_GTE(BACKUP, 1) SYMLINK success.
        BackupPlacement::CopiedSymlink => engine::trace_make_backup_symlink(&existing_display),
        // upstream: backup.c:913-914 - DEBUG_GTE(BACKUP, 1) DEVICE success.
        BackupPlacement::CopiedNode => engine::trace_make_backup_device(&existing_display),
        // upstream: rsync 3.5.3 backup.c make_backup_inner() - "COPY %s successful."
        BackupPlacement::CopiedFile => engine::trace_make_backup_copy(&existing_display),
    }
    // upstream: backup.c:976-977 - INFO_GTE(BACKUP, 1) "backed up %s to %s".
    let file_rel = existing.strip_prefix(dest_dir).unwrap_or(existing);
    let backup_plain = fast_io::plain_path(backup_path);
    let backup_rel = backup_path.strip_prefix(dest_dir).unwrap_or(&backup_plain);
    logging::info_log!(
        Backup,
        1,
        "backed up {} to {}",
        file_rel.display(),
        backup_rel.display()
    );
}

/// Reports whether `name` already ends with the backup `suffix`.
///
/// upstream: `delete.c:103-107` `is_backup_file()` - a non-empty suffix that
/// matches the trailing bytes of the name, with at least one byte preceding it
/// (`k = strlen(fn) - backup_suffix_len; k > 0 && strcmp(fn+k, suffix) == 0`).
#[cfg(any(unix, windows))]
pub(in crate::receiver::directory) fn is_backup_file(name: &OsStr, suffix: &str) -> bool {
    if suffix.is_empty() {
        return false;
    }
    let name = name.as_encoded_bytes();
    let suffix = suffix.as_bytes();
    name.len() > suffix.len() && name.ends_with(suffix)
}

/// Moves `existing` into its computed backup location, emits the trace, and
/// clears the original path so the caller need not unlink again. Returns `false`
/// for a regular file that was copied: the caller unlinks it, and reports it if that
/// fails.
///
/// Shared by the pre-replace and pre-delete backup callers, which differ only
/// in `prefer_rename`: `generator.c:2959` passes `False` (hard-link first)
/// while `delete.c:325` passes `True` (rename only). Only the hard-link
/// placement leaves the original behind (upstream's copy tier, `ok == 2`); the
/// rename and cross-device copy tiers already free the path.
///
/// upstream: `delete.c:325-342` - `make_backup(fbuf, True)` then, when the copy
/// tier left the original in place (`ok == 2`), `robust_unlink(fbuf)`.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn place_report_and_clear(
    existing: &Path,
    relative_path: &Path,
    dest_dir: &Path,
    backup_dir: Option<&Path>,
    suffix: &OsStr,
    sandbox: Option<&fast_io::DirSandbox>,
    prefer_rename: bool,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> io::Result<bool> {
    let backup_path = engine::compute_backup_path(dest_dir, existing, None, backup_dir, suffix);
    // upstream: backup.c:945-946 reports BOTH operands - `keep_backup failed:
    // %s -> "%s"` over `full_fname(fname)` and the backup destination `buf`.
    // `backup_path` is chosen here and nowhere else, so the failure is tagged
    // with it at the raising site; the reporter cannot recompute it.
    let placement = place_existing_backup(
        existing,
        &backup_path,
        prefer_rename,
        dest_dir,
        backup_dir,
        suffix,
        backup_opts,
        backup_dir_cache,
    )
    .map_err(|e| {
        crate::temp_guard::attach_commit_op_between(
            crate::temp_guard::CommitOp::Backup,
            existing,
            Some(&backup_path),
            e,
        )
    })?;
    report_backup(&placement, existing, &backup_path, dest_dir);
    if matches!(placement, BackupPlacement::Hardlinked) {
        // upstream: delete.c:341-342 - the hard-link tier is upstream's `ok == 2`
        // here: the original survives as a second link and must be unlinked.
        // SEC-1.g: route through the sandbox dirfd when the parent is the root.
        let _ = fast_io::unlink_via_sandbox_or_fallback(
            sandbox,
            dest_dir,
            relative_path,
            existing,
            fast_io::UnlinkFlags::File,
        );
    }
    Ok(!matches!(placement, BackupPlacement::CopiedFile))
}

/// Windows variant of [`place_report_and_clear`]: no dirfd sandbox, so the
/// leftover-original unlink is path-based.
#[cfg(windows)]
fn place_report_and_clear(
    existing: &Path,
    dest_dir: &Path,
    backup_dir: Option<&Path>,
    suffix: &OsStr,
    prefer_rename: bool,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> io::Result<bool> {
    let backup_path = engine::compute_backup_path(dest_dir, existing, None, backup_dir, suffix);
    // upstream: backup.c:945-946 reports BOTH operands - `keep_backup failed:
    // %s -> "%s"` over `full_fname(fname)` and the backup destination `buf`.
    // `backup_path` is chosen here and nowhere else, so the failure is tagged
    // with it at the raising site; the reporter cannot recompute it.
    let placement = place_existing_backup(
        existing,
        &backup_path,
        prefer_rename,
        dest_dir,
        backup_dir,
        suffix,
        backup_opts,
        backup_dir_cache,
    )
    .map_err(|e| {
        crate::temp_guard::attach_commit_op_between(
            crate::temp_guard::CommitOp::Backup,
            existing,
            Some(&backup_path),
            e,
        )
    })?;
    report_backup(&placement, existing, &backup_path, dest_dir);
    if matches!(placement, BackupPlacement::Hardlinked) {
        let _ = fs::remove_file(existing);
    }
    Ok(!matches!(placement, BackupPlacement::CopiedFile))
}

/// Backs up an extraneous destination file before the `--delete` pass unlinks
/// it, applying upstream's `is_backup_file` guard.
///
/// Returns `Ok(true)` when the victim was preserved into the backup area and
/// its original path is now clear (the caller must NOT unlink again); `Ok(false)`
/// when the victim is still there to be unlinked, because no backup applies
/// (`--backup` off, an already-suffixed name with no `--backup-dir`, or nothing at
/// `existing`) or because its backup is a copy; `Err` when the backup mechanism
/// failed, which the caller treats as a failed deletion (upstream `DR_FAILURE`).
///
/// upstream: `delete.c:323-342` - `make_backups > 0 && !(flags & DEL_FOR_BACKUP)
/// && (backup_dir || !is_backup_file(fbuf))` guards `make_backup(fbuf, True)`.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(in crate::receiver::directory) fn backup_victim(
    backup: bool,
    backup_dir: Option<&Path>,
    suffix: &str,
    existing: &Path,
    relative_path: &Path,
    dest_dir: &Path,
    sandbox: Option<&fast_io::DirSandbox>,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> io::Result<bool> {
    if !backup {
        return Ok(false);
    }
    // upstream: delete.c:323 - DEL_FOR_BACKUP is never set on this delete path,
    // so the guard reduces to `backup_dir || !is_backup_file(name)`: a file
    // already ending in the suffix is unlinked directly unless a --backup-dir
    // sends it to the separate directory (no `<name><suffix><suffix>`).
    if backup_dir.is_none()
        && existing
            .file_name()
            .is_some_and(|name| is_backup_file(name, suffix))
    {
        return Ok(false);
    }
    // upstream: backup.c:806 - a vanished source (x_lstat != 0) needs no backup.
    if super::dest_lstat(sandbox, dest_dir, existing, false).is_err() {
        return Ok(false);
    }
    // upstream: delete.c:325 - `make_backup(fbuf, True)`. The delete pass is the
    // `prefer_rename` caller: the victim is renamed into the backup area, so the
    // RENAME trace is emitted and no second link ever exists.
    place_report_and_clear(
        existing,
        relative_path,
        dest_dir,
        backup_dir,
        OsStr::new(suffix),
        sandbox,
        true,
        backup_opts,
        backup_dir_cache,
    )
}

/// Windows variant of [`backup_victim`]: no dirfd sandbox is threaded through.
#[cfg(windows)]
pub(in crate::receiver::directory) fn backup_victim(
    backup: bool,
    backup_dir: Option<&Path>,
    suffix: &str,
    existing: &Path,
    dest_dir: &Path,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> io::Result<bool> {
    if !backup {
        return Ok(false);
    }
    if backup_dir.is_none()
        && existing
            .file_name()
            .is_some_and(|name| is_backup_file(name, suffix))
    {
        return Ok(false);
    }
    if fs::symlink_metadata(existing).is_err() {
        return Ok(false);
    }
    // upstream: delete.c:325 - `make_backup(fbuf, True)`, the rename-only caller.
    place_report_and_clear(
        existing,
        dest_dir,
        backup_dir,
        OsStr::new(suffix),
        true,
        backup_opts,
        backup_dir_cache,
    )
}

/// Names the step of a delete victim whose backup failed with `error`.
/// `victim` is the error of a second look at the victim, if it had one.
///
/// Only a victim that is gone itself counts as already removed. "Not found"
/// alone can mean that the backup directory was removed during the run.
///
/// upstream: rsync 3.5.3 delete.c `delete_item_with_stat()` - `if (error ==
/// ENOENT && do_lstat_at(fbuf, &current) < 0 && errno == ENOENT)`.
#[cfg(any(unix, windows))]
fn failed_backup(error: io::Error, victim: Option<io::Error>) -> DeleteFailure {
    let not_found = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    let step = if not_found(&error) && victim.as_ref().is_some_and(not_found) {
        DeleteStep::Unlink
    } else {
        DeleteStep::MakeBackup
    };
    DeleteFailure::new(step, error)
}

/// Backs up (when configured) then unlinks a single extraneous file victim.
///
/// The shared file-removal step for every `--delete` site: the immediate
/// parallel scan, the deferred `--delete-delay` executor, and the capped
/// serial executor. When the backup took ownership of the victim the direct
/// unlink is skipped.
///
/// A failure names the step that returned it, so the caller can print
/// upstream's `delete_file: make_backup(...)` or `delete_file: unlink(...)`.
///
/// upstream: `delete.c:323-346` - back up under the guard, otherwise unlink.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(in crate::receiver::directory) fn remove_file_victim(
    backup: bool,
    backup_dir: Option<&Path>,
    suffix: &str,
    existing: &Path,
    relative_path: &Path,
    dest_dir: &Path,
    sandbox: Option<&fast_io::DirSandbox>,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> Result<(), DeleteFailure> {
    let backed_up = backup_victim(
        backup,
        backup_dir,
        suffix,
        existing,
        relative_path,
        dest_dir,
        sandbox,
        backup_opts,
        backup_dir_cache,
    )
    .map_err(|error| {
        let victim = super::dest_lstat(sandbox, dest_dir, existing, false);
        failed_backup(error, victim.err())
    })?;
    if backed_up {
        return Ok(());
    }
    fast_io::unlink_via_sandbox_or_fallback(
        sandbox,
        dest_dir,
        relative_path,
        existing,
        fast_io::UnlinkFlags::File,
    )
    .map_err(|error| DeleteFailure::new(DeleteStep::Unlink, error))
}

/// Non-Unix variant of [`remove_file_victim`]: path-based removal, with the
/// backup step wired only on Windows where the mechanism is supported.
#[cfg(not(unix))]
pub(in crate::receiver::directory) fn remove_file_victim(
    backup: bool,
    backup_dir: Option<&std::path::Path>,
    suffix: &str,
    existing: &std::path::Path,
    dest_dir: &std::path::Path,
    backup_opts: &BackupOptions,
    backup_dir_cache: &engine::BackupDirCache,
) -> Result<(), DeleteFailure> {
    #[cfg(windows)]
    {
        let backed_up = backup_victim(
            backup,
            backup_dir,
            suffix,
            existing,
            dest_dir,
            backup_opts,
            backup_dir_cache,
        )
        .map_err(|error| failed_backup(error, fs::symlink_metadata(existing).err()))?;
        if backed_up {
            return Ok(());
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (backup, backup_dir, suffix, dest_dir, backup_opts);
    }
    std::fs::remove_file(existing).map_err(|error| DeleteFailure::new(DeleteStep::Unlink, error))
}

impl ReceiverContext {
    /// Backs up an existing destination entry before it is replaced by a fresh
    /// symlink, FIFO, socket, or device node.
    ///
    /// Returns `Ok(true)` when a backup was made (the original was hard-linked
    /// or renamed into the backup area and its original path is now clear for
    /// the replacement). Returns `Ok(false)` when no backup applies - either
    /// `--backup` is off or nothing exists at `existing` to preserve - or when the
    /// backup is a copy of a regular file; then the caller removes any obstacle
    /// itself. `Err` signals that the
    /// backup mechanism failed; the caller skips creating the replacement,
    /// mirroring upstream `atomic_create` returning 0 when `make_backup` fails.
    ///
    /// This is the backup ARM of the obstacle decision, not the decision
    /// itself: it is reached only from
    /// [`ReceiverContext::make_way_for_replacement`], which has already ruled
    /// out a directory. Upstream's `dir_in_the_way` (`generator.c:2951`) makes
    /// `make_backup` unreachable for a directory in both modes, so calling this
    /// with one would back up something upstream removes.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:2958-2960` - `if (make_backups > 0 && !dir_in_the_way) { if (!make_backup(fname, skip_atomic)) return 0; }`
    #[cfg(unix)]
    pub(in crate::receiver) fn backup_existing_before_replace(
        &self,
        existing: &Path,
        relative_path: &Path,
        dest_dir: &Path,
        sandbox: Option<&fast_io::DirSandbox>,
    ) -> io::Result<bool> {
        if !self.config.flags.backup {
            return Ok(false);
        }
        // upstream: backup.c:806 - x_lstat returns 3 (nothing to keep) when the
        // path is absent; a fresh create needs no backup.
        if fs::symlink_metadata(existing).is_err() {
            return Ok(false);
        }

        // upstream: generator.c:2462 - `make_backup(fname, False)`, so the
        // hard-link tier runs first for a symlink/special replacement.
        let backup_opts = self.backup_options();
        place_report_and_clear(
            existing,
            relative_path,
            dest_dir,
            self.config.backup_dir.as_deref(),
            OsStr::new(self.config.effective_backup_suffix()),
            sandbox,
            false,
            &backup_opts,
            &self.backup_dir_cache,
        )
    }

    /// Windows variant: no dirfd sandbox, so the post-hard-link removal uses a
    /// path-based `remove_file`, matching the Windows symlink-create path.
    #[cfg(windows)]
    pub(in crate::receiver) fn backup_existing_before_replace(
        &self,
        existing: &Path,
        _relative_path: &Path,
        dest_dir: &Path,
    ) -> io::Result<bool> {
        if !self.config.flags.backup {
            return Ok(false);
        }
        if fs::symlink_metadata(existing).is_err() {
            return Ok(false);
        }

        // upstream: generator.c:2462 - `make_backup(fname, False)`.
        let backup_opts = self.backup_options();
        place_report_and_clear(
            existing,
            dest_dir,
            self.config.backup_dir.as_deref(),
            OsStr::new(self.config.effective_backup_suffix()),
            false,
            &backup_opts,
            &self.backup_dir_cache,
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    //! Mechanism-level pins for the non-regular backup: an existing symlink or
    //! FIFO is preserved in the backup area, and the `--debug=BACKUP` trace is
    //! emitted (HLINK where hard-linking the type is supported) and suppressed
    //! below level 1.

    use super::{
        BackupOptions, BackupPlacement, backup_victim, copy_existing_cross_device,
        place_existing_backup, report_backup,
    };
    use crate::config::ServerConfig;
    use crate::receiver::ReceiverContext;
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
    use metadata::MetadataOptions;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::Path;

    fn receiver(config: ServerConfig) -> ReceiverContext {
        let protocol = protocol::ProtocolVersion::try_from(32u8).unwrap();
        let handshake = crate::handshake::HandshakeResult {
            protocol,
            buffered: Vec::new(),
            compat_exchanged: false,
            client_args: None,
            io_timeout: None,
            negotiated_algorithms: None,
            compat_flags: None,
            checksum_seed: 0,
        };
        let config = ServerConfig {
            role: crate::role::ServerRole::Receiver,
            protocol,
            ..config
        };
        ReceiverContext::new_for_test(&handshake, config)
    }

    fn backup_debug_messages() -> Vec<String> {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Backup,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect()
    }

    /// An existing symlink must survive in the backup location with its target
    /// intact. On Linux hard-linking a symlink is supported, so the mechanism
    /// takes the HLINK branch and emits the upstream `make_backup: HLINK` line.
    #[test]
    fn existing_symlink_preserved_in_backup_with_target() {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.backup = 1;
        init(cfg);
        let _ = drain_events();

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let backup = dir.path().join("link~");
        std::os::unix::fs::symlink("original/target", &link).unwrap();

        let placement = place_existing_backup(
            &link,
            &backup,
            false,
            dir.path(),
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .unwrap();

        // On Linux `link(2)` does not dereference a symlink source, so the
        // backup is taken via hard-link and the HLINK trace is guaranteed.
        // upstream: configure.ac:1067 defines CAN_HARDLINK_SYMLINK on Linux.
        #[cfg(target_os = "linux")]
        assert!(
            matches!(placement, BackupPlacement::Hardlinked),
            "Linux must hard-link the symlink backup (HLINK branch)"
        );

        // Backup carries the original target, byte-for-byte.
        assert_eq!(
            fs::read_link(&backup).unwrap(),
            std::path::Path::new("original/target"),
            "backup must preserve the original symlink target"
        );

        // place_existing_backup itself must not emit any trace.
        assert!(
            backup_debug_messages().is_empty(),
            "place_existing_backup must not trace"
        );

        // upstream: backup.c:771-772 / :786-787 - report_backup emits exactly
        // one mechanism trace, HLINK when the symlink was hard-linked.
        report_backup(&placement, &link, &backup, dir.path());
        let expected = match placement {
            BackupPlacement::Hardlinked => {
                format!("make_backup: HLINK {} successful.", link.display())
            }
            BackupPlacement::Renamed => {
                format!("make_backup: RENAME {} successful.", link.display())
            }
            BackupPlacement::CopiedSymlink => {
                format!("make_backup: SYMLINK {} successful.", link.display())
            }
            BackupPlacement::CopiedNode => {
                format!("make_backup: DEVICE {} successful.", link.display())
            }
            BackupPlacement::CopiedFile => {
                format!("make_backup: COPY {} successful.", link.display())
            }
        };
        assert!(
            backup_debug_messages().contains(&expected),
            "missing mechanism trace {expected:?}"
        );
    }

    /// With a session confinement root installed (as a non-chrooted daemon has),
    /// a backup whose parent is a symlink pointing OUTSIDE the root must be
    /// refused (`ELOOP`) and must NOT write through to the outside target. This
    /// is the parent-swap `--backup-dir` leak's write-through, measured directly:
    /// before the confined ladder the hard-link/rename/symlink tiers used plain
    /// path syscalls and followed the swapped parent out of the module.
    ///
    /// upstream: `backup.c:980-994` `make_backup()` under `operator_path_resolve`
    /// -> `syscall.c:289-338` `abspath_outside_confinement()` returns the
    /// resolved leaf as outside the root, so every tier fails `ELOOP`.
    #[test]
    fn confined_backup_refuses_parent_symlink_escaping_the_root() {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("module");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("sub_real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        // The attacker parent: `root/sub` is a symlink pointing outside the
        // module root. It is owned by the test uid (= euid, "trusted" by the
        // ownership walk), so only the confinement-root check can refuse it -
        // exactly the non-chrooted daemon's situation.
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();

        let victim = root.join("sub_real").join("f0");
        std::os::unix::fs::symlink("the/secret/target", &victim).unwrap();
        let backup_path = root.join("sub").join("f0");

        install_local_session(LocalInsecureLinks::default(), Some(root.clone()));
        let result = place_existing_backup(
            &victim,
            &backup_path,
            false,
            &root,
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        );
        // Restore the process-global session before asserting.
        install_local_session(LocalInsecureLinks::default(), None);

        let err = match result {
            Ok(_) => panic!("a parent symlink escaping the root must be refused, not followed"),
            Err(e) => e,
        };
        assert_eq!(
            err.raw_os_error(),
            Some(fast_io::errno::ELOOP),
            "the escape must be refused with ELOOP, got {err}"
        );
        // The load-bearing assertion: nothing was written through the swapped
        // parent into the out-of-module directory.
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "no backup may land outside the confinement root"
        );
    }

    /// Runs `place_existing_backup` for `victim` under a confinement root whose
    /// `sub` is a symlink to an out-of-root directory, backing up to
    /// `root/sub/<rel>`. Returns the result and whether anything landed outside.
    fn backup_through_escaping_parent(
        make_victim: impl FnOnce(&Path),
        rel: &str,
    ) -> (std::io::Result<BackupPlacement>, bool) {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("module");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("sub_real")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        let victim = root.join("sub_real").join("f0");
        make_victim(&victim);

        install_local_session(LocalInsecureLinks::default(), Some(root.clone()));
        let result = place_existing_backup(
            &victim,
            &root.join("sub").join(rel),
            false,
            &root,
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        );
        install_local_session(LocalInsecureLinks::default(), None);
        let leaked = fs::read_dir(&outside).unwrap().next().is_some();
        (result, leaked)
    }

    /// A regular victim takes the link -> rename tiers: both must refuse the
    /// escaping parent, so nothing is renamed out of the module.
    #[test]
    fn confined_backup_of_regular_file_does_not_escape_the_root() {
        let (result, leaked) =
            backup_through_escaping_parent(|v| fs::write(v, b"data").unwrap(), "f0");
        assert!(result.is_err(), "the escaping backup must fail");
        assert!(!leaked, "no backup may land outside the confinement root");
    }

    /// A FIFO victim reaches the copy tier's `do_mknod_at`, which must refuse
    /// the escaping parent rather than create the node outside the module.
    #[test]
    fn confined_backup_of_fifo_does_not_escape_the_root() {
        let (result, leaked) = backup_through_escaping_parent(
            |v| metadata::create_fifo_node_from_parts(v, 0o644, false, false).unwrap(),
            "f0",
        );
        assert!(result.is_err(), "the escaping backup must fail");
        assert!(
            !leaked,
            "no backup node may land outside the confinement root"
        );
    }

    /// A backup whose missing parent sits beneath the escaping symlink must not
    /// have that parent created outside the module.
    ///
    /// upstream: `backup.c:443-475` `get_backup_name` -> `make_path` runs
    /// under the same `operator_path_resolve` window.
    #[test]
    fn confined_backup_does_not_create_parents_outside_the_root() {
        let (result, leaked) = backup_through_escaping_parent(
            |v| std::os::unix::fs::symlink("target", v).unwrap(),
            "deep/f0",
        );
        assert!(result.is_err(), "the escaping parent creation must fail");
        assert!(
            !leaked,
            "no directory may be created outside the confinement root"
        );
    }

    /// Control for the escape test: with NO confinement root (a plain local or
    /// remote-shell receiver), a trusted-owned parent symlink is followed, so
    /// the backup is recreated at its target - the pre-fix behaviour, preserved.
    /// The ownership walk only refuses a FOREIGN-owned component, which this is
    /// not, and with no root there is no location to be outside of.
    #[test]
    fn unconfined_backup_follows_a_trusted_parent_symlink() {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(dest.join("sub_real")).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dest.join("sub")).unwrap();

        let victim = dest.join("sub_real").join("f0");
        std::os::unix::fs::symlink("target", &victim).unwrap();
        let backup_path = dest.join("sub").join("f0");

        install_local_session(LocalInsecureLinks::default(), None);
        let placement = place_existing_backup(
            &victim,
            &backup_path,
            false,
            &dest,
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .expect("with no confinement root the trusted parent symlink is followed");
        let _ = &placement;
        assert_eq!(
            fs::read_link(elsewhere.join("f0")).unwrap(),
            Path::new("target"),
            "the backup is recreated at the followed-through location, as before"
        );
    }

    /// When the hard link fails, a symlink is recreated by the copy tier and
    /// never renamed, even though the rename would succeed.
    ///
    /// upstream: `backup.c:776` - `if (!S_ISREG(stp->st_mode) || ...)
    /// return 0;` skips `do_rename_at` for every non-regular entry.
    #[test]
    fn failed_link_sends_symlink_to_copy_tier_not_rename() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        let backup = dir.path().join("victim~");
        std::os::unix::fs::symlink("target", &victim).unwrap();
        let _force = super::ForceLinkErrno::new(fast_io::errno::EXDEV);
        let placement = place_existing_backup(
            &victim,
            &backup,
            false,
            dir.path(),
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .expect("the copy tier must place the backup");
        assert!(
            matches!(placement, BackupPlacement::CopiedSymlink),
            "a non-regular entry must not be renamed after a failed link"
        );
        assert_eq!(fs::read_link(&backup).unwrap(), Path::new("target"));
    }

    /// A non-EXDEV rename failure must still recreate the victim at the backup
    /// name through the copy tier, not abort the backup.
    ///
    /// upstream: `backup.c:847-872` - `make_backup_inner()` falls back to the
    /// copy tier whenever `link_or_rename()` returns 0, whatever the errno.
    #[test]
    fn non_exdev_rename_failure_recreates_symlink_via_copy_tier() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        let backup = dir.path().join("victim~");
        std::os::unix::fs::symlink("the/secret/target", &victim).unwrap();
        // ENOENT is a plain, non-cross-device failure: with an EXDEV-only
        // guard this returns Err and no backup node is created.
        let _force = super::ForceRenameErrno::new(fast_io::errno::ENOENT);
        let placement = super::rename_or_copy_existing(&victim, &backup, &BackupOptions::default())
            .expect("a non-EXDEV rename failure must fall back to the copy tier");
        assert!(
            matches!(placement, BackupPlacement::CopiedSymlink),
            "the copy tier must recreate the victim as a symlink"
        );
        assert_eq!(
            fs::read_link(&backup).unwrap(),
            Path::new("the/secret/target"),
            "the recreated backup symlink must carry the victim's target"
        );
        assert!(
            fs::symlink_metadata(&victim).is_err(),
            "the copy tier must unlink the original once the backup is recreated"
        );
    }
    /// An existing FIFO must survive in the backup location as a FIFO.
    #[test]
    fn existing_fifo_preserved_in_backup() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let backup = dir.path().join("pipe~");
        // mkfifo via metadata's safe wrapper needs no privilege.
        metadata::create_fifo_node_from_parts(&fifo, 0o644, false, false).unwrap();

        place_existing_backup(
            &fifo,
            &backup,
            false,
            dir.path(),
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&backup).unwrap().file_type().is_fifo(),
            "backup of a FIFO must itself be a FIFO"
        );
    }

    /// The `--backup --delete` caller passes `prefer_rename = true`, so the
    /// hard-link tier must be skipped entirely and the victim renamed into the
    /// backup area: the mechanism is RENAME, the trace says RENAME, and the
    /// original path is already free (no link+unlink window).
    ///
    /// Inode identity does not discriminate here - a same-filesystem rename and
    /// a hard link both leave the pre-image inode at the backup name - so the
    /// assertion is on the emitted mechanism, which is the observable upstream
    /// difference (`make_backup: RENAME` vs `make_backup: HLINK`).
    ///
    /// upstream: delete.c:325 `make_backup(fbuf, True)` -> backup.c:761
    /// `if (!prefer_rename)` skips `do_link_at`, so `do_rename_at` reports
    /// "make_backup: RENAME %s successful." (backup.c:786-787).
    #[test]
    fn prefer_rename_skips_hard_link_tier() {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.backup = 1;
        init(cfg);
        let _ = drain_events();

        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("extraneous");
        let backup = dir.path().join("extraneous~");
        fs::write(&victim, b"victim payload").unwrap();

        let placement = place_existing_backup(
            &victim,
            &backup,
            true,
            dir.path(),
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .unwrap();

        assert!(
            matches!(placement, BackupPlacement::Renamed),
            "prefer_rename must take the RENAME branch, never HLINK"
        );
        assert!(
            fs::symlink_metadata(&victim).is_err(),
            "the rename must free the victim path outright"
        );
        assert_eq!(fs::read(&backup).unwrap(), b"victim payload");

        report_backup(&placement, &victim, &backup, dir.path());
        assert!(
            backup_debug_messages().contains(&format!(
                "make_backup: RENAME {} successful.",
                victim.display()
            )),
            "the delete-pass backup must trace RENAME, not HLINK"
        );
    }

    /// Control for [`prefer_rename_skips_hard_link_tier`]: the same fixture with
    /// `prefer_rename = false` (the `generator.c:2959` pre-replace caller) takes
    /// the hard-link tier instead, proving the flag - not the file type or the
    /// filesystem - is what selects the mechanism.
    ///
    /// upstream: backup.c:771-772 - `do_link_at` success emits
    /// "make_backup: HLINK %s successful." and returns 2, leaving the original
    /// in place for the caller to replace.
    #[test]
    fn hard_link_tier_traces_hlink_for_regular_file() {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.backup = 1;
        init(cfg);
        let _ = drain_events();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("regular");
        let backup = dir.path().join("regular~");
        fs::write(&file, b"pre-image").unwrap();

        let placement = place_existing_backup(
            &file,
            &backup,
            false,
            dir.path(),
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .unwrap();

        assert!(
            matches!(placement, BackupPlacement::Hardlinked),
            "a same-filesystem regular file must hard-link (HLINK branch)"
        );
        assert!(
            fs::symlink_metadata(&file).is_ok(),
            "the hard-link tier must leave the original in place (upstream ok == 2)"
        );

        report_backup(&placement, &file, &backup, dir.path());
        assert!(
            backup_debug_messages().contains(&format!(
                "make_backup: HLINK {} successful.",
                file.display()
            )),
            "the pre-replace backup must trace HLINK"
        );
    }

    /// A cross-device backup of an existing symlink must succeed via the copy
    /// tier: the link is recreated at the backup path with its target intact
    /// and the original is unlinked, mirroring upstream's `do_symlink_at`
    /// fallback when neither hard-link nor rename can cross the filesystem.
    ///
    /// upstream: backup.c:919-923 make_backup() SYMLINK copy tier.
    #[test]
    fn cross_device_symlink_recreated_at_backup() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link");
        let backup = dir.path().join("link~");
        std::os::unix::fs::symlink("original/target", &link).unwrap();

        let placement = copy_existing_cross_device(&link, &backup).unwrap();
        assert!(matches!(placement, BackupPlacement::CopiedSymlink));

        assert_eq!(
            fs::read_link(&backup).unwrap(),
            std::path::Path::new("original/target"),
            "recreated backup must preserve the symlink target"
        );
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "original symlink must be unlinked after the copy tier"
        );
    }

    /// A cross-device backup of an existing FIFO must succeed via the copy
    /// tier: the node is recreated at the backup path as a FIFO and the
    /// original is unlinked (upstream `do_mknod_at` IS_SPECIAL branch).
    ///
    /// upstream: backup.c:911-914 make_backup() DEVICE copy tier.
    #[test]
    fn cross_device_fifo_recreated_at_backup() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let backup = dir.path().join("pipe~");
        metadata::create_fifo_node_from_parts(&fifo, 0o644, false, false).unwrap();

        let placement = copy_existing_cross_device(&fifo, &backup).unwrap();
        assert!(matches!(placement, BackupPlacement::CopiedNode));

        assert!(
            fs::symlink_metadata(&backup).unwrap().file_type().is_fifo(),
            "recreated backup of a FIFO must itself be a FIFO"
        );
        assert!(
            fs::symlink_metadata(&fifo).is_err(),
            "original FIFO must be unlinked after the copy tier"
        );
    }

    /// WHY: a rename cannot reach a `--backup-dir` on another filesystem, and some
    /// filesystems know no rename at all. The file that is deleted has to be copied
    /// then, or it is neither saved nor deleted.
    ///
    /// upstream: rsync 3.5.3 backup.c `make_backup_inner()` returns 2 for a copy,
    /// and delete.c `delete_item_with_stat()` unlinks the file.
    #[test]
    fn a_deleted_file_that_cannot_be_renamed_is_copied_to_the_backup_dir() {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.backup = 1;
        init(cfg);
        let _ = drain_events();

        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        for errno in [fast_io::errno::EXDEV, fast_io::errno::ENOSYS] {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("dest");
            let backup_dir = dir.path().join("bak");
            let victim = dest.join("gone");
            fs::create_dir(&dest).unwrap();
            fs::write(&victim, b"old data").unwrap();
            fs::File::options()
                .write(true)
                .open(&victim)
                .and_then(|file| file.set_modified(old))
                .unwrap();
            fs::set_permissions(&victim, fs::Permissions::from_mode(0o604)).unwrap();
            let _force = super::ForceRenameErrno::new(errno);

            super::remove_file_victim(
                true,
                Some(&backup_dir),
                "",
                &victim,
                Path::new("gone"),
                &dest,
                None,
                &BackupOptions {
                    metadata: MetadataOptions::new().preserve_times(true),
                    fsync: true,
                },
                &engine::BackupDirCache::default(),
            )
            .unwrap_or_else(|failure| panic!("rename error {errno}: {failure:?}"));

            let backup = backup_dir.join("gone");
            let meta = fs::metadata(&backup).unwrap();
            assert_eq!(fs::read(&backup).unwrap(), b"old data");
            assert_eq!(meta.permissions().mode() & 0o7777, 0o604);
            assert_eq!(meta.modified().unwrap(), old);
            assert!(!victim.exists(), "a backed up file is deleted");
            assert_eq!(
                backup_debug_messages(),
                [format!(
                    "make_backup: COPY {} successful.",
                    victim.display()
                )]
            );
        }
    }

    /// WHY: until its copy is complete the old file is the only one there is, so
    /// a copy that fails must leave it in place.
    ///
    /// upstream: rsync 3.5.3 backup.c `make_backup_inner()` - `keep_backup failed`.
    #[test]
    fn a_deleted_file_stays_when_the_copy_to_its_backup_fails() {
        use super::super::delete_failure::DeleteStep;
        use crate::temp_guard::{CommitOp, commit_op_destination, commit_op_failure};

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let backup_dir = dir.path().join("bak");
        let victim = dest.join("gone");
        let backup = backup_dir.join("gone");
        fs::create_dir(&dest).unwrap();
        fs::write(&victim, b"precious").unwrap();
        // No user can unlink a directory, not even root.
        fs::create_dir_all(&backup).unwrap();
        let _force = super::ForceRenameErrno::new(fast_io::errno::EXDEV);

        let failure = super::remove_file_victim(
            true,
            Some(&backup_dir),
            "",
            &victim,
            Path::new("gone"),
            &dest,
            None,
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .expect_err("the backup cannot be written");

        assert_eq!(fs::read(&victim).unwrap(), b"precious");
        assert_eq!(failure.step, DeleteStep::MakeBackup);
        assert_eq!(
            commit_op_failure(&failure.error),
            Some((CommitOp::BackupCopy, victim.as_path()))
        );
        assert_eq!(
            commit_op_destination(&failure.error),
            Some(backup.as_path())
        );
    }

    /// WHY: a symlink that replaces a regular file takes the same way to a
    /// `--backup-dir` on another filesystem, and the name must be free afterwards.
    #[test]
    fn a_file_replaced_by_a_symlink_is_copied_to_another_filesystem() {
        use super::super::obstacle::MakeWayFor;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let backup_dir = dir.path().join("bak");
        let old = dest.join("name");
        fs::create_dir(&dest).unwrap();
        fs::write(&old, b"old data").unwrap();
        let mut config = ServerConfig {
            backup_dir: Some(backup_dir.clone()),
            ..Default::default()
        };
        config.flags.backup = true;
        let ctx = receiver(config);
        let _link = super::ForceLinkErrno::new(fast_io::errno::EXDEV);
        let _rename = super::ForceRenameErrno::new(fast_io::errno::EXDEV);

        ctx.make_way_for_replacement(
            &mut Vec::<u8>::new(),
            &old,
            Path::new("name"),
            &dest,
            None,
            MakeWayFor::Symlink,
        )
        .expect("the name is free for the symlink");

        assert_eq!(fs::read(backup_dir.join("name")).unwrap(), b"old data");
        assert!(!old.exists());
    }

    /// WHY: the receiver merges the client's `--chmod` with the module's `incoming
    /// chmod`. Only the second may change the mode of a backup.
    #[test]
    fn a_backup_gets_the_modules_chmod_and_not_the_clients() {
        let incoming = metadata::ChmodModifiers::parse("g-r").unwrap();
        let ctx = receiver(ServerConfig {
            chmod: Some(metadata::ChmodModifiers::parse("a+rw").unwrap()),
            daemon_incoming_chmod: Some(incoming.clone()),
            ..Default::default()
        });

        let transfer = ctx.build_metadata_options();
        assert_ne!(transfer.chmod(), Some(&incoming));
        let backup = transfer.for_backup();
        assert_eq!(backup.chmod(), Some(&incoming));
    }

    /// Level 0 must suppress the mechanism trace entirely.
    #[test]
    fn debug_backup_level_zero_suppresses_trace() {
        let cfg = VerbosityConfig::default();
        init(cfg);
        let _ = drain_events();

        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("l");
        let backup = dir.path().join("l~");
        std::os::unix::fs::symlink("t", &link).unwrap();

        let placement = place_existing_backup(
            &link,
            &backup,
            false,
            dir.path(),
            None,
            OsStr::new("~"),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        )
        .unwrap();
        report_backup(&placement, &link, &backup, dir.path());

        assert!(
            backup_debug_messages().is_empty(),
            "debug=BACKUP level 0 must suppress the mechanism trace"
        );
    }

    /// Under `--backup-dir`, a non-regular (symlink) victim whose backup
    /// subdirectory does not yet exist in the backup tree routes through
    /// upstream's `copy_valid_path` (backup.c:518-528 `get_backup_name` ->
    /// :360-481 `copy_valid_path`), so the freshly-created subdirectory inherits
    /// the corresponding destination directory's mode rather than the umask
    /// default. Before the fix, `place_existing_backup` created the parent with
    /// a bare `create_dir_all`, leaving it at umask perms; this test pins the
    /// attribute-inheritance contract.
    ///
    /// upstream: backup.c:426-460 - after `do_mkdir_at` each new subdir gets
    /// `x_stat(rel) + make_file + set_file_attrs`, copying the source dir mode.
    #[test]
    fn backup_dir_new_subdir_inherits_dest_dir_mode() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let sub = dest.join("sub");
        fs::create_dir_all(&sub).unwrap();
        // Distinctive, non-umask-default mode the backup subdir must inherit.
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();

        // Backup root does not exist yet, so its "sub" element is created fresh
        // by copy_valid_path and must inherit dest/sub's 0700.
        let backup_root = dir.path().join("bak");
        let victim = sub.join("link");
        std::os::unix::fs::symlink("target", &victim).unwrap();

        // upstream: backup.c:459 set_file_attrs honours the transfer's
        // preserve-* policy; here only permissions are preserved.
        let opts = BackupOptions {
            metadata: MetadataOptions::new().preserve_permissions(true),
            fsync: false,
        };
        // With --backup-dir the suffix is empty (backup.c:487 vs :510).
        let backup_path = engine::compute_backup_path(
            &dest,
            &victim,
            None,
            Some(backup_root.as_path()),
            OsStr::new(""),
        );

        let placement = place_existing_backup(
            &victim,
            &backup_path,
            false,
            &dest,
            Some(backup_root.as_path()),
            OsStr::new("~"),
            &opts,
            &engine::BackupDirCache::default(),
        )
        .unwrap();

        // The symlink is preserved into the backup area (Linux hard-links it).
        #[cfg(target_os = "linux")]
        assert!(matches!(placement, BackupPlacement::Hardlinked));
        let _ = &placement;
        assert_eq!(
            fs::read_link(&backup_path).unwrap(),
            Path::new("target"),
            "backup must preserve the symlink target"
        );

        let created_sub = backup_root.join("sub");
        let mode = fs::symlink_metadata(&created_sub)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o700,
            "new --backup-dir subdirectory must inherit the dest dir mode, not umask default"
        );
    }

    /// Under `--backup-dir`, a non-directory obstruction sitting where a backup
    /// subdirectory must go is cleared and recreated as a directory, mirroring
    /// upstream `validate_backup_dir` (backup.c:329-348), where a non-directory
    /// triggers `delete_item(...DEL_FOR_BACKUP|DEL_RECURSE)`. Before the fix the
    /// bare `create_dir_all` surfaced `NotADirectory` and aborted the backup.
    ///
    /// upstream: backup.c:329-348 / :412-424 - the obstruction is removed so the
    /// element can be recreated via `do_mkdir_at`.
    #[test]
    fn backup_dir_nondir_obstruction_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let sub = dest.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let backup_root = dir.path().join("bak");
        fs::create_dir_all(&backup_root).unwrap();
        // Plant a regular file where the "sub" backup subdirectory must live.
        fs::write(backup_root.join("sub"), b"obstruction").unwrap();

        let victim = sub.join("link");
        std::os::unix::fs::symlink("target", &victim).unwrap();

        let opts = BackupOptions {
            metadata: MetadataOptions::new().preserve_permissions(true),
            fsync: false,
        };
        let backup_path = engine::compute_backup_path(
            &dest,
            &victim,
            None,
            Some(backup_root.as_path()),
            OsStr::new(""),
        );

        // Must not fail with NotADirectory: the obstruction is cleared first.
        place_existing_backup(
            &victim,
            &backup_path,
            false,
            &dest,
            Some(backup_root.as_path()),
            OsStr::new("~"),
            &opts,
            &engine::BackupDirCache::default(),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(backup_root.join("sub"))
                .unwrap()
                .is_dir(),
            "the non-directory obstruction must be replaced by a directory"
        );
        assert_eq!(
            fs::read_link(&backup_path).unwrap(),
            Path::new("target"),
            "backup must land inside the recreated directory"
        );
    }

    /// The `--delete` pre-delete backup path (`backup_victim` ->
    /// `place_report_and_clear`, upstream delete.c:325 `make_backup(fbuf, True)`)
    /// routes a non-regular victim's `--backup-dir` parents through the same
    /// `copy_valid_path` attribute inheritance: a freshly-created backup
    /// subdirectory inherits the destination directory's mode, and the victim is
    /// renamed into it (prefer_rename), freeing the original path.
    ///
    /// upstream: delete.c:325 -> backup.c:518-528 get_backup_name ->
    /// copy_valid_path (backup.c:426-460 set_file_attrs).
    #[test]
    fn delete_backup_dir_new_subdir_inherits_dest_dir_mode() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let sub = dest.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o750)).unwrap();

        let backup_root = dir.path().join("bak");
        let victim = sub.join("gone");
        std::os::unix::fs::symlink("was-here", &victim).unwrap();

        let opts = BackupOptions {
            metadata: MetadataOptions::new().preserve_permissions(true),
            fsync: false,
        };
        let backed_up = backup_victim(
            true,
            Some(backup_root.as_path()),
            "", // --backup-dir uses an empty suffix
            &victim,
            Path::new("sub/gone"),
            &dest,
            None,
            &opts,
            &engine::BackupDirCache::default(),
        )
        .unwrap();
        assert!(
            backed_up,
            "the victim must be preserved into the backup area"
        );

        // prefer_rename frees the original path outright (no link+unlink window).
        assert!(
            fs::symlink_metadata(&victim).is_err(),
            "the delete-pass rename must free the victim path"
        );

        let backup_path = backup_root.join("sub").join("gone");
        assert_eq!(
            fs::read_link(&backup_path).unwrap(),
            Path::new("was-here"),
            "the renamed backup must preserve the symlink target"
        );
        let mode = fs::symlink_metadata(backup_root.join("sub"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o750,
            "the --delete --backup-dir subdir must inherit the dest dir mode"
        );
    }
    /// upstream: backup.c:767 - the vanished-source probe is `x_lstat` beneath
    /// the destination. A victim that exists in the pinned tree must never be
    /// reported as vanished just because the destination path string now
    /// resolves through a swapped root to a directory where it is absent: the
    /// delete pass would then unlink it with no backup taken.
    #[test]
    fn delete_backup_probes_the_victim_beneath_the_pinned_destination() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let dest = base.join("dest");
        let pinned = base.join("dest.pinned");
        let outside = base.join("outside");
        fs::create_dir(&dest).unwrap();
        fs::create_dir(&outside).unwrap();
        let sandbox = fast_io::DirSandbox::open_root(&dest).expect("sandbox");
        fs::rename(&dest, &pinned).unwrap();
        std::os::unix::fs::symlink(&outside, &dest).unwrap();
        fs::write(pinned.join("gone"), b"pre-delete bytes").unwrap();

        let result = backup_victim(
            true,
            None,
            "~",
            &dest.join("gone"),
            Path::new("gone"),
            &dest,
            Some(&sandbox),
            &BackupOptions::default(),
            &engine::BackupDirCache::default(),
        );

        assert!(
            !matches!(result, Ok(false)),
            "a victim present in the pinned tree must not be reported as vanished"
        );
        assert!(
            pinned.join("gone").exists() || pinned.join("gone~").exists(),
            "the pinned victim must survive or be backed up, never lost"
        );
        assert!(!outside.join("gone~").exists());
    }
    /// An attacker-owned symlink swapped in for a `--backup-dir` component
    /// between two backups must not receive one: the next backup finds that its
    /// parent is no directory, removes the symlink and makes the directory
    /// again. Planting a symlink owned by another uid needs root; as any other
    /// user the cell reports the skip.
    ///
    /// upstream: rsync 3.5.3 backup.c `copy_valid_path()`.
    #[test]
    fn swapped_backup_subdir_is_replaced_not_written_through() {
        if !rustix::process::geteuid().is_root() {
            eprintln!("skipped: planting a symlink owned by another uid needs root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let backup_dir = dir.path().join("backup");
        let outside = dir.path().join("outside");
        fs::create_dir_all(dest.join("sub")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(dest.join("sub/first"), b"first").unwrap();
        fs::write(dest.join("sub/file"), b"old").unwrap();
        std::os::unix::fs::symlink("old-target", dest.join("sub/link")).unwrap();
        let session = engine::BackupDirCache::default();
        let backup = |name: &str| {
            place_existing_backup(
                &dest.join("sub").join(name),
                &backup_dir.join("sub").join(name),
                false,
                &dest,
                Some(&backup_dir),
                OsStr::new("~"),
                &BackupOptions::default(),
                &session,
            )
        };
        backup("first").expect("the first backup validates backup/sub");
        let sub = backup_dir.join("sub");
        fs::rename(&sub, backup_dir.join(".real")).unwrap();
        std::os::unix::fs::symlink(&outside, &sub).unwrap();
        std::os::unix::fs::lchown(&sub, Some(65534), Some(65534)).unwrap();
        for name in ["file", "link"] {
            if let Err(error) = backup(name) {
                panic!("{name}: the backup must land in a new directory: {error}");
            }
            assert!(
                fs::symlink_metadata(sub.join(name)).is_ok(),
                "{name}: the backup must be in the backup directory"
            );
        }
        assert!(
            fs::symlink_metadata(&sub).unwrap().is_dir(),
            "the swapped symlink must be gone"
        );
        assert_eq!(
            fs::read_dir(&outside).unwrap().count(),
            0,
            "nothing may be written through the swapped symlink"
        );
    }

    /// Another program can remove a backup directory between two deletions.
    /// The second victim still needs a backup, so the directory is made again.
    ///
    /// upstream: rsync 3.5.3 backup.c `copy_valid_path()` looks at the parent
    /// directory for every backup.
    #[test]
    fn delete_backup_makes_a_removed_backup_subdir_again() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let backup_dir = dir.path().join("bak");
        fs::create_dir_all(dest.join("d")).unwrap();
        let session = engine::BackupDirCache::default();
        let delete = |name: &str| {
            let relative = Path::new("d").join(name);
            fs::write(dest.join(&relative), name).unwrap();
            super::remove_file_victim(
                true,
                Some(&backup_dir),
                "",
                &dest.join(&relative),
                &relative,
                &dest,
                None,
                &BackupOptions::default(),
                &session,
            )
        };

        delete("a").expect("the first deletion makes bak/d");
        fs::rename(backup_dir.join("d"), dir.path().join("moved")).unwrap();
        delete("x").expect("the second deletion makes bak/d again");

        assert_eq!(fs::read(backup_dir.join("d/x")).unwrap(), b"x");
        assert!(!dest.join("d/x").exists());
    }

    /// "Not found" from the backup side leaves the victim in place, so it must
    /// be reported as a failed backup with its own reason, not pass for a
    /// victim that was already gone.
    ///
    /// upstream: rsync 3.5.3 delete.c `delete_item_with_stat()`.
    #[test]
    fn a_missing_backup_side_does_not_pass_for_a_vanished_victim() {
        use super::super::delete_failure::{DeleteStep, DeleteVerdict, classify};
        use super::failed_backup;

        let missing = || std::io::Error::from_raw_os_error(fast_io::errno::ENOENT);

        let failure = failed_backup(missing(), None);
        assert_eq!(failure.step, DeleteStep::MakeBackup);
        assert_eq!(classify(&failure), DeleteVerdict::Failed);
        assert_eq!(
            logging::upstream_errno_text(&failure.error),
            "No such file or directory (2)"
        );

        let vanished = failed_backup(missing(), Some(missing()));
        assert_eq!(classify(&vanished), DeleteVerdict::Vanished);
    }

    /// With `--backup-dir` and a suffix the backup of `a` can have the name of
    /// the directory that holds the backups of `a.d/`. Neither may replace the
    /// other: the older backup, the victim and the reason all have to stay.
    ///
    /// upstream: rsync 3.5.3 backup.c `backup_suffix_collision()`.
    #[test]
    fn a_name_that_is_both_directory_and_suffixed_backup_is_refused() {
        use crate::temp_guard::{CommitOp, commit_op_failure};

        for (victim, taken, older) in [
            ("a", "a.d", "a.d/x.d"), // a directory where the backup goes
            ("a.d/x", "a.d", "a.d"), // a backup where the directory goes
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (dest, bak) = (dir.path().join("dest"), dir.path().join("bak"));
            for file in [dest.join(victim), bak.join(older)] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, b"data").unwrap();
            }

            let failure = super::remove_file_victim(
                true,
                Some(&bak),
                ".d",
                &dest.join(victim),
                Path::new(victim),
                &dest,
                None,
                &BackupOptions::default(),
                &engine::BackupDirCache::default(),
            )
            .expect_err("the backup name is taken");

            assert_eq!(
                commit_op_failure(&failure.error),
                Some((CommitOp::BackupCollision, bak.join(taken).as_path()))
            );
            assert_eq!(fs::read(bak.join(older)).unwrap(), b"data", "{older}");
            assert_eq!(fs::read(dest.join(victim)).unwrap(), b"data", "{victim}");
        }
    }
}
