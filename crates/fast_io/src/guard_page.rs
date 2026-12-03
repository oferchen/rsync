//! An anonymous mapping that ends at an inaccessible page.
//!
//! Over-read harnesses place an input slice flush against the guard page, so
//! any load past the slice's last byte faults instead of reading stale memory.
//! upstream: `simd-checksum-x86_64.cpp:617` `test_no_overread()` builds the
//! same layout with `mmap` and `mprotect(PROT_NONE)`.

use std::io;
use std::ptr::NonNull;

/// Readable and writable pages followed by one `PROT_NONE` page.
#[derive(Debug)]
pub struct GuardPageBuffer {
    base: NonNull<u8>,
    usable: usize,
    mapped: usize,
}

impl GuardPageBuffer {
    /// Maps `pages` accessible pages followed by one guard page.
    pub fn new(pages: usize) -> io::Result<Self> {
        let page = page_size()?;
        let usable = pages
            .checked_mul(page)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mapped = usable
            .checked_add(page)
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;

        // SAFETY: a fresh private anonymous mapping with no address hint does
        // not alias any existing Rust allocation; the result is checked below.
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                mapped,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let base = NonNull::new(raw.cast::<u8>()).ok_or_else(io::Error::last_os_error)?;
        let buffer = Self {
            base,
            usable,
            mapped,
        };

        // SAFETY: `base + usable` is page aligned and the last page of the
        // mapping created above, which this value owns.
        let rc = unsafe { libc::mprotect(base.as_ptr().add(usable).cast(), page, libc::PROT_NONE) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buffer)
    }

    /// Returns the last `len` accessible bytes, ending at the guard page.
    ///
    /// # Panics
    ///
    /// Panics when `len` exceeds the accessible pages.
    pub fn tail_mut(&mut self, len: usize) -> &mut [u8] {
        assert!(
            len <= self.usable,
            "tail of {len} bytes exceeds {} accessible bytes",
            self.usable
        );
        // SAFETY: `[usable - len, usable)` lies inside the read-write part of
        // the mapping this value owns, and `&mut self` makes the borrow unique.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr().add(self.usable - len), len) }
    }
}

impl Drop for GuardPageBuffer {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the region `new` mapped; no borrow of it can
        // outlive `self`.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.mapped);
        }
    }
}

fn page_size() -> io::Result<usize> {
    // SAFETY: sysconf reads a constant system value and has no preconditions.
    let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(raw)
        .ok()
        .filter(|&size| size > 0)
        .ok_or_else(io::Error::last_os_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tail must end exactly at the guard page, whatever its length:
    /// the over-read harness relies on the last byte abutting the
    /// inaccessible page, so a tail anchored anywhere else proves nothing.
    #[test]
    fn every_tail_ends_at_the_guard_page() {
        let page = page_size().expect("page size");
        let mut buffer = GuardPageBuffer::new(2).expect("map");
        let guard_start = buffer.base.as_ptr() as usize + 2 * page;
        for len in [1, page / 2, page, 2 * page] {
            let tail = buffer.tail_mut(len);
            tail.fill(0xA5);
            assert!(tail.iter().all(|&b| b == 0xA5));
            assert_eq!(tail.as_ptr_range().end as usize, guard_start, "len={len}");
        }
    }

    #[test]
    #[should_panic(expected = "exceeds")]
    fn a_tail_longer_than_the_accessible_pages_panics() {
        let page = page_size().expect("page size");
        let mut buffer = GuardPageBuffer::new(1).expect("map");
        let _ = buffer.tail_mut(page + 1);
    }
}
