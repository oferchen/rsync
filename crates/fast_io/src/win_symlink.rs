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
use std::path::{Path, PathBuf};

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

/// The target of the symbolic link `link`, as a user writes it.
///
/// `std::fs::read_link` gives `\\?\C:\d.` for a link to `C:\d.`, because Win32
/// would cut the dot off the plain form. A target goes to peers and into
/// messages, where `\\?\` has no place. The functions of this module that create
/// a link put the literal form back.
///
/// # Errors
///
/// Same as [`std::fs::read_link`].
pub fn read_link_target(link: &Path) -> io::Result<PathBuf> {
    let target = std::fs::read_link(link)?;
    if let std::borrow::Cow::Owned(plain) = crate::plain_path(&target) {
        return Ok(plain);
    }
    Ok(target)
}

/// The target to store for a link to `target`.
///
/// `CreateSymbolicLinkW` reads an absolute target as any Win32 path and cuts
/// dots and spaces off its end. The literal form is used only where the plain
/// one would name another file, so that other links show no `\\?\`.
#[cfg(windows)]
fn stored_target(target: &Path) -> io::Result<std::borrow::Cow<'_, Path>> {
    if !target.is_absolute() {
        return Ok(target.into());
    }
    let literal = crate::literal_path(target)?;
    if crate::plain_path(&literal) == std::path::absolute(target)? {
        Ok(target.into())
    } else {
        Ok(literal)
    }
}

/// Creates a directory link at `link` pointing to `target`, preferring a real
/// directory symbolic link and falling back to a junction when the caller
/// lacks the create-symlink privilege.
///
/// Returns which kind was created. The junction fallback resolves `target` to
/// an absolute path (junctions require an absolute NT-namespace target). A
/// relative `target` starts at the directory of `link`, as in a symbolic link.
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
    let target_w: Vec<u16> = stored_target(target)?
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

/// Builds a junction (mount-point reparse point) at `link` pointing to the
/// absolute location of `target`, mirroring `mklink /J`.
#[cfg(windows)]
#[allow(unsafe_code)]
fn create_junction(target: &Path, link: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    const MAX_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
    // \\?\  verbatim prefix that canonicalize() prepends.
    const VERBATIM_PREFIX: [u16; 4] = [0x5C, 0x5C, 0x3F, 0x5C];
    // \??\  NT-namespace prefix a mount-point substitute name requires.
    const NT_PREFIX: [u16; 4] = [0x5C, 0x3F, 0x3F, 0x5C];

    // Junctions store an absolute NT-namespace target. Resolve `target` against
    // the real filesystem when it exists, else use its literal form.
    let named = link.parent().unwrap_or(Path::new("")).join(target);
    let literal = crate::literal_path(&named)?;
    let absolute = std::fs::canonicalize(&literal).unwrap_or_else(|_| literal.into_owned());

    let mut dos: Vec<u16> = absolute.as_os_str().encode_wide().collect();
    if dos.starts_with(&VERBATIM_PREFIX) {
        dos.drain(0..VERBATIM_PREFIX.len());
    }

    let mut substitute: Vec<u16> = NT_PREFIX.to_vec();
    substitute.extend_from_slice(&dos);
    let print = dos;

    let substitute_bytes = substitute.len() * 2;
    let print_bytes = print.len() * 2;
    // PathBuffer holds substitute + NUL + print + NUL (UTF-16 units).
    let path_buffer_bytes = substitute_bytes + 2 + print_bytes + 2;
    // MountPointReparseBuffer prefix is four USHORT offset/length fields.
    let reparse_data_length = 8 + path_buffer_bytes;
    // Full buffer: ReparseTag(4) + ReparseDataLength(2) + Reserved(2) + data.
    let total = 8 + reparse_data_length;
    if total > MAX_REPARSE_DATA_BUFFER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "junction target path exceeds the maximum reparse-point size",
        ));
    }

    let mut buf: Vec<u8> = Vec::with_capacity(total);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&(reparse_data_length as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&(substitute_bytes as u16).to_le_bytes()); // SubstituteNameLength
    buf.extend_from_slice(&((substitute_bytes + 2) as u16).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&(print_bytes as u16).to_le_bytes()); // PrintNameLength
    for unit in &substitute {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes()); // substitute NUL
    for unit in &print {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes()); // print NUL

    // A junction is an empty directory carrying the reparse point.
    std::fs::create_dir(link)?;

    let dir = match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
    {
        Ok(dir) => dir,
        Err(err) => {
            let _ = std::fs::remove_dir(link);
            return Err(err);
        }
    };

    let handle = dir.as_raw_handle() as HANDLE;
    let mut bytes_returned: u32 = 0;
    // SAFETY: `handle` is a live directory handle owned by `dir`, opened with
    // write access and reparse-point semantics. `buf` is a correctly laid-out
    // REPARSE_DATA_BUFFER of `buf.len()` bytes. FSCTL_SET_REPARSE_POINT writes
    // no output, so the out buffer is null / zero-length; `lpBytesReturned`
    // points at a valid u32 and `lpOverlapped` is null for the synchronous
    // handle.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_SET_REPARSE_POINT,
            buf.as_ptr().cast::<core::ffi::c_void>(),
            buf.len() as u32,
            std::ptr::null_mut(),
            0,
            &raw mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        drop(dir);
        let _ = std::fs::remove_dir(link);
        return Err(err);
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

    /// `real.` and `real` side by side, and a directory `sub` for the links.
    fn neighbours() -> (tempfile::TempDir, PathBuf) {
        let dir = test_support::create_tempdir();
        let root = crate::literal_path(dir.path())
            .expect("literal")
            .into_owned();
        for (name, text) in [("real.", "own"), ("real", "other")] {
            fs::create_dir(root.join(name)).expect("create target");
            fs::write(root.join(name).join("f"), text).expect("write target");
        }
        fs::create_dir(root.join("sub")).expect("create sub");
        (dir, root)
    }

    /// A relative target starts at the link, not at the working directory, and
    /// keeps its last dot.
    #[test]
    fn a_junction_points_where_the_symbolic_link_would() {
        let (_dir, root) = neighbours();
        let absolute = crate::plain_path(&root.join("real.")).into_owned();
        for (name, target) in [("a", Path::new(r"..\real.")), ("b", &absolute)] {
            let link = root.join("sub").join(name);
            create_junction(target, &link).expect("create junction");
            let text = fs::read_to_string(link.join("f")).expect("read through the junction");
            assert_eq!(text, "own", "{}", target.display());
        }
    }

    /// The stored target opens `real.`, and reads back without `\\?\`.
    #[test]
    fn an_absolute_target_keeps_its_last_dot() {
        let (_dir, root) = neighbours();
        let target = crate::plain_path(&root.join("real.")).into_owned();
        let link = root.join("sub").join("link");
        create_directory_symlink_or_junction(&target, &link).expect("create link");
        let text = fs::read_to_string(link.join("f")).expect("read through the link");
        assert_eq!(text, "own");
        let read = read_link_target(&link).expect("read the target");
        assert_eq!(read.as_os_str(), target.as_os_str());
    }

    #[test]
    fn only_a_target_that_win32_would_change_is_stored_literally() {
        for (target, stored) in [
            (r"C:\d", r"C:\d"),
            ("C:/d/", "C:/d/"),
            ("d.", "d."),
            (r"..\d.", r"..\d."),
            (r"C:\d.", r"\\?\C:\d."),
            (r"\\server\share\d ", r"\\?\UNC\server\share\d "),
        ] {
            let found = stored_target(Path::new(target)).expect("convert");
            assert_eq!(found.as_os_str(), stored, "{target}");
        }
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
