//! Cleanup coordination for temporary files and resources.
//!
//! Provides a global cleanup manager that tracks temporary files, partial
//! transfers, and other resources that need cleanup on shutdown or error.
//! Signal handlers and RAII guards in the `transfer` and `core` crates use
//! this registry to ensure stale temp files are removed on abnormal exit.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Global cleanup manager instance.
static CLEANUP_MANAGER: OnceLock<Mutex<CleanupManagerState>> = OnceLock::new();

/// An in-progress temp file and where its partial data should end up if the
/// transfer is cut short. Mirrors upstream's `cleanup_fname`/`cleanup_new_fname`
/// pair (`cleanup.c:cleanup_set()`): `temp` is the `.name.XXXXXX` staging file,
/// and `partial_dest` is the destination the partial is moved to on interrupt
/// (the real file for `--partial`, or the partial-dir entry for
/// `--partial-dir`). `None` means "no partial kept" - just unlink the temp.
/// `unlink`, when set, replaces the path-based finalisation with the owner's
/// own anchored removal.
struct PartialEntry {
    temp: PathBuf,
    partial_dest: Option<PathBuf>,
    tweak_mtime: bool,
    refuse_move: bool,
    refusal_notice: Option<String>,
    unlink: Option<Box<dyn FnOnce() + Send>>,
}

/// How the abort sweep removes a temp registered through
/// [`CleanupManager::create_swept_temp`].
///
/// The temp's path keys the registry entry; the owner's removal runs in
/// place of the path-based [`finalize_partial`].
pub struct TempUnlink {
    temp: PathBuf,
    unlink: Box<dyn FnOnce() + Send>,
}

impl TempUnlink {
    /// Pairs the temp at `temp` with the removal the abort sweep runs for it.
    pub fn new(temp: PathBuf, unlink: impl FnOnce() + Send + 'static) -> Self {
        Self {
            temp,
            unlink: Box::new(unlink),
        }
    }
}

impl std::fmt::Debug for TempUnlink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TempUnlink")
            .field("temp", &self.temp)
            .finish_non_exhaustive()
    }
}

/// Creates a `--partial-dir` with upstream's private 0700 mode.
///
/// upstream: `util1.c:handle_partial_dir()` - `do_mkdir_at(dir, 0700)`. The mode
/// is load-bearing rather than incidental: the partial dir holds a complete copy
/// of the file for the length of the transfer (and across runs, for a reserved
/// absolute dir), so a umask-derived 0755 exposes that content to every local
/// user. This is the single owner of the rule for both the abort path
/// ([`finalize_partial`]) and the `--delay-updates` staging path.
///
/// On unix *both* path decisions go through the ownership walk, because
/// upstream wraps both in `operator_path_resolve = 1`: the reuse probe
/// (`do_lstat_at`, `util1.c:1616`) and the create (`do_mkdir_at`,
/// `util1.c:1625`). An absolute `--partial-dir` names a location outside the
/// transfer tree, so a foreign-owned symlink planted at any component would
/// otherwise redirect the staged file - a complete copy of the source - out of
/// the tree. Probing with `Path::is_dir()` would defeat the walk on exactly the
/// case an operator hits most: a reserved absolute partial dir that already
/// exists, where the create is never reached at all.
///
/// Any missing ancestor is created first, matching what the abort path has
/// always done; upstream mkdirs only the final component and fails when the
/// parent is absent. Each level goes through its own walk.
pub fn create_partial_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        // `""`, `/`, `.` and `..` name a directory that already exists and have
        // no leaf for the walk to resolve.
        if dir.file_name().is_none() {
            return Ok(());
        }
        // upstream: util1.c:1616 - `do_lstat_at(dir, &st)` under
        // `operator_path_resolve`, so the reuse probe is confined by the same
        // rule as the create. A refusal propagates rather than degrading to an
        // unconfined create.
        match fast_io::operator_symlink_metadata(dir) {
            // upstream: util1.c:1617 acts only on `statret == 0 && !S_ISDIR`,
            // so an existing directory skips both the unlink and the mkdir
            // (util1.c:1625) and is reused as it stands.
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            // Something that is not a directory occupies the name.
            // Deviation from upstream: upstream unlinks it (util1.c:1618);
            // oc does not, and the
            // `operator_mkdir` below keeps today's behaviour of reporting the
            // resulting `EEXIST` as success. Left unchanged here on purpose:
            // this function also creates ancestors upstream never touches, so
            // an unlink placed here would delete beyond the leaf.
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = dir.parent()
                    && !parent.as_os_str().is_empty()
                {
                    create_partial_dir(parent)?;
                }
            }
            Err(error) => return Err(error),
        }
        fast_io::operator_mkdir(dir, 0o700)
    }
    #[cfg(not(unix))]
    {
        fast_io::entry_fs::create_dir_all(dir)
    }
}
/// Removes a non-directory occupying the `--partial-dir` name so the staging
/// directory can be created in its place.
///
/// A no-op when the name is absent or already a directory; the caller creates
/// it in the first case and reuses it in the second.
///
/// # Upstream Reference
///
/// - `rsync-3.5.2/util1.c:1616-1624` `handle_partial_dir()` - `do_lstat_at`
///   then, when the entry exists and is not a directory,
///   `do_unlink_at(dir) < 0` aborts, otherwise `do_mkdir_at` runs against the
///   cleared name. Without the unlink an obstruction is fatal, where upstream
///   clears it and proceeds.
///
/// Only the FINAL component is cleared. Upstream's `handle_partial_dir` names
/// exactly one directory, so an obstruction standing where an *ancestor*
/// belongs is not something upstream removes and is not removed here either -
/// it surfaces as the caller's create error.
///
/// The probe is `symlink_metadata`, so a symlink at the name is removed as the
/// non-directory it is rather than being followed to whatever it points at
/// (upstream's `do_lstat_at` makes the same choice).
///
/// # Errors
///
/// Surfaces the `lstat` error for anything other than "not found", and any
/// `unlink` error.
pub fn clear_partial_dir_obstruction(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        // A SYMLINK is deliberately left in place, which upstream would unlink.
        // Upstream can afford to because its unlink runs inside
        // `operator_path_resolve`, so a link leading out of the served tree is
        // refused rather than followed; oc cannot use that walk here (it
        // resolves from `/` and the daemon's Landlock ruleset admits only the
        // module root, measured). Removing the link unconfined would be worse
        // than not removing it: it destroys an operator-visible symlink AND
        // pre-empts the confined rename that currently refuses the escape.
        // Leaving it means the staging open follows the link and the confined
        // rename makes the refusal, which is upstream's outcome for that shape.
        Ok(metadata) if metadata.is_symlink() => Ok(()),
        Ok(_) => fast_io::entry_fs::remove_file(dir),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Removes an emptied `--partial-dir` once its staged file has been committed.
///
/// upstream: `util1.c:1596-1636 handle_partial_dir(fname, PDIR_DELETE)`, whose
/// delete half opens with `if (!create && *partial_dir == '/') return 1;`. An
/// ABSOLUTE `--partial-dir` is therefore never rmdir'd: it is operator-named,
/// it is reserved across runs, and it generally exists before the transfer
/// starts. Only a relative one - created beside each destination file and
/// belonging to that file's transfer - is swept away once emptied. Upstream
/// keeps both halves of the rule in one function, which is why this sits beside
/// [`create_partial_dir`] instead of being open-coded at each call site: the
/// rule had been written at one of oc's two removal sites and forgotten at the
/// other, and the forgotten one destroyed a pre-existing absolute partial-dir.
///
/// `partial_dir` is the configured option value - the string upstream tests
/// with `*partial_dir == '/'`. `None` means no `--partial-dir` was given, in
/// which case `--delay-updates` stages through upstream's implicit
/// `.~tmp~` (`options.c:347,2573` assign the literal `tmp_partialdir`), which is
/// relative and so always removable.
///
/// `staged_file` is the entry inside the directory; its parent is what gets
/// removed, exactly as upstream derives the directory by truncating
/// `partial_fname` at its last `'/'`.
///
/// Best-effort, like upstream's unchecked `do_rmdir_at`: a partial-dir that
/// still holds another file stays put.
pub fn remove_partial_dir(partial_dir: Option<&Path>, staged_file: &Path) {
    if partial_dir.is_some_and(Path::is_absolute) {
        return;
    }
    if let Some(dir) = staged_file.parent() {
        let _ = fast_io::entry_fs::remove_dir(dir);
    }
}
/// Whether `partial_dir` is a `--partial-dir` rsync 3.5.2's receiver cannot
/// reach through its secure relative open: a relative path with a `..`
/// component, unless a daemon re-anchors it at its module root.
///
/// A file in such a partial dir is never the transfer's basis, so a commit
/// never consumes it, and while confinement is active a move into it fails
/// (see [`refuse_partial_dir_move`]). A daemon re-anchors a `..` path at the
/// module root and lets the walk judge it, so it is not refused here - except
/// in a module chrooted to its own root, where upstream does not re-anchor.
///
/// upstream: syscall.c:3356 `am_daemon && (!am_chrooted || module_dirlen)`
/// (daemon re-anchor), syscall.c:3377-3381
/// (`EINVAL` for a `..` component), receiver.c:1082-1086 (a relative
/// partial-dir basis is opened through `secure_relative_open`) and
/// receiver.c:1109-1123 (a basis that fails that open is dropped).
#[must_use]
pub fn partial_dir_climbs(partial_dir: &Path) -> bool {
    partial_dir.is_relative()
        && (!fast_io::confinement::session_is_daemon()
            || fast_io::confinement::session_is_plain_chroot())
        && partial_dir
            .components()
            .any(|component| component == std::path::Component::ParentDir)
}

/// Refuses a move into `partial_dir` the way rsync 3.5.2's rename does.
///
/// The caller creates the partial dir first: upstream's
/// `handle_partial_dir(PDIR_CREATE)` resolves through the ownership walk,
/// which accepts `..`. The rename that follows resolves its relative side
/// through `secure_relative_open` and fails `EINVAL` for a `..` component.
/// `--insecure-links` turns that secure rename off, and so does a daemon
/// module chrooted to its own root: the move proceeds.
///
/// # Errors
///
/// `EINVAL` (`InvalidInput` off Unix) when [`partial_dir_climbs`] and the
/// session has not opted out of symlink confinement.
///
/// upstream: syscall.c:2090-2091 `do_rename_at()` takes a plain rename unless
/// `secure_relpath_active()` (syscall.c:117-130), then syscall.c:3377-3381.
pub fn refuse_partial_dir_move(partial_dir: &Path) -> std::io::Result<()> {
    if partial_dir_climbs(partial_dir)
        && !fast_io::confinement::session_optout_allowed()
        && !fast_io::confinement::session_is_plain_chroot()
    {
        return Err(climbing_partial_dir_refusal());
    }
    Ok(())
}

/// The error of a rename of `temp` into a partial dir that
/// [`refuse_partial_dir_move`] refuses.
///
/// The rename judges its two sides in order: a `--temp-dir` side the ownership
/// walk refuses fails first, with the walk's own error, and only then does the
/// `..` of the partial dir fail with `EINVAL`.
///
/// upstream: syscall.c:2126-2141 (source side), then the relative destination
/// side through `secure_relative_dirfd()` (syscall.c:3377-3381)
#[must_use]
pub fn refused_partial_dir_rename(temp: &Path) -> std::io::Error {
    #[cfg(unix)]
    if let Err(error) = fast_io::ConfinedFallback::transfer_relative().parent_at(temp) {
        return error;
    }
    #[cfg(not(unix))]
    let _ = temp;
    climbing_partial_dir_refusal()
}

fn climbing_partial_dir_refusal() -> std::io::Error {
    #[cfg(unix)]
    {
        std::io::Error::from_raw_os_error(fast_io::errno::EINVAL)
    }
    #[cfg(not(unix))]
    {
        std::io::ErrorKind::InvalidInput.into()
    }
}

/// Moves an interrupted temp file to its partial destination, or removes it.
///
/// upstream: `cleanup.c:_exit_cleanup()` calls `finish_transfer()` to rename the
/// temp onto `cleanup_new_fname` (creating the partial dir first via
/// `handle_partial_dir(PDIR_CREATE)`), tweaking the modtime to epoch 0 when the
/// partial lands on the real destination file so `--update` will not skip it.
/// With no partial destination it unlinks the temp (`do_unlink_at`).
///
/// Creating the partial dir is a PRECONDITION of the rename, not a best-effort
/// prelude: upstream guards `finish_transfer()` on it in both places
/// (`cleanup.c:169-170` has the call inside a `&&`; `receiver.c:1319-1323` reports
/// "Unable to create partial-dir for %s -- discarding %s" and `do_unlink_at`s
/// the temp). Renaming anyway would undo the ownership walk's refusal - the
/// rename resolves the same path with plain libc and lands the file exactly
/// where the walk declined to create the directory.
///
/// The rename and the epoch stamp reach the temp without following a symlink
/// another user planted, across filesystems too; a temp whose move fails is
/// unlinked.
///
/// `refuse_move` is [`refuse_partial_dir_move`]'s verdict for the partial dir:
/// the directory is still created, then the temp is unlinked instead of
/// moved, as upstream's `finish_transfer()` unlinks it when its rename fails
/// (rsync.c:919-925). Returns `true` only on that path, where upstream has
/// already printed the failed rename.
pub fn finalize_partial(
    temp: &Path,
    partial_dest: Option<&Path>,
    tweak_mtime: bool,
    refuse_move: bool,
) -> bool {
    let Some(dest) = partial_dest else {
        let _ = fast_io::entry_fs::remove_file(temp);
        return false;
    };
    if let Some(parent) = dest.parent()
        && create_partial_dir(parent).is_err()
    {
        // upstream: receiver.c:1324 `do_unlink_at(fnametmp)` - the
        // completed file is discarded rather than retained somewhere
        // the operator did not name.
        let _ = fast_io::entry_fs::remove_file(temp);
        return false;
    }
    if refuse_move {
        // upstream: rsync.c:923-925 - the temp is unlinked by its plain path.
        let _ = fast_io::entry_fs::remove_file(temp);
        return true;
    }
    // upstream: rsync.c:910-918 finish_transfer() - the temp gets its
    // attributes before the rename, so the partial never stands at the
    // destination with a current mtime. A temp whose directory the
    // walk refuses is not renamed either: the rename takes that walk.
    let stamped = if tweak_mtime {
        stamp_partial_epoch(temp)
    } else {
        Ok(())
    };
    let moved = match stamped.and_then(|()| promote_partial(temp, dest)) {
        // upstream: util1.c:634-660 robust_rename() - across
        // filesystems the temp is copied into place, then unlinked;
        // rsync.c:932-937 then sets the copy's attributes.
        Err(error) if fast_io::is_cross_device(&error) => {
            cross_device_promote(temp, dest).map(|()| {
                if tweak_mtime {
                    let _ = stamp_partial_epoch(dest);
                }
            })
        }
        moved => moved,
    };
    if moved.is_err() {
        // upstream: rsync.c:923-925 finish_transfer() - a failed
        // rename or copy unlinks the temp by its plain path
        // (do_unlink_at; operator_path_resolve is off there,
        // syscall.c:895-899), including after the ownership walk
        // refused the rename. An already-committed transfer leaves no
        // temp to remove.
        let _ = fast_io::entry_fs::remove_file(temp);
    }
    false
}

/// Renames an interrupted temp onto its partial destination without following
/// a symlink another user planted in either path.
///
/// An absolute `--temp-dir` side has its parent resolved by the ownership walk
/// and the destination side beneath the pinned destination, each on its own;
/// `--insecure-links` restores the plain rename.
///
/// upstream: cleanup.c:182-183 finish_transfer() -> robust_rename() ->
/// syscall.c:2126-2141 do_rename_at()
fn promote_partial(temp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::FORCE_EXDEV.with(std::cell::Cell::get) {
        #[cfg(unix)]
        let code = fast_io::errno::EXDEV;
        // ERROR_NOT_SAME_DEVICE
        #[cfg(not(unix))]
        let code = 17;
        return Err(std::io::Error::from_raw_os_error(code));
    }
    #[cfg(unix)]
    {
        fast_io::ConfinedFallback::transfer_relative().rename_at(temp, dest, true)
    }
    #[cfg(not(unix))]
    {
        fast_io::entry_fs::rename(temp, dest)
    }
}

/// Copies an interrupted temp onto its partial destination when the rename
/// crossed filesystems, then unlinks the temp.
///
/// An absolute side is resolved by the ownership walk, as 3.5.2 sets
/// `operator_path_resolve` around the copy and the unlink.
///
/// upstream: util1.c:634-660 robust_rename() `EXDEV` arm
fn cross_device_promote(temp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fast_io::confined_copy_then_unlink(None, temp, dest, false)
    }
    #[cfg(windows)]
    {
        if !fast_io::entry_fs::move_by_copy(temp, dest)? {
            super::encryption::warn_not_encrypted(dest);
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::copy(temp, dest)?;
        let _ = fast_io::entry_fs::remove_file(temp);
        Ok(())
    }
}

/// Sets the mtime of a kept partial to the epoch through a descriptor opened
/// beneath the directory [`promote_partial`] resolves. The leaf is never
/// followed: a symlink standing at the name keeps its target's time.
///
/// Only a directory that cannot be resolved is an error. Failing to open or
/// stamp the file itself is ignored, like upstream's unchecked result.
///
/// upstream: cleanup.c:174-178 (`cleanup_file->modtime = 0`), rsync.c:616-619
/// (op_pin opens the leaf `O_NOFOLLOW`), rsync.c:772-777
/// (`do_futimens(op_leaf_fd)`)
fn stamp_partial_epoch(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let epoch = Some(filetime::FileTime::from_unix_time(0, 0));
        match fast_io::set_path_times(path, None, epoch, false) {
            Err(error) if fast_io::is_symlink_refusal(&error) => Err(error),
            _ => Ok(()),
        }
    }
    #[cfg(not(windows))]
    {
        let times = std::fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH);
        #[cfg(unix)]
        let file = {
            use fast_io::open_flags::{O_CLOEXEC, O_NOCTTY, O_NOFOLLOW, O_NONBLOCK, O_RDONLY};
            use std::os::fd::AsFd;
            let flags = O_RDONLY | O_NONBLOCK | O_NOCTTY | O_CLOEXEC;
            let confined = fast_io::ConfinedFallback::transfer_relative();
            match confined.parent_at(path)? {
                Some((dir, leaf)) => fast_io::openat(dir.as_fd(), &leaf, flags | O_NOFOLLOW, 0),
                None => confined.open_at(path, flags, 0),
            }
        };
        #[cfg(not(unix))]
        let file = std::fs::File::options().write(true).open(path);
        if let Ok(file) = file {
            let _ = file.set_times(times);
        }
        Ok(())
    }
}

/// Cleanup manager for tracking and cleaning up temporary resources.
///
/// This type provides a global registry for temporary files and resources
/// that should be cleaned up on shutdown or error. It works with signal
/// handlers and RAII guards to ensure stale temp files are removed.
///
/// # Thread Safety
///
/// All methods are thread-safe and can be called from multiple threads
/// simultaneously. The internal state is protected by a mutex.
///
/// # Examples
///
/// ```
/// use engine::CleanupManager;
/// use std::path::PathBuf;
///
/// // Register a temp file for cleanup
/// let temp_file = PathBuf::from("/tmp/rsync.12345.tmp");
/// CleanupManager::global().register_temp_file(temp_file.clone());
///
/// // Do work...
///
/// // If successful, unregister so it's not cleaned up
/// CleanupManager::global().unregister_temp_file(&temp_file);
///
/// // Or if there's an error, cleanup all registered files
/// // CleanupManager::global().cleanup();
/// ```
#[derive(Debug)]
pub struct CleanupManager;

impl CleanupManager {
    /// Returns a reference to the global cleanup manager.
    ///
    /// This is the primary entry point for cleanup operations.
    #[must_use]
    pub fn global() -> &'static Self {
        let _ = CLEANUP_MANAGER.get_or_init(|| Mutex::new(CleanupManagerState::new()));
        &CLEANUP_MANAGER_INSTANCE
    }

    /// Registers a temporary file for cleanup.
    ///
    /// The file will be deleted when [`cleanup`](Self::cleanup) or
    /// [`cleanup_temp_files`](Self::cleanup_temp_files) is called,
    /// unless it is unregistered first.
    pub fn register_temp_file(&self, path: PathBuf) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.temp_files.insert(path);
        }
    }

    /// Unregisters a temporary file from cleanup.
    ///
    /// Call this when a temporary file has been successfully committed
    /// (renamed to its final destination) and should not be deleted
    /// during cleanup.
    pub fn unregister_temp_file(&self, path: &Path) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.temp_files.remove(path);
        }
    }

    /// Registers a cleanup callback to run on shutdown.
    ///
    /// The callback will be executed when [`cleanup`](Self::cleanup) is called.
    /// Callbacks are run in reverse order of registration (LIFO).
    pub fn register_cleanup(&self, callback: Box<dyn FnOnce() + Send>) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.cleanup_callbacks.push(callback);
        }
    }

    /// Performs cleanup of all registered resources.
    ///
    /// This method:
    /// 1. Runs all registered cleanup callbacks in reverse order (LIFO)
    /// 2. Deletes all registered temporary files
    /// 3. Clears all registered resources
    ///
    /// Cleanup errors are logged but do not prevent other cleanup from proceeding.
    pub fn cleanup(&self) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.cleanup();
        }
    }

    /// Cleans up only the registered temporary files.
    ///
    /// Similar to [`cleanup`](Self::cleanup) but only removes temporary files,
    /// without running cleanup callbacks.
    pub fn cleanup_temp_files(&self) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.cleanup_temp_files();
        }
    }

    /// Returns the number of registered temporary files.
    ///
    /// Primarily useful for testing and diagnostics.
    #[must_use]
    pub fn temp_file_count(&self) -> usize {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(state) = state.lock()
        {
            return state.temp_files.len();
        }
        0
    }

    /// Registers an in-progress temp file and its partial destination.
    ///
    /// Called when a `--partial`/`--partial-dir` staging file is opened so that
    /// a signal handler's abort path can finalise it even if the owning thread
    /// never returns to run its RAII guard. `partial_dest` is `None` for a
    /// non-partial transfer (the temp is simply unlinked on abort).
    /// `refuse_move` is passed on to [`finalize_partial`].
    pub fn register_partial(
        &self,
        temp: PathBuf,
        partial_dest: Option<PathBuf>,
        tweak_mtime: bool,
        refuse_move: bool,
    ) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.partials.retain(|entry| entry.temp != temp);
            state.partials.push(PartialEntry {
                temp,
                partial_dest,
                tweak_mtime,
                refuse_move,
                refusal_notice: None,
                unlink: None,
            });
        }
    }

    /// Registers a temp whose partial dir refuses the move, with the line the
    /// abort sweep prints when it refuses it.
    ///
    /// upstream: cleanup.c:183-184 runs `finish_transfer()` on the abort path;
    /// its rename into the partial dir fails, `rsyserr()` prints
    /// `rename %s -> "%s"` (rsync.c:919-921), and the temp is unlinked
    /// (rsync.c:922-924). `None` keeps the refusal silent, as a local copy's
    /// receiver is when its parent has already gone.
    pub fn register_refused_partial(
        &self,
        temp: PathBuf,
        partial_dest: PathBuf,
        refusal_notice: Option<String>,
    ) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.partials.retain(|entry| entry.temp != temp);
            state.partials.push(PartialEntry {
                temp,
                partial_dest: Some(partial_dest),
                tweak_mtime: false,
                refuse_move: true,
                refusal_notice,
                unlink: None,
            });
        }
    }

    /// Creates a temp with `create` and registers it for the abort sweep in one
    /// step that the sweep cannot interleave with.
    ///
    /// The registry lock is held across `create`, so a temp either exists and
    /// is registered before [`finalize_partials`](Self::finalize_partials)
    /// takes the registry, or is never created: once the sweep has run, the
    /// call returns the signal-shutdown error without calling `create`. The
    /// lock is taken once per temp, never per write.
    ///
    /// upstream: `_exit_cleanup()` does not return (cleanup.c:103), and
    /// `receiver.c:1248-1251` records the temp with `cleanup_set()` right
    /// after `open_tmpfile()` in the same single thread, so no temp is created
    /// after the exit cleanup and none escapes it.
    ///
    /// # Errors
    ///
    /// The signal-shutdown error once the sweep has run, or `create`'s error.
    pub fn create_swept_temp<T>(
        &self,
        create: impl FnOnce() -> std::io::Result<T>,
        unlink: impl FnOnce(&T) -> TempUnlink,
    ) -> std::io::Result<T> {
        let Some(state) = CLEANUP_MANAGER.get() else {
            return create();
        };
        let Ok(mut state) = state.lock() else {
            return create();
        };
        if state.swept {
            return Err(fast_io::signal::shutdown_error());
        }
        let created = create()?;
        let TempUnlink { temp, unlink } = unlink(&created);
        state.partials.retain(|entry| entry.temp != temp);
        state.partials.push(PartialEntry {
            temp,
            partial_dest: None,
            tweak_mtime: false,
            refuse_move: false,
            refusal_notice: None,
            unlink: Some(unlink),
        });
        Ok(created)
    }

    /// Removes `temp`'s partial entry and returns the refusal line it carries.
    ///
    /// The disk thread calls this when its own keep of an interrupted temp is
    /// refused, so the line prints once whichever of it and
    /// [`finalize_partials`](Self::finalize_partials) reaches the temp first.
    /// upstream: rsync.c:919-921 prints it from `finish_transfer()`, which only
    /// one of `_exit_cleanup()` and the receiver ever runs for a temp.
    pub fn take_refusal_notice(&self, temp: &Path) -> Option<String> {
        let state = CLEANUP_MANAGER.get()?;
        let mut state = state.lock().ok()?;
        let index = state.partials.iter().position(|entry| entry.temp == temp)?;
        state.partials.swap_remove(index).refusal_notice
    }

    /// Removes a temp file from the partial registry after its guard committed
    /// or already finalised it.
    pub fn unregister_partial(&self, temp: &Path) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.partials.retain(|entry| entry.temp != temp);
        }
    }

    /// Finalises every registered in-progress temp: moves each onto its partial
    /// destination (or unlinks it), then clears the registry. Invoked from the
    /// abort path (a second interrupt signal) that cannot wait for graceful
    /// unwinding. upstream: `cleanup.c:_exit_cleanup()` on `RERR_SIGNAL`.
    ///
    /// The sweep is one-way: afterwards
    /// [`create_swept_temp`](Self::create_swept_temp) creates nothing.
    pub fn finalize_partials(&self) {
        let entries = {
            let Some(state) = CLEANUP_MANAGER.get() else {
                return;
            };
            let Ok(mut state) = state.lock() else {
                return;
            };
            state.swept = true;
            std::mem::take(&mut state.partials)
        };
        for entry in entries {
            match entry.unlink {
                Some(unlink) => unlink(),
                None => {
                    let refused = finalize_partial(
                        &entry.temp,
                        entry.partial_dest.as_deref(),
                        entry.tweak_mtime,
                        entry.refuse_move,
                    );
                    if refused && let Some(notice) = entry.refusal_notice {
                        eprintln!("{notice}");
                    }
                }
            }
        }
    }

    /// Clears all registered resources without performing cleanup.
    ///
    /// Primarily useful for testing.
    #[doc(hidden)]
    pub fn reset_for_testing(&self) {
        if let Some(state) = CLEANUP_MANAGER.get()
            && let Ok(mut state) = state.lock()
        {
            state.temp_files.clear();
            state.cleanup_callbacks.clear();
            state.partials.clear();
            state.swept = false;
        }
    }
}

/// Singleton instance of the cleanup manager.
static CLEANUP_MANAGER_INSTANCE: CleanupManager = CleanupManager;

/// Internal state for the cleanup manager.
struct CleanupManagerState {
    temp_files: HashSet<PathBuf>,
    cleanup_callbacks: Vec<Box<dyn FnOnce() + Send>>,
    partials: Vec<PartialEntry>,
    /// Set by the abort sweep; no temp is created after it.
    swept: bool,
}

impl CleanupManagerState {
    fn new() -> Self {
        Self {
            temp_files: HashSet::new(),
            cleanup_callbacks: Vec::new(),
            partials: Vec::new(),
            swept: false,
        }
    }

    fn cleanup(&mut self) {
        while let Some(callback) = self.cleanup_callbacks.pop() {
            callback();
        }

        self.cleanup_temp_files();
    }

    fn cleanup_temp_files(&mut self) {
        for path in &self.temp_files {
            let _ = fast_io::entry_fs::remove_file(path);
        }
        self.temp_files.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use tempfile::tempdir;

    // Test-only fault injection: makes `promote_partial` report `EXDEV`, so the
    // cross-device arm runs without a second filesystem.
    thread_local! {
        pub(super) static FORCE_EXDEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[cfg(any(unix, windows))]
    struct ForceExdev;

    #[cfg(any(unix, windows))]
    impl ForceExdev {
        fn new() -> Self {
            FORCE_EXDEV.with(|c| c.set(true));
            Self
        }
    }

    #[cfg(any(unix, windows))]
    impl Drop for ForceExdev {
        fn drop(&mut self) {
            FORCE_EXDEV.with(|c| c.set(false));
        }
    }

    /// A kept `--partial` whose temp dir is on another filesystem is copied
    /// into place, not deleted: rsync 3.5.2's robust_rename() copies across
    /// filesystems and unlinks the source (util1.c:634-660), and
    /// finish_transfer() then sets the copy's attributes, mtime 0 included
    /// (rsync.c:932-937). Only a failed copy reaches the unlink of
    /// rsync.c:923-925.
    #[cfg(unix)]
    #[test]
    fn a_cross_device_abort_keep_copies_the_partial_and_stamps_the_epoch() {
        let root = tempdir().unwrap();
        let tmpd = root.path().join("tmpd");
        let dest_dir = root.path().join("dest");
        fs::create_dir(&tmpd).unwrap();
        fs::create_dir(&dest_dir).unwrap();
        let temp = tmpd.join(".f.tmp");
        fs::write(&temp, b"partial").unwrap();
        let dest = dest_dir.join("f");
        let _exdev = ForceExdev::new();

        finalize_partial(&temp, Some(&dest), true, false);

        assert_eq!(fs::read(&dest).expect("the partial is kept"), b"partial");
        assert!(!temp.exists(), "the copy unlinks its source");
        assert_eq!(
            fs::metadata(&dest).unwrap().modified().unwrap(),
            std::time::SystemTime::UNIX_EPOCH,
            "the copied partial is stamped to the epoch"
        );
    }

    // Global lock to serialize tests that use the global CleanupManager
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// A temp created through `create_swept_temp` is removed by the sweep
    /// with its owner's removal, not the path-based one.
    #[test]
    fn the_sweep_runs_a_swept_temps_own_removal() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_unlink = Arc::clone(&ran);

        manager
            .create_swept_temp(
                || Ok(()),
                move |()| {
                    TempUnlink::new(PathBuf::from("/nonexistent/.f.XXXXXX"), move || {
                        ran_in_unlink.store(true, Ordering::SeqCst);
                    })
                },
            )
            .unwrap();
        manager.finalize_partials();

        assert!(ran.load(Ordering::SeqCst), "the sweep must run the removal");
        manager.reset_for_testing();
    }

    /// Once the abort sweep has taken the registry, no temp is created: a
    /// temp made after it would be registered with nobody left to remove it,
    /// and would survive the exit.
    ///
    /// upstream: cleanup.c:103 - `_exit_cleanup()` does not return, so
    /// receiver.c:1248-1251 never opens another temp after it.
    #[test]
    fn no_swept_temp_is_created_after_the_sweep() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();
        let dir = tempdir().unwrap();
        let temp = dir.path().join(".late.XXXXXX");

        manager.finalize_partials();
        let created = manager.create_swept_temp(
            || fs::write(&temp, b"late"),
            |()| TempUnlink::new(temp.clone(), || {}),
        );

        let error = created.expect_err("the sweep has run");
        assert!(matches!(
            error.get_ref(),
            Some(inner) if inner.is::<fast_io::signal::SignalShutdown>()
        ));
        assert!(!temp.exists(), "no temp may be created after the sweep");
        manager.reset_for_testing();
    }

    #[test]
    fn register_and_unregister_temp_file() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let path = PathBuf::from("/tmp/test_register_unregister.tmp");

        manager.register_temp_file(path.clone());
        assert_eq!(manager.temp_file_count(), 1);

        manager.unregister_temp_file(&path);
        assert_eq!(manager.temp_file_count(), 0);
    }

    #[test]
    fn cleanup_temp_files_removes_files() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let dir = tempdir().expect("tempdir");
        let path1 = dir.path().join("test1_cleanup.tmp");
        let path2 = dir.path().join("test2_cleanup.tmp");

        fs::write(&path1, b"data1").expect("write file 1");
        fs::write(&path2, b"data2").expect("write file 2");

        manager.register_temp_file(path1.clone());
        manager.register_temp_file(path2.clone());

        assert!(path1.exists());
        assert!(path2.exists());
        assert_eq!(manager.temp_file_count(), 2);

        manager.cleanup_temp_files();

        assert!(!path1.exists());
        assert!(!path2.exists());
        assert_eq!(manager.temp_file_count(), 0);
    }

    #[test]
    fn cleanup_temp_files_ignores_nonexistent() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let path = PathBuf::from("/tmp/nonexistent_test.tmp");
        manager.register_temp_file(path);

        manager.cleanup_temp_files();
        assert_eq!(manager.temp_file_count(), 0);
    }

    #[test]
    fn cleanup_callbacks_run_in_reverse_order() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let order = Arc::new(Mutex::new(Vec::new()));

        let order1 = Arc::clone(&order);
        manager.register_cleanup(Box::new(move || {
            order1.lock().unwrap().push(1);
        }));

        let order2 = Arc::clone(&order);
        manager.register_cleanup(Box::new(move || {
            order2.lock().unwrap().push(2);
        }));

        let order3 = Arc::clone(&order);
        manager.register_cleanup(Box::new(move || {
            order3.lock().unwrap().push(3);
        }));

        manager.cleanup();

        let final_order = order.lock().unwrap();
        assert_eq!(*final_order, vec![3, 2, 1]);
    }

    #[test]
    fn cleanup_runs_callbacks_and_removes_files() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("test_cleanup_all.tmp");
        fs::write(&path, b"data").expect("write file");

        manager.register_temp_file(path.clone());

        let callback_ran = Arc::new(AtomicBool::new(false));
        let callback_flag = Arc::clone(&callback_ran);
        manager.register_cleanup(Box::new(move || {
            callback_flag.store(true, Ordering::SeqCst);
        }));

        manager.cleanup();

        assert!(callback_ran.load(Ordering::SeqCst));
        assert!(!path.exists());
        assert_eq!(manager.temp_file_count(), 0);
    }

    #[test]
    fn unregister_prevents_cleanup() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("test_unregister.tmp");
        fs::write(&path, b"data").expect("write file");

        manager.register_temp_file(path.clone());
        manager.unregister_temp_file(&path);

        manager.cleanup_temp_files();

        assert!(path.exists(), "unregistered file must survive cleanup");
    }

    #[test]
    fn multiple_registrations_of_same_file() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        manager.reset_for_testing();

        let path = PathBuf::from("/tmp/test_multiple.tmp");

        manager.register_temp_file(path.clone());
        manager.register_temp_file(path.clone());
        manager.register_temp_file(path);

        assert_eq!(manager.temp_file_count(), 1, "HashSet deduplicates");
    }

    /// Builds the shape the `--partial-dir` reuse probe has to decide on: an
    /// absolute partial dir `<plant>/opd/sub` whose parent component `opd` is a
    /// symlink to an out-of-tree directory, with `sub` ALREADY PRESENT inside
    /// it. Returns `(partial_dir, planted_link, out_of_tree_leaf)`.
    ///
    /// The leaf existing is the whole point: it is the arm a probe that stats
    /// through the symlink answers "already a directory, nothing to do" - never
    /// reaching the create, and therefore never reaching the ownership walk.
    #[cfg(unix)]
    fn plant_reused_partial_dir(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let outside = base.join("outside");
        let leaf = outside.join("sub");
        fs::create_dir_all(&leaf).expect("create the out-of-tree leaf");
        let plant = base.join("plant");
        fs::create_dir(&plant).expect("create the plant dir");
        let link = plant.join("opd");
        std::os::unix::fs::symlink(&outside, &link).expect("plant the parent symlink");
        (link.join("sub"), link, leaf)
    }

    /// The operator's own symlink is followed, so an existing partial dir
    /// reached through it is reused. This is the half that must keep working:
    /// `/backup -> /mnt/disk` is the ordinary administrative layout, and
    /// refusing every parent symlink would break it.
    ///
    /// upstream: `syscall.c:560` - uid 0 or our euid is trusted and followed.
    #[cfg(unix)]
    #[test]
    fn an_existing_partial_dir_behind_the_operators_own_parent_symlink_is_reused() {
        let base = tempdir().expect("tempdir");
        let (partial_dir, _link, leaf) = plant_reused_partial_dir(base.path());

        create_partial_dir(&partial_dir).expect("the operator's own symlink must be followed");
        assert!(leaf.is_dir(), "the existing leaf is reused, not replaced");
    }

    /// The same shape with the symlink owned by someone else must be refused,
    /// even though the leaf already exists.
    ///
    /// upstream: `util1.c:1616` `handle_partial_dir()` runs its `do_lstat_at()`
    /// reuse probe under `operator_path_resolve = 1`, i.e. through the same
    /// ownership walk as the `do_mkdir_at()` beneath it. Probing with a
    /// following stat would answer this case before the walk ever ran, and the
    /// staged file - a complete copy of the source - would land in
    /// `outside/sub`.
    ///
    /// Planting a symlink owned by a foreign uid needs root, which is why
    /// upstream's own `operator-path-partial-dir [reuse]` cell only exercises
    /// this on its root leg. The companion above carries the other direction at
    /// any uid.
    #[cfg(unix)]
    #[test]
    fn an_existing_partial_dir_behind_a_foreign_owned_parent_symlink_is_refused() {
        if rustix::process::geteuid().as_raw() != 0 {
            eprintln!(
                "SKIPPED an_existing_partial_dir_behind_a_foreign_owned_parent_symlink_is_refused: \
                 planting a symlink owned by a foreign uid requires root"
            );
            return;
        }
        // An arbitrary uid that is neither 0 nor our euid; `lchown` accepts it
        // whether or not an account exists, and the walk compares numbers.
        const ATTACKER_UID: u32 = 12345;

        let base = tempdir().expect("tempdir");
        let (partial_dir, link, leaf) = plant_reused_partial_dir(base.path());
        std::os::unix::fs::lchown(&link, Some(ATTACKER_UID), Some(ATTACKER_UID))
            .expect("give the planted symlink to the attacker");

        create_partial_dir(&partial_dir)
            .expect_err("a foreign-owned parent symlink must be refused, leaf present or not");
        assert!(
            leaf.is_dir(),
            "the refusal must not have disturbed the out-of-tree leaf"
        );
    }

    #[test]
    fn global_returns_same_instance() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager1 = CleanupManager::global();
        let manager2 = CleanupManager::global();

        manager1.reset_for_testing();
        manager1.register_temp_file(PathBuf::from("/tmp/test_global.tmp"));

        assert_eq!(manager2.temp_file_count(), 1);
    }

    /// WHY: rsync 3.5.2 resolves a relative partial dir through
    /// secure_relative_open(), which refuses a `..` component
    /// (syscall.c:3377-3381) - but only outside a daemon, and an absolute
    /// partial dir is the operator's own path, never resolved that way.
    #[test]
    fn only_a_relative_partial_dir_with_a_parent_component_climbs() {
        assert!(partial_dir_climbs(Path::new("../out")));
        assert!(partial_dir_climbs(Path::new("pd/../../out")));
        assert!(!partial_dir_climbs(Path::new("pd")));
        assert!(!partial_dir_climbs(Path::new("..pd")));
        #[cfg(unix)]
        assert!(!partial_dir_climbs(Path::new("/srv/../out")));
    }

    /// WHY: 3.5.2 re-anchors `..` at the module root only for
    /// `!am_chrooted || module_dirlen` (syscall.c:3356). In a plain chroot it
    /// refuses the open (EINVAL) but not the rename, which
    /// secure_relpath_active() leaves alone there (syscall.c:117-131).
    #[cfg(unix)]
    #[test]
    fn a_daemon_partial_dir_climbs_only_in_a_plain_chroot() {
        use fast_io::confinement::{ModuleState, install_daemon_session};
        for (root, chrooted, climbs) in [
            ("/srv/m", false, false),
            ("/inner", true, false),
            ("/", true, true),
        ] {
            install_daemon_session(ModuleState {
                root: Some(PathBuf::from(root)),
                chrooted,
                selected: true,
                ..ModuleState::default()
            });
            assert_eq!(partial_dir_climbs(Path::new("../out")), climbs, "{root}");
            assert!(
                refuse_partial_dir_move(Path::new("../out")).is_ok(),
                "{root}"
            );
        }
    }

    /// WHY: the rename into a climbing partial dir fails EINVAL in 3.5.2
    /// (syscall.c:2090-2091, :3377-3381); an in-tree one is renamed into.
    #[test]
    fn a_move_into_a_climbing_partial_dir_is_refused_with_einval() {
        let error = refuse_partial_dir_move(Path::new("../out")).unwrap_err();
        #[cfg(unix)]
        assert_eq!(error.raw_os_error(), Some(fast_io::errno::EINVAL));
        #[cfg(not(unix))]
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(refuse_partial_dir_move(Path::new("pd")).is_ok());
    }

    /// WHY: an abort keeps the temp by moving it into the partial dir. 3.5.2
    /// makes the dir (cleanup.c:169-170), the move is refused, and the temp
    /// is unlinked (rsync.c:919-925): nothing is kept outside the
    /// destination and no temp is left behind.
    #[test]
    fn a_refused_partial_move_makes_the_dir_and_unlinks_the_temp() {
        let dir = tempdir().unwrap();
        let temp = dir.path().join(".f.XXXXXX");
        fs::write(&temp, b"partial").unwrap();
        let dest = dir.path().join("out").join("f");

        assert!(finalize_partial(&temp, Some(&dest), false, true));

        assert!(dest.parent().unwrap().is_dir(), "the partial dir is made");
        assert!(!dest.exists(), "the temp is not moved into it");
        assert!(!temp.exists(), "the temp is unlinked");
    }

    /// WHY: the same abort with the move allowed keeps the partial, so the
    /// test above fails if the refusal stops being honoured.
    #[test]
    fn an_allowed_partial_move_keeps_the_partial() {
        let dir = tempdir().unwrap();
        let temp = dir.path().join(".f.XXXXXX");
        fs::write(&temp, b"partial").unwrap();
        let dest = dir.path().join("out").join("f");

        assert!(!finalize_partial(&temp, Some(&dest), false, false));

        assert_eq!(fs::read(&dest).unwrap(), b"partial");
        assert!(!temp.exists());
    }

    /// WHY: an interrupted file is kept below the destination that was entered,
    /// also when a directory of its path became a link after the last file was
    /// written, and a link at its own name is replaced, not written through. The
    /// temp comes from a `--temp-dir`, so only the kept name decides.
    #[cfg(windows)]
    #[test]
    fn a_kept_partial_stays_below_the_entered_destination() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        for copied in [false, true] {
            for linked in ["directory", "file"] {
                let row = format!("copied {copied}, linked {linked}");
                let dir = tempdir().unwrap();
                let [dest, outside, stage] =
                    ["dest", "outside", "stage"].map(|name| dir.path().join(name));
                for path in [&dest, &outside, &stage] {
                    fs::create_dir(path).unwrap();
                }
                let temp = stage.join(".f.XXXXXX");
                fs::write(&temp, b"partial").unwrap();
                fs::write(outside.join("f"), b"outside").unwrap();
                fast_io::confinement::set_entered_destination(&dest).unwrap();
                if linked == "directory" {
                    symlink_dir(&outside, dest.join("sub")).unwrap();
                } else {
                    fs::create_dir(dest.join("sub")).unwrap();
                    symlink_file(outside.join("f"), dest.join("sub").join("f")).unwrap();
                }
                let kept = dest.join("sub").join("f");
                let force = copied.then(ForceExdev::new);
                finalize_partial(&temp, Some(&kept), true, false);
                drop(force);
                fast_io::confinement::clear_entered_destination();

                assert_eq!(fs::read(outside.join("f")).unwrap(), b"outside", "{row}");
                assert!(!temp.exists(), "{row}");
                if linked == "file" {
                    let found = fs::symlink_metadata(&kept).unwrap();
                    assert!(found.is_file(), "{row}");
                    assert_eq!(
                        found.modified().unwrap(),
                        std::time::SystemTime::UNIX_EPOCH,
                        "{row}"
                    );
                    assert_eq!(fs::read(&kept).unwrap(), b"partial", "{row}");
                }
            }
        }
    }

    /// WHY: `--insecure-links` turns the secure rename off, so 3.5.2 moves the
    /// file into a `..` partial dir (syscall.c:2090-2091).
    #[cfg(unix)]
    #[test]
    fn insecure_links_allow_the_move_into_a_climbing_partial_dir() {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};
        assert!(refuse_partial_dir_move(Path::new("../out")).is_err());

        install_local_session(LocalInsecureLinks::from_local_flag(true), None);

        assert!(refuse_partial_dir_move(Path::new("../out")).is_ok());
    }

    /// WHY: at an abort the sweep, not the receiver, handles the registered
    /// temp. A refusal must hold there too, or the file outside the destination
    /// is overwritten (cleanup.c:183-184, rsync.c:919-925).
    #[test]
    fn the_abort_sweep_keeps_the_file_a_refused_partial_would_replace() {
        let _lock = TEST_LOCK.lock().unwrap();
        let manager = CleanupManager::global();
        for with_notice in [false, true] {
            let dir = tempdir().unwrap();
            let temp = dir.path().join(".f.XXXXXX");
            fs::write(&temp, b"partial").unwrap();
            let dest = dir.path().join("out").join("f");
            fs::create_dir(dest.parent().unwrap()).unwrap();
            fs::write(&dest, b"unrelated").unwrap();

            manager.reset_for_testing();
            if with_notice {
                manager.register_refused_partial(temp.clone(), dest.clone(), None);
            } else {
                manager.register_partial(temp.clone(), Some(dest.clone()), false, true);
            }
            manager.finalize_partials();

            assert_eq!(fs::read(&dest).unwrap(), b"unrelated", "{with_notice}");
            assert!(!temp.exists(), "the temp is unlinked, {with_notice}");
        }
        manager.reset_for_testing();
    }
}
