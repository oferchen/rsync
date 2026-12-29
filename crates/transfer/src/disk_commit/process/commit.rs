//! Commit path for the disk commit thread: backup, atomic rename, inplace
//! truncation, cross-device fallback, and partial-file retention.
//!
//! Mirrors upstream `receiver.c` finalization and `cleanup.c` partial
//! handling. Rename uses io_uring `IORING_OP_RENAMEAT` when available, falling
//! back to `std::fs::rename` with a copy+remove EXDEV path
//! (`util1.c:robust_rename()`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use engine::{
    CleanupManager, compute_backup_path, copy_pre_image_to_backup, create_backup_dir_parents,
    refuse_backup_over_directory, trace_make_backup_copy, trace_make_backup_hlink,
    trace_make_backup_rename,
};

use crate::pipeline::messages::{BackupNotice, BeginMessage};
use crate::temp_guard::TempFileGuard;

use super::super::config::{BackupConfig, BackupEnv, DiskCommitConfig, PartialMode};

/// Sparse finalization carried from the write pass.
///
/// upstream: `fileio.c:50` `sparse_end()` - truncate the file to its logical
/// length (leaving the trailing region a hole) and punch the in-basis zero
/// runs so an `--inplace` update does not retain stale bytes.
pub(super) struct SparseFinalize {
    /// Logical end offset for `set_len` (`ftruncate`).
    pub(super) logical_len: u64,
    /// Absolute `(start, len)` ranges to punch out of the destination.
    pub(super) holes: Vec<(u64, u64)>,
}

/// Truncates `target` to the sparse logical length and punches its in-basis
/// zero runs. Runs before the file is put into place.
///
/// upstream: `fileio.c:50` `sparse_end()` runs inside `receive_data()` BEFORE
/// `receiver.c` calls `finish_transfer()` -> `set_file_attrs()`. Both `set_len`
/// (ftruncate) and `punch_hole` (fallocate) update the file mtime, so this must
/// run before the timestamp is applied or the just-set mtime is clobbered. The
/// temp+rename callers invoke it directly for that reason; the inplace branch
/// of `commit_file` re-applies metadata afterwards.
pub(super) fn finalize_sparse(
    env: BackupEnv<'_>,
    target: &Path,
    sparse: &SparseFinalize,
) -> io::Result<()> {
    finalize_sparse_file(&mut open_dest_for_write(env, target)?, sparse)
}

/// [`finalize_sparse`] on an already open handle.
pub(super) fn finalize_sparse_file(file: &mut fs::File, sparse: &SparseFinalize) -> io::Result<()> {
    file.set_len(sparse.logical_len)?;
    for &(pos, len) in &sparse.holes {
        fast_io::punch_hole(file, pos, len)?;
    }
    Ok(())
}

/// Opens an existing destination entry for writing, anchored beneath the
/// destination sandbox when `path` lies inside the destination tree.
///
/// upstream: syscall.c:4416-4433 held_dfd_for()
#[cfg(unix)]
pub(super) fn open_dest_for_write(env: BackupEnv<'_>, path: &Path) -> io::Result<fs::File> {
    match env.anchor(path) {
        Some((sandbox, dest_dir, relative)) => {
            fast_io::open_write_via_sandbox_or_fallback(Some(sandbox), dest_dir, relative, path)
        }
        None => fs::OpenOptions::new().write(true).open(path),
    }
}

#[cfg(not(unix))]
pub(super) fn open_dest_for_write(_env: BackupEnv<'_>, path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new().write(true).open(path)
}

/// Stats `path` beneath the destination sandbox when it lies inside the
/// destination tree, following a leaf symlink when `follow` is set.
#[cfg(unix)]
fn dest_stat(env: BackupEnv<'_>, path: &Path, follow: bool) -> io::Result<fast_io::EntryMetadata> {
    let (sandbox, dest_dir, relative) = env
        .anchor(path)
        .map_or((None, path, Path::new("")), |(s, d, r)| (Some(s), d, r));
    if follow {
        fast_io::stat_via_sandbox_or_fallback(sandbox, dest_dir, relative, path)
    } else {
        fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, relative, path)
    }
}

/// `Path::exists` resolved beneath the destination sandbox.
#[cfg(unix)]
fn dest_exists(env: BackupEnv<'_>, path: &Path) -> bool {
    dest_stat(env, path, true).is_ok()
}

#[cfg(not(unix))]
fn dest_exists(_env: BackupEnv<'_>, path: &Path) -> bool {
    path.exists()
}

/// Whether the entry at `path` itself, not a symlink target, is a regular file.
#[cfg(unix)]
fn dest_is_regular(env: BackupEnv<'_>, path: &Path) -> bool {
    dest_stat(env, path, false).is_ok_and(|m| m.is_file())
}

#[cfg(not(unix))]
fn dest_is_regular(_env: BackupEnv<'_>, path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Commit result indicating whether a cross-device copy occurred and
/// whether the file was staged to the partial dir for delayed updates.
pub(super) struct CommitOutcome {
    /// True when a cross-device copy was needed (EXDEV fallback).
    pub(super) was_copy: bool,
    /// When `--delay-updates` staged the file to `.~tmp~`, holds the
    /// staging path. `None` for immediate commits and inplace writes.
    pub(super) delayed_path: Option<PathBuf>,
    /// Destination-relative paths recorded when `--backup` renamed an
    /// existing file. Propagated to the main thread via `CommitResult`
    /// so the upstream `INFO_GTE(BACKUP, 1)` notice can be emitted by the
    /// thread whose `VerbosityConfig` carries the user's `--info=backup`.
    pub(super) backup_notice: Option<BackupNotice>,
}

/// Performs backup, atomic rename, and inplace truncation after writing.
///
/// When `delay_updates` is true and the file uses temp+rename, stages the
/// file to `.~tmp~/<filename>` in the same parent directory instead of
/// renaming to the final destination. The caller reports the staging path
/// back so the receiver can perform a bulk rename sweep at phase 2.
///
/// When io_uring is available (Linux 5.11+ with `IORING_OP_RENAMEAT`), the
/// temp-file rename is submitted as an io_uring SQE instead of a synchronous
/// `rename(2)` syscall. Falls back to `std::fs::rename` on all other
/// platforms or when the kernel lacks the opcode.
///
/// # Upstream Reference
///
/// - `receiver.c:1462-1491`: delay_updates stages to partial dir
/// - `receiver.c:746-783`: `handle_delayed_updates()` bulk rename
pub(super) fn commit_file(
    begin: &BeginMessage,
    config: &DiskCommitConfig,
    cleanup_guard: &mut TempFileGuard,
    needs_rename: bool,
    bytes_written: u64,
    sparse_final: Option<SparseFinalize>,
) -> io::Result<CommitOutcome> {
    // upstream: fileio.c:50 sparse_end() - the temp+rename path truncates and
    // punches the temp file in the caller BEFORE applying metadata, so the
    // ftruncate/punch cannot re-stamp the mtime that set_file_attrs applied.
    // The inplace path finalizes in its dedicated branch below (after any
    // backup), then the caller re-applies metadata to the destination.

    // upstream: backup.c:make_backup() - rename existing file before overwrite.
    // With delay_updates, backup happens during the sweep, not here.
    //
    // The inplace case is deliberately excluded: under --inplace the destination
    // inode is rewritten in place, so a rename-to-backup here would move the very
    // file we already overwrote (its pre-transfer contents are gone by commit).
    // Upstream instead COPIES the pre-image aside BEFORE the inplace rewrite
    // (generator.c:2763 on the whole-file branch, generator.c:2806-2825 on the
    // delta branch, which also retags the basis FNAMECMP_BACKUP); oc mirrors
    // the delta branch in `find_basis_file_with_config` and the whole-file
    // branch in `process_file` / `process_whole_file` via `make_backup_copy`
    // prior to the first write.
    let backup_notice = if !config.delay_updates && !begin.is_inplace {
        if let Some(ref backup_config) = config.backup {
            // `make_backup` tags its own failures with CommitOp::Backup AND the
            // backup destination it chose; re-wrapping here would nest a second
            // payload and hide that destination from the reporter's downcast.
            make_backup(&begin.file_path, backup_config, config.backup_env())?
        } else {
            None
        }
    } else {
        None
    };

    if needs_rename
        && config.delay_updates
        && let Some(staging_path) = delay_updates_staging_path(config, &begin.file_path)
    {
        // upstream: util1.c:1735-1747 handle_partial_dir(..., PDIR_CREATE)
        // creates the partial directory before moving the temp into it,
        // and clears a non-directory standing at that name first
        // (:1740-1745). Without the clear, `create_dir_all` reports
        // `AlreadyExists` for that shape and the `?` fails the whole
        // transfer where upstream unlinks the obstruction and proceeds -
        // measured against real 3.5.1 over a daemon push, which exits 0.
        //
        // The create goes through [`create_dir_all_sandboxed`], the same
        // helper the `--backup-dir` parent already uses, rather than a bare
        // `std::fs::create_dir_all`. `.~tmp~` is a single component beneath
        // `dest_dir`, so that helper reduces it to one `mkdirat` anchored on
        // the destination sandbox. A bare `create_dir_all` reaches glibc's
        // `mkdir()` wrapper, which lowers to the legacy `mkdir(2)` on
        // x86_64 - a syscall the daemon worker's seccomp allowlist
        // deliberately omits in favour of the `*at` variants. MEASURED on
        // x86_64 CI: the whole `--delay-updates` push died here with
        // `Operation not permitted`, surfacing downstream as
        // `mkstemp ... failed`, while the identical push without
        // `--delay-updates` succeeded. aarch64 has no legacy `mkdir(2)` for
        // glibc to lower to, which is why the defect was architecture-only.
        //
        // The staging dir is created 0700 (util1.c:1747 `do_mkdir_at(dir,
        // 0700)`), not ACCESSPERMS like the backup-dir parents (backup.c:412).
        if let Some(parent) = staging_path.parent() {
            // upstream: rsync 3.5.3 receiver.c recv_files() - a staging dir
            // that cannot be made discards this file with an FERROR_XFER line
            // and the run goes on.
            let tag_partial_dir = |e| {
                crate::temp_guard::attach_commit_op_between(
                    crate::temp_guard::CommitOp::PartialDir,
                    parent,
                    Some(&begin.file_path),
                    e,
                )
            };
            #[cfg(unix)]
            crate::robust_rename::clear_partial_dir_obstruction(commit_anchor(config), parent)
                .map_err(tag_partial_dir)?;
            #[cfg(not(unix))]
            engine::clear_partial_dir_obstruction(parent).map_err(tag_partial_dir)?;
            create_dir_all_sandboxed(config.backup_env(), parent, 0o700)
                .map_err(tag_partial_dir)?;
        }
        let tag_rename = |e| {
            crate::temp_guard::attach_commit_op_between(
                crate::temp_guard::CommitOp::Rename,
                cleanup_guard.path(),
                Some(&staging_path),
                e,
            )
        };
        // upstream: receiver.c:1488 finish_transfer(partialptr, ...) renames
        // through do_rename_at(), which refuses a `..` partial dir
        // (syscall.c:2424-2425, :3786-3790) after the dir was made above; the
        // temp is then unlinked (rsync.c:1000-1006) when the guard drops.
        if let Some(dir) = configured_partial_dir(config) {
            engine::refuse_partial_dir_move(dir)
                .map_err(|_| engine::refused_partial_dir_rename(cleanup_guard.path()))
                .map_err(tag_rename)?;
        }
        let result = stage_into_partial_dir(config, cleanup_guard.path(), &staging_path)
            .map_err(tag_rename)?;
        CleanupManager::global().unregister_temp_file(cleanup_guard.path());
        cleanup_guard.keep();
        return Ok(CommitOutcome {
            was_copy: result,
            delayed_path: Some(staging_path),
            backup_notice,
        });
    }

    let was_copy = if needs_rename {
        // upstream: rsync.c:987-988 finish_transfer() - both names as the
        // receiver holds them, relative to the destination directory.
        logging::debug_log!(
            Recv,
            1,
            "renaming {} to {}",
            fast_io::plain_path(dest_relative(config, cleanup_guard.path())).display(),
            dest_relative(config, &begin.file_path).display()
        );
        let result = commit_rename(
            config,
            cleanup_guard.path(),
            &begin.file_path,
            configured_partial_dir(config),
        )
        .map_err(|e| {
            crate::temp_guard::attach_commit_op_between(
                crate::temp_guard::CommitOp::Rename,
                cleanup_guard.path(),
                Some(&begin.file_path),
                e,
            )
        })?;
        CleanupManager::global().unregister_temp_file(cleanup_guard.path());
        result
    } else if begin.is_inplace && !begin.is_device_target {
        // upstream: receiver.c:700 gates the in-place ftruncate on
        // `!IS_DEVICE(file->mode)`, so `--write-devices` never truncates the
        // target device - its data lands via the in-place writes and a
        // block/char device has no length to set (ftruncate would fail EINVAL).
        if let Some(ref sparse) = sparse_final {
            // upstream: fileio.c:54-59 sparse_end() - punch stale basis blocks
            // then ftruncate to the logical length for the in-place update.
            finalize_sparse(config.backup_env(), &begin.file_path, sparse)?;
        } else {
            // upstream: receiver.c:700-704 - ftruncate(fd, offset): the length
            // received, not the file-list length. In append mode the offset
            // starts at the kept prefix (receiver.c:571-572) and
            // bytes_written counts only what follows it.
            let file = open_dest_for_write(config.backup_env(), &begin.file_path)?;
            file.set_len(begin.append_offset + bytes_written)?;
        }
        false
    } else {
        false
    };
    cleanup_guard.keep();
    // upstream: receiver.c:1468-1476 - once the file is committed, a basis that
    // came from the partial directory (FNAMECMP_PARTIAL_DIR) is unlinked and the
    // now-empty partial-dir is rmdir'd via handle_partial_dir(PDIR_DELETE).
    remove_partial_dir_basis(config, begin);
    Ok(CommitOutcome {
        was_copy,
        delayed_path: None,
        backup_notice,
    })
}

/// Removes the `--partial-dir` basis file after a successful commit and
/// rmdir's the (now-possibly-empty) partial directory for a relative
/// `--partial-dir`, mirroring upstream `handle_partial_dir(PDIR_DELETE)`.
///
/// Best-effort: a missing partial file or a non-empty partial-dir leaves the
/// filesystem untouched. The absolute-`--partial-dir` exemption belongs to
/// [`engine::remove_partial_dir`], which owns upstream `util1.c:1723-1724` for
/// both of oc's removal sites.
fn remove_partial_dir_basis(config: &DiskCommitConfig, begin: &BeginMessage) {
    let PartialMode::PartialDir(ref dir) = config.partial_mode else {
        return;
    };
    let Some(partial) = crate::temp_guard::partial_dir_fname(&begin.file_path, dir) else {
        return;
    };
    // upstream: receiver.c:1467 removes only `fnamecmp == partialptr`. An entry
    // the basis open refused (receiver.c:1250-1264) is not this transfer's.
    if begin.xattr_basis.as_deref() != Some(partial.as_path()) {
        return;
    }
    remove_partial_basis_confined(config, &partial);
    #[cfg(unix)]
    crate::robust_rename::remove_partial_dir(commit_anchor(config), Some(dir), &partial);
    #[cfg(not(unix))]
    engine::remove_partial_dir(Some(dir), &partial);
}

/// Unlinks the partial basis through the destination sandbox, falling back to
/// a path-based removal only when there is no sandbox to anchor on.
///
/// A malicious pull server can leave a receiver-owned symlink where the partial
/// basis is expected. A bare `fs::remove_file` FOLLOWS that symlink and unlinks
/// an arbitrary client-local file outside the destination tree, which is what
/// the upstream `malicious-server-partial-basis-symlink-overwrite` cell
/// observes. Anchoring the unlink on the same sandbox dirfd
/// [`rename_config_sandboxed`] already uses for the commit refuses it, and
/// matches every sibling receiver removal sink.
///
/// The `strip_prefix` guard is what keeps this from regressing availability: an
/// absolute `--partial-dir` on a different tree has no relative name beneath
/// `dest_dir`, so it takes the unchanged path-based arm exactly as before.
///
/// # Upstream Reference
///
/// - `delete.c:75-77` - the no-held-dirfd arm is `robust_unlink(fbuf)`, and
///   `util1.c:679` shows `robust_unlink` is `do_unlink_at(fname)` on both sides
///   of its `ETXTBSY` `#ifdef`. Upstream's fallback is the confined `do_*_at()`
///   wrapper, never a bare `unlink()`.
#[cfg(unix)]
fn remove_partial_basis_confined(config: &DiskCommitConfig, partial: &Path) {
    if let (Some(sandbox), Some(dest_dir)) = (config.sandbox.as_ref(), config.dest_dir.as_deref())
        && let Ok(relative) = partial.strip_prefix(dest_dir)
    {
        let _ = fast_io::unlink_via_sandbox_or_fallback(
            Some(sandbox.as_ref()),
            dest_dir,
            relative,
            partial,
            fast_io::UnlinkFlags::File,
        );
        return;
    }
    let _ = fs::remove_file(partial);
}

/// Non-Unix: the `*at` sandbox helpers do not exist, so the removal stays
/// path-based, mirroring [`rename_config_sandboxed`]'s own platform split.
#[cfg(not(unix))]
fn remove_partial_basis_confined(_config: &DiskCommitConfig, partial: &Path) {
    let _ = fs::remove_file(partial);
}

/// Resolves the `--delay-updates` staging path for a destination file.
///
/// upstream: receiver.c - under `--delay-updates` the received temp is
/// committed through `handle_partial_dir(partialptr, PDIR_CREATE)` instead of
/// being renamed onto the destination, where `partialptr` comes from
/// `partial_dir_fname(fname)`. The directory itself is whatever
/// `--partial-dir` names; `--delay-updates` alone is promoted to the implicit
/// `.~tmp~` by `TransferConfigBuilder::effective_partial_dir`
/// (upstream options.c:3052-3053), so the staging directory is read from the
/// configured partial mode rather than hardcoded here.
///
/// Returns `None` when the config carries no partial directory, which leaves
/// the caller on the ordinary rename-to-destination path.
pub(super) fn delay_updates_staging_path(
    config: &DiskCommitConfig,
    dest_path: &Path,
) -> Option<PathBuf> {
    let PartialMode::PartialDir(ref dir) = config.partial_mode else {
        return None;
    };
    crate::temp_guard::partial_dir_fname(dest_path, dir)
}

/// Retains a partial temp file instead of deleting it on interrupt.
///
/// Depending on the `PartialMode`:
/// - `None`: does nothing (the guard's Drop will delete the temp file).
/// - `Partial`: renames the temp file to the final destination path, so
///   the incomplete file is available for resume on the next run.
/// - `PartialDir(dir)`: moves the temp file into the partial directory,
///   using the destination filename as the target name.
///
/// Rename errors are logged and ignored - partial retention is best-effort.
/// On failure, the guard's Drop will clean up the temp file.
///
/// Plain `--partial` puts the partial over the destination through
/// `finish_transfer(..., overwriting_basis = !partial_dir)`, which backs the
/// destination up first under `--backup`. A failed backup is returned before
/// anything is renamed, as upstream exits on it (`rsync.c:956-959`). The redo
/// pass leaves `config.backup` unset for plain `--partial`, so the original
/// backed up by the first pass is never replaced by a partial one.
///
/// `zero_mtime` selects between the two upstream retention paths for plain
/// `--partial`:
///
/// - `true` (signal/abort cleanup): upstream `cleanup.c:193-199` zeros the
///   modtime (`cleanup_file->modtime = 0`, `tweak_modtime = 1`) so an
///   interrupted partial stands out in `ls` and is not skipped by `--update`.
///   Used by the interrupt paths (channel disconnect, `Abort`, `Shutdown`).
/// - `false` (normal failed-verify keep): upstream `receiver.c:1486` calls
///   `finish_transfer(..., recv_ok, ...)` with `recv_ok == 0`, which maps to
///   `ATTRS_SKIP_MTIME` (`rsync.c:974-974`), so the retained stub keeps its
///   recent temp-creation mtime rather than being reset to the epoch.
///
/// `--partial-dir` never zeros the mtime in either case (upstream routes it
/// through `handle_partial_dir()`, which leaves the timestamp alone).
///
/// # Upstream Reference
///
/// - `cleanup.c:188-189` - `handle_partial_dir()` moves temp to partial-dir
/// - `cleanup.c:193-199` - signal cleanup zeros modtime for plain `--partial`
/// - `receiver.c:1486` - normal keep uses `ok_to_set_time = recv_ok` (0 on fail)
/// - `rsync.c:974-974` - `ok_to_set_time ? ATTRS_ACCURATE_TIME : ATTRS_SKIP_MTIME`
/// - `rsync.c:956-959` - `make_backup()` before the partial replaces `fname`
pub(super) fn retain_partial_file(
    config: &DiskCommitConfig,
    cleanup_guard: &mut TempFileGuard,
    dest_path: &Path,
    zero_mtime: bool,
) -> io::Result<Option<BackupNotice>> {
    let mut backup_notice = None;
    match &config.partial_mode {
        PartialMode::None => {}
        PartialMode::Partial => {
            if let Some(ref backup_config) = config.backup {
                backup_notice = make_backup(dest_path, backup_config, config.backup_env())?;
            }
            // upstream: cleanup.c:176-202 - with no partial_dir, the abort
            // cleanup zeros the modtime and finish_transfer() sets it on the
            // temp, through the temp's directory and without following a
            // symlink, before robust_rename() puts the temp at the
            // destination (rsync.c:965-999).
            // The normal failed-verify keep (receiver.c:1486, ok_to_set_time=0
            // -> ATTRS_SKIP_MTIME) keeps the temp's recent mtime, so the epoch
            // is set only when `zero_mtime` is set (the interrupt paths).
            let temp_path = cleanup_guard.path().to_path_buf();
            if zero_mtime {
                stamp_abort_epoch(config, &temp_path);
            }
            match rename_config_sandboxed(config, cleanup_guard.path(), dest_path) {
                Ok(_) => {
                    logging::debug_log!(
                        Io,
                        1,
                        "retained partial file: {}",
                        fast_io::plain_path(dest_path).display()
                    );
                    CleanupManager::global().unregister_temp_file(&temp_path);
                    cleanup_guard.keep();
                }
                Err(e) => {
                    // upstream: rsync.c:1000-1003 finish_transfer() - the
                    // failed rename is reported; cleanup.c:200-201 ignores
                    // the result and the run goes on.
                    report_refused_rename(config, &temp_path, dest_path, &e);
                }
            }
        }
        PartialMode::PartialDir(dir) => {
            // upstream: cleanup.c:188-189 - move temp file into partial-dir
            let temp_path = cleanup_guard.path().to_path_buf();
            // upstream: cleanup.c:188-189 - finish_transfer() runs only once
            // handle_partial_dir() has the directory, and says nothing itself
            // when it has not.
            let partial_path = crate::temp_guard::partial_dir_fname(dest_path, dir);
            let partial_parent = partial_path.as_deref().and_then(Path::parent);
            if let Some(Err(e)) = partial_parent.map(engine::create_partial_dir) {
                logging::debug_log!(
                    Io,
                    1,
                    "failed to create partial-dir {}: {}",
                    fast_io::plain_path(dir).display(),
                    e
                );
                return Ok(backup_notice);
            }
            // The registry holds the refused move's line for the abort sweep.
            // Taking it leaves this thread to print the line; on an abort, an
            // entry already gone means the sweep has printed it and unlinked
            // the temp. upstream: only one process runs finish_transfer().
            if engine::refuse_partial_dir_move(dir).is_err() {
                let notice = CleanupManager::global().take_refusal_notice(&temp_path);
                if zero_mtime && notice.is_none() {
                    return Ok(backup_notice);
                }
            }
            // upstream: rsync.c:973-975 - finish_transfer() stats the temp for
            // its attributes, and reports a refused walk, before the rename.
            let _ = super::metadata::refused_operator_temp(&temp_path, config);
            match cleanup_guard.rename_to_partial_dir(dest_path, dir, config.do_fsync) {
                Ok(partial_path) => {
                    CleanupManager::global().unregister_temp_file(&temp_path);
                    logging::debug_log!(
                        Io,
                        1,
                        "retained partial file in partial-dir: {}",
                        fast_io::plain_path(&partial_path).display()
                    );
                }
                Err(e) => {
                    let target = partial_path.as_deref().unwrap_or(dest_path);
                    report_refused_rename(config, &temp_path, target, &e);
                }
            }
        }
    }
    Ok(backup_notice)
}

/// Reports the failed rename of a kept partial, as `finish_transfer()` does.
///
/// upstream: rsync.c:1000-1003
fn report_refused_rename(
    config: &DiskCommitConfig,
    temp_path: &Path,
    target: &Path,
    error: &io::Error,
) {
    let line = crate::temp_guard::CommitOp::Rename.failure_line(
        &crate::full_fname::full_fname_path(temp_path, config.full_fname_paths()),
        Some(dest_relative(config, target)),
        &logging::upstream_errno_text(error),
        None,
    );
    if let Some(line) = line {
        report_commit_step(line);
    }
}

/// Sets mtime 0 on an aborted plain `--partial` temp before it is renamed.
///
/// The temp's directory is reached the way the commit rename reaches it: the
/// held sandbox directory when the temp lies beneath the destination, and the
/// ownership walk for a `--temp-dir` outside it (see [`stamp_operator_temp`]).
/// The leaf is never followed. A failure is logged and the partial is still
/// kept, as upstream ignores `set_file_attrs()`'s result.
///
/// `from_unix_time(0, 0)`, not `FileTime::zero()`: on Windows `zero()` is the
/// Windows epoch (1601-01-01), an all-zero FILETIME that `SetFileTime` treats
/// as "do not change", so the stamp would be skipped silently.
/// `from_unix_time(0, 0)` is 1970-01-01, a non-zero FILETIME Windows applies.
///
/// upstream: cleanup.c:176-202, rsync.c:965-999 finish_transfer()
pub(super) fn stamp_abort_epoch(config: &DiskCommitConfig, temp_path: &Path) {
    let epoch = filetime::FileTime::from_unix_time(0, 0);
    if let Err(e) = set_temp_mtime(config, temp_path, epoch) {
        logging::debug_log!(
            Io,
            1,
            "failed to set mtime=0 on partial file {}: {}",
            fast_io::plain_path(temp_path).display(),
            e
        );
    }
}

/// Reports a refused step of a commit or an abort keep on the error channel,
/// as upstream's `rsyserr(FERROR_XFER, ...)` does.
pub(super) fn report_commit_step(line: String) {
    logging::emit_info_coded(
        logging::InfoFlag::Misc,
        0,
        logging::LogCode::ErrorXfer,
        line,
    );
}

#[cfg(unix)]
fn set_temp_mtime(
    config: &DiskCommitConfig,
    temp_path: &Path,
    mtime: filetime::FileTime,
) -> io::Result<()> {
    let anchored = config
        .dest_dir
        .as_deref()
        .and_then(|dest_dir| Some((dest_dir, temp_path.strip_prefix(dest_dir).ok()?)));
    let Some((dest_dir, relative)) = anchored else {
        return stamp_operator_temp(config, temp_path, mtime);
    };
    fast_io::utimensat_via_sandbox_or_fallback(
        config.sandbox.as_deref(),
        dest_dir,
        relative,
        temp_path,
        None,
        Some(mtime),
        false,
    )
}

/// Sets `mtime` on a temp outside the destination (an absolute `--temp-dir`)
/// through a descriptor opened by the ownership walk.
///
/// The walk follows a symlink owned by root or the receiving user and refuses
/// one owned by anyone else with `ELOOP`; the leaf itself is never followed.
/// The temp is first lstat'ed beneath the walked directory: a refused walk or
/// a failed stat is reported as `stat %s failed` with its own errno. The leaf
/// is then opened without following it. A refused open (`ELOOP`, or any open
/// failure when running as root) is reported as `failed to set times on %s`
/// with errno `ELOOP`. An unprivileged receiver whose open fails for another
/// reason falls back to the path-based stamp, as upstream does.
/// `--insecure-links` restores the plain stat and open inside
/// [`fast_io::ConfinedFallback`].
///
/// upstream: rsync.c:537-544 (`link_stat()` before any attribute), rsync.c:619-637
/// (op_pin: `operator_path_resolve` with no held directory opens the leaf
/// through `do_open_at()`, syscall.c:2018-2029), rsync.c:800-814
/// (`do_futimens(op_leaf_fd)`, or `ELOOP` forced when refused)
#[cfg(unix)]
fn stamp_operator_temp(
    config: &DiskCommitConfig,
    temp_path: &Path,
    mtime: filetime::FileTime,
) -> io::Result<()> {
    use fast_io::open_flags::{O_CLOEXEC, O_NOCTTY, O_NOFOLLOW, O_NONBLOCK, O_RDONLY};
    use std::os::fd::AsFd;

    let confined = fast_io::ConfinedFallback::confined();
    let full_fname = || crate::full_fname::full_fname_path(temp_path, config.full_fname_paths());
    // upstream: rsync.c:537-544 set_file_attrs() - link_stat() resolves the
    // temp's directory through the walk and lstats the leaf; a failure is
    // reported with its own errno before any attribute is touched.
    let parent = match lstat_operator_temp(temp_path) {
        Ok(parent) => parent,
        Err(e) => {
            report_commit_step(format!(
                "rsync: [receiver] stat {} failed: {}",
                full_fname(),
                logging::upstream_errno_text(&e)
            ));
            return Err(e);
        }
    };
    let flags = O_RDONLY | O_NONBLOCK | O_NOCTTY | O_CLOEXEC;
    let opened = match &parent {
        Some((dir, leaf)) => fast_io::openat(dir.as_fd(), leaf, flags | O_NOFOLLOW, 0),
        None => confined.open_at(temp_path, flags, 0),
    };
    match opened {
        Ok(leaf) => fast_io::set_fd_times(leaf.as_fd(), None, Some(mtime)),
        Err(e) if config.am_root.is_set() || e.raw_os_error() == Some(fast_io::errno::ELOOP) => {
            // upstream: rsync.c:636-637 sets op_refuse, and rsync.c:804-805
            // forces errno to ELOOP for the set-times report at :811-813.
            let refused = io::Error::from_raw_os_error(fast_io::errno::ELOOP);
            report_commit_step(format!(
                "rsync: [receiver] failed to set times on {}: {}",
                full_fname(),
                logging::upstream_errno_text(&refused)
            ));
            Err(refused)
        }
        Err(_) => fast_io::utimensat_via_sandbox_or_fallback(
            None,
            Path::new(""),
            temp_path,
            temp_path,
            None,
            Some(mtime),
            false,
        ),
    }
}

/// Resolves the directory of a temp outside the destination through the
/// ownership walk and lstats the temp beneath it, returning the walked
/// directory and the leaf name (`None` for a bare name).
///
/// upstream: rsync.c:537-544 set_file_attrs() - link_stat() under
/// `operator_path_resolve`, before any attribute is touched
#[cfg(unix)]
pub(super) fn lstat_operator_temp(
    temp_path: &Path,
) -> io::Result<Option<(std::os::fd::OwnedFd, std::ffi::OsString)>> {
    use std::os::fd::AsFd;

    let parent = fast_io::ConfinedFallback::confined().parent_at(temp_path)?;
    match &parent {
        Some((dir, leaf)) => fast_io::fstatat_nofollow(dir.as_fd(), leaf).map(drop),
        None => fs::symlink_metadata(temp_path).map(drop),
    }?;
    Ok(parent)
}

#[cfg(not(unix))]
fn set_temp_mtime(
    _config: &DiskCommitConfig,
    temp_path: &Path,
    mtime: filetime::FileTime,
) -> io::Result<()> {
    fast_io::set_path_times(temp_path, None, Some(mtime), false)
}

/// Renames a temp file to its final destination, trying io_uring first.
///
/// On Linux 5.11+ with io_uring RENAMEAT2 support, submits the rename as an
/// `IORING_OP_RENAMEAT` SQE. Falls back to `std::fs::rename` when io_uring
/// is unavailable (non-Linux, old kernel, or feature not compiled in).
///
/// A single attempt: the cross-filesystem copy fallback belongs to the caller
/// (`crate::robust_rename` on Unix, [`rename_config_sandboxed`] elsewhere).
///
/// On Windows the commit rename routes through
/// `crate::temp_guard::commit_rename_no_follow` and the `#[cfg(not(windows))]`
/// arm of [`rename_config_sandboxed`] is compiled out, so this path-based
/// helper has no non-test caller there; the tests still exercise it.
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn rename_with_io_uring_fallback(old_path: &Path, new_path: &Path) -> io::Result<()> {
    if let Some(result) = fast_io::try_rename_via_io_uring(old_path, new_path) {
        return result;
    }
    fs::rename(old_path, new_path)
}

/// SEC-1.j: dirfd-anchor the temp→final commit rename against the receiver's
/// destination sandbox, falling back to [`rename_with_io_uring_fallback`].
///
/// When the `config` carries a [`fast_io::DirSandbox`] rooted at its `dest_dir`
/// and both endpoints live beneath that root, the rename routes through
/// [`fast_io::renameat_via_sandbox_or_fallback`]. A file directly under the
/// root resolves its leaf against the pinned destination dirfd; a file in a
/// destination subdirectory (`sub/file`, the common recursive-copy case) has
/// its parent opened under `openat2(RESOLVE_BENEATH)` inside the helper. Either
/// way a concurrent ancestor-symlink swap on the commit parent - including an
/// *interior* directory - between temp-create and rename cannot redirect the
/// final file outside the tree.
///
/// Anchoring the nested (subdir) case closes the CVE-2026-29518 secondary
/// residual on the pipelined disk-commit path: before this the subdir case fell
/// through to a path-based `std::fs::rename`, so on a privileged daemon
/// (`chroot=no`) a swapped interior directory could redirect the committed file
/// out of the module. This now matches both the non-pipelined receiver
/// (`transfer_ops::response.rs`) and the primary #6808 ownership/timestamp
/// anchoring.
///
/// upstream: `syscall.c:2410` `do_rename_at()` opens each slashed path's parent
/// via `secure_relative_open()` (openat2 `RESOLVE_BENEATH`) and issues
/// `renameat()` against the resulting dirfd, gated on `secure_relpath_active()`
/// (`syscall.c:136`).
///
/// In every other case (no sandbox, or a `--temp-dir`/partial-dir on a
/// different tree than `dest_dir`) it falls back to the existing io_uring /
/// `std::fs::rename` path with the EXDEV copy+remove backstop, so a working
/// rename is never regressed. The anchored path shares the destination subtree
/// for both endpoints, so EXDEV cannot arise there.
///
/// Returns `Ok(false)` for an in-place rename, `Ok(true)` when the EXDEV
/// copy+remove fallback ran.
#[cfg(unix)]
pub(super) fn rename_config_sandboxed(
    config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<bool> {
    commit_rename(config, old_path, new_path, None)
}

/// [`rename_config_sandboxed`] with the configured `--partial-dir`, where a
/// relative one stages the cross-filesystem copy.
///
/// upstream: `rsync.c:999` `finish_transfer()` passes `temp_copy_name` to
/// `robust_rename()`; see [`crate::robust_rename::finish_rename`].
#[cfg(unix)]
fn commit_rename(
    config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
    partial_dir: Option<&Path>,
) -> io::Result<bool> {
    crate::robust_rename::finish_rename(
        commit_anchor(config),
        old_path,
        new_path,
        partial_dir,
        |old, new| rename_sandboxed_once(config, old, new),
    )
}

#[cfg(not(unix))]
fn commit_rename(
    config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
    _partial_dir: Option<&Path>,
) -> io::Result<bool> {
    rename_config_sandboxed(config, old_path, new_path)
}

/// `path` relative to the destination directory, or unchanged when it lies
/// outside it (an absolute `--temp-dir`), as upstream names files from the
/// destination as its working directory.
fn dest_relative<'a>(config: &DiskCommitConfig, path: &'a Path) -> &'a Path {
    config
        .dest_dir
        .as_deref()
        .and_then(|dest| path.strip_prefix(dest).ok())
        .unwrap_or(path)
}

/// The confinement the cross-filesystem copy resolves under: the same sandbox
/// and root the commit rename itself is anchored on.
#[cfg(unix)]
fn commit_anchor(config: &DiskCommitConfig) -> crate::robust_rename::CommitAnchor<'_> {
    match (config.sandbox.as_deref(), config.dest_dir.as_deref()) {
        (Some(sandbox), Some(root)) => crate::robust_rename::CommitAnchor {
            sandbox: Some(sandbox),
            root,
            fsync: config.do_fsync,
        },
        _ => crate::robust_rename::CommitAnchor {
            sandbox: None,
            root: Path::new(""),
            fsync: config.do_fsync,
        },
    }
}

/// The `--partial-dir` configured for this session, if any.
fn configured_partial_dir(config: &DiskCommitConfig) -> Option<&Path> {
    match &config.partial_mode {
        PartialMode::PartialDir(dir) => Some(dir),
        _ => None,
    }
}

/// One attempt at the commit rename, anchored on the sandbox when both
/// endpoints live beneath it.
#[cfg(unix)]
fn rename_sandboxed_once(
    config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<()> {
    if let (Some(sandbox), Some(dest_dir)) = (config.sandbox.as_ref(), config.dest_dir.as_deref())
        && let (Ok(old_rel), Ok(new_rel)) = (
            old_path.strip_prefix(dest_dir),
            new_path.strip_prefix(dest_dir),
        )
    {
        // Both endpoints resolve beneath the sandbox root. The helper picks the
        // single-component dirfd fast path or the `RESOLVE_BENEATH` parent
        // anchor per endpoint, so a nested subdir commit is confined exactly
        // like a root-level one. `replace = true` matches `fs::rename`'s
        // overwrite-the-destination semantics (upstream `do_rename`).
        return fast_io::renameat_via_sandbox_or_fallback(
            Some(sandbox.as_ref()),
            dest_dir,
            old_rel,
            old_path,
            dest_dir,
            new_rel,
            new_path,
            true,
        );
    }
    // A temp outside the destination (an absolute `--temp-dir`) has its
    // parent resolved by the ownership walk and the destination side stays
    // confined beneath the root, each side on its own.
    // upstream: syscall.c:2460-2475 do_rename_at() - "An *absolute* side is an
    // operator path [...] resolve its parent via the ownership walk"; the
    // opt-out keeps the plain rename (syscall.c:2425-2426, :2470).
    if let Some(dest_dir) = config.dest_dir.as_deref()
        && old_path.strip_prefix(dest_dir).is_err()
        && !fast_io::confinement::session_optout_allowed()
    {
        return fast_io::confined_rename(dest_dir, old_path, new_path, true);
    }
    rename_with_io_uring_fallback(old_path, new_path)
}

/// Non-Unix: the `*at` sandbox helpers do not exist. On Windows the commit
/// rename routes through the reparse-point-anchored handle rename
/// (`crate::temp_guard::commit_rename_no_follow`), the counterpart to the
/// Unix `renameat` anchoring, so a junction/mount-point swap on the commit
/// parent between temp-create and rename cannot redirect the committed file
/// (CVE-2024-12747 residual). Other non-Unix targets keep the path-based
/// [`rename_with_io_uring_fallback`] with no behavior change.
#[cfg(not(unix))]
pub(super) fn rename_config_sandboxed(
    _config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<bool> {
    #[cfg(windows)]
    {
        crate::temp_guard::commit_rename_no_follow(old_path, new_path)
    }
    #[cfg(not(windows))]
    {
        match rename_with_io_uring_fallback(old_path, new_path) {
            Ok(()) => Ok(false),
            Err(e) if is_cross_device(&e) => {
                // upstream: util1.c:robust_rename() - copy_file + do_unlink
                fs::copy(old_path, new_path)?;
                fs::remove_file(old_path)?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }
}

/// Moves the received temp into the `--delay-updates` staging path through the
/// ownership walk, bound to the session's confinement root.
///
/// The staging path is `<--partial-dir>/<basename>`, and on a daemon receiver
/// `--partial-dir` is PEER-SUPPLIED: a symlink standing at that name sends the
/// staged file - a complete copy of the source - outside the served module, and
/// the later sweep then renames it back over the destination. So this endpoint
/// takes the confined walk rather than [`rename_config_sandboxed`], whose
/// sandbox helper falls back to a path-based rename when the anchored open
/// fails - exactly the drop-to-unconfined that upstream names as wrong.
///
/// # Upstream Reference
///
/// - `util1.c:1735-1747` `handle_partial_dir(..., PDIR_CREATE)` -
///   the whole retention runs under `operator_path_resolve`.
/// - `syscall.c:2435` `do_rename_at()` under that flag.
///
/// A `--temp-dir` on another filesystem fails that rename with `EXDEV`, so it
/// goes through [`crate::robust_rename::robust_rename`] for the copy fallback,
/// with no partial retarget: the staging path already is the partial name.
/// upstream: `receiver.c:1469` `finish_transfer(partialptr, fnametmp, ...,
/// NULL, ...)`.
#[cfg(unix)]
fn stage_into_partial_dir(
    config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<bool> {
    let renamed = crate::robust_rename::robust_rename(
        commit_anchor(config),
        old_path,
        new_path,
        None,
        |old, new| fast_io::operator_rename_confined(old, new, true),
    )?;
    Ok(renamed != crate::robust_rename::Renamed::Moved)
}

#[cfg(not(unix))]
fn stage_into_partial_dir(
    config: &DiskCommitConfig,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<bool> {
    rename_config_sandboxed(config, old_path, new_path)
}

/// Returns `true` when an I/O error represents a cross-device link (EXDEV).
///
/// Forwards to [`fast_io::is_cross_device`], the single source of truth shared
/// with the engine local-copy commit guard and [`crate::temp_guard`]. On Unix
/// this is `raw_os_error() == fast_io::errno::EXDEV` (errno 18); on Windows
/// `ERROR_NOT_SAME_DEVICE` (error 17).
pub(super) fn is_cross_device(e: &io::Error) -> bool {
    fast_io::is_cross_device(e)
}

/// Moves an existing destination file to its backup path, falling back to a
/// copy when the rename cannot cross a filesystem boundary.
///
/// Returns `Ok(false)` when a plain rename moved the file and `Ok(true)` when
/// the cross-device (`EXDEV`) copy+unlink fallback ran - the case a
/// `--backup-dir` (or `--backup` suffix landing on another mount) on a
/// different filesystem than the destination triggers.
///
/// upstream: `backup.c:796` `make_backup_inner()` - after `link_or_rename()`
/// cannot move the pre-image across the mount (`do_rename_at` fails with
/// `EXDEV`), rsync falls back to `copy_file()` (`backup.c:944`), leaving the
/// original for the temp->destination rename to replace. oc copies through
/// [`backup_copy_then_unlink`]; [`apply_copied_backup_metadata`] sets the mode.
/// Restores the pre-image's ownership, timestamps and mode onto a backup that
/// was COPIED rather than moved.
///
/// The hard-link and rename tiers of the backup ladder move or share the inode,
/// so its identity travels with it for free. The copy tier does not, which is
/// why upstream applies the attributes explicitly on that branch alone:
/// `set_file_attrs(buf, file, NULL, fname, ATTRS_ACCURATE_TIME)`
/// (`backup.c:963`), reached only from the `copy_file()` arm at `backup.c:943`.
/// Without it a cross-device `--backup-dir` keeps the bytes and the mode but
/// SILENTLY loses owner, group and both timestamps - the backup stops being a
/// faithful pre-image of what was replaced.
///
/// `source_meta` must be captured BEFORE the copy: the cross-device tier
/// unlinks the pre-image once the duplicate is in place, so a stat afterwards
/// would find nothing.
///
/// Best-effort, exactly like upstream: `set_file_attrs()` reports and continues
/// rather than failing the transfer, so a backup that cannot take the owner -
/// the ordinary non-root case - is still a valid backup. This mirrors the
/// sibling `apply_backup_dir_attrs()` on the engine's backup-parent path, and
/// the engine's own local-copy backup sites, which already do this.
///
/// The apply itself is confined, see [`metadata::apply_backup_metadata`].
fn apply_copied_backup_metadata(
    backup_path: &Path,
    source_meta: &fs::Metadata,
    env: BackupEnv<'_>,
) {
    let options = env.metadata_opts.cloned().unwrap_or_default();
    let _ = metadata::apply_backup_metadata(backup_path, source_meta, &options.for_backup());
}

fn backup_rename_or_copy(old_path: &Path, new_path: &Path, env: BackupEnv<'_>) -> io::Result<bool> {
    match backup_rename_syscall(env, old_path, new_path) {
        Ok(()) => Ok(false),
        Err(e) if is_cross_device(&e) => {
            // upstream: backup.c:943-959 - the keep_backup copy tier duplicates
            // the pre-image with copy_file(); oc unlinks the source afterwards so
            // the backup ends up on the other filesystem.
            //
            // Stat BEFORE the copy, which removes the pre-image and carries
            // only its contents.
            let source_meta = fs::symlink_metadata(old_path)?;
            backup_copy_then_unlink(env, old_path, new_path)?;
            // upstream: backup.c:963 set_file_attrs() on the copy branch.
            apply_copied_backup_metadata(new_path, &source_meta, env);
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// Copies the pre-image into the backup and unlinks it, through the resolver
/// the backup rename itself used.
///
/// upstream: `backup.c:943-959` - the copy tier runs `copy_file()` with
/// `operator_path_resolve` in effect, so a backup-dir parent flipped to a
/// symlink cannot redirect the write.
///
/// The backup is private until it has its owner.
/// upstream: rsync 3.5.3 util1.c `open_copy_destination()` - `INITACCESSPERMS`.
#[cfg(unix)]
fn backup_copy_then_unlink(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    fast_io::confined_copy_then_unlink(None, old_path, new_path, env.fsync, 0o700)
}

/// Non-Unix arm of [`backup_copy_then_unlink`]: a plain path copy, synced
/// under `--fsync` as upstream's `copy_file()` syncs it.
#[cfg(not(unix))]
fn backup_copy_then_unlink(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    fs::copy(old_path, new_path)?;
    if env.fsync {
        fs::OpenOptions::new()
            .write(true)
            .open(new_path)?
            .sync_all()?;
    }
    fs::remove_file(old_path)
}

/// Issues the backup rename through the operator-path ownership walk, bound to
/// the session's confinement root.
///
/// This is the tier that runs for every `--backup-dir`, because the SEC-1.j
/// dirfd anchoring above only covers a backup name that is a single component
/// directly under the destination root. A bare `fs::rename` here follows a
/// directory symlink standing at the `--backup-dir`, and a non-chrooted daemon
/// owns everything it creates, so such a symlink is TRUSTED-owned by
/// construction: the destination's pre-transfer bytes are then MOVED out of the
/// module and the client still exits 0.
///
/// upstream: `backup.c:986-994` `make_backup()` sets `operator_path_resolve`
/// around the whole backup, and `syscall.c:2435` `do_rename_at()` walks each
/// side with `owner_walk_parent()` while it is set. A session with no
/// confinement root - every plain local or remote-shell client - has nothing to
/// be outside of, so only the ownership half applies there.
///
/// Under `cfg(test)` a fault-injection guard can force a cross-device (`EXDEV`)
/// error so the copy fallback in [`backup_rename_or_copy`] can be exercised
/// deterministically on filesystems that would otherwise complete the rename.
#[cfg(not(test))]
#[inline]
fn backup_rename_syscall(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    backup_rename_confined(env, old_path, new_path)
}

#[cfg(test)]
fn backup_rename_syscall(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    if force_exdev_active() {
        return Err(simulated_cross_device_error());
    }
    backup_rename_confined(env, old_path, new_path)
}

#[cfg(unix)]
fn backup_rename_confined(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    match BackupWalkBase::of(env) {
        Some(base) => fast_io::operator_rename_confined_at(
            base.dirfd(),
            &base.physical,
            base.relative(old_path),
            base.relative(new_path),
            true,
        ),
        None => fast_io::operator_rename_confined(old_path, new_path, true),
    }
}
#[cfg(not(unix))]
#[inline]
fn backup_rename_confined(_env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    fs::rename(old_path, new_path)
}

/// The pinned destination the backup ladder's ownership walk starts from.
///
/// Upstream's receiver has `chdir`ed into the destination, so the relative
/// names `make_backup()` hands `do_link_at()`/`do_rename_at()` begin their
/// `owner_walk_parent()` there; oc holds the destination open instead, and its
/// physical path seeds the confinement tracker as `getcwd()` does upstream.
/// A name outside the destination (an absolute `--backup-dir`) stays absolute
/// and walks from `/`.
///
/// upstream: `backup.c:988-992` `make_backup()` - `operator_path_resolve = 1`
/// around the whole ladder.
#[cfg(unix)]
struct BackupWalkBase<'a> {
    sandbox: &'a fast_io::DirSandbox,
    dest_dir: &'a Path,
    physical: PathBuf,
}

#[cfg(unix)]
impl<'a> BackupWalkBase<'a> {
    fn of(env: BackupEnv<'a>) -> Option<Self> {
        let (sandbox, dest_dir) = (env.sandbox?, env.dest_dir?);
        let physical = fs::canonicalize(dest_dir).unwrap_or_else(|_| dest_dir.to_path_buf());
        Some(Self {
            sandbox,
            dest_dir,
            physical,
        })
    }

    fn dirfd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.sandbox.root_dirfd()
    }

    fn relative<'p>(&self, path: &'p Path) -> &'p Path {
        path.strip_prefix(self.dest_dir).unwrap_or(path)
    }
}

// Test-only fault injection for the backup rename boundary. A thread-local flag
// (nextest runs each test in its own process, and the guard is thread-scoped
// regardless) makes `backup_rename_syscall` report a cross-device error,
// driving the EXDEV copy+remove path without a real second filesystem.
#[cfg(test)]
thread_local! {
    static FORCE_EXDEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn force_exdev_active() -> bool {
    FORCE_EXDEV.with(std::cell::Cell::get)
}

/// Builds an error `is_cross_device` recognizes on the current platform.
#[cfg(test)]
fn simulated_cross_device_error() -> io::Error {
    #[cfg(unix)]
    {
        io::Error::from_raw_os_error(fast_io::errno::EXDEV)
    }
    #[cfg(windows)]
    {
        io::Error::from_raw_os_error(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        io::Error::other("simulated cross-device")
    }
}

/// Test-only RAII guard that forces [`backup_rename_syscall`] onto the
/// cross-device path for its lifetime, exercising the copy fallback.
#[cfg(test)]
pub(crate) struct ForceExdev;

#[cfg(test)]
impl ForceExdev {
    pub(crate) fn new() -> Self {
        FORCE_EXDEV.with(|c| c.set(true));
        Self
    }
}

#[cfg(test)]
impl ForceExdev {
    /// Whether a guard is live, for other rename sites that honour it.
    pub(crate) fn active() -> bool {
        force_exdev_active()
    }

    /// The cross-device error a forced rename reports.
    pub(crate) fn error() -> io::Error {
        simulated_cross_device_error()
    }
}

#[cfg(test)]
impl Drop for ForceExdev {
    fn drop(&mut self) {
        FORCE_EXDEV.with(|c| c.set(false));
    }
}

/// SEC-1.j: dirfd-anchor the `--backup` rename against the receiver's
/// destination sandbox, otherwise rename with a cross-device copy fallback.
///
/// The backup rename moves an existing destination file to its backup name
/// (`file~` or `<backup-dir>/...`). When the sandbox is present and both the
/// original and the backup are single components directly under `dest_dir`, the
/// rename resolves both leaves against the pinned dirfd so a symlink swap on the
/// parent cannot redirect the backup outside the tree; both endpoints then
/// share the destination filesystem, so `EXDEV` cannot arise and the call
/// returns `Ok(false)`.
///
/// Otherwise - the common `--backup-dir` case, where the backup tree may live
/// on a different mount than the destination - it falls back to
/// [`backup_rename_or_copy`], which renames and, on a cross-device failure,
/// copies the pre-image and unlinks the original (upstream `backup.c:796`).
/// Returns `Ok(true)` when that copy fallback ran so the caller can emit the
/// upstream `make_backup: COPY` trace instead of `RENAME`.
#[cfg(unix)]
fn backup_rename_sandboxed(
    env: BackupEnv<'_>,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<bool> {
    if let (Some(sandbox), Some(dest_dir)) = (env.sandbox, env.dest_dir)
        && let (Some(old_leaf), Some(new_leaf)) = (old_path.file_name(), new_path.file_name())
        && old_path.parent() == Some(dest_dir)
        && new_path.parent() == Some(dest_dir)
    {
        fast_io::renameat_via_sandbox_or_fallback(
            Some(sandbox),
            dest_dir,
            Path::new(old_leaf),
            old_path,
            dest_dir,
            Path::new(new_leaf),
            new_path,
            true,
        )?;
        return Ok(false);
    }
    backup_rename_or_copy(old_path, new_path, env)
}

#[cfg(not(unix))]
fn backup_rename_sandboxed(
    env: BackupEnv<'_>,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<bool> {
    backup_rename_or_copy(old_path, new_path, env)
}

/// Issues the backup hard link, dirfd-anchoring the backup endpoint against the
/// receiver's destination sandbox when the backup name is a single component
/// under `dest_dir` (SEC-1.h shape, same as the hardlink-follower create).
///
/// Every other shape - which is every `--backup-dir`, whose backup name carries
/// the directory as a second component - takes the operator-path ownership walk
/// bound to the session's confinement root, the same resolver
/// [`backup_rename_syscall`] uses one tier down. The two tiers have to agree:
/// upstream raises `operator_path_resolve` around `link_or_rename()` as a
/// whole, and the link tier runs FIRST, so confining only the rename leaves the
/// escape wide open on any platform where the link succeeds.
///
/// Under `cfg(test)` the `ForceExdev` guard makes this report a cross-device
/// error, matching a real `--backup-dir` on another mount where `link(2)` fails
/// with `EXDEV` before `rename(2)` does.
///
/// upstream: `backup.c:986-994` `make_backup()`; `backup.c:770-777`
/// `link_or_rename()`; `syscall.c:1572` `do_link_at()` under
/// `operator_path_resolve`.
fn backup_hardlink_syscall(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if force_exdev_active() {
        return Err(simulated_cross_device_error());
    }
    #[cfg(unix)]
    {
        match BackupWalkBase::of(env) {
            Some(base) => fast_io::operator_link_confined_at(
                base.dirfd(),
                &base.physical,
                base.relative(old_path),
                base.relative(new_path),
            ),
            None => fast_io::operator_link_confined(old_path, new_path),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = env;
        fast_io::hard_link(old_path, new_path)
    }
}

/// Upstream's hard-link tier of `link_or_rename()` with `prefer_rename = 0`.
///
/// Returns `true` when the pre-image was duplicated into the backup area as a
/// second link - upstream's `ret == 2`, which leaves the original in place for
/// the temp->destination rename to replace. Any failure returns `false` so the
/// caller falls through to the unchanged rename/copy tier.
///
/// upstream: `backup.c:770-777` - `do_link_at` success traces HLINK and returns
/// 2; a link failure on a regular file falls through to `do_rename_at`.
/// upstream: `backup.c:857-870` `make_backup_inner()` - an `EEXIST`/`EISDIR`
/// collision deletes the stale backup entry and retries `link_or_rename` once.
fn backup_hardlink_tier(env: BackupEnv<'_>, old_path: &Path, new_path: &Path) -> bool {
    match backup_hardlink_syscall(env, old_path, new_path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(new_path).is_ok()
                && backup_hardlink_syscall(env, old_path, new_path).is_ok()
        }
        Err(_) => false,
    }
}

/// Creates the parent directories of a backup path.
///
/// With `--backup-dir`, each freshly-created subdirectory inherits its
/// corresponding destination directory's attributes and any non-directory
/// obstruction is removed, mirroring upstream `copy_valid_path`
/// (backup.c:360-481) via the shared [`create_backup_dir_parents`] helper; the
/// leaf `mkdir` stays SEC-1.j sandbox-anchored through the injected
/// [`create_dir_all_sandboxed`]. Without `--backup-dir` the backup lands
/// alongside the destination, whose parent already exists, so upstream runs no
/// `copy_valid_path` (backup.c:487) and a plain create suffices.
///
/// A directory that cannot be made is tagged by
/// [`attach_backup_mkdir`](crate::temp_guard::attach_backup_mkdir).
fn create_backup_path_parents(
    parent: &Path,
    backup_config: &BackupConfig,
    env: BackupEnv<'_>,
) -> io::Result<()> {
    match backup_config.backup_dir.as_deref() {
        Some(backup_dir) => {
            let metadata_opts = env.metadata_opts.cloned().unwrap_or_default();
            create_backup_dir_parents(
                &backup_config.dest_dir,
                backup_dir,
                &backup_config.suffix,
                parent,
                &metadata_opts,
                &backup_config.dir_cache,
                |path| {
                    create_dir_all_sandboxed(env, path, 0o777).map_err(|error| {
                        // `join` keeps an absolute `backup_dir` as is, like the
                        // helper's own resolution of the root.
                        let backup_root = backup_config.dest_dir.join(backup_dir);
                        crate::temp_guard::attach_backup_mkdir(&backup_root, path, error)
                    })
                },
            )
        }
        None if dest_exists(env, parent) => Ok(()),
        None => create_dir_all_sandboxed(env, parent, 0o777),
    }
}

/// SEC-1.j: create the `--backup-dir` parent, dirfd-anchoring the leaf `mkdir`
/// against the receiver's destination sandbox when possible.
///
/// When the sandbox is present and `parent` is a single component directly
/// under `dest_dir`, the final directory component is created via
/// [`fast_io::mkdirat_via_sandbox_or_fallback`] so a symlink swap on the
/// destination root cannot redirect it. Deeper trees, and the no-sandbox case,
/// go through [`fast_io::operator_create_dir_all`], which is recursive like
/// `std::fs::create_dir_all` but issues `mkdirat` per component. `mode` is
/// the `mkdirat` mode before the umask.
#[cfg(unix)]
fn create_dir_all_sandboxed(env: BackupEnv<'_>, parent: &Path, mode: u32) -> io::Result<()> {
    if let (Some(sandbox), Some(dest_dir)) = (env.sandbox, env.dest_dir)
        && parent.parent() == Some(dest_dir)
        && let Some(leaf) = parent.file_name()
    {
        return match fast_io::mkdirat_via_sandbox_or_fallback(
            Some(sandbox),
            dest_dir,
            Path::new(leaf),
            parent,
            mode,
        ) {
            Ok(()) => Ok(()),
            // Match `create_dir_all`'s idempotence: an already-present dir is
            // not an error.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        };
    }
    fast_io::operator_create_dir_all(parent, mode)
}

#[cfg(not(unix))]
fn create_dir_all_sandboxed(_env: BackupEnv<'_>, parent: &Path, _mode: u32) -> io::Result<()> {
    fs::create_dir_all(parent)
}

/// Creates a backup of the destination file before overwriting.
///
/// Mirrors upstream `backup.c:make_backup()`, called from `rsync.c:956`
/// `finish_transfer()` as `make_backup(fname, False)`: `link_or_rename()` tries
/// `do_link_at` first (HLINK, upstream `ret == 2`, the original stays in place
/// for the temp->destination rename to replace) and only falls back to
/// `do_rename_at` (RENAME) or the cross-device copy tier (COPY) when the link
/// cannot be made. Parent directories are created if needed when using
/// `--backup-dir`. On success, emits the matching `--debug=BACKUP` mechanism
/// notice (`backup.c:771-772`/`:786-787`/`:957`) and returns a [`BackupNotice`] carrying the
/// destination-relative paths so the main thread can emit upstream's
/// `INFO_GTE(BACKUP, 1)` line (`backup.c:975`). The disk thread cannot emit
/// the info line directly because its thread-local [`logging::VerbosityConfig`]
/// is never seeded with the user's `--info=backup` selection.
pub(crate) fn make_backup(
    file_path: &Path,
    backup_config: &BackupConfig,
    env: BackupEnv<'_>,
) -> io::Result<Option<BackupNotice>> {
    if !dest_exists(env, file_path) {
        return Ok(None);
    }

    let backup_path = compute_backup_path(
        &backup_config.dest_dir,
        file_path,
        None,
        backup_config.backup_dir.as_deref(),
        &backup_config.suffix,
    );

    // upstream: backup.c:945-946 reports BOTH operands - `keep_backup failed:
    // %s -> "%s"` over `full_fname(fname)` and the backup destination `buf`.
    // `backup_path` is chosen here and nowhere else, so every failure below is
    // tagged with it at the raising site; the reporter cannot recompute it.
    let failed = |e: io::Error| {
        crate::temp_guard::attach_commit_op_between(
            crate::temp_guard::CommitOp::Backup,
            file_path,
            Some(&backup_path),
            e,
        )
    };

    if let Some(parent) = backup_path.parent() {
        create_backup_path_parents(parent, backup_config, env).map_err(failed)?;
    }

    // upstream: backup.c:761-777 - `prefer_rename` is False here (rsync.c:956),
    // so `do_link_at` runs first. The tier is limited to a regular pre-image:
    // upstream gates symlinks and specials on CAN_HARDLINK_SYMLINK /
    // CAN_HARDLINK_SPECIAL (backup.c:762-769), and this commit path only ever
    // replaces a regular destination anyway.
    let is_regular = dest_is_regular(env, file_path);
    if is_regular && backup_hardlink_tier(env, file_path, &backup_path) {
        // upstream: backup.c:771-772 - DEBUG_GTE(BACKUP, 1) HLINK success. The
        // original is deliberately left in place (upstream returns 2 and
        // finish_transfer does not redirect fnamecmp); the temp->destination
        // rename that follows replaces it.
        trace_make_backup_hlink(&fast_io::plain_path(file_path).display().to_string());
        return Ok(Some(backup_notice(backup_config, file_path, &backup_path)));
    }

    let was_copy = backup_rename_sandboxed(env, file_path, &backup_path)
        .map_err(|error| {
            // upstream: rsync 3.5.3 backup.c make_backup_inner() - a directory
            // at a suffixed backup name is refused, not removed.
            refuse_backup_over_directory(
                backup_config.backup_dir.as_deref(),
                &backup_config.suffix,
                &backup_path,
            )
            .err()
            .unwrap_or(error)
        })
        .map_err(failed)?;
    if was_copy {
        // upstream: backup.c:957 - DEBUG_GTE(BACKUP, 1) "make_backup: COPY %s
        // successful." when the cross-device copy tier moved the pre-image.
        trace_make_backup_copy(&fast_io::plain_path(file_path).display().to_string());
    } else {
        // upstream: backup.c:786-787 - DEBUG_GTE(BACKUP, 1) on the RENAME success
        // branch of link_or_rename.
        trace_make_backup_rename(&fast_io::plain_path(file_path).display().to_string());
    }
    Ok(Some(backup_notice(backup_config, file_path, &backup_path)))
}

/// Builds the destination-relative [`BackupNotice`] for a completed backup. A
/// path outside the destination is named without a literal Windows prefix.
///
/// upstream: `backup.c:975` - INFO_GTE(BACKUP, 1) fires on the `success:` label
/// for every successful backup, whichever mechanism ran. Paths are displayed
/// relative to the destination root to match upstream test assertions
/// (`testsuite/backup.test`). The actual `info_log!` emission happens on the
/// main thread; see `crate::pipeline::receiver::PipelinedReceiver::queue_backup_notice`.
fn backup_notice(
    backup_config: &BackupConfig,
    file_path: &Path,
    backup_path: &Path,
) -> BackupNotice {
    let shown = |path: &Path| match path.strip_prefix(&backup_config.dest_dir) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => fast_io::plain_path(path).into_owned(),
    };
    BackupNotice {
        original: shown(file_path),
        backup: shown(backup_path),
    }
}

/// Copies the destination's pre-transfer contents aside to the backup path,
/// used for the `--inplace --backup` case where the destination inode is
/// rewritten in place rather than replaced by a temp+rename.
///
/// upstream: the generator makes the inplace backup a COPY, on both of its
/// branches: the whole-file/read-batch branch copies via `copy_file()` and
/// keeps `fnamecmp_type == FNAMECMP_FNAME` (`generator.c:2762-2768`), while the
/// delta branch opens the backup for writing, streams the pre-image into it
/// during `generate_and_send_sums()`, and retags the basis
/// `fnamecmp_type = FNAMECMP_BACKUP` (`generator.c:2806-2825`). Either way the
/// copy is taken BEFORE the receiver rewrites the destination in place: a plain
/// rename-to-backup would move the very inode we are about to update, so the
/// pre-image must be duplicated first. oc calls this from both mirrors of those
/// branches: `find_basis_file_with_config` for the delta path (which then
/// selects the returned backup path as the delta basis) and
/// `make_inplace_backup` on the disk thread for the whole-file path. Unlike the
/// rename path this does NOT emit the `make_backup: RENAME` debug line
/// (upstream's inplace copy bypasses `make_backup()` and so emits no
/// `DEBUG_GTE(BACKUP, 1)` trace), but it still returns a [`BackupNotice`] so
/// the session thread emits the same `INFO_GTE(BACKUP, 1)` "backed up X to Y"
/// line (`generator.c:2930-2932`).
///
/// Called before the first inplace write. Returns `Ok(None)` when the
/// destination does not yet exist (nothing to back up), matching upstream's
/// `x_lstat` guard; on success returns the absolute backup path (so the delta
/// path can select it as the basis) alongside the notice.
pub(crate) fn make_backup_copy(
    file_path: &Path,
    backup_config: &BackupConfig,
    env: BackupEnv<'_>,
) -> io::Result<Option<(PathBuf, BackupNotice)>> {
    if !dest_exists(env, file_path) {
        return Ok(None);
    }

    let backup_path = compute_backup_path(
        &backup_config.dest_dir,
        file_path,
        None,
        backup_config.backup_dir.as_deref(),
        &backup_config.suffix,
    );

    if let Some(parent) = backup_path.parent() {
        create_backup_path_parents(parent, backup_config, env)?;
    }

    // upstream: generator.c:2766 copy_file() - duplicate the pre-transfer bytes
    // into the backup, leaving the original inode in place to be updated.
    // Whatever occupies the backup name is unlinked first and the backup is
    // created with O_EXCL (util1.c:356 and :374; generator.c:2809 and :2809 on
    // the delta path), so a planted leaf symlink is replaced, never followed.
    // The backup path is operator-named and resolves through the ownership
    // walk: generator.c:2766 raises `operator_path_resolve` around this copy
    // precisely because the in-place backup bypasses `make_backup()`.
    // The pre-image is read beneath the pinned destination (util1.c:497-498
    // opens it by a name relative to the entered destination), and its stat
    // is taken from that descriptor before the copy, so it describes the bytes
    // copied rather than whatever a concurrent write leaves behind.
    let source_meta = copy_pre_image_to_backup(file_path, &backup_path, false)?;
    // upstream: generator.c:2930 set_file_attrs(backupptr, back_file, ...) - the
    // in-place backup is a COPY, so it carries no inode identity of its own.
    apply_copied_backup_metadata(&backup_path, &source_meta, env);

    // upstream: generator.c:2930-2932 - INFO_GTE(BACKUP, 1) "backed up X to Y".
    // The `info_log!` emission happens on the session thread (see
    // `crate::pipeline::receiver::PipelinedReceiver::queue_backup_notice` for the disk-thread
    // caller and the request loop for the delta-basis caller).
    let notice = backup_notice(backup_config, file_path, &backup_path);
    Ok(Some((backup_path, notice)))
}

/// The partial-basis cleanup must not delete a file outside the destination
/// tree when a peer plants a symlinked `--partial-dir`.
///
/// The escape is the PREFIX, not the leaf. `unlink(2)` on a symlink leaf
/// removes the link itself, but it resolves every earlier component, so with
/// `dest/.partial -> ../outside` a path-based `remove_file("dest/.partial/x")`
/// deletes `outside/x`. That is the vector the upstream testsuite cell
/// `malicious-server-partial-basis-symlink-overwrite` observes.
///
/// The planted symlink is owned by this euid, so the ownership walk TRUSTS it -
/// exactly as [`crate::temp_guard`]'s `confined_temp_create` cells record. What
/// refuses the escape is the CONFINEMENT ROOT, which is why each cell installs
/// a session carrying one. Without an installed session
/// `ConfinedFallback::resolve` reads `session_optout_allowed()` and returns the
/// unconfined arm, so a cell that omitted the install would measure the plain
/// syscall and report a false escape.
#[cfg(all(test, unix))]
mod backup_copy_tier_confinement {
    use super::{BackupEnv, ForceExdev, backup_copy_then_unlink, backup_rename_or_copy};
    use fast_io::confinement::{
        Activation, DaemonState, LocalInsecureLinks, Role, install_session,
    };
    use std::fs;
    use std::os::unix::fs::symlink;

    /// A cross-device backup copies through the same walk the backup rename
    /// uses, so an interior symlink out of the confinement root is refused
    /// instead of followed. The cell asserts on what the out-of-root directory
    /// holds: a plain path copy writes the pre-image there.
    ///
    /// upstream: `backup.c:943-959` - `copy_file()` under
    /// `operator_path_resolve`.
    #[test]
    fn cross_device_backup_copy_refuses_an_escaping_interior_symlink() {
        let temp = test_support::create_tempdir();
        let module = temp.path().join("module");
        let outside = temp.path().join("outside");
        fs::create_dir(&module).expect("module");
        fs::create_dir(&outside).expect("outside");
        symlink("../outside", module.join("esc")).expect("esc");
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(module.clone()),
        });
        let original = module.join("file.bin");
        fs::write(&original, b"pre-image").expect("pre-image");
        let env = BackupEnv {
            sandbox: None,
            dest_dir: None,
            metadata_opts: None,
            fsync: false,
        };

        let _force = ForceExdev::new();
        let result = backup_rename_or_copy(&original, &module.join("esc/file.bin~"), env);

        assert!(result.is_err(), "the escaping backup must be refused");
        assert!(
            !outside.join("file.bin~").exists(),
            "the pre-image must not be copied outside the root"
        );
        assert_eq!(fs::read(&original).expect("original"), b"pre-image");
    }

    /// Positive control: the same copy tier into the root succeeds, so the
    /// refusal above is the walk and not a broken fallback.
    #[test]
    fn cross_device_backup_copy_lands_inside_the_root() {
        let temp = test_support::create_tempdir();
        let module = temp.path().join("module");
        fs::create_dir(&module).expect("module");
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(module.clone()),
        });
        let original = module.join("file.bin");
        fs::write(&original, b"pre-image").expect("pre-image");
        let env = BackupEnv {
            sandbox: None,
            dest_dir: None,
            metadata_opts: None,
            fsync: true,
        };

        let _force = ForceExdev::new();
        let copied = backup_rename_or_copy(&original, &module.join("file.bin~"), env)
            .expect("in-root backup");

        assert!(copied, "the forced EXDEV must take the copy tier");
        assert_eq!(
            fs::read(module.join("file.bin~")).expect("backup"),
            b"pre-image"
        );
        assert!(!original.exists(), "the copy tier unlinks the pre-image");
    }

    /// WHY: until its owner is set, the backup belongs to the user that runs the
    /// copy. With the mode of the old file, a setuid file of an ordinary user is
    /// a setuid file of root for that time, and a file only its group may read
    /// can be read by another group. The mode is set last, without `--perms` too.
    #[test]
    fn cross_device_backup_is_private_until_its_mode_is_set() {
        use std::os::unix::fs::PermissionsExt;

        let temp = test_support::create_tempdir();
        let original = temp.path().join("file.bin");
        let backup = temp.path().join("file.bin~");
        let mode = || fs::metadata(&backup).expect("backup").permissions().mode() & 0o7777;
        let without_perms = metadata::MetadataOptions::new().preserve_permissions(false);
        let env = BackupEnv {
            sandbox: None,
            dest_dir: None,
            metadata_opts: Some(&without_perms),
            fsync: false,
        };
        let write_original = || {
            fs::write(&original, b"pre-image").expect("pre-image");
            fs::set_permissions(&original, fs::Permissions::from_mode(0o4750)).expect("chmod");
        };

        write_original();
        backup_copy_then_unlink(env, &original, &backup).expect("copy");
        assert_eq!(mode(), 0o700, "before the attributes are set");

        write_original();
        let _force = ForceExdev::new();
        backup_rename_or_copy(&original, &backup, env).expect("backup");
        assert_eq!(mode(), 0o4750, "after the attributes are set");
    }
}

#[cfg(all(test, unix))]
mod confined_partial_basis_cleanup {
    use super::{DiskCommitConfig, remove_partial_basis_confined};
    use fast_io::confinement::{
        Activation, DaemonState, LocalInsecureLinks, Role, install_session,
    };
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::sync::Arc;

    /// `module/` is both the destination root and the confinement root.
    fn confine_to(module: &Path) {
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(module.to_path_buf()),
        });
    }

    /// A non-daemon client with NO `--confine-root`, which is what the
    /// `malicious-server-partial-basis-symlink-overwrite` cell runs. Installed
    /// explicitly rather than left to the process default so the cell states
    /// the variable it holds at zero instead of inheriting it.
    ///
    /// upstream: `syscall.c:189-190` - `confinement_root()` returns NULL for a
    /// non-daemon caller, so nothing here is a divergence to work around.
    fn confine_to_nothing() {
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: None,
        });
    }

    fn config_for(module: &Path) -> DiskCommitConfig {
        let sandbox = Arc::new(fast_io::DirSandbox::open_root(module).expect("open sandbox"));
        DiskCommitConfig {
            sandbox: Some(sandbox),
            dest_dir: Some(module.to_path_buf()),
            ..DiskCommitConfig::default()
        }
    }

    /// The assertion is on WHAT THE OUT-OF-TREE FILE CONTAINS, not on the call
    /// reporting an error: the removal is best-effort and returns nothing, so
    /// only the victim's survival distinguishes a refusal from a success.
    #[test]
    fn partial_basis_cleanup_refuses_a_partial_dir_symlink_escaping_the_root() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let module = root.join("module");
        std::fs::create_dir(&module).expect("module");
        std::fs::create_dir(root.join("outside")).expect("outside");
        let victim = root.join("outside/secret");
        std::fs::write(&victim, b"OUTSIDE").expect("secret");
        symlink("../outside", module.join(".partial")).expect("partial-dir symlink");
        confine_to(&module);

        remove_partial_basis_confined(&config_for(&module), &module.join(".partial/secret"));

        assert!(
            victim.exists(),
            "partial-basis cleanup must not delete a file outside the destination tree",
        );
        assert_eq!(std::fs::read(&victim).expect("victim readable"), b"OUTSIDE");
    }

    /// A NON-DAEMON CLIENT PULL HAS NO CONFINEMENT ROOT, and must refuse the
    /// escape anyway.
    ///
    /// This is the `malicious-server-partial-basis-symlink-overwrite` fixture
    /// as the cell actually plants it: the malicious server forges
    /// `ITEM_BASIS_TYPE_FOLLOWS` + `FNAMECMP_PARTIAL_DIR`, the client runs with
    /// `--partial-dir=.rsync-partial` and NO `--confine-root`, and the planted
    /// `--partial-dir` symlink is ABSOLUTE and owned by the receiver's own euid
    /// so that any policy trusting euid-owned symlinks follows it.
    ///
    /// The cell above installs a confinement root, so it cannot see this: with
    /// `SESSION_ROOT` unset, `ConfinedFallback`'s ownership walk trusts the
    /// euid-owned link and `outside_session_root` has nothing to judge against.
    /// What refuses here is the sandbox ANCHOR, not a root - upstream reaches
    /// the same refusal the same way, by anchoring
    /// `secure_relative_open(NULL, fnamecmp, ...)` on `AT_FDCWD` after the
    /// receiver `change_dir()`d onto the destination (`receiver.c:1220-1226`),
    /// with `confine_root` left NULL for a non-daemon client
    /// (`syscall.c:189-190`).
    ///
    /// ⚠ The escaping component is the PREFIX `.rsync-partial`, not the leaf.
    /// `unlink(2)` never follows a terminal symlink, so a leaf-symlink fixture
    /// would measure nothing.
    #[test]
    fn partial_basis_cleanup_refuses_an_absolute_partial_dir_without_a_confine_root() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let module = root.join("module");
        std::fs::create_dir_all(module.join("escape")).expect("escape dir");
        std::fs::create_dir(root.join("outside")).expect("outside");
        let victim = root.join("outside/victim");
        std::fs::write(&victim, b"OUTSIDE").expect("victim");
        // Absolute target, euid-owned: the ownership walk trusts it.
        symlink(root.join("outside"), module.join("escape/.rsync-partial"))
            .expect("absolute partial-dir symlink");
        confine_to_nothing();

        remove_partial_basis_confined(
            &config_for(&module),
            &module.join("escape/.rsync-partial/victim"),
        );

        assert!(
            victim.exists(),
            "with no confinement root the sandbox anchor is the only thing \
             standing between a peer-planted absolute --partial-dir symlink \
             and an arbitrary client-local file",
        );
        assert_eq!(std::fs::read(&victim).expect("victim readable"), b"OUTSIDE");
    }

    /// Non-vacuity companion for the ROOTLESS cell above: on a session with no
    /// confinement root, a nested in-tree basis reached through a legitimate
    /// RELATIVE directory symlink is still removed.
    ///
    /// Without this, "refuse every nested removal" passes the cell above and
    /// ships an availability regression: a plain `oc-rsync -a --partial-dir=...
    /// src/ dst/` into a `dst/` whose subdirectory is a symlink would stop
    /// cleaning up its own partial basis. upstream splices a relative in-tree
    /// target back into the walk (`syscall.c:3576`) rather than refusing it.
    #[test]
    fn partial_basis_cleanup_follows_a_relative_in_tree_partial_dir_without_a_confine_root() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let module = root.join("module");
        std::fs::create_dir_all(module.join("real")).expect("real dir");
        symlink("real", module.join("sub")).expect("in-tree relative symlink");
        let basis = module.join("real/payload.bin");
        std::fs::write(&basis, b"stale partial basis").expect("basis");
        confine_to_nothing();

        remove_partial_basis_confined(&config_for(&module), &module.join("sub/payload.bin"));

        assert!(
            !basis.exists(),
            "an in-tree basis behind a relative directory symlink must still \
             be removed; refusing it is an availability regression, not a fix"
        );
    }

    /// Non-vacuity companion: on the SAME confined session, a genuine in-tree
    /// partial basis is still removed. Without this the escape cell above
    /// would also pass if the routing had turned the removal into a blanket
    /// no-op, which is a silent availability regression rather than a fix.
    #[test]
    fn partial_basis_cleanup_still_removes_an_in_tree_basis() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let module = root.join("module");
        std::fs::create_dir_all(module.join(".partial")).expect("partial dir");
        let basis = module.join(".partial/payload.bin");
        std::fs::write(&basis, b"stale partial basis").expect("basis");
        confine_to(&module);

        remove_partial_basis_confined(&config_for(&module), &basis);

        assert!(
            !basis.exists(),
            "an in-tree partial basis must still be removed"
        );
    }
}
