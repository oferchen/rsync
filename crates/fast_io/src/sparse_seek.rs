//! `lseek(SEEK_DATA)` / `lseek(SEEK_HOLE)` for walking a file's allocated extents.
//!
//! Each call moves the file position to the returned offset, as `lseek(2)` does.

use std::fs::File;
use std::io;

/// Offset of the first data byte at or after `offset`.
///
/// Returns `Ok(None)` when the kernel reports `ENXIO`: no data remains between
/// `offset` and end of file.
///
/// # Errors
///
/// Returns the kernel's error, for example when the filesystem lacks
/// `SEEK_DATA` support, so the caller can fall back to scanning the bytes.
pub fn seek_data(file: &File, offset: u64) -> io::Result<Option<u64>> {
    seek(file, rustix::fs::SeekFrom::Data(offset))
}

/// Offset of the first hole at or after `offset`; end of file counts as a hole.
///
/// Returns `Ok(None)` when the kernel reports `ENXIO`: `offset` is at or past
/// end of file.
///
/// # Errors
///
/// Returns the kernel's error, for example when the filesystem lacks
/// `SEEK_HOLE` support, so the caller can fall back to scanning the bytes.
pub fn seek_hole(file: &File, offset: u64) -> io::Result<Option<u64>> {
    seek(file, rustix::fs::SeekFrom::Hole(offset))
}

fn seek(file: &File, whence: rustix::fs::SeekFrom) -> io::Result<Option<u64>> {
    match rustix::fs::seek(file, whence) {
        Ok(position) => Ok(Some(position)),
        Err(rustix::io::Errno::NXIO) => Ok(None),
        Err(errno) => Err(errno.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const DATA: u64 = 4096;
    const SIZE: u64 = 1 << 20;

    /// A file holding `DATA` bytes of data followed by a hole up to `SIZE`.
    fn data_then_hole() -> File {
        let mut file = tempfile::tempfile().expect("tempfile");
        file.write_all(&[b'x'; DATA as usize]).expect("write");
        file.set_len(SIZE).expect("extend");
        file
    }

    #[test]
    fn data_starts_where_it_was_written() {
        assert_eq!(seek_data(&data_then_hole(), 0).expect("seek"), Some(0));
    }

    /// A filesystem may report the hole late (at end of file) but never inside
    /// the written data.
    #[test]
    fn the_hole_follows_the_data() {
        let hole = seek_hole(&data_then_hole(), 0)
            .expect("seek")
            .expect("hole");
        assert!((DATA..=SIZE).contains(&hole), "hole at {hole}");
    }

    /// `ENXIO` past the last byte is the loop terminator callers rely on.
    #[test]
    fn end_of_file_is_none_not_an_error() {
        let file = data_then_hole();
        assert_eq!(seek_data(&file, SIZE).expect("seek data"), None);
        assert_eq!(seek_hole(&file, SIZE).expect("seek hole"), None);
    }
}
