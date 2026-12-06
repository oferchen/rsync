//! Disk commit thread for the decoupled receiver architecture.
//!
//! Consumes `FileMessage` items from a bounded channel and performs all
//! disk I/O: opening files, writing chunks, flushing, renaming, and metadata
//! application.  Runs on a dedicated [`std::thread`] so the network thread
//! never blocks on disk.
//!
//! # Thread Protocol
//!
//! ```text
//! Network thread                      Disk thread
//! ──────────────                      ───────────
//! Begin(msg)   ──────────────────▶    open file
//! Chunk(data)  ──────────────────▶    write data
//! ...          ──────────────────▶    ...
//! Commit       ──────────────────▶    flush / rename
//!              ◀──────────────────    Ok(CommitResult)
//! ```
//!
//! A `Shutdown` message terminates the thread after draining in-progress work.

/// Configuration types for the disk commit thread.
mod config;
/// File processing: chunked writes, whole-file writes, output file opening,
/// backup creation, and post-commit metadata application.
mod process;
/// Thread spawning, main loop, and channel handle.
mod thread;
/// Buffered writer with vectored I/O and direct-write bypass.
mod writer;

#[cfg(test)]
mod tests;
#[cfg(all(test, unix))]
mod tests_one_inplace;
#[cfg(test)]
mod tests_partial_interrupt_parity;
#[cfg(test)]
mod tests_touched_blocks;

pub use self::config::{
    BackupConfig, DEFAULT_CHANNEL_CAPACITY, DELAY_UPDATES_PARTIAL_DIR, DiskCommitConfig,
    ENV_CHANNEL_CAPACITY, LiveAclCache, PartialMode,
};
#[cfg(all(test, target_os = "linux"))]
pub(crate) use self::thread::spawn_with_capacity;
pub use self::thread::{DiskThreadHandle, spawn_disk_thread};

/// The backup ladder and the fields it borrows, shared with the
/// `--delay-updates` sweep.
///
/// upstream: `receiver.c:710` `handle_delayed_updates()` and `rsync.c:897-898`
/// `finish_transfer()` both call the same `make_backup(fname, False)`, so the
/// sweep is not a second implementation - it is a second caller.
pub(crate) use self::config::BackupEnv;
#[cfg(test)]
pub(crate) use self::process::ForceExdev;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use self::process::commit_fault;
pub(crate) use self::process::make_backup;
pub(crate) use self::process::make_backup_copy;
#[cfg(all(test, unix))]
pub(crate) use self::writer::close_fault;
/// The checked close every receive path ends a written file with, shared by the
/// disk thread and the synchronous receivers.
pub(crate) use self::writer::close_received_file;
