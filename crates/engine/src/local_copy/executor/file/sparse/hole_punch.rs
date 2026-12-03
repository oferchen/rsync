//! Filesystem hole punching for the sparse writer.
//!
//! The syscall tiers (`FALLOC_FL_PUNCH_HOLE`, then `FALLOC_FL_ZERO_RANGE`,
//! then writing zeros) live in `fast_io::punch_hole`; this module adapts them
//! to the local-copy error type and file-position contract.

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use crate::local_copy::LocalCopyError;

/// Destination of a sparse write pass: a seekable writer that can also
/// deallocate a byte range it already holds.
///
/// `fs::File` is the only production implementation. The trait exists so the
/// write pass can run against an in-memory destination that counts the calls
/// it receives.
pub(crate) trait SparseSink: Write + Seek {
    /// Deallocates `len` bytes at `pos`, leaving the position at `pos + len`.
    fn punch_hole(&mut self, path: &Path, pos: u64, len: u64) -> Result<(), LocalCopyError>;
}

impl SparseSink for fs::File {
    fn punch_hole(&mut self, path: &Path, pos: u64, len: u64) -> Result<(), LocalCopyError> {
        punch_hole(self, path, pos, len)
    }
}

/// Punches a hole of `len` bytes at `pos`, leaving the position at `pos + len`.
///
/// The region reads back as zeros.
/// upstream: syscall.c do_punch_hole()
pub(crate) fn punch_hole(
    file: &mut fs::File,
    path: &Path,
    pos: u64,
    len: u64,
) -> Result<(), LocalCopyError> {
    if len == 0 {
        return Ok(());
    }
    fast_io::punch_hole::punch_hole(file, pos, len)
        .map_err(|e| LocalCopyError::destination_write("write zeros for sparse hole", path, e))?;
    file.seek(SeekFrom::Start(pos + len))
        .map_err(|e| LocalCopyError::destination_write("seek after hole punch", path, e))?;
    Ok(())
}
