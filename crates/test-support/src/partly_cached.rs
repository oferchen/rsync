//! A Windows source file of which Windows holds every second part in its cache.
//!
//! Windows answers a read from the cache at once and leaves other reads of an
//! overlapped handle pending. A reader that treats the two cases differently is
//! only tested by a file that has both. A file that was just written is in the
//! cache as a whole.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

/// `FILE_FLAG_NO_BUFFERING` of `CreateFileW`.
const NO_BUFFERING: u32 = 0x2000_0000;
/// `FILE_FLAG_RANDOM_ACCESS` of `CreateFileW`: no read-ahead.
const RANDOM_ACCESS: u32 = 0x1000_0000;

/// The most the sender asks for in one read.
const PART: usize = 256 * 1024;
const PARTS: usize = 128;

/// Writes a file of 32 MiB and a few bytes to `path` and returns its contents.
///
/// The contents do not repeat, so a part that is delivered twice, late or as
/// zeros is a difference. Opening the file without buffering while no other
/// handle is open drops it from the cache; every second part is then read back.
/// What stays cached is up to Windows, so a caller must not depend on it.
///
/// # Errors
///
/// Returns the first error of writing, opening or reading the file.
pub fn write_partly_cached(path: &Path) -> io::Result<Vec<u8>> {
    let contents = noise(PARTS * PART + 123);
    fs::write(path, &contents)?;
    OpenOptions::new().write(true).open(path)?.sync_all()?;
    drop(open(path, NO_BUFFERING)?);

    let mut file = open(path, RANDOM_ACCESS)?;
    let mut part = vec![0u8; PART];
    for index in (0..PARTS).step_by(2) {
        file.seek(SeekFrom::Start((index * PART) as u64))?;
        file.read_exact(&mut part)?;
    }
    Ok(contents)
}

fn open(path: &Path, flags: u32) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

/// `len` bytes of a xorshift sequence, the same in every run.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}
