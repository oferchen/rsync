//! Windows directory-symlink creation with an unprivileged junction fallback.
//!
//! `CreateSymbolicLinkW` needs either administrator rights or Windows Developer
//! Mode; an ordinary user hits `ERROR_PRIVILEGE_NOT_HELD` (1314). A directory
//! symlink has a privilege-free equivalent - a junction (mount-point reparse
//! point, what `mklink /J` creates) - so this module first tries the real
//! symlink (adding `SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE` so it
//! succeeds under Developer Mode) and, on a privilege refusal, falls back to a
//! junction built with `DeviceIoControl(FSCTL_SET_REPARSE_POINT)`.
//!
//! File symlinks have no junction equivalent: [`create_file_symlink`] returns
//! the raw `ERROR_PRIVILEGE_NOT_HELD` so the caller can skip the entry with a
//! warning and a soft (exit 23) error rather than aborting.
//!
//! This is the designated encapsulation point for the raw Win32 reparse-point
//! calls; consumer crates (`engine`, `transfer`) reach it through the safe
//! functions here and never touch `unsafe` themselves.

use std::io;
use std::path::Path;

/// Which reparse-point kind actually landed on disk for a Windows directory
/// link request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsDirLink {
    /// A true directory symbolic link (`IO_REPARSE_TAG_SYMLINK`), created when
    /// the caller held the create-symlink privilege (admin or Developer Mode).
    Symlink,
    /// A junction / mount point (`IO_REPARSE_TAG_MOUNT_POINT`), created as the
    /// unprivileged fallback after `CreateSymbolicLinkW` was refused.
    Junction,
}

/// Creates a directory link at `link` pointing to `target`, preferring a real
/// directory symbolic link and falling back to a junction when the caller
/// lacks the create-symlink privilege.
///
/// Returns which kind was created. The junction fallback resolves `target` to
/// an absolute path (junctions require an absolute NT-namespace target), so a
/// junction created from a relative `target` points at the resolved location.
///
/// # Errors
///
/// Propagates any error other than the privilege refusal that triggers the
/// junction fallback (for example a missing parent directory or a junction
/// `DeviceIoControl` failure).
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn create_directory_symlink_or_junction(
    target: &Path,
    link: &Path,
) -> io::Result<WindowsDirLink> {
    match try_create_symlink(target, link, true) {
        Ok(()) => Ok(WindowsDirLink::Symlink),
        Err(err) if is_unprivileged_symlink_error(&err) => {
            create_junction(target, link)?;
            Ok(WindowsDirLink::Junction)
        }
        Err(err) => Err(err),
    }
}

/// Creates a file symbolic link at `link` pointing to `target`.
///
/// Adds `SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE` so the call succeeds
/// under Developer Mode. Unlike a directory link there is no privilege-free
/// fallback, so a privilege refusal surfaces as `ERROR_PRIVILEGE_NOT_HELD`;
/// callers detect it with [`is_unprivileged_symlink_error`] and skip the entry.
///
/// # Errors
///
/// Propagates the underlying `CreateSymbolicLinkW` failure, including the
/// `ERROR_PRIVILEGE_NOT_HELD` privilege refusal.
#[cfg(windows)]
pub fn create_file_symlink(target: &Path, link: &Path) -> io::Result<()> {
    try_create_symlink(target, link, false)
}

/// Reports whether `err` is the Windows "a required privilege is not held by
/// the client" failure (`ERROR_PRIVILEGE_NOT_HELD`, 1314) that unprivileged
/// symlink creation raises.
#[cfg(windows)]
pub fn is_unprivileged_symlink_error(err: &io::Error) -> bool {
    err.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD as i32)
}

/// Attempts `CreateSymbolicLinkW`, preferring the unprivileged-create flag and
/// retrying without it on the older-Windows `ERROR_INVALID_PARAMETER` refusal
/// so the caller still observes the `ERROR_PRIVILEGE_NOT_HELD` that gates the
/// junction fallback.
#[cfg(windows)]
#[allow(unsafe_code)]
fn try_create_symlink(target: &Path, link: &Path, directory: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateSymbolicLinkW, SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE,
        SYMBOLIC_LINK_FLAG_DIRECTORY,
    };

    let link_w: Vec<u16> = link
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target_w: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let base = if directory {
        SYMBOLIC_LINK_FLAG_DIRECTORY
    } else {
        0
    };

    // SAFETY: both wide buffers are NUL-terminated and live for the whole
    // call; `CreateSymbolicLinkW` only reads them and returns a nonzero
    // `BOOLEAN` on success.
    let ok = unsafe {
        CreateSymbolicLinkW(
            link_w.as_ptr(),
            target_w.as_ptr(),
            base | SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32) {
        return Err(err);
    }

    // Older Windows (pre-1703) rejects the unprivileged flag outright; retry
    // without it so an admin / Developer-Mode caller still succeeds and an
    // unprivileged one gets the ERROR_PRIVILEGE_NOT_HELD the caller expects.
    // SAFETY: identical invariants to the call above.
    let ok = unsafe { CreateSymbolicLinkW(link_w.as_ptr(), target_w.as_ptr(), base) };
    if ok != 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// Creates a junction (mount-point reparse point) at `link` that leads to
/// `target`, without the symlink privilege.
#[cfg(windows)]
fn create_junction(target: &Path, link: &Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    // A junction is an empty directory carrying the reparse point.
    std::fs::create_dir(link)?;
    let made = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .and_then(|directory| make_junction(&directory, target));
    if made.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    made
}

/// `\??\`, the form of a full path inside reparse data.
#[cfg(windows)]
const NT_PREFIX: [u16; 4] = [0x5C, 0x3F, 0x3F, 0x5C];

/// Turns the open, empty `directory` into a junction to `target`.
///
/// # Errors
///
/// `target` has no full form, is too long, or the file system refuses.
#[cfg(windows)]
pub(crate) fn make_junction(directory: &std::fs::File, target: &Path) -> io::Result<()> {
    use crate::reparse_point::IO_REPARSE_TAG_MOUNT_POINT;

    // A junction stores a full path. Resolve `target` against the real file
    // system when it exists, else by its text.
    let full = match std::fs::canonicalize(target) {
        Ok(path) => path,
        Err(_) => std::path::absolute(target)?,
    };
    let stored = nt_form(&full);
    let shown = &stored[NT_PREFIX.len()..];
    set_reparse_data(directory, IO_REPARSE_TAG_MOUNT_POINT, None, &stored, shown)
}

/// Turns the open, empty `directory` into a mount point of `volume`, given as
/// `\\?\Volume{GUID}\` with or without a folder behind it.
#[cfg(all(windows, test))]
pub(crate) fn make_mount_point(directory: &std::fs::File, volume: &str) -> io::Result<()> {
    let stored = nt_form(Path::new(volume));
    let tag = crate::reparse_point::IO_REPARSE_TAG_MOUNT_POINT;
    set_reparse_data(directory, tag, None, &stored, &[])
}

/// Turns the open, empty `entry`, a file or a directory, into a symbolic link
/// with the text `target`, as `CreateSymbolicLinkW` stores it.
///
/// # Errors
///
/// `ERROR_PRIVILEGE_NOT_HELD` without the privilege and outside developer
/// mode; `target` has no full form or is too long.
#[cfg(windows)]
pub(crate) fn make_symlink(entry: &std::fs::File, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Component;

    use crate::reparse_point::{IO_REPARSE_TAG_SYMLINK, SYMLINK_FLAG_RELATIVE};

    let shown: Vec<u16> = target.as_os_str().encode_wide().collect();
    if matches!(target.components().next(), Some(Component::Prefix(_))) {
        let stored = nt_form(&std::path::absolute(target)?);
        set_reparse_data(entry, IO_REPARSE_TAG_SYMLINK, Some(0), &stored, &shown)
    } else {
        set_reparse_data(
            entry,
            IO_REPARSE_TAG_SYMLINK,
            Some(SYMLINK_FLAG_RELATIVE),
            &shown,
            &shown,
        )
    }
}

/// The full path `path` as reparse data stores it.
#[cfg(windows)]
fn nt_form(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;

    const SEP: u16 = b'\\' as u16;
    const VERBATIM: [u16; 4] = [SEP, SEP, b'?' as u16, SEP];
    let path: Vec<u16> = path.as_os_str().encode_wide().collect();
    let mut stored = NT_PREFIX.to_vec();
    if let Some(rest) = path.strip_prefix(&VERBATIM) {
        stored.extend_from_slice(rest);
    } else if let Some(share) = path.strip_prefix(&[SEP, SEP]) {
        stored.extend("UNC\\".encode_utf16());
        stored.extend_from_slice(share);
    } else {
        stored.extend_from_slice(&path);
    }
    stored
}

/// Writes a `REPARSE_DATA_BUFFER` with `tag` to the open `entry`. `flags` is
/// the field that a symbolic link has and a junction does not.
///
/// The names lie as Windows puts them: a symbolic link has the shown name first
/// and no NUL, a junction the stored one first and a NUL after each.
#[cfg(windows)]
#[allow(unsafe_code)]
fn set_reparse_data(
    entry: &std::fs::File,
    tag: u32,
    flags: Option<u32>,
    stored: &[u16],
    shown: &[u16],
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    const HEADER: usize = 8;
    let (stored_bytes, shown_bytes) = (size_of_val(stored), size_of_val(shown));
    let is_symlink = flags.is_some();
    // Four offsets and lengths, both names, and the flags or two NULs.
    let length = 8 + stored_bytes + shown_bytes + 4;
    if HEADER + length > crate::reparse_point::MAXIMUM_DATA_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "link target path exceeds the maximum reparse-point size",
        ));
    }
    let mut data = Vec::with_capacity(HEADER + length);
    data.extend(tag.to_le_bytes());
    let (stored_at, shown_at) = if is_symlink {
        (shown_bytes, 0)
    } else {
        (0, stored_bytes + 2)
    };
    for field in [length, 0, stored_at, stored_bytes, shown_at, shown_bytes] {
        data.extend((field as u16).to_le_bytes());
    }
    data.extend(flags.into_iter().flat_map(u32::to_le_bytes));
    let names: [&[u16]; 4] = if is_symlink {
        [shown, stored, &[], &[]]
    } else {
        [stored, &[0], shown, &[0]]
    };
    for unit in names.into_iter().flatten() {
        data.extend(unit.to_le_bytes());
    }
    let mut returned = 0u32;
    // SAFETY: `entry` is borrowed open; `data` is a complete buffer whose length
    // is passed. The control code returns no data, `returned` is a live local,
    // and without an OVERLAPPED the call is synchronous. `std` creates links
    // only by path.
    let ok = unsafe {
        DeviceIoControl(
            entry.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            data.len() as u32,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Non-Windows stub: directory symlink / junction creation is Windows-only.
///
/// # Errors
///
/// Always returns [`io::ErrorKind::Unsupported`]; callers gate this behind
/// `#[cfg(windows)]` and never reach the stub in practice.
#[cfg(not(windows))]
pub fn create_directory_symlink_or_junction(
    _target: &Path,
    _link: &Path,
) -> io::Result<WindowsDirLink> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "directory symlink/junction creation is Windows-only",
    ))
}

/// Non-Windows stub: the file-symlink helper is Windows-only.
///
/// # Errors
///
/// Always returns [`io::ErrorKind::Unsupported`].
#[cfg(not(windows))]
pub fn create_file_symlink(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file symlink helper is Windows-only",
    ))
}

/// Non-Windows stub: there is no unprivileged-symlink error class off Windows.
#[cfg(not(windows))]
pub fn is_unprivileged_symlink_error(_err: &io::Error) -> bool {
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::fs;

    /// The junction fallback yields a resolvable directory link regardless of
    /// privilege: an admin / Developer-Mode runner gets a symlink, a stock
    /// unprivileged runner gets a junction. Either way the link resolves to the
    /// target's contents.
    #[test]
    fn junction_fallback_creates_resolvable_directory_link() {
        let dir = test_support::create_tempdir();
        let target = dir.path().join("real_dir");
        fs::create_dir(&target).expect("create target");
        fs::write(target.join("inside.txt"), b"hello").expect("write inside");

        let link = dir.path().join("link_to_real");
        let kind = create_directory_symlink_or_junction(&target, &link)
            .expect("directory link creation must succeed via symlink or junction");

        // On Windows a reparse-tagged directory reports is_symlink() for both
        // junctions and symlinks.
        let meta = fs::symlink_metadata(&link).expect("symlink_metadata");
        assert!(
            meta.file_type().is_symlink(),
            "expected a reparse point, got {:?} (kind {kind:?})",
            meta.file_type()
        );

        let through = fs::read_to_string(link.join("inside.txt"))
            .expect("read target file through the directory link");
        assert_eq!(through, "hello");
    }

    /// The file-symlink helper never panics: it either creates the link (when
    /// privileged) or reports the privilege refusal that callers translate into
    /// a skip-with-warning.
    #[test]
    fn file_symlink_reports_privilege_without_panicking() {
        let dir = test_support::create_tempdir();
        let target = dir.path().join("target.txt");
        fs::write(&target, b"payload").expect("write target");

        let link = dir.path().join("link.txt");
        match create_file_symlink(&target, &link) {
            Ok(()) => {
                let meta = fs::symlink_metadata(&link).expect("symlink_metadata");
                assert!(meta.file_type().is_symlink());
            }
            Err(err) => {
                assert!(
                    is_unprivileged_symlink_error(&err),
                    "unexpected file-symlink error: {err}"
                );
                assert!(!link.exists(), "no link should be left behind on refusal");
            }
        }
    }
}
