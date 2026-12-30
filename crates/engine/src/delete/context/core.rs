//! [`DeleteContext`] - per-transfer wiring that ties the flist segment
//! consumer to the parallel-deterministic-delete pipeline and drives the
//! `DeleteEmitter` for every `--delete-*` timing mode.
//!
//! See the parent module documentation for the wiring tables and
//! channel-based cursor handoff design.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, unbounded};
use protocol::flist::FileEntry;

#[cfg(not(feature = "parallel-delete-consumer"))]
use super::super::emitter::DeleteEmitter;
use super::super::emitter::{DeleteFs, EmitterErrorPolicy};
use super::super::error::DeleteError;
use super::super::extras::compute_extras;
use super::super::plan::DeletePlan;
use super::super::plan_map::DeletePlanMap;
use super::super::traversal::DirTraversalCursor;
use super::outcome::DrainOutcome;
use super::timing::EmitterTiming;

/// DML-4: extras count below which the parallel-delete drain skips the
/// pipeline and runs the sequential [`DeleteEmitter`](super::super::emitter::DeleteEmitter)
/// directly.
///
/// Standing up the parallel consumer (`CohortBatcher` + `ReorderBuffer` +
/// a Condvar-driven consumer thread + a rayon dispatch) is a fixed cost
/// that dominates when only a few entries are being unlinked. Upstream has
/// no such pipeline: `generator.c::delete_in_dir` deletes inline, one
/// `delete_item` call per non-matched entry, per directory - which is
/// optimal at small scale. The fast path restores that inline behaviour
/// below this threshold while keeping the delete events byte-identical to
/// the parallel path (both dispatch through the same sequential emitter).
#[cfg(feature = "parallel-delete-consumer")]
pub(super) const SMALL_DIR_FAST_PATH_THRESHOLD: usize = 64;

/// Returns `true` when the drain should take the DML-4 sequential fast
/// path instead of the parallel consumer.
///
/// The pipeline only pays off when there is real work to spread across
/// more than one worker: a total extras count at or above
/// [`SMALL_DIR_FAST_PATH_THRESHOLD`] and at least two rayon threads to
/// dispatch onto. Either condition failing routes to the sequential
/// emitter. Kept as a pure function of the two inputs so the routing
/// boundary is unit-testable without spinning up a real transfer.
#[cfg(feature = "parallel-delete-consumer")]
pub(super) fn should_use_fast_path(total_extras: usize, rayon_threads: usize) -> bool {
    total_extras < SMALL_DIR_FAST_PATH_THRESHOLD || rayon_threads < 2
}

/// One cursor observation enqueued by a worker thread for the emitter to
/// fold into its [`DirTraversalCursor`] at drain time.
///
/// Carrying owned `PathBuf` and `Vec<FileEntry>` lets the producer return
/// immediately without holding any lock on the cursor itself; the consumer
/// builds the cursor lazily in `DeleteContext::into_emitter`.
#[derive(Debug)]
pub(super) struct CursorObservation {
    pub(super) dir: PathBuf,
    pub(super) children: Vec<FileEntry>,
}

/// Per-transfer context bundling the shared phase-1 state with the
/// emitter configuration that drives the phase-2 drain.
///
/// One [`DeleteContext`] is created per transfer. The receiver wraps the
/// context in [`Arc`] and threads the observation API to its segment
/// hook. The same context is consumed by the drain (`emit_one` /
/// `emit_all`) once phase 1 completes, at which point the [`DeleteFs`]
/// dispatcher is handed in.
///
/// # Channel-based cursor handoff
///
/// Cursor observations from workers are queued through an
/// [`crossbeam_channel::unbounded`] producer-consumer channel rather than
/// shared via `Arc<Mutex<DirTraversalCursor>>`. Workers send owned
/// observations; the drain (`into_emitter`) drops its sender, drains the
/// receiver until it returns `None`, and builds the owned cursor in one
/// place. This eliminates the `Arc::try_unwrap` on the cursor handle and
/// makes shutdown deterministic when workers drop normally or panic mid-
/// send.
#[derive(Debug)]
pub struct DeleteContext {
    /// Shared concurrent map of per-directory plans. Populated by the
    /// receiver hook or by inline `compute_extras` calls in the
    /// local-copy executor; drained by the emitter.
    pub plans: Arc<DeletePlanMap>,
    /// Destination root the receiver writes into. Per-segment relative
    /// directory paths are resolved relative to this when computing
    /// extras inside [`Self::observe_segment_for_delete`].
    pub dest_root: PathBuf,
    /// Master switch. When `false`, [`Self::observe_segment_for_delete`]
    /// is a no-op so callers can wire the context unconditionally and
    /// let it stay dormant when the transfer is not in a delete mode.
    pub enabled: bool,
    /// Selected `--delete-*` timing mode.
    pub timing: EmitterTiming,
    /// Whether `--delete-excluded` is layered on top of the timing mode.
    /// When `true`, filter-excluded names are appended to the
    /// segment-extras set before [`compute_extras`] runs (see section 5
    /// of the design).
    pub delete_excluded: bool,
    /// Policy used to instantiate the `DeleteEmitter` when the drain
    /// runs.
    pub policy: EmitterErrorPolicy,
    /// Names of entries the segment knows about for the current directory
    /// being planned. Reset each time [`Self::begin_directory`] is
    /// called.
    pub(super) segment_entries: Mutex<Vec<FileEntry>>,
    /// Root path used to seed the [`DirTraversalCursor`] at drain time.
    pub(super) cursor_root: PathBuf,
    /// Producer side of the cursor observation channel. Workers calling
    /// [`Self::observe_segment_for_delete`] enqueue observations here.
    /// Wrapped in `Mutex<Option<_>>` so `Self::into_emitter` can drop
    /// the master sender to close the channel from the drain side.
    pub(super) cursor_tx: Mutex<Option<Sender<CursorObservation>>>,
    /// Consumer side of the cursor observation channel. Owned by the
    /// drain; taken on first call into `Self::into_emitter` and then
    /// drained until the channel reports closure.
    pub(super) cursor_rx: Mutex<Option<Receiver<CursorObservation>>>,
}

impl DeleteContext {
    /// Builds a new context rooted at `dest_root` with the given timing
    /// mode. The traversal cursor is seated at `dest_root` so the first
    /// directory the emitter pulls matches the key under which callers
    /// publish their plan via [`Self::publish_plan_for`] or by inserting
    /// directly into [`Self::plans`]. Use [`Self::with_shared_plan_map`]
    /// for the receiver-driven pipeline where plans are keyed by
    /// destination-relative paths and the cursor must start at the
    /// relative root.
    #[must_use]
    pub fn new(dest_root: PathBuf, timing: EmitterTiming) -> Self {
        let (tx, rx) = unbounded();
        let cursor_root = dest_root.clone();
        Self {
            plans: Arc::new(DeletePlanMap::new()),
            dest_root,
            enabled: true,
            timing,
            delete_excluded: false,
            policy: EmitterErrorPolicy::default(),
            segment_entries: Mutex::new(Vec::new()),
            cursor_root,
            cursor_tx: Mutex::new(Some(tx)),
            cursor_rx: Mutex::new(Some(rx)),
        }
    }

    /// Builds a context that shares an existing [`DeletePlanMap`] with
    /// the receiver-side phase-1 workers. Use this when the caller has
    /// already constructed the plan map (for example, when the receiver
    /// wants to keep its own handle for inspection).
    #[must_use]
    pub fn with_shared_plan_map(
        plans: Arc<DeletePlanMap>,
        dest_root: PathBuf,
        enabled: bool,
    ) -> Self {
        let (tx, rx) = unbounded();
        Self {
            plans,
            dest_root,
            enabled,
            timing: EmitterTiming::During,
            delete_excluded: false,
            policy: EmitterErrorPolicy::default(),
            segment_entries: Mutex::new(Vec::new()),
            cursor_root: PathBuf::new(),
            cursor_tx: Mutex::new(Some(tx)),
            cursor_rx: Mutex::new(Some(rx)),
        }
    }

    /// Builds a context whose traversal cursor is rooted at `cursor_root`
    /// rather than the empty path. Useful when the caller wants the
    /// emitter to begin its drain at a specific subtree (for example,
    /// when the transfer's source is a single directory below the
    /// destination root).
    #[must_use]
    pub fn with_cursor_root(
        plans: Arc<DeletePlanMap>,
        dest_root: PathBuf,
        cursor_root: PathBuf,
        enabled: bool,
    ) -> Self {
        let (tx, rx) = unbounded();
        Self {
            plans,
            dest_root,
            enabled,
            timing: EmitterTiming::During,
            delete_excluded: false,
            policy: EmitterErrorPolicy::default(),
            segment_entries: Mutex::new(Vec::new()),
            cursor_root,
            cursor_tx: Mutex::new(Some(tx)),
            cursor_rx: Mutex::new(Some(rx)),
        }
    }

    /// Sets the `--delete-excluded` layering bit.
    #[must_use]
    pub fn with_delete_excluded(mut self, enabled: bool) -> Self {
        self.delete_excluded = enabled;
        self
    }

    /// Overrides the emitter error policy.
    #[must_use]
    pub fn with_policy(mut self, policy: EmitterErrorPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Observes one flist segment from the receiver and publishes the
    /// corresponding [`DeletePlan`] into the plan map.
    ///
    /// `dir` is the segment's destination-relative content directory.
    /// `entries` is the segment's full child list (files + dirs +
    /// symlinks + everything else). The same slice is forwarded to the
    /// traversal cursor so it can record child directories for the
    /// emitter's depth-first walk.
    ///
    /// # Behaviour
    ///
    /// 1. When `self.enabled` is `false`, returns `Ok(())` without any
    ///    side effect.
    /// 2. Resolves `self.dest_root.join(dir)` and calls
    ///    [`compute_extras`] to obtain the unsorted candidate list.
    /// 3. Wraps the candidates in a [`DeletePlan`] and calls
    ///    [`DeletePlan::sort_by_name`] to lock in upstream emission
    ///    order.
    /// 4. Inserts the plan into [`Self::plans`] keyed by `dir`.
    /// 5. Enqueues a `CursorObservation` onto the producer channel.
    ///    The drain in `Self::into_emitter` consumes the channel after
    ///    all senders drop and folds each observation into the owned
    ///    [`DirTraversalCursor`].
    ///
    /// # Errors
    ///
    /// Propagates I/O errors from [`compute_extras`] when the
    /// destination directory cannot be read. The receiver caller is
    /// expected to log and continue rather than abort the transfer,
    /// matching upstream, where an unreadable directory sets
    /// `io_error |= IOERR_GENERAL` and the run goes on.
    ///
    /// # Panics
    ///
    /// Panics if the cursor sender mutex is poisoned. A poisoned mutex
    /// indicates an unrecoverable bug in the emitter side and is
    /// treated the same way the plan map treats poisoned state.
    pub fn observe_segment_for_delete(&self, dir: &Path, entries: &[FileEntry]) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }

        let dest_dir = self.dest_root.join(dir);
        let extras = compute_extras(&dest_dir, entries)?;
        let mut plan = DeletePlan::from_extras(dir.to_path_buf(), extras);
        plan.sort_by_name();
        self.plans.insert(plan);

        self.send_cursor_observation(dir.to_path_buf(), entries.to_vec());

        Ok(())
    }

    /// Registers a child directory observation with the cursor so the
    /// emitter sees parents before children. Callers invoke this whenever
    /// a directory's contents become known via an inline directory walk
    /// in the non-INC_RECURSE path.
    pub fn observe_directory(&self, parent: PathBuf, children: &[FileEntry]) {
        self.send_cursor_observation(parent, children.to_vec());
    }

    /// Enqueues a cursor observation onto the producer channel.
    ///
    /// A closed channel (sender already taken by `Self::into_emitter`)
    /// drops the observation silently. This matches the upstream
    /// `delete_in_dir` contract: late observations after the drain has
    /// committed to its traversal order are ignored, exactly like
    /// [`DirTraversalCursor::observe_segment`] when invoked past the
    /// parent's frame.
    fn send_cursor_observation(&self, dir: PathBuf, children: Vec<FileEntry>) {
        let guard = self
            .cursor_tx
            .lock()
            .expect("DeleteContext cursor_tx mutex poisoned");
        if let Some(tx) = guard.as_ref() {
            // crossbeam unbounded send only fails when the receiver is
            // dropped, which happens after the drain has consumed
            // everything. Treat that as a no-op for the same reason
            // late observations are tolerated above.
            let _ = tx.send(CursorObservation { dir, children });
        }
    }

    /// Returns a freshly built [`DirTraversalCursor`] reflecting every
    /// observation queued so far.
    ///
    /// Pending channel messages are drained, applied to the new cursor,
    /// and then re-enqueued so the eventual `Self::into_emitter` drain
    /// still sees the complete observation set. The producer channel
    /// remains open; future `observe_*` calls continue to land on it.
    ///
    /// Intended for tests and diagnostics that want to inspect the
    /// emission order without consuming the context. Re-enqueueing keeps
    /// inspection observable while preserving the channel-shutdown
    /// contract for the drain.
    #[must_use]
    pub fn cursor_snapshot(&self) -> Mutex<DirTraversalCursor> {
        let mut cursor = DirTraversalCursor::new(self.cursor_root.clone());
        let tx_guard = self
            .cursor_tx
            .lock()
            .expect("DeleteContext cursor_tx mutex poisoned");
        let rx_guard = self
            .cursor_rx
            .lock()
            .expect("DeleteContext cursor_rx mutex poisoned");
        let (Some(tx), Some(rx)) = (tx_guard.as_ref(), rx_guard.as_ref()) else {
            return Mutex::new(cursor);
        };

        // Drain everything currently queued so we can replay the
        // observations into a private cursor. We re-clone each message
        // back into the channel so the eventual drain still sees them;
        // the channel is FIFO so ordering is preserved.
        let mut drained: Vec<CursorObservation> = Vec::new();
        while let Ok(obs) = rx.try_recv() {
            drained.push(obs);
        }
        for obs in &drained {
            cursor.observe_segment(obs.dir.clone(), &obs.children);
        }
        for obs in drained {
            // Re-send so the real drain still sees the observation.
            // Failure here means the receiver dropped, which cannot
            // happen while we hold the rx guard.
            let _ = tx.send(obs);
        }

        Mutex::new(cursor)
    }

    /// Records the set of entries the segment for `dir` knows about so a
    /// subsequent [`Self::publish_plan_for`] call can compute extras
    /// inline without re-reading the segment.
    ///
    /// Used by the per-dir wiring in the recursive executor: the planner
    /// has already iterated the source directory; we feed those names
    /// here instead of asking the receiver for them.
    pub fn begin_directory(&self, segment_entries: Vec<FileEntry>) {
        *self
            .segment_entries
            .lock()
            .expect("DeleteContext segment_entries mutex poisoned") = segment_entries;
    }

    /// Computes extras for `dir` against the last [`Self::begin_directory`]
    /// segment, sorts the resulting plan in upstream emission order, and
    /// publishes it into the plan map.
    ///
    /// # Errors
    ///
    /// Surfaces any [`io::Error`] from [`compute_extras`] (typically
    /// `NotFound` when `dir` does not exist at the destination; callers
    /// log and skip in that case).
    pub fn publish_plan_for(&self, dir: &Path) -> io::Result<()> {
        let entries = self
            .segment_entries
            .lock()
            .expect("DeleteContext segment_entries mutex poisoned")
            .clone();
        let extras = compute_extras(dir, &entries)?;
        let mut plan = DeletePlan::from_extras(dir.to_path_buf(), extras);
        plan.sort_by_name();
        self.plans.insert(plan);
        Ok(())
    }

    /// Drains one directory's plan through a freshly-built emitter. Used
    /// by the `During` timing mode at the top of each per-directory copy
    /// step.
    ///
    /// Returns the events produced by the emitter (via the supplied
    /// [`DeleteFs`]) plus the running stats and io_error state surfaced
    /// by the drain.
    ///
    /// # Dispatch
    ///
    /// When the crate is built with `--features parallel-delete-consumer`,
    /// `emit_one` routes the drain through `ParallelDeleteEmitter` so cohort
    /// dispatch runs on rayon while preserving the DEL-1.a cross-cohort
    /// wire-ordering invariant. The sequential
    /// `DeleteEmitter` remains the default.
    ///
    /// # Errors
    ///
    /// Surfaces any fatal error from [`DeleteEmitter::emit_all`] (or the
    /// parallel consumer's equivalent under the feature flag).
    #[cfg(not(feature = "parallel-delete-consumer"))]
    pub fn emit_one<F: DeleteFs>(self, fs: F) -> io::Result<DrainOutcome<F>> {
        let mut emitter = self.into_emitter(fs)?;
        let stopped = emitter.emit_until_stopped()?;
        Ok(DrainOutcome::from_emitter(emitter, stopped))
    }

    /// Parallel-feature variant of [`Self::emit_one`]. The `Sync + Send +
    /// 'static` bounds are required by
    /// [`super::super::parallel_consumer::ParallelDeleteEmitter::run`],
    /// which spawns a dedicated consumer thread and shares the dispatcher
    /// across the rayon pool via [`Arc`].
    ///
    /// # DML-4 small-transfer fast path
    ///
    /// Standing up the parallel consumer (a `CohortBatcher`, a
    /// `ReorderBuffer`, a Condvar-driven consumer thread, and a rayon
    /// dispatch) costs a fixed overhead that dominates when only a handful
    /// of entries are being deleted. When the whole transfer plans fewer
    /// than `SMALL_DIR_FAST_PATH_THRESHOLD` extras, or the process has no
    /// spare rayon worker to parallelise onto, the drain runs the
    /// sequential [`DeleteEmitter`](super::super::emitter::DeleteEmitter)
    /// directly. That emitter is the exact
    /// code the parallel path dispatches through per cohort, so the delete
    /// events, stats, and exit code are byte-identical either way; only the
    /// scheduling wrapper is skipped.
    #[cfg(feature = "parallel-delete-consumer")]
    pub fn emit_one<F: DeleteFs + Sync + Send + 'static>(
        self,
        fs: F,
    ) -> io::Result<DrainOutcome<F>> {
        let parts = self.into_drain_parts().map_err(io::Error::from)?;
        if should_use_fast_path(
            parts.plans.total_extras_count(),
            rayon::current_num_threads(),
        ) {
            Self::emit_sequential_from_parts(parts, fs)
        } else {
            Self::emit_parallel_from_parts(parts, fs)
        }
    }

    /// Drains every published plan through a freshly-built emitter. Used
    /// by `Before` (pre-walk pass), `After`, and `Delay` (post-transfer
    /// drain).
    ///
    /// # Errors
    ///
    /// Surfaces any fatal error from [`DeleteEmitter::emit_all`].
    #[cfg(not(feature = "parallel-delete-consumer"))]
    pub fn emit_all<F: DeleteFs>(self, fs: F) -> io::Result<DrainOutcome<F>> {
        self.emit_one(fs)
    }

    /// Parallel-feature variant of [`Self::emit_all`]; bounds widened to
    /// match [`Self::emit_one`].
    #[cfg(feature = "parallel-delete-consumer")]
    pub fn emit_all<F: DeleteFs + Sync + Send + 'static>(
        self,
        fs: F,
    ) -> io::Result<DrainOutcome<F>> {
        self.emit_one(fs)
    }

    /// Parallel-consumer implementation: translates the published [`DeletePlan`]s
    /// into cohort-keyed [`super::super::reorder_buffer::DeleteOperation`]
    /// batches, walks the cursor to assign monotonic ranks, and runs the
    /// parallel consumer to completion. Returns a [`DrainOutcome`] with
    /// the same shape the sequential emitter produces so callers stay
    /// unchanged across the feature toggle.
    ///
    /// Takes the owned [`DrainParts`] already extracted by [`Self::emit_one`]
    /// so the DML-4 fast-path routing (which needs
    /// [`DeletePlanMap::total_extras_count`] before choosing a path) and the
    /// sequential path share one `into_drain_parts` call.
    #[cfg(feature = "parallel-delete-consumer")]
    pub(super) fn emit_parallel_from_parts<F: DeleteFs + Sync + Send + 'static>(
        parts: DrainParts,
        fs: F,
    ) -> io::Result<DrainOutcome<F>> {
        use super::super::parallel_consumer::ParallelDeleteEmitter;
        use super::super::reorder_buffer::{DeleteCohortKey, DeleteOperation};

        let plans = parts.plans;
        let mut cursor = parts.cursor;
        let emitter = ParallelDeleteEmitter::with_policy(fs, parts.policy);
        #[cfg(unix)]
        let emitter = match parts.sandbox {
            Some(sandbox) => emitter.with_sandbox_rooted(sandbox, parts.sandbox_root),
            None => emitter,
        };
        let mut rank: u64 = 0;
        while let Some(dir) = cursor.next_ready() {
            let Some(plan) = plans.take(&dir) else {
                continue;
            };
            // The names move into the operations unless a publisher still
            // reads the plan.
            let plan = std::sync::Arc::unwrap_or_clone(plan);
            let directory = plan.directory;
            let ops: Vec<DeleteOperation> = plan
                .extras
                .into_iter()
                .map(|entry| {
                    let path = directory.join(&entry.name);
                    DeleteOperation::new(path, entry.name, entry.kind)
                })
                .collect();
            emitter
                .enqueue_cohort(DeleteCohortKey::new(dir), rank, ops)
                .map_err(|err| io::Error::other(err.to_string()))?;
            rank = rank.saturating_add(1);
        }
        emitter.mark_producers_done();
        let outcome = emitter.run()?;
        Ok(DrainOutcome {
            fs: outcome.fs,
            stats: outcome.stats,
            io_error: outcome.io_error,
            exit_code: outcome.exit_code,
            failures: outcome.failures,
            // The parallel consumer's peel does not surface DR_NOT_EMPTY.
            not_empty: Vec::new(),
            stopped: outcome.stopped,
        })
    }

    /// DML-4 fast path: drains the owned [`DrainParts`] through the
    /// sequential [`DeleteEmitter`](super::super::emitter::DeleteEmitter),
    /// bypassing the parallel consumer's
    /// batching and scheduling machinery.
    ///
    /// This is the exact emitter the parallel consumer dispatches through
    /// per cohort, so the recorded delete events, [`protocol::DeleteStats`],
    /// `io_error` bitmask, and exit code are identical to
    /// [`Self::emit_parallel_from_parts`] for the same input. Only the
    /// pipeline overhead is skipped, which is the point at small scale.
    #[cfg(feature = "parallel-delete-consumer")]
    pub(super) fn emit_sequential_from_parts<F: DeleteFs>(
        parts: DrainParts,
        fs: F,
    ) -> io::Result<DrainOutcome<F>> {
        use super::super::emitter::DeleteEmitter;

        let emitter = DeleteEmitter::with_policy(fs, parts.plans, parts.cursor, parts.policy);
        #[cfg(unix)]
        let emitter = match parts.sandbox {
            Some(sandbox) => emitter.with_sandbox_rooted(sandbox, parts.sandbox_root),
            None => emitter,
        };
        let mut emitter = emitter;
        let stopped = emitter.emit_until_stopped()?;
        Ok(DrainOutcome {
            failures: emitter.take_failures(),
            not_empty: emitter.take_not_empty(),
            stats: emitter.stats(),
            io_error: emitter.io_error(),
            exit_code: emitter.exit_code(),
            fs: emitter.into_fs(),
            stopped,
        })
    }

    /// Builds an emitter from this context.
    ///
    /// The plan map is extracted from its `Arc` wrapper; callers must
    /// release any other clones (typically held by the receiver) before
    /// calling the drain. The cursor is rebuilt from observations
    /// produced by [`Self::observe_segment_for_delete`] and
    /// [`Self::observe_directory`] using channel-shutdown semantics:
    ///
    /// 1. The master `cursor_tx` sender is dropped, closing the producer
    ///    side from the drain's perspective.
    /// 2. `cursor_rx.recv()` is called in a loop. Because every clone of
    ///    the [`DeleteContext`] holds its sender through the same mutex,
    ///    by the time we own `self` by value no other clone can exist,
    ///    and the loop terminates as soon as the queue empties.
    /// 3. Each observation is applied to a freshly built cursor.
    ///
    /// # Errors
    ///
    /// Returns a typed [`DeleteError`] (mapped to [`io::Error`] at the
    /// public `emit_*` boundary) when the plan map `Arc` is still shared
    /// or the cursor receiver has already been taken. The error carries
    /// the observed [`Arc::strong_count`] so a leaked clone is visible
    /// in operator diagnostics. The cursor side cannot fail with a
    /// "still shared" error under channel-shutdown semantics - workers
    /// only hold sender clones, never `Arc<DirTraversalCursor>`.
    #[cfg(not(feature = "parallel-delete-consumer"))]
    pub(super) fn into_emitter<F: DeleteFs>(self, fs: F) -> Result<DeleteEmitter<F>, DeleteError> {
        let parts = self.into_drain_parts()?;
        let emitter = DeleteEmitter::with_policy(fs, parts.plans, parts.cursor, parts.policy);
        #[cfg(unix)]
        let emitter = match parts.sandbox {
            Some(sandbox) => emitter.with_sandbox_rooted(sandbox, parts.sandbox_root),
            None => emitter,
        };
        Ok(emitter)
    }

    /// Extracts the owned drain inputs (plan map, traversal cursor,
    /// emitter policy) from this context. Shared by `Self::into_emitter`
    /// (sequential path) and the parallel `emit_parallel_from_parts`
    /// path under the `parallel-delete-consumer` feature. The
    /// channel-shutdown semantics and `Arc::try_unwrap` invariant are
    /// preserved exactly because both paths consume `self` by value.
    pub(super) fn into_drain_parts(self) -> Result<DrainParts, DeleteError> {
        let plans = Arc::try_unwrap(self.plans).map_err(|still_shared| {
            DeleteError::PlanMapStillShared {
                strong_count: Arc::strong_count(&still_shared),
            }
        })?;

        // Drop the master sender so the receive loop can observe channel
        // closure. Any clones held by workers go away with their
        // `Arc<DeleteContext>` clones; consuming `self` by value here
        // guarantees no clone is alive at this point, so the queue we
        // drain is the final, complete observation set.
        let _ = self
            .cursor_tx
            .lock()
            .expect("DeleteContext cursor_tx mutex poisoned")
            .take();
        let rx = self
            .cursor_rx
            .lock()
            .expect("DeleteContext cursor_rx mutex poisoned")
            .take()
            .ok_or(DeleteError::CursorReceiverAlreadyTaken)?;

        // Open the delete root as a `DirSandbox` so the
        // production emitter dispatches every unlink through the
        // dirfd-anchored `*_at` syscalls, closing the parent-component
        // symlink-swap TOCTOU. Open BEFORE `cursor_root` is moved into the
        // cursor. A failure (root missing, not a directory, non-unix)
        // yields `None` and the emitter stays on the path-based fallback -
        // the deletion OUTCOMES are byte-identical either way; only the
        // syscall mechanism differs.
        #[cfg(unix)]
        let sandbox = open_delete_sandbox(&self.cursor_root);
        #[cfg(unix)]
        let sandbox_root = self.cursor_root.clone();

        let mut cursor = DirTraversalCursor::new(self.cursor_root);
        while let Ok(obs) = rx.recv() {
            cursor.observe_segment(obs.dir, &obs.children);
        }

        Ok(DrainParts {
            plans,
            cursor,
            policy: self.policy,
            #[cfg(unix)]
            sandbox,
            #[cfg(unix)]
            sandbox_root,
        })
    }
}

/// Owned inputs the drain needs, extracted from a consumed [`DeleteContext`].
///
/// Bundles the plan map, traversal cursor, and emitter policy shared by the
/// sequential and parallel drain paths, plus the optional
/// [`fast_io::DirSandbox`] anchor (and the absolute root it was opened at)
/// that lets the production emitter dispatch through the dirfd-anchored
/// `*_at` syscalls.
pub(super) struct DrainParts {
    plans: DeletePlanMap,
    cursor: DirTraversalCursor,
    policy: EmitterErrorPolicy,
    #[cfg(unix)]
    sandbox: Option<Arc<fast_io::DirSandbox>>,
    #[cfg(unix)]
    sandbox_root: PathBuf,
}

/// Opens `root` as a [`fast_io::DirSandbox`] for the delete emitter.
///
/// Returns `Some` when `root` resolves to a real (non-symlink) directory
/// the process can open. Any failure - the delete root does not exist, is
/// a symlink, or the platform refuses the open - is logged at debug level
/// and yields `None`, and the emitter then dispatches through the
/// path-based [`super::super::emitter::DeleteFs`] methods instead of the
/// dirfd-anchored `*_at` ones.
///
/// # What `None` now means
///
/// `None` used to mean "unconfined": the path-based methods were bare
/// `std::fs` calls. They are not any more - they resolve through
/// [`fast_io::ConfinedFallback`], which refuses rather than following
/// once a confinement root is installed. So this fallback keeps its
/// availability promise (a sandbox open failure must never turn a
/// working delete into a failure) without keeping its old security cost.
///
/// Note this is not the only route to the path-based methods, and not
/// the important one. `DeleteEmitter::open_plan_dirfd` opens each plan
/// directory through the sandbox with `O_DIRECTORY | O_NOFOLLOW` and
/// discards the error with `.ok()`, so a *successful* sandbox open here
/// still yields `None` for any plan directory whose components the
/// confined open refuses - which is exactly the planted-symlink case.
/// Keying the drop to a weaker syscall on a runtime errno is upstream's
/// stated objection (`syscall.c:1314` `do_unlink_at()`, whose
/// third arm is an error and never a plain path syscall); the
/// `ConfinedFallback` routing is what makes that drop safe here.
#[cfg(unix)]
fn open_delete_sandbox(root: &Path) -> Option<Arc<fast_io::DirSandbox>> {
    match fast_io::DirSandbox::open_root(root) {
        Ok(sandbox) => Some(Arc::new(sandbox)),
        Err(err) => {
            logging::debug_log!(
                Del,
                2,
                "DirSandbox::open_root({}) failed: {err}; falling back to path-based delete syscalls",
                root.display()
            );
            None
        }
    }
}
