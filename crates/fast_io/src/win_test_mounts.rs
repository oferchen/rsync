//! Test-only: a mount point made by hand, as any Windows user can make one.
//!
//! This module exists only in tests; see its declaration in `lib.rs`.

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_WRITE,
};

use crate::reparse_point::IO_REPARSE_TAG_MOUNT_POINT;
use crate::win_symlink::{nt_form, set_reparse_data};

/// Turns the empty `directory` into a mount point of `volume`, given as
/// `\\?\Volume{GUID}\` with or without a folder behind it. Nothing checks that
/// there is such a volume.
///
/// # Errors
///
/// `directory` is not empty or cannot be opened, or its file system refuses.
pub fn mount_by_hand(directory: &Path, volume: &str) -> io::Result<()> {
    let opened = OpenOptions::new()
        .access_mode(FILE_GENERIC_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory)?;
    let stored = nt_form(Path::new(volume));
    set_reparse_data(&opened, IO_REPARSE_TAG_MOUNT_POINT, None, &stored, &[])
}
