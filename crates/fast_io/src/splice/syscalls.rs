//! Low-level `splice(2)` / `vmsplice(2)` syscall wrappers and transfer helpers.

#[cfg(target_os = "linux")]
use super::probe::is_splice_available;
#[cfg(target_os = "linux")]
use super::{DEFAULT_PIPE_CAPACITY, SPLICE_CHUNK_SIZE, SPLICE_THRESHOLD, SplicePipe};
#[cfg(target_os = "linux")]
use rustix::pipe::SpliceFlags;
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};

/// Transfers data from a socket to a file using `splice(2)` with a pipe intermediary.
///
/// The transfer path is: `socket_fd -> pipe -> file_fd`, keeping data in kernel
/// pages without copying through userspace.
///
/// # Arguments
///
/// * `socket_fd` - Source file descriptor (must be a socket or pipe)
/// * `file_fd` - Destination file descriptor (must support `splice` as output,
///   i.e., a regular file or pipe)
/// * `len` - Number of bytes to transfer
///
/// # Returns
///
/// The number of bytes actually transferred. May be less than `len` if the
/// source reaches EOF or the socket is closed.
///
/// # Errors
///
/// Returns an error if:
/// - `splice` is not supported on this platform (`ErrorKind::Unsupported`)
/// - `splice` is blocked by seccomp or returns `ENOSYS`/`EINVAL`
/// - Pipe creation fails
/// - An I/O error occurs during transfer
///
/// Callers should fall back to standard read/write on any error.
///
/// # Platform Support
///
/// - **Linux**: Full implementation using `splice(2)` with pipe intermediary
/// - **Other platforms**: Always returns `Unsupported` error
#[cfg(target_os = "linux")]
pub fn try_splice_to_file(
    socket_fd: impl AsFd,
    file_fd: impl AsFd,
    len: usize,
) -> std::io::Result<usize> {
    use std::io;

    if !is_splice_available() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "splice not available on this kernel",
        ));
    }

    let pipe = SplicePipe::with_capacity(DEFAULT_PIPE_CAPACITY)?;
    splice_fd_to_file_via_pipe(&pipe, socket_fd.as_fd(), file_fd.as_fd(), len)
}

/// Drives the two-phase splice loop: source fd -> pipe -> dest fd.
///
/// Handles EINTR by retrying the interrupted syscall. Handles short splices
/// by looping until the requested bytes are drained from the pipe.
///
/// This is the shared core used by both [`try_splice_to_file`] and
/// [`SplicePipe::splice_to_file`].
#[cfg(target_os = "linux")]
pub(super) fn splice_fd_to_file_via_pipe(
    pipe: &SplicePipe,
    source_fd: BorrowedFd<'_>,
    dest_fd: BorrowedFd<'_>,
    len: usize,
) -> std::io::Result<usize> {
    let mut total: usize = 0;
    let mut remaining = len;

    while remaining > 0 {
        let chunk = remaining.min(SPLICE_CHUNK_SIZE);

        // Phase 1: splice from source into the pipe write end, at the source's
        // current file position.
        let spliced_in = loop {
            match rustix::pipe::splice(
                source_fd,
                None,
                pipe.write_fd(),
                None,
                chunk,
                splice_flags(),
            ) {
                Ok(n) => break n,
                Err(rustix::io::Errno::INTR) => continue,
                // A partial transfer reports what was moved; the caller sees
                // the short count instead of the error.
                Err(_) if total > 0 => return Ok(total),
                Err(errno) => return Err(errno.into()),
            }
        };

        if spliced_in == 0 {
            break; // EOF on source
        }

        // Phase 2: splice from the pipe read end into the file. Must drain
        // exactly `spliced_in` bytes to avoid a pipe deadlock.
        drain_pipe_to_fd(pipe, dest_fd, spliced_in)?;

        total += spliced_in;
        remaining -= spliced_in;
    }

    Ok(total)
}

/// `SPLICE_F_MOVE | SPLICE_F_MORE`: move pages where possible and hint that
/// more data follows within this transfer.
#[cfg(target_os = "linux")]
fn splice_flags() -> SpliceFlags {
    SpliceFlags::MOVE | SpliceFlags::MORE
}

/// Drains `len` bytes from the pipe read end into `dest_fd` via `splice(2)`.
///
/// Handles EINTR by retrying. Returns an error if the pipe produces zero
/// bytes (unexpected EOF on the pipe).
#[cfg(target_os = "linux")]
fn drain_pipe_to_fd(pipe: &SplicePipe, dest_fd: BorrowedFd<'_>, len: usize) -> std::io::Result<()> {
    let mut pipe_remaining = len;

    while pipe_remaining > 0 {
        match rustix::pipe::splice(
            pipe.read_fd(),
            None,
            dest_fd,
            None,
            pipe_remaining,
            splice_flags(),
        ) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "splice to file returned 0 bytes",
                ));
            }
            Ok(n) => pipe_remaining -= n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(errno) => return Err(errno.into()),
        }
    }

    Ok(())
}

/// Moves `buf` into the pipe with `vmsplice(2)` and drains it into `dest_fd`,
/// chunk by chunk.
///
/// Shared core of [`try_vmsplice_to_file`] and [`SplicePipe::vmsplice_to_file`].
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(super) fn vmsplice_buffer_via_pipe(
    pipe: &SplicePipe,
    buf: &[u8],
    dest_fd: BorrowedFd<'_>,
) -> std::io::Result<usize> {
    let mut total: usize = 0;

    while total < buf.len() {
        let chunk = &buf[total..buf.len().min(total + SPLICE_CHUNK_SIZE)];
        let slices = [rustix::pipe::IoSliceRaw::from_slice(chunk)];

        let vspliced = loop {
            // SAFETY: `fd` is the pipe's write end, as rustix requires for an
            // immutable slice, and no SPLICE_F_GIFT is passed. The kernel
            // references the pages of `chunk`, which `buf` keeps borrowed and
            // unmodified until `drain_pipe_to_fd` below has consumed them.
            match unsafe { rustix::pipe::vmsplice(pipe.write_fd(), &slices, SpliceFlags::MORE) } {
                Ok(n) => break n,
                Err(rustix::io::Errno::INTR) => continue,
                Err(errno) => return Err(errno.into()),
            }
        };

        if vspliced == 0 {
            break;
        }

        // The kernel holds a reference to the buffer pages until the pipe
        // consumer reads them, so drain exactly `vspliced` bytes now.
        drain_pipe_to_fd(pipe, dest_fd, vspliced)?;
        total += vspliced;
    }

    Ok(total)
}

/// Transfers a userspace buffer to a file using `vmsplice(2)` + `splice(2)`.
///
/// The transfer path is: `buffer -> vmsplice -> pipe -> splice -> file_fd`,
/// avoiding a userspace-to-kernel copy for the buffer contents. The kernel
/// references the buffer pages directly via `vmsplice(2)` and then moves
/// them to the destination file via `splice(2)`.
///
/// # Arguments
///
/// * `buf` - Source buffer to transfer. Must remain valid and unmodified until
///   this function returns (the kernel references the pages in-flight).
/// * `file_fd` - Destination file descriptor (must be a regular file or pipe)
///
/// # Returns
///
/// The number of bytes actually transferred.
///
/// # Errors
///
/// Returns an error if:
/// - `splice`/`vmsplice` is not supported on this platform (`ErrorKind::Unsupported`)
/// - Pipe creation fails
/// - An I/O error occurs during transfer
///
/// # Platform Support
///
/// - **Linux 2.6.17+**: Full implementation using `vmsplice(2)` + `splice(2)`
/// - **Other platforms**: Always returns `Unsupported` error
#[cfg(target_os = "linux")]
pub fn try_vmsplice_to_file(buf: &[u8], file_fd: impl AsFd) -> std::io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }

    if !is_splice_available() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "splice/vmsplice not available on this kernel",
        ));
    }

    let pipe = SplicePipe::with_capacity(DEFAULT_PIPE_CAPACITY)?;
    vmsplice_buffer_via_pipe(&pipe, buf, file_fd.as_fd())
}

/// Stub for non-Linux platforms - always returns `Unsupported`.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn try_vmsplice_to_file(_buf: &[u8], _file_fd: impl AsFd) -> std::io::Result<usize> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "vmsplice is only available on Linux",
    ))
}

/// Stub for non-Linux platforms - always returns `Unsupported`.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn try_splice_to_file(
    _socket_fd: impl AsFd,
    _file_fd: impl AsFd,
    _len: usize,
) -> std::io::Result<usize> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "splice is only available on Linux",
    ))
}

/// Receives data from a raw file descriptor to a file, using `splice(2)` when available.
///
/// This is the receive-direction counterpart to [`crate::sendfile::send_file_to_fd`].
/// It selects the best transfer mechanism based on the platform and transfer size:
///
/// - **Linux, length >= 64KB**: Tries `splice(2)` for zero-copy transfer.
///   On failure (EINVAL, unsupported filesystem, etc.), falls back to `read`/`write`.
/// - **Linux, length < 64KB**: Uses buffered `read`/`write` directly.
/// - **Other unix platforms**: Uses buffered `read`/`write`.
///
/// # Arguments
///
/// * `source_fd` - Source file descriptor (typically a socket or pipe)
/// * `dest_fd` - Destination file descriptor (typically a regular file)
/// * `length` - Number of bytes to transfer
///
/// # Returns
///
/// The number of bytes actually transferred. May be less than `length` if the
/// source reaches EOF.
///
/// # Errors
///
/// Returns an error if both the optimized path and the fallback fail.
///
/// # Example
///
/// ```no_run
/// # #[cfg(unix)]
/// # {
/// use std::fs::File;
/// use std::net::TcpStream;
/// use fast_io::splice::recv_fd_to_file;
///
/// let socket = TcpStream::connect("127.0.0.1:8080").unwrap();
/// let file = File::create("output.bin").unwrap();
/// let received = recv_fd_to_file(&socket, &file, 1024 * 1024).unwrap();
/// println!("Received {} bytes", received);
/// # }
/// ```
#[cfg(target_os = "linux")]
pub fn recv_fd_to_file(
    source_fd: impl AsFd,
    dest_fd: impl AsFd,
    length: u64,
) -> std::io::Result<u64> {
    let (source_fd, dest_fd) = (source_fd.as_fd(), dest_fd.as_fd());
    if length >= SPLICE_THRESHOLD
        && let Ok(n) = try_splice_to_file(source_fd, dest_fd, length as usize)
    {
        return Ok(n as u64);
    }
    copy_fd_to_fd(source_fd, dest_fd, length)
}

/// Non-Linux unix: buffered `read`/`write` only.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn recv_fd_to_file(
    source_fd: impl AsFd,
    dest_fd: impl AsFd,
    length: u64,
) -> std::io::Result<u64> {
    copy_fd_to_fd(source_fd.as_fd(), dest_fd.as_fd(), length)
}

/// Buffered `read`/`write` fallback for fd-to-fd transfer.
///
/// Reads from `source_fd` and writes to `dest_fd` using a 256KB userspace buffer,
/// handling partial reads and writes. Used when `splice(2)` is unavailable or fails.
///
/// # Arguments
///
/// * `source_fd` - Source file descriptor to read from
/// * `dest_fd` - Destination file descriptor to write to
/// * `length` - Maximum number of bytes to transfer
///
/// # Returns
///
/// The number of bytes actually transferred. Returns early on EOF.
#[cfg(unix)]
pub(super) fn copy_fd_to_fd(
    source_fd: BorrowedFd<'_>,
    dest_fd: BorrowedFd<'_>,
    length: u64,
) -> std::io::Result<u64> {
    const BUF_SIZE: usize = 256 * 1024;
    let mut buf = vec![0u8; BUF_SIZE];
    let mut total: u64 = 0;
    let mut remaining = length;

    while remaining > 0 {
        let to_read = usize::try_from(remaining).map_or(BUF_SIZE, |r| r.min(BUF_SIZE));
        let bytes_read = rustix::io::read(source_fd, &mut buf[..to_read])?;
        if bytes_read == 0 {
            break; // EOF
        }

        let mut written = 0;
        while written < bytes_read {
            written += rustix::io::write(dest_fd, &buf[written..bytes_read])?;
        }

        total += bytes_read as u64;
        remaining -= bytes_read as u64;
    }

    Ok(total)
}
