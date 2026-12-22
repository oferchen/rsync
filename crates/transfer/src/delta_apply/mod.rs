//! Delta application for file transfer.
//!
//! This module encapsulates the logic for applying delta data received from a sender
//! to reconstruct files. It mirrors upstream rsync's `receive_data()` function from
//! `receiver.c:474`.
//!
//! # Submodules
//!
//! - `applicator` - Core delta application logic (`DeltaApplicator`, config, result types)
//! - `block` - Block-match index validation and basis span lookup
//! - `checksum` - Checksum verification with enum dispatch for algorithm selection
//! - `sparse` - Sparse file write state tracking for hole optimization
//!
//! # DEBUG_DELTASUM Tracing Levels
//!
//! This module implements rsync-compatible DEBUG_DELTASUM tracing at 4 levels:
//!
//! - **Level 1**: Basic delta application summary (total stats)
//! - **Level 2**: Token processing milestones (start/end markers)
//! - **Level 3**: Per-token details (literal vs block reference)
//! - **Level 4**: Detailed offset and checksum tracking (very verbose)
//!
//! # Upstream Reference
//!
//! - `receiver.c:474` - `receive_data()` - Main delta application loop
//! - `receiver.c:552-651` - Token processing loop (literal vs block reference)
//! - `receiver.c:653-662` - Sparse file finalization (`sparse_end()`)
//! - `receiver.c:677-692` - File checksum verification

mod applicator;
mod block;
mod checksum;
mod sparse;

pub use crate::token_reader::{DeltaToken, LiteralData, TokenReader};
pub use applicator::{
    BasisWriterKind, BlockMatchWithoutBasis, DeltaApplicator, DeltaApplyConfig, DeltaApplyResult,
    DiscardedDelta, VerificationFailure, apply_delta_stream, discard_delta_stream,
    discard_recorded_delta,
};
pub(crate) use block::block_span;
pub use checksum::ChecksumVerifier;
pub use sparse::SparseWriteState;
