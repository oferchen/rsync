//! Block-device byte length on Apple targets.
//!
//! macOS block devices report `0` from `lseek(SEEK_END)`, which upstream's
//! `flist.c:get_device_size()` relies on, so the size comes from the
//! `DKIOCGETBLOCKSIZE` and `DKIOCGETBLOCKCOUNT` ioctls (`<sys/disk.h>`).

use std::fs::File;
use std::os::unix::io::AsRawFd;

// <sys/disk.h>: _IOR('d', 24, uint32_t) and _IOR('d', 25, uint64_t).
const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;

/// Returns the byte length of the block device open as `file`.
///
/// Returns `None` when `file` is not a block device or either ioctl fails
/// (for example on a character device).
#[must_use]
pub fn block_device_size(file: &File) -> Option<u64> {
    let fd = file.as_raw_fd();
    let mut block_size: u32 = 0;
    let mut block_count: u64 = 0;

    // SAFETY: `fd` is a live descriptor owned by `file`. Each ioctl writes
    // exactly the fixed-width integer its `_IOR` encoding declares (a `u32` and
    // a `u64` respectively) into the provided stack slot; a non-zero return
    // leaves the slot untouched and is treated as "unknown".
    unsafe {
        if libc::ioctl(fd, DKIOCGETBLOCKSIZE, &mut block_size) != 0 {
            return None;
        }
        if libc::ioctl(fd, DKIOCGETBLOCKCOUNT, &mut block_count) != 0 {
            return None;
        }
    }

    Some(block_count.saturating_mul(u64::from(block_size)))
}

#[cfg(test)]
mod tests {
    use super::block_device_size;
    use std::fs::File;

    /// A character device has no block count, so the ioctls must report
    /// "unknown" rather than a made-up size.
    #[test]
    fn a_character_device_has_no_block_size() {
        let file = File::open("/dev/null").expect("open /dev/null");
        assert_eq!(block_device_size(&file), None);
    }
}
