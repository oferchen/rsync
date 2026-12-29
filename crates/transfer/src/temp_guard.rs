//! RAII guard for temporary file cleanup and upstream-compatible temp file naming.
//!
//! This module provides:
//! - `TempFileGuard`: RAII guard ensuring temporary files are deleted on error.
//! - `open_tmpfile`: Creates a temp file using upstream rsync's `.filename.XXXXXX`
//!   naming convention with `O_EXCL` atomicity.
//!
//! # Upstream Reference
//!
//! - `receiver.c:get_tmpname()` - temp file path construction
//! - `receiver.c:open_tmpfile()` → `syscall.c:do_mkstemp()` - atomic creation

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;

pub use engine::commit_failure::{
    CommitDisposition, CommitOp, attach_backup_mkdir, attach_commit_op, attach_commit_op_at,
    attach_commit_op_between, commit_op_destination, commit_op_failure, commit_op_offset,
};

/// Returns the temp-file name a failed [`open_tmpfile`] attempted, when `error`
/// came from that call.
///
/// `None` for every other error, so callers fall back to whatever name they
/// already have.
pub fn attempted_temp_path(error: &io::Error) -> Option<&Path> {
    match commit_op_failure(error) {
        Some((CommitOp::Mkstemp, path)) => Some(path),
        _ => None,
    }
}

/// Length of the random suffix including the leading dot: `.XXXXXX` = 7 bytes.
const TMPNAME_SUFFIX_LEN: usize = 7;

/// Characters used for random suffix generation (alphanumeric, matching typical
/// `mkstemp` implementations).
const RAND_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Maximum attempts to find a unique temp file name before giving up.
const MAX_OPEN_ATTEMPTS: u32 = 100;

/// Maximum filename component length (NAME_MAX on most POSIX systems).
const NAME_MAX: usize = 255;

/// Maximum full-path length (MAXPATHLEN). Upstream resolves this from the
/// system's `sys/param.h`; on the platforms rsync targets it is the POSIX
/// `PATH_MAX` (4096 on Linux). We pin the same 4096 so the dual cap in
/// `get_tmpname` behaves identically across platforms (`libc::PATH_MAX` is not
/// linked on Windows builds of this crate).
const MAXPATHLEN: usize = 4096;

/// Generates a temporary file path following upstream rsync's naming convention.
///
/// The pattern is `.filename.XXXXXX` where `XXXXXX` is replaced with random
/// alphanumeric characters. This mirrors upstream `receiver.c:get_tmpname()`.
///
/// # Naming Rules (matching upstream)
///
/// - A leading dot is added to hide the temp file from directory listings.
/// - For dotfiles (`.bashrc`), the original leading dot is consumed to avoid
///   double-dot prefixes (upstream macOS compatibility).
/// - Long filenames are truncated under a dual cap so both the basename stays
///   within `NAME_MAX` (255) and the full path within `MAXPATHLEN`, with UTF-8
///   multi-byte sequence safety (upstream `receiver.c:373-374`).
/// - When `temp_dir` is provided, the temp file is placed there without an
///   extra leading dot (matching upstream `--temp-dir` behavior).
///
/// # Arguments
///
/// * `dest` - Final destination path for the file.
/// * `temp_dir` - Optional `--temp-dir` directory.
///
/// # Returns
///
/// A path template with a `.XXXXXX` suffix that must be filled with random chars
/// before use. Use [`open_tmpfile`] to atomically create the file.
fn get_tmpname(dest: &Path, temp_dir: Option<&Path>) -> io::Result<PathBuf> {
    // upstream: receiver.c:343 get_tmpname() copies the raw bytes of `fname`,
    // so a name that is not valid UTF-8 keeps its exact bytes.
    let file_name = dest
        .file_name()
        .map_or(&b"rsync"[..], std::ffi::OsStr::as_encoded_bytes);

    // upstream: receiver.c:get_tmpname() - ".filename.XXXXXX" convention.
    // No leading dot when using --temp-dir. Dotfiles consume original dot.
    let mut temp_name = Vec::with_capacity(file_name.len() + 1 + TMPNAME_SUFFIX_LEN);
    if temp_dir.is_some() {
        temp_name.extend_from_slice(file_name);
    } else {
        temp_name.push(b'.');
        temp_name.extend_from_slice(file_name.strip_prefix(b".").unwrap_or(file_name));
    }
    temp_name.extend_from_slice(b".XXXXXX");

    let dir = temp_dir.unwrap_or_else(|| dest.parent().unwrap_or(Path::new(".")));

    // upstream: receiver.c:373-374 - the basename is bounded by a DUAL cap:
    //   maxname = MIN(MAXPATHLEN - length - TMPNAME_SUFFIX_LEN,
    //                 NAME_MAX - 1 - TMPNAME_SUFFIX_LEN)
    // `length` is the directory-prefix byte count (including the path
    // separator) plus the leading dot we prepend for in-place temps; the
    // NAME_MAX term gets an extra -1 for that leading dot. `maxname` bounds the
    // name content between the leading dot and the `.XXXXXX` suffix, so the full
    // temp path stays within MAXPATHLEN and the basename within NAME_MAX.
    let lead = usize::from(temp_dir.is_none());
    let length = dir.as_os_str().len() + 1 + lead;
    let name_budget = MAXPATHLEN
        .saturating_sub(length + TMPNAME_SUFFIX_LEN)
        .min(NAME_MAX - 1 - TMPNAME_SUFFIX_LEN);
    let max_name_len = lead + TMPNAME_SUFFIX_LEN + name_budget;
    if temp_name.len() > max_name_len {
        truncate_tmpname(&mut temp_name, max_name_len);
    }

    Ok(dir.join(os_string_from_bytes(temp_name)))
}

/// Truncates a `<name>.XXXXXX` byte string to at most `max_len` bytes,
/// preserving the `.XXXXXX` suffix.
///
/// upstream: receiver.c:388-397 - when the first byte cut off has its high bit
/// set, trailing high-bit bytes are trimmed too so a multi-byte sequence is
/// never split; then one trailing dot is dropped before the suffix's dot.
fn truncate_tmpname(name: &mut Vec<u8>, max_len: usize) {
    let suffix_at = name.len() - TMPNAME_SUFFIX_LEN;
    let mut end = (max_len - TMPNAME_SUFFIX_LEN).min(suffix_at);
    if name[end] & 0x80 != 0 {
        while end > 0 && name[end - 1] & 0x80 != 0 {
            end -= 1;
        }
    }
    if end > 0 && name[end - 1] == b'.' {
        end -= 1;
    }
    name.drain(end..suffix_at);
}

/// Rebuilds an `OsString` from bytes taken from an `OsStr`.
#[cfg(unix)]
fn os_string_from_bytes(bytes: Vec<u8>) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes)
}

/// Rebuilds an `OsString` from bytes taken from an `OsStr`.
///
/// Windows names are UTF-16, whose encoded form is UTF-8 for every name that
/// is valid Unicode; only an unpaired surrogate is replaced.
#[cfg(not(unix))]
fn os_string_from_bytes(bytes: Vec<u8>) -> std::ffi::OsString {
    String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
        .into()
}

/// Fills the `XXXXXX` placeholder in a path template with random characters
/// and atomically creates the file using `O_EXCL`.
///
/// This is the Rust equivalent of upstream's `do_mkstemp()` which calls
/// `mkstemp(3)`. Each call produces a unique filename, so retries succeed
/// even if a previous temp file was not cleaned up.
///
/// # Arguments
///
/// * `dest` - Final destination path.
/// * `temp_dir` - Optional `--temp-dir`.
///
/// # Returns
///
/// A tuple of `(File, TempFileGuard)` - the open file handle and an RAII guard
/// that cleans up the temp file on drop unless `keep()` is called.
pub fn open_tmpfile(dest: &Path, temp_dir: Option<&Path>) -> io::Result<(fs::File, TempFileGuard)> {
    open_tmpfile_inner(
        dest,
        temp_dir,
        #[cfg(unix)]
        None,
        #[cfg(unix)]
        None,
    )
}

/// Like [`open_tmpfile`] but routes the create through the
/// `DirSandbox` carrier when both the temp parent and the temp leaf reduce
/// to a single component beneath `dest_dir`.
///
/// The returned [`TempFileGuard`] inherits the same sandbox anchor so its
/// Drop cleanup runs through `unlinkat(sandbox.current_dirfd(), leaf, 0)`,
/// closing the symlink-swap window between the receiver's decide-to-create
/// moment and the eventual unlink. When the sandbox is absent or the temp
/// parent does not match `dest_dir` (for example `--temp-dir` pointing at a
/// sibling tree), the helper falls back to the path-based open and the
/// guard falls back to `std::fs::remove_file`.
#[cfg(unix)]
pub fn open_tmpfile_sandboxed(
    dest: &Path,
    temp_dir: Option<&Path>,
    sandbox: Option<&Arc<fast_io::DirSandbox>>,
    dest_dir: Option<&Path>,
) -> io::Result<(fs::File, TempFileGuard)> {
    open_tmpfile_inner(dest, temp_dir, sandbox, dest_dir)
}

fn open_tmpfile_inner(
    dest: &Path,
    temp_dir: Option<&Path>,
    #[cfg(unix)] sandbox: Option<&Arc<fast_io::DirSandbox>>,
    #[cfg(unix)] dest_dir: Option<&Path>,
) -> io::Result<(fs::File, TempFileGuard)> {
    let (file, path) = create_tmpfile(
        dest,
        temp_dir,
        #[cfg(unix)]
        sandbox.map(Arc::as_ref),
        #[cfg(unix)]
        dest_dir,
    )?;
    #[cfg(unix)]
    let guard = TempFileGuard::with_anchor(path, sandbox, dest_dir);
    #[cfg(not(unix))]
    let guard = TempFileGuard::new(path);
    Ok((file, guard))
}

/// Creates a uniquely named temp file for `dest` and returns it with its path,
/// leaving its removal to the caller.
///
/// The create goes through the sandbox when the temp lands beneath
/// `dest_dir`, exactly as [`open_tmpfile_sandboxed`] does; this form takes a
/// borrowed sandbox for callers that hold no [`Arc`] and unlink the temp
/// through the same sandbox themselves.
///
/// upstream: receiver.c:434-491 `open_tmpfile()` - `get_tmpname()` then
/// `do_mkstemp()`, reporting `mkstemp %s failed` on any error.
pub(crate) fn create_tmpfile(
    dest: &Path,
    temp_dir: Option<&Path>,
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    #[cfg(unix)] dest_dir: Option<&Path>,
) -> io::Result<(fs::File, PathBuf)> {
    let template = get_tmpname(dest, temp_dir)?;

    for _ in 0..MAX_OPEN_ATTEMPTS {
        let concrete_path = fill_random_suffix(&template);

        match try_create_new(
            &concrete_path,
            #[cfg(unix)]
            temp_dir.is_some(),
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            dest_dir,
        ) {
            Ok(file) => return Ok((file, concrete_path)),
            Err(ref e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            // upstream: receiver.c:474-483 - the ENOENT-recovery that called
            // `make_path(fnametmp, ...)` before re-`do_mkstemp()` is compiled
            // out (`#if 0`), so a missing parent is reported like any other
            // failure (`mkstemp %s failed`) rather than created here. In-tree
            // subdirectories come from the receiver's directory pass, and the
            // dest-arg path only from `--mkpath` (upstream main.c:791).
            //
            // Carry the attempted name so the receiver's diagnostic can print
            // `fnametmp` the way receiver.c:486-487 does. The wrapper keeps both
            // `kind()` and the Display text of the original error.
            Err(e) => {
                return Err(attach_commit_op(CommitOp::Mkstemp, &concrete_path, e));
            }
        }
    }

    // upstream: mkstemp(3) gives up with EEXIST once its names run out, which
    // receiver.c:486-487 reports as any other `mkstemp %s failed`.
    Err(attach_commit_op(
        CommitOp::Mkstemp,
        &template,
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("failed to create temp file after {MAX_OPEN_ATTEMPTS} attempts"),
        ),
    ))
}

/// Atomically creates `concrete_path` with `O_WRONLY | O_CREAT | O_EXCL |
/// O_NOFOLLOW` semantics.
///
/// A temp beside its file (no `--temp-dir`) is a transfer path: its parent
/// resolves beneath the destination - the root, the held directory or the
/// anchored walk - so a parent swapped for a symlink is refused whoever owns
/// it. An operator `--temp-dir` may legitimately point outside the tree and
/// keeps the ownership walk.
///
/// upstream: receiver.c:455-472 `open_tmpfile()` - `held_dfd_for()` +
/// `do_mkstemp_atfd()`, else `secure_mkstemp(..., tmpdir != NULL)`;
/// syscall.c:4024-4079 picks `secure_relative_dirfd()` for a transfer path
/// and `open_no_attacker_symlinks_dirfd()` for an operator path.
fn try_create_new(
    concrete_path: &Path,
    #[cfg(unix)] operator_temp_dir: bool,
    #[cfg(unix)] sandbox: Option<&fast_io::DirSandbox>,
    #[cfg(unix)] dest_dir: Option<&Path>,
) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        if operator_temp_dir {
            return fast_io::ConfinedFallback::confined().open_at(
                concrete_path,
                fast_io::open_flags::O_WRONLY
                    | fast_io::open_flags::O_CREAT
                    | fast_io::open_flags::O_EXCL
                    | fast_io::open_flags::O_NOFOLLOW,
                0o600,
            );
        }
        let beneath = dest_dir.and_then(|dir| {
            let relative = concrete_path.strip_prefix(dir).ok()?;
            relative.file_name().map(|_| (dir, relative))
        });
        let (sandbox, dest_dir, relative) = match beneath {
            Some((dir, relative)) => (sandbox, dir, relative),
            None => (None, Path::new(""), concrete_path),
        };
        fast_io::create_new_via_sandbox_or_fallback(
            sandbox,
            dest_dir,
            relative,
            concrete_path,
            0o600,
        )
    }
    // Windows: create the temp file without following a reparse
    // point at the leaf - the analog of the Unix `O_EXCL | O_NOFOLLOW` open -
    // so a symlink/junction pre-planted at the temp name cannot redirect the
    // create outside the destination tree (CVE-2024-12747 residual).
    #[cfg(windows)]
    {
        fast_io::create_new_no_follow(concrete_path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(concrete_path)
    }
}

/// Replaces the trailing `XXXXXX` of a template's file name with random
/// alphanumeric characters using `getrandom` for entropy.
fn fill_random_suffix(template: &Path) -> PathBuf {
    let mut random_bytes = [0u8; 6];
    getrandom::fill(&mut random_bytes).expect("getrandom failed");

    // Replace the trailing Xs in place: rebuilding through with_file_name
    // would re-join with the platform separator and change the path on Windows.
    let mut filled = template.as_os_str().as_encoded_bytes().to_vec();
    filled.truncate(filled.len() - random_bytes.len());
    filled.extend(
        random_bytes
            .iter()
            .map(|&b| RAND_CHARS[usize::from(b) % RAND_CHARS.len()]),
    );
    PathBuf::from(os_string_from_bytes(filled))
}

/// Sandbox anchor carried by [`TempFileGuard`] so the Drop unlink
/// runs through `unlinkat(sandbox.current_dirfd(), leaf, 0)` against the
/// same parent the create resolved against.
#[cfg(unix)]
#[derive(Clone, Debug)]
struct SandboxAnchor {
    sandbox: Arc<fast_io::DirSandbox>,
    dest_dir: PathBuf,
}

/// RAII guard that ensures temp files are deleted on drop.
///
/// By default, the temp file is deleted when the guard is dropped (e.g., on
/// error or panic). Call [`keep()`](TempFileGuard::keep) after a successful
/// rename to prevent deletion.
#[derive(Debug)]
pub struct TempFileGuard {
    path: PathBuf,
    keep_on_drop: bool,
    /// When `true`, this path was registered with the global
    /// [`engine::CleanupManager`] and Drop must remove it from the registry
    /// after the file is deleted-or-committed, so an errored transfer does not
    /// leak its `PathBuf` into the process-global set forever.
    ///
    /// [`mark_registered`]: TempFileGuard::mark_registered
    registered: bool,
    /// Sandbox anchor: when present, Drop routes the unlink through
    /// `unlinkat(sandbox.current_dirfd(), leaf, 0)` so a symlink swap on the
    /// temp parent between create and unlink cannot redirect the cleanup.
    #[cfg(unix)]
    anchor: Option<SandboxAnchor>,
}

impl TempFileGuard {
    /// Create a new guard for the given temp file path.
    ///
    /// The Drop cleanup uses [`std::fs::remove_file`] against the stored
    /// path. Use `open_tmpfile_sandboxed` to install a sandbox
    /// anchor that routes the unlink through `unlinkat`.
    #[inline]
    pub const fn new(path: PathBuf) -> Self {
        Self {
            path,
            keep_on_drop: false,
            registered: false,
            #[cfg(unix)]
            anchor: None,
        }
    }

    /// Create a guard for an in-place / device write target that must never
    /// be unlinked on a mid-transfer error.
    ///
    /// Unlike [`new`](TempFileGuard::new), `path` is the real destination
    /// file (not a temp file), so the guard is constructed already
    /// keep-on-drop: an aborted `--inplace` or device transfer leaves the
    /// partial write in place instead of deleting the user's existing file.
    /// This mirrors upstream `receiver.c:1494-1495`, which gates the temp
    /// unlink on `!one_inplace` and so never unlinks an in-place target.
    /// The success path still calls [`keep`](TempFileGuard::keep), which is
    /// an idempotent no-op here.
    #[inline]
    pub const fn keep_dest(path: PathBuf) -> Self {
        Self {
            path,
            keep_on_drop: true,
            registered: false,
            #[cfg(unix)]
            anchor: None,
        }
    }

    /// Create a new guard with an optional sandbox anchor.
    ///
    /// When `sandbox` and `dest_dir` are both `Some` and the temp file lives
    /// directly beneath `dest_dir`, the guard's Drop unlinks the file through
    /// `unlinkat(sandbox.current_dirfd(), leaf, 0)` instead of the path-based
    /// `std::fs::remove_file`. Otherwise the guard falls back to the
    /// path-based cleanup.
    #[cfg(unix)]
    fn with_anchor(
        path: PathBuf,
        sandbox: Option<&Arc<fast_io::DirSandbox>>,
        dest_dir: Option<&Path>,
    ) -> Self {
        let anchor = match (sandbox, dest_dir) {
            (Some(sandbox), Some(dest_dir)) => {
                let parent = path.parent().unwrap_or(Path::new(""));
                if parent == dest_dir {
                    Some(SandboxAnchor {
                        sandbox: Arc::clone(sandbox),
                        dest_dir: dest_dir.to_path_buf(),
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        Self {
            path,
            keep_on_drop: false,
            registered: false,
            anchor,
        }
    }

    /// Mark the temp file as successful - don't delete on drop.
    #[inline]
    pub const fn keep(&mut self) {
        self.keep_on_drop = true;
    }

    /// Record that this guard's path was registered with the global
    /// [`engine::CleanupManager`].
    ///
    /// Callers that register the temp path for signal-handler cleanup must
    /// call this so the guard's Drop removes the path from the registry once
    /// the file has been deleted-or-committed. This closes the leak where an
    /// errored transfer's `PathBuf` stayed in the process-global set forever
    /// in a long-running daemon.
    ///
    /// The signal-handler contract is preserved: the entry is removed only in
    /// Drop, after the file is unlinked (error path) or has been committed
    /// (kept path), so a SIGINT before Drop still finds the in-flight temp
    /// registered and cleans it up.
    #[inline]
    pub const fn mark_registered(&mut self) {
        self.registered = true;
    }

    /// Get the path to the temp file.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Renames the temp file into a partial directory for later resume.
    ///
    /// Computes the target path as `partial_dir / filename` where `filename`
    /// is derived from `dest_path` (the final destination). Creates the
    /// partial directory if it does not exist. `fsync` syncs the copy a
    /// cross-device move makes, as `--fsync` does upstream.
    ///
    /// On success, marks the guard as kept (no deletion on drop) and returns
    /// `Ok(partial_path)`. On failure, returns the I/O error - the caller
    /// should let the guard drop normally to clean up the temp file.
    ///
    /// # Upstream Reference
    ///
    /// - `cleanup.c:189-201` - `handle_partial_dir(PDIR_CREATE)` then
    ///   `finish_transfer()` moves the temp file into the partial dir.
    /// - `util1.c:robust_rename()` - cross-device fallback with copy+remove.
    pub fn rename_to_partial_dir(
        &mut self,
        dest_path: &Path,
        partial_dir: &Path,
        fsync: bool,
    ) -> io::Result<PathBuf> {
        let partial_path = partial_dir_fname(dest_path, partial_dir).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "destination has no filename")
        })?;

        // Create the partial directory through the shared owner, which runs
        // upstream's confined reuse probe before the confined `mkdirat`
        // (util1.c:1735-1747 `handle_partial_dir(PDIR_CREATE)`). A bare
        // `parent.exists()` guard here would be a FOLLOWING stat, skipping the
        // create - and therefore the walk - on exactly the case that matters:
        // a foreign-owned symlink already standing at the partial-dir name.
        // The `?` keeps the create a precondition, so a refusal aborts the
        // retention instead of renaming into the refused location.
        if let Some(parent) = partial_path.parent() {
            engine::create_partial_dir(parent)?;
        }
        // upstream: cleanup.c:198-199 finish_transfer() then renames through
        // do_rename_at(), which refuses a `..` partial dir (syscall.c:2424-2425,
        // :3786-3790); the temp is unlinked (rsync.c:1000-1006) when this guard
        // drops unkept.
        engine::refuse_partial_dir_move(partial_dir)
            .map_err(|_| engine::refused_partial_dir_rename(self.path()))?;

        // Rename temp file to the partial path, with cross-device fallback.
        match partial_dir_rename(self.path(), &partial_path) {
            Ok(()) => {
                self.keep_on_drop = true;
                Ok(partial_path)
            }
            Err(ref e) if is_cross_device_error(e) => {
                partial_dir_copy_then_unlink(self.path(), &partial_path, fsync)?;
                self.keep_on_drop = true;
                Ok(partial_path)
            }
            Err(e) => Err(e),
        }
    }
}

/// Computes the partial-dir basis path `partial_dir / <dest-basename>` for a
/// destination file, mirroring upstream `util1.c:partial_dir_fname()`.
///
/// For an absolute `partial_dir` the result is `partial_dir/<basename>`; for a
/// relative one it is placed under the destination's own parent directory
/// (`<dest-parent>/partial_dir/<basename>`), exactly as upstream builds
/// `partialptr` from `fname`. Returns `None` when `dest_path` has no filename.
///
/// # Upstream Reference
///
/// - `util1.c:1685` - `partial_dir_fname()` joins `partial_dir` and the basename
/// - `generator.c:2649` - `partialptr = partial_dir_fname(fname)` basis lookup
pub fn partial_dir_fname(dest_path: &Path, partial_dir: &Path) -> Option<PathBuf> {
    let file_name = dest_path.file_name()?;
    let partial_path = if partial_dir.is_absolute() {
        partial_dir.join(file_name)
    } else {
        let parent = dest_path.parent().unwrap_or(Path::new("."));
        parent.join(partial_dir).join(file_name)
    };
    Some(partial_path)
}

/// Returns `true` when an I/O error represents a cross-device link (EXDEV).
///
/// Forwards to [`fast_io::is_cross_device`], the single source of truth shared
/// with the engine local-copy commit guard and the disk-commit path.
fn is_cross_device_error(e: &io::Error) -> bool {
    fast_io::is_cross_device(e)
}

/// Renames a temp file into the `--partial-dir` through the ownership walk
/// where one exists.
///
/// Unix issues `renameat` for the same reason
/// [`engine::create_partial_dir`] issues `mkdirat`: upstream wraps the whole
/// retention in `operator_path_resolve` (util1.c:1735-1747), so a foreign-owned
/// symlink on the way to the partial dir cannot redirect the staged file - a
/// complete copy of the source - out of the tree. It is also what the daemon
/// worker's seccomp allowlist admits: that filter carries only the `*at`
/// variants, and glibc lowers `rename()` to the legacy `rename(2)` on x86_64.
///
/// Other platforms have neither the ownership walk nor the filter.
#[cfg(unix)]
fn partial_dir_rename(old_path: &Path, new_path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if crate::disk_commit::ForceExdev::active() {
        return Err(crate::disk_commit::ForceExdev::error());
    }
    fast_io::operator_rename(old_path, new_path, true)
}

#[cfg(not(unix))]
fn partial_dir_rename(old_path: &Path, new_path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if crate::disk_commit::ForceExdev::active() {
        return Err(crate::disk_commit::ForceExdev::error());
    }
    fs::rename(old_path, new_path)
}

/// The `EXDEV` arm of [`TempFileGuard::rename_to_partial_dir`]: copies the temp
/// into the partial dir through the ownership walk the rename used, then
/// unlinks it.
///
/// upstream: `util1.c:769-796` `robust_rename()` - an absolute `--partial-dir`
/// is an operator path, so `copy_file()` and `do_unlink_at()` run under
/// `operator_path_resolve`.
#[cfg(unix)]
fn partial_dir_copy_then_unlink(old_path: &Path, new_path: &Path, fsync: bool) -> io::Result<()> {
    fast_io::confined_copy_then_unlink(None, old_path, new_path, fsync, 0o777)
}

/// Non-Unix arm of [`partial_dir_copy_then_unlink`]: a plain path copy,
/// synced under `--fsync` as upstream's `copy_file()` syncs it.
#[cfg(not(unix))]
fn partial_dir_copy_then_unlink(old_path: &Path, new_path: &Path, fsync: bool) -> io::Result<()> {
    fs::copy(old_path, new_path)?;
    if fsync {
        fs::OpenOptions::new()
            .write(true)
            .open(new_path)?
            .sync_all()?;
    }
    let _ = fs::remove_file(old_path);
    Ok(())
}

/// Commits a temp file to its final destination on Windows with a
/// reparse-point-anchored rename, falling back to copy+remove across volumes.
///
/// This is the Windows counterpart to the Unix
/// `fast_io::renameat_via_sandbox_or_fallback` commit: it routes through
/// [`fast_io::rename_no_follow`], which validates the destination parent is a
/// real directory (not a junction/mount-point swap) and renames the temp file
/// by handle relative to that validated directory handle, so a concurrent
/// reparse-point swap between temp-create and rename cannot redirect the
/// committed file outside the destination tree (CVE-2024-12747 residual).
///
/// Returns `Ok(false)` for an in-place rename and `Ok(true)` when a
/// cross-volume `--temp-dir` forces the `EXDEV` copy+remove fallback
/// (upstream `util1.c:robust_rename()`).
#[cfg(windows)]
pub fn commit_rename_no_follow(old_path: &Path, new_path: &Path) -> io::Result<bool> {
    match fast_io::rename_no_follow(old_path, new_path, true) {
        Ok(()) => Ok(false),
        Err(ref e) if is_cross_device_error(e) => {
            // upstream: util1.c:robust_rename() - copy_file + do_unlink on EXDEV.
            fs::copy(old_path, new_path)?;
            fs::remove_file(old_path)?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        // Delete the temp file first (unless kept), then remove the path from
        // the global cleanup registry. Ordering matters: a SIGINT arriving
        // before this Drop still finds the in-flight temp registered and
        // cleans it; once the file is unlinked-or-committed here it no longer
        // needs a registry entry, so leaving it in would leak the PathBuf.
        if self.keep_on_drop {
            self.unregister();
            return;
        }
        // Best-effort: the file may never have been created, may already be renamed
        // away, and we cannot propagate errors from drop anyway.
        #[cfg(unix)]
        {
            if let Some(anchor) = self.anchor.as_ref()
                && let Some(leaf) = self.path.file_name()
            {
                let relative = Path::new(leaf);
                let _ = fast_io::unlink_via_sandbox_or_fallback(
                    Some(anchor.sandbox.as_ref()),
                    &anchor.dest_dir,
                    relative,
                    &self.path,
                    fast_io::UnlinkFlags::File,
                );
                self.unregister();
                return;
            }
        }
        let _ = std::fs::remove_file(&self.path);
        self.unregister();
    }
}

impl TempFileGuard {
    /// The removal the abort sweep runs for this temp, detached from the guard
    /// so it can run on another thread while the guard's owner is mid-write.
    ///
    /// It unlinks through the guard's sandbox anchor when it has one, and
    /// otherwise through the confined `do_unlink_at` route - never by plain
    /// path, which a parent directory swapped for a symlink would redirect.
    ///
    /// upstream: cleanup.c:219-220 `do_unlink_at(cleanup_fname)`;
    /// syscall.c:1250-1280 `do_unlink_at()`.
    pub(crate) fn swept_unlink(&self) -> engine::TempUnlink {
        let path = self.path.clone();
        #[cfg(unix)]
        let anchor = self.anchor.clone();
        engine::TempUnlink::new(self.path.clone(), move || {
            #[cfg(unix)]
            {
                let Some(leaf) = path.file_name() else {
                    return;
                };
                let (sandbox, dest_dir) = match anchor.as_ref() {
                    Some(anchor) => (Some(anchor.sandbox.as_ref()), anchor.dest_dir.as_path()),
                    None => (None, path.parent().unwrap_or(Path::new(""))),
                };
                let _ = fast_io::unlink_via_sandbox_or_fallback(
                    sandbox,
                    dest_dir,
                    Path::new(leaf),
                    &path,
                    fast_io::UnlinkFlags::File,
                );
            }
            #[cfg(not(unix))]
            {
                let _ = fs::remove_file(&path);
            }
        })
    }

    /// Removes this guard's path from both global [`engine::CleanupManager`]
    /// registries when it was registered. Idempotent: `HashSet::remove` and
    /// `Vec::retain` are both no-ops for an absent key, so a double-unregister
    /// (e.g. an explicit pre-`keep` unregister followed by this Drop) is
    /// harmless.
    #[inline]
    fn unregister(&self) {
        if self.registered {
            engine::CleanupManager::global().unregister_temp_file(&self.path);
            // The partial entry names where this temp would be moved on an
            // abort. Once the guard has committed or unlinked the temp there is
            // nothing left to move, so the entry must go too.
            engine::CleanupManager::global().unregister_partial(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// upstream names `fnametmp`, not the destination, in the `mkstemp %s
    /// failed` diagnostic (receiver.c:486-487), so a failed open must hand the
    /// attempted `.name.XXXXXX` back to the caller while keeping the error's
    /// `kind()` and rendered text untouched.
    #[cfg(unix)]
    #[test]
    fn failed_open_reports_the_attempted_temp_name() {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var("USER").is_ok_and(|u| u == "root") {
            return;
        }

        let dir = tempdir().expect("create temp dir");
        let readonly = dir.path().join("readonly");
        fs::create_dir(&readonly).expect("create dir");
        fs::set_permissions(&readonly, PermissionsExt::from_mode(0o555)).expect("chmod");

        let dest = readonly.join("new.txt");
        let error = open_tmpfile(&dest, None).expect_err("read-only dir must deny the create");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            io::Error::from_raw_os_error(fast_io::errno::EACCES).to_string(),
            "the wrapper must render exactly like the error it carries"
        );
        let attempted = attempted_temp_path(&error).expect("temp name attached");
        assert_eq!(attempted.parent(), Some(readonly.as_path()));
        let name = attempted
            .file_name()
            .and_then(|n| n.to_str())
            .expect("temp name");
        assert!(
            name.starts_with(".new.txt.") && name.len() == ".new.txt.".len() + 6,
            "upstream get_tmpname() shape `.<name>.XXXXXX`: {name}"
        );

        let _ = fs::set_permissions(&readonly, PermissionsExt::from_mode(0o755));
    }

    /// Every other error carries no temp name, so callers fall back to the
    /// path they already have.
    #[test]
    fn unrelated_errors_carry_no_temp_name() {
        assert!(attempted_temp_path(&io::Error::from_raw_os_error(2)).is_none());
    }

    #[test]
    fn temp_file_deleted_on_drop() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("test.tmp");

        fs::write(&temp_path, b"test data").expect("write temp file");
        assert!(temp_path.exists());

        {
            let _guard = TempFileGuard::new(temp_path.clone());
        }

        assert!(!temp_path.exists());
    }

    #[test]
    fn temp_file_kept_when_keep_called() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("test.tmp");

        fs::write(&temp_path, b"test data").expect("write temp file");
        assert!(temp_path.exists());

        {
            let mut guard = TempFileGuard::new(temp_path.clone());
            guard.keep();
        }

        assert!(temp_path.exists());
    }

    #[test]
    fn temp_file_deleted_on_panic() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("test.tmp");

        fs::write(&temp_path, b"test data").expect("write temp file");
        assert!(temp_path.exists());

        let result = std::panic::catch_unwind(|| {
            let _guard = TempFileGuard::new(temp_path.clone());
            panic!("simulated panic");
        });

        assert!(result.is_err());
        assert!(!temp_path.exists());
    }

    #[test]
    fn temp_file_deleted_on_error_return() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("test.tmp");

        fs::write(&temp_path, b"test data").expect("write temp file");
        assert!(temp_path.exists());

        fn operation_that_fails(path: PathBuf) -> Result<(), std::io::Error> {
            let _guard = TempFileGuard::new(path);
            Err(std::io::Error::other("operation failed"))
        }

        let result = operation_that_fails(temp_path.clone());
        assert!(result.is_err());
        assert!(!temp_path.exists());
    }

    #[test]
    fn path_returns_correct_path() {
        let temp_path = PathBuf::from("/tmp/test.tmp");
        let guard = TempFileGuard::new(temp_path);
        assert_eq!(guard.path(), Path::new("/tmp/test.tmp"));
    }

    #[test]
    fn guard_handles_nonexistent_file() {
        let temp_path = PathBuf::from("/tmp/nonexistent.tmp");
        {
            let _guard = TempFileGuard::new(temp_path);
        }
    }

    #[test]
    fn tmpname_regular_file() {
        let dest = Path::new("/path/to/file.txt");
        let result = get_tmpname(dest, None).unwrap();
        let name = result.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".file.txt."), "got: {name}");
        assert!(name.ends_with("XXXXXX"), "got: {name}");
        assert_eq!(result.parent().unwrap(), Path::new("/path/to"));
    }

    #[test]
    fn tmpname_dotfile_no_double_dot() {
        let dest = Path::new("/home/user/.bashrc");
        let result = get_tmpname(dest, None).unwrap();
        let name = result.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".bashrc."), "got: {name}");
        assert!(!name.starts_with(".."), "double dot: {name}");
        assert!(name.ends_with("XXXXXX"), "got: {name}");
    }

    #[test]
    fn tmpname_with_temp_dir() {
        let dest = Path::new("/path/to/file.txt");
        let temp_dir = Path::new("/tmp/rsync");
        let result = get_tmpname(dest, Some(temp_dir)).unwrap();
        assert!(result.starts_with(temp_dir));
        let name = result.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("file.txt."), "got: {name}");
        assert!(
            !name.starts_with('.'),
            "unexpected dot with temp_dir: {name}"
        );
    }

    #[test]
    fn tmpname_preserves_directory() {
        let dest = Path::new("/some/deep/path/data.bin");
        let result = get_tmpname(dest, None).unwrap();
        assert_eq!(result.parent().unwrap(), Path::new("/some/deep/path"));
    }

    #[test]
    fn tmpname_long_filename_truncated() {
        let long_name = "a".repeat(260);
        let dest = PathBuf::from(format!("/path/{long_name}"));
        let result = get_tmpname(&dest, None).unwrap();
        let name = result.file_name().unwrap().to_string_lossy();
        assert!(
            name.len() <= NAME_MAX,
            "name too long: {} > {NAME_MAX}",
            name.len()
        );
        assert!(name.ends_with("XXXXXX"), "suffix lost: {name}");
        assert!(name.starts_with('.'), "leading dot lost: {name}");
    }

    #[test]
    fn tmpname_utf8_truncation_safe() {
        // Each emoji is 4 bytes, so 65 of them puts the truncation boundary mid-codepoint.
        let emojis = "\u{1F600}".repeat(65);
        let dest = PathBuf::from(format!("/path/{emojis}"));
        let result = get_tmpname(&dest, None).unwrap();
        let name = result.file_name().unwrap().to_string_lossy();
        assert!(name.len() <= NAME_MAX);
        assert!(name.ends_with("XXXXXX"));
        assert!(!name.contains('\u{FFFD}'), "broken UTF-8: {name}");
    }

    #[test]
    fn tmpname_deep_dir_bounds_full_path_and_basename() {
        // upstream: receiver.c:373-374 - the MAXPATHLEN term of the dual cap
        // must bind when the directory prefix is long, keeping the full temp
        // path within MAXPATHLEN even though the basename alone would fit under
        // NAME_MAX. Build a directory prefix long enough that the path budget
        // (MAXPATHLEN - length - 7) is the smaller of the two caps.
        let deep = format!("/{}", "d/".repeat(1950)); // ~3901 bytes, < MAXPATHLEN
        assert!(deep.len() < MAXPATHLEN && deep.len() > MAXPATHLEN - 256);
        let long_name = "a".repeat(400);
        let dest = PathBuf::from(format!("{deep}{long_name}"));

        let result = get_tmpname(&dest, None).unwrap();

        assert!(
            result.as_os_str().len() <= MAXPATHLEN,
            "full temp path exceeds MAXPATHLEN: {}",
            result.as_os_str().len()
        );

        let name = result.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with('.'), "leading dot lost: {name}");
        assert!(name.ends_with(".XXXXXX"), "suffix lost: {name}");
        // Name content between the leading dot and the ".XXXXXX" suffix.
        let content = name
            .strip_prefix('.')
            .and_then(|n| n.strip_suffix(".XXXXXX"))
            .unwrap();
        assert!(
            content.len() <= NAME_MAX - 1 - TMPNAME_SUFFIX_LEN,
            "basename content {} exceeds NAME_MAX-1-7",
            content.len()
        );
    }

    #[test]
    fn tmpname_no_filename() {
        let dest = Path::new("/");
        let result = get_tmpname(dest, None).unwrap();
        let name = result.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".rsync."), "got: {name}");
    }

    /// A name that is not valid UTF-8, in a directory that is not valid UTF-8
    /// either, must reach the temp path byte-for-byte. upstream: receiver.c:343
    /// get_tmpname() copies raw bytes; a lossy conversion turns `\xef` into
    /// U+FFFD, so the create targets a directory that does not exist and the
    /// whole subtree is lost.
    #[cfg(unix)]
    #[test]
    fn tmpname_keeps_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let dest = Path::new(std::ffi::OsStr::from_bytes(b"/d/na\xefve/f\xef"));
        let template = get_tmpname(dest, None).unwrap();
        assert_eq!(
            template.as_os_str().as_bytes(),
            b"/d/na\xefve/.f\xef.XXXXXX"
        );
    }

    /// End-to-end through the create: the temp file lands inside the real
    /// non-UTF-8 parent directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn open_tmpfile_in_non_utf8_directory() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempdir().expect("create temp dir");
        let parent = dir.path().join(std::ffi::OsStr::from_bytes(b"na\xefve"));
        fs::create_dir(&parent).expect("non-UTF-8 dir");
        let dest = parent.join(std::ffi::OsStr::from_bytes(b"f\xef"));
        let (_file, guard) = open_tmpfile(&dest, None).expect("temp file");
        assert_eq!(guard.path().parent(), Some(parent.as_path()));
        let leaf = guard.path().file_name().unwrap().as_bytes();
        assert!(leaf.starts_with(b".f\xef."), "got {leaf:?}");
    }

    #[test]
    fn fill_random_suffix_replaces_xs() {
        let template = "/path/to/.file.txt.XXXXXX";
        let result = fill_random_suffix(Path::new(template));
        let result = result.to_str().unwrap();
        assert!(!result.ends_with("XXXXXX"), "Xs not replaced: {result}");
        assert_eq!(result.len(), template.len());
        assert!(result.starts_with("/path/to/.file.txt."));
    }

    #[test]
    fn fill_random_suffix_produces_unique_names() {
        let template = "/tmp/.test.XXXXXX";
        let names: Vec<PathBuf> = (0..10)
            .map(|_| fill_random_suffix(Path::new(template)))
            .collect();
        // With 62^6 = ~56 billion possibilities, duplicates are near-impossible.
        let unique: std::collections::HashSet<_> = names.iter().collect();
        assert!(unique.len() > 1, "all names identical: {names:?}");
    }

    #[test]
    fn fill_random_suffix_uses_valid_chars() {
        let template = ".test.XXXXXX";
        for _ in 0..100 {
            let result = fill_random_suffix(Path::new(template));
            let result = result.to_str().unwrap();
            let suffix = &result[result.len() - 6..];
            for c in suffix.chars() {
                assert!(
                    c.is_ascii_alphanumeric(),
                    "invalid char '{c}' in suffix: {result}"
                );
            }
        }
    }

    #[test]
    fn open_tmpfile_creates_file() {
        let dir = tempdir().expect("create temp dir");
        let dest = dir.path().join("file.txt");

        let (file, mut guard) = open_tmpfile(&dest, None).unwrap();
        drop(file);

        let temp_path = guard.path().to_path_buf();
        assert!(temp_path.exists());

        let name = temp_path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".file.txt."), "got: {name}");
        assert!(!name.ends_with("XXXXXX"), "template not filled: {name}");
        assert_eq!(temp_path.parent().unwrap(), dir.path());

        guard.keep();
        fs::remove_file(&temp_path).ok();
    }

    #[test]
    fn open_tmpfile_unique_per_call() {
        let dir = tempdir().expect("create temp dir");
        let dest = dir.path().join("file.txt");

        let (_f1, mut g1) = open_tmpfile(&dest, None).unwrap();
        let (_f2, mut g2) = open_tmpfile(&dest, None).unwrap();

        assert_ne!(g1.path(), g2.path(), "two calls produced same path");

        g1.keep();
        g2.keep();
    }

    #[test]
    fn open_tmpfile_with_temp_dir() {
        let dest_dir = tempdir().expect("dest dir");
        let tmp_dir = tempdir().expect("temp dir");
        let dest = dest_dir.path().join("file.txt");

        let (_file, mut guard) = open_tmpfile(&dest, Some(tmp_dir.path())).unwrap();

        assert!(guard.path().starts_with(tmp_dir.path()));
        let name = guard.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("file.txt."), "got: {name}");

        guard.keep();
    }

    #[test]
    fn open_tmpfile_cleanup_on_drop() {
        let dir = tempdir().expect("create temp dir");
        let dest = dir.path().join("data.bin");

        let temp_path;
        {
            let (_file, guard) = open_tmpfile(&dest, None).unwrap();
            temp_path = guard.path().to_path_buf();
            assert!(temp_path.exists());
        }

        assert!(!temp_path.exists());
    }

    #[test]
    fn truncate_short_string_unchanged() {
        let mut name = b".file.XXXXXX".to_vec();
        let len = name.len();
        truncate_tmpname(&mut name, len);
        assert_eq!(name, b".file.XXXXXX");
    }

    #[test]
    fn truncate_preserves_suffix() {
        let mut result = format!(".{}.XXXXXX", "a".repeat(300)).into_bytes();
        truncate_tmpname(&mut result, 255);
        let result = String::from_utf8(result).unwrap();
        assert!(result.len() <= 255);
        assert!(result.ends_with(".XXXXXX"));
        assert!(result.starts_with('.'));
    }

    #[test]
    fn truncate_no_split_multibyte() {
        // é is 2 bytes (0xC3 0xA9); 130 of them is 260 bytes, exceeding NAME_MAX.
        let chars = "é".repeat(130);
        let mut result = format!(".{chars}.XXXXXX").into_bytes();
        truncate_tmpname(&mut result, 255);
        let result = String::from_utf8(result).expect("no split multi-byte sequence");
        assert!(result.len() <= 255);
        assert!(result.ends_with(".XXXXXX"));
        assert!(!result.contains('\u{FFFD}'));
    }

    #[cfg(unix)]
    #[test]
    fn open_tmpfile_sandboxed_creates_and_cleans_up_via_carrier() {
        let dir = tempdir().expect("create temp dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let sandbox = Arc::new(fast_io::DirSandbox::open_root(&root).expect("open sandbox"));
        let dest = root.join("payload.bin");

        let temp_path;
        {
            let (_file, guard) = open_tmpfile_sandboxed(&dest, None, Some(&sandbox), Some(&root))
                .expect("open sandboxed");
            temp_path = guard.path().to_path_buf();
            assert!(temp_path.exists());
            assert_eq!(temp_path.parent().unwrap(), root);
        }

        assert!(
            !temp_path.exists(),
            "sandbox-anchored guard must unlink the temp file on drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_tmpfile_sandboxed_falls_back_when_temp_dir_differs() {
        let dest_root = tempdir().expect("dest dir");
        let dest_canon = std::fs::canonicalize(dest_root.path()).expect("canon dest");
        let temp_root = tempdir().expect("temp dir");
        let temp_canon = std::fs::canonicalize(temp_root.path()).expect("canon temp");
        let sandbox = Arc::new(fast_io::DirSandbox::open_root(&dest_canon).expect("sandbox"));
        let dest = dest_canon.join("file.txt");

        let (_file, mut guard) =
            open_tmpfile_sandboxed(&dest, Some(&temp_canon), Some(&sandbox), Some(&dest_canon))
                .expect("open sandboxed with temp_dir");

        let temp_path = guard.path().to_path_buf();
        assert!(temp_path.starts_with(&temp_canon));
        // Anchor must not engage when the temp parent differs from dest_dir.
        assert!(guard.anchor.is_none());
        guard.keep();
        let _ = std::fs::remove_file(&temp_path);
    }

    #[cfg(unix)]
    #[test]
    fn sandbox_anchored_guard_resists_symlink_swap_on_parent() {
        // Regression: a symlink swap on the temp file's parent between
        // create and unlink would, via path-based remove_file, redirect
        // the unlink to an attacker-chosen inode. The sandbox-anchored
        // Drop unlinks via `unlinkat(dirfd, leaf, 0)`, which is pinned to
        // the original dirfd opened at receiver setup so the swap cannot
        // redirect the cleanup.
        let staging = tempdir().expect("staging");
        let staging_canon = std::fs::canonicalize(staging.path()).expect("canon staging");
        let real_parent = staging_canon.join("real");
        let real_aside = staging_canon.join("real.aside");
        let attacker_parent = staging_canon.join("attacker");
        std::fs::create_dir(&real_parent).expect("real");
        std::fs::create_dir(&attacker_parent).expect("attacker");
        let victim_in_attacker = attacker_parent.join("victim.bin");
        std::fs::write(&victim_in_attacker, b"do not delete me").expect("victim");

        // Open the sandbox before any swap so the dirfd points at `real`.
        let sandbox = Arc::new(fast_io::DirSandbox::open_root(&real_parent).expect("sandbox"));
        let dest = real_parent.join("payload.bin");

        let (_file, guard) =
            open_tmpfile_sandboxed(&dest, None, Some(&sandbox), Some(&real_parent))
                .expect("open sandboxed");
        let temp_path = guard.path().to_path_buf();
        let temp_leaf = temp_path.file_name().unwrap().to_owned();
        assert!(temp_path.exists());

        // Plant a same-leaf decoy inside `attacker` so a confused
        // path-based unlink would target the wrong inode.
        let attacker_decoy = attacker_parent.join(&temp_leaf);
        std::fs::write(&attacker_decoy, b"do not delete me either").expect("decoy");

        // Rename the real directory aside and plant a symlink at the
        // original location pointing at the attacker tree. The sandbox
        // dirfd still references the (now-renamed) real directory; the
        // attacker has overwritten the path-based `real_parent` route.
        std::fs::rename(&real_parent, &real_aside).expect("rename real aside");
        std::os::unix::fs::symlink(&attacker_parent, &real_parent).expect("plant symlink");

        // Drop the guard - the unlinkat must run against the original
        // dirfd, which still resolves to the moved-aside real directory.
        drop(guard);

        // The decoy under the attacker tree must survive: a path-based
        // remove_file(real_parent/<leaf>) after the swap would have
        // unlinked it.
        assert!(
            attacker_decoy.exists(),
            "sandbox-anchored unlink must not delete the attacker-controlled decoy"
        );
        assert!(
            victim_in_attacker.exists(),
            "unrelated attacker-owned file must remain untouched"
        );
        // And the real temp file must be gone from its (renamed) home.
        let renamed_temp = real_aside.join(&temp_leaf);
        assert!(
            !renamed_temp.exists(),
            "sandbox-anchored unlink must remove the original temp file"
        );
    }

    /// A cross-device move into the partial dir clears a symlink planted at
    /// the leaf instead of writing through it: the interrupted transfer's
    /// bytes must not overwrite whatever the link points at.
    ///
    /// upstream: `util1.c:352-381` `unlink_and_reopen()` - `robust_unlink()`
    /// then an `O_EXCL` create, reached from `robust_rename()`'s `EXDEV` arm.
    #[cfg(unix)]
    #[test]
    fn cross_device_partial_dir_move_does_not_write_through_a_planted_leaf() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("temp_file.tmp");
        let partial_dir = dir.path().join("partial");
        let dest_path = dir.path().join("final_dest.txt");
        let victim = dir.path().join("victim");
        fs::write(&temp_path, b"partial content").unwrap();
        fs::write(&victim, b"VICTIM").unwrap();
        fs::create_dir(&partial_dir).unwrap();
        let leaf = partial_dir.join("final_dest.txt");
        std::os::unix::fs::symlink(&victim, &leaf).unwrap();

        let mut guard = TempFileGuard::new(temp_path.clone());
        let _exdev = crate::disk_commit::ForceExdev::new();
        let partial = guard
            .rename_to_partial_dir(&dest_path, &partial_dir, false)
            .expect("cross-device move");

        assert_eq!(partial, leaf);
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM");
        assert!(fs::symlink_metadata(&leaf).unwrap().file_type().is_file());
        assert_eq!(fs::read(&leaf).unwrap(), b"partial content");
        assert!(!temp_path.exists(), "the moved temp must be unlinked");
    }

    #[test]
    fn rename_to_partial_dir_absolute() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("temp_file.tmp");
        let partial_dir = dir.path().join("partial");
        let dest_path = dir.path().join("final_dest.txt");

        fs::write(&temp_path, b"partial content").unwrap();

        let mut guard = TempFileGuard::new(temp_path.clone());
        let result = guard.rename_to_partial_dir(&dest_path, &partial_dir, false);

        assert!(result.is_ok());
        let partial_path = result.unwrap();
        assert_eq!(partial_path, partial_dir.join("final_dest.txt"));
        assert!(partial_path.exists());
        assert_eq!(fs::read(&partial_path).unwrap(), b"partial content");
        assert!(!temp_path.exists());
        // Guard should be marked kept.
        assert!(guard.keep_on_drop);
    }

    #[test]
    fn rename_to_partial_dir_relative() {
        let dir = tempdir().expect("create temp dir");
        let dest_dir = dir.path().join("dest");
        fs::create_dir(&dest_dir).unwrap();
        let temp_path = dir.path().join("temp_file.tmp");
        let dest_path = dest_dir.join("file.dat");

        fs::write(&temp_path, b"relative partial").unwrap();

        let mut guard = TempFileGuard::new(temp_path);
        let relative_dir = Path::new(".rsync-partial");
        let result = guard.rename_to_partial_dir(&dest_path, relative_dir, false);

        assert!(result.is_ok());
        let partial_path = result.unwrap();
        assert_eq!(
            partial_path,
            dest_dir.join(".rsync-partial").join("file.dat")
        );
        assert!(partial_path.exists());
        assert_eq!(fs::read(&partial_path).unwrap(), b"relative partial");
    }

    /// WHY: upstream keeps an aborted file by renaming it to
    /// `partial_dir_fname(fname)` once the partial dir exists. With
    /// `--partial-dir=../out` the dir is made (the ownership walk takes `..`,
    /// util1.c:1731-1750) but the rename fails `EINVAL`: it resolves the
    /// relative name through the secure open, which refuses any `..`
    /// component (syscall.c:3368-3384, :3786-3790). Nothing is kept outside
    /// the destination.
    #[test]
    fn rename_to_partial_dir_refuses_a_climbing_relative_dir() {
        let dir = tempdir().expect("create temp dir");
        let dest_dir = dir.path().join("dest");
        fs::create_dir(&dest_dir).unwrap();
        let temp_path = dest_dir.join(".file.dat.XXXXXX");
        fs::write(&temp_path, b"aborted").unwrap();

        let mut guard = TempFileGuard::new(temp_path.clone());
        let error = guard
            .rename_to_partial_dir(&dest_dir.join("file.dat"), Path::new("../out"), false)
            .expect_err("a climbing partial dir is refused");

        #[cfg(unix)]
        assert_eq!(
            error.raw_os_error(),
            Some(fast_io::errno::EINVAL),
            "{error}"
        );
        #[cfg(not(unix))]
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert!(
            dir.path().join("out").is_dir(),
            "the partial dir is still made"
        );
        assert!(!dir.path().join("out/file.dat").exists());
        assert!(!guard.keep_on_drop);
        drop(guard);
        assert!(!temp_path.exists(), "the refused temp is discarded");
    }

    #[test]
    fn rename_to_partial_dir_creates_missing_directory() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("temp.tmp");
        let partial_dir = dir.path().join("deep").join("nested").join("partial");
        let dest_path = dir.path().join("file.txt");

        fs::write(&temp_path, b"nested partial").unwrap();

        let mut guard = TempFileGuard::new(temp_path);
        let result = guard.rename_to_partial_dir(&dest_path, &partial_dir, false);

        assert!(result.is_ok());
        let partial_path = result.unwrap();
        assert!(partial_path.exists());
        assert_eq!(fs::read(&partial_path).unwrap(), b"nested partial");
    }

    #[test]
    fn rename_to_partial_dir_no_filename_returns_error() {
        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join("temp.tmp");
        let partial_dir = dir.path().join("partial");

        fs::write(&temp_path, b"data").unwrap();

        let mut guard = TempFileGuard::new(temp_path);
        let result = guard.rename_to_partial_dir(Path::new("/"), &partial_dir, false);

        assert!(result.is_err());
    }

    /// Regression: an errored transfer's temp path must be removed from
    /// the global `CleanupManager` when the guard drops, otherwise a
    /// long-running daemon leaks a `PathBuf` per errored file forever. The
    /// guard is registered, then dropped WITHOUT `keep()` (the error path);
    /// after Drop the registry must no longer contain the path.
    #[test]
    fn errored_guard_unregisters_from_cleanup_manager_on_drop() {
        let _lock = test_support::cleanup_registry_test_guard();
        let manager = engine::CleanupManager::global();
        manager.reset_for_testing();

        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join(".errored.AbCdEf");
        fs::write(&temp_path, b"partial data").unwrap();

        {
            let mut guard = TempFileGuard::new(temp_path.clone());
            manager.register_temp_file(temp_path.clone());
            guard.mark_registered();
            assert_eq!(manager.temp_file_count(), 1);
            // Guard drops here on the error path (no keep()).
        }

        assert_eq!(
            manager.temp_file_count(),
            0,
            "errored guard must unregister its temp path from CleanupManager on drop"
        );
        assert!(
            !temp_path.exists(),
            "errored guard must still delete the temp file on drop"
        );
    }

    /// The kept (success) path must also leave the registry clean after Drop.
    /// The guard is registered and marked kept; on Drop it does not delete the
    /// (committed) file but must remove the stale registry entry.
    #[test]
    fn kept_guard_unregisters_from_cleanup_manager_on_drop() {
        let _lock = test_support::cleanup_registry_test_guard();
        let manager = engine::CleanupManager::global();
        manager.reset_for_testing();

        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join(".kept.XyZ123");
        fs::write(&temp_path, b"committed data").unwrap();

        {
            let mut guard = TempFileGuard::new(temp_path.clone());
            manager.register_temp_file(temp_path.clone());
            guard.mark_registered();
            guard.keep();
        }

        assert_eq!(
            manager.temp_file_count(),
            0,
            "kept guard must unregister its temp path from CleanupManager on drop"
        );
        assert!(
            temp_path.exists(),
            "kept guard must not delete the committed file on drop"
        );
        fs::remove_file(&temp_path).ok();
    }

    /// An unregistered guard (e.g. an in-place / device target that was never
    /// registered) must not touch the registry on Drop.
    #[test]
    fn unregistered_guard_leaves_cleanup_manager_untouched() {
        let _lock = test_support::cleanup_registry_test_guard();
        let manager = engine::CleanupManager::global();
        manager.reset_for_testing();

        let other = PathBuf::from("/tmp/.unrelated.Aa0000");
        manager.register_temp_file(other.clone());

        let dir = tempdir().expect("create temp dir");
        let temp_path = dir.path().join(".never_registered.Zz9999");
        fs::write(&temp_path, b"data").unwrap();

        {
            // No mark_registered(): Drop must not remove any registry entry.
            let _guard = TempFileGuard::new(temp_path);
        }

        assert_eq!(
            manager.temp_file_count(),
            1,
            "an unregistered guard must not disturb other registry entries on drop"
        );
        manager.unregister_temp_file(&other);
    }
}

/// The temp-file create must resolve its parent chain through the ownership
/// walk on EVERY shape, not only when the temp path's parent happens to be the
/// destination directory.
///
/// `try_create_new` takes its sandbox branch only when
/// `parent == dest_dir`. An operator `--temp-dir` elsewhere - or any call with
/// no sandbox - used to fall through to a plain `OpenOptions::create_new`,
/// which resolves the parent chain with libc. `O_EXCL` refuses a symlink at
/// the LEAF, so the exposure was never the temp name itself: it was a symlink
/// at a PARENT component redirecting the create out of the tree.
///
/// upstream: `syscall.c:3991` `do_mkstemp_atfd()`.
#[cfg(all(test, unix))]
mod confined_temp_create {
    use super::try_create_new;
    use fast_io::confinement::{
        Activation, DaemonState, LocalInsecureLinks, Role, install_session,
    };
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    /// `module/` is the confined root, `outside/secret` the out-of-tree
    /// victim, and `module/esc` a symlink out of the root. The symlink is
    /// owned by this euid, so the ownership walk TRUSTS it - what refuses the
    /// escape is the confinement root, which is why the session below must
    /// carry one.
    fn fixture(root: &Path) -> PathBuf {
        let module = root.join("module");
        std::fs::create_dir(&module).expect("module");
        std::fs::create_dir(root.join("outside")).expect("outside");
        std::fs::write(root.join("outside/secret"), b"OUTSIDE").expect("secret");
        symlink("../outside", module.join("esc")).expect("esc");
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(module.clone()),
        });
        module
    }

    /// The assertion is on WHAT THE OUT-OF-TREE DIRECTORY CONTAINS, not on the
    /// call returning `Err`: the plain create this replaces succeeds and
    /// leaves a new entry beside `secret`, which a "did it error?" test would
    /// miss if the error ever arrived for an unrelated reason.
    #[test]
    fn temp_create_refuses_a_parent_symlink_escaping_the_root() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let module = fixture(&root);
        let escaping = module.join("esc/.oc-rsync-temp-victim");

        try_create_new(&escaping, false, None, None)
            .expect_err("a temp path escaping the confinement root must be refused");

        let mut left: Vec<_> = std::fs::read_dir(root.join("outside"))
            .expect("outside readable")
            .map(|e| e.expect("entry").file_name())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![std::ffi::OsString::from("secret")],
            "nothing may be created outside the confinement root"
        );
    }

    /// Non-vacuity companion: the SAME session, a temp path INSIDE the root.
    /// Without it the cell above would also pass against a session that
    /// refused every create.
    #[test]
    fn temp_create_still_succeeds_inside_the_root() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let module = fixture(&root);
        let inside = module.join(".oc-rsync-temp-ok");

        try_create_new(&inside, false, None, None)
            .expect("an in-root temp path must still be created");
        assert!(inside.exists(), "the in-root temp file must exist");
    }

    /// Clears the process-wide destination pin when a cell ends.
    struct PinGuard;
    impl Drop for PinGuard {
        fn drop(&mut self) {
            fast_io::confinement::clear_destination_root();
        }
    }

    /// `dest/` pinned as the destination with a sandbox on it, `outside/` the
    /// victim, and `dest/sub` a symlink to `outside` owned by this euid - the
    /// swap an attacker with write access to the destination makes between
    /// the directory pass and the temp create.
    fn pinned_dest_with_swapped_parent(root: &Path) -> (PathBuf, fast_io::DirSandbox, PinGuard) {
        let dest = root.join("dest");
        std::fs::create_dir(&dest).expect("dest");
        std::fs::create_dir(root.join("outside")).expect("outside");
        symlink(root.join("outside"), dest.join("sub")).expect("swap");
        let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
        fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
        let sandbox = fast_io::DirSandbox::open_dest_anchor(&dest, Path::new("")).expect("sandbox");
        (dest, sandbox, PinGuard)
    }

    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .expect("readable")
            .map(|e| e.expect("entry").file_name())
            .collect();
        names.sort();
        names
    }

    /// The receiver's delta temp beside its file is a transfer path: a parent
    /// swapped for a symlink is refused even though this euid owns it, and
    /// nothing lands outside. The ownership walk used before followed it.
    ///
    /// upstream: receiver.c:469-470 - `secure_mkstemp(fnametmp` with no `--temp-dir` ->
    /// `secure_relative_dirfd()`; 3.5.2 prints `mkstemp ... failed:
    /// Too many levels of symbolic links (40)` for this shape.
    #[test]
    fn delta_temp_refuses_an_owned_parent_symlink_beneath_the_destination() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let (dest, sandbox, _pin) = pinned_dest_with_swapped_parent(&root);

        let error = super::create_tmpfile(&dest.join("sub/f"), None, Some(&sandbox), Some(&dest))
            .expect_err("a swapped parent must refuse the temp create");

        assert!(
            super::attempted_temp_path(&error).is_some(),
            "tagged as mkstemp"
        );
        assert!(
            entries(&root.join("outside")).is_empty(),
            "nothing may land outside"
        );
    }

    /// Non-vacuity companion: an operator `--temp-dir` keeps the ownership
    /// walk, so a temp dir reached through a symlink this euid owns is still
    /// used, as 3.5.2 does with `secure_mkstemp(..., 1)`.
    #[test]
    fn operator_temp_dir_through_an_owned_symlink_is_used() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let (dest, sandbox, _pin) = pinned_dest_with_swapped_parent(&root);
        std::fs::create_dir(root.join("tmp-real")).expect("tmp-real");
        symlink(root.join("tmp-real"), root.join("tmp")).expect("tmp link");

        let (_file, path) = super::create_tmpfile(
            &dest.join("f"),
            Some(&root.join("tmp")),
            Some(&sandbox),
            Some(&dest),
        )
        .expect("an operator temp dir through an owned symlink is followed");

        assert_eq!(path.parent(), Some(root.join("tmp").as_path()));
        assert_eq!(entries(&root.join("tmp-real")).len(), 1);
    }

    /// An operator `--temp-dir` beneath the destination is still an operator
    /// path: an owned symlink there is followed, where a transfer path through
    /// the same symlink is refused.
    ///
    /// upstream: receiver.c:470 passes `tmpdir != NULL` as
    /// `secure_mkstemp()`'s operator flag (syscall.c:4024-4079), whatever the
    /// directory's position.
    #[test]
    fn operator_temp_dir_beneath_the_destination_keeps_the_ownership_walk() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let (dest, sandbox, _pin) = pinned_dest_with_swapped_parent(&root);
        std::fs::create_dir(root.join("tmp-real")).expect("tmp-real");
        symlink(root.join("tmp-real"), dest.join("tmp")).expect("tmp link");

        super::create_tmpfile(
            &dest.join("f"),
            Some(&dest.join("tmp")),
            Some(&sandbox),
            Some(&dest),
        )
        .expect("an operator temp dir through an owned symlink is followed");

        assert_eq!(entries(&root.join("tmp-real")).len(), 1);
    }

    /// A temp create under a missing parent is a `mkstemp` failure like any
    /// other: tagged with the attempted name and carrying the real `ENOENT`,
    /// so the receiver skips the file with upstream's line instead of
    /// aborting on an untagged error.
    ///
    /// upstream: receiver.c:474-489 - the `make_path()` retry is `#if 0`, so
    /// the `ENOENT` reaches `mkstemp %s failed` and `return -1`.
    #[cfg(unix)]
    #[test]
    fn a_missing_temp_parent_is_a_tagged_mkstemp_failure() {
        let dir = test_support::create_tempdir();
        let dest = dir.path().join("missing").join("file.txt");

        let error = super::open_tmpfile(&dest, None).expect_err("the parent does not exist");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(
            logging::upstream_errno_text(&error),
            "No such file or directory (2)",
            "the report carries the real errno, not a rewrapped string"
        );
        let attempted = super::attempted_temp_path(&error).expect("tagged as mkstemp");
        assert_eq!(attempted.parent(), dest.parent());
    }
}
