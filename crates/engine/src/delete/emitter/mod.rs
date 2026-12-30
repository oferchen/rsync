//! Single-threaded emitter for the parallel-deterministic delete pipeline.
//!
//! Hosts `DeleteEmitter`, the drain task that consumes [`DeletePlan`]s
//! from a [`DeletePlanMap`] in the order dictated by [`DirTraversalCursor`]
//! (upstream depth-first traversal) and issues one filesystem operation
//! per planned entry through a [`DeleteFs`] trait.
//!
//! # Behaviour
//!
//! - Dispatch by entry kind follows upstream `delete.c:delete_item()`:
//!   `rmdir` for directories, with a recursive descent on `ENOTEMPTY` via
//!   a nested plan or a `remove_dir_all` fallback that mirrors
//!   `delete_dir_contents()`, and `unlink` for everything else.
//! - [`EmitterErrorPolicy`] mirrors upstream's continue-vs-abort
//!   behaviour: non-fatal errors set the `io_error` flag (upstream
//!   `IOERR_GENERAL`) and the drain keeps going; fatal classifications
//!   abort and surface an [`std::io::Error`] mapped to `RERR_PARTIAL` (23)
//!   / `RERR_VANISHED` (24).
//!
//! # Submodules
//!
//! - `fs` - [`DeleteFs`] trait plus the production [`RealDeleteFs`]
//!   and the [`RecordingDeleteFs`] test fake.
//! - `policy` - [`EmitterErrorPolicy`] and the exit-code constants
//!   [`EMITTER_PARTIAL_EXIT_CODE`] / [`EMITTER_VANISHED_EXIT_CODE`].
//! - `cohort` - [`CohortDeleteRecord`] surfaced to callers that wire
//!   a hardlink cohort snapshot.
//!
//! # Upstream reference
//!
//! - `target/interop/upstream-src/rsync-3.5.3/delete.c:151-265`
//!   (`delete_dir_contents`): recursive directory peel used when an
//!   `rmdir` would fail with `ENOTEMPTY`.
//! - `target/interop/upstream-src/rsync-3.5.3/delete.c:273-399`
//!   (`delete_item`): empties a directory through `delete_dir_contents`
//!   first, then `rmdir`s it; everything else goes through `del_unlink`
//!   (`robust_unlink` fallback). `ENOTEMPTY` on a directory yields
//!   `DR_NOT_EMPTY`, `ENOENT` counts as success, and any other error is
//!   logged as `FERROR_XFER` and reported via `DR_FAILURE`.
//! - `target/interop/upstream-src/rsync-3.5.3/generator.c:346-421`
//!   (`delete_in_dir`): reverse iteration over the sorted destination
//!   listing, one `delete_item` call per non-matched entry.
//! - `target/interop/upstream-src/rsync-3.5.1/errcode.h`: `RERR_PARTIAL`
//!   (23) and `RERR_VANISHED` (24).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(unix)]
use fast_io::DirSandbox;

use protocol::DeleteStats;

use super::cohort_index::CohortIndex;
use super::plan::HardlinkCohortId;
use super::{DeleteEntryKind, DeletePlan, DeletePlanMap, DirTraversalCursor};

mod cohort;
mod fs;
mod policy;

#[cfg(test)]
mod tests;

pub use cohort::CohortDeleteRecord;
pub use fs::{DeleteEvent, DeleteFs, RealDeleteFs, RecordingDeleteFs};
pub use policy::{EMITTER_PARTIAL_EXIT_CODE, EMITTER_VANISHED_EXIT_CODE, EmitterErrorPolicy};

use policy::{IOERR_GENERAL, IOERR_VANISHED_ONLY};
/// One entry the delete drain could not remove.
#[derive(Debug)]
pub struct DeleteFailure {
    /// The entry's path, built from the plan directory.
    pub path: PathBuf,
    /// The failed call was the `rmdir` of a directory, not an `unlink`.
    pub is_dir: bool,
    /// The error the removal returned.
    pub error: io::Error,
}

/// Single-threaded drain task that issues deletions for one transfer.
///
/// Owns a [`DeleteFs`] dispatcher, a counter [`DeleteStats`], the
/// published [`DeletePlanMap`], a [`DirTraversalCursor`], and an
/// [`EmitterErrorPolicy`]. All collaborators are taken by value so the
/// emitter is the unique writer of every observable side effect
/// (single-emitter invariant; section 2.3 of the design).
#[derive(Debug)]
pub struct DeleteEmitter<F: DeleteFs> {
    fs: F,
    stats: DeleteStats,
    plans: DeletePlanMap,
    cursor: DirTraversalCursor,
    policy: EmitterErrorPolicy,
    /// Read-only hardlink-cohort snapshot for the active INC_RECURSE
    /// segment. When `Some`, every successful delete dispatch records a
    /// cohort-tagged trace so callers can attach cohort information to
    /// itemize lines without re-statting. The dispatch itself is
    /// unchanged - matching upstream `delete.c:273-399`, every extras
    /// path is unlinked unconditionally and the kernel reconciles ref
    /// counts. The snapshot is wrapped in [`Arc`] so the same value can
    /// be shared with phase-1 workers.
    cohort_index: Option<Arc<CohortIndex>>,
    /// Sequence of cohort-tagged dispatches recorded during
    /// [`Self::emit_all`]. Each entry pairs the delete event with the
    /// cohort id (if the entry carried one) and the source-side ref
    /// count for that cohort at snapshot time. Populated only when the
    /// cohort index is attached; otherwise stays empty so the legacy
    /// code path pays no overhead.
    cohort_log: Vec<CohortDeleteRecord>,
    /// Accumulated non-fatal I/O error state. Bit 0 mirrors upstream's
    /// `IOERR_GENERAL`; the field is exposed via [`Self::io_error`] for
    /// callers that need to compute the final exit code.
    io_error: i32,
    /// Every entry the drain could not remove, for the caller to report.
    failures: Vec<DeleteFailure>,
    /// Every directory left in place because it still holds entries, for the
    /// caller to report.
    not_empty: Vec<PathBuf>,
    /// Directory pulled from `cursor` whose plan was not yet published.
    /// Held across `emit_all` calls so the drain can resume once the plan
    /// arrives. `None` while the cursor is fully drained or not yet
    /// blocked.
    pending: Option<PathBuf>,
    /// Optional [`DirSandbox`] anchor for sandbox-anchored dispatch. When
    /// `Some`, every entry is removed through the
    /// dirfd-bearing `*_at` trait methods so the parent walk cannot be
    /// redirected by a mid-syscall symlink swap. The dirfd for each
    /// plan directory is opened against [`DirSandbox::root_dirfd`] just
    /// before dispatch; on open failure the emitter falls back to the
    /// path-based methods so the drain stays compatible with callers that
    /// attach no sandbox.
    #[cfg(unix)]
    sandbox: Option<Arc<DirSandbox>>,
    /// Absolute root the attached [`DirSandbox`] was opened at.
    ///
    /// Plan directory keys are absolute in the production local-copy
    /// cleanup path (they equal the destination directory), but the
    /// sandbox `openat` walk needs a path relative to the sandbox root.
    /// When set, [`Self::open_plan_dirfd`] resolves each plan directory by
    /// stripping this prefix so an absolute key like `/dst/sub` opens as
    /// `sub` under the root. When `None` (the unit-test convention where
    /// plan keys are already relative to the sandbox root), the emitter
    /// falls back to [`plan_directory_to_relative`].
    #[cfg(unix)]
    sandbox_root: Option<PathBuf>,
}

impl<F: DeleteFs> DeleteEmitter<F> {
    /// Builds an emitter with the default [`EmitterErrorPolicy`].
    #[must_use]
    pub fn new(fs: F, plans: DeletePlanMap, cursor: DirTraversalCursor) -> Self {
        Self::with_policy(fs, plans, cursor, EmitterErrorPolicy::default())
    }

    /// Builds an emitter with a caller-supplied [`EmitterErrorPolicy`].
    #[must_use]
    pub fn with_policy(
        fs: F,
        plans: DeletePlanMap,
        cursor: DirTraversalCursor,
        policy: EmitterErrorPolicy,
    ) -> Self {
        Self {
            fs,
            stats: DeleteStats::new(),
            plans,
            cursor,
            policy,
            cohort_index: None,
            cohort_log: Vec::new(),
            io_error: 0,
            failures: Vec::new(),
            not_empty: Vec::new(),
            pending: None,
            #[cfg(unix)]
            sandbox: None,
            #[cfg(unix)]
            sandbox_root: None,
        }
    }

    /// Attaches a [`DirSandbox`] to this emitter so every subsequent
    /// dispatch routes through the dirfd-anchored trait methods.
    ///
    /// The dirfd for each plan directory is opened against
    /// [`DirSandbox::root_dirfd`] just before dispatch and dropped after
    /// the plan drains. On open failure (the plan directory was already
    /// removed by an earlier plan, for example) the dispatcher falls
    /// back to the path-based methods so callers that mix planned and
    /// recursive deletes still make forward progress.
    #[cfg(unix)]
    #[must_use]
    pub fn with_sandbox(mut self, sandbox: Arc<DirSandbox>) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// Attaches a [`DirSandbox`] together with the absolute `root` it was
    /// opened at.
    ///
    /// Identical to [`Self::with_sandbox`] except the emitter also records
    /// the sandbox root so `Self::open_plan_dirfd` can resolve absolute
    /// plan directory keys (the production local-copy cleanup path keys
    /// plans on the absolute destination directory) relative to that root
    /// before the `openat` walk. Callers with plan keys already relative
    /// to the root can keep using [`Self::with_sandbox`].
    #[cfg(unix)]
    #[must_use]
    pub fn with_sandbox_rooted(mut self, sandbox: Arc<DirSandbox>, root: PathBuf) -> Self {
        self.sandbox = Some(sandbox);
        self.sandbox_root = Some(root);
        self
    }

    /// Returns the attached [`DirSandbox`], if any. Used by tests that
    /// assert the emitter is consulting the sandbox carrier the caller
    /// handed it.
    #[cfg(unix)]
    #[must_use]
    pub fn sandbox(&self) -> Option<&Arc<DirSandbox>> {
        self.sandbox.as_ref()
    }

    /// Builds an emitter that consults a hardlink-cohort snapshot for
    /// every dispatch.
    ///
    /// Wiring a [`CohortIndex`] does not change which paths get
    /// unlinked - upstream `delete.c:273-399` always issues
    /// `do_unlink`, and the kernel reconciles ref counts. The snapshot
    /// powers the emitter's cohort log (see [`Self::cohort_records`]),
    /// which downstream itemize formatting consumes to tag deletions
    /// with their leader cohort.
    #[must_use]
    pub fn with_cohort_index(
        fs: F,
        plans: DeletePlanMap,
        cursor: DirTraversalCursor,
        policy: EmitterErrorPolicy,
        cohort_index: Arc<CohortIndex>,
    ) -> Self {
        let mut emitter = Self::with_policy(fs, plans, cursor, policy);
        emitter.cohort_index = Some(cohort_index);
        emitter
    }

    /// Returns the recorded cohort-aware dispatch log.
    ///
    /// Empty when no [`CohortIndex`] is attached or when no delete
    /// dispatch has run yet. The slice is in dispatch order, matching
    /// the syscall order the emitter issued.
    #[must_use]
    pub fn cohort_records(&self) -> &[CohortDeleteRecord] {
        &self.cohort_log
    }

    /// Borrows the attached [`CohortIndex`], if any. Useful for tests
    /// that want to assert the emitter is consulting the snapshot the
    /// caller handed it.
    #[must_use]
    pub fn cohort_index(&self) -> Option<&Arc<CohortIndex>> {
        self.cohort_index.as_ref()
    }

    /// Returns the running deletion statistics. The counter is mutated
    /// only inside [`Self::emit_all`].
    #[must_use]
    pub fn stats(&self) -> DeleteStats {
        self.stats
    }

    /// Borrows the underlying [`DeleteFs`] dispatcher. Useful for tests
    /// that hold a [`RecordingDeleteFs`] and want to inspect events
    /// without dropping the emitter.
    #[must_use]
    pub fn fs(&self) -> &F {
        &self.fs
    }

    /// Consumes the emitter and returns the underlying [`DeleteFs`]
    /// dispatcher. Used by callers that need to inspect the recorded
    /// event sequence after the drain returns, since the emitter holds
    /// the dispatcher by value.
    #[must_use]
    pub fn into_fs(self) -> F {
        self.fs
    }

    /// Returns the accumulated `io_error` bitmask. Non-zero means at
    /// least one non-fatal I/O failure occurred during the drain and the
    /// caller should report exit code [`EMITTER_PARTIAL_EXIT_CODE`].
    #[must_use]
    pub fn io_error(&self) -> i32 {
        self.io_error
    }

    /// Takes the entries the drain could not remove so far, in the order it
    /// met them.
    ///
    /// The emitter only collects them; the caller prints upstream's
    /// `delete_file: %s(%s) failed` line, since only it knows each entry's
    /// transfer-relative name (delete.c:373-375).
    pub fn take_failures(&mut self) -> Vec<DeleteFailure> {
        std::mem::take(&mut self.failures)
    }
    /// Takes the directories left in place so far because they still held
    /// entries, in the order the drain met them.
    ///
    /// The caller prints upstream's `cannot delete non-empty directory: %s`
    /// notice with the transfer-relative name (delete.c:260-262).
    pub fn take_not_empty(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.not_empty)
    }
    /// Maps the current `io_error` state to the upstream exit code the
    /// caller should surface when the drain completed without a fatal
    /// abort. Returns `0` on a clean run, `24` if every failure was a
    /// vanished-file race, and `23` for any other I/O error. Mirrors
    /// upstream `cleanup.c:229-238 _exit_cleanup()`, where `RERR_PARTIAL`
    /// overrides `RERR_VANISHED` when `IOERR_GENERAL` is also set.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        if self.io_error == 0 {
            0
        } else if self.io_error == IOERR_VANISHED_ONLY {
            EMITTER_VANISHED_EXIT_CODE
        } else {
            EMITTER_PARTIAL_EXIT_CODE
        }
    }

    /// Drains every ready directory in upstream traversal order, issuing
    /// one [`DeleteFs`] call per planned entry and incrementing the
    /// matching [`DeleteStats`] counter.
    ///
    /// Returns when the cursor exposes a directory whose plan has not
    /// been published yet (the parallel `compute_extras` worker is still
    /// running). The caller may invoke `emit_all` again once more plans
    /// have landed.
    ///
    /// # Errors
    ///
    /// Surfaces an [`io::Error`] only when
    /// [`EmitterErrorPolicy::continue_on_error`] is `false` and a per-entry
    /// failure occurs. Under the default policy every failure other than
    /// ENOENT and dir-ENOTEMPTY sets [`Self::io_error`] and the drain
    /// continues, matching upstream `delete.c:201-246` (`delete_dir_contents()`)
    /// and `delete.c:368-379` (`delete_item()`), which never abort the pass on
    /// a per-entry errno.
    pub fn emit_all(&mut self) -> io::Result<()> {
        loop {
            let dir = match self.pending.take() {
                Some(dir) => dir,
                None => match self.cursor.next_ready() {
                    Some(dir) => dir,
                    None => return Ok(()),
                },
            };
            let Some(plan) = self.plans.take(&dir) else {
                // Plan for this directory has not landed yet. Park the
                // dir so a later `emit_all` call resumes from this point.
                self.pending = Some(dir);
                return Ok(());
            };
            self.drain_plan(&plan)?;
        }
    }

    /// [`Self::emit_all`] that ends normally at a shutdown signal and returns
    /// whether one stopped it. What was removed and what failed until then
    /// stays in the emitter.
    ///
    /// upstream: `delete.c:374-375` - `delete_item()` has printed each failure
    /// by the time `rsync.c:896 sig_int()` ends the generator.
    ///
    /// # Errors
    ///
    /// As [`Self::emit_all`], without the shutdown error.
    pub(crate) fn emit_until_stopped(&mut self) -> io::Result<bool> {
        match self.emit_all() {
            Ok(()) => Ok(false),
            Err(err) if fast_io::signal::is_shutdown_error(&err) => Ok(true),
            Err(err) => Err(err),
        }
    }

    /// Walks one published plan, dispatching each entry under the
    /// configured [`EmitterErrorPolicy`]. Used by both the top-level
    /// drain and the ENOTEMPTY recursive fallback so a nested directory
    /// gets the same continue-on-error semantics as a top-level one,
    /// matching upstream `delete_dir_contents` (`delete.c:201-246`) which
    /// iterates the dirlist and keeps going after each per-entry
    /// failure.
    fn drain_plan(&mut self, plan: &DeletePlan) -> io::Result<()> {
        // Open the plan directory once via the sandbox so every
        // entry under it can dispatch through the `*_at` trait methods.
        // A failure to open the dirfd leaves `parent_fd` as `None` and
        // each entry transparently falls back to the path-based methods.
        #[cfg(unix)]
        let parent_handle = self.open_plan_dirfd(&plan.directory);
        for entry in &plan.extras {
            stop_on_shutdown()?;
            let full = plan.directory.join(&entry.name);
            #[cfg(unix)]
            let parent_fd = parent_handle.as_ref().map(std::os::fd::AsFd::as_fd);
            #[cfg(not(unix))]
            let parent_fd = None::<()>;
            self.run_entry(
                entry.kind,
                &full,
                &entry.name,
                parent_fd,
                entry.hardlink_cohort,
            )?;
        }
        Ok(())
    }

    /// Drains a directory's plan ahead of its `rmdir` and reports
    /// ENOTEMPTY when any entry below it could not be removed, so the
    /// caller skips the `rmdir` and prints the non-empty notice.
    ///
    /// upstream: delete.c:232-244 - a child `delete_item` that does not
    /// return `DR_SUCCESS` makes `delete_dir_contents` return
    /// `DR_NOT_EMPTY`; delete.c:300-303 - `delete_item` then jumps to
    /// `check_ret` without trying the `rmdir`.
    fn drain_contents(&mut self, plan: &DeletePlan) -> io::Result<()> {
        let residue = (self.failures.len(), self.not_empty.len());
        self.drain_plan(plan)?;
        if residue == (self.failures.len(), self.not_empty.len()) {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::DirectoryNotEmpty))
        }
    }

    /// Opens a dirfd for `plan_directory` against the attached
    /// [`DirSandbox`]'s root for dirfd-anchored dispatch.
    ///
    /// Returns `None` when no sandbox is attached, when the plan
    /// directory cannot be opened (already-removed parent during an
    /// in-flight recursive drain), or when the platform does not expose
    /// the `*at` syscall family.
    #[cfg(unix)]
    fn open_plan_dirfd(&self, plan_directory: &Path) -> Option<std::os::fd::OwnedFd> {
        let sandbox = self.sandbox.as_ref()?;
        // When the sandbox root is known and the plan directory is an
        // absolute key beneath it (the local-copy cleanup path), resolve
        // the plan directory relative to that root. `strip_prefix` on the
        // root's own key yields the empty path, which `open_dir_at`
        // re-opens as ".". Fall back to `plan_directory_to_relative` for
        // the unit-test convention where plan keys are already relative.
        let relative = self
            .sandbox_root
            .as_ref()
            .and_then(|root| plan_directory.strip_prefix(root).ok())
            .unwrap_or_else(|| plan_directory_to_relative(plan_directory));
        open_dir_at(sandbox.root_dirfd(), relative).ok()
    }

    /// Issues one [`DeleteFs`] call, updates stats on success, and
    /// applies the error policy on failure. Fatal failures abort by
    /// returning `Err`; non-fatal failures under the default policy
    /// record `io_error` and return `Ok(())` so the caller's loop
    /// continues.
    ///
    /// `parent_fd` carries the sandbox dirfd anchor for the
    /// containing plan directory. When `Some`, the dispatcher routes
    /// through the dirfd-anchored `*_at` trait methods; when `None`,
    /// the dispatcher uses the path-based fallback. `leaf` is the
    /// single-component leaf name (`entry.name`); `path` is the
    /// absolute reconstruction used by the path-based fallback and by
    /// the cohort log.
    fn run_entry(
        &mut self,
        kind: DeleteEntryKind,
        path: &Path,
        #[cfg(unix)] leaf: &std::ffi::OsStr,
        #[cfg(not(unix))] _leaf: &std::ffi::OsStr,
        #[cfg(unix)] parent_fd: Option<std::os::fd::BorrowedFd<'_>>,
        #[cfg(not(unix))] _parent_fd: Option<()>,
        cohort: Option<HardlinkCohortId>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        let outcome = self.dispatch(kind, path, parent_fd, leaf);
        #[cfg(not(unix))]
        let outcome = self.dispatch(kind, path);
        match outcome {
            Ok(()) => {
                Self::increment_stat(&mut self.stats, kind);
                self.record_cohort_dispatch(path, kind, cohort);
            }
            // A stopped removal is not a failed one: the entry stays because
            // the run ends, so nothing is counted or reported for it.
            Err(err) if fast_io::signal::is_shutdown_error(&err) => return Err(err),
            Err(err) => {
                if is_not_empty(&err) {
                    // The directory still holds entries after the recursive
                    // peel - filtered or perishable content the delete pass
                    // deliberately left in place - so the retried `rmdir`
                    // reports ENOTEMPTY. Upstream treats this as DR_NOT_EMPTY:
                    // it prints an FINFO notice once per such directory and
                    // neither records an I/O error nor counts the directory as
                    // deleted, so the exit code stays 0.
                    // upstream: delete.c:260-262 (delete_dir_contents) and
                    // delete.c:369-371 (delete_item) both
                    // `rprintf(FINFO, "cannot delete non-empty directory: %s\n", ...)`.
                    // The caller prints it, since only it knows the
                    // transfer-relative name upstream's `fbuf` carries.
                    self.not_empty.push(path.to_path_buf());
                    return Ok(());
                }
                // upstream: delete.c:201-246 `delete_dir_contents` and
                // delete.c:368-379 `delete_item` never abort the pass on a per-entry errno.
                // Every failure other than ENOENT (idempotent) and
                // dir-ENOTEMPTY (DR_NOT_EMPTY) is logged via FERROR_XFER,
                // sets `io_error |= IOERR_GENERAL`, and the pass keeps
                // deleting siblings. Record the non-fatal error and continue
                // under the default `continue_on_error` policy.
                self.record_nonfatal(&err);
                if !self.policy.continue_on_error {
                    return Err(err);
                }
                if err.kind() != io::ErrorKind::NotFound {
                    self.failures.push(DeleteFailure {
                        path: path.to_path_buf(),
                        is_dir: matches!(kind, DeleteEntryKind::Dir),
                        error: err,
                    });
                }
            }
        }
        Ok(())
    }

    /// Appends one [`CohortDeleteRecord`] to the cohort log when a
    /// [`CohortIndex`] is attached. The dispatch syscall itself has
    /// already succeeded; this is pure bookkeeping.
    fn record_cohort_dispatch(
        &mut self,
        path: &Path,
        kind: DeleteEntryKind,
        cohort: Option<HardlinkCohortId>,
    ) {
        let Some(index) = self.cohort_index.as_ref() else {
            return;
        };
        let surviving_source_refs = cohort.map_or(0, |c| index.surviving_refs_in_cohort(c));
        self.cohort_log.push(CohortDeleteRecord {
            path: path.to_path_buf(),
            kind,
            cohort,
            surviving_source_refs,
        });
    }

    /// Dispatches one planned entry. Directories route through
    /// [`Self::dispatch_dir`], which empties them via a nested plan or
    /// [`DeleteFs::remove_dir_all`] before removing them.
    ///
    /// On Unix, `parent_fd` and `leaf` together carry the
    /// sandbox anchor: when `parent_fd` is `Some`, the dispatcher
    /// routes through the dirfd-anchored `*_at` trait methods,
    /// otherwise it uses the path-based fallback.
    #[cfg(unix)]
    fn dispatch(
        &mut self,
        kind: DeleteEntryKind,
        path: &Path,
        parent_fd: Option<std::os::fd::BorrowedFd<'_>>,
        leaf: &std::ffi::OsStr,
    ) -> io::Result<()> {
        match (kind, parent_fd) {
            (DeleteEntryKind::File, Some(fd)) => self.fs.unlink_file_at(fd, leaf),
            (DeleteEntryKind::Symlink, Some(fd)) => self.fs.unlink_symlink_at(fd, leaf),
            (DeleteEntryKind::Device, Some(fd)) => self.fs.unlink_device_at(fd, leaf),
            (DeleteEntryKind::Special, Some(fd)) => self.fs.unlink_special_at(fd, leaf),
            (DeleteEntryKind::Dir, _) => self.dispatch_dir(path, parent_fd, leaf),
            (DeleteEntryKind::File, None) => self.fs.unlink_file(path),
            (DeleteEntryKind::Symlink, None) => self.fs.unlink_symlink(path),
            (DeleteEntryKind::Device, None) => self.fs.unlink_device(path),
            (DeleteEntryKind::Special, None) => self.fs.unlink_special(path),
        }
    }

    #[cfg(not(unix))]
    fn dispatch(&mut self, kind: DeleteEntryKind, path: &Path) -> io::Result<()> {
        match kind {
            DeleteEntryKind::File => self.fs.unlink_file(path),
            DeleteEntryKind::Dir => self.dispatch_dir(path),
            DeleteEntryKind::Symlink => self.fs.unlink_symlink(path),
            DeleteEntryKind::Device => self.fs.unlink_device(path),
            DeleteEntryKind::Special => self.fs.unlink_special(path),
        }
    }

    /// Handles a directory entry. Empties the directory first, then
    /// removes it, mirroring upstream `delete_item`, which always runs
    /// `delete_dir_contents` before its `rmdir` (`delete.c:294-321`).
    /// The directory's published plan is drained through the shared
    /// [`Self::drain_plan`] loop and followed by the `rmdir`; without a
    /// plan the recursive [`DeleteFs::remove_dir_all`] peel does both
    /// (upstream `delete.c:151-265 delete_dir_contents`). A directory the
    /// peel leaves populated surfaces as ENOTEMPTY, which `run_entry`
    /// reports as upstream's "cannot delete non-empty directory" notice.
    #[cfg(unix)]
    fn dispatch_dir(
        &mut self,
        path: &Path,
        parent_fd: Option<std::os::fd::BorrowedFd<'_>>,
        leaf: &std::ffi::OsStr,
    ) -> io::Result<()> {
        if let Some(plan) = self.plans.take(path) {
            self.drain_contents(&plan)?;
            stop_on_shutdown()?;
            return match parent_fd {
                Some(fd) => self.fs.rmdir_at(fd, leaf),
                None => self.fs.rmdir(path),
            };
        }
        match parent_fd {
            Some(fd) => {
                // Sandbox-anchored recursive peel. The descent steps over
                // per-child errors (upstream `delete_dir_contents`), so it
                // reports the outcome instead of aborting: `had_errors`
                // means a genuine child unlink/rmdir failure was logged and
                // skipped, which upstream reflects as
                // `io_error |= IOERR_GENERAL` (exit 23). A residual
                // `not_empty` alone stays benign - it is re-surfaced as
                // ENOTEMPTY so `run_entry` prints the "cannot delete
                // non-empty directory" notice.
                let residue = self.fs.remove_dir_all_at(fd, leaf)?;
                if residue.had_errors && !self.policy.ignore_errors {
                    self.io_error |= IOERR_GENERAL;
                }
                let base = path.parent().unwrap_or(Path::new(""));
                self.failures
                    .extend(residue.failures.into_iter().map(|failure| DeleteFailure {
                        path: base.join(failure.path),
                        is_dir: failure.is_dir,
                        error: failure.error,
                    }));
                if residue.not_empty {
                    Err(io::Error::from(io::ErrorKind::DirectoryNotEmpty))
                } else {
                    Ok(())
                }
            }
            None => self.fs.remove_dir_all(path),
        }
    }

    #[cfg(not(unix))]
    fn dispatch_dir(&mut self, path: &Path) -> io::Result<()> {
        if let Some(plan) = self.plans.take(path) {
            self.drain_contents(&plan)?;
            stop_on_shutdown()?;
            return self.fs.rmdir(path);
        }
        self.fs.remove_dir_all(path)
    }

    /// Records a non-fatal failure into `io_error`, honouring
    /// [`EmitterErrorPolicy::ignore_errors`]. Errors with
    /// [`io::ErrorKind::NotFound`] still flip the dedicated vanished bit
    /// so the caller can report exit code 24 when nothing else went
    /// wrong.
    fn record_nonfatal(&mut self, err: &io::Error) {
        if self.policy.ignore_errors {
            return;
        }
        if err.kind() == io::ErrorKind::NotFound {
            self.io_error |= IOERR_VANISHED_ONLY;
        } else {
            self.io_error |= IOERR_GENERAL;
        }
    }

    fn increment_stat(stats: &mut DeleteStats, kind: DeleteEntryKind) {
        match kind {
            DeleteEntryKind::File => stats.files = stats.files.saturating_add(1),
            DeleteEntryKind::Dir => stats.dirs = stats.dirs.saturating_add(1),
            DeleteEntryKind::Symlink => stats.symlinks = stats.symlinks.saturating_add(1),
            DeleteEntryKind::Device => stats.devices = stats.devices.saturating_add(1),
            DeleteEntryKind::Special => stats.specials = stats.specials.saturating_add(1),
        }
    }
}

/// Ends the pass before its next change once a shutdown signal has arrived.
///
/// upstream: `rsync.c:896 sig_int()` ends the generator between two
/// `delete_item()` calls.
pub(crate) fn stop_on_shutdown() -> io::Result<()> {
    if fast_io::signal::shutdown_requested() {
        return Err(fast_io::signal::shutdown_error());
    }
    Ok(())
}

/// `true` if the error reports the directory is not empty. Handles both
/// the stable [`io::ErrorKind::DirectoryNotEmpty`] and the raw
/// `ENOTEMPTY` errno path for older platforms.
fn is_not_empty(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::DirectoryNotEmpty {
        return true;
    }
    // ENOTEMPTY is 39 on Linux, 66 on BSD/macOS. Keep the check raw so
    // it works on any platform without a libc dep.
    matches!(err.raw_os_error(), Some(39 | 66))
}

/// Strips any leading path separators from `plan_directory` so it can be
/// passed to a sandbox-anchored `openat(2)`.
///
/// Plan directories are constructed as destination-relative paths in the
/// receiver, but emitter unit tests build them as plain `PathBuf`s that
/// may or may not include a leading separator. The sandbox `openat`
/// helpers require a relative path; an absolute leaf bypasses the
/// dirfd anchor and would defeat the security posture.
#[cfg(unix)]
pub(crate) fn plan_directory_to_relative(plan_directory: &Path) -> &Path {
    use std::path::Component;
    let mut components = plan_directory.components();
    loop {
        let mut peek = components.clone();
        match peek.next() {
            Some(Component::Prefix(_) | Component::RootDir | Component::CurDir) => {
                components.next();
            }
            _ => break,
        }
    }
    let original = components.as_path();
    if original.as_os_str().is_empty() {
        Path::new(".")
    } else {
        original
    }
}

/// Open `relative` as a directory off `parent_fd` using
/// [`fast_io::openat`] with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`.
///
/// Multi-component `relative` paths walk component-by-component so each
/// step refuses to follow a terminal symlink, matching the recursive
/// peel's descent policy. An empty or `.` relative re-opens
/// `parent_fd` itself via `openat(parent_fd, ".", O_DIRECTORY)` so the
/// caller always receives an `OwnedFd` it can borrow uniformly.
#[cfg(unix)]
pub(crate) fn open_dir_at(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    relative: &Path,
) -> io::Result<std::os::fd::OwnedFd> {
    use std::ffi::OsStr;
    use std::os::fd::{AsFd, OwnedFd};
    use std::path::Component;

    let flags = fast_io::open_flags::O_DIRECTORY
        | fast_io::open_flags::O_NOFOLLOW
        | fast_io::open_flags::O_RDONLY
        | fast_io::open_flags::O_CLOEXEC;

    let mut current: Option<OwnedFd> = None;
    let mut walked = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                walked = true;
                let anchor = current.as_ref().map_or(parent_fd, |fd| fd.as_fd());
                let file = fast_io::openat(anchor, name, flags, 0)?;
                current = Some(file.into());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::from_raw_os_error(fast_io::errno::EINVAL));
            }
        }
    }

    if !walked {
        // No real descent: re-open `parent_fd` as "." so the caller's
        // borrow signature is uniform whether or not descent happened.
        let dot = OsStr::new(".");
        let file = fast_io::openat(parent_fd, dot, flags, 0)?;
        return Ok(file.into());
    }

    Ok(current.expect("walked descent always produces a dirfd"))
}
