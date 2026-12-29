//! Windows I/O Completion Ports (IOCP) for async file I/O.
//!
//! This module provides high-performance file I/O using Windows IOCP,
//! which enables overlapped (async) writes with completion port
//! notification. This is the Windows equivalent of Linux's io_uring.
//!
//! Files are read with plain `std::fs::File` reads, on Windows as elsewhere.
//!
//! # Architecture
//!
//! Each writer owns a dedicated completion port and uses
//! `FILE_FLAG_OVERLAPPED` for async operations. The completion port
//! dequeues completed I/O without polling or busy-waiting.
//!
//! # Runtime detection and fallback
//!
//! Availability is checked once via [`is_iocp_available`] and cached.
//! [`IocpWriterFactory`] falls back to standard buffered I/O when IOCP is
//! unavailable.
//!
//! On non-Windows platforms or when the `iocp` feature is disabled, the
//! stub module (`iocp_stub/`) provides the same public API with
//! `is_iocp_available()` always returning `false`.

mod completion_port;
/// IOCP configuration, availability detection, and caching.
pub mod config;
mod disk_batch;
/// Typed IOCP error variants for actionable failure handling.
pub mod error;
mod file_factory;
mod file_writer;
mod overlapped;
mod pump;
/// IOCP-based async socket I/O via `WSARecv` / `WSASend`.
pub mod socket;
/// Windows `TransmitFile()` zero-copy file-to-socket primitive.
#[cfg(feature = "transmitfile")]
pub mod transmit_file;

pub use config::{
    IocpConfig, MAX_CONCURRENT_OPS, MIN_CONCURRENT_OPS, concurrent_ops_for_cpus,
    default_concurrent_ops, iocp_availability_reason, is_iocp_available,
    skip_event_optimization_available,
};
pub use disk_batch::{IocpDiskBatch, bounce_copies_avoided};
#[doc(hidden)]
pub use disk_batch::{
    clear_injected_completion_faults_for_test, clear_injected_write_error_for_test,
    inject_completion_faults_for_test, inject_next_write_error_for_test,
    reset_bounce_copies_avoided_for_test,
};
pub use error::IocpError;
pub use file_factory::{IocpOrStdWriter, IocpWriterFactory, writer_from_file};
pub use file_writer::IocpWriter;
pub use pump::{
    CompletionHandler, CompletionPump, IocpPumpConfig, oneshot_handler, post_completion,
};
#[cfg(feature = "transmitfile")]
pub use transmit_file::{TRANSMIT_FILE_MAX_BYTES, try_transmit_file};
