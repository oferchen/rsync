//! Directory, symlink, special-file, and hardlink creation; extraneous file
//! deletion.
//!
//! Handles filesystem mutations driven by the received file list, including
//! directory creation (batch and incremental), symlink creation, special-file
//! creation (FIFOs, sockets, and device nodes), hardlink creation for both
//! protocol 30+ and pre-30 modes, and `--delete` scanning.

mod backup;
mod creation;
/// The shared report for a `--delete` removal that failed.
pub(in crate::receiver) mod delete_failure;
/// Directory deletion, including the deferred `--delete-delay` queue.
///
/// `pub(in crate::receiver)` so the receiver context can name `DeletedEntry`
/// for its deferred `--delete-delay` victim queue.
pub(in crate::receiver) mod deletion;
#[cfg(unix)]
mod link_store;
mod links;
mod missing_args;
/// Removal of a destination entry obstructing the incoming one.
///
/// `pub(in crate::receiver)` so the regular-file candidate pass can name
/// `MakeWayFor` for its `DEL_FOR_FILE` removal (generator.c:2610).
pub(in crate::receiver) mod obstacle;
mod special;

/// `lstat`/`stat` of `path` through the destination sandbox: upstream's
/// `do_lstat_at()` / `do_stat_at()` against the pinned destination.
///
/// A `path` outside `dest_dir` is not the sandbox's to answer and keeps the
/// path-based call.
#[cfg(unix)]
pub(in crate::receiver) fn dest_lstat(
    sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &std::path::Path,
    path: &std::path::Path,
    follow: bool,
) -> std::io::Result<fast_io::EntryMetadata> {
    match path.strip_prefix(dest_dir) {
        // The destination root is the directory change_dir() entered, so a
        // symlink naming it is followed: upstream stats "." there.
        // upstream: main.c:808-813, generator.c:2153 gen_entry_stat()
        Ok(relative) if follow || relative.as_os_str().is_empty() => {
            fast_io::stat_via_sandbox_or_fallback(sandbox, dest_dir, relative, path)
        }
        Ok(relative) => fast_io::lstat_via_sandbox_or_fallback(sandbox, dest_dir, relative, path),
        Err(_) if follow => std::fs::metadata(path).map(fast_io::EntryMetadata::Std),
        Err(_) => std::fs::symlink_metadata(path).map(fast_io::EntryMetadata::Std),
    }
}

/// Whether an entry exists at `path`, probed without following a final
/// symlink - through the destination sandbox on Unix (upstream:
/// syscall.c `do_lstat_at()`).
pub(in crate::receiver) fn dest_entry_exists(
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &std::path::Path,
    path: &std::path::Path,
) -> bool {
    #[cfg(unix)]
    return dest_lstat(sandbox, dest_dir, path, false).is_ok();
    #[cfg(not(unix))]
    {
        let _ = dest_dir;
        path.symlink_metadata().is_ok()
    }
}

/// Whether another volume is mounted at the destination entry `path`, whoever
/// mounted it: such a folder looks like a symlink to `std`. Always `false` off
/// Windows, where a mount point is a directory, and for an entry that is gone.
///
/// # Errors
///
/// The entry looks like a link, but where it leads cannot be read. It may be a
/// mount then, so the caller must leave it alone.
pub(in crate::receiver) fn is_mounted_folder(path: &std::path::Path) -> std::io::Result<bool> {
    #[cfg(windows)]
    {
        use metadata::windows::{ReparseKind, classify_path};
        let looked_up = std::fs::symlink_metadata(path).and_then(|found| {
            Ok(found.is_symlink() && classify_path(path)? == ReparseKind::MountPoint)
        });
        match looked_up {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            looked_up => looked_up,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Refuses to remove or move the destination entry `path` when a volume is
/// mounted there: the mount would be gone from its place.
///
/// # Errors
///
/// `ERROR_BUSY`, as `EBUSY` of `rmdir(2)` and `rename(2)` on a mount point, or
/// the error of [`is_mounted_folder`].
#[cfg(windows)]
fn refuse_mounted_folder(path: &std::path::Path) -> std::io::Result<()> {
    const ERROR_BUSY: i32 = 170;
    if is_mounted_folder(path)? {
        return Err(std::io::Error::from_raw_os_error(ERROR_BUSY));
    }
    Ok(())
}

/// Chmod the destination entry `path` through the sandbox (upstream:
/// syscall.c `do_chmod_at()`), on the path when it lies outside `dest_dir`.
#[cfg(unix)]
pub(in crate::receiver) fn dest_chmod(
    sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &std::path::Path,
    path: &std::path::Path,
    mode: u32,
) -> std::io::Result<()> {
    let relative = path.strip_prefix(dest_dir).unwrap_or(path);
    fast_io::fchmodat_via_sandbox_or_fallback(sandbox, dest_dir, relative, path, mode, true)
}

/// Set the mtime of the destination directory `path` through the sandbox,
/// leaving its atime alone (upstream: syscall.c `do_utimensat_at()`).
///
/// Only the destination root is followed: below it a symlink kept by
/// `--keep-dirlinks` gets the time itself (upstream: util1.c:126 `set_times()`).
#[cfg(unix)]
pub(in crate::receiver) fn dest_set_mtime(
    sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &std::path::Path,
    path: &std::path::Path,
    mtime: filetime::FileTime,
) -> std::io::Result<()> {
    let relative = path.strip_prefix(dest_dir).unwrap_or(path);
    fast_io::utimensat_via_sandbox_or_fallback(
        sandbox,
        dest_dir,
        relative,
        path,
        None,
        Some(mtime),
        relative.as_os_str().is_empty(),
    )
}

/// upstream `make_path()` (`util1.c:190-241`): create the missing parents of an
/// entry beneath the destination sandbox.
#[cfg(unix)]
pub(in crate::receiver) fn dest_create_dir_all(
    sandbox: Option<&fast_io::DirSandbox>,
    dest_dir: &std::path::Path,
    dir: &std::path::Path,
) -> std::io::Result<()> {
    match dir.strip_prefix(dest_dir) {
        Ok(relative) => {
            fast_io::create_dir_all_via_sandbox_or_fallback(sandbox, dest_dir, relative, dir, 0o777)
        }
        Err(_) => std::fs::create_dir_all(dir),
    }
}

/// Normalizes a filename for cross-platform comparison.
///
/// On macOS, converts NFD (decomposed) filenames to NFC (composed) so that
/// names from `read_dir` (which returns NFD on HFS+/APFS) match names from
/// the sender's file list (typically NFC from Linux). On all other platforms
/// this returns the input as-is with no allocation overhead.
#[cfg(target_os = "macos")]
fn normalize_filename_for_compare(name: &std::ffi::OsStr) -> std::ffi::OsString {
    apple_fs::normalize_filename(name)
}

/// No-op on non-macOS platforms - direct byte comparison is correct.
#[cfg(not(target_os = "macos"))]
fn normalize_filename_for_compare(name: &std::ffi::OsStr) -> std::ffi::OsString {
    name.to_os_string()
}

/// Tracks directories that failed to create, or that `--existing` or
/// `--ignore-existing` skipped.
///
/// The children of a failed directory and of one `--existing` skipped are
/// skipped during incremental processing; only a failure is an error.
/// Mirrors upstream rsync's behavior where `mkdir` failures cause the entire
/// subtree to be skipped rather than producing cascading permission errors.
#[derive(Debug, Default)]
pub(in crate::receiver) struct FailedDirectories {
    /// Failed directory paths, keyed by their exact bytes so distinct
    /// non-UTF-8 names never alias each other.
    paths: std::collections::HashSet<std::path::PathBuf>,
    /// Directories `--existing` skipped because the destination lacks them.
    /// Their subtrees are skipped silently and are not failures.
    missing: std::collections::HashSet<std::path::PathBuf>,
    /// Directories `--ignore-existing` skipped because something else has the
    /// name. Only the name itself is skipped, not what is below it.
    kept: std::collections::HashSet<std::path::PathBuf>,
}

impl FailedDirectories {
    /// Creates a new empty tracker.
    pub(in crate::receiver) fn new() -> Self {
        Self::default()
    }

    /// Marks a directory as failed.
    pub(in crate::receiver) fn mark_failed(&mut self, path: impl AsRef<std::path::Path>) {
        self.paths.insert(path.as_ref().to_path_buf());
    }

    /// Marks a directory as skipped because `--existing` found it missing.
    ///
    /// upstream: generator.c:2165-2176 `recv_generator()` - sets `skip_dir` and
    /// `FLAG_MISSING_DIR` without touching `io_error`.
    pub(in crate::receiver) fn mark_missing(&mut self, path: impl AsRef<std::path::Path>) {
        self.missing.insert(path.as_ref().to_path_buf());
    }

    /// Marks a directory as skipped because `--ignore-existing` keeps the entry
    /// that has its name.
    ///
    /// upstream: generator.c:2198-2218 `recv_generator()` - goes to `cleanup`
    /// without `skip_dir` or `FLAG_MISSING_DIR`, so the entries below are tried
    /// and fail, or not, on their own.
    pub(in crate::receiver) fn mark_kept(&mut self, path: impl AsRef<std::path::Path>) {
        self.kept.insert(path.as_ref().to_path_buf());
    }

    /// Whether `entry_path` itself, not one of its ancestors, is a directory
    /// whose name `--ignore-existing` left to another entry.
    pub(in crate::receiver) fn is_kept(&self, entry_path: impl AsRef<std::path::Path>) -> bool {
        self.kept.contains(entry_path.as_ref())
    }

    /// Checks if an entry path, or any of its ancestors, is a directory
    /// skipped as missing under `--existing`.
    ///
    /// upstream: generator.c:2026-2037 - `is_below(file, skip_dir)` returns
    /// early, silently, for every entry below the skipped directory.
    pub(in crate::receiver) fn is_missing_or_below(
        &self,
        entry_path: impl AsRef<std::path::Path>,
    ) -> bool {
        entry_path
            .as_ref()
            .ancestors()
            .any(|p| self.missing.contains(p))
    }

    /// Checks if an entry path, or any of its ancestors, is a failed directory.
    ///
    /// Returns the closest failed path if found, `None` otherwise.
    pub(in crate::receiver) fn failed_ancestor(
        &self,
        entry_path: impl AsRef<std::path::Path>,
    ) -> Option<&std::path::Path> {
        entry_path
            .as_ref()
            .ancestors()
            .find_map(|p| self.paths.get(p).map(std::path::PathBuf::as_path))
    }

    /// Returns the number of failed directories.
    #[cfg(test)]
    pub(in crate::receiver) fn count(&self) -> usize {
        self.paths.len()
    }
}
