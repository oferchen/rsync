//! Disk commit thread spawning and main loop.
//!
//! The disk thread consumes `FileMessage` items from a bounded SPSC channel,
//! performing all disk I/O on a dedicated thread so the network thread never
//! blocks on disk latency.
//!
//! When io_uring is available (Linux 5.6+ with the `io_uring` feature), the
//! thread creates a single [`fast_io::IoUringDiskBatch`] and threads it into
//! every per-file [`process_file`]/[`process_whole_file`] call so writes are
//! submitted as batched io_uring SQEs. The Windows analogue is
//! [`fast_io::IocpDiskBatch`], which uses overlapped `WriteFile` + a
//! completion port drained with `GetQueuedCompletionStatusEx`. When neither
//! batch is available or sparse mode is requested, the thread falls back to
//! the buffered writer using a reusable 256 KB scratch buffer that mirrors
//! upstream's static `wf_writeBuf` (fileio.c:262-266).

use std::io;
use std::thread::{self, JoinHandle};

use engine::commit_failure::CommitDisposition;
use logging::debug_log;

use crate::pipeline::messages::{CommitResult, FileMessage};
use crate::pipeline::spsc;

use super::config::DiskCommitConfig;
use super::process::{discard_file_messages, process_file, process_whole_file};
use super::writer::WRITE_BUF_SIZE;

/// Channels and handle returned by [`spawn_disk_thread`].
pub struct DiskThreadHandle {
    /// Send `FileMessage` items to the disk thread.
    pub file_tx: spsc::Sender<FileMessage>,
    /// Receive [`CommitResult`] (one per committed file).
    pub result_rx: spsc::Receiver<io::Result<CommitResult>>,
    /// Receive recycled `Vec<u8>` buffers from the disk thread.
    pub buf_return_rx: spsc::Receiver<Vec<u8>>,
    /// Join handle for the disk commit thread.
    pub join_handle: JoinHandle<()>,
}

/// Spawns the disk commit thread and returns channels + join handle.
///
/// Buffer recycling mirrors upstream rsync's `simple_recv_token` (token.c:289)
/// which uses a single static buffer that is never freed. Here, the disk thread
/// sends used `Vec<u8>` buffers back through `buf_return_rx` for reuse by the
/// network thread, eliminating per-chunk malloc/free overhead.
///
/// # Errors
///
/// Returns the underlying `io::Error` when `thread::Builder::spawn` fails
/// (typically `EAGAIN`/`RLIMIT_NPROC` under resource pressure). Surfacing the
/// failure as a typed error lets the receiver translate it into a transfer
/// abort instead of taking down the process.
pub fn spawn_disk_thread(config: DiskCommitConfig) -> io::Result<DiskThreadHandle> {
    let capacity = config.effective_channel_capacity();
    let (file_tx, file_rx) = spsc::channel::<FileMessage>(capacity);
    let (result_tx, result_rx) = spsc::channel::<io::Result<CommitResult>>(capacity * 2);
    let (buf_return_tx, buf_return_rx) = spsc::channel::<Vec<u8>>(capacity * 2);

    // The commit thread logs into its session's context, so its renames,
    // backups and warnings reach the same sink as the receiver's own lines.
    let log_context = logging::current();
    let join_handle = thread::Builder::new()
        .name("disk-commit".into())
        .spawn(move || {
            let _log = logging::enter(log_context);
            disk_thread_main(file_rx, result_tx, buf_return_tx, config);
        })?;

    Ok(DiskThreadHandle {
        file_tx,
        result_rx,
        buf_return_rx,
        join_handle,
    })
}

/// Attempts to create an io_uring batch writer based on the configured policy.
///
/// Returns `Some` on Linux 5.6+ when the `io_uring` feature is enabled and
/// the policy is `Auto`, `Enabled`, or `SqpollOff`. Returns `None` when
/// io_uring is unavailable or the policy is `Disabled`. `SqpollOff` keeps
/// io_uring active but suppresses `IORING_SETUP_SQPOLL` via the process-wide
/// gate set by the CLI parser.
///
/// The optional `depth` overrides [`fast_io::IoUringConfig::sq_entries`] when
/// provided, mirroring the `--io-uring-depth=N` CLI tunable.
fn try_create_disk_batch(
    policy: fast_io::IoUringPolicy,
    depth: Option<u32>,
) -> Option<fast_io::IoUringDiskBatch> {
    let mut config = fast_io::IoUringConfig::default();
    if let Some(d) = depth {
        config.sq_entries = d;
    }
    match policy {
        fast_io::IoUringPolicy::Disabled => None,
        fast_io::IoUringPolicy::Auto | fast_io::IoUringPolicy::SqpollOff => {
            fast_io::IoUringDiskBatch::try_new(&config)
        }
        fast_io::IoUringPolicy::Enabled => {
            // Enabled policy: try to create, but log and proceed if it fails.
            // The caller explicitly requested io_uring, so we attempt it but
            // do not fail the entire transfer if the ring cannot be created.
            fast_io::IoUringDiskBatch::try_new(&config)
        }
    }
}

/// Attempts to create an IOCP batch writer based on the configured policy.
///
/// Returns `Some` on Windows when the `iocp` feature is enabled and the
/// policy is `Auto` or `Enabled`. Returns `None` when IOCP is unavailable
/// or the policy is `Disabled`. The Windows IOCP path is the per-platform
/// analogue of [`try_create_disk_batch`] for io_uring.
fn try_create_iocp_batch(policy: fast_io::IocpPolicy) -> Option<fast_io::IocpDiskBatch> {
    match policy {
        fast_io::IocpPolicy::Disabled => None,
        fast_io::IocpPolicy::Auto | fast_io::IocpPolicy::Enabled => {
            fast_io::IocpDiskBatch::try_new(&fast_io::IocpConfig::default())
        }
    }
}

/// Logs io_uring availability at debug I/O level 1 (activated at `-vv`).
///
/// Reports whether io_uring is being used for disk writes and, if not, why.
/// This gives users visibility into which I/O path is active without
/// cluttering default output.
fn log_io_uring_status(policy: fast_io::IoUringPolicy, batch_created: bool) {
    match policy {
        fast_io::IoUringPolicy::Disabled => {
            debug_log!(
                Io,
                1,
                "io_uring disabled by --no-io-uring, using standard I/O"
            );
        }
        fast_io::IoUringPolicy::SqpollOff => {
            if batch_created {
                debug_log!(
                    Io,
                    1,
                    "disk I/O: {} (SQPOLL suppressed by --no-io-uring-sqpoll)",
                    fast_io::io_uring_availability_reason()
                );
            } else {
                debug_log!(
                    Io,
                    1,
                    "disk I/O: {} (SQPOLL suppressed by --no-io-uring-sqpoll), \
                     using standard I/O fallback",
                    fast_io::io_uring_availability_reason()
                );
            }
        }
        fast_io::IoUringPolicy::Auto | fast_io::IoUringPolicy::Enabled => {
            if batch_created {
                debug_log!(
                    Io,
                    1,
                    "disk I/O: {}",
                    fast_io::io_uring_availability_reason()
                );
            } else {
                debug_log!(
                    Io,
                    1,
                    "disk I/O: {}, using standard I/O fallback",
                    fast_io::io_uring_availability_reason()
                );
            }
        }
    }
}

/// Logs IOCP availability at debug I/O level 1 (activated at `-vv`).
///
/// Mirrors [`log_io_uring_status`] for the Windows path.
fn log_iocp_status(policy: fast_io::IocpPolicy, batch_created: bool) {
    match policy {
        fast_io::IocpPolicy::Disabled => {
            debug_log!(Io, 1, "IOCP disabled by policy, using standard I/O");
        }
        fast_io::IocpPolicy::Auto | fast_io::IocpPolicy::Enabled => {
            if batch_created {
                debug_log!(Io, 1, "disk I/O: {}", fast_io::iocp_availability_reason());
            } else {
                debug_log!(
                    Io,
                    1,
                    "disk I/O: {}, using standard I/O fallback",
                    fast_io::iocp_availability_reason()
                );
            }
        }
    }
}

/// Main loop of the disk commit thread.
///
/// Allocates a single 256KB write buffer reused across all files, matching
/// upstream rsync's static `wf_writeBuf` (fileio.c:262-266). On Linux 5.6+
/// with io_uring support, a batched ring writer is created once and reused
/// across all files for reduced syscall overhead.
fn disk_thread_main(
    file_rx: spsc::Receiver<FileMessage>,
    result_tx: spsc::Sender<io::Result<CommitResult>>,
    buf_return_tx: spsc::Sender<Vec<u8>>,
    config: DiskCommitConfig,
) {
    let mut write_buf = Vec::with_capacity(WRITE_BUF_SIZE);
    let mut disk_batch = try_create_disk_batch(config.io_uring_policy, config.io_uring_depth);
    // io_uring takes precedence on Linux; only attempt IOCP if io_uring is
    // not active. In practice the two backends are mutually exclusive by
    // platform, but this keeps the invariant explicit.
    let mut iocp_batch = if disk_batch.is_none() {
        try_create_iocp_batch(config.iocp_policy)
    } else {
        None
    };

    log_io_uring_status(config.io_uring_policy, disk_batch.is_some());
    log_iocp_status(config.iocp_policy, iocp_batch.is_some());

    // upstream: receiver.c:658-660 and rsync.c:897-900 - a fatal commit error
    // is exit_cleanup(), which never returns, so no later file is touched.
    // Files the network thread queued behind it are drained unwritten and
    // answered with `discarded_after_fatal()`, keeping one result per file.
    let mut stopped = false;
    while let Ok(msg) = file_rx.recv() {
        #[cfg(all(test, unix))]
        hold::wait_for_release();
        // Only `process_file` reads further messages, so only its result can
        // carry the channel's Shutdown or disconnect.
        let reads_channel = matches!(msg, FileMessage::Begin(_));
        let result = match msg {
            FileMessage::Shutdown => break,
            FileMessage::Begin(_) if stopped => {
                discard_file_messages(&file_rx, &buf_return_tx, discarded_after_fatal())
            }
            FileMessage::Begin(begin) => process_file(
                &file_rx,
                &buf_return_tx,
                &config,
                *begin,
                &mut write_buf,
                disk_batch.as_mut(),
                iocp_batch.as_mut(),
            ),
            FileMessage::WholeFile { data, .. } if stopped => {
                let _ = buf_return_tx.try_send(data);
                Err(discarded_after_fatal())
            }
            FileMessage::WholeFile {
                begin,
                data,
                expected_checksum,
            } => process_whole_file(
                &buf_return_tx,
                &config,
                *begin,
                data,
                expected_checksum,
                &mut write_buf,
                disk_batch.as_mut(),
                iocp_batch.as_mut(),
            ),
            FileMessage::Chunk(_)
            | FileMessage::MatchedChunk(_)
            | FileMessage::SkipMatched(_)
            | FileMessage::ConfirmOutput(_)
            | FileMessage::Commit { .. }
            | FileMessage::Abort { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "disk thread received message without preceding Begin",
            )),
        };
        // process_file consumes Shutdown/disconnect from the channel. When it
        // returns Interrupted (shutdown) or BrokenPipe (disconnect), the main
        // loop must exit - no more messages will arrive.
        let mut is_terminal = false;
        if let Err(e) = &result {
            is_terminal = reads_channel
                && matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::BrokenPipe
                );
            stopped |= CommitDisposition::of(e).stops_run();
        }
        if result_tx.send(result).is_err() || is_terminal {
            break;
        }
    }
}

/// Marker payload of the result sent for a file dropped after a fatal error.
///
/// It has no text: the receiver absorbs it silently, as upstream prints
/// nothing for files it never reached after `exit_cleanup()`.
#[derive(Debug)]
struct DiscardedAfterFatal;

impl std::fmt::Display for DiscardedAfterFatal {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for DiscardedAfterFatal {}

/// The result for a file the disk thread drained unwritten because an earlier
/// file already ended the run.
fn discarded_after_fatal() -> io::Error {
    io::Error::other(DiscardedAfterFatal)
}

/// Whether `error` is the result of a file dropped after a fatal commit error.
///
/// The receiver has already reported the fatal error that preceded it, so the
/// marker carries no diagnostic of its own.
pub(crate) fn is_discarded_after_fatal(error: &io::Error) -> bool {
    matches!(error.get_ref(), Some(inner) if inner.is::<DiscardedAfterFatal>())
}

/// Test gate that parks the disk thread before it handles its next message,
/// so a test can make the network side fail before any commit result exists.
#[cfg(all(test, unix))]
pub(crate) mod hold {
    use std::sync::{Condvar, Mutex};

    static HELD: Mutex<bool> = Mutex::new(false);
    static RELEASED: Condvar = Condvar::new();

    /// Parks the disk thread at its next message until [`release`] runs.
    pub(crate) fn engage() {
        *HELD.lock().unwrap() = true;
    }

    /// Lets a parked disk thread go on.
    pub(crate) fn release() {
        *HELD.lock().unwrap() = false;
        RELEASED.notify_all();
    }

    pub(super) fn wait_for_release() {
        let mut held = HELD.lock().unwrap();
        while *held {
            held = RELEASED.wait(held).unwrap();
        }
    }
}
