//! Names of the NTFS alternate data streams attached to a path.
//!
//! A named stream is opened as `path:name:$DATA` through the ordinary file
//! APIs, so only enumeration needs `FindFirstStreamW` / `FindNextStreamW`.
//! No upstream counterpart: upstream rsync has no Windows xattr backend.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_HANDLE_EOF, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, WIN32_FIND_STREAM_DATA,
};

use crate::to_extended_path;

/// Suffix NTFS appends to every data stream name it enumerates.
const DATA_SUFFIX: &str = ":$DATA";

/// Lists the named data streams of `path`, without the `:` prefix and
/// `:$DATA` suffix NTFS reports. The unnamed primary stream (`::$DATA`, the
/// file's contents) and non-data streams are omitted.
///
/// # Errors
///
/// Returns the OS error when the streams cannot be enumerated, except that
/// a path with no streams at all yields an empty list.
pub fn list_names(path: &Path) -> io::Result<Vec<OsString>> {
    let wide: Vec<u16> = to_extended_path(path)
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut data = WIN32_FIND_STREAM_DATA {
        StreamSize: 0,
        cStreamName: [0; 296],
    };
    // SAFETY: `wide` is NUL-terminated and `data` is a live
    // `WIN32_FIND_STREAM_DATA`, the type `FindStreamInfoStandard` fills;
    // `dwflags` is reserved and must be zero.
    let handle = unsafe {
        FindFirstStreamW(
            wide.as_ptr(),
            FindStreamInfoStandard,
            (&raw mut data).cast(),
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return end_or_error(Vec::new());
    }
    let handle = FindHandle(handle);

    let mut names = Vec::new();
    loop {
        names.extend(parse_stream_name(&data.cStreamName));
        // SAFETY: `handle.0` is a live stream-search handle and `data` is
        // the same buffer type the search was opened with.
        if unsafe { FindNextStreamW(handle.0, (&raw mut data).cast()) } == 0 {
            return end_or_error(names);
        }
    }
}

/// Ends a search on its documented "no more streams" errors, and reports
/// any other error.
fn end_or_error(names: Vec<OsString>) -> io::Result<Vec<OsString>> {
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(code) if code == ERROR_HANDLE_EOF as i32 || code == ERROR_NO_MORE_FILES as i32 => {
            Ok(names)
        }
        _ => Err(error),
    }
}

/// Turns a reported stream name (`:name:$DATA`, NUL-terminated) into `name`,
/// or `None` for the primary stream and non-data streams.
fn parse_stream_name(raw: &[u16]) -> Option<OsString> {
    let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let reported = raw[..len].strip_prefix(&[u16::from(b':')])?;
    let suffix: Vec<u16> = DATA_SUFFIX.encode_utf16().collect();
    let name = reported.strip_suffix(suffix.as_slice())?;
    (!name.is_empty()).then(|| OsString::from_wide(name))
}

/// A stream-search handle, closed on drop.
struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from `FindFirstStreamW`, is valid, and is
        // closed only here.
        unsafe {
            FindClose(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn parse_stream_name_strips_prefix_and_suffix() {
        assert_eq!(
            parse_stream_name(&wide(":foo:$DATA\0extra")),
            Some(OsString::from("foo"))
        );
        assert_eq!(
            parse_stream_name(&wide(":caf\u{e9}:$DATA")),
            Some(OsString::from("caf\u{e9}"))
        );
    }

    #[test]
    fn parse_stream_name_skips_the_primary_and_non_data_streams() {
        assert_eq!(parse_stream_name(&wide("::$DATA\0")), None);
        assert_eq!(parse_stream_name(&wide(":foo:$INDEX_ALLOCATION\0")), None);
        assert_eq!(parse_stream_name(&wide("foo:$DATA\0")), None);
        assert_eq!(parse_stream_name(&[]), None);
    }

    /// Streams written through the ordinary file API are listed by name,
    /// and the file's own contents are not.
    #[test]
    fn list_names_reports_written_streams_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"contents").expect("write");
        let mut stream = file.clone().into_os_string();
        stream.push(":alpha:$DATA");
        std::fs::write(&stream, b"a").expect("write stream");
        assert_eq!(list_names(&file).expect("list"), [OsString::from("alpha")]);
    }

    #[test]
    fn list_names_of_a_missing_path_reports_the_os_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = list_names(&dir.path().join("missing")).expect_err("missing path");
        assert_eq!(err.raw_os_error(), Some(2));
    }
}
