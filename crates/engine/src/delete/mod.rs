//! Data structures for the parallel-deterministic-delete pipeline.
//!
//! This module hosts the foundational types described in
//! `docs/design/parallel-deterministic-delete.md`, together with the
//! receiver-side [`DeleteContext`] and the [`emitter`] that consume them.
//!
//! # Components
//!
//! - [`DeletePlan`] - a sorted, frozen list of destination entries to
//!   delete in one directory.
//! - [`DeletePlanMap`] - a concurrent map keyed by destination-relative
//!   directory path.
//! - [`DirTraversalCursor`] - yields directories in upstream's depth-first,
//!   `f_name_cmp`-ascending order.
//! - [`emitter`] - single-threaded drain that consumes [`DeletePlanMap`]
//!   entries in [`DirTraversalCursor`] order.
//! - [`CohortIndex`] - read-only hardlink cohort snapshot built per
//!   INC_RECURSE segment.
//! - [`DeleteContext`] - receiver-side shared state that owns the
//!   [`DeletePlanMap`] + [`DirTraversalCursor`] and exposes
//!   `observe_segment_for_delete` to publish a [`DeletePlan`] per
//!   incoming INC_RECURSE segment.
//!
//! # Upstream Reference
//!
//! - `target/interop/upstream-src/rsync-3.5.2/generator.c:320-437`
//!   (`delete_in_dir`, `do_delete_pass`).
//! - `target/interop/upstream-src/rsync-3.5.2/delete.c:191-288`
//!   (`delete_item`).
//! - `target/interop/upstream-src/rsync-3.5.2/flist.c:3808-3925`
//!   (`f_name_cmp`).

mod cohort_batcher;
mod cohort_index;
mod context;
mod devices;
pub mod emitter;
mod error;
mod extras;
#[cfg(feature = "parallel-delete-consumer")]
pub mod parallel_consumer;
mod plan;
mod plan_map;
mod reorder_buffer;
mod traversal;

pub use cohort_batcher::{CohortBatch, CohortBatchEntry, CohortBatcher};
pub use cohort_index::CohortIndex;
pub use context::{DeleteContext, DrainOutcome, EmitterTiming};
pub use devices::{DeleteDevices, MountBoundary};
pub use emitter::{
    CohortDeleteRecord, DeleteEmitter, DeleteEvent, DeleteFailure, DeleteFs,
    EMITTER_PARTIAL_EXIT_CODE, EMITTER_VANISHED_EXIT_CODE, EmitterErrorPolicy, RealDeleteFs,
    RecordingDeleteFs,
};
pub use error::DeleteError;
pub use extras::{compute_extras, compute_extras_with_cohorts};
pub use plan::{DeleteEntry, DeleteEntryKind, DeletePlan, HardlinkCohortId};
pub use plan_map::DeletePlanMap;
pub use reorder_buffer::{
    DRAIN_BATCH_CAP, DeleteCohort, DeleteCohortKey, DeleteOperation, MAX_BUFFERED_COHORTS,
    ReorderBuffer, ReorderBufferError,
};
pub use traversal::DirTraversalCursor;
