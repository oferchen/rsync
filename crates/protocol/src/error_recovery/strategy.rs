//! Error classification, retry logic, and recovery strategy selection.
//!
//! Deviation from upstream: upstream has no equivalent policy layer; these
//! functions are oc-only.

use std::io;

use super::{ErrorSeverity, PartialTransferState, RecoveryAction, TransferError};

/// Classifies an I/O error into a severity level.
///
/// Decides whether an error should abort the transfer, be retried, or skip the file.
///
/// # Examples
///
/// ```
/// use protocol::error_recovery::{classify_error, ErrorSeverity};
/// use std::io;
///
/// let err = io::Error::from(io::ErrorKind::PermissionDenied);
/// assert_eq!(classify_error(err), ErrorSeverity::Recoverable);
///
/// let err = io::Error::from(io::ErrorKind::ConnectionReset);
/// assert_eq!(classify_error(err), ErrorSeverity::Fatal);
/// ```
#[must_use]
pub fn classify_error(error: io::Error) -> ErrorSeverity {
    use io::ErrorKind::{
        AddrInUse, AddrNotAvailable, AlreadyExists, BrokenPipe, ConnectionAborted,
        ConnectionRefused, ConnectionReset, Interrupted, InvalidData, InvalidInput, NotConnected,
        NotFound, PermissionDenied, ReadOnlyFilesystem, StorageFull, TimedOut, UnexpectedEof,
        WouldBlock,
    };

    match error.kind() {
        Interrupted | WouldBlock => ErrorSeverity::Transient,

        NotFound | PermissionDenied | AlreadyExists | InvalidInput => ErrorSeverity::Recoverable,

        UnexpectedEof | InvalidData | ConnectionRefused | ConnectionReset | ConnectionAborted
        | BrokenPipe | AddrInUse | AddrNotAvailable | NotConnected | TimedOut
        | ReadOnlyFilesystem | StorageFull => ErrorSeverity::Fatal,

        // Unknown kinds default to Fatal so unexpected conditions abort rather than silently
        // skip.
        _ => ErrorSeverity::Fatal,
    }
}

/// Determines if a transfer error should be retried.
///
/// Considers the error type, the number of attempts already made, and the retry limit.
/// Upstream rsync has no retry loop; this is oc-only policy.
///
/// # Arguments
///
/// * `error` - The transfer error that occurred
/// * `attempt` - The current attempt number (1-based)
/// * `max_retries` - Maximum number of retries allowed
///
/// # Examples
///
/// ```
/// use protocol::error_recovery::{TransferError, should_retry};
///
/// // Transient errors should be retried
/// let err = TransferError::Timeout;
/// assert!(should_retry(&err, 1, 3));
/// assert!(should_retry(&err, 2, 3));
/// assert!(!should_retry(&err, 3, 3)); // Exceeded max retries
///
/// // Fatal errors should not be retried
/// let err = TransferError::DiskFull;
/// assert!(!should_retry(&err, 1, 3));
/// ```
#[must_use]
pub fn should_retry(error: &TransferError, attempt: u32, max_retries: u32) -> bool {
    if attempt >= max_retries {
        return false;
    }

    match error {
        TransferError::Timeout
        | TransferError::ConnectionLost
        | TransferError::Interrupted
        | TransferError::Io(
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut,
        ) => true,

        TransferError::DiskFull
        | TransferError::ProtocolMismatch
        | TransferError::ChecksumMismatch
        | TransferError::PermissionDenied => false,

        TransferError::Io(kind) => {
            matches!(kind, io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock)
        }
    }
}

/// Determines the appropriate recovery action for a transfer error.
///
/// Considers both the error type and whether a resumable partial transfer exists.
///
/// # Examples
///
/// ```
/// use protocol::error_recovery::{TransferError, PartialTransferState, RecoveryAction, determine_recovery};
/// use std::path::PathBuf;
///
/// // Timeout with partial transfer - should resume
/// let error = TransferError::Timeout;
/// let partial = PartialTransferState::new(PathBuf::from("/tmp/file.txt"), 1024, 2048, None);
/// assert_eq!(determine_recovery(&error, Some(&partial)), RecoveryAction::ResumeFrom(1024));
///
/// // Permission denied - skip the file
/// let error = TransferError::PermissionDenied;
/// assert_eq!(determine_recovery(&error, None), RecoveryAction::Skip);
///
/// // Disk full - abort immediately
/// let error = TransferError::DiskFull;
/// assert_eq!(determine_recovery(&error, None), RecoveryAction::Abort);
/// ```
#[must_use]
pub fn determine_recovery(
    error: &TransferError,
    partial: Option<&PartialTransferState>,
) -> RecoveryAction {
    match error {
        TransferError::DiskFull | TransferError::ProtocolMismatch => RecoveryAction::Abort,

        TransferError::ChecksumMismatch => RecoveryAction::Retry,

        TransferError::PermissionDenied => RecoveryAction::Skip,

        // Transient failures prefer resuming from the partial offset when one exists; without
        // a resumable partial, fall back to a full retry.
        TransferError::Timeout | TransferError::ConnectionLost | TransferError::Interrupted => {
            if let Some(state) = partial {
                if state.is_resumable() {
                    RecoveryAction::ResumeFrom(state.bytes_received)
                } else {
                    RecoveryAction::Retry
                }
            } else {
                RecoveryAction::Retry
            }
        }

        TransferError::Io(kind) => match kind {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => RecoveryAction::Skip,
            io::ErrorKind::StorageFull => RecoveryAction::Abort,
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => {
                if let Some(state) = partial {
                    if state.is_resumable() {
                        RecoveryAction::ResumeFrom(state.bytes_received)
                    } else {
                        RecoveryAction::Retry
                    }
                } else {
                    RecoveryAction::Retry
                }
            }
            _ => RecoveryAction::Abort,
        },
    }
}
