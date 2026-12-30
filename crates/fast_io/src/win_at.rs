//! Calls on an entry named relative to an open directory: the Windows
//! counterparts of `openat`, `mkdirat`, `renameat`, `linkat` and `unlinkat`.
//!
//! The last name is always opened as itself, never followed; only
//! [`open_through`] differs. When the open directory was turned into a link in
//! place, or was removed, every call here fails and nothing is changed anywhere
//! else.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_INFORMATION_CLASS, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_IF, FILE_OPEN_REPARSE_POINT, FILE_OVERWRITE_IF,
    FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS,
    FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT, FileLinkInformation,
    FileRenameInformation, FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_BUSY, ERROR_FILE_NOT_FOUND, ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION, ERROR_INVALID_NAME,
    ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, NTSTATUS,
    OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, STATUS_ACCESS_DENIED, STATUS_DELETE_PENDING,
    STATUS_INVALID_INFO_CLASS, STATUS_INVALID_PARAMETER, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_INVALID, STATUS_REPARSE_POINT_NOT_RESOLVED, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_ATTRIBUTE_TEMPORARY, FILE_BASIC_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO,
    FILE_STREAM_INFO, FILE_WRITE_ATTRIBUTES, FileBasicInfo, FileDispositionInfo,
    FileDispositionInfoEx, FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileStandardInfo,
    FileStreamInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW, SYNCHRONIZE,
    SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
use windows_sys::Win32::System::SystemServices::FILE_NAMED_STREAMS;

use crate::reparse_point::{LinkTarget, target_of};
use crate::win_held_dir::refused;

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// The attributes that `SetFileAttributesW` sets
/// (<https://learn.microsoft.com/windows/win32/api/fileapi/nf-fileapi-setfileattributesw>).
/// The others, such as compressed or sparse, tell the state of the entry.
const SETTABLE: u32 = FILE_ATTRIBUTE_READONLY
    | FILE_ATTRIBUTE_HIDDEN
    | FILE_ATTRIBUTE_SYSTEM
    | FILE_ATTRIBUTE_ARCHIVE
    | FILE_ATTRIBUTE_TEMPORARY
    | FILE_ATTRIBUTE_OFFLINE
    | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;

/// A name inside a directory, exactly as the file system stores it.
///
/// A call relative to a handle uses the name as it is, while a path drops dots
/// and spaces at the end of a name. NTFS keeps `g` and `g.` apart, so a name
/// that was not listed goes through [`std::path::absolute`] first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Leaf(Vec<u16>);

impl Leaf {
    /// # Errors
    ///
    /// `ERROR_INVALID_NAME` for a name that is empty, which would mean the
    /// directory itself, or that holds a separator or a colon: `x\y` would pass
    /// through `x` unchecked, and `x:y` means a stream of `x`.
    pub(crate) fn new(name: &OsStr) -> io::Result<Self> {
        let units: Vec<u16> = name.encode_wide().collect();
        if units.is_empty()
            || units
                .iter()
                .any(|unit| b"\\/:".map(u16::from).contains(unit))
        {
            return Err(os_error(ERROR_INVALID_NAME));
        }
        Ok(Self(units))
    }
}

/// Whether a path may read `name` in another way than it is written: it ends
/// in a dot or a space, or it names a device, such as `NUL`, `con.txt` or
/// `COM1`.
///
/// <https://learn.microsoft.com/dotnet/standard/io/file-path-formats> and
/// <https://learn.microsoft.com/windows/win32/fileio/naming-a-file>
pub(crate) fn path_changes(name: &OsStr) -> bool {
    let text = name.to_string_lossy();
    if text.ends_with(['.', ' ']) {
        return true;
    }
    let stem = text
        .split(['.', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    if !(3..=7).contains(&stem.len()) {
        return false;
    }
    let stem = stem.to_ascii_uppercase();
    let numbered = |device: &str| {
        stem.strip_prefix(device)
            .is_some_and(|number| number.chars().count() == 1)
    };
    ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || numbered("COM")
        || numbered("LPT")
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

/// Opens the file `name` for writing and keeps its content; with `create` it is
/// made when it does not exist.
///
/// # Errors
///
/// As [`open`] and [`content`]; the error for a directory.
pub(crate) fn open_in_place(directory: &File, name: &Leaf, create: bool) -> io::Result<File> {
    let disposition = if create { FILE_OPEN_IF } else { FILE_OPEN };
    let access = FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES;
    let file = nt_open(
        directory,
        &name.0,
        access,
        disposition,
        FILE_NON_DIRECTORY_FILE,
    )?;
    content(file, || open_through(directory, name, access))
}

/// Opens the file `name` with the content that its file system gives, not the
/// data that is stored for a reparse point. A link at that name is followed, so
/// the result needs [`content`].
///
/// # Errors
///
/// As [`open`].
pub(crate) fn open_through(directory: &File, name: &Leaf, access: u32) -> io::Result<File> {
    nt_open_with(
        directory,
        &name.0,
        access,
        FILE_OPEN,
        FILE_ATTRIBUTE_NORMAL,
        FILE_NON_DIRECTORY_FILE,
    )
}

/// The handle for the content of the file that was `opened` as an entry.
///
/// A reparse point is not always a link. Data Deduplication and cloud folders
/// store a file as one, and opened as an entry it shows what is stored: holes,
/// not the content. Then `again`, the same open without that flag, gives the
/// content, and it must have reached the same file.
///
/// # Errors
///
/// The refusal of a link, also of one that took the name meanwhile; the error of
/// `again`.
pub(crate) fn content(opened: File, again: impl FnOnce() -> io::Result<File>) -> io::Result<File> {
    const STORED_ELSEWHERE: u32 = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    let found = opened.metadata()?;
    if found.is_symlink() {
        return Err(refused());
    }
    if found.is_dir() || found.file_attributes() & STORED_ELSEWHERE == 0 {
        return Ok(opened);
    }
    let content = again()?;
    match crate::same_fs::same_open_file(&opened, &content) {
        Some(true) => Ok(content),
        _ => Err(refused()),
    }
}

/// Opens `directory` itself once more, for another `access`.
///
/// # Errors
///
/// As [`open`].
pub(crate) fn open_again(directory: &File, access: u32) -> io::Result<File> {
    nt_open(directory, &[], access, FILE_OPEN, 0)
}

/// Opens the named data stream `name` of the open `entry` for `access`; with
/// `replace` it is created, or emptied when it exists.
///
/// # Errors
///
/// `ERROR_INVALID_NAME` for a name that is empty or holds a separator or a
/// colon; `NotFound` when there is no such stream; `ERROR_NOT_SUPPORTED` when
/// one is to be created on a volume without streams, such as FAT.
pub(crate) fn open_stream(
    entry: &File,
    name: &OsStr,
    access: u32,
    replace: bool,
) -> io::Result<File> {
    let units: Vec<u16> = name.encode_wide().collect();
    let separators = b"\\/:\0".map(u16::from);
    if units.is_empty() || units.iter().any(|unit| separators.contains(unit)) {
        return Err(os_error(ERROR_INVALID_NAME));
    }
    let colon = u16::from(b':');
    let stream: Vec<u16> = std::iter::once(colon)
        .chain(units)
        .chain(":$DATA".encode_utf16())
        .collect();
    let disposition = if replace {
        FILE_OVERWRITE_IF
    } else {
        FILE_OPEN
    };
    nt_open(entry, &stream, access, disposition, 0).map_err(|error| {
        // FAT reports a missing path or a bad name instead.
        match has_no_streams(entry) {
            true if replace => os_error(ERROR_NOT_SUPPORTED),
            true => os_error(ERROR_FILE_NOT_FOUND),
            false => error,
        }
    })
}

/// Whether the volume of `entry` says that it keeps no named streams.
#[allow(unsafe_code)]
fn has_no_streams(entry: &File) -> bool {
    let mut flags = 0;
    // SAFETY: only the flags are asked for, all other out-values are null as the
    // call allows; the handle is borrowed open. `std` has no such call.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            entry.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut flags,
            ptr::null_mut(),
            0,
        )
    };
    ok != 0 && flags & FILE_NAMED_STREAMS == 0
}

/// Removes the named data stream `name` of the open `entry`.
///
/// # Errors
///
/// As [`open_stream`], or the refusal of the file system.
pub(crate) fn remove_stream(entry: &File, name: &OsStr) -> io::Result<()> {
    remove_open(&open_stream(entry, name, DELETE, false)?, true)
}

/// The names of the data streams of the open `entry` as Windows reports them:
/// `::$DATA` for the content, `:name:$DATA` for a named one.
///
/// # Errors
///
/// The error of the call; none for an entry without streams, or on a volume
/// that has none.
///
/// upstream: xattrs.c:166 `get_xattr_names()` - `ENOTSUP` is an empty list.
#[allow(unsafe_code)]
pub(crate) fn stream_names(entry: &File) -> io::Result<Vec<OsString>> {
    let mut words = 1024;
    loop {
        let mut buffer = vec![0u64; words];
        // SAFETY: `buffer` is aligned for the entries and its size in bytes is
        // passed; the handle is borrowed open. `std` lists no streams.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                entry.as_raw_handle(),
                FileStreamInfo,
                buffer.as_mut_ptr().cast(),
                size_of_val(buffer.as_slice()) as u32,
            )
        };
        if ok != 0 {
            let mut found = Vec::new();
            collect_names(&buffer, &STREAM_ENTRY, &mut found);
            return Ok(found);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error().map(i32::cast_unsigned) {
            Some(ERROR_MORE_DATA) => words *= 4,
            Some(ERROR_HANDLE_EOF) => return Ok(Vec::new()),
            // FAT32 and exFAT: ERROR_INVALID_PARAMETER.
            _ if has_no_streams(entry) => return Ok(Vec::new()),
            _ => return Err(error),
        }
    }
}

/// Sets the attributes of the open `entry` that a program may set, as
/// `SetFileAttributesW` does. `entry` was opened with `FILE_WRITE_ATTRIBUTES`.
///
/// `File::set_permissions` cannot take away the only attribute of a file: for
/// the call by handle, no attribute means no change.
///
/// # Errors
///
/// The refusal of the file system.
#[allow(unsafe_code)]
pub(crate) fn set_attributes(entry: &File, attributes: u32) -> io::Result<()> {
    let info = FILE_BASIC_INFO {
        FileAttributes: (attributes & SETTABLE) | FILE_ATTRIBUTE_NORMAL,
        ..Default::default()
    };
    // SAFETY: the class reads one FILE_BASIC_INFO, whose size is passed; a time
    // of zero is left as it is; the handle is borrowed open.
    let ok = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileBasicInfo,
            (&raw const info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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

/// [`create`] of a file that is hidden, a system file or encrypted when `source`
/// is, as `CopyFileExW` makes it. A file system that cannot encrypt gives a file
/// that is not encrypted.
///
/// # Errors
///
/// As [`create`].
pub(crate) fn create_like(
    directory: &File,
    name: &Leaf,
    source: &std::fs::Metadata,
) -> io::Result<File> {
    let create = |attributes| {
        nt_open_with(
            directory,
            &name.0,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            FILE_CREATE,
            attributes,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
        )
    };
    let shown = source.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM);
    if source.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        // Any other refusal comes back from the second call.
        if let Ok(file) = create(shown | FILE_ATTRIBUTE_ENCRYPTED) {
            return Ok(file);
        }
    }
    create(shown | FILE_ATTRIBUTE_NORMAL)
}

/// Opens or creates the entry itself: a link is not followed.
fn nt_open(
    directory: &File,
    name: &[u16],
    access: u32,
    disposition: u32,
    kind: u32,
) -> io::Result<File> {
    let kind = kind | FILE_OPEN_REPARSE_POINT;
    let attributes = FILE_ATTRIBUTE_NORMAL;
    nt_open_with(directory, name, access, disposition, attributes, kind)
}

#[allow(unsafe_code)]
fn nt_open_with(
    directory: &File,
    name: &[u16],
    access: u32,
    disposition: u32,
    attributes: u32,
    options: u32,
) -> io::Result<File> {
    let bytes = u16::try_from(size_of_val(name)).map_err(|_| os_error(ERROR_INVALID_NAME))?;
    let object = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_ptr().cast_mut(),
    };
    let place = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: directory.as_raw_handle(),
        ObjectName: &raw const object,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut handle = ptr::null_mut();
    let mut result = IO_STATUS_BLOCK::default();
    // SAFETY: `place` points to `object`, `object` to the units of `name`
    // with their length in bytes, and `directory` is borrowed open; all of them
    // and the two out-values live across the call, which is synchronous.
    // `std::fs::Dir` wraps this call but is unstable (feature `dirfd`).
    let status = unsafe {
        NtCreateFile(
            &raw mut handle,
            access | SYNCHRONIZE,
            &raw const place,
            &raw mut result,
            ptr::null(),
            attributes,
            SHARE_ALL,
            disposition,
            options | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null(),
            0,
        )
    };
    if status < 0 {
        // An entry that is being removed is gone for whoever opens it.
        if status == STATUS_DELETE_PENDING && disposition == FILE_OPEN {
            return Err(os_error(ERROR_FILE_NOT_FOUND));
        }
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
/// of that name, also a read-only one. `entry` was opened with `DELETE`.
///
/// # Errors
///
/// As [`open`]; the error for a target that is a directory.
pub(crate) fn rename(entry: &File, directory: &File, name: &Leaf) -> io::Result<()> {
    // As Cygwin's `rename()`: the attribute does not protect the name.
    let flags = FILE_RENAME_REPLACE_IF_EXISTS
        | FILE_RENAME_POSIX_SEMANTICS
        | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE;
    let mut status = set_name(entry, FileRenameInformationEx, flags, directory, name)?;
    // File systems and servers without the newer form know the older one.
    if matches!(
        status,
        STATUS_INVALID_PARAMETER | STATUS_INVALID_INFO_CLASS | STATUS_NOT_SUPPORTED
    ) {
        status = rename_older(entry, directory, name)?;
    }
    match status {
        0.. => Ok(()),
        _ => Err(failure(directory, status)),
    }
}

/// [`rename`] in the older form, which refuses a read-only target: the target
/// loses the attribute first, and gets it back when it cannot be replaced.
fn rename_older(entry: &File, directory: &File, name: &Leaf) -> io::Result<NTSTATUS> {
    let replace = || {
        let flags = FILE_RENAME_REPLACE_IF_EXISTS;
        set_name(entry, FileRenameInformation, flags, directory, name)
    };
    let refused = replace()?;
    if refused != STATUS_ACCESS_DENIED {
        return Ok(refused);
    }
    // The target is closed again before the rename: open, it stays in place.
    let set_target =
        |attributes| set_attributes(&open(directory, name, FILE_WRITE_ATTRIBUTES)?, attributes);
    let before = match metadata(directory, name) {
        Ok(target) if !target.is_dir() => target.file_attributes(),
        _ => return Ok(refused),
    };
    if before & FILE_ATTRIBUTE_READONLY == 0
        || set_target(before & !FILE_ATTRIBUTE_READONLY).is_err()
    {
        return Ok(refused);
    }
    let status = replace()?;
    if status < 0 {
        // The refusal of the rename is the error to report.
        let _ = set_target(before);
    }
    Ok(status)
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

/// Removes the entry itself; a link is removed, not what it leads to.
///
/// A read-only file is removed where the file system knows the newer form of
/// the call, as NTFS does and FAT or a share does not; so it is with
/// `std::fs::remove_file`. A read-only directory is kept, as by
/// `std::fs::remove_dir`.
///
/// # Errors
///
/// As [`open`], `NotADirectory` or `IsADirectory` for the other kind,
/// `DirectoryNotEmpty`, and the error of [`refuse_mounted`].
pub(crate) fn remove(directory: &File, name: &Leaf, kind: Kind) -> io::Result<()> {
    remove_entry(directory, name, kind, kind == Kind::NotDirectory)
}

fn remove_entry(
    directory: &File,
    name: &Leaf,
    kind: Kind,
    ignore_read_only: bool,
) -> io::Result<()> {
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
    let found = entry.metadata()?;
    if kind == Kind::NotDirectory && found.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    refuse_mounted(&entry, &found)?;
    remove_open(&entry, ignore_read_only)
}

/// Whether the open `entry` is a folder where a volume is mounted, whoever
/// mounted it. `found` is its metadata.
///
/// # Errors
///
/// The error of reading where the entry leads.
pub(crate) fn is_mounted(entry: &File, found: &std::fs::Metadata) -> io::Result<bool> {
    Ok(found.is_symlink() && target_of(entry)? == LinkTarget::Mounted)
}

/// Refuses to remove or replace the open `entry` when a volume is mounted
/// there: the mount would be gone, and what is copied next would land on the
/// volume that holds the folder. `found` is its metadata.
///
/// # Errors
///
/// `ERROR_BUSY`, as `EBUSY` of `rmdir(2)` on a mount point, or the error of
/// [`is_mounted`].
pub(crate) fn refuse_mounted(entry: &File, found: &std::fs::Metadata) -> io::Result<()> {
    if is_mounted(entry, found)? {
        return Err(os_error(ERROR_BUSY));
    }
    Ok(())
}

/// Removes the entry open as `entry`; only the newer form can ignore the
/// read-only attribute.
///
/// # Errors
///
/// `DirectoryNotEmpty`, or the refusal of the file system.
#[allow(unsafe_code)]
fn remove_open(entry: &File, ignore_read_only: bool) -> io::Result<()> {
    let mut flags = FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS;
    if ignore_read_only {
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
    match error.raw_os_error().map(i32::cast_unsigned) {
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION) => {
            remove_open_older(entry)
        }
        _ => Err(error),
    }
}

/// [`remove_open`] in the older form: the name is free when the last handle to
/// the entry is closed.
#[allow(unsafe_code)]
fn remove_open_older(entry: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: the class reads one FILE_DISPOSITION_INFO, whose size is passed;
    // the handle is borrowed open. `std` removes only by path.
    let ok = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `Ok(None)` for an entry that is gone.
fn unless_gone<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Removes the directory `name` with everything in it, or the link of that
/// name. A link inside is removed, never entered. What another program removes
/// meanwhile is passed over, and a read-only directory is removed, as by
/// `std::fs::remove_dir_all`. Unlike there each removal is tried once.
///
/// upstream: `rsync-3.5.2/delete.c:191-270` `delete_item()` tries once.
///
/// # Errors
///
/// `NotFound` when there is no such entry; else the first error of a call, and
/// what was removed until then stays removed.
pub(crate) fn remove_tree(directory: &File, name: Leaf) -> io::Result<()> {
    struct Level {
        name: Leaf,
        handle: File,
        left: Vec<OsString>,
    }
    let enter = |parent: &File, name: Leaf| {
        let handle = open(parent, &name, FILE_READ_ATTRIBUTES)?;
        let left = if handle.metadata()?.is_symlink() {
            Vec::new()
        } else {
            names(&handle)?
        };
        io::Result::Ok(Level { name, handle, left })
    };
    // Not recursive: a tree can be deeper than the stack allows.
    let mut levels = vec![enter(directory, name)?];
    while let Some(level) = levels.last_mut() {
        if let Some(child) = level.left.pop() {
            let child = Leaf::new(&child)?;
            match remove_entry(&level.handle, &child, Kind::NotDirectory, true) {
                Err(error) if error.kind() == io::ErrorKind::IsADirectory => {
                    let below = unless_gone(enter(&level.handle, child))?;
                    levels.extend(below);
                }
                removed => {
                    unless_gone(removed)?;
                }
            }
            continue;
        }
        let Some(Level { name, handle, .. }) = levels.pop() else {
            break;
        };
        // On a share the name stays taken while a handle to it is open.
        drop(handle);
        let parent = levels.last().map_or(directory, |level| &level.handle);
        unless_gone(remove_entry(parent, &name, Kind::Directory, true))?;
    }
    Ok(())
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
        collect_names(&buffer, &DIRECTORY_ENTRY, &mut found);
    }
}

/// Where a listed entry keeps what [`collect_names`] reads, in bytes.
struct EntryLayout {
    next: usize,
    length: usize,
    name: usize,
}

const DIRECTORY_ENTRY: EntryLayout = EntryLayout {
    next: offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset),
    length: offset_of!(FILE_FULL_DIR_INFO, FileNameLength),
    name: offset_of!(FILE_FULL_DIR_INFO, FileName),
};

const STREAM_ENTRY: EntryLayout = EntryLayout {
    next: offset_of!(FILE_STREAM_INFO, NextEntryOffset),
    length: offset_of!(FILE_STREAM_INFO, StreamNameLength),
    name: offset_of!(FILE_STREAM_INFO, StreamName),
};

/// Appends the names of one filled buffer, without `.` and `..`.
fn collect_names(buffer: &[u64], layout: &EntryLayout, found: &mut Vec<OsString>) {
    let units: Vec<u16> = buffer
        .iter()
        .flat_map(|word| [0, 16, 32, 48].map(|shift| (word >> shift) as u16))
        .collect();
    let long = |at: usize| usize::from(units[at]) | usize::from(units[at + 1]) << 16;
    let mut at = 0;
    loop {
        let start = at + layout.name / 2;
        let length = long(at + layout.length / 2) / 2;
        let name = OsString::from_wide(&units[start..start + length]);
        if name != "." && name != ".." {
            found.push(name);
        }
        match long(at + layout.next / 2) {
            0 => return,
            next => at += next / 2,
        }
    }
}

#[cfg(test)]
mod tests;
