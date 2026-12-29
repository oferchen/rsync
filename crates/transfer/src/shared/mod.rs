//! Shared abstractions used by generator and receiver roles.
//!
//! This module contains common code extracted from generator.rs and receiver.rs
//! to eliminate duplication and provide consistent behavior across both roles.
//!
//! # Modules
//!
//! - [`ChecksumFactory`] - Factory for creating signature algorithms from negotiated parameters
//! - [`TransferDeadline`] - Monotonic deadline for `--stop-at` / `--stop-after` enforcement
//! - [`check_shutdown`] - Cooperative interrupt check for the transfer loops

pub mod checksum;
/// Deadline enforcement for `--stop-at` / `--stop-after` / `--time-limit`.
pub mod deadline;
pub mod interrupt;

pub use checksum::ChecksumFactory;
pub use deadline::{TransferDeadline, is_stop_time_reached};
pub use interrupt::{SignalShutdown, check_shutdown, is_signal_shutdown};
