//! Error categorization for delta transfer operations
//!
//! This module provides error types and categorization helpers to distinguish
//! between fatal errors (abort transfer), recoverable errors (skip file), and
//! data corruption risks.
//!
//! It also provides retry utilities for transient errors like EINTR (interrupted
//! system calls), matching upstream rsync's behavior.

use std::io::{self, Read, Seek, Write};
use std::path::PathBuf;

use thiserror::Error;

/// Error categories for delta transfer operations.
///
/// Delta transfer can encounter various error conditions that require different
/// handling strategies. This enum categorizes errors into:
///
/// - **Fatal**: Abort the entire transfer to prevent data loss
/// - **Recoverable**: Skip the current file but continue with others
/// - **DataCorruption**: Critical risk requiring immediate abort
#[derive(Debug, Error)]
pub enum DeltaTransferError {
    /// Fatal error that should abort the entire transfer.
    #[error("Fatal: {0}")]
    Fatal(#[from] DeltaFatalError),

    /// Recoverable error - skip file and continue.
    #[error("Recoverable: {0}")]
    Recoverable(#[from] DeltaRecoverableError),

    /// Data corruption risk - abort immediately.
    #[error("Data corruption risk: {0}")]
    DataCorruption(String),
}

/// Fatal errors that require aborting the entire transfer.
#[derive(Debug, Error)]
pub enum DeltaFatalError {
    /// Disk full - abort to prevent partial writes and data corruption.
    #[error("Disk full at {}{}", path.display(), bytes_needed.map_or_default(|b| format!(" ({b} bytes needed)")))]
    DiskFull {
        /// Path where disk full was detected.
        path: PathBuf,
        /// Number of bytes needed (if known).
        bytes_needed: Option<u64>,
    },

    /// Read-only filesystem - fatal because it affects all subsequent writes.
    #[error("Read-only filesystem at {}", path.display())]
    ReadOnlyFilesystem {
        /// Path where read-only filesystem was detected.
        path: PathBuf,
    },

    /// Wire protocol error indicating a fundamental communication failure.
    #[error("Protocol error: {message}")]
    ProtocolError {
        /// Description of the protocol error.
        message: String,
    },

    /// Other fatal I/O error that should abort the transfer.
    #[error("I/O error: {0}")]
    Io(#[source] io::Error),
}

/// Recoverable errors that allow skipping the current file.
#[derive(Debug, Error)]
pub enum DeltaRecoverableError {
    /// File disappeared between file-list generation and transfer.
    #[error("File not found: {}", path.display())]
    FileNotFound {
        /// Path to the missing file.
        path: PathBuf,
    },

    /// Permission denied on an individual file - skip and continue.
    #[error("Permission denied for {operation} on {}", path.display())]
    PermissionDenied {
        /// Path where permission was denied.
        path: PathBuf,
        /// Operation that was attempted (e.g., "open", "read", "write").
        operation: String,
    },

    /// Other I/O error affecting only the current file.
    #[error("I/O error on {}: {error}", path.display())]
    Io {
        /// Path where the error occurred.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        error: io::Error,
    },
}

/// Categorize an io::Error into DeltaTransferError.
///
/// This helper examines the ErrorKind to determine whether the error is
/// fatal (abort transfer) or recoverable (skip file and continue).
///
/// # Examples
///
/// ```ignore
/// use std::io;
/// use std::path::Path;
/// use transfer::error::categorize_io_error;
///
/// let path = Path::new("/tmp/file.txt");
///
/// // Disk full is fatal
/// let err = io::Error::from(io::ErrorKind::StorageFull);
/// let categorized = categorize_io_error(err, path, "write");
/// // assert!(matches!(categorized, DeltaTransferError::Fatal(_)));
///
/// // Permission denied is recoverable
/// let err = io::Error::from(io::ErrorKind::PermissionDenied);
/// let categorized = categorize_io_error(err, path, "open");
/// // assert!(matches!(categorized, DeltaTransferError::Recoverable(_)));
/// ```
pub fn categorize_io_error(
    err: io::Error,
    path: &std::path::Path,
    operation: &str,
) -> DeltaTransferError {
    use io::ErrorKind::{
        Interrupted, NotFound, PermissionDenied, ReadOnlyFilesystem, StorageFull, WouldBlock,
    };

    match err.kind() {
        WouldBlock | Interrupted => DeltaTransferError::Recoverable(DeltaRecoverableError::Io {
            path: path.to_path_buf(),
            error: err,
        }),

        NotFound => DeltaTransferError::Recoverable(DeltaRecoverableError::FileNotFound {
            path: path.to_path_buf(),
        }),
        PermissionDenied => {
            DeltaTransferError::Recoverable(DeltaRecoverableError::PermissionDenied {
                path: path.to_path_buf(),
                operation: operation.to_owned(),
            })
        }

        StorageFull => DeltaTransferError::Fatal(DeltaFatalError::DiskFull {
            path: path.to_path_buf(),
            bytes_needed: None,
        }),

        ReadOnlyFilesystem => DeltaTransferError::Fatal(DeltaFatalError::ReadOnlyFilesystem {
            path: path.to_path_buf(),
        }),

        _ => DeltaTransferError::Fatal(DeltaFatalError::Io(err)),
    }
}

/// Reads exactly `buf.len()` bytes, retrying on EINTR (interrupted system call).
///
/// This matches upstream rsync's behavior in `util1.c:344-346` (`safe_read()`) where reads are
/// retried immediately when interrupted by a signal.
///
/// # Upstream Reference
///
/// ```c
/// do {
///     n_chars = read(desc, ptr, len);
/// } while (n_chars < 0 && errno == EINTR);
/// ```
pub fn read_exact_retry<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<()> {
    let mut total_read = 0;
    while total_read < buf.len() {
        match reader.read(&mut buf[total_read..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => total_read += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes all bytes, retrying on `EINTR` (interrupted system call) and
/// `EAGAIN`/`EWOULDBLOCK` (transient back-pressure).
///
/// This matches upstream rsync's behavior in `fileio.c:67-72` (EINTR) and
/// `io.c::writefd_unbuffered` (EAGAIN via `select()`/`poll()`). When the
/// kernel reports a pipe buffer is temporarily full, yield the current thread
/// and retry instead of aborting the transfer.
///
/// # Upstream Reference
///
/// ```c
/// do {
///     ret = write(f, "", 1);
/// } while (ret < 0 && errno == EINTR);
/// ```
pub fn write_all_retry<W: Write>(writer: &mut W, buf: &[u8]) -> io::Result<()> {
    let mut total_written = 0;
    while total_written < buf.len() {
        match writer.write(&buf[total_written..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => total_written += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // EAGAIN/EWOULDBLOCK indicates a transient back-pressure
            // situation (kernel pipe buffer full). Yield and retry to match
            // upstream io.c::writefd_unbuffered's select/poll behaviour.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::yield_now();
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Seeks to a position, retrying on EINTR (interrupted system call).
pub fn seek_retry<S: Seek>(seeker: &mut S, pos: io::SeekFrom) -> io::Result<u64> {
    loop {
        match seeker.seek(pos) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Flushes a writer, retrying on EINTR (interrupted system call).
pub fn flush_retry<W: Write>(writer: &mut W) -> io::Result<()> {
    loop {
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Maps a fatal transfer failure onto the upstream `errcode.h` `RERR_*` value
/// that `exit_cleanup()` would have been called with at the failing site.
///
/// Upstream picks the code per call site (`exit_cleanup(RERR_FILEIO)` and
/// friends); oc carries one `io::Error` up the stack instead, so the class is
/// recovered here from the error's tag or `ErrorKind`. This lives in `transfer`,
/// below `core`, because both the client's `ExitCode::from_io_error` and the
/// server's `MSG_ERROR_EXIT` producer need the same answer, and the server half
/// runs inside this crate.
///
/// # Mapping Rules
///
/// - a tagged [`protocol::ProtocolViolation`] - `RERR_PROTOCOL` (2)
/// - a tagged [`protocol::SyntaxViolation`], a [`metadata::CopyAsError`] -
///   `RERR_SYNTAX` (1)
/// - a tagged [`crate::OptionsRejected`] - the code of its reason
/// - a tagged [`crate::VersionExchangeError`] - `RERR_STREAMIO` (12), whatever
///   the errno: the version exchange runs through io.c safe_write()/safe_read()
///   (io.c:407-411, io.c:362-364), not perform_io()'s `RERR_SOCKETIO` arm
/// - a failed commit-path backup or received-file close - `RERR_FILEIO` (11),
///   whatever the errno
/// - `NotFound`, `PermissionDenied`, `AlreadyExists` - `RERR_FILESELECT` (3)
/// - the connection-class kinds - `RERR_SOCKETIO` (10)
/// - `TimedOut` - `RERR_TIMEOUT` (30)
/// - `UnexpectedEof`, other `InvalidData` - `RERR_STREAMIO` (12)
/// - `Interrupted` - `RERR_SIGNAL` (20)
/// - `Unsupported` - `RERR_UNSUPPORTED` (4)
/// - everything else - `RERR_FILEIO` (11)
///
/// # Upstream Reference
///
/// - `errcode.h` - the `RERR_*` values.
/// - `rsync.c:956-959` - `finish_transfer()` answers a failed `make_backup()` with
///   `exit_cleanup(RERR_FILEIO)` whatever the errno was.
/// - `receiver.c:1454-1458` - `recv_files()` does the same for a failed `close()`.
#[must_use]
pub fn rerr_for_io_error(error: &io::Error) -> i32 {
    // upstream: errcode.h RERR_PROTOCOL=2 - a tagged protocol violation
    // outranks the generic InvalidData => RERR_STREAMIO mapping below.
    if error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::ProtocolViolation,
        >,
    ) {
        return 2;
    }

    // upstream: io.c:619-624 handle_kill_signal() - exit_cleanup(RERR_SIGNAL).
    if crate::shared::is_signal_shutdown(error) {
        return 20;
    }

    // upstream: errcode.h RERR_SYNTAX=1 - an option-usage refusal is tagged at
    // its call site, exactly as the protocol-violation class above; without the
    // tag it would fall through to the `_ => RERR_FILEIO` arm. A `--copy-as`
    // failure is one too (main.c:275-340 become_copy_as_user()).
    if error.get_ref().is_some_and(|inner| {
        inner.is::<protocol::SyntaxViolation>() || inner.is::<metadata::CopyAsError>()
    }) {
        return 1;
    }

    if let Some(refusal) = crate::OptionsRejected::of(error) {
        return refusal.exit_code();
    }

    // upstream: io.c:407-411 safe_write() / io.c:362-364 safe_read() - before
    // buffered I/O starts, a failed version write or read is RERR_STREAMIO, so
    // a BrokenPipe must not reach the connection-class RERR_SOCKETIO arm.
    if crate::VersionExchangeError::of(error).is_some() {
        return 12;
    }

    // upstream: errcode.h RERR_MALLOC=22 - my_alloc() refusing a request at
    // --max-alloc (util2.c:75-80) is tagged at its call site; without the tag
    // the OutOfMemory kind would fall through to RERR_FILEIO.
    if error.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::MallocFailure,
        >,
    ) {
        return 22;
    }

    // upstream: main.c:871-875 get_local_name() - a failed mkdir of the
    // destination root is `exit_cleanup(RERR_FILEIO)` whatever the errno; the
    // usual EACCES would otherwise grade RERR_FILESELECT below.
    if crate::receiver::DestRootMkdirError::of(error).is_some() {
        return 11;
    }
    // upstream: main.c get_local_name() - an existing destination that is not a
    // directory ends the run with the refusal's own code.
    if let Some(conflict) = engine::local_copy::DestinationConflict::of(error) {
        return conflict.exit_code();
    }
    // upstream: main.c:847-852 and :919-923 - a destination that cannot be
    // stat()ed for any reason but its absence, or whose parent cannot be
    // entered, is `exit_cleanup(RERR_FILESELECT)`.
    if crate::receiver::DestRootSelectError::of(error).is_some() {
        return 3;
    }
    // upstream: flist.c:2876-2880 - a `--files-from` source argument that
    // cannot be entered is `exit_cleanup(RERR_FILESELECT)` whatever the errno.
    if crate::generator::FilesFromBaseError::of(error).is_some() {
        return 3;
    }
    // upstream: io.c:1031-1037 perform_io() - a failed write of the peer's
    // stream is `exit_cleanup(RERR_SOCKETIO)` whatever the errno.
    if crate::PeerWriteError::of(error).is_some() {
        return 10;
    }

    // upstream: rsync.c:956-959 - a denied backup must not be graded by `ErrorKind`
    // like the per-file open failures below. Without this arm the usual `EACCES`
    // reaches the `PermissionDenied => RERR_FILESELECT` arm and reports 3.
    // upstream: receiver.c:1454-1458 - a failed close of the received file is
    // `exit_cleanup(RERR_FILEIO)` whatever the errno, too, and so are the
    // append seek, a write of received data and the --fsync
    // (receiver.c:572-575, 690-692, 714-716).
    if matches!(
        crate::temp_guard::CommitDisposition::of(error),
        crate::temp_guard::CommitDisposition::Abort(_)
    ) {
        return 11;
    }

    match error.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::PermissionDenied
        | io::ErrorKind::AlreadyExists => 3,

        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::AddrInUse
        | io::ErrorKind::AddrNotAvailable
        | io::ErrorKind::NotConnected => 10,

        io::ErrorKind::TimedOut => 30,

        io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData => 12,

        io::ErrorKind::Interrupted => 20,

        io::ErrorKind::Unsupported => 4,

        _ => 11,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// upstream: main.c:835-846 exits RERR_FILESELECT, :866-869 RERR_SYNTAX.
    #[test]
    fn an_occupied_destination_exits_with_its_own_code() {
        use engine::local_copy::DestinationConflict;
        for (file_total, lone_directory, trailing_slash, code) in
            [(2, false, true, 3), (1, true, true, 3), (1, false, true, 1)]
        {
            let conflict =
                DestinationConflict::over_non_directory(file_total, lone_directory, trailing_slash)
                    .expect("refused");
            assert_eq!(rerr_for_io_error(&conflict.into()), code);
        }
        assert!(DestinationConflict::over_non_directory(1, false, false).is_none());
    }

    #[test]
    fn categorize_disk_full_as_fatal() {
        let err = io::Error::from(io::ErrorKind::StorageFull);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "write");

        match categorized {
            DeltaTransferError::Fatal(DeltaFatalError::DiskFull { path: p, .. }) => {
                assert_eq!(p, path);
            }
            _ => panic!("Expected fatal disk full error"),
        }
    }

    #[test]
    fn categorize_permission_denied_as_recoverable() {
        let err = io::Error::from(io::ErrorKind::PermissionDenied);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "open");

        match categorized {
            DeltaTransferError::Recoverable(DeltaRecoverableError::PermissionDenied {
                path: p,
                operation: op,
            }) => {
                assert_eq!(p, path);
                assert_eq!(op, "open");
            }
            _ => panic!("Expected recoverable permission denied error"),
        }
    }

    #[test]
    fn categorize_not_found_as_recoverable() {
        let err = io::Error::from(io::ErrorKind::NotFound);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "open");

        match categorized {
            DeltaTransferError::Recoverable(DeltaRecoverableError::FileNotFound { path: p }) => {
                assert_eq!(p, path);
            }
            _ => panic!("Expected recoverable file not found error"),
        }
    }

    #[test]
    fn categorize_readonly_filesystem_as_fatal() {
        let err = io::Error::from(io::ErrorKind::ReadOnlyFilesystem);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "write");

        match categorized {
            DeltaTransferError::Fatal(DeltaFatalError::ReadOnlyFilesystem { path: p }) => {
                assert_eq!(p, path);
            }
            _ => panic!("Expected fatal read-only filesystem error"),
        }
    }

    #[test]
    fn categorize_interrupted_as_recoverable() {
        let err = io::Error::from(io::ErrorKind::Interrupted);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "read");

        assert!(matches!(
            categorized,
            DeltaTransferError::Recoverable(DeltaRecoverableError::Io { .. })
        ));
    }

    #[test]
    fn categorize_would_block_as_recoverable() {
        let err = io::Error::from(io::ErrorKind::WouldBlock);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "read");

        assert!(matches!(
            categorized,
            DeltaTransferError::Recoverable(DeltaRecoverableError::Io { .. })
        ));
    }

    #[test]
    fn categorize_unknown_error_as_fatal() {
        let err = io::Error::from(io::ErrorKind::Other);
        let path = Path::new("/tmp/test.txt");

        let categorized = categorize_io_error(err, path, "write");

        assert!(matches!(
            categorized,
            DeltaTransferError::Fatal(DeltaFatalError::Io(_))
        ));
    }

    #[test]
    fn display_disk_full_error() {
        let err = DeltaFatalError::DiskFull {
            path: PathBuf::from("/tmp/test.txt"),
            bytes_needed: Some(1024),
        };

        let s = format!("{err}");
        assert!(s.contains("Disk full"));
        assert!(s.contains("/tmp/test.txt"));
        assert!(s.contains("1024"));
    }

    #[test]
    fn display_permission_denied_error() {
        let err = DeltaRecoverableError::PermissionDenied {
            path: PathBuf::from("/tmp/test.txt"),
            operation: "open".to_owned(),
        };

        let s = format!("{err}");
        assert!(s.contains("Permission denied"));
        assert!(s.contains("open"));
        assert!(s.contains("/tmp/test.txt"));
    }

    #[test]
    fn read_exact_retry_succeeds_on_normal_read() {
        let data = b"hello world";
        let mut cursor = std::io::Cursor::new(data);
        let mut buf = [0u8; 11];

        read_exact_retry(&mut cursor, &mut buf).unwrap();
        assert_eq!(&buf, b"hello world");
    }

    #[test]
    fn read_exact_retry_handles_partial_reads() {
        struct ChunkyReader {
            data: &'static [u8],
            pos: usize,
            chunk_size: usize,
        }

        impl Read for ChunkyReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let remaining = self.data.len() - self.pos;
                let to_read = remaining.min(self.chunk_size).min(buf.len());
                buf[..to_read].copy_from_slice(&self.data[self.pos..self.pos + to_read]);
                self.pos += to_read;
                Ok(to_read)
            }
        }

        let mut reader = ChunkyReader {
            data: b"hello world",
            pos: 0,
            chunk_size: 3,
        };
        let mut buf = [0u8; 11];

        read_exact_retry(&mut reader, &mut buf).unwrap();
        assert_eq!(&buf, b"hello world");
    }

    #[test]
    fn read_exact_retry_returns_eof_on_short_read() {
        let data = b"short";
        let mut cursor = std::io::Cursor::new(data);
        let mut buf = [0u8; 10];

        let result = read_exact_retry(&mut cursor, &mut buf);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn write_all_retry_succeeds_on_normal_write() {
        let mut buf = Vec::new();
        write_all_retry(&mut buf, b"hello world").unwrap();
        assert_eq!(&buf, b"hello world");
    }

    #[test]
    fn write_all_retry_handles_wouldblock() {
        // Mirrors the upstream io.c::writefd_unbuffered behaviour: a single
        // EAGAIN must not abort the transfer. The writer reports WouldBlock
        // on the first call, then accepts all bytes on the second.
        struct FlakyWriter {
            inner: Vec<u8>,
            blocked: bool,
        }

        impl Write for FlakyWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if !self.blocked {
                    self.blocked = true;
                    return Err(io::Error::from(io::ErrorKind::WouldBlock));
                }
                self.inner.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = FlakyWriter {
            inner: Vec::new(),
            blocked: false,
        };
        write_all_retry(&mut writer, b"hello world").expect("retry survives WouldBlock");
        assert_eq!(&writer.inner, b"hello world");
    }

    #[test]
    fn seek_retry_succeeds() {
        let data = b"hello world";
        let mut cursor = std::io::Cursor::new(data);

        let pos = seek_retry(&mut cursor, io::SeekFrom::Start(6)).unwrap();
        assert_eq!(pos, 6);

        let mut buf = [0u8; 5];
        cursor.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"world");
    }

    #[test]
    fn flush_retry_succeeds() {
        let mut buf = Vec::new();
        buf.write_all(b"test").unwrap();
        flush_retry(&mut buf).unwrap();
    }

    /// A failed close of the received file is RERR_FILEIO whatever its errno.
    ///
    /// Without the tag an `EACCES` or `ENOENT` from `close(2)` would grade as
    /// `RERR_FILESELECT` (3) by `ErrorKind`; upstream exits 11 unconditionally.
    ///
    /// upstream: receiver.c:1454-1458 - `exit_cleanup(RERR_FILEIO)`.
    #[cfg(unix)]
    #[test]
    fn a_failed_received_file_close_is_rerr_fileio_whatever_the_errno() {
        for errno in [
            fast_io::errno::EIO,
            fast_io::errno::ENOSPC,
            fast_io::errno::EACCES,
        ] {
            let error = crate::temp_guard::attach_commit_op(
                crate::temp_guard::CommitOp::Close,
                Path::new("/dest/.f.XXXXXX"),
                io::Error::from_raw_os_error(errno),
            );
            assert_eq!(rerr_for_io_error(&error), 11, "errno {errno}");
        }
        assert_eq!(
            rerr_for_io_error(&io::Error::from_raw_os_error(fast_io::errno::EACCES)),
            3,
            "the untagged errno keeps its own class"
        );
    }
}
