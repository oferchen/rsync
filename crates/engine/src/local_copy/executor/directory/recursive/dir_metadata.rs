//! Final directory metadata application and completion recording.
//!
//! Applies ownership, permissions, timestamps, ACLs, and extended attributes
//! to directories after all their contents have been transferred.

// upstream: receiver.c - directory metadata finalization after recv_files()

use std::fs;
#[cfg(unix)]
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use super::super::super::destination_directory_metadata;
#[cfg(any(
    all(unix, any(feature = "acl", feature = "xattr")),
    all(windows, feature = "acl")
))]
use crate::local_copy::LocalCopyExecution;
#[cfg(all(any(unix, windows), feature = "acl"))]
use crate::local_copy::apply_source_acls_if_requested;
#[cfg(all(unix, feature = "xattr"))]
use crate::local_copy::sync_xattrs_if_requested;
use crate::local_copy::{CopyContext, LocalCopyError, LocalCopyRecord, SourceAttrs};
use ::metadata::apply_directory_metadata_with_options;

/// The directory frame being finalized, with the stats the metadata apply reads.
pub(super) struct DirectoryFinalize<'a> {
    /// Source directory supplying the metadata to propagate.
    pub source: &'a Path,
    /// Destination directory receiving it.
    pub destination: &'a Path,
    /// Source stat carrying mode, ownership and timestamps.
    pub metadata: &'a fs::Metadata,
    /// `--relative` path when the operand materialized implied parents.
    pub relative: Option<&'a Path>,
    /// The destination's stat from BEFORE this transfer materialised it (`None`
    /// when this run created it), feeding the `dest_mode()` exists split -
    /// upstream generator.c:2292 judges `exists` by the pre-mkdir `statret`.
    pub pre_transfer_meta: Option<&'a fast_io::EntryMetadata>,
}

/// Applies final metadata to a directory after all contents have been processed.
///
/// This includes permissions, timestamps (unless omit_dir_times is enabled),
/// extended attributes, and ACLs. When `dir.relative` covers more than one
/// component, propagates the source's directory mtime onto each intermediate
/// component materialized by `--relative` so they do not carry wall-clock
/// timestamps from `create_dir_all`.
pub(super) fn apply_final_directory_metadata(
    context: &mut CopyContext,
    dir: &DirectoryFinalize<'_>,
    attrs: &SourceAttrs,
    #[cfg(any(
        all(unix, any(feature = "acl", feature = "xattr")),
        all(windows, feature = "acl")
    ))]
    mode: LocalCopyExecution,
    #[cfg(all(unix, feature = "xattr"))] preserve_xattrs: bool,
    #[cfg(all(any(unix, windows), feature = "acl"))] preserve_acls: bool,
) -> Result<(), LocalCopyError> {
    let &DirectoryFinalize {
        source,
        destination,
        metadata,
        relative,
        pre_transfer_meta,
    } = dir;
    let metadata_options = if context.omit_dir_times_enabled() {
        context.metadata_options().preserve_times(false)
    } else {
        context.metadata_options()
    };
    #[cfg(windows)]
    if let Err(error) = fast_io::destination_at::resolve_directory(destination)
        && fast_io::is_symlink_refusal(&error)
    {
        #[cfg(feature = "acl")]
        let acl_differs =
            preserve_acls && crate::local_copy::windows_acl_differs(source, destination);
        #[cfg(not(feature = "acl"))]
        let acl_differs = false;
        let mode_differs = metadata_options.permissions()
            && fs::metadata(destination).is_ok_and(|found| {
                found.permissions().readonly() != metadata.permissions().readonly()
            });
        // rsync 3.5.2 leaves a directory behind a link that leaves the
        // destination as it is. It reports a mode or an ACL that it would have
        // changed; it says nothing about the refused time.
        if acl_differs || mode_differs {
            crate::local_copy::report_generator_failure(
                context,
                &format!(
                    "failed to set permissions on {}",
                    crate::local_copy::full_fname(destination)
                ),
                &error,
            );
        }
        return Ok(());
    }

    // upstream: generator.c:2331 - the generator's set_file_attrs() on the
    // directory. A trailing-slash source root is the flist entry `.`, which
    // full_fname() renders as `<dest>/.`.
    let applied = apply_directory_metadata_with_options(
        destination,
        metadata,
        metadata_options.clone(),
        pre_transfer_meta,
    );
    let fname = directory_fname(context, destination);
    context.settle_set_file_attrs_named("generator", applied, &fname)?;

    // upstream: generator.c:2341-2350 - a directory whose real mode lacks owner
    // rwx is kept writable during the transfer so its contents, and the deferred
    // deletions/updates that run in the final flush, can still write into it;
    // the real (restricted) mode is reinstated LAST in touch_up_dirs
    // (generator.c:3084 fix_dir_perms). Applying the restricted mode (e.g.
    // 0555) now, before the deferred flush, makes a local --delete-after /
    // --delay-updates / in-place --backup copy fail EACCES when the deferred
    // rename/unlink tries to write into the now read-only directory.
    #[cfg(unix)]
    let restore_mode = keep_directory_writable(
        context,
        destination,
        metadata,
        &metadata_options,
        pre_transfer_meta,
        &fname,
    )?;
    #[cfg(not(unix))]
    let restore_mode: Option<u32> = None;

    // Record the directory for the final touch-up pass. Late in-directory
    // mutations (delayed-update renames, deletions, backups) bump this
    // directory's mtime after we set it here, so a single final pass re-applies
    // the recorded source mtime and reinstates the restricted mode once
    // everything else is done.
    // upstream: generator.c:3055-3101 touch_up_dirs() re-touches directory perms
    // and mtimes after the delayed-update and deletion phases complete.
    let mtime = metadata_options
        .times()
        .then(|| fast_io::modified_filetime(metadata));
    if mtime.is_some() || restore_mode.is_some() {
        context.record_finalized_directory(destination, mtime, restore_mode);
    }

    // upstream: generator.c:2238 - implied parent dirs are finalized via
    // set_file_attrs() when --implied-dirs is active (the default). With
    // --no-implied-dirs upstream skips them via FLAG_IMPLIED_DIR.
    if let Some(rel) = relative
        && context.implied_dirs_enabled()
    {
        apply_relative_intermediate_dir_mtimes(
            context,
            source,
            destination,
            rel,
            &metadata_options,
        )?;
    }

    #[cfg(all(unix, feature = "xattr"))]
    sync_xattrs_if_requested(
        preserve_xattrs,
        mode,
        attrs.xattrs.as_ref(),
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
        attrs,
        destination,
        true,
        Some(context.destination_root()),
    )?;

    // Suppress unused variable warnings when features are disabled
    let _ = (source, attrs);

    Ok(())
}

/// A directory's name as `full_fname()` renders it. A trailing-slash source
/// root is the file-list entry `.`, so the destination root is `<dest>/.`.
fn directory_fname(context: &CopyContext, destination: &Path) -> String {
    let fname = logging::full_fname(destination);
    if destination == context.destination_root() {
        return format!("{}/.\"", fname.strip_suffix('"').unwrap_or(&fname));
    }
    fname
}

/// Keeps a directory whose applied mode lacks full owner `rwx` temporarily
/// writable so the deferred deletions/updates in the final flush can still
/// write into it, returning the restricted mode for `touch_up_dirs` to
/// reinstate last (or `None` when no restore is due).
///
/// Mirrors upstream `generator.c:2341-2350`: when not root, not `--fake-super`
/// (upstream's `am_root = -1` makes `!am_root` false), and the applied mode
/// lacks full owner `rwx` (`(file->mode & S_IRWXU) != S_IRWXU`), the generator
/// chmods the directory to `mode | S_IRWXU` and sets `need_retouch_dir_perms`.
/// The gate carries NO `--perms` condition - it is `!am_root && (file->mode &
/// S_IRWXU) != S_IRWXU && dir_tweaking`, and `dir_tweaking = !(list_only ||
/// solo_file || dry_run)` (generator.c:3275), all of which hold on this apply
/// path. The tested mode is the one the directory SHOULD have (`file->mode`
/// after `dest_mode()`), not the one on disk: when the directory belongs to
/// another user and `-p` could not set its mode, that failure is already
/// reported and a target with owner `rwx` asks for no raise. A directory this
/// run created is read back instead, which keeps an inherited setgid bit.
///
/// A refused raise is reported and the transfer goes on (generator.c:2343-2350,
/// `FERROR_XFER`, exit 23): the directory may still be writable through its
/// group or other bits, so its contents must not be given up here.
///
/// The restore is narrower than the raise: `touch_up_dirs` reinstates the
/// strict mode only when `fix_dir_perms = !am_root && !(file->mode & S_IWUSR)`
/// (generator.c:3084). An owner-writable-but-not-executable mode therefore
/// keeps the transient owner-`rwx` bits on disk (e.g. source 0644 lands 0744),
/// which is upstream's observed residue.
///
/// With `--keep-dirlinks` the name may be a symlink to the directory. Its own
/// mode says nothing then, so the mode is computed. The raise is tried even if
/// the directory has the raised mode already: upstream always tries it and
/// reports the refusal.
#[cfg(unix)]
fn keep_directory_writable(
    context: &mut CopyContext,
    destination: &Path,
    metadata: &fs::Metadata,
    metadata_options: &::metadata::MetadataOptions,
    pre_transfer_meta: Option<&fast_io::EntryMetadata>,
    fname: &str,
) -> Result<Option<u32>, LocalCopyError> {
    use std::os::unix::fs::PermissionsExt;

    // upstream: generator.c:2341 gate - !am_root (false under --fake-super,
    // which stashes the intended mode in an xattr instead of the inode).
    if metadata_options.fake_super_enabled() || ::metadata::am_root() {
        return Ok(None);
    }

    let mode = if pre_transfer_meta.is_some() {
        ::metadata::directory_dest_mode(
            destination,
            metadata.permissions().mode(),
            metadata_options,
            pre_transfer_meta,
        )
    } else {
        destination_directory_metadata(context.entered_root(), destination)
            .map_err(|error| LocalCopyError::io("stat", destination, error))?
            .mode()
            & 0o7777
    };
    // upstream: generator.c:2341 - (file->mode & S_IRWXU) != S_IRWXU.
    if mode & 0o700 == 0o700 {
        return Ok(None);
    }

    // upstream: generator.c:2342-2343 - gen_entry_chmod(fname, file, mode | S_IRWXU).
    if let Err(error) = context.set_directory_mode(destination, mode | 0o700) {
        // `--super` sets upstream's am_root, which tries no chmod here.
        if !metadata_options.am_root() {
            crate::local_copy::report_generator_failure(
                context,
                &format!("failed to modify permissions on {fname}"),
                &error,
            );
        }
        return Ok(None);
    }
    // upstream: generator.c:3084 - fix_dir_perms = !am_root && !(file->mode &
    // S_IWUSR): only an owner-non-writable mode is reinstated last.
    Ok((mode & 0o200 == 0).then_some(mode))
}

/// When [`open_listed_parent`] is called.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentVisit {
    /// Before anything is written below the directory.
    First,
    /// Right after the source's attributes were applied, which may have closed it
    /// for the sources that follow.
    Applied,
}

/// Gives the owner full access to a directory that `--relative` lists above a
/// source, so that the copy can work below it. `existing` is what was there
/// before this visit. A mode without the owner's write bit comes back at the end
/// of the run.
///
/// upstream: generator.c:2331-2350 - a listed parent is a directory like any
/// other: it gets its mode and then `S_IRWXU`, ahead of what is below it.
/// generator.c:3084-3089 gives back a mode without `S_IWUSR`. With incremental
/// recursion that can come too early there: `-rR src/./a/sub` into an `a` of mode
/// 400 or 000 then fails. Here the mode comes back last.
#[cfg(unix)]
pub(crate) fn open_listed_parent(
    context: &mut CopyContext,
    destination: &Path,
    source: &fs::Metadata,
    existing: &fast_io::EntryMetadata,
    visit: ParentVisit,
) {
    use std::os::unix::fs::PermissionsExt;

    let options = context.metadata_options();
    // upstream: generator.c:3275 - `dir_tweaking` is off in these runs.
    let reads_only = context.mode().is_dry_run() || context.list_only_enabled();
    if reads_only || options.fake_super_enabled() || ::metadata::am_root() {
        return;
    }
    let mode = source.permissions().mode();
    let target = ::metadata::directory_dest_mode(destination, mode, &options, Some(existing));
    let is_closed = |mode: u32| mode & 0o700 != 0o700;
    let now = match visit {
        ParentVisit::First => existing.mode(),
        ParentVisit::Applied => target,
    };
    if !is_closed(now) {
        return;
    }
    match context.set_directory_mode(destination, target | 0o700) {
        Ok(()) if target & 0o200 == 0 => {
            context.record_finalized_directory(destination, None, Some(target));
        }
        // Without a raise it is the change that applying the attributes repeats
        // and reports. `--super` sets upstream's am_root, which tries no chmod.
        Err(error) if visit == ParentVisit::First && is_closed(target) && !options.am_root() => {
            let fname = logging::full_fname(destination);
            crate::local_copy::report_generator_failure(
                context,
                &format!("failed to modify permissions on {fname}"),
                &error,
            );
        }
        _ => {}
    }
}

/// Non-Unix stub: POSIX directory write/traversal bits do not apply.
#[cfg(not(unix))]
pub(crate) fn open_listed_parent(
    _context: &mut CopyContext,
    _destination: &Path,
    _source: &fs::Metadata,
    _existing: &fast_io::EntryMetadata,
    _visit: ParentVisit,
) {
}

/// Chmods a pre-existing directory to its during-transfer mode BEFORE its
/// contents are written, so a restrictive destination mode (e.g. 0555) cannot
/// fail every write into it with `EACCES`.
///
/// Mirrors the first-visit ordering of upstream `recv_generator()`: the
/// directory arm rewrites `file->mode = dest_mode(...)` (generator.c:2292,
/// `exists` judged by the pre-mkdir `statret`), `set_file_attrs()` chmods the
/// directory to it (generator.c:2331), and the owner-`rwx` raise follows
/// immediately (generator.c:2341-2350) - all before any of the directory's
/// contents transfer. oc defers the strict `set_file_attrs()` chmod to
/// [`apply_final_directory_metadata`], which is unobservable for a freshly
/// created directory (its `create_dir` mode is already owner-writable), but a
/// PRE-EXISTING directory keeps its on-disk bits until then, so the
/// during-transfer mode must land here.
///
/// A refused chmod is not reported here: [`apply_final_directory_metadata`]
/// makes the same change for every directory that is kept and prints the one
/// line upstream prints. Only with `--prune-empty-dirs` does it run after the
/// contents. A directory that is pruned there needs no line, as upstream never
/// visits it, and an error that ends the whole run in between is the one that is
/// shown.
#[cfg(unix)]
pub(super) fn keep_preexisting_directory_writable(
    context: &CopyContext,
    destination: &Path,
    metadata: &fs::Metadata,
    pre_transfer_meta: Option<&fast_io::EntryMetadata>,
) {
    use std::os::unix::fs::PermissionsExt;

    let Some(pre_transfer) = pre_transfer_meta else {
        return;
    };
    let metadata_options = context.metadata_options();
    // upstream: generator.c:2341 gate - !am_root (false under --fake-super).
    if metadata_options.fake_super_enabled() || ::metadata::am_root() {
        return;
    }
    let target = ::metadata::directory_dest_mode(
        destination,
        metadata.permissions().mode(),
        &metadata_options,
        Some(pre_transfer),
    );
    // upstream: generator.c:2341-2343 - raise to mode | S_IRWXU when the
    // target lacks full owner rwx; otherwise the first-visit chmod lands the
    // target itself (set_file_attrs at generator.c:2333).
    let during = if target & 0o700 == 0o700 {
        target
    } else {
        target | 0o700
    };
    if pre_transfer.mode() & 0o7777 == during {
        return;
    }
    let _ = context.set_directory_mode(destination, during);
}

/// Non-Unix stub: POSIX directory write/traversal bits do not apply.
#[cfg(not(unix))]
pub(super) fn keep_preexisting_directory_writable(
    _context: &CopyContext,
    _destination: &Path,
    _metadata: &fs::Metadata,
    _pre_transfer_meta: Option<&fast_io::EntryMetadata>,
) {
}

/// Reproduces upstream's transfer-root self-lock when a `--chmod` strips the
/// root directory's owner-execute bit.
///
/// upstream: generator.c:2331-2350 - the generator chmods a directory to its
/// tweaked mode and then re-adds owner-`rwx` (`do_chmod_at(fname, mode | S_IRWXU)`)
/// so it can write the directory's contents. The transfer root is addressed as
/// `dst/.`, so that re-add chmod must resolve `.` *inside* `dst`; a tweak that
/// removed owner-execute makes it fail with `EACCES` (generator.c:2344-2346 "failed
/// to modify permissions on %s") and the generator can no longer stat or create
/// the root's contents. Nothing under it transfers and rsync exits 23.
/// Non-root directories are addressed by name and never take this path, so the
/// caller scopes the check to the transfer root (`relative == None`).
///
/// Returns `Ok(Some(error))` when the root self-locks - after leaving it at the
/// strict tweaked mode and recording an I/O error (exit 23) - so the caller
/// skips the root's contents and its metadata finalization. Returns `Ok(None)`
/// when no `--chmod` is active, the tweak keeps owner execute, or the root has
/// not been materialised yet.
///
/// `pre_transfer_meta` is the root's stat from BEFORE this transfer
/// materialised it (`None` when this run created it): without `--perms`,
/// `dest_mode()` (rsync.c:475-476) keeps an existing root's own bits, so only
/// a fresh root (or a `--perms` transfer) can self-lock on the tweaked mode.
#[cfg(unix)]
pub(super) fn enforce_transfer_root_self_lock(
    context: &mut CopyContext,
    destination: &Path,
    metadata: &fs::Metadata,
    pre_transfer_meta: Option<&fast_io::EntryMetadata>,
) -> Result<Option<LocalCopyError>, LocalCopyError> {
    // upstream: generator.c:2341 - the transfer-root owner-rwx re-add (whose
    // failure is the self-lock) is guarded by `!am_root`. Under --fake-super
    // upstream sets am_root = -1, so `!am_root` is false and the strict tweaked
    // mode is never applied to the real inode: set_stat_xattr() (rsync.c:734)
    // forces the directory to 0700 and stashes the intended mode in the
    // `user.rsync.%stat` xattr. The root therefore cannot self-lock, so skip the
    // check entirely and let the fake-super permission apply do its work.
    if context.options().fake_super_enabled() {
        return Ok(None);
    }

    // Materialisation gate only: the strict-mode chmod below needs a root
    // directory on disk. The `dest_mode()` exists split runs on the caller's
    // PRE-transfer stat instead - this post-mkdir stat would make a root this
    // run just created look pre-existing and mask the fresh-root self-lock.
    let existing = destination_directory_metadata(context.entered_root(), destination).ok();
    if !existing
        .as_ref()
        .is_some_and(fast_io::EntryMetadata::is_dir)
    {
        return Ok(None);
    }

    let options = context.metadata_options();
    let Some((tweaked, self_locks)) = ::metadata::transfer_root_chmod_self_lock(
        destination,
        metadata,
        &options,
        pre_transfer_meta,
    )
    .map_err(crate::local_copy::map_metadata_error)?
    else {
        return Ok(None);
    };
    if !self_locks {
        return Ok(None);
    }

    // Apply the strict tweaked mode to the root, self-locking it exactly as
    // upstream's set_file_attrs() does before it fails to re-add owner-rwx.
    fast_io::destination_at::set_permissions(destination, tweaked)
        .map_err(|error| LocalCopyError::io("modify permissions on", destination, error))?;

    // upstream: generator.c:2342-2343 gen_entry_chmod("dst/.", mode | S_IRWXU) - fails
    // with EACCES because `.` can no longer be resolved inside the now
    // owner-non-executable root. Trigger the identical OS error to report it.
    let dot = destination.join(".");
    let io_error = match fast_io::destination_at::set_permissions(&dot, tweaked | 0o700) {
        Err(error) => error,
        Ok(()) => io::Error::new(io::ErrorKind::PermissionDenied, "Permission denied"),
    };
    context.record_generator_io_error();
    Ok(Some(LocalCopyError::io(
        "modify permissions on",
        dot,
        io_error,
    )))
}

/// Non-Unix stub: permission-driven self-lock does not apply without POSIX
/// directory-execute traversal semantics.
#[cfg(not(unix))]
pub(super) fn enforce_transfer_root_self_lock(
    _context: &mut CopyContext,
    _destination: &Path,
    _metadata: &fs::Metadata,
    _pre_transfer_meta: Option<&fast_io::EntryMetadata>,
) -> Result<Option<LocalCopyError>, LocalCopyError> {
    Ok(None)
}

/// Records directory completion statistics and pending records.
#[inline]
pub(super) fn record_directory_completion(
    context: &mut CopyContext,
    creation_record_pending: bool,
    pending_record: Option<LocalCopyRecord>,
) {
    context.summary_mut().record_directory_total();
    if creation_record_pending {
        context.summary_mut().record_directory();
    }
    if let Some(record) = pending_record {
        context.record(record);
    }
}

/// Propagates source mtime/permissions onto each intermediate directory
/// materialized along the `--relative` chain.
///
/// Upstream rsync's `generator.c::make_path()` walks the same chain and each
/// implied parent is finalized by `recv_generator()` with the source dir's
/// metadata. Our local-copy executor materializes the chain via
/// `prepare_parent_directory` + `create_dir_all`, which leaves intermediate
/// components stamped with the current wall-clock time and trips the
/// `relative` testsuite check.
///
/// For `relative = down/3/deep` we replay every ancestor (`down`, `down/3`)
/// against its source counterpart and apply the same directory metadata
/// options used for the leaf. The leaf itself is handled by the caller and
/// is skipped here.
fn apply_relative_intermediate_dir_mtimes(
    context: &mut CopyContext,
    source: &Path,
    destination: &Path,
    relative: &Path,
    metadata_options: &::metadata::MetadataOptions,
) -> Result<(), LocalCopyError> {
    let Some(source_root) = strip_relative_suffix(source, relative) else {
        return Ok(());
    };
    let Some(destination_root) = strip_relative_suffix(destination, relative) else {
        return Ok(());
    };

    let components: Vec<&std::ffi::OsStr> = relative.iter().collect();
    if components.len() <= 1 {
        return Ok(());
    }

    let mut accumulated = PathBuf::new();
    for component in &components[..components.len() - 1] {
        accumulated.push(component);
        let src_dir = source_root.join(&accumulated);
        let dst_dir = destination_root.join(&accumulated);

        let src_meta = match fs::symlink_metadata(&src_dir) {
            Ok(meta) if meta.file_type().is_dir() => meta,
            _ => continue,
        };

        let Ok(dst_meta) = fast_io::destination_at::entry_metadata(&dst_dir) else {
            continue;
        };
        if !dst_meta.file_type().is_dir() {
            continue;
        }

        // The intermediate already exists on disk here (whether pre-existing
        // or just materialized by `create_dir_all`), so its current stat is
        // the best available `dest_mode()` exists input: a `--chmod` without
        // `--perms` keeps its bits rather than rewriting them.
        // upstream: an implied directory is a file-list entry, so a refused
        // step is the generator's per-entry set_file_attrs() line (rsync.c:
        // 685-688, 784-785, 814-817) and the walk goes on.
        let applied = apply_directory_metadata_with_options(
            &dst_dir,
            &src_meta,
            metadata_options.clone(),
            Some(&dst_meta),
        );
        context.settle_set_file_attrs("generator", applied)?;
    }

    Ok(())
}

/// Strips `relative` from the trailing path components of `path`, returning
/// the prefix root. Mirrors how the executor joins `<root>/<relative>` to
/// derive per-source destinations.
fn strip_relative_suffix(path: &Path, relative: &Path) -> Option<PathBuf> {
    let path_components: Vec<_> = path.components().collect();
    let rel_components: Vec<_> = relative.components().collect();
    if rel_components.len() > path_components.len() {
        return None;
    }
    let split = path_components.len() - rel_components.len();
    for (idx, rel) in rel_components.iter().enumerate() {
        if path_components[split + idx].as_os_str() != rel.as_os_str() {
            return None;
        }
    }
    let mut root = PathBuf::new();
    for component in &path_components[..split] {
        root.push(component.as_os_str());
    }
    Some(root)
}

#[cfg(test)]
mod tests {
    use super::strip_relative_suffix;
    use std::path::{Path, PathBuf};

    #[test]
    fn strip_relative_suffix_drops_matching_tail() {
        let path = PathBuf::from("/dst/down/3/deep");
        let relative = Path::new("down/3/deep");
        assert_eq!(
            strip_relative_suffix(&path, relative),
            Some(PathBuf::from("/dst")),
        );
    }

    #[test]
    fn strip_relative_suffix_returns_none_on_mismatch() {
        let path = PathBuf::from("/dst/other/3/deep");
        let relative = Path::new("down/3/deep");
        assert_eq!(strip_relative_suffix(&path, relative), None);
    }

    #[test]
    fn strip_relative_suffix_returns_none_when_relative_longer() {
        let path = PathBuf::from("/dst/deep");
        let relative = Path::new("down/3/deep");
        assert_eq!(strip_relative_suffix(&path, relative), None);
    }
}

#[cfg(all(test, unix))]
mod swap_tests {
    use super::{
        ParentVisit, keep_directory_writable, keep_preexisting_directory_writable,
        open_listed_parent,
    };
    use crate::local_copy::{CopyContext, LocalCopyExecution, LocalCopyOptions};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    /// A pinned destination `dst` with a closed directory `a`, and a directory
    /// `outside` that a symlink in the place of `a` leads to.
    struct Trees {
        temp: tempfile::TempDir,
    }

    impl Drop for Trees {
        fn drop(&mut self) {
            fast_io::confinement::clear_destination_root();
        }
    }

    impl Trees {
        fn new() -> Self {
            let trees = Self {
                temp: tempfile::tempdir().expect("tempdir"),
            };
            for (name, mode) in [("src", 0o755), ("dst/a", 0o500), ("outside", 0o750)] {
                let dir = trees.path(name);
                fs::create_dir_all(&dir).expect("directory");
                fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).expect("chmod");
            }
            let dest = trees.path("dst");
            let anchor = fast_io::operator_open_destination(&dest).expect("open dst");
            fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dst");
            trees
        }

        fn path(&self, name: &str) -> PathBuf {
            self.temp.path().join(name)
        }

        fn context(&self) -> CopyContext<'static> {
            CopyContext::new(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default(),
                None,
                self.path("dst"),
            )
        }

        fn swap(&self) {
            fs::remove_dir(self.path("dst/a")).expect("remove");
            symlink(self.path("outside"), self.path("dst/a")).expect("swap");
        }

        fn mode(&self, name: &str) -> u32 {
            let meta = fs::symlink_metadata(self.path(name)).expect("stat");
            meta.permissions().mode() & 0o777
        }
    }

    fn is_root() -> bool {
        let root = platform::privilege::effective_uid() == 0;
        if root {
            eprintln!("skipped: root opens no directory");
        }
        root
    }

    /// WHY: the directory is looked at first and changed after that. A symlink
    /// put in its place in between leads to a directory that is not part of the
    /// copy. Its mode must stay, now and when modes are given back at the end.
    #[test]
    fn a_parent_swapped_for_a_symlink_leaves_the_outside_mode_alone() {
        if is_root() {
            return;
        }
        for swap_first in [true, false] {
            let trees = Trees::new();
            let parent = trees.path("dst/a");
            let mut context = trees.context();
            let seen = fast_io::destination_at::entry_metadata(&parent).expect("stat");
            let source = fs::metadata(trees.path("src")).expect("source");
            if swap_first {
                trees.swap();
            }
            open_listed_parent(&mut context, &parent, &source, &seen, ParentVisit::First);
            if !swap_first {
                assert_eq!(trees.mode("dst/a"), 0o700);
                trees.swap();
            }
            context.touch_up_dirs();
            assert_eq!(
                trees.mode("outside"),
                0o750,
                "swapped before the raise: {swap_first}"
            );
        }
    }

    /// WHY: the same holds for a directory that the walk copies into. It is opened
    /// before its contents and once more when its attributes are applied.
    #[test]
    fn a_walked_directory_swapped_for_a_symlink_leaves_the_outside_mode_alone() {
        type Open = fn(&mut CopyContext, &Path, &fs::Metadata, &fast_io::EntryMetadata);
        let opens: [(&str, Open); 2] = [
            ("before the contents", |context, path, source, seen| {
                keep_preexisting_directory_writable(context, path, source, Some(seen));
            }),
            ("with the attributes", |context, path, source, seen| {
                let options = context.metadata_options();
                keep_directory_writable(context, path, source, &options, Some(seen), "a")
                    .expect("a refusal is reported, not returned");
            }),
        ];
        if is_root() {
            return;
        }
        for (when, open) in opens {
            for swapped in [false, true] {
                let trees = Trees::new();
                let path = trees.path("dst/a");
                let seen = fast_io::destination_at::entry_metadata(&path).expect("stat");
                let source = fs::metadata(trees.path("src")).expect("source");
                if swapped {
                    trees.swap();
                }
                open(&mut trees.context(), &path, &source, &seen);
                if !swapped {
                    assert_eq!(trees.mode("dst/a"), 0o700, "{when}");
                }
                assert_eq!(trees.mode("outside"), 0o750, "{when}, swapped: {swapped}");
            }
        }
    }
}
