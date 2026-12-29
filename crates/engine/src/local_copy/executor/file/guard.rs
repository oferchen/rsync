//! Destination file write guard with atomic temp-file-and-rename semantics.
//!
//! Provides [`DestinationWriteGuard`] which manages the lifecycle of a
//! temporary file during transfer: creation, writing, and atomic rename
//! to the final destination on commit.
//!
//! upstream: receiver.c:recv_files() - temp file creation and rename

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering as AtomicOrdering;

use crate::commit_failure::{CommitOp, attach_commit_op, attach_commit_op_between};
use crate::local_copy::LocalCopyError;

use super::super::super::NEXT_TEMP_FILE_ID;
use super::paths::{partial_dir_fname, temp_name_with_suffix};
use crate::CleanupManager;
use fast_io::entry_fs;

/// Where an interrupted `--partial` temp file is finalised, and how the temp is
/// cleaned up on failure. Mirrors upstream's `keep_partial`/`partial_dir`
/// handling in `receiver.c`/`cleanup.c`.
#[derive(Debug, Clone)]
enum PartialKind {
    /// Non-partial transfer: unlink the temp file on failure.
    Discard,
    /// `--partial` (no dir): on failure the temp is moved onto the real
    /// destination, and its modtime is tweaked to epoch 0 so a later `--update`
    /// will not skip the unfinished file. upstream: `cleanup.c` `tweak_modtime`.
    Keep,
    /// `--partial-dir=DIR`: on failure the temp is moved onto the partial-dir
    /// entry `file`. On success, when that entry was the transfer's basis
    /// (`basis`), it is removed and, for a relative dir, the now-empty
    /// `remove_dir` is rmdir'd. upstream: `receiver.c:1307-1316` gates both on
    /// `fnamecmp == partialptr`, then `handle_partial_dir()`. `refuse_move` is
    /// `refuse_partial_dir_move()`'s verdict: the dir is made, the move into
    /// it fails `EINVAL` (syscall.c:2090-2091, :3377-3381).
    Dir {
        file: PathBuf,
        remove_dir: Option<PathBuf>,
        basis: bool,
        refuse_move: bool,
    },
    /// upstream's `one_inplace`: the reconstruction was written straight into
    /// the `--partial-dir` entry, so that entry IS the staging file and there is
    /// no separate temp to move anywhere.
    ///
    /// On failure the file simply stays where it is - `partial_dest` names the
    /// staging path itself, so the shared failure finaliser performs a
    /// self-rename and leaves it untouched. On success the commit rename moves
    /// it onto the destination and only the now-empty relative dir is removed:
    /// upstream skips its `do_unlink_at(partialptr)` under `!one_inplace`
    /// (`receiver.c:1308`) precisely because `finish_transfer()` has already
    /// renamed that entry away, and then still calls
    /// `handle_partial_dir(partialptr, PDIR_DELETE)` (`receiver.c:1316`) to
    /// remove the directory.
    OneInplace {
        file: PathBuf,
        remove_dir: Option<PathBuf>,
    },
}

impl PartialKind {
    /// The path an interrupted temp is finalised onto, or `None` to unlink it.
    fn partial_dest<'a>(&'a self, final_path: &'a Path) -> Option<&'a Path> {
        match self {
            Self::Discard => None,
            Self::Keep => Some(final_path),
            Self::Dir { file, .. } | Self::OneInplace { file, .. } => Some(file),
        }
    }

    /// Whether the finalised partial's modtime should be reset to epoch 0.
    const fn tweak_mtime(&self) -> bool {
        matches!(self, Self::Keep)
    }

    /// Whether a move into the partial dir is refused after the dir is made.
    const fn refuse_move(&self) -> bool {
        matches!(
            self,
            Self::Dir {
                refuse_move: true,
                ..
            }
        )
    }
}

/// The abort-path registration a `--partial`/`--partial-dir` temp earns once
/// literal data reaches it.
///
/// upstream: `cleanup.c:159` - `_exit_cleanup()` promotes the temp onto its
/// partial destination only under `cleanup_got_literal`; until then
/// `cleanup.c:200-201` unlinks it, leaving the destination untouched.
#[derive(Debug)]
pub(crate) struct PartialPromotion {
    temp: PathBuf,
    dest: PathBuf,
    tweak_mtime: bool,
    refuse_move: bool,
}

impl PartialPromotion {
    fn register(self) {
        CleanupManager::global().register_partial(
            self.temp,
            Some(self.dest),
            self.tweak_mtime,
            self.refuse_move,
        );
    }
}

/// Per-file `cleanup_got_literal` latch, set by the copy loops on their first
/// literal write.
///
/// It carries the pending [`PartialPromotion`] so that the process-wide abort
/// path learns about the literal data the moment it lands, not when the copy
/// returns. upstream: `receiver.c:575` sets the flag in `receive_data()`'s
/// literal branch, and `receiver.c:978` clears it for each new file.
#[derive(Debug, Default)]
pub(crate) struct LiteralLatch {
    got_literal: bool,
    promotion: Option<PartialPromotion>,
}

impl LiteralLatch {
    /// Resets the latch for a new file whose temp earns `promotion`.
    pub(crate) fn arm(&mut self, promotion: Option<PartialPromotion>) {
        *self = Self {
            got_literal: false,
            promotion,
        };
    }

    /// Records that literal data is about to reach the temp.
    #[inline]
    pub(crate) fn note(&mut self) {
        if !self.got_literal {
            self.got_literal = true;
            if let Some(promotion) = self.promotion.take() {
                promotion.register();
            }
        }
    }

    /// Returns whether literal data was written and disarms the latch.
    pub(crate) fn take(&mut self) -> bool {
        self.promotion = None;
        std::mem::take(&mut self.got_literal)
    }
}

/// Generates a six-character mkstemp-style suffix from process-unique inputs.
///
/// upstream fills the `.XXXXXX` template via `mkstemp`; we retry `create_new`
/// with fresh suffixes on the rare collision, so the suffix only needs to vary.
fn temp_suffix() -> String {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let counter = NEXT_TEMP_FILE_ID.fetch_add(1, AtomicOrdering::Relaxed) as u64;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let mut state =
        (u64::from(std::process::id()) ^ nanos).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ counter;
    let mut suffix = String::with_capacity(6);
    for _ in 0..6 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        suffix.push(ALPHABET[(state >> 33) as usize % ALPHABET.len()] as char);
    }
    suffix
}

/// Removes an existing destination file.
///
/// If the file does not exist, succeeds without error.
///
/// # Errors
///
/// Returns an error if the file exists but cannot be removed due to permissions
/// or other I/O errors.
pub fn remove_existing_destination(path: &Path) -> Result<(), LocalCopyError> {
    match entry_fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(LocalCopyError::io(
            "remove existing destination",
            path.to_path_buf(),
            error,
        )),
    }
}

/// Removes an incomplete destination file, ignoring all errors.
///
/// Unlike [`remove_existing_destination`], silently ignores permission errors
/// since this is called during error recovery where the original error takes
/// priority.
pub fn remove_incomplete_destination(destination: &Path) {
    if let Err(error) = entry_fs::remove_file(destination)
        && error.kind() != io::ErrorKind::NotFound
    {
        // Preserve the original error from the transfer attempt.
    }
}

/// Creates the staging temp file with `create_new` semantics.
///
/// On Windows `entry_fs::create_new` creates it in the open directory of the
/// destination and never through a symlink or junction planted at its name
/// (CVE-2024-12747).
///
/// Exclusively creates the staging temp, resolving through the ownership walk
/// when the operator named a `--temp-dir`.
///
/// upstream: `receiver.c:439-447` `open_tmpfile()` - for any non-chrooted
/// receiver upstream calls `secure_mkstemp(fnametmp, mode, tmpdir != NULL)`,
/// whose third argument selects the ownership-walk resolver for an
/// operator-supplied `--temp-dir` and the strict transfer-path one otherwise.
/// `operator_path` carries upstream's own parameter name and meaning, and it is
/// `temp_dir.is_some()` for the same reason upstream writes `tmpdir != NULL`.
///
/// Without the walk, `O_EXCL` guards only the final component: it refuses a
/// planted `.name.XXXXXX`, but a symlink planted at the `--temp-dir` itself is
/// resolved through before the leaf is reached, so the scratch file - and the
/// transferred data with it - is written outside the tree.
///
/// The `--insecure-links` opt-out needs no threading here: the walk consults
/// the installed session policy itself (`fast_io::confinement`), so an
/// opted-out session keeps following exactly as before.
///
/// The mode stays `0o666` so the umask still decides the created bits, matching
/// what `OpenOptions::create_new` did; this change is about WHICH path is
/// resolved, not what permissions land on the temp.
///
/// `like` is the source of a file that is new at the destination. On Windows the
/// temp is hidden, a system file or encrypted when that source is.
fn create_new_temp(
    path: &Path,
    operator_path: bool,
    like: Option<&fs::Metadata>,
) -> io::Result<fs::File> {
    #[cfg(windows)]
    {
        let _ = operator_path;
        match like {
            Some(source) => entry_fs::create_new_like(path, source),
            None => entry_fs::create_new(path),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = like;
        if operator_path {
            return fast_io::operator_open_create_new(path, 0o666);
        }
        // Beside the destination the temp is named relative to the entered
        // directory, as upstream's `open_tmpfile()` names it relative to the
        // cwd `change_dir()` entered (`rsync-3.5.2/receiver.c:413`).
        fast_io::destination_at::create_new(path, 0o666)
    }
}

/// Renames the staging temp onto the destination, held to it on Windows and
/// io_uring-accelerated on Linux.
///
/// On Windows `entry_fs::commit` renames by handle into the open directory of
/// the destination, so a directory that is replaced by a junction between the
/// create and the commit does not lead the file elsewhere (CVE-2024-12747). On
/// other platforms it prefers an `IORING_OP_RENAMEAT` SQE, falling back to
/// `std::fs::rename`.
///
/// `replace_existing` is always `true`: upstream `do_rename` overwrites the
/// destination, matching `std::fs::rename`'s replace semantics.
///
/// On Unix a known `dest_root` routes the rename through
/// `fast_io::confined_rename`, which resolves each endpoint that lies beneath
/// the root through the per-component confined walk. Without that, an
/// attacker who flips a destination parent directory to a symlink between
/// temp-create and commit redirects the transferred file outside the tree -
/// the escape upstream's `rename-fullpath-symlink-race` test demonstrates, and
/// which an absolute `--temp-dir` makes reachable because the source endpoint
/// then lives outside the tree.
///
/// upstream: `rsync-3.5.2/syscall.c:2076` `do_rename_at()` - "Confine each side
/// independently. [...] Doing each side independently means an absolute source
/// never disables confinement of a relative destination."
fn hardened_rename(
    temp_path: &Path,
    final_path: &Path,
    dest_root: Option<&Path>,
) -> io::Result<()> {
    // Test-only fault injection: force the EXDEV boundary so the copy+remove
    // fallback runs deterministically on a single filesystem (and on Windows CI,
    // where a real second volume is unavailable).
    #[cfg(test)]
    if force_exdev_active() {
        return Err(simulated_cross_device_error());
    }
    #[cfg(windows)]
    {
        let _ = dest_root;
        entry_fs::commit(temp_path, final_path)
    }
    #[cfg(not(windows))]
    {
        if let Some(root) = dest_root {
            return fast_io::confined_rename(root, temp_path, final_path, true);
        }
        if let Some(result) = fast_io::try_rename_via_io_uring(temp_path, final_path) {
            result
        } else {
            fs::rename(temp_path, final_path)
        }
    }
}

/// Moves the staging temp onto the destination across filesystems: the `EXDEV`
/// arm of [`hardened_rename`]'s caller.
///
/// On Unix the copy resolves each endpoint the way the confined rename did, so
/// a destination parent flipped to a symlink cannot redirect the copy outside
/// `dest_root` either. `--fsync` needs no sync here: the committed destination
/// is registered with the deferred sync after the commit.
///
/// upstream: `util1.c:636-663` `robust_rename()` - the `EXDEV` arm runs
/// `copy_file()`, whose `unlink_and_reopen()` clears the destination first,
/// then `do_unlink_at(from)`.
#[cfg(unix)]
fn cross_device_move(
    temp_path: &Path,
    final_path: &Path,
    dest_root: Option<&Path>,
) -> io::Result<()> {
    fast_io::confined_copy_then_unlink(dest_root, temp_path, final_path, false)
}

/// Non-Unix arm of [`cross_device_move`].
#[cfg(not(unix))]
fn cross_device_move(
    temp_path: &Path,
    final_path: &Path,
    _dest_root: Option<&Path>,
) -> io::Result<()> {
    if !entry_fs::commit_by_copy(temp_path, final_path)? {
        crate::util::encryption::warn_not_encrypted(final_path);
    }
    Ok(())
}

/// Whether a `linkat(2)` failure means the platform cannot publish an anonymous
/// inode *at all*, as opposed to refusing this particular commit.
///
/// `O_TMPFILE` is an optimisation, and the write strategy already degrades to a
/// named temp when the *open* fails. The same rule has to hold at commit time:
/// a filesystem can accept `O_TMPFILE` and still refuse the `linkat` that gives
/// the inode a name (a filesystem without hard links reports `EPERM`, an
/// interposed or restricted `linkat` reports `EOPNOTSUPP`, an old kernel
/// `ENOSYS`). Upstream never reaches this state - `receiver.c` only ever stages
/// into a named temp - so aborting here would lose a file no upstream run can
/// lose.
///
/// The set is deliberately narrow. A confinement refusal reports `ELOOP`
/// (`fast_io::confined_link_anonymous`) and stays fatal: degrading it would
/// write the payload through the very path the confined walk just refused.
/// `ENOSPC`, `EDQUOT` and `EMLINK` are genuine failures and stay fatal too.
#[cfg(target_os = "linux")]
fn anonymous_publish_unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(fast_io::errno::EOPNOTSUPP | fast_io::errno::EPERM | fast_io::errno::ENOSYS)
    )
}

// Test-only fault injection for the commit rename boundary. A thread-local flag
// (nextest runs each test in its own process, and the guard is thread-scoped
// regardless) makes `hardened_rename` report a cross-device error, driving the
// EXDEV copy+remove fallback without a real second filesystem. Mirrors the
// transfer disk-commit `ForceExdev` harness so both commit paths are exercised
// identically.
#[cfg(test)]
thread_local! {
    static FORCE_EXDEV: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn force_exdev_active() -> bool {
    FORCE_EXDEV.with(std::cell::Cell::get)
}

/// Builds an error [`fast_io::is_cross_device`] recognizes on the current
/// platform: `EXDEV` (errno 18) on Unix, `ERROR_NOT_SAME_DEVICE` (17) on
/// Windows.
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

/// Test-only RAII guard that forces [`hardened_rename`] onto the cross-device
/// path for its lifetime, exercising the copy+remove fallback.
#[cfg(test)]
struct ForceExdev;

#[cfg(test)]
impl ForceExdev {
    fn new() -> Self {
        FORCE_EXDEV.with(|c| c.set(true));
        Self
    }
}

#[cfg(test)]
impl Drop for ForceExdev {
    fn drop(&mut self) {
        FORCE_EXDEV.with(|c| c.set(false));
    }
}

// Test-only fault injection for the anonymous commit boundary, mirroring
// `ForceExdev` above: it makes the `linkat` report a chosen errno, so both
// sides of the degrade decision - the unsupported errnos that fall back and the
// refusals that must stay fatal - are exercised on a filesystem that does
// support publishing an `O_TMPFILE` inode. Zero means "no injection".
#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static FORCED_LINK_ERRNO: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, target_os = "linux"))]
fn forced_link_errno() -> Option<i32> {
    match FORCED_LINK_ERRNO.with(std::cell::Cell::get) {
        0 => None,
        errno => Some(errno),
    }
}

/// Test-only RAII guard that forces the anonymous commit's `linkat` to fail
/// with `errno` for its lifetime.
#[cfg(all(test, target_os = "linux"))]
struct ForceLinkErrno;

#[cfg(all(test, target_os = "linux"))]
impl ForceLinkErrno {
    fn new(errno: i32) -> Self {
        FORCED_LINK_ERRNO.with(|c| c.set(errno));
        Self
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Drop for ForceLinkErrno {
    fn drop(&mut self) {
        FORCED_LINK_ERRNO.with(|c| c.set(0));
    }
}

/// Finalization strategy for destination writes.
///
/// Named temp files use rename; anonymous temp files use `linkat(2)`.
#[derive(Debug)]
enum GuardStrategy {
    /// Traditional named temp file - commit via rename.
    NamedTempFile {
        temp_path: PathBuf,
        partial: PartialKind,
    },
    /// Linux `O_TMPFILE` anonymous file - commit via `linkat(2)`.
    ///
    /// The file descriptor is held by the caller; `commit` uses
    /// `fast_io::link_anonymous_tmpfile` to materialize it. On drop
    /// without commit, the kernel reclaims the anonymous inode.
    #[cfg(target_os = "linux")]
    Anonymous {
        /// Kept alive so the fd stays open until `link_anonymous_tmpfile`.
        file: Option<fs::File>,
    },
}

/// A guard for atomic file writes via temporary files.
///
/// This type provides atomic file updates by writing to a temporary file and then
/// renaming it to the final destination on commit. If the guard is dropped without
/// calling [`commit`](Self::commit), the temporary file is automatically cleaned up
/// (unless in partial mode).
///
/// # Modes
///
/// - **Normal mode** (`partial = false`): Temporary files are staged beside the
///   destination as `.<name>.XXXXXX` (upstream `get_tmpname()`) and are
///   automatically cleaned up on failure.
/// - **Partial mode** (`partial = true`): The temp is staged the same way but is
///   preserved on failure - moved onto the destination (`--partial`) or into the
///   `--partial-dir` - so the transfer can resume.
/// - **Anonymous mode** (Linux only): Uses `O_TMPFILE` + `linkat(2)` for zero-cleanup
///   atomic writes. No directory entry exists until commit.
///
/// # Example
///
/// ```no_run
/// use engine::local_copy::DestinationWriteGuard;
/// use std::io::Write;
/// use std::path::Path;
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let dest = Path::new("output.txt");
/// let (guard, mut file) = DestinationWriteGuard::new(dest, false, None, None)?;
///
/// file.write_all(b"Hello, world!")?;
/// drop(file);
///
/// guard.commit()?;
/// # Ok(())
/// # }
/// ```
pub struct DestinationWriteGuard {
    final_path: PathBuf,
    strategy: GuardStrategy,
    committed: bool,
    /// Whether an aborted transfer may still promote the temp onto its
    /// partial destination: set once literal data was written, or once the
    /// temp stopped being a scratch file. upstream: `cleanup.c:159`
    /// `cleanup_got_literal`.
    keep_on_abort: bool,
    /// Root of the destination tree, when the caller knows one. Confines the
    /// commit rename; see [`hardened_rename`].
    dest_root: Option<PathBuf>,
}

impl DestinationWriteGuard {
    /// Creates a new write guard whose commit rename is **not** confined.
    ///
    /// Equivalent to [`new_confined`](Self::new_confined) with no destination
    /// root. Callers that know the root - every production copy path does, via
    /// the plan's destination root - must use `new_confined` instead, or a
    /// destination parent flipped to a symlink mid-transfer can redirect the
    /// commit outside the tree.
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary file cannot be created, the
    /// destination directory does not exist, or permission is denied.
    pub fn new(
        destination: &Path,
        partial: bool,
        partial_dir: Option<&Path>,
        temp_dir: Option<&Path>,
    ) -> Result<(Self, fs::File), LocalCopyError> {
        Self::new_confined(destination, partial, partial_dir, temp_dir, None)
    }

    /// Creates a new write guard with an associated temporary file, confining
    /// the commit rename beneath `dest_root`.
    ///
    /// The temporary file is created in the same directory as the
    /// destination (or in `temp_dir` if provided) to ensure atomic rename.
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary file cannot be created, the
    /// destination directory does not exist, or permission is denied.
    pub fn new_confined(
        destination: &Path,
        partial: bool,
        partial_dir: Option<&Path>,
        temp_dir: Option<&Path>,
        dest_root: Option<&Path>,
    ) -> Result<(Self, fs::File), LocalCopyError> {
        Self::new_like(destination, partial, partial_dir, temp_dir, dest_root, None)
    }

    /// [`new_confined`](Self::new_confined) for a file that is new at the
    /// destination: on Windows it is hidden, a system file or encrypted when its
    /// source, whose metadata is `like`, is.
    ///
    /// # Errors
    ///
    /// As [`new_confined`](Self::new_confined).
    pub fn new_like(
        destination: &Path,
        partial: bool,
        partial_dir: Option<&Path>,
        temp_dir: Option<&Path>,
        dest_root: Option<&Path>,
        like: Option<&fs::Metadata>,
    ) -> Result<(Self, fs::File), LocalCopyError> {
        let partial_kind = if partial {
            match partial_dir {
                Some(dir) => {
                    let file = partial_dir_fname(destination, dir);
                    // upstream: handle_partial_dir() only rmdir's a *relative*
                    // partial dir; an absolute one is a reserved location.
                    let remove_dir = if dir.is_relative() {
                        file.parent().map(Path::to_path_buf)
                    } else {
                        None
                    };
                    PartialKind::Dir {
                        file,
                        remove_dir,
                        basis: false,
                        refuse_move: crate::refuse_partial_dir_move(dir).is_err(),
                    }
                }
                None => PartialKind::Keep,
            }
        } else {
            PartialKind::Discard
        };

        // upstream: receiver.c always stages into a `.name.XXXXXX` temp beside
        // the destination (or in --temp-dir), regardless of partial mode; the
        // partial only appears at its final resting place on interrupt/success.
        loop {
            let temp_path = temp_name_with_suffix(destination, temp_dir, &temp_suffix());
            match create_new_temp(&temp_path, temp_dir.is_some(), like) {
                Ok(file) => {
                    let final_path = destination.to_path_buf();
                    // upstream: receiver.c:1251 `cleanup_set()` names every
                    // temp, partial or not, so the abort path that cannot wait
                    // for this guard still unlinks it (cleanup.c:200-201). The
                    // temp holds no literal data yet, so the abort path may only
                    // unlink it; the `LiteralLatch` upgrades the entry once data
                    // lands.
                    CleanupManager::global().register_partial(
                        temp_path.clone(),
                        None,
                        false,
                        false,
                    );
                    return Ok((
                        Self {
                            final_path,
                            strategy: GuardStrategy::NamedTempFile {
                                temp_path,
                                partial: partial_kind,
                            },
                            committed: false,
                            keep_on_abort: false,
                            dest_root: dest_root.map(Path::to_path_buf),
                        },
                        file,
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    continue;
                }
                // upstream: receiver.c:465-468 - `mkstemp %s failed`, per file.
                Err(error) => {
                    let error = attach_commit_op(CommitOp::Mkstemp, &temp_path, error);
                    return Err(LocalCopyError::io("copy file", temp_path, error));
                }
            }
        }
    }

    /// Creates a write guard for upstream's `one_inplace` staging: the
    /// reconstruction is written straight into the `--partial-dir` entry and
    /// that entry is renamed onto the destination on commit.
    ///
    /// `partial_file` is upstream's `partialptr` - `partial_dir_fname(fname)`,
    /// the operator-named `--partial-dir` path. It is opened through
    /// `fast_io`'s three-arm in-place chain with
    /// [`InplaceResolution::OperatorWalk`](fast_io::InplaceResolution::OperatorWalk),
    /// which is upstream's `one_inplace` argument to `secure_recv_open()`: the
    /// target is an operator-supplied path that may legitimately point outside
    /// the transfer tree, so every component is walked and a foreign-owned
    /// symlink is refused. Threading the walk through *every* arm is the point -
    /// a `protected_regular` retry that dropped to the plain resolver would
    /// follow a parent flipped to a symlink inside the `EACCES` window.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync-3.5.2/receiver.c:1212-1213` - `if (inplace || one_inplace) {
    ///   fnametmp = one_inplace ? partialptr : fname; }`. The in-place target of
    ///   a `one_inplace` update is the file in the partial dir, **not** the live
    ///   destination.
    /// - `rsync-3.5.2/receiver.c:1221-1241` - the three-arm open chain, each arm
    ///   handed `one_inplace`.
    /// - `rsync-3.5.2/receiver.c:1305` - `finish_transfer(fname, fnametmp, ...)`
    ///   with `fnametmp == partialptr` renames the grown partial onto the
    ///   destination.
    ///
    /// # Errors
    ///
    /// Returns an error when the partial-dir entry cannot be opened for writing,
    /// including the ownership walk's refusal of a foreign-owned component.
    pub fn new_one_inplace(
        destination: &Path,
        partial_file: &Path,
        partial_dir: &Path,
        dest_root: Option<&Path>,
    ) -> Result<(Self, fs::File), LocalCopyError> {
        // The entry keeps its contents: it can be the delta basis, and an
        // interrupted copy must not leave less than was there.
        let file = fast_io::open_inplace_output(
            partial_file,
            false,
            fast_io::InplaceResolution::OperatorWalk,
        )
        // upstream: receiver.c:1242-1244 - the `one_inplace` target is
        // `partialptr`, reported as `open %s failed`.
        .map_err(|error| {
            let error = attach_commit_op(CommitOp::Open, partial_file, error);
            LocalCopyError::io("copy file", partial_file, error)
        })?;

        // upstream: `handle_partial_dir()` only removes a *relative* partial
        // dir; an absolute one is a reserved location.
        let remove_dir = if partial_dir.is_relative() {
            partial_file.parent().map(Path::to_path_buf)
        } else {
            None
        };
        let staging = partial_file.to_path_buf();
        CleanupManager::global().register_partial(
            staging.clone(),
            Some(staging.clone()),
            false,
            false,
        );

        Ok((
            Self {
                final_path: destination.to_path_buf(),
                strategy: GuardStrategy::NamedTempFile {
                    temp_path: staging.clone(),
                    partial: PartialKind::OneInplace {
                        file: staging,
                        remove_dir,
                    },
                },
                committed: false,
                // upstream: receiver.c:1246 - `cleanup_set(NULL, NULL, ...)`
                // gives the in-place partial-dir entry no `cleanup_fname`, so
                // no abort ever unlinks it.
                keep_on_abort: true,
                dest_root: dest_root.map(Path::to_path_buf),
            },
            file,
        ))
    }

    /// Creates a write guard backed by an anonymous `O_TMPFILE` file descriptor.
    ///
    /// On Linux 3.11+ with a supporting filesystem, this opens an anonymous inode
    /// via `O_TMPFILE`. The returned `File` is writable but invisible in the
    /// directory listing. Calling [`commit`](Self::commit) materializes it at the
    /// destination using `linkat(2)`.
    ///
    /// `dest_root` confines that `linkat` exactly as it confines the commit
    /// rename: this strategy publishes the file under its final name with
    /// `linkat` instead of `rename`, so it is the same commit decision and
    /// needs the same anchoring. Leaving it unconfined made the escape
    /// platform-split - `O_TMPFILE` exists only on Linux, so the destination
    /// tree was protected on macOS and open on Linux.
    ///
    /// # Errors
    ///
    /// Returns an error if `O_TMPFILE` is not supported or the directory is not
    /// writable. Callers should fall back to [`new`](Self::new) on failure.
    #[cfg(target_os = "linux")]
    pub fn new_anonymous(
        destination: &Path,
        dest_root: Option<&Path>,
    ) -> Result<(Self, fs::File), LocalCopyError> {
        let dir = destination.parent().unwrap_or(Path::new("."));
        let file = fast_io::open_anonymous_tmpfile(dir, 0o644)
            .map_err(|error| LocalCopyError::io("open anonymous temp file", destination, error))?;
        // Clone the fd so the guard retains one for linkat while the caller
        // writes through the other. Both refer to the same anonymous inode.
        let writer = file
            .try_clone()
            .map_err(|error| LocalCopyError::io("clone anonymous temp fd", destination, error))?;
        Ok((
            Self {
                final_path: destination.to_path_buf(),
                strategy: GuardStrategy::Anonymous { file: Some(file) },
                committed: false,
                keep_on_abort: false,
                dest_root: dest_root.map(Path::to_path_buf),
            },
            writer,
        ))
    }

    /// Returns the path to the staging (temporary) file.
    ///
    /// For named temp files this is the on-disk temp path. For anonymous files
    /// this returns the final destination path since no intermediate path exists.
    #[must_use]
    pub fn staging_path(&self) -> &Path {
        match &self.strategy {
            GuardStrategy::NamedTempFile { temp_path, .. } => temp_path,
            #[cfg(target_os = "linux")]
            GuardStrategy::Anonymous { .. } => &self.final_path,
        }
    }

    /// Publishes the staged temp into the `--partial-dir` entry, leaving the
    /// pending [`commit`](Self::commit) to rename that entry onto the
    /// destination.
    ///
    /// Returns the staged path, or `None` when no `--partial-dir` applies - the
    /// guard is then untouched and its ordinary commit still renames the temp
    /// straight onto the destination.
    ///
    /// upstream: `receiver.c:1318-1331` - under `--delay-updates` the receiver
    /// calls `handle_partial_dir(partialptr, PDIR_CREATE)` and then
    /// `finish_transfer(partialptr, fnametmp, ...)`, so the completed file lands
    /// in the partial dir under its real name and only
    /// `handle_delayed_updates()` (`receiver.c:701-736`) renames it onto the
    /// destination after the walk. Deferring this guard's own
    /// temp-to-destination rename instead reaches the same end state but never
    /// creates the operator-named `--partial-dir` at all.
    ///
    /// The abort path is deliberately unchanged: the temp now already sits at
    /// its partial-dir resting place, so an interrupted run leaves it there to
    /// be resumed exactly as before.
    ///
    /// # Errors
    ///
    /// Returns an error if the partial directory cannot be created or the temp
    /// file cannot be renamed into it.
    pub fn stage_into_partial_dir(&mut self) -> Result<Option<PathBuf>, LocalCopyError> {
        #[allow(irrefutable_let_patterns)]
        let GuardStrategy::NamedTempFile { temp_path, partial } = &mut self.strategy else {
            return Ok(None);
        };
        // upstream: receiver.c:1318 - `keep_partial && partialptr && (!one_inplace
        // || delay_updates)`. A `one_inplace` update wrote INTO the partial-dir
        // entry, so under `--delay-updates` it is already staged there and
        // upstream's `finish_transfer(partialptr, fnametmp, ...)` is a
        // self-rename; only the deferred commit remains.
        if let PartialKind::OneInplace { file, .. } = partial {
            return Ok(Some(file.clone()));
        }
        let PartialKind::Dir {
            file, refuse_move, ..
        } = partial
        else {
            return Ok(None);
        };
        let staged = file.clone();
        if let Some(parent) = staged.parent() {
            // upstream: receiver.c:1319-1325 - the file is discarded and the
            // walk goes on, so the failure is tagged for the per-entry report.
            crate::create_partial_dir(parent).map_err(|error| {
                let error = attach_commit_op_between(
                    CommitOp::PartialDir,
                    parent,
                    Some(&self.final_path),
                    error,
                );
                LocalCopyError::io("create partial dir", parent, error)
            })?;
        }
        // upstream: receiver.c:1328 finish_transfer(partialptr, ...) renames
        // through do_rename_at(), which refuses a `..` partial dir after the
        // mkdir above (syscall.c:2090-2091, :3377-3381); the temp is unlinked
        // (rsync.c:919-925) when this guard drops.
        if *refuse_move {
            let error = crate::refused_partial_dir_rename(temp_path);
            let error = attach_commit_op_between(CommitOp::Rename, temp_path, Some(&staged), error);
            return Err(LocalCopyError::io("stage delayed update", &staged, error));
        }
        // The user named the partial dir, so a link in its path is followed.
        // Below the destination the directory is still the held one.
        #[cfg(windows)]
        let moved = entry_fs::rename(temp_path, &staged);
        #[cfg(not(windows))]
        let moved = hardened_rename(temp_path, &staged, self.dest_root.as_deref());
        moved.map_err(|error| LocalCopyError::io("stage delayed update", &staged, error))?;
        CleanupManager::global().unregister_partial(temp_path);
        // The pending commit now renames the staged entry onto the destination,
        // and `partial_dest()` still points at that same entry, so a drop before
        // the commit is a self-rename that leaves the staged file in place.
        // upstream: receiver.c:1337 `cleanup_disable()` - the completed entry
        // is no longer a scratch temp an abort may unlink.
        temp_path.clone_from(&staged);
        self.keep_on_abort = true;
        Ok(Some(staged))
    }

    /// Records that the `--partial-dir` entry is this transfer's basis, so a
    /// successful commit removes it (upstream's `fnamecmp == partialptr`,
    /// `receiver.c:1307`). Without it the commit leaves the partial dir alone.
    pub fn set_partial_dir_basis(&mut self) {
        if let GuardStrategy::NamedTempFile {
            partial: PartialKind::Dir { basis, .. },
            ..
        } = &mut self.strategy
        {
            *basis = true;
        }
    }

    /// The `--partial-dir` entry a relative partial dir should be rmdir'd from
    /// once the entry has been moved out of it.
    ///
    /// `None` for an absolute `--partial-dir`, which upstream treats as a
    /// reserved location and never removes.
    ///
    /// upstream: `util1.c:handle_partial_dir()` - `if (!create && *partial_dir
    /// == '/') return 1;` guards the `do_rmdir_at()`.
    pub fn partial_dir_to_remove(&self) -> Option<&Path> {
        match &self.strategy {
            GuardStrategy::NamedTempFile {
                partial:
                    PartialKind::Dir { remove_dir, .. } | PartialKind::OneInplace { remove_dir, .. },
                ..
            } => remove_dir.as_deref(),
            GuardStrategy::NamedTempFile { .. } => None,
            #[cfg(target_os = "linux")]
            GuardStrategy::Anonymous { .. } => None,
        }
    }

    /// Commits the temporary file to the final destination.
    ///
    /// For named temp files, this atomically renames the temp file. For anonymous
    /// files, this uses `linkat(2)` to materialize the inode at the destination.
    ///
    /// If the destination already exists, it is removed before the commit.
    ///
    /// Returns `true` when the commit required a cross-device copy (EXDEV fallback)
    /// instead of an atomic rename. Callers holding an open fd to the temp file
    /// must invalidate it after a cross-device commit because the destination is a
    /// new inode - fd-based metadata operations (fchmod/fchown) would target the
    /// now-unlinked temp inode instead of the destination.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The rename, linkat, or copy operation fails
    /// - The destination cannot be removed
    /// - Permission is denied
    pub fn commit(mut self) -> Result<bool, LocalCopyError> {
        // Extract values from strategy before calling methods on self,
        // to avoid borrowing self.strategy and self simultaneously.
        enum CommitAction {
            Named(PathBuf),
            #[cfg(target_os = "linux")]
            Anonymous(Option<std::fs::File>),
        }

        let (action, partial) = match &mut self.strategy {
            GuardStrategy::NamedTempFile { temp_path, partial } => (
                CommitAction::Named(temp_path.clone()),
                Some(partial.clone()),
            ),
            #[cfg(target_os = "linux")]
            GuardStrategy::Anonymous { file } => (CommitAction::Anonymous(file.take()), None),
        };

        let cross_device = match action {
            CommitAction::Named(temp_path) => {
                let cross = self.commit_named_temp_file(temp_path.clone())?;
                match partial {
                    Some(PartialKind::Keep) => {
                        CleanupManager::global().unregister_partial(&temp_path);
                    }
                    // upstream: receiver.c:1307-1316 - only when the partial-dir
                    // entry was the basis (`fnamecmp == partialptr`) does a
                    // successful finish_transfer unlink it and
                    // handle_partial_dir(partialptr, PDIR_DELETE) rmdir a
                    // now-empty relative partial dir. An empty, unused partial
                    // dir the user pre-created survives.
                    Some(PartialKind::Dir {
                        file,
                        remove_dir,
                        basis,
                        ..
                    }) => {
                        CleanupManager::global().unregister_partial(&temp_path);
                        // A relative partial dir (`remove_dir` is set) lies
                        // below the destination, so the entry is removed through
                        // the secure walk: a partial dir symlinked out of the
                        // tree must not cost a file outside it.
                        let consumed = basis
                            && if remove_dir.is_some() {
                                fast_io::destination_at::remove_file_secure(&file).is_ok()
                            } else {
                                entry_fs::remove_file(&file).is_ok()
                            };
                        if consumed && let Some(dir) = &remove_dir {
                            let _ = entry_fs::remove_dir(dir);
                        }
                    }
                    // upstream: receiver.c:1308-1316 - under `one_inplace`
                    // the `do_unlink_at(partialptr)` is skipped (the commit
                    // rename already moved that entry onto the destination) but
                    // `handle_partial_dir(partialptr, PDIR_DELETE)` still runs,
                    // so the emptied relative partial dir is removed.
                    Some(PartialKind::OneInplace { remove_dir, .. }) => {
                        CleanupManager::global().unregister_partial(&temp_path);
                        if let Some(dir) = &remove_dir {
                            let _ = entry_fs::remove_dir(dir);
                        }
                    }
                    Some(PartialKind::Discard) => {
                        CleanupManager::global().unregister_partial(&temp_path);
                    }
                    None => {}
                }
                cross
            }
            #[cfg(target_os = "linux")]
            CommitAction::Anonymous(file) => {
                self.commit_anonymous(file)?;
                false
            }
        };
        self.committed = true;
        Ok(cross_device)
    }

    /// Commits a named temp file via rename with retry logic.
    ///
    /// On Linux 5.11+ with io_uring available, the rename is submitted as an
    /// `IORING_OP_RENAMEAT` SQE instead of a synchronous `rename(2)` syscall.
    /// Falls back to `std::fs::rename` on all other platforms or when the
    /// kernel lacks the opcode.
    ///
    /// upstream: `util1.c:robust_rename()` - retry up to 4 times on `ETXTBSY`.
    /// Returns `true` when commit used a cross-device copy instead of rename.
    ///
    /// The rename dispatch and the EXDEV detection share the transfer
    /// disk-commit path's robust primitives: the cross-device fallback is
    /// keyed on [`fast_io::is_cross_device`] (raw `ERROR_NOT_SAME_DEVICE` = 17
    /// on Windows / `EXDEV` on Unix), the single source of truth, so this guard
    /// and the transfer commit harden the same operation identically.
    fn commit_named_temp_file(&self, temp_path: PathBuf) -> Result<bool, LocalCopyError> {
        let mut tries = 4u32;
        loop {
            match hardened_rename(&temp_path, &self.final_path, self.dest_root.as_deref()) {
                Ok(()) => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.clear_rename_target()?;
                    hardened_rename(&temp_path, &self.final_path, self.dest_root.as_deref())
                        .map_err(|rename_error| self.rename_failure(&temp_path, rename_error))?;
                    return Ok(false);
                }
                Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => {
                    tries -= 1;
                    if tries == 0 {
                        return Err(self.rename_failure(&temp_path, error));
                    }
                    self.clear_rename_target()?;
                }
                Err(error) if fast_io::is_cross_device(&error) => {
                    cross_device_move(&temp_path, &self.final_path, self.dest_root.as_deref())
                        .map_err(|copy_error| {
                            // upstream: rsync.c:919-921 - `copy %s -> "%s"`
                            // when robust_rename() fell back to a copy.
                            let copy_error = attach_commit_op_between(
                                CommitOp::Copy,
                                &temp_path,
                                Some(&self.final_path),
                                copy_error,
                            );
                            LocalCopyError::io(
                                self.finalise_action(),
                                self.final_path.clone(),
                                copy_error,
                            )
                        })?;
                    return Ok(true);
                }
                Err(error) => return Err(self.rename_failure(&temp_path, error)),
            }
        }
    }

    /// Removes what holds the final name.
    fn clear_rename_target(&self) -> Result<(), LocalCopyError> {
        match entry_fs::remove_file(&self.final_path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(LocalCopyError::io(
                "remove existing destination",
                self.final_path.clone(),
                error,
            )),
            _ => Ok(()),
        }
    }

    /// Wraps a failed rename of `temp_path` onto the destination, tagged so the
    /// receiver reports it as upstream's per-file `rename %s -> "%s"` line.
    ///
    /// upstream: rsync.c:918-927 - `finish_transfer()` reports the rename and
    /// returns 0; `recv_files()` moves on to the next file.
    fn rename_failure(&self, temp_path: &Path, error: io::Error) -> LocalCopyError {
        let error =
            attach_commit_op_between(CommitOp::Rename, temp_path, Some(&self.final_path), error);
        LocalCopyError::io(self.finalise_action(), temp_path.to_path_buf(), error)
    }

    /// Commits an anonymous `O_TMPFILE` via `linkat(2)`.
    ///
    /// If the destination already exists, it is removed first so `linkat` succeeds.
    ///
    /// When `linkat` reports that the platform cannot publish an anonymous inode
    /// at all, the commit degrades to a named temp file
    /// ([`commit_anonymous_via_named_temp`](Self::commit_anonymous_via_named_temp))
    /// instead of failing the transfer.
    #[cfg(target_os = "linux")]
    fn commit_anonymous(&self, file: Option<fs::File>) -> Result<(), LocalCopyError> {
        let file = file.ok_or_else(|| {
            LocalCopyError::io(
                "finalise anonymous temp file",
                &self.final_path,
                io::Error::other("anonymous fd already consumed"),
            )
        })?;
        // Link first and only clear the destination on EEXIST, mirroring
        // `hardened_rename`'s retry shape. Removing up front would make a
        // *refused* commit destructive: the confined walk rejects an escaping
        // destination after the unlink, leaving nothing behind. Upstream
        // refuses without touching the file, and so must this.
        let attempt = |guard: &Self| {
            #[cfg(test)]
            if let Some(errno) = forced_link_errno() {
                return Err(io::Error::from_raw_os_error(errno));
            }
            match guard.dest_root.as_deref() {
                Some(root) => {
                    use std::os::fd::AsFd;
                    fast_io::confined_link_anonymous(file.as_fd(), root, &guard.final_path)
                }
                None => fast_io::link_anonymous_tmpfile(&file, &guard.final_path),
            }
        };

        let published = match attempt(self) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                remove_existing_destination(&self.final_path)?;
                attempt(self)
            }
            result => result,
        };

        match published {
            Ok(()) => Ok(()),
            Err(error) if anonymous_publish_unsupported(&error) => {
                self.commit_anonymous_via_named_temp(&file)
            }
            Err(error) => Err(LocalCopyError::io(
                "finalise anonymous temp file",
                &self.final_path,
                error,
            )),
        }
    }

    /// Materialises the staged anonymous inode through a named temp file.
    ///
    /// The payload only exists in the unnamed inode, so it is copied into a
    /// `.name.XXXXXX` temp beside the destination and committed by the same
    /// confined rename every non-Linux run uses. That reuses
    /// [`new_confined`](Self::new_confined) and [`commit`](Self::commit)
    /// wholesale, so the degraded path cannot drift from the primary one.
    #[cfg(target_os = "linux")]
    fn commit_anonymous_via_named_temp(&self, file: &fs::File) -> Result<(), LocalCopyError> {
        use std::io::{Seek, SeekFrom, Write};

        let (guard, mut temp) = Self::new_confined(
            &self.final_path,
            false,
            None,
            None,
            self.dest_root.as_deref(),
        )?;
        let staging = guard.staging_path().to_path_buf();
        let mut staged = file;
        let mut copy = || -> io::Result<()> {
            staged.seek(SeekFrom::Start(0))?;
            io::copy(&mut staged, &mut temp)?;
            temp.flush()
        };
        copy().map_err(|error| LocalCopyError::io("copy file", staging, error))?;
        drop(temp);
        guard.commit().map(|_| ())
    }

    /// Returns the final destination path.
    ///
    /// This is the path where the file will be located after calling [`commit`](Self::commit).
    #[must_use]
    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    /// Returns `true` if this guard uses the anonymous `O_TMPFILE` strategy.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        matches!(self.strategy, GuardStrategy::Anonymous { .. })
    }

    /// Returns `true` if this guard uses the anonymous `O_TMPFILE` strategy.
    #[cfg(not(target_os = "linux"))]
    #[must_use]
    pub fn is_anonymous(&self) -> bool {
        false
    }

    /// Discards the temporary file without committing.
    ///
    /// In normal mode, this removes the temporary file. In partial mode, the file
    /// is preserved to allow for transfer resumption with an ancient mtime so
    /// that `--update` will not skip it on retry. In anonymous mode, the kernel
    /// reclaims the inode automatically on drop.
    ///
    /// This method consumes the guard, preventing accidental use after discard.
    ///
    /// This is upstream's completed-but-failed transfer (`recv_ok == 0`,
    /// `receiver.c:1318-1333`), which keeps the partial whatever it holds. An
    /// interrupted or erroring transfer uses [`abort`](Self::abort) instead.
    pub fn discard(mut self) {
        self.finalize_partial_on_failure(true);
        self.committed = true;
    }

    /// Abandons an interrupted or erroring transfer.
    ///
    /// The temp is promoted onto its partial destination only when literal
    /// data reached it (`note_literal`); otherwise it is
    /// unlinked and an existing destination is left intact. [`Drop`] applies
    /// the same rule.
    ///
    /// upstream: `cleanup.c:159-184` gates the promotion on
    /// `cleanup_got_literal`; `cleanup.c:200-201` unlinks the temp otherwise.
    pub fn abort(mut self) {
        self.finalize_partial_on_failure(self.keep_on_abort);
        self.committed = true;
    }

    /// The abort-path registration this temp earns once literal data lands,
    /// or `None` when it has nothing to earn.
    pub(crate) fn pending_promotion(&self) -> Option<PartialPromotion> {
        if self.keep_on_abort {
            return None;
        }
        #[allow(irrefutable_let_patterns)]
        let GuardStrategy::NamedTempFile { temp_path, partial } = &self.strategy else {
            return None;
        };
        let dest = partial.partial_dest(&self.final_path)?;
        Some(PartialPromotion {
            temp: temp_path.clone(),
            dest: dest.to_path_buf(),
            tweak_mtime: partial.tweak_mtime(),
            refuse_move: partial.refuse_move(),
        })
    }

    /// Records that literal data was written, so an abort keeps the partial.
    ///
    /// upstream: `receiver.c:575` - `cleanup_got_literal = 1`.
    pub(crate) fn note_literal(&mut self) {
        self.keep_on_abort = true;
    }

    /// Finalises the staging temp on an unsuccessful transfer: moves it onto the
    /// partial destination for `--partial`/`--partial-dir` when `retain`, or
    /// unlinks it otherwise. Shared by [`discard`](Self::discard),
    /// [`abort`](Self::abort) and [`Drop`].
    fn finalize_partial_on_failure(&mut self, retain: bool) {
        #[allow(irrefutable_let_patterns)]
        if let GuardStrategy::NamedTempFile { temp_path, partial } = &self.strategy {
            let partial_dest = if retain {
                partial.partial_dest(&self.final_path)
            } else {
                None
            };
            crate::finalize_partial(
                temp_path,
                partial_dest,
                partial.tweak_mtime(),
                partial.refuse_move(),
            );
            CleanupManager::global().unregister_partial(temp_path);
        }
    }

    /// Returns the action description for error messages.
    const fn finalise_action(&self) -> &'static str {
        match &self.strategy {
            GuardStrategy::NamedTempFile { partial, .. } => match partial {
                PartialKind::Discard => "finalise temporary file",
                PartialKind::Keep | PartialKind::Dir { .. } | PartialKind::OneInplace { .. } => {
                    "finalise partial file"
                }
            },
            #[cfg(target_os = "linux")]
            GuardStrategy::Anonymous { .. } => "finalise anonymous temp file",
        }
    }
}

impl Drop for DestinationWriteGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // An uncommitted guard means the transfer failed or was interrupted:
        // preserve the partial (--partial/--partial-dir) or unlink the temp.
        // upstream: cleanup.c:159-202 moves the temp onto its partial
        // destination when keep_partial and cleanup_got_literal, otherwise
        // do_unlink_at() removes it.
        self.finalize_partial_on_failure(self.keep_on_abort);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    /// Creates a `--partial` guard over an existing destination holding `old`.
    fn partial_guard_over(dest: &Path, old: &[u8]) -> (DestinationWriteGuard, fs::File) {
        fs::write(dest, old).expect("write destination");
        DestinationWriteGuard::new(dest, true, None, None).expect("guard")
    }

    /// A cross-device commit copies through the confined walk the rename used,
    /// so a destination parent swapped for a symlink out of the root after
    /// the temp was staged is refused rather than followed.
    ///
    /// upstream: `util1.c:636-663` `robust_rename()` - the `EXDEV` arm's
    /// `copy_file()` resolves through the same confinement as the rename.
    #[cfg(unix)]
    #[test]
    fn cross_device_commit_refuses_a_parent_swapped_for_an_escaping_symlink() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path().join("root");
        let sub = root.join("sub");
        let outside = temp.path().join("outside");
        let staging = temp.path().join("staging");
        for dir in [&sub, &outside, &staging] {
            fs::create_dir_all(dir).expect("mkdir");
        }
        let dest = sub.join("file.txt");
        let (guard, mut file) =
            DestinationWriteGuard::new_confined(&dest, false, None, Some(&staging), Some(&root))
                .expect("guard");
        file.write_all(b"payload").expect("write");
        drop(file);
        fs::remove_dir(&sub).expect("rmdir sub");
        std::os::unix::fs::symlink(&outside, &sub).expect("swap sub");

        let _exdev = ForceExdev::new();
        assert!(
            guard.commit().is_err(),
            "the escaping commit must be refused"
        );
        assert!(
            !outside.join("file.txt").exists(),
            "the payload must not be copied outside the root"
        );
    }

    // upstream: cleanup.c:159 - no `cleanup_got_literal`, no promotion; the
    // temp is unlinked (cleanup.c:200-201) and the destination survives.
    #[test]
    fn abort_without_literal_unlinks_temp_and_keeps_destination() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (guard, file) = partial_guard_over(&dest, b"intact");
        let staging = guard.staging_path().to_path_buf();
        drop(file);

        guard.abort();

        assert_eq!(fs::read(&dest).expect("read"), b"intact");
        assert!(!staging.exists(), "the literal-less temp must be unlinked");
    }

    #[test]
    fn drop_without_literal_keeps_destination() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (guard, file) = partial_guard_over(&dest, b"intact");
        drop(file);

        drop(guard);

        assert_eq!(fs::read(&dest).expect("read"), b"intact");
    }

    #[test]
    fn abort_after_literal_promotes_partial_onto_destination() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (mut guard, mut file) = partial_guard_over(&dest, b"intact");
        file.write_all(b"partial").expect("write");
        drop(file);
        guard.note_literal();

        guard.abort();

        assert_eq!(fs::read(&dest).expect("read"), b"partial");
    }

    // upstream: receiver.c:1318-1333 - a completed-but-failed transfer keeps
    // its partial whether or not literal data arrived.
    #[test]
    fn discard_keeps_partial_regardless_of_literal() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (guard, mut file) = partial_guard_over(&dest, b"intact");
        file.write_all(b"partial").expect("write");
        drop(file);

        guard.discard();

        assert_eq!(fs::read(&dest).expect("read"), b"partial");
    }

    // upstream: cleanup.c:201-202 - the abort path (a second signal, which
    // cannot wait for the copy thread) unlinks the in-flight temp of a plain
    // transfer too, not only a --partial one.
    #[test]
    fn abort_path_unlinks_a_plain_temp() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        file.write_all(b"in flight").expect("write");
        drop(file);
        let staging = guard.staging_path().to_path_buf();
        assert!(
            staging.exists(),
            "the plain temp is a named directory entry"
        );

        CleanupManager::global().finalize_partials();

        assert!(
            !staging.exists(),
            "the abort path must unlink the plain temp"
        );
        assert!(!dest.exists(), "and must not create the destination");
        drop(guard);
    }

    // The abort path that cannot wait for the copy thread (a second signal)
    // must reach the same decision: it unlinks a literal-less temp and only
    // promotes one the latch saw literal data reach.
    #[test]
    fn abort_path_unlinks_a_literal_less_temp() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (guard, file) = partial_guard_over(&dest, b"intact");
        let staging = guard.staging_path().to_path_buf();
        let mut latch = LiteralLatch::default();
        latch.arm(guard.pending_promotion());
        drop(file);

        CleanupManager::global().finalize_partials();

        assert_eq!(fs::read(&dest).expect("read"), b"intact");
        assert!(!staging.exists(), "the abort path must unlink the temp");
        assert!(!latch.take());
    }

    #[test]
    fn literal_latch_promotes_on_the_abort_path() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("file.txt");
        let (guard, mut file) = partial_guard_over(&dest, b"intact");
        let mut latch = LiteralLatch::default();
        latch.arm(guard.pending_promotion());
        latch.note();
        file.write_all(b"partial").expect("write");
        drop(file);

        CleanupManager::global().finalize_partials();

        assert_eq!(fs::read(&dest).expect("read"), b"partial");
        assert!(latch.take());
    }

    // upstream: cleanup.c:183-184, rsync.c:919-925 - the abort path refuses a
    // `..` partial dir as the copy itself does, so the unrelated file that
    // stands there is not replaced.
    #[test]
    fn literal_latch_keeps_the_refusal_of_a_climbing_partial_dir() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("dst").join("f");
        let unrelated = temp.path().join("out").join("f");
        for file in [&dest, &unrelated] {
            fs::create_dir(file.parent().expect("parent")).expect("mkdir");
        }
        fs::write(&unrelated, b"unrelated").expect("write");
        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, true, Some(Path::new("../out")), None)
                .expect("guard");
        let staging = guard.staging_path().to_path_buf();
        let mut latch = LiteralLatch::default();
        latch.arm(guard.pending_promotion());
        latch.note();
        file.write_all(b"partial").expect("write");
        drop(file);

        CleanupManager::global().finalize_partials();

        assert_eq!(fs::read(&unrelated).expect("read"), b"unrelated");
        assert!(!staging.exists(), "the refused temp is unlinked");
    }

    #[test]
    fn remove_existing_destination_removes_file() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("test.txt");
        fs::write(&path, b"content").expect("write file");

        let result = remove_existing_destination(&path);
        assert!(result.is_ok());
        assert!(!path.exists());
    }

    #[test]
    fn remove_existing_destination_succeeds_when_not_found() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("nonexistent.txt");

        let result = remove_existing_destination(&path);
        assert!(result.is_ok());
    }

    #[test]
    fn remove_incomplete_destination_removes_file() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("incomplete.txt");
        fs::write(&path, b"partial content").expect("write file");

        remove_incomplete_destination(&path);
        assert!(!path.exists());
    }

    #[test]
    fn remove_incomplete_destination_does_not_panic_when_not_found() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("nonexistent.txt");

        // Should not panic
        remove_incomplete_destination(&path);
    }

    #[test]
    fn destination_write_guard_new_creates_temp_file() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, false, None, None).expect("guard");

        // Temp file should exist and be writable
        file.write_all(b"test content").expect("write");

        // Verify staging path is different from final path
        assert_ne!(guard.staging_path(), guard.final_path());
        assert!(guard.staging_path().exists());

        guard.discard();
    }

    #[test]
    fn destination_write_guard_commit_renames_to_final_path() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        file.write_all(b"content").expect("write");
        drop(file);

        let staging = guard.staging_path().to_path_buf();
        guard.commit().expect("commit");

        // Final path should exist
        assert!(dest.exists());
        // Staging path should be gone
        assert!(!staging.exists());

        // Verify content
        let content = fs::read_to_string(&dest).expect("read");
        assert_eq!(content, "content");
    }

    #[test]
    fn destination_write_guard_discard_removes_temp_file() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, _file) = DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        let staging = guard.staging_path().to_path_buf();

        guard.discard();

        // Staging path should be removed
        assert!(!staging.exists());
        // Final path should not exist
        assert!(!dest.exists());
    }

    #[test]
    fn destination_write_guard_drop_removes_temp_file_if_not_committed() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let staging;
        {
            let (guard, _file) =
                DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
            staging = guard.staging_path().to_path_buf();
            // Guard is dropped here without commit
        }

        // Staging path should be removed by Drop
        assert!(!staging.exists());
    }

    #[test]
    fn destination_write_guard_partial_mode_creates_partial_file() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, mut file) = DestinationWriteGuard::new(&dest, true, None, None).expect("guard");

        file.write_all(b"partial content").expect("write");

        // Staging path should end with appropriate suffix for partial
        let staging = guard.staging_path().to_path_buf();
        assert!(staging.to_string_lossy().contains("final.txt"));

        guard.discard();
    }

    #[test]
    fn destination_write_guard_partial_preserves_on_discard() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, mut file) = DestinationWriteGuard::new(&dest, true, None, None).expect("guard");
        file.write_all(b"partial content").expect("write");
        drop(file);

        let staging = guard.staging_path().to_path_buf();
        guard.discard();

        // upstream: --partial moves the interrupted temp onto the destination
        // file itself. The staging temp is consumed by the move; the partial
        // now lives at `dest`.
        assert!(!staging.exists(), "staging temp is renamed onto the dest");
        assert!(
            dest.exists(),
            "partial data is preserved at the destination"
        );
        assert_eq!(fs::read(&dest).expect("read"), b"partial content");
    }

    #[test]
    fn destination_write_guard_partial_temp_uses_upstream_naming() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("f3");

        let (guard, _file) = DestinationWriteGuard::new(&dest, true, None, None).expect("guard");
        let name = guard
            .staging_path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        // upstream get_tmpname(): `.f3.XXXXXX` with a six-character suffix.
        assert!(name.starts_with(".f3."), "got {name}");
        assert_eq!(name.len(), ".f3.".len() + 6, "six-char suffix: {name}");
        guard.discard();
    }

    #[test]
    fn destination_write_guard_partial_dir_moves_temp_into_dir_on_discard() {
        let temp = tempdir().expect("tempdir");
        let dest_dir = temp.path().join("d1");
        fs::create_dir(&dest_dir).expect("mkdir");
        let dest = dest_dir.join("f3");
        let partial_dir = std::path::Path::new(".rsync-partial");

        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, true, Some(partial_dir), None).expect("guard");
        // The in-progress temp lives beside the destination, not in the dir.
        let staging = guard.staging_path().to_path_buf();
        assert_eq!(staging.parent(), Some(dest_dir.as_path()));
        file.write_all(b"partialdata").expect("write");
        drop(file);
        guard.discard();

        // On interrupt the temp is moved into the (created) partial dir.
        let landed = dest_dir.join(".rsync-partial").join("f3");
        assert!(landed.exists(), "partial moved into --partial-dir");
        assert!(!staging.exists());
        assert!(
            !dest.exists(),
            "dest not written on interrupt for --partial-dir"
        );
    }

    #[test]
    fn destination_write_guard_final_path_returns_destination() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, _file) = DestinationWriteGuard::new(&dest, false, None, None).expect("guard");

        assert_eq!(guard.final_path(), dest.as_path());

        guard.discard();
    }

    #[test]
    fn destination_write_guard_commit_replaces_existing_file() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        // Create existing file
        fs::write(&dest, b"old content").expect("write existing");

        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        file.write_all(b"new content").expect("write");
        drop(file);

        guard.commit().expect("commit");

        // Should have new content
        let content = fs::read_to_string(&dest).expect("read");
        assert_eq!(content, "new content");
    }

    #[test]
    fn destination_write_guard_staging_path_is_accessible() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, _file) = DestinationWriteGuard::new(&dest, false, None, None).expect("guard");

        // Staging path should be a valid path we can access
        let staging = guard.staging_path();
        assert!(staging.exists());
        assert!(staging.is_file());

        guard.discard();
    }

    /// One source of truth: the engine local-copy commit must share
    /// the transfer disk-commit's EXDEV fallback. A cross-device rename (a
    /// `--temp-dir` on a different mount) reports `EXDEV` on Unix and
    /// `ERROR_NOT_SAME_DEVICE` (17) on Windows; both must fall back to
    /// copy+remove (upstream `util1.c:robust_rename()`) and report the commit as
    /// cross-device so the caller invalidates its temp-inode fd. `ForceExdev`
    /// injects the boundary without a real second filesystem, so this runs on
    /// the Windows engine CI job too (where errno 17 is what std would surface).
    #[test]
    fn commit_falls_back_to_copy_remove_on_cross_device_rename() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");
        // Pre-existing destination with restrictive perms exercises the
        // remove-before-copy that upstream's unlink_and_reopen performs.
        fs::write(&dest, b"old content").expect("seed dest");

        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        file.write_all(b"cross device payload").expect("write");
        drop(file);
        let staging = guard.staging_path().to_path_buf();

        let cross = {
            let _force = ForceExdev::new();
            guard
                .commit()
                .expect("commit must succeed via copy+remove fallback")
        };

        assert!(
            cross,
            "a cross-device commit must report cross_device=true so the caller \
             invalidates the temp-inode fd"
        );
        assert!(dest.exists(), "destination must exist after the fallback");
        assert!(
            !staging.exists(),
            "the temp file must be removed after copy"
        );
        assert_eq!(
            fs::read(&dest).expect("read dest"),
            b"cross device payload",
            "the fallback must land the exact staged content"
        );
    }

    /// The copy across volumes fails after the old file was removed, because
    /// the temporary file cannot be read. No unfinished file may stay at the
    /// final name. Without `--partial` the temporary file goes too, and the data
    /// is still in the source.
    ///
    /// With `--partial` the data is moved to the final name, which across
    /// volumes is one more copy. That is ours: upstream unlinks the temporary
    /// file there as well.
    ///
    /// upstream: receiver.c:1303-1304 clears `partialptr` for plain `--partial`,
    /// and rsync.c:923-925 `finish_transfer()` then unlinks the temporary file.
    #[cfg(windows)]
    #[test]
    fn a_failed_copy_across_volumes_leaves_no_unfinished_file() {
        for (partial, left) in [(false, None), (true, Some(b"new".to_vec()))] {
            let temp = tempdir().expect("tempdir");
            let [dest, stage] = ["dest", "stage"].map(|name| temp.path().join(name));
            for dir in [&dest, &stage] {
                fs::create_dir(dir).expect("create dir");
            }
            let path = dest.join("f");
            fs::write(&path, b"old").expect("old file");
            let (mut guard, mut out) =
                DestinationWriteGuard::new(&path, partial, None, Some(&stage)).expect("guard");
            out.write_all(b"new").expect("write");
            guard.note_literal();
            drop(out);
            // A lock keeps every other handle from reading, but not from
            // renaming or removing.
            let reader = fs::File::open(guard.staging_path()).expect("open temp");
            reader.lock().expect("lock");

            {
                let _force = ForceExdev::new();
                guard.commit().expect_err("the temp file cannot be read");
            }
            drop(reader);
            assert_eq!(fs::read(&path).ok(), left, "partial: {partial}");
            assert_eq!(
                fs::read_dir(&dest).expect("list").count(),
                left.iter().len()
            );
            assert_eq!(fs::read_dir(&stage).expect("list").count(), 0);
        }
    }

    /// CVE-2024-12747 residual: a junction swapped onto the destination parent
    /// between temp-create and commit must not redirect the committed file into
    /// an attacker-controlled tree. No destination was entered here, so
    /// `entry_fs::commit` refuses a parent that is a reparse point. Junctions are
    /// created without privilege, so this runs on unprivileged Windows CI; if
    /// even the junction fallback is unavailable the test skips.
    #[cfg(windows)]
    #[test]
    fn commit_refuses_reparse_point_destination_parent() {
        let root = tempdir().expect("tempdir");
        let real_dest = root.path().join("real_dest");
        let attacker = root.path().join("attacker");
        fs::create_dir(&real_dest).expect("real_dest");
        fs::create_dir(&attacker).expect("attacker");
        fs::write(attacker.join("keep.txt"), b"keep").expect("sentinel");

        let dest = real_dest.join("victim.bin");
        let (guard, mut file) =
            DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        file.write_all(b"loot").expect("write");
        drop(file);

        // Swap: move the real destination aside and plant a junction at its path
        // pointing at the attacker tree.
        let aside = root.path().join("real_dest.aside");
        fs::rename(&real_dest, &aside).expect("move aside");
        match fast_io::create_directory_symlink_or_junction(&attacker, &real_dest) {
            Ok(_) => {}
            Err(err) => {
                eprintln!("skipping: cannot create reparse point ({err})");
                return;
            }
        }

        let result = guard.commit();
        assert!(
            result.is_err(),
            "commit must refuse a reparse-point destination parent"
        );
        assert!(
            !attacker.join("victim.bin").exists(),
            "attacker tree must never receive the committed file"
        );
        assert!(
            attacker.join("keep.txt").exists(),
            "attacker sentinel must be untouched"
        );
    }

    /// A symlinked transfer root is followed when it is entered, and the
    /// directory found then receives the file, also for the copy across
    /// filesystems: neither another link at the name of the root nor a junction
    /// in the place of the moved directory changes that. A link at any other
    /// directory is refused, and so is a root that was not entered. With
    /// `--insecure-links` the entered directory receives the file as well.
    #[cfg(windows)]
    #[test]
    fn a_commit_goes_through_the_entered_root_only() {
        #[derive(PartialEq)]
        enum Swap {
            None,
            Link,
            Directory,
        }
        let mut failures = Vec::new();
        for (case, file, entered, insecure, swap, exdev, commits) in [
            ("entered", "f", true, false, Swap::None, false, true),
            ("not entered", "f", false, false, Swap::None, false, false),
            ("link below", "sub/f", true, false, Swap::None, false, false),
            (
                "directory swapped",
                "f",
                true,
                false,
                Swap::Directory,
                false,
                true,
            ),
            ("link swapped", "f", true, false, Swap::Link, false, true),
            ("copy", "f", true, false, Swap::None, true, true),
            (
                "copy, link swapped",
                "f",
                true,
                false,
                Swap::Link,
                true,
                true,
            ),
            ("insecure", "f", true, true, Swap::None, false, true),
            (
                "insecure, directory swapped",
                "f",
                true,
                true,
                Swap::Directory,
                false,
                true,
            ),
            (
                "insecure, link swapped",
                "f",
                true,
                true,
                Swap::Link,
                false,
                true,
            ),
            (
                "insecure, copy, link swapped",
                "f",
                true,
                true,
                Swap::Link,
                true,
                true,
            ),
        ] {
            let temp = tempdir().expect("tempdir");
            let [real, link, other, stage] =
                ["real", "dest", "other", "stage"].map(|name| temp.path().join(name));
            for dir in [&real, &other, &stage] {
                fs::create_dir(dir).expect("create dir");
            }
            fs::write(other.join("f"), b"outside").expect("outside file");
            let plant = |target: &Path, at: &Path| {
                fast_io::create_directory_symlink_or_junction(target, at).expect("plant a link");
            };
            plant(&real, &link);
            plant(&other, &real.join("sub"));

            // A temp file elsewhere is found whatever the root leads to, so only
            // the path of the final name decides.
            let (guard, mut out) =
                DestinationWriteGuard::new(&link.join(file), false, None, Some(&stage))
                    .expect("guard");
            fast_io::confinement::install_local_session(
                fast_io::confinement::LocalInsecureLinks::from_local_flag(insecure),
                None,
            );
            if entered {
                fast_io::confinement::set_entered_destination(&link).expect("enter");
            }
            out.write_all(b"new").expect("write");
            drop(out);
            let aside = temp.path().join("aside");
            let root = if swap == Swap::Directory {
                &aside
            } else {
                &real
            };
            match swap {
                Swap::None => {}
                Swap::Link => {
                    fs::rename(&link, &aside).expect("move the link aside");
                    plant(&other, &link);
                }
                Swap::Directory => {
                    fs::rename(&real, &aside).expect("move the directory aside");
                    plant(&other, &real);
                }
            }

            let result = {
                let _force = exdev.then(ForceExdev::new);
                guard.commit()
            };
            if result.is_ok() != commits {
                failures.push(format!("{case}: {result:?}"));
            }
            fast_io::confinement::clear_entered_destination();
            let landed = fs::read(root.join("f")).ok();
            if landed.as_deref() != commits.then_some(b"new".as_slice()) {
                failures.push(format!("{case}: the root holds {landed:?}"));
            }
            let outside = fs::read(other.join("f")).ok();
            if outside.as_deref() != Some(b"outside".as_slice()) {
                failures.push(format!("{case}: the outside file is {outside:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// `--delay-updates` with an absolute `--partial-dir` that is a link of the
    /// user: the file is staged behind it and then delivered.
    #[cfg(windows)]
    #[test]
    fn a_delayed_update_is_staged_behind_the_users_own_link() {
        let temp = tempdir().expect("tempdir");
        let [real, link, dest] = ["real", "partial", "dest"].map(|name| temp.path().join(name));
        fs::create_dir(&real).expect("real");
        fs::create_dir(&dest).expect("dest");
        fast_io::create_directory_symlink_or_junction(&real, &link).expect("link");
        fast_io::confinement::set_entered_destination(&dest).expect("enter");
        let (mut guard, mut out) =
            DestinationWriteGuard::new(&dest.join("f"), true, Some(&link), None).expect("guard");
        out.write_all(b"new").expect("write");
        drop(out);
        let staged = guard.stage_into_partial_dir().expect("stage");
        assert_eq!(staged, Some(link.join("f")));
        assert_eq!(fs::read(real.join("f")).expect("staged"), b"new");
        guard.commit().expect("commit");
        fast_io::confinement::clear_entered_destination();
        assert_eq!(fs::read(dest.join("f")).expect("delivered"), b"new");
        assert!(!real.join("f").exists());
    }

    #[test]
    fn is_anonymous_false_for_named_temp_file() {
        let temp = tempdir().expect("tempdir");
        let dest = temp.path().join("final.txt");

        let (guard, _file) = DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
        assert!(!guard.is_anonymous());
        guard.discard();
    }

    #[cfg(target_os = "linux")]
    mod anonymous {
        use super::*;

        fn o_tmpfile_supported(dir: &Path) -> bool {
            fast_io::o_tmpfile_available(dir)
        }

        #[test]
        fn new_anonymous_creates_guard() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            let (guard, _file) = DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            assert!(guard.is_anonymous());
            // Anonymous files have no visible staging path - staging_path returns final_path.
            assert_eq!(guard.staging_path(), guard.final_path());
            guard.discard();
        }

        #[test]
        fn anonymous_write_and_commit() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon_commit.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            let (guard, mut file) =
                DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            file.write_all(b"anonymous content").expect("write");
            drop(file);

            guard.commit().expect("commit");
            assert!(dest.exists());
            assert_eq!(
                fs::read_to_string(&dest).expect("read"),
                "anonymous content"
            );
        }

        #[test]
        fn anonymous_commit_replaces_existing() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon_replace.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            fs::write(&dest, b"old").expect("create existing");

            let (guard, mut file) =
                DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            file.write_all(b"new").expect("write");
            drop(file);

            guard.commit().expect("commit");
            assert_eq!(fs::read_to_string(&dest).expect("read"), "new");
        }

        /// A filesystem can accept `O_TMPFILE` and still refuse to publish the
        /// inode. The commit must degrade to a named temp, exactly as the open
        /// degrades when `O_TMPFILE` itself is unavailable, rather than abort
        /// the transfer and lose the payload.
        #[test]
        fn anonymous_commit_degrades_to_named_temp_when_publish_unsupported() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon_degrade.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            fs::write(&dest, b"stale").expect("create existing");

            let (guard, mut file) =
                DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            file.write_all(b"degraded payload").expect("write");
            drop(file);

            let _forced = ForceLinkErrno::new(fast_io::errno::EOPNOTSUPP);
            guard.commit().expect("commit degrades instead of failing");

            assert_eq!(
                fs::read_to_string(&dest).expect("read"),
                "degraded payload",
                "the staged payload must reach the destination"
            );
            let leftovers: Vec<_> = fs::read_dir(temp.path())
                .expect("read dir")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .filter(|name| name != "anon_degrade.txt")
                .collect();
            assert!(
                leftovers.is_empty(),
                "the degraded commit must leave no temp behind: {leftovers:?}"
            );
        }

        /// The degrade is keyed on "the platform cannot publish an anonymous
        /// inode", not on "the commit failed". A confinement refusal reports
        /// `ELOOP` and must stay fatal - falling back there would write the
        /// payload through the path the confined walk just refused.
        #[test]
        fn anonymous_commit_refusal_stays_fatal() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon_refused.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            let (guard, mut file) =
                DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            file.write_all(b"refused payload").expect("write");
            drop(file);

            let _forced = ForceLinkErrno::new(fast_io::errno::ELOOP);
            guard
                .commit()
                .expect_err("a refused commit must not degrade");
            assert!(!dest.exists(), "a refused commit must not create the file");
        }

        #[test]
        fn anonymous_discard_leaves_no_file() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon_discard.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            let (guard, mut file) =
                DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            file.write_all(b"discarded").expect("write");
            drop(file);
            guard.discard();

            assert!(!dest.exists());
            // Directory should be empty - no orphaned temp files.
            let count = fs::read_dir(temp.path()).expect("read_dir").count();
            assert_eq!(count, 0);
        }

        #[test]
        fn anonymous_drop_without_commit_leaves_no_file() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("anon_drop.txt");
            if !o_tmpfile_supported(temp.path()) {
                return;
            }

            {
                let (_guard, _file) =
                    DestinationWriteGuard::new_anonymous(&dest, None).expect("guard");
            }

            assert!(!dest.exists());
            let count = fs::read_dir(temp.path()).expect("read_dir").count();
            assert_eq!(count, 0);
        }
    }

    /// Tests for the io_uring RENAMEAT2 dispatch in `commit_named_temp_file`.
    ///
    /// These tests verify that the guard commits correctly regardless of
    /// whether io_uring handles the rename or the fallback `std::fs::rename`
    /// does. The dispatch is transparent to callers.
    mod io_uring_rename_dispatch {
        use super::*;

        #[test]
        fn commit_succeeds_via_io_uring_or_fallback() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("iouring_rename.txt");

            let (guard, mut file) =
                DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
            file.write_all(b"io_uring rename test").expect("write");
            drop(file);

            guard.commit().expect("commit must succeed");

            assert!(dest.exists());
            assert_eq!(
                fs::read_to_string(&dest).expect("read"),
                "io_uring rename test"
            );
        }

        #[test]
        fn commit_replaces_existing_via_io_uring_or_fallback() {
            let temp = tempdir().expect("tempdir");
            let dest = temp.path().join("iouring_replace.txt");

            fs::write(&dest, b"old content").expect("write existing");

            let (guard, mut file) =
                DestinationWriteGuard::new(&dest, false, None, None).expect("guard");
            file.write_all(b"new via io_uring or fallback")
                .expect("write");
            drop(file);

            guard.commit().expect("commit must succeed");

            assert_eq!(
                fs::read_to_string(&dest).expect("read"),
                "new via io_uring or fallback"
            );
        }

        #[test]
        fn try_rename_via_io_uring_returns_consistent_availability() {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("probe_src.txt");
            let dst1 = dir.path().join("probe_dst1.txt");
            let dst2 = dir.path().join("probe_dst2.txt");
            fs::write(&src, b"data").unwrap();

            let first = fast_io::try_rename_via_io_uring(&src, &dst1).is_some();
            // If first call consumed the file, recreate.
            if first {
                fs::write(&src, b"data").unwrap();
                let _ = fs::remove_file(&dst1);
            }
            let second = fast_io::try_rename_via_io_uring(&src, &dst2).is_some();
            assert_eq!(first, second, "availability must be consistent");
        }
    }
}
