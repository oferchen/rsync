//! Backup file creation for `--backup` and `--backup-dir`.
//!
//! Computes backup paths (with optional suffix and directory prefix) and
//! creates the backup copy or symlink before the destination is overwritten.
//!
//! upstream: backup.c:make_backup() - backup path computation and creation

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::commit_failure::{CommitOp, attach_commit_op};
use crate::local_copy::LocalCopyError;
use crate::local_copy::context::BackupStrategy;
#[cfg(not(unix))]
use crate::local_copy::create_symlink;

/// Duplicates a destination's pre-transfer bytes into the operator-named
/// backup path, resolving that path with the ownership walk and confining the
/// result to the session's confinement root.
///
/// Used by the `--inplace --backup` paths, where the destination inode is
/// rewritten in place rather than replaced, so the pre-image must be COPIED
/// aside instead of renamed.
///
/// upstream: generator.c:2763-2769 and generator.c:2806-2826 - the in-place
/// backup BYPASSES `make_backup()`, so the generator raises
/// `operator_path_resolve` around `get_backup_name()` and the `copy_file()` /
/// `do_open_at()` that follow, clearing it again on every exit path. Without
/// it the open of `backupptr` resolves with libc and FOLLOWS a symlink planted
/// at the `--backup-dir` leaf. `std::fs::copy` has exactly that behaviour,
/// which is what upstream's `operator-path-inplace-backup-dir` cell observes as
/// an escape out of the transfer tree.
///
/// `operator_path_resolve` is BOTH halves of upstream's rule, so the open is
/// the confined one: the ownership walk follows a trusted-owned symlink by
/// design, and a non-chrooted daemon's own `--backup-dir` entries are
/// trusted-owned by construction, so ownership alone would let a backup entry
/// pointing outside the module carry an in-module file's contents out of it
/// (syscall.c:289-335 `abspath_outside_confinement()`). A session with no
/// confinement root - every plain local client - is unaffected: there is
/// nothing to be outside of.
///
/// Permissions are taken from the source and applied through the open
/// descriptor, matching `fs::copy` (and upstream's
/// `copy_file(..., back_file->mode)`) without ever re-resolving the path the
/// walk has already vetted.
///
/// The source is read beneath the pinned destination, as upstream's
/// `copy_file()` opens it by a name relative to the destination it entered
/// (util1.c:497-498), so a destination swapped after the walk cannot hand
/// another directory's file to the backup. Its metadata comes from the open
/// descriptor before the copy, so it describes the bytes that were copied,
/// and is returned for the caller's `set_file_attrs()` on the backup.
///
/// Any previous backup at `backup_path` is unlinked first and the new one is
/// created exclusively, as upstream does (generator.c:2809-2817,
/// util1.c:352-381 `unlink_and_reopen()`): a name that is not a removable file
/// - a directory, say - fails the unlink instead of being written through.
///
/// The backup is closed with the result checked: a filesystem that defers its
/// writes reports a failed one there, and then the old file must stay.
/// upstream: rsync 3.5.3 util1.c `copy_file_from_fd()`.
///
/// The error names the step that failed, so a caller can print upstream's
/// `unlink %s`, `open %s` or `close failed on %s` line. A vanished source fails the
/// [`BackupCopyStep::Source`] step with [`io::ErrorKind::NotFound`], so callers
/// keep their "nothing to back up" arm.
pub fn copy_pre_image_to_backup(
    source: &Path,
    backup_path: &Path,
) -> Result<fs::Metadata, BackupCopyError> {
    let failed = |step| move |error| BackupCopyError { step, error };
    let mut reader =
        fast_io::destination_at::open_read(source).map_err(failed(BackupCopyStep::Source))?;
    let source_meta = reader.metadata().map_err(failed(BackupCopyStep::Source))?;
    let permissions = source_meta.permissions();

    remove_previous_backup(backup_path).map_err(failed(BackupCopyStep::Unlink))?;

    #[cfg(unix)]
    let mut writer = {
        use std::os::unix::fs::PermissionsExt as _;

        // Mask to the permission bits: `mode()` carries the file-type bits too,
        // and only the low 12 are meaningful as an `O_CREAT` mode.
        fast_io::operator_open_create_new_confined(backup_path, permissions.mode() & 0o7777)
            .map_err(failed(BackupCopyStep::Create))?
    };
    // Non-Unix has no ownership walk to run; degrade to a plain create, as the
    // other operator-path helpers do.
    #[cfg(not(unix))]
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(backup_path)
        .map_err(failed(BackupCopyStep::Create))?;

    io::copy(&mut reader, &mut writer).map_err(failed(BackupCopyStep::Copy))?;
    writer
        .set_permissions(permissions)
        .map_err(failed(BackupCopyStep::Copy))?;
    crate::local_copy::overrides::close_backup(writer).map_err(failed(BackupCopyStep::Close))?;
    Ok(source_meta)
}

/// The step of [`copy_pre_image_to_backup`] that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupCopyStep {
    /// Opening or stating the pre-image.
    Source,
    /// Removing the previous backup (upstream's `unlink %s`).
    Unlink,
    /// Creating the new backup (upstream's `open %s`).
    Create,
    /// Copying the bytes or applying the mode.
    Copy,
    /// Closing the finished backup (upstream's `close failed on %s`).
    Close,
}

/// A failed [`copy_pre_image_to_backup`]: the step and its I/O error.
#[derive(Debug)]
pub struct BackupCopyError {
    /// The step that failed.
    pub step: BackupCopyStep,
    /// The error that step returned.
    pub error: io::Error,
}

impl From<BackupCopyError> for io::Error {
    fn from(failure: BackupCopyError) -> Self {
        failure.error
    }
}

/// Removes the backup a previous run left at `path`; a missing one is not an
/// error. upstream: util1.c:356 `robust_unlink(dest) && errno != ENOENT`.
fn remove_previous_backup(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let removed = fast_io::operator_remove_file_confined(path);
    #[cfg(not(unix))]
    let removed = fs::remove_file(path);
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Computes the backup file path for a destination file.
///
/// When `backup_dir` is `Some`, the backup is placed under that directory
/// preserving the relative path structure. Otherwise, the backup is placed
/// alongside the destination with the given `suffix` appended.
///
/// # Upstream Reference
///
/// - `backup.c:get_backup_name()` - path computation for backup files
#[must_use]
pub fn compute_backup_path(
    destination_root: &Path,
    destination: &Path,
    relative: Option<&Path>,
    backup_dir: Option<&Path>,
    suffix: &OsStr,
) -> PathBuf {
    let relative_path = if let Some(rel) = relative {
        rel.to_path_buf()
    } else if let Ok(stripped) = destination.strip_prefix(destination_root) {
        if stripped.as_os_str().is_empty() {
            destination
                .file_name()
                .map_or_else(|| PathBuf::from(destination), PathBuf::from)
        } else {
            stripped.to_path_buf()
        }
    } else if let Some(name) = destination.file_name() {
        PathBuf::from(name)
    } else {
        PathBuf::from(destination)
    };

    let mut backup_name = relative_path
        .file_name()
        .map_or_else(|| OsString::from("backup"), std::ffi::OsStr::to_os_string);
    if !suffix.is_empty() {
        backup_name.push(suffix);
    }

    let mut base = if let Some(dir) = backup_dir {
        let mut base = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            destination_root.join(dir)
        };
        if let Some(parent) = relative_path.parent()
            && !parent.as_os_str().is_empty()
        {
            base = base.join(parent);
        }
        base
    } else {
        destination
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    };

    base.push(backup_name);
    base
}

/// Creates the intermediate directories leading to a backup path, mirroring
/// upstream's `copy_valid_path` (backup.c:360-481).
///
/// For each path element that does not yet exist, a directory is created and -
/// when `--backup-dir` is in use - the corresponding destination directory's
/// mode/owner/mtime is copied onto it, exactly as upstream does after each
/// `do_mkdir_at` via `x_stat` + `make_file` + `set_file_attrs`
/// (backup.c:409-469). Pre-existing directories are left untouched, matching
/// upstream's `EEXIST`/`validate_backup_dir` skip (backup.c:412-416).
///
/// A path element that exists but is not a directory is cleared before the
/// directory is created, mirroring `validate_backup_dir` (backup.c:329-347),
/// where a non-directory triggers `delete_item(...DEL_FOR_BACKUP|DEL_RECURSE)`
/// so the element can be recreated as a directory.
///
/// When `--backup-dir` is not set the backup lands alongside the destination
/// and every element already exists, so no directory is created and no
/// attribute copy is performed (upstream only runs `copy_valid_path` when
/// `backup_dir` is set - backup.c:487).
///
/// A failure to make the `--backup-dir` itself is tagged
/// [`CommitOp::BackupDir`]: upstream's `finish_transfer()` ends the run on it
/// without a message of its own.
pub(crate) fn create_backup_parents(
    destination_root: &Path,
    backup_dir: Option<&Path>,
    suffix: &OsStr,
    parent: &Path,
    metadata_options: &::metadata::MetadataOptions,
    cache: &BackupDirCache,
) -> io::Result<()> {
    if parent.as_os_str().is_empty() {
        return Ok(());
    }

    // Without --backup-dir the backup lands alongside the destination and its
    // parent already exists; upstream runs no copy_valid_path here (backup.c:487
    // vs :510), so a plain create_dir_all suffices with no attribute copy.
    let Some(backup_dir) = backup_dir else {
        return fs::create_dir_all(parent);
    };

    // Delegate the `--backup-dir` subtree to the shared helper. The local path
    // has no receiver sandbox to anchor against, so each element is created
    // through the ownership walk bound to the session's confinement root -
    // upstream's `do_mkdir_at()` under `make_backup()`'s `operator_path_resolve`
    // (backup.c:412, backup.c:988-992). `ACCESSPERMS` is upstream's mode and
    // 0o777 is what `create_dir_all` passed before, so the umask still decides
    // the bits.
    //
    // The root is the one element `get_backup_name()` makes itself, so its
    // failure is told apart from a failure below it.
    let backup_root = backup_dir_root(destination_root, backup_dir);
    let mut root_failed = false;
    create_backup_dir_parents(
        destination_root,
        backup_dir,
        suffix,
        parent,
        metadata_options,
        cache,
        |path| {
            let created = create_backup_dir_confined(path);
            root_failed |= created.is_err() && path == backup_root.as_path();
            created
        },
    )
    .map_err(|error| {
        if root_failed {
            attach_commit_op(CommitOp::BackupDir, &backup_root, error)
        } else {
            error
        }
    })
}

/// The directory a `--backup-dir` value names: itself when absolute, else
/// resolved against the destination the receiver entered.
fn backup_dir_root(destination_root: &Path, backup_dir: &Path) -> PathBuf {
    if backup_dir.is_absolute() {
        backup_dir.to_path_buf()
    } else {
        destination_root.join(backup_dir)
    }
}

/// Creates one element of a local `--backup-dir` chain through the ownership
/// walk, bound to the session's confinement root.
///
/// upstream: `make_backup()` raises `operator_path_resolve` around the whole
/// backup (backup.c:988-992). Both `make_path()` (backup.c:498) and
/// `do_mkdir_at(backup_dir_buf, ACCESSPERMS)` (backup.c:412) run inside it.
#[cfg(unix)]
fn create_backup_dir_confined(path: &Path) -> io::Result<()> {
    fast_io::operator_create_dir_all_confined(path, 0o777)
}

/// Non-Unix has no ownership walk to run; degrade to a plain recursive create,
/// as the other operator-path helpers on this file do.
#[cfg(not(unix))]
fn create_backup_dir_confined(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// Whether a transfer session has made its `--backup-dir`.
///
/// One instance lives for a whole session and is shared by every backup it
/// makes. The lock is held while a chain is walked, so two backups cannot
/// remove and create the same component at once.
///
/// Nothing below the root is remembered: another program can move a backup
/// directory away while the transfer runs, and a backup that relies on an
/// earlier look then has no place to go.
///
/// upstream: rsync 3.5.3 backup.c `backup_name()` - `static int initialized`.
#[derive(Debug, Default)]
pub struct BackupDirCache {
    root_made: Mutex<bool>,
}

/// Creates the `--backup-dir` parent tree for a backup path.
///
/// The directory the backup goes to is looked at for every backup. When it is
/// a directory, the whole chain above it is usable and nothing else is done.
/// Otherwise the backup root is made unless this session did so before, and
/// the chain below it is walked element by element: a directory is kept, a
/// non-directory (a symlink included) is removed and a missing element is
/// created with the attributes of the corresponding destination directory.
/// A non-directory whose name ends in the backup `suffix` can be a backup and
/// is not removed; see [`refuse_backup_over_directory`] for the reverse case.
///
/// The walk starts at `backup_dir`, never above it, which also avoids
/// misreading symlinked ancestors (e.g. macOS `/var` -> `/private/var`) as
/// obstructions.
///
/// Directory creation is delegated to `mkdir` so the network receiver commit
/// path can anchor the leaf `mkdir` through its destination sandbox dirfd
/// while the local path goes through the confined create. `mkdir` must be
/// idempotent for an already-existing directory and create missing ancestors.
/// Shared by the local-copy executor and the network receiver so a
/// `--backup-dir` subtree gets identical attribute inheritance and obstruction
/// handling regardless of transport.
///
/// upstream: rsync 3.5.3 backup.c `backup_name()` makes the root once, then
/// `copy_valid_path()` does one `do_lstat_at()` of the parent and walks the
/// chain only when that is not a directory.
pub fn create_backup_dir_parents<F>(
    destination_root: &Path,
    backup_dir: &Path,
    suffix: &OsStr,
    parent: &Path,
    metadata_options: &::metadata::MetadataOptions,
    cache: &BackupDirCache,
    mut mkdir: F,
) -> io::Result<()>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let backup_root = backup_dir_root(destination_root, backup_dir);
    let below_root = parent.strip_prefix(&backup_root);
    if let Ok(rel) = below_root
        && !rel.as_os_str().is_empty()
        && is_usable_backup_dir(&backup_root, rel, parent)
    {
        return Ok(());
    }

    let mut root_made = cache
        .root_made
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !*root_made {
        mkdir(&backup_root)?;
        *root_made = true;
    }
    let Ok(rel) = below_root else {
        // parent is not under backup_root (unexpected path shape); fall back to
        // a plain create so the backup still lands somewhere valid.
        return mkdir(parent);
    };
    let mut current = backup_root.clone();
    for component in rel.components() {
        current.push(component.as_os_str());
        ensure_backup_dir_element(
            destination_root,
            &backup_root,
            &current,
            suffix,
            metadata_options,
            &mut mkdir,
        )?;
    }
    Ok(())
}

/// Whether a backup can go to `parent`, which is `rel` below `backup_root`.
///
/// One look at `parent` proves the chain above it, also where the user has put
/// a symlink to a directory into the backup tree. A server that restricted its
/// own access cannot write behind a symlink that leaves its directories, so
/// there the chain must be free of symlinks; the walk then replaces them.
///
/// upstream: rsync 3.5.3 backup.c `copy_valid_path()` - "A searchable parent
/// proves the whole prefix is usable."
fn is_usable_backup_dir(backup_root: &Path, rel: &Path, parent: &Path) -> bool {
    backup_dir_element_metadata(parent).is_ok_and(|meta| meta.is_dir())
        && (!fast_io::landlock::paths_are_restricted() || is_plain_chain(backup_root, rel))
}

/// Whether `rel` leads to a directory below `root` without a symlink.
#[cfg(unix)]
fn is_plain_chain(root: &Path, rel: &Path) -> bool {
    use std::os::fd::AsFd as _;

    fs::File::open(root)
        .and_then(|root| fast_io::open_dir_beneath_nofollow(root.as_fd(), rel))
        .is_ok()
}

/// No server on these platforms restricts its access.
#[cfg(not(unix))]
fn is_plain_chain(_root: &Path, _rel: &Path) -> bool {
    true
}

/// Validates one element of a `--backup-dir` chain and creates it as a
/// directory carrying the corresponding destination directory's attributes.
fn ensure_backup_dir_element<F>(
    destination_root: &Path,
    backup_root: &Path,
    current: &Path,
    suffix: &OsStr,
    metadata_options: &::metadata::MetadataOptions,
    mkdir: &mut F,
) -> io::Result<()>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    match backup_dir_element_metadata(current) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        // upstream: rsync 3.5.3 backup.c validate_backup_dir()
        Ok(_) if has_backup_suffix(current, suffix) => {
            return Err(backup_name_collision(current));
        }
        // upstream: backup.c:329-347 - a non-directory (including a symlink) in
        // the way is removed so it can be recreated as a directory. A
        // non-directory is never a recursive tree, so a plain unlink mirrors
        // `delete_item` for this case (backup.c:344); the unlink drops a
        // symlink without following it, matching the `lstat`-based check.
        Ok(_) => remove_backup_dir_obstruction(current)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    mkdir(current)?;
    apply_backup_dir_attrs(destination_root, backup_root, current, metadata_options);
    Ok(())
}

/// Refuses a backup whose name is taken by a directory, when `--backup-dir`
/// and a non-empty suffix are in use.
///
/// The directory can hold the backups of `a.d/` while this one is the backup
/// of `a` with the suffix `.d`. In every other case the caller may clear the
/// name.
///
/// Called only after placing the backup failed, so a good backup pays nothing.
///
/// upstream: rsync 3.5.3 backup.c `make_backup_inner()` - `if (backup_dir &&
/// backup_suffix_len && S_ISDIR(bakst.st_mode))`.
///
/// # Errors
///
/// `EEXIST` tagged [`CommitOp::BackupCollision`] for a refused name.
pub fn refuse_backup_over_directory(
    backup_dir: Option<&Path>,
    suffix: &OsStr,
    backup_path: &Path,
) -> io::Result<()> {
    if backup_dir.is_some()
        && !suffix.is_empty()
        && backup_dir_element_metadata(backup_path).is_ok_and(|meta| meta.is_dir())
    {
        return Err(backup_name_collision(backup_path));
    }
    Ok(())
}

/// Whether the last name of `path` ends in a non-empty `suffix` with at least
/// one byte before it, as every suffixed backup does.
fn has_backup_suffix(path: &Path, suffix: &OsStr) -> bool {
    let suffix = suffix.as_encoded_bytes();
    !suffix.is_empty()
        && path.file_name().is_some_and(|name| {
            let name = name.as_encoded_bytes();
            name.len() > suffix.len() && name.ends_with(suffix)
        })
}

/// The refusal of `path`, with the errno upstream sets for it.
///
/// upstream: rsync 3.5.3 backup.c `backup_suffix_collision()` - `errno =
/// EEXIST`.
fn backup_name_collision(path: &Path) -> io::Error {
    #[cfg(unix)]
    const EXISTS: i32 = fast_io::errno::EEXIST;
    /// `ERROR_ALREADY_EXISTS`.
    #[cfg(not(unix))]
    const EXISTS: i32 = 183;
    attach_commit_op(
        CommitOp::BackupCollision,
        path,
        io::Error::from_raw_os_error(EXISTS),
    )
}

/// Stats one element of a `--backup-dir` chain without following it, through
/// the ownership walk bound to the session's confinement root.
///
/// upstream: `backup.c:323` `validate_backup_dir()` calls `do_lstat_at()`, whose
/// `operator_path_resolve` arm (`syscall.c:2754`, inside the shared
/// `do_xstat_at()`) resolves the parent with `owner_walk_parent()` and
/// `fstatat`s the leaf through it. The decision this stat feeds is "delete
/// whatever is here", so resolving it by path is what lets a flipped component
/// aim that deletion outside the tree.
#[cfg(unix)]
fn backup_dir_element_metadata(path: &Path) -> io::Result<fs::Metadata> {
    fast_io::operator_symlink_metadata_confined(path)
}

/// Non-Unix has no ownership walk to run; degrade to a plain `lstat`.
#[cfg(not(unix))]
fn backup_dir_element_metadata(path: &Path) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(path)
}

/// Removes a non-directory obstruction from a `--backup-dir` chain through the
/// ownership walk bound to the session's confinement root.
///
/// The confined stat above does not cover this: the component can be flipped
/// between the two, which is upstream's `backup-dir-symlink-race` shape, so the
/// unlink resolves its own parent chain.
///
/// upstream: `backup.c:329-347` `validate_backup_dir()` -
/// `delete_item(..., DEL_FOR_BACKUP | DEL_RECURSE)`, reaching `do_unlink_at()`
/// (`syscall.c:1265`) inside `make_backup()`'s `operator_path_resolve` window.
#[cfg(unix)]
fn remove_backup_dir_obstruction(path: &Path) -> io::Result<()> {
    fast_io::operator_remove_file_confined(path)
}

/// Non-Unix has no ownership walk to run; degrade to a plain unlink.
#[cfg(not(unix))]
fn remove_backup_dir_obstruction(path: &Path) -> io::Result<()> {
    fs::remove_file(path)
}

/// Copies a freshly-created backup subdirectory's attributes from the
/// corresponding destination directory, mirroring backup.c:426-461.
///
/// The backup subdirectory at `<backup_root>/<rel>` inherits from the
/// destination directory at `<destination_root>/<rel>`, matching upstream's
/// `x_stat(rel, ...)` where `rel` is the relative path under the transfer's
/// destination cwd (backup.c:367,428).
///
/// Best-effort: upstream logs and continues when the source stat or attribute
/// application fails (backup.c:428-429, 432-433), so a missing or unreadable
/// destination directory simply leaves the backup subdirectory with default
/// permissions rather than aborting the transfer.
fn apply_backup_dir_attrs(
    destination_root: &Path,
    backup_root: &Path,
    created: &Path,
    metadata_options: &::metadata::MetadataOptions,
) {
    let Ok(rel) = created.strip_prefix(backup_root) else {
        return;
    };
    if rel.as_os_str().is_empty() {
        return;
    }

    let source_dir = destination_root.join(rel);
    if let Ok(meta) = fs::symlink_metadata(&source_dir)
        && meta.is_dir()
    {
        // upstream: backup.c:459 set_file_attrs(backup_dir_buf, file, NULL,
        // NULL, 0) - the synthesized file_struct carries the destination
        // directory's stat mode VERBATIM and set_file_attrs chmods to
        // `file->mode` with no `dest_mode()` collapse: dest_mode() runs only
        // at generator.c:2292/2377 and receiver.c:1350, none of which sit on
        // the backup path. A `!preserve_perms` run therefore still copies the
        // destination directory's exact permission bits onto the backup
        // subdirectory (measured against rsync 3.5.1: dest dir 0707, -r
        // without -p, umask 022 -> backup dir 0707), so force the permission
        // leg on for this one apply while every other leg keeps the caller's
        // options.
        let attrs_options = metadata_options.clone().preserve_permissions(true);
        // `..` leads out of the destination, and the walk below its root refuses
        // it: the backup of a private directory would stay readable. Such a
        // directory gets the walk that confines the whole path.
        let climbs_out = backup_root
            .strip_prefix(destination_root)
            .is_ok_and(|tail| tail.components().any(|c| c == Component::ParentDir));
        let attrs_options = if climbs_out {
            attrs_options.with_destination_root(None)
        } else {
            attrs_options
        };
        let _ = ::metadata::apply_backup_metadata(created, &meta, &attrs_options);
    }
}

/// Copies a regular file, recreates a symlink, or re-materialises a
/// device/FIFO/socket node at the backup path.
///
/// Returns the [`BackupStrategy`] that placed the backup, or `None` when the
/// entry is a non-regular file that upstream declines to back up (mirrors
/// `backup.c:929-940`, where `make_backup` returns 3 and leaves no backup:
/// a device without `am_root && --devices`, or a special without
/// `--specials`).
/// upstream: backup.c:make_backup() - copy-tree fallback (COPY / SYMLINK /
/// DEVICE branches). Device and special nodes are recreated via do_mknod_at
/// (backup.c:901-908), gated on am_root+preserve_devices / preserve_specials.
pub(crate) fn copy_entry_to_backup(
    source: &Path,
    backup_path: &Path,
    file_type: impl Into<fast_io::EntryFileType>,
    devices_enabled: bool,
    specials_enabled: bool,
    fake_super: bool,
) -> Result<Option<BackupStrategy>, LocalCopyError> {
    let file_type: fast_io::EntryFileType = file_type.into();
    if file_type.is_file() {
        // upstream: backup.c:944 `copy_file(fname, buf, -1, file->mode)`, whose
        // destination open is `do_open_at()` via `unlink_and_reopen()`
        // (util1.c:374) and therefore takes the confined ownership walk inside
        // `make_backup()`'s `operator_path_resolve` window. `fs::copy` resolves
        // `backup_path` by path instead, so a symlink at the leaf - or at a
        // component flipped since the parent chain was validated - redirects
        // the pre-image out of the tree. Shared with the `--inplace` tier: it
        // is the same upstream `copy_file()` call with the same destination
        // policy.
        copy_pre_image_to_backup(source, backup_path)
            .map_err(|failure| LocalCopyError::io("create backup", backup_path, failure.error))?;
        return Ok(Some(BackupStrategy::Copy));
    }
    if file_type.is_symlink() {
        let target = fs::read_link(source)
            .map_err(|error| LocalCopyError::io("read symbolic link", source, error))?;
        create_backup_symlink(&target, source, backup_path)
            .map_err(|error| LocalCopyError::io("create symbolic link", backup_path, error))?;
        return Ok(Some(BackupStrategy::Symlink));
    }
    #[cfg(unix)]
    {
        copy_special_to_backup(
            source,
            backup_path,
            devices_enabled,
            specials_enabled,
            fake_super,
        )
    }
    #[cfg(not(unix))]
    {
        // Native Windows has no device/FIFO/socket nodes to back up; upstream's
        // do_mknod path is Unix-only, so there is nothing to recreate here.
        let _ = (
            source,
            backup_path,
            devices_enabled,
            specials_enabled,
            fake_super,
        );
        Ok(None)
    }
}

/// Recreates the pre-image symlink in the backup area with its parent chain
/// resolved by the ownership walk, bound to the session's confinement root.
///
/// Deliberately not folded into `create_symlink`: that one also materialises
/// the transfer's own symlinks, which are receiver paths and take the confined
/// beneath-walk rather than the ownership one.
///
/// upstream: `backup.c:920` `do_symlink_at(sl, buf)` inside `make_backup()`'s
/// `operator_path_resolve = 1` window (backup.c:988-992); `syscall.c:1389`
/// `do_symlink_at()` resolves the parent with `owner_walk_parent()` and creates
/// the leaf with `symlinkat`.
#[cfg(unix)]
fn create_backup_symlink(target: &Path, _source: &Path, backup_path: &Path) -> io::Result<()> {
    fast_io::operator_symlink_confined(target, backup_path)
}

/// Non-Unix has no ownership walk to run; degrade to the platform symlink
/// creation the transfer path uses.
#[cfg(not(unix))]
fn create_backup_symlink(target: &Path, source: &Path, backup_path: &Path) -> io::Result<()> {
    create_symlink(target, source, backup_path)
}

/// Re-materialises a device, FIFO, or socket node at `backup_path` from the
/// existing destination node at `source`, mirroring upstream
/// `backup.c:901-908`.
///
/// Returns `Some(BackupStrategy::Device)` once the node is recreated (upstream
/// emits `make_backup: DEVICE` for both devices and specials), or `None` when
/// the preserve gates decline it (upstream `make_backup` returns 3 without
/// placing a backup). Under `--fake-super` the node is virtualised as a `0600`
/// placeholder carrying the `%stat` xattr, matching `syscall.c:do_mknod_at()`'s
/// `am_root < 0` branch. The node may itself be such a placeholder, so under
/// `--fake-super` its type and device number are read from its `%stat` record:
/// the inode is a regular file and would be declined.
/// upstream: backup.c:806 `x_lstat(fname, &sx.st, NULL)`.
///
/// `backup_path` is operator-named - it is `--backup-dir` plus the transfer's
/// relative path - so the node is created through the ownership walk bound to
/// the session's confinement root rather than by a path-based `mknod(2)`. A
/// trusted-owned directory symlink standing where the operator named the backup
/// area is followed by the ownership half by design (a non-chrooted daemon owns
/// everything it creates), so without the root check this tier would
/// re-materialise the destination's pre-transfer node - and, through the
/// metadata reapply the caller performs afterwards, its mode, owner and times -
/// outside the module being served.
/// upstream: backup.c:901 - `(am_root && preserve_devices && IS_DEVICE(mode))
/// || (preserve_specials && IS_SPECIAL(mode))` gates `do_mknod_at`. am_root is
/// non-zero for real root, --super, and --fake-super (options.c:100).
#[cfg(unix)]
fn copy_special_to_backup(
    source: &Path,
    backup_path: &Path,
    devices_enabled: bool,
    specials_enabled: bool,
    fake_super: bool,
) -> Result<Option<BackupStrategy>, LocalCopyError> {
    let mut source_meta = fs::symlink_metadata(source)
        .map(fast_io::EntryMetadata::from)
        .map_err(|error| LocalCopyError::io("stat backup source", source, error))?;
    if fake_super {
        source_meta = crate::local_copy::fake_super_destination_stat(source, source_meta)?;
    }
    let source_type = source_meta.file_type();
    let is_device = source_type.is_char_device() || source_type.is_block_device();

    let should_backup = if is_device {
        (::metadata::am_root() || fake_super) && devices_enabled
    } else {
        (source_type.is_fifo() || source_type.is_socket()) && specials_enabled
    };
    if !should_backup {
        return Ok(None);
    }

    // upstream: backup.c:903 `do_mknod_at(buf, file->mode, sx.st.st_rdev)` -
    // one call for devices and specials alike, handed the source node's FULL
    // mode (file-type bits included) and its rdev word, which `mknodat` ignores
    // for a FIFO or socket.
    fast_io::operator_mknod_confined(
        backup_path,
        source_meta.mode(),
        source_meta.rdev(),
        fake_super,
    )
    .map_err(|error| LocalCopyError::io("create backup", backup_path, error))?;
    Ok(Some(BackupStrategy::Device))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;

    /// `copy_pre_image_to_backup` replaced a `std::fs::copy`, which carries the
    /// permission bits as well as the bytes. Dropping that second half would
    /// silently re-mode every `--inplace` backup.
    ///
    /// The backup is pre-created with a DIFFERENT mode on purpose: that is the
    /// only shape that discriminates. `O_CREAT` applies its mode argument to a
    /// NEW file only, so against a fresh path the open alone already produces
    /// the right bits and the test would pass whether or not the permissions
    /// are carried. The receiver path (`disk_commit`) has no metadata apply
    /// after the copy, so on a re-run over an existing backup this is the only
    /// thing setting its mode.
    #[test]
    fn copy_pre_image_to_backup_carries_content_and_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("dest");
        let backup = dir.path().join("dest~");
        fs::write(&source, b"PRE-IMAGE").expect("write source");
        fs::write(&backup, b"stale").expect("write pre-existing backup");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            fs::set_permissions(&source, fs::Permissions::from_mode(0o640)).expect("chmod source");
            fs::set_permissions(&backup, fs::Permissions::from_mode(0o600)).expect("chmod backup");
        }

        copy_pre_image_to_backup(&source, &backup).expect("copy the pre-image aside");

        assert_eq!(fs::read(&backup).expect("read backup"), b"PRE-IMAGE");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let mode = fs::metadata(&backup)
                .expect("stat backup")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o640, "backup must inherit the source mode");
        }
    }

    /// The pre-image is read beneath the pinned destination, as upstream's
    /// `copy_file()` opens it by a name relative to the destination it
    /// entered (util1.c:497-498). A destination swapped for a symlink after
    /// the walk must not hand the backup another directory's file - here the
    /// swapped-in directory has no such file at all, so a by-path read fails.
    #[cfg(unix)]
    #[test]
    fn copy_pre_image_to_backup_reads_the_pinned_destination_after_a_swap() {
        struct PinGuard;
        impl Drop for PinGuard {
            fn drop(&mut self) {
                fast_io::confinement::clear_destination_root();
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(dir.path()).expect("canonicalize");
        let dest = base.join("dest");
        fs::create_dir(&dest).expect("mkdir dest");
        fs::create_dir(base.join("outside")).expect("mkdir outside");
        fs::write(dest.join("f"), b"PRE-IMAGE").expect("write pre-image");
        let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
        let _guard = PinGuard;
        fs::rename(&dest, base.join("entered")).expect("move dest aside");
        std::os::unix::fs::symlink(base.join("outside"), &dest).expect("plant symlink");
        let backup = base.join("f~");

        copy_pre_image_to_backup(&dest.join("f"), &backup).expect("copy the pre-image aside");

        assert_eq!(fs::read(&backup).expect("read backup"), b"PRE-IMAGE");
    }

    /// upstream `robust_unlink`s an existing backup before creating the new one
    /// exclusively (`generator.c:2809-2809`), so a shorter pre-image never
    /// keeps the previous backup's tail.
    #[test]
    fn copy_pre_image_to_backup_truncates_a_longer_pre_existing_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("dest");
        let backup = dir.path().join("dest~");
        fs::write(&source, b"short").expect("write source");
        fs::write(&backup, b"a much longer previous backup").expect("write stale backup");

        copy_pre_image_to_backup(&source, &backup).expect("copy the pre-image aside");

        assert_eq!(fs::read(&backup).expect("read backup"), b"short");
    }

    /// Both call sites branch on this errno for their "nothing to back up" arm,
    /// mirroring `backup.c:make_backup` returning 3 for a vanished entry. It is
    /// the one part of `fs::copy`'s contract they actually depend on.
    #[test]
    fn copy_pre_image_to_backup_reports_notfound_for_a_vanished_source() {
        let dir = tempfile::tempdir().expect("tempdir");

        let error = copy_pre_image_to_backup(&dir.path().join("gone"), &dir.path().join("gone~"))
            .expect_err("a missing source cannot be backed up");

        assert_eq!(error.step, BackupCopyStep::Source);
        assert_eq!(error.error.kind(), io::ErrorKind::NotFound);
    }

    /// upstream's `robust_unlink()` fails on a directory at the backup name,
    /// and generator.c:2809-2817 reports `unlink %s` and skips the file. The
    /// directory must survive, and the failure must name the unlink step.
    #[cfg(unix)]
    #[test]
    fn copy_pre_image_to_backup_refuses_a_directory_at_the_backup_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("dest");
        let backup = dir.path().join("dest~");
        fs::write(&source, b"PRE-IMAGE").expect("write source");
        fs::create_dir_all(backup.join("inside")).expect("mkdir backup name");

        let error = copy_pre_image_to_backup(&source, &backup)
            .expect_err("a directory at the backup name cannot be replaced");

        assert_eq!(error.step, BackupCopyStep::Unlink);
        assert!(
            backup.join("inside").is_dir(),
            "the directory is left alone"
        );
    }

    /// A backup whose close fails may not hold what was written to it, so the
    /// caller has to be told before it touches the old file.
    ///
    /// upstream: rsync 3.5.3 util1.c `copy_file_from_fd()` returns -1.
    #[cfg(unix)]
    #[test]
    fn copy_pre_image_to_backup_reports_a_failed_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("dest");
        fs::write(&source, b"PRE-IMAGE").expect("write source");

        let error = crate::local_copy::with_refused_backup_close(|| {
            copy_pre_image_to_backup(&source, &dir.path().join("dest~"))
        })
        .expect_err("the close reports an error");

        assert_eq!(error.step, BackupCopyStep::Close);
        assert_eq!(error.error.raw_os_error(), Some(fast_io::errno::EIO));
    }

    /// generator.c:2809-2817 reports `open %s` when the exclusive create of
    /// the backup fails. A backup directory that does not exist makes the
    /// unlink a harmless ENOENT and the create the failing step.
    #[test]
    fn copy_pre_image_to_backup_reports_the_create_step() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("dest");
        fs::write(&source, b"PRE-IMAGE").expect("write source");

        let error = copy_pre_image_to_backup(&source, &dir.path().join("missing").join("dest"))
            .expect_err("a backup in a missing directory cannot be created");

        assert_eq!(error.step, BackupCopyStep::Create);
        assert_eq!(error.error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn compute_backup_path_with_suffix_only() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/file.txt"),
            None,
            None,
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/dest/file.txt~"));
    }

    #[test]
    fn compute_backup_path_with_empty_suffix() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/file.txt"),
            None,
            None,
            OsStr::new(""),
        );
        assert_eq!(result, PathBuf::from("/dest/file.txt"));
    }

    #[test]
    fn compute_backup_path_with_relative_path() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/subdir/file.txt"),
            Some(Path::new("subdir/file.txt")),
            None,
            OsStr::new(".bak"),
        );
        assert_eq!(result, PathBuf::from("/dest/subdir/file.txt.bak"));
    }

    #[test]
    fn compute_backup_path_with_absolute_backup_dir() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/file.txt"),
            None,
            Some(Path::new("/backup")),
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/backup/file.txt~"));
    }

    #[test]
    fn compute_backup_path_with_relative_backup_dir() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/file.txt"),
            None,
            Some(Path::new(".backups")),
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/dest/.backups/file.txt~"));
    }

    #[test]
    fn compute_backup_path_preserves_directory_structure_in_backup_dir() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/subdir/deep/file.txt"),
            Some(Path::new("subdir/deep/file.txt")),
            Some(Path::new("/backup")),
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/backup/subdir/deep/file.txt~"));
    }

    #[test]
    fn compute_backup_path_destination_is_root() {
        // When destination matches destination_root exactly
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest"),
            None,
            None,
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/dest~"));
    }

    #[test]
    fn compute_backup_path_destination_not_under_root() {
        // When destination is not under destination_root
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/other/file.txt"),
            None,
            None,
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/other/file.txt~"));
    }

    #[test]
    fn compute_backup_path_no_file_name() {
        // When destination has no file name (e.g., root path)
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/"),
            None,
            None,
            OsStr::new("~"),
        );
        // Should use "backup" as default name
        assert!(result.to_string_lossy().contains("backup"));
    }

    #[test]
    fn compute_backup_path_nested_with_backup_dir_and_relative() {
        let result = compute_backup_path(
            Path::new("/dest"),
            Path::new("/dest/a/b/c.txt"),
            Some(Path::new("a/b/c.txt")),
            Some(Path::new("/backups")),
            OsStr::new(".old"),
        );
        assert_eq!(result, PathBuf::from("/backups/a/b/c.txt.old"));
    }

    #[test]
    fn compute_backup_path_relative_backup_dir_with_subdirectory() {
        let result = compute_backup_path(
            Path::new("/project"),
            Path::new("/project/src/main.rs"),
            Some(Path::new("src/main.rs")),
            Some(Path::new("backup")),
            OsStr::new("~"),
        );
        assert_eq!(result, PathBuf::from("/project/backup/src/main.rs~"));
    }
    /// Runs [`create_backup_dir_parents`] with a plain recursive `mkdir`.
    fn ensure_parents(
        dest: &Path,
        backup: &Path,
        parent: &Path,
        cache: &BackupDirCache,
    ) -> io::Result<()> {
        create_backup_dir_parents(
            dest,
            backup,
            OsStr::new(".d"),
            parent,
            &::metadata::MetadataOptions::default(),
            cache,
            |path| fs::create_dir_all(path),
        )
    }
    /// Another program can move a backup directory away between two backups.
    /// The next backup needs a place to go, or the old file is lost: the chain
    /// is looked at again and made again, with the attributes of the
    /// destination directory.
    ///
    /// upstream: rsync 3.5.3 backup.c `copy_valid_path()`.
    #[test]
    fn a_backup_subdir_removed_during_the_session_is_made_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("dest");
        let backup = dir.path().join("backup");
        fs::create_dir_all(dest.join("a/b")).expect("dest/a/b");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(dest.join("a/b"), fs::Permissions::from_mode(0o710))
                .expect("chmod dest/a/b");
        }
        let sub = backup.join("a/b");
        let session = BackupDirCache::default();
        for (gone, moved) in [
            (sub.clone(), "moved-1"),
            (backup.join("a"), "moved-2"),
            (backup.clone(), "moved-3"),
        ] {
            ensure_parents(&dest, &backup, &sub, &session).expect("make the chain");
            fs::rename(&gone, dir.path().join(moved)).expect("move it away");

            ensure_parents(&dest, &backup, &sub, &session).expect("make the chain again");

            assert!(
                sub.is_dir(),
                "{gone:?} was moved away and must be made again"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = fs::metadata(&sub).expect("stat").permissions().mode() & 0o777;
                assert_eq!(mode, 0o710, "{gone:?}: attributes of dest/a/b");
            }
        }
    }

    /// A symlink put in the place of a backup directory is replaced by a
    /// directory again, so no backup is written where it points.
    ///
    /// upstream: rsync 3.5.3 backup.c `copy_valid_path()` - a parent that is
    /// not a directory sends the chain through `validate_backup_dir()`.
    #[cfg(unix)]
    #[test]
    fn a_symlink_swapped_in_for_a_backup_subdir_is_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("dest");
        let backup = dir.path().join("backup");
        let outside = dir.path().join("outside");
        fs::create_dir_all(dest.join("sub")).expect("dest/sub");
        fs::create_dir(&outside).expect("outside");
        let sub = backup.join("sub");
        let session = BackupDirCache::default();
        ensure_parents(&dest, &backup, &sub, &session).expect("first backup");
        fs::remove_dir(&sub).expect("remove backup/sub");
        std::os::unix::fs::symlink(&outside, &sub).expect("swap in symlink");

        ensure_parents(&dest, &backup, &sub, &session).expect("second backup");

        assert!(
            fs::symlink_metadata(&sub).expect("backup/sub").is_dir(),
            "the symlink must not stay in the backup chain"
        );
        assert!(outside.is_dir(), "what the symlink named is left alone");
    }

    /// A user can keep a part of the backup tree elsewhere behind a symlink.
    /// The directory of the backup is usable then, and that is all that is
    /// asked: the walk of the chain, which would replace the symlink by a new
    /// directory, does not run.
    ///
    /// upstream: rsync 3.5.3 backup.c `copy_valid_path()` returns after the
    /// one `do_lstat_at()` of the parent.
    #[cfg(unix)]
    #[test]
    fn a_symlink_above_a_usable_backup_dir_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("dest");
        let backup = dir.path().join("backup");
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(dest.join("a/b")).expect("dest/a/b");
        fs::create_dir_all(elsewhere.join("b")).expect("elsewhere/b");
        fs::create_dir(&backup).expect("backup");
        std::os::unix::fs::symlink(&elsewhere, backup.join("a")).expect("symlink");

        ensure_parents(
            &dest,
            &backup,
            &backup.join("a/b"),
            &BackupDirCache::default(),
        )
        .expect("the backup has a place to go");

        assert_eq!(fs::read_link(backup.join("a")).expect("kept"), elsewhere);
    }

    /// A usable parent needs no `mkdir`.
    #[test]
    fn a_usable_backup_parent_is_not_created_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("dest");
        let backup = dir.path().join("backup");
        fs::create_dir_all(dest.join("a/b")).expect("dest/a/b");
        let sub = backup.join("a/b");
        let session = BackupDirCache::default();
        ensure_parents(&dest, &backup, &sub, &session).expect("first backup");

        create_backup_dir_parents(
            &dest,
            &backup,
            OsStr::new(""),
            &sub,
            &::metadata::MetadataOptions::default(),
            &session,
            |path| panic!("mkdir({}) for a usable chain", path.display()),
        )
        .expect("second backup");
    }

    /// An obstruction in the place of a directory no earlier backup needed is
    /// cleared.
    #[test]
    fn backup_subdir_new_to_the_session_is_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("dest");
        let backup = dir.path().join("backup");
        fs::create_dir_all(dest.join("a/b")).expect("dest/a/b");
        fs::create_dir_all(dest.join("a/c")).expect("dest/a/c");
        let session = BackupDirCache::default();
        ensure_parents(&dest, &backup, &backup.join("a/b"), &session).expect("a/b");
        fs::write(backup.join("a/c"), b"obstruction").expect("plant obstruction");
        ensure_parents(&dest, &backup, &backup.join("a/c"), &session).expect("a/c");
        assert!(backup.join("a/b").is_dir());
        assert!(
            backup.join("a/c").is_dir(),
            "a/c is new to the session, so its obstruction is cleared"
        );
    }

    /// A file in the place of a backup directory can be the backup of another
    /// file when its name ends in the suffix. Removing it would lose that
    /// backup, so the name is refused; any other file is still cleared.
    ///
    /// upstream: rsync 3.5.3 backup.c `validate_backup_dir()`, which also
    /// asks for a name longer than the suffix.
    #[test]
    fn a_suffixed_backup_in_the_place_of_a_directory_is_refused() {
        use crate::commit_failure::commit_op_failure;

        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("dest");
        let backup = dir.path().join("backup");
        fs::create_dir(&backup).expect("backup");
        for (name, refused) in [("a.d", true), (".d", false), ("a.dd", false)] {
            fs::create_dir_all(dest.join(name)).expect("dest dir");
            let taken = backup.join(name);
            fs::write(&taken, b"older backup").expect("write older backup");

            let made = ensure_parents(&dest, &backup, &taken, &BackupDirCache::default());

            if refused {
                let error = made.expect_err("the name is taken by a backup");
                assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(
                    commit_op_failure(&error),
                    Some((CommitOp::BackupCollision, taken.as_path()))
                );
                assert_eq!(fs::read(&taken).expect("the backup stays"), b"older backup");
            } else {
                made.expect("not a suffixed name");
                assert!(taken.is_dir(), "{name} is cleared as before");
            }
        }
    }

    /// Only `--backup-dir` with a suffix can give a directory and a backup file
    /// the same name; in every other case the directory is an obstruction.
    #[test]
    fn a_directory_at_the_backup_name_is_refused_only_with_dir_and_suffix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let taken = dir.path().join("a.d");
        fs::create_dir(&taken).expect("mkdir");
        let (with_dir, suffix) = (Some(dir.path()), OsStr::new(".d"));

        refuse_backup_over_directory(with_dir, suffix, &taken).expect_err("both are set");
        refuse_backup_over_directory(None, suffix, &taken).expect("no --backup-dir");
        refuse_backup_over_directory(with_dir, OsStr::new(""), &taken).expect("no suffix");
        let file = dir.path().join("b.d");
        fs::write(&file, b"older backup").expect("write");
        refuse_backup_over_directory(with_dir, suffix, &file).expect("a file is replaced");
    }
    /// The mode of a new directory below `../bk` must be the private one of
    /// the destination directory it stands for, also when the options name the
    /// destination root, whose walk refuses `..`.
    /// upstream: backup.c:459 `set_file_attrs()` under `operator_path_resolve`.
    #[cfg(unix)]
    #[test]
    fn a_private_directory_stays_private_below_a_backup_dir_with_dotdot() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = fs::canonicalize(dir.path())
            .expect("canonicalize tempdir")
            .join("dest");
        fs::create_dir_all(dest.join("priv")).expect("create dest/priv");
        fs::set_permissions(dest.join("priv"), fs::Permissions::from_mode(0o700))
            .expect("chmod dest/priv");
        let root = ::metadata::DestinationRoot::new(dest.clone());
        let options = ::metadata::MetadataOptions::new()
            .with_destination_root(Some(std::sync::Arc::new(root)));
        for backup_dir in ["bk", "../bk"] {
            let element = dest.join(backup_dir).join("priv");
            create_backup_dir_parents(
                &dest,
                Path::new(backup_dir),
                OsStr::new(""),
                &element,
                &options,
                &BackupDirCache::default(),
                |path| fs::create_dir_all(path),
            )
            .expect("create the backup directory");
            let mode = fs::metadata(&element)
                .expect("stat the backup directory")
                .permissions()
                .mode();
            assert_eq!(mode & 0o7777, 0o700, "--backup-dir={backup_dir}");
        }
    }
}
