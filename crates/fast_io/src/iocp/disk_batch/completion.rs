//! Completion port draining, NTSTATUS mapping, and the test-only
//! `WriteFile` fault injector.
//!
//! The drain loop reaps overlapped completions from the single port owned by
//! [`super::IocpDiskBatch`] using `GetQueuedCompletionStatusEx`. Errors
//! surfaced through the `OVERLAPPED::Internal` NTSTATUS field are translated
//! into Win32 DOS error codes by [`ntstatus_to_dos_error`] so they round-trip
//! through `io::Error::from_raw_os_error` like any synchronous Win32 failure.
//!
//! The fault injector is a `#[doc(hidden)]` hook used by the disk-full
//! simulation test to drive deterministic `ERROR_DISK_FULL` coverage without
//! provisioning a limited-capacity volume.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, FALSE, RtlNtStatusToDosError, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::IO::{GetQueuedCompletionStatusEx, OVERLAPPED_ENTRY};

use crate::iocp::completion_port::CompletionPort;
use crate::iocp::overlapped::OverlappedOp;

/// Maximum entries dequeued by a single `GetQueuedCompletionStatusEx` call.
///
/// Matches the io_uring side's CQE batch sizing so both backends use the
/// same drain granularity. Kept fixed (not CPU-scaled) because the disk
/// batch drains exactly the in-flight cohort capped by
/// `IocpConfig::concurrent_ops`, which is already auto-sized by
/// `super::config::default_concurrent_ops`. The clamp ceiling
/// (`super::config::MAX_CONCURRENT_OPS`) is intentionally aligned with this
/// constant so a single drain call can reap the entire cohort.
const COMPLETION_DRAIN_BATCH: usize = 64;

/// Wait timeout for completion drains, in milliseconds: none (`u32::MAX`). The
/// disk batch always knows which operations are outstanding, and every one the
/// kernel accepted posts exactly one packet. Giving up earlier would free a
/// buffer that Windows can still read.
const DRAIN_TIMEOUT_MS: u32 = u32::MAX;

/// Countdown for the test-only `WriteFile` fault injector. When non-zero,
/// each submission decrements the counter; once it hits zero the next
/// submission returns the OS error code stashed in
/// [`FAULT_INJECT_ERROR_CODE`] instead of issuing `WriteFile`. The hook is
/// dormant by default (counter == 0, error == 0) and adds a single relaxed
/// load to the submit hot path - negligible compared to the syscall it
/// guards.
#[doc(hidden)]
static FAULT_INJECT_COUNTDOWN: AtomicUsize = AtomicUsize::new(0);

/// Win32 error code returned by the next fault-injected submission. Paired
/// with [`FAULT_INJECT_COUNTDOWN`]; see [`inject_next_write_error_for_test`].
#[doc(hidden)]
static FAULT_INJECT_ERROR_CODE: AtomicI32 = AtomicI32::new(0);

/// Arms the test-only `WriteFile` fault injector so the `nth` (1-based)
/// upcoming submission inside [`super::IocpDiskBatch`] returns `os_error`
/// instead of dispatching to the kernel. Subsequent submissions proceed
/// normally after the single fault fires.
///
/// This is a test hook used by `crates/fast_io/tests/iocp_disk_full_simulation.rs`
/// to drive deterministic ERROR_DISK_FULL coverage without provisioning a
/// limited-capacity volume. Production code must never call it; the hook is
/// `#[doc(hidden)]` and excluded from the public API surface.
#[doc(hidden)]
pub fn inject_next_write_error_for_test(nth: usize, os_error: i32) {
    FAULT_INJECT_ERROR_CODE.store(os_error, Ordering::SeqCst);
    FAULT_INJECT_COUNTDOWN.store(nth, Ordering::SeqCst);
}

/// Clears any pending fault-injection state. Tests should call this at the
/// end of every case so a leftover countdown from a panicking test does not
/// leak into a sibling test that shares the same process.
#[doc(hidden)]
pub fn clear_injected_write_error_for_test() {
    FAULT_INJECT_COUNTDOWN.store(0, Ordering::SeqCst);
    FAULT_INJECT_ERROR_CODE.store(0, Ordering::SeqCst);
}

/// Number of upcoming successfully-dequeued completions that
/// [`drain_completions`] should treat as faulted. Armed by
/// [`inject_completion_faults_for_test`]; dormant by default (== 0). When
/// non-zero, each reaped completion is reported as faulted (bytes not credited,
/// [`FAULT_INJECT_COMPLETION_CODE`] recorded as the drain error) and the
/// counter decrements. This exercises the mid-batch completion-error drain
/// without provoking a real kernel NTSTATUS fault, which cannot be produced
/// deterministically on an ordinary volume.
#[doc(hidden)]
static FAULT_INJECT_COMPLETION_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Win32 error code recorded for an injected completion fault. Paired with
/// [`FAULT_INJECT_COMPLETION_COUNT`].
#[doc(hidden)]
static FAULT_INJECT_COMPLETION_CODE: AtomicI32 = AtomicI32::new(0);

/// Arms the test-only completion-fault injector so the next `count`
/// successfully-dequeued completions in [`drain_completions`] are reported as
/// faulted with `os_error`, exercising the mid-batch completion-error drain
/// (retire the dequeued cohort, drain the residual outstanding ops, surface the
/// error). Production code must never call it.
#[doc(hidden)]
pub fn inject_completion_faults_for_test(count: usize, os_error: i32) {
    FAULT_INJECT_COMPLETION_CODE.store(os_error, Ordering::SeqCst);
    FAULT_INJECT_COMPLETION_COUNT.store(count, Ordering::SeqCst);
}

/// Clears any pending completion-fault-injection state.
#[doc(hidden)]
pub fn clear_injected_completion_faults_for_test() {
    FAULT_INJECT_COMPLETION_COUNT.store(0, Ordering::SeqCst);
    FAULT_INJECT_COMPLETION_CODE.store(0, Ordering::SeqCst);
}

/// Decrements `counter` unless it is already zero and returns the value it
/// held, or `None` when it was zero.
fn decrement_if_armed(counter: &AtomicUsize) -> Option<usize> {
    let mut current = counter.load(Ordering::SeqCst);
    while current != 0 {
        match counter.compare_exchange_weak(
            current,
            current - 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(prev) => return Some(prev),
            Err(actual) => current = actual,
        }
    }
    None
}

/// Returns `Some(os_error)` if the current completion should be reported as
/// faulted, decrementing the armed count. `None` in the dormant production
/// case after a single relaxed load.
fn take_injected_completion_fault() -> Option<i32> {
    if FAULT_INJECT_COMPLETION_COUNT.load(Ordering::Relaxed) == 0 {
        return None;
    }
    let prev = decrement_if_armed(&FAULT_INJECT_COMPLETION_COUNT)?;
    if prev >= 1 {
        let code = FAULT_INJECT_COMPLETION_CODE.load(Ordering::SeqCst);
        if code != 0 {
            return Some(code);
        }
    }
    None
}

/// Returns `Some(os_error)` if the current submission should be faulted, or
/// `None` to dispatch normally. Atomically decrements the countdown so only
/// one submission per arm fires.
pub(super) fn take_injected_write_error() -> Option<i32> {
    // Cheap relaxed fast path: when no test has armed the hook (the common
    // case in production) we do a single load and return.
    if FAULT_INJECT_COUNTDOWN.load(Ordering::Relaxed) == 0 {
        return None;
    }
    // Slow path uses SeqCst to interleave correctly with the arming store.
    let prev = decrement_if_armed(&FAULT_INJECT_COUNTDOWN)?;
    if prev == 1 {
        let code = FAULT_INJECT_ERROR_CODE.swap(0, Ordering::SeqCst);
        if code != 0 {
            return Some(code);
        }
    }
    None
}

/// Outcome of a single completion-drain pass.
///
/// Every OVERLAPPED the kernel dequeued in the batch is reported so the caller
/// can retire it from its in-flight queue. Successful completions carry their
/// transferred byte count in `completions`; a faulted completion (non-zero
/// NTSTATUS in `OVERLAPPED::Internal`, or EOF) is reported through `retired`
/// only - never as a byte-crediting success - and its mapped error is stashed
/// in `error`.
///
/// Reporting faulted completions via `retired` is what closes the mid-batch
/// use-after-free: the caller must remove those ops from its in-flight queue
/// (their pinned buffers are done) yet still drain the *remaining* outstanding
/// ops before dropping any boxes. Abandoning the whole dequeued batch on the
/// first fault - the previous behaviour - both lost track of already-retired
/// ops and dropped their pinned buffers while the kernel might still own the
/// siblings that had not completed yet.
pub(super) struct DrainOutcome {
    /// OVERLAPPED addresses that completed successfully, with bytes written.
    pub(super) completions: Vec<(usize, usize)>,
    /// OVERLAPPED addresses the kernel dequeued this pass (successful and
    /// faulted alike). The caller retires every one of these from its
    /// in-flight queue so the residual count reflects only ops still owned by
    /// the kernel.
    pub(super) retired: Vec<usize>,
    /// First faulted completion mapped to an `io::Error`, if any. When set the
    /// caller must drain the residual outstanding ops, then surface this error.
    pub(super) error: Option<io::Error>,
}

/// Drains one batch of completion entries from the port using
/// `GetQueuedCompletionStatusEx`.
///
/// Processes the *entire* dequeued batch even when a completion reports a
/// faulted NTSTATUS: successful completions are returned with their byte
/// counts, every dequeued OVERLAPPED is listed in `retired`, and the first
/// fault is captured in `DrainOutcome::error`. The caller reconciles `retired`
/// against its in-flight queue and, if an error is present, drains the
/// remaining outstanding ops before propagating - never dropping a pinned
/// buffer while the kernel still owns it.
pub(super) fn drain_completions(port: &CompletionPort, max: usize) -> io::Result<DrainOutcome> {
    let batch = max.clamp(1, COMPLETION_DRAIN_BATCH);
    let mut entries: Vec<OVERLAPPED_ENTRY> = vec![zeroed_entry(); batch];

    loop {
        let mut removed: u32 = 0;
        // SAFETY: `port.handle()` is owned by `port` and lives for the
        // duration of the call; `entries` backs `batch` slots.
        #[allow(unsafe_code)]
        let ok = unsafe {
            GetQueuedCompletionStatusEx(
                port.handle(),
                entries.as_mut_ptr(),
                batch as u32,
                &raw mut removed,
                DRAIN_TIMEOUT_MS,
                FALSE,
            )
        };

        if ok == FALSE {
            let err = io::Error::last_os_error();
            // Spurious wake without entries: retry.
            if matches!(err.raw_os_error(), Some(c) if c as u32 == WAIT_TIMEOUT) {
                continue;
            }
            return Err(err);
        }

        let reaped = removed as usize;
        let mut completions = Vec::with_capacity(reaped);
        let mut retired = Vec::with_capacity(reaped);
        let mut error: Option<io::Error> = None;
        for entry in entries.iter().take(reaped) {
            let overlapped_ptr = entry.lpOverlapped;
            if overlapped_ptr.is_null() {
                continue;
            }
            retired.push(overlapped_ptr as usize);
            // SAFETY: entry.lpOverlapped points at the OVERLAPPED structure
            // we submitted; the surrounding pinned op is still alive in
            // the in-flight queue, so reading the Internal field is sound.
            #[allow(unsafe_code)]
            let internal = unsafe { (*overlapped_ptr).Internal };
            // Test hook: treat a dequeued completion as faulted so the
            // completion-error drain path is exercised deterministically.
            // Dormant in production (single relaxed load).
            let injected = take_injected_completion_fault();
            if internal != 0 || injected.is_some() {
                // Record the first fault but keep processing so every
                // dequeued op is retired and the caller can drain the rest.
                if error.is_none() {
                    error = Some(match injected {
                        Some(code) => io::Error::from_raw_os_error(code),
                        None => {
                            let dos_error = ntstatus_to_dos_error(internal as u32);
                            if dos_error == ERROR_HANDLE_EOF {
                                io::Error::from(io::ErrorKind::UnexpectedEof)
                            } else {
                                io::Error::from_raw_os_error(dos_error as i32)
                            }
                        }
                    });
                }
                continue;
            }
            completions.push((
                overlapped_ptr as usize,
                entry.dwNumberOfBytesTransferred as usize,
            ));
        }
        return Ok(DrainOutcome {
            completions,
            retired,
            error,
        });
    }
}

/// Ends a batch that failed: waits until every write that is still in flight has
/// completed, and returns the bytes the successful ones wrote.
///
/// Windows owns the buffer and the OVERLAPPED of every operation it accepted
/// until it posts the completion packet, so nothing may be freed before. The
/// wait has no limit, like the one of a batch that succeeds and like the
/// `write()` of rsync. No packet is left behind for the next file, which shares
/// the port.
///
/// The writes are not canceled: that could leave a hole in front of one that
/// succeeded, and a kept partial file must be a prefix of the source as far as
/// possible.
///
/// The caller surfaces the error that ended the batch; how a sibling ended only
/// decides whether its bytes count.
///
/// If the port itself fails, the completions can no longer be observed. The
/// operations that are left then keep their memory for the rest of the process.
pub(super) fn reap_all(port: &CompletionPort, mut in_flight: Vec<Pin<Box<OverlappedOp>>>) -> usize {
    let mut bytes = 0usize;
    while !in_flight.is_empty() {
        let batch = in_flight.len().min(COMPLETION_DRAIN_BATCH);
        let mut entries: Vec<OVERLAPPED_ENTRY> = vec![zeroed_entry(); batch];
        let mut removed: u32 = 0;
        // SAFETY: `port.handle()` is owned by `port` and lives for the
        // duration of the call; `entries` backs `batch` slots.
        #[allow(unsafe_code)]
        let ok = unsafe {
            GetQueuedCompletionStatusEx(
                port.handle(),
                entries.as_mut_ptr(),
                batch as u32,
                &raw mut removed,
                DRAIN_TIMEOUT_MS,
                FALSE,
            )
        };
        if ok == FALSE {
            let error = io::Error::last_os_error();
            tracing::warn!(
                outstanding = in_flight.len(),
                %error,
                "IOCP port failed while writes were pending",
            );
            std::mem::forget(in_flight);
            return bytes;
        }

        for entry in entries.iter().take(removed as usize) {
            let address = entry.lpOverlapped as usize;
            let Some(index) = in_flight.iter().position(|op| op.address() == address) else {
                continue;
            };
            // SAFETY: the address is the OVERLAPPED of an op that `in_flight`
            // still owns.
            #[allow(unsafe_code)]
            let internal = unsafe { (*entry.lpOverlapped).Internal };
            in_flight.swap_remove(index);
            // Only credit bytes for completions that landed without a fault.
            if internal == 0 {
                bytes += entry.dwNumberOfBytesTransferred as usize;
            }
        }
    }
    bytes
}

/// Translates an NTSTATUS from `OVERLAPPED::Internal` into its Win32 DOS error
/// code so a faulted overlapped completion surfaces the same `errno`/exit code
/// as an equivalent synchronous Win32 failure (and, in turn, the same
/// cross-platform mapping the standard and io_uring writers produce).
///
/// Delegates to `ntdll!RtlNtStatusToDosError`, the OS's own authoritative and
/// complete NTSTATUS -> Win32 table, rather than a hand-maintained subset. A
/// partial table left common disk faults - `STATUS_DISK_FULL` (0xC000007F),
/// `STATUS_ACCESS_DENIED` (0xC0000022), `STATUS_DEVICE_*` - falling through to
/// the raw NTSTATUS value, which is not a valid Win32 error and produces
/// exit-code/message divergence from the other writers.
fn ntstatus_to_dos_error(status: u32) -> u32 {
    // SAFETY: `RtlNtStatusToDosError` is a pure translation function in
    // ntdll.dll with no preconditions on `status`; any NTSTATUS (including
    // unrecognised ones, which map to ERROR_MR_MID_NOT_FOUND) is valid input.
    #[allow(unsafe_code)]
    unsafe {
        RtlNtStatusToDosError(status as i32)
    }
}

/// Constructs a zeroed `OVERLAPPED_ENTRY` for batch dequeues.
fn zeroed_entry() -> OVERLAPPED_ENTRY {
    // SAFETY: OVERLAPPED_ENTRY is plain-old-data and valid when zeroed.
    #[allow(unsafe_code)]
    unsafe {
        std::mem::zeroed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_OPERATION_ABORTED,
    };
    use windows_sys::Win32::System::IO::{OVERLAPPED, PostQueuedCompletionStatus};

    // Common NTSTATUS values overlapped file I/O can surface, paired with the
    // Win32 error code the other writers (standard/io_uring) and upstream
    // rsync produce for the same failure. Verifying the mapping goes through
    // `RtlNtStatusToDosError` guards against a regression back to the partial
    // hand table that leaked raw NTSTATUS values for common disk faults.
    #[test]
    fn ntstatus_maps_to_matching_win32_error() {
        // STATUS_END_OF_FILE -> ERROR_HANDLE_EOF (drain_completions relies on
        // this exact equality to raise UnexpectedEof).
        assert_eq!(ntstatus_to_dos_error(0xC000_0011), ERROR_HANDLE_EOF);
        // STATUS_DISK_FULL -> ERROR_DISK_FULL (112). The old partial table
        // fell through to the raw 0xC000_007F here, diverging from every
        // other writer's ENOSPC-equivalent exit code.
        assert_eq!(ntstatus_to_dos_error(0xC000_007F), ERROR_DISK_FULL);
        // STATUS_ACCESS_DENIED -> ERROR_ACCESS_DENIED (5).
        assert_eq!(ntstatus_to_dos_error(0xC000_0022), ERROR_ACCESS_DENIED);
        // STATUS_CANCELLED -> ERROR_OPERATION_ABORTED (995).
        assert_eq!(ntstatus_to_dos_error(0xC000_0120), ERROR_OPERATION_ABORTED);
    }

    // A faulted NTSTATUS must round-trip through io::Error as the mapped Win32
    // code, not the raw status, so callers observe the same errno as a
    // synchronous failure.
    #[test]
    fn faulted_status_round_trips_as_win32_errno() {
        let dos = ntstatus_to_dos_error(0xC000_007F);
        let err = io::Error::from_raw_os_error(dos as i32);
        assert_eq!(err.raw_os_error(), Some(ERROR_DISK_FULL as i32));
    }

    /// Queues the packet Windows would post for `overlapped`.
    fn post(port: &CompletionPort, bytes: u32, overlapped: *const OVERLAPPED) {
        // SAFETY: the port is alive for the call and only stores the pointer;
        // the test keeps the OVERLAPPED alive until the packet is reaped.
        #[allow(unsafe_code)]
        let ok =
            unsafe { PostQueuedCompletionStatus(port.handle(), bytes, 0, overlapped.cast_mut()) };
        assert_ne!(ok, FALSE, "post: {}", io::Error::last_os_error());
    }

    // An operation is freed when its own packet has arrived, not when as many
    // packets have arrived as there are operations. Otherwise a packet of
    // another operation would free a buffer that Windows still uses.
    #[test]
    fn reaping_matches_packets_by_address_and_counts_successes_only() {
        let port = CompletionPort::new(1).expect("create completion port");
        let other = OverlappedOp::new_write(0, b"other");
        let written = OverlappedOp::new_write(0, b"done");
        let mut failed = OverlappedOp::new_write(4, b"failed");
        // SAFETY: only a field is changed; the operation is not moved.
        #[allow(unsafe_code)]
        unsafe {
            (*failed.as_overlapped_ptr()).Internal = 0xC000_007F; // STATUS_DISK_FULL
        }
        post(&port, 5, &raw const other.overlapped);
        post(&port, 6, &raw const failed.overlapped);
        post(&port, 4, &raw const written.overlapped);

        let bytes = reap_all(&port, vec![written, failed]);

        assert_eq!(bytes, 4, "only the successful write of this batch counts");
    }
}
