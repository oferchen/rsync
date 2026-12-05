//! Non-blocking exclusive byte-range locks on an open file.
//!
//! The daemon claims `max connections` slots with these locks, as upstream
//! does with `fcntl(F_SETLK)` (util1.c:712-723 `lock_range()`). Every form is
//! released when the file closes, including when the owning process dies.
//!
//! - Linux: an open file description lock (`F_OFD_SETLK`). Upstream's
//!   `F_SETLK` lock belongs to the process, which is enough there because
//!   upstream forks a process per connection; oc serves connections on
//!   threads, so a per-process lock would not exclude a sibling thread. An
//!   OFD lock belongs to the open file instead: two opens in one process
//!   conflict, and OFD and `F_SETLK` locks conflict with each other, so an
//!   upstream daemon sharing the lock file is still excluded.
//! - Other Unix systems: `F_SETLK`, exactly as upstream (util1.c:722).
//! - Windows: `LockFileEx`, whose lock belongs to the file handle, so two
//!   handles in one process contend like two processes.
//!
//! Elsewhere
//! [`try_lock_exclusive_range`](crate::range_lock::try_lock_exclusive_range)
//! returns `ErrorKind::Unsupported`.

use std::fs::File;
use std::io;

/// Tries to take an exclusive lock on `len` bytes of `file` starting at `offset`.
///
/// Returns `Ok(true)` when the range is now locked through this open file and
/// `Ok(false)` when another lock already covers part of it. The lock lasts
/// until `file` is closed. The range may lie beyond the end of the file. A
/// request interrupted by a signal is retried.
///
/// upstream: util1.c:712-723 `lock_range()` - `F_WRLCK` over `SEEK_SET`,
/// `offset`, `len`; a held range fails with `EACCES` or `EAGAIN`.
///
/// # Errors
///
/// Returns [`io::ErrorKind::InvalidInput`] when `offset` or `len` does not fit
/// an `off_t`, or the `fcntl(2)` error.
#[cfg(unix)]
pub fn try_lock_exclusive_range(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, fcntl};

    let to_off = |value: u64| {
        libc::off_t::try_from(value)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "lock range exceeds off_t"))
    };
    let lock = libc::flock {
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: to_off(offset)?,
        l_len: to_off(len)?,
        l_pid: 0,
    };
    loop {
        #[cfg(target_os = "linux")]
        let request = FcntlArg::F_OFD_SETLK(&lock);
        #[cfg(not(target_os = "linux"))]
        let request = FcntlArg::F_SETLK(&lock);
        match fcntl(file, request) {
            Ok(_) => return Ok(true),
            Err(Errno::EACCES | Errno::EAGAIN) => return Ok(false),
            Err(Errno::EINTR) => {}
            Err(errno) => return Err(errno.into()),
        }
    }
}

/// Tries to take an exclusive lock on `len` bytes of `file` starting at `offset`.
///
/// Returns `Ok(true)` when the range is now locked through this handle and
/// `Ok(false)` when another handle already holds an overlapping lock. The lock
/// lasts until `file` is closed. The range may lie beyond the end of the file.
///
/// `file` must be opened for synchronous I/O, as `std::fs::File` is, so the
/// call never pends.
#[cfg(windows)]
pub fn try_lock_exclusive_range(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

    let mut overlapped = OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: offset as u32,
                OffsetHigh: (offset >> 32) as u32,
            },
        },
        ..Default::default()
    };
    // SAFETY: the handle is owned by `file`, which outlives the call.
    // `overlapped` is a live, initialised OVERLAPPED that only carries the
    // range offset; the handle is synchronous, so LockFileEx completes before
    // returning and keeps no pointer to it. No safe wrapper exists: std and
    // fs2 lock whole files only.
    #[allow(unsafe_code)]
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            len as u32,
            (len >> 32) as u32,
            &raw mut overlapped,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Unsupported outside Unix and Windows; see the module documentation.
#[cfg(not(any(unix, windows)))]
pub fn try_lock_exclusive_range(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    let _ = (file, offset, len);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "byte-range locks are not supported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    fn open(path: &std::path::Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    /// Two opens of one lock file in one process must exclude each other: the
    /// daemon serves connections on threads, so a lock that only excluded
    /// other processes would let two connections claim the same slot.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_held_range_refuses_a_second_handle_until_the_first_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let first = open(&path);
        let second = open(&path);

        assert!(try_lock_exclusive_range(&first, 4, 4).unwrap());
        assert!(!try_lock_exclusive_range(&second, 4, 4).unwrap());
        assert!(
            try_lock_exclusive_range(&second, 8, 4).unwrap(),
            "an adjacent slot is independent"
        );

        drop(first);
        assert!(try_lock_exclusive_range(&second, 4, 4).unwrap());
    }

    /// The thread case on Linux: a slot held by one connection thread refuses
    /// the claim another thread makes through its own open of the file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_slot_held_on_one_thread_refuses_a_claim_from_another() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let holder = open(&path);
        assert!(try_lock_exclusive_range(&holder, 0, 4).unwrap());

        let claim = std::thread::spawn(move || {
            let second = open(&path);
            (
                try_lock_exclusive_range(&second, 0, 4).unwrap(),
                try_lock_exclusive_range(&second, 4, 4).unwrap(),
            )
        })
        .join()
        .unwrap();
        assert_eq!(
            claim,
            (false, true),
            "the held slot refuses the other thread; the next slot is free"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_range_past_the_end_of_an_empty_file_locks() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir.path().join("lock"));
        assert!(try_lock_exclusive_range(&file, 1 << 33, 4).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn an_offset_beyond_off_t_is_invalid_input() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir.path().join("lock"));
        let err = try_lock_exclusive_range(&file, u64::MAX, 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[cfg(not(any(unix, windows)))]
    #[test]
    fn other_platforms_report_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let file = open(&dir.path().join("lock"));
        let err = try_lock_exclusive_range(&file, 0, 4).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
