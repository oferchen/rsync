//! Calls on an entry named relative to an open directory: the Windows
//! counterparts of `openat`, `mkdirat`, `renameat`, `linkat` and `unlinkat`.
//!
//! The last name is always opened as itself, never followed. When the open
//! directory was turned into a link in place, or was removed, every call here
//! fails and nothing is changed anywhere else.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_INFORMATION_CLASS, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION,
    FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT,
    FileLinkInformation, FileRenameInformation, FileRenameInformationEx, NtCreateFile,
    NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, NTSTATUS, OBJ_CASE_INSENSITIVE,
    RtlNtStatusToDosError, STATUS_DELETE_PENDING, STATUS_INVALID_INFO_CLASS,
    STATUS_INVALID_PARAMETER, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_INVALID,
    STATUS_REPARSE_POINT_NOT_RESOLVED, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FULL_DIR_INFO, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileDispositionInfo,
    FileDispositionInfoEx, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileStandardInfo,
    GetFileInformationByHandleEx, SYNCHRONIZE, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::win_dest_walk::refused;

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// A name inside a directory, as a call relative to a handle takes it.
///
/// Such a call uses the name as it is, while a path call drops dots and spaces
/// at its end. NTFS keeps `g` and `g.` apart, so where a name comes from
/// decides which entry it means; each source has its own constructor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Leaf(Vec<u16>);

impl Leaf {
    /// A name from the user or the sender, read as a path call reads it:
    /// without dots and spaces at its end.
    ///
    /// # Errors
    ///
    /// `ERROR_INVALID_NAME` for a name that a path call reads as a device, that
    /// is empty, also without its dots and spaces, or that holds a separator:
    /// an empty name means the directory itself, and `x\y` would pass through
    /// `x` unchecked.
    pub(crate) fn named(name: &OsStr) -> io::Result<Self> {
        let stored = Self::stored(name)?;
        if !path_changes(name) {
            return Ok(stored);
        }
        let directory = Path::new(r"C:\d");
        let full = std::path::absolute(directory.join(name))?;
        full.strip_prefix(directory)
            .ok()
            .and_then(Path::file_name)
            .map(|name| Self(name.encode_wide().collect()))
            .ok_or_else(|| os_error(ERROR_INVALID_NAME))
    }

    /// A name as the file system stores it: from a listing, from the target of
    /// a link, or from a path that begins with `\\?\`.
    ///
    /// # Errors
    ///
    /// `ERROR_INVALID_NAME` for a name that is empty or holds a separator.
    pub(crate) fn stored(name: &OsStr) -> io::Result<Self> {
        let units: Vec<u16> = name.encode_wide().collect();
        if units.is_empty()
            || units
                .iter()
                .any(|unit| [b'\\', b'/'].map(u16::from).contains(unit))
        {
            return Err(os_error(ERROR_INVALID_NAME));
        }
        Ok(Self(units))
    }
}

/// Whether Windows may read the name in another way than it is written: it
/// ends in a dot or a space, or starts like `CON`, `PRN`, `AUX`, `NUL`, `COM1`
/// or `LPT1`.
pub(crate) fn path_changes(name: &OsStr) -> bool {
    let name = name.as_encoded_bytes();
    let device = |device: &&[u8; 3]| {
        name.get(..3)
            .is_some_and(|start| start.eq_ignore_ascii_case(*device))
    };
    matches!(name.last(), Some(b'.' | b' '))
        || [b"CON", b"PRN", b"AUX", b"NUL", b"COM", b"LPT"]
            .iter()
            .any(device)
}

/// What [`create`] makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum New {
    File,
    Directory,
}

/// What [`remove`] may remove.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Anything but a directory; `unlinkat()`.
    NotDirectory,
    /// A directory or a link to one; `unlinkat(AT_REMOVEDIR)`.
    Directory,
}

fn os_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code.cast_signed())
}

/// Opens the entry itself for `access`, without following it.
///
/// # Errors
///
/// The refusal when `directory` is a link by now, otherwise the error Windows
/// gives for a path.
pub(crate) fn open(directory: &File, name: &Leaf, access: u32) -> io::Result<File> {
    nt_open(directory, &name.0, access, FILE_OPEN, 0)
}

/// Creates an entry that must not exist, open for reading, writing, renaming
/// and removing.
///
/// # Errors
///
/// As [`open`]; `AlreadyExists` when the name is taken.
pub(crate) fn create(directory: &File, name: &Leaf, what: New) -> io::Result<File> {
    let kind = match what {
        New::File => FILE_NON_DIRECTORY_FILE,
        New::Directory => FILE_DIRECTORY_FILE,
    };
    let access = FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE;
    nt_open(directory, &name.0, access, FILE_CREATE, kind)
}

#[allow(unsafe_code)]
fn nt_open(
    directory: &File,
    name: &[u16],
    access: u32,
    disposition: u32,
    kind: u32,
) -> io::Result<File> {
    let bytes = u16::try_from(size_of_val(name)).map_err(|_| os_error(ERROR_INVALID_NAME))?;
    let object = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_ptr().cast_mut(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: directory.as_raw_handle(),
        ObjectName: &raw const object,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle = ptr::null_mut();
    let mut result = IO_STATUS_BLOCK::default();
    // SAFETY: `attributes` points to `object`, `object` to the units of `name`
    // with their length in bytes, and `directory` is borrowed open; all of them
    // and the two out-values live across the call, which is synchronous.
    // `std::fs::Dir` wraps this call but is unstable (feature `dirfd`).
    let status = unsafe {
        NtCreateFile(
            &raw mut handle,
            access | SYNCHRONIZE,
            &raw const attributes,
            &raw mut result,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARE_ALL,
            disposition,
            kind | FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_FOR_BACKUP_INTENT
                | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        return Err(failure(directory, status));
    }
    // SAFETY: the call succeeded, so `handle` is open and has no other owner.
    Ok(File::from(unsafe { OwnedHandle::from_raw_handle(handle) }))
}

/// The error for `status` of a call relative to `directory`.
///
/// A directory that was turned into a link gives
/// `STATUS_REPARSE_POINT_NOT_RESOLVED`, on a share `STATUS_OBJECT_NAME_INVALID`.
/// Each has other causes too, so the directory itself is asked.
#[allow(unsafe_code)]
fn failure(directory: &File, status: NTSTATUS) -> io::Error {
    match status {
        STATUS_REPARSE_POINT_NOT_RESOLVED | STATUS_OBJECT_NAME_INVALID
            if directory.metadata().is_ok_and(|found| found.is_symlink()) =>
        {
            refused()
        }
        STATUS_DELETE_PENDING if is_removed(directory) => os_error(ERROR_FILE_NOT_FOUND),
        // SAFETY: the function takes a number and touches no memory of ours.
        _ => os_error(unsafe { RtlNtStatusToDosError(status) }),
    }
}

#[allow(unsafe_code)]
fn is_removed(directory: &File) -> bool {
    let mut found = FILE_STANDARD_INFO::default();
    // SAFETY: the class fills one FILE_STANDARD_INFO, whose size is passed; the
    // handle is borrowed open. `std` has no call that reports this field.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            FileStandardInfo,
            (&raw mut found).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    ok != 0 && found.DeletePending != 0
}

/// The attributes of the entry itself.
///
/// # Errors
///
/// As [`open`].
pub(crate) fn metadata(directory: &File, name: &Leaf) -> io::Result<std::fs::Metadata> {
    open(directory, name, FILE_READ_ATTRIBUTES)?.metadata()
}

/// Gives the open `entry` the name `name` in `directory` and replaces a file
/// of that name. `entry` was opened with `DELETE`.
///
/// # Errors
///
/// As [`open`]; the error for a target that is a directory.
pub(crate) fn rename(entry: &File, directory: &File, name: &Leaf) -> io::Result<()> {
    let flags = FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS;
    let mut status = set_name(entry, FileRenameInformationEx, flags, directory, name)?;
    // File systems and servers without the newer form know the older one.
    if matches!(
        status,
        STATUS_INVALID_PARAMETER | STATUS_INVALID_INFO_CLASS | STATUS_NOT_SUPPORTED
    ) {
        let replace = FILE_RENAME_REPLACE_IF_EXISTS;
        status = set_name(entry, FileRenameInformation, replace, directory, name)?;
    }
    match status {
        0.. => Ok(()),
        _ => Err(failure(directory, status)),
    }
}

/// Gives the open `entry` a second name, `name` in `directory`.
///
/// # Errors
///
/// As [`open`]; `AlreadyExists` when the name is taken.
pub(crate) fn hard_link(entry: &File, directory: &File, name: &Leaf) -> io::Result<()> {
    match set_name(entry, FileLinkInformation, 0, directory, name)? {
        0.. => Ok(()),
        status => Err(failure(directory, status)),
    }
}

/// Runs the rename or link class; `FILE_LINK_INFORMATION` has the layout of
/// `FILE_RENAME_INFORMATION`.
#[allow(unsafe_code)]
fn set_name(
    entry: &File,
    class: FILE_INFORMATION_CLASS,
    flags: u32,
    directory: &File,
    name: &Leaf,
) -> io::Result<NTSTATUS> {
    let bytes = size_of_val(name.0.as_slice());
    let total = size_of::<FILE_RENAME_INFORMATION>()
        .max(offset_of!(FILE_RENAME_INFORMATION, FileName) + bytes);
    let length = u32::try_from(total).map_err(|_| os_error(ERROR_INVALID_NAME))?;
    let mut buffer = vec![0u64; total.div_ceil(size_of::<u64>())];
    let mut result = IO_STATUS_BLOCK::default();
    // SAFETY: `buffer` is aligned for the structure and holds `total` bytes, so
    // the header and the `name.0.len()` units behind it are in bounds. Both
    // handles are borrowed open for this synchronous call. The Win32 form
    // refuses a directory handle, and `std::fs::Dir` is unstable.
    let status = unsafe {
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        (&raw mut (*info).Anonymous.Flags).write(flags);
        (&raw mut (*info).RootDirectory).write(directory.as_raw_handle());
        (&raw mut (*info).FileNameLength).write(bytes as u32);
        name.0
            .as_ptr()
            .copy_to_nonoverlapping((&raw mut (*info).FileName).cast(), name.0.len());
        NtSetInformationFile(
            entry.as_raw_handle(),
            &raw mut result,
            info.cast::<c_void>(),
            length,
            class,
        )
    };
    Ok(status)
}

/// Removes the entry itself; a link is removed, not what it leads to. A file
/// is removed also with the read-only attribute, as `std::fs::remove_file`
/// does; a directory is not, as in `std::fs::remove_dir`.
///
/// # Errors
///
/// As [`open`], `NotADirectory` or `IsADirectory` for the other kind, and
/// `DirectoryNotEmpty`.
pub(crate) fn remove(directory: &File, name: &Leaf, kind: Kind) -> io::Result<()> {
    let entry = nt_open(
        directory,
        &name.0,
        DELETE | FILE_READ_ATTRIBUTES,
        FILE_OPEN,
        match kind {
            Kind::NotDirectory => 0,
            Kind::Directory => FILE_DIRECTORY_FILE,
        },
    )?;
    if kind == Kind::NotDirectory && entry.metadata()?.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    remove_open(&entry, kind)
}

/// Removes the entry open as `entry`; see [`remove`] for the read-only
/// attribute, which only the newer form can ignore.
///
/// # Errors
///
/// `DirectoryNotEmpty`, or the refusal of the file system.
#[allow(unsafe_code)]
fn remove_open(entry: &File, kind: Kind) -> io::Result<()> {
    let mut flags = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
    if kind == Kind::NotDirectory {
        flags |= FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE;
    }
    let newer = FILE_DISPOSITION_INFO_EX { Flags: flags };
    // SAFETY: the class reads one FILE_DISPOSITION_INFO_EX, whose size is
    // passed; the handle is borrowed open. `std` removes only by path.
    let ok = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const newer).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // A share, for one, knows only the older form. These are the errors after
    // which `std::fs::remove_dir_all` uses it.
    if !matches!(
        error.raw_os_error().map(i32::cast_unsigned),
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION)
    ) {
        return Err(error);
    }
    let older = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: as above, for one FILE_DISPOSITION_INFO.
    let ok = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfo,
            (&raw const older).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Removes the directory `name` with everything in it, or the link of that
/// name. A link inside is removed, never entered.
///
/// # Errors
///
/// The first error of a call; what was removed until then stays removed.
pub(crate) fn remove_tree(directory: &File, name: Leaf) -> io::Result<()> {
    struct Level {
        name: Leaf,
        handle: File,
        left: Vec<OsString>,
    }
    // Not recursive: a tree can be deeper than the stack allows.
    let mut levels: Vec<Level> = Vec::new();
    let mut enter = Some(name);
    loop {
        if let Some(name) = enter.take() {
            let parent = levels.last().map_or(directory, |level| &level.handle);
            let handle = open(parent, &name, FILE_READ_ATTRIBUTES)?;
            let left = if handle.metadata()?.is_symlink() {
                Vec::new()
            } else {
                names(&handle)?
            };
            levels.push(Level { name, handle, left });
        }
        let Some(mut level) = levels.pop() else {
            return Ok(());
        };
        while let Some(child) = level.left.pop() {
            let child = Leaf::stored(&child)?;
            match remove(&level.handle, &child, Kind::NotDirectory) {
                Err(error) if error.kind() == io::ErrorKind::IsADirectory => {
                    enter = Some(child);
                    break;
                }
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        if enter.is_some() {
            levels.push(level);
            continue;
        }
        // On a share the name stays taken while a handle to it is open.
        drop(level.handle);
        let parent = levels.last().map_or(directory, |level| &level.handle);
        remove(parent, &level.name, Kind::Directory)?;
    }
}

/// The names in the open `directory`, without `.` and `..`.
///
/// # Errors
///
/// The refusal when `directory` is a link, before the listing or after it: a
/// link lists as an empty directory. Otherwise the error of the listing.
pub(crate) fn names(directory: &File) -> io::Result<Vec<OsString>> {
    refuse_link(directory)?;
    #[cfg(test)]
    tests::before_listing();
    let found = list(directory)?;
    refuse_link(directory)?;
    Ok(found)
}

fn refuse_link(directory: &File) -> io::Result<()> {
    if directory.metadata()?.is_symlink() {
        return Err(refused());
    }
    Ok(())
}

#[allow(unsafe_code)]
fn list(directory: &File) -> io::Result<Vec<OsString>> {
    const WORDS: usize = 8 * 1024;
    // An empty name opens the directory again, with the access to list it.
    let listed = nt_open(
        directory,
        &[],
        FILE_LIST_DIRECTORY,
        FILE_OPEN,
        FILE_DIRECTORY_FILE,
    )?;
    let mut found = Vec::new();
    let mut buffer = vec![0u64; WORDS];
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: `buffer` is aligned for the entries and its size in bytes is
        // passed; the handle is open. `std` lists only by path.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                listed.as_raw_handle(),
                class,
                buffer.as_mut_ptr().cast(),
                size_of_val(buffer.as_slice()) as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            return match error.raw_os_error().map(i32::cast_unsigned) {
                Some(ERROR_NO_MORE_FILES | ERROR_FILE_NOT_FOUND) => Ok(found),
                _ => Err(error),
            };
        }
        class = FileFullDirectoryInfo;
        collect_names(&buffer, &mut found);
    }
}

/// Appends the names of one filled buffer.
fn collect_names(buffer: &[u64], found: &mut Vec<OsString>) {
    let units: Vec<u16> = buffer
        .iter()
        .flat_map(|word| [0, 16, 32, 48].map(|shift| (word >> shift) as u16))
        .collect();
    let long = |at: usize| usize::from(units[at]) | usize::from(units[at + 1]) << 16;
    let mut at = 0;
    loop {
        let start = at + offset_of!(FILE_FULL_DIR_INFO, FileName) / 2;
        let length = long(at + offset_of!(FILE_FULL_DIR_INFO, FileNameLength) / 2) / 2;
        let name = OsString::from_wide(&units[start..start + length]);
        if name != "." && name != ".." {
            found.push(name);
        }
        match long(at + offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset) / 2) {
            0 => return,
            next => at += next / 2,
        }
    }
}

#[cfg(test)]
mod tests;
