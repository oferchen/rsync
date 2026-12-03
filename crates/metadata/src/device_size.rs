//! Portable readable-size probing for `--copy-devices`.
//!
//! Mirrors upstream rsync's `flist.c:get_device_size()`, which is an
//! `lseek(fd, 0, SEEK_END)`. That returns the block-device byte length on Linux
//! but `0` on macOS/BSD, where raw block devices are not seekable. On Apple
//! targets we fall back to the `DKIOCGETBLOCKSIZE`/`DKIOCGETBLOCKCOUNT` ioctls
//! (`<sys/disk.h>`) to recover the real size, so `--copy-devices` streams the
//! full device contents there too.
//!
//! Character devices (and any device that reports neither a seek length nor a
//! block count) yield `0`, matching upstream: their length is unknown/infinite
//! and rsync streams zero bytes rather than reading forever.

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::path::Path;

/// Returns the readable byte length of the block/char device at `path`.
///
/// Opens the device read-only and probes its size via `lseek(SEEK_END)`, then
/// (on Apple targets, where that yields `0`) via the disk ioctls. Returns `0`
/// when the size cannot be determined - the upstream behaviour for unseekable
/// character devices.
///
/// # Upstream Reference
///
/// - `flist.c:1790-1797` `make_file()` - opens the device and calls
///   `get_device_size()` when a `--copy-devices` entry reports `st_size == 0`.
/// - `flist.c:1936-1948` `get_device_size()` - `lseek(fd, 0, SEEK_END)`.
#[cfg(unix)]
pub fn device_readable_size(path: &Path) -> io::Result<u64> {
    use std::io::{Seek, SeekFrom};

    let mut file = std::fs::File::open(path)?;
    // upstream: flist.c:1942 - lseek(fd, 0, SEEK_END). Authoritative on Linux.
    let via_seek = file.seek(SeekFrom::End(0)).unwrap_or(0);
    if via_seek > 0 {
        return Ok(via_seek);
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    if let Some(size) = fast_io::device_size::block_device_size(&file) {
        return Ok(size);
    }

    Ok(via_seek)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A character device with no seekable length yields `0`, matching
    /// upstream's `get_device_size()` for unseekable devices.
    #[test]
    fn char_device_reports_zero() {
        let dev = Path::new("/dev/zero");
        let Ok(meta) = std::fs::symlink_metadata(dev) else {
            eprintln!("skipping: /dev/zero unavailable");
            return;
        };
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_char_device() {
            eprintln!("skipping: /dev/zero is not a char device here");
            return;
        }
        assert_eq!(device_readable_size(dev).unwrap(), 0);
    }
}
