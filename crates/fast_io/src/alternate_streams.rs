//! NTFS alternate data streams of an entry: their names and contents.
//!
//! The entry is opened first and each stream through that handle, so a stream
//! of an entry below the destination cannot come from, or go to, another place
//! when a directory of the path is replaced meanwhile. No upstream
//! counterpart: upstream rsync has no Windows xattr backend.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, FILE_GENERIC_WRITE};

use crate::win_at;
use crate::win_held_dir::{LastName, Outside, open_entry};

/// Suffix NTFS appends to every data stream name it enumerates.
const DATA_SUFFIX: &str = ":$DATA";

/// Opens the entry whose streams are meant: with `follow` what a link leads to,
/// else the link itself.
fn entry(path: &Path, follow: bool) -> io::Result<File> {
    let last = if follow {
        LastName::Followed
    } else {
        LastName::Itself
    };
    open_entry(path, 0, last, Outside::Allowed)
}

/// Lists the named data streams of `path`, without the `:` prefix and
/// `:$DATA` suffix NTFS reports. The unnamed primary stream (`::$DATA`, the
/// file's contents) and non-data streams are omitted.
///
/// # Errors
///
/// The refusal of a link that leaves the destination
/// ([`crate::is_symlink_refusal`]), or the OS error when the streams cannot be
/// enumerated. A path with no streams at all yields an empty list.
pub fn list_names(path: &Path, follow: bool) -> io::Result<Vec<OsString>> {
    let reported = win_at::stream_names(&entry(path, follow)?)?;
    Ok(reported
        .iter()
        .filter_map(|name| parse_stream_name(name))
        .collect())
}

/// Turns a reported stream name (`:name:$DATA`) into `name`, or `None` for the
/// primary stream and non-data streams.
fn parse_stream_name(reported: &OsStr) -> Option<OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let units: Vec<u16> = reported.encode_wide().collect();
    let suffix: Vec<u16> = DATA_SUFFIX.encode_utf16().collect();
    let name = units
        .strip_prefix(&[u16::from(b':')])?
        .strip_suffix(suffix.as_slice())?;
    (!name.is_empty()).then(|| OsString::from_wide(name))
}

/// Reads the whole stream `name` of `path`.
///
/// # Errors
///
/// As [`list_names`]; `NotFound` when there is no such stream or entry.
pub fn read(path: &Path, name: &OsStr, follow: bool) -> io::Result<Vec<u8>> {
    let mut value = Vec::with_capacity(256);
    win_at::open_stream(&entry(path, follow)?, name, FILE_GENERIC_READ, false)?
        .read_to_end(&mut value)?;
    Ok(value)
}

/// Creates or replaces the stream `name` of `path`; an empty `value` leaves an
/// empty stream.
///
/// # Errors
///
/// As [`list_names`], or the refusal of the file system.
pub fn write(path: &Path, name: &OsStr, value: &[u8], follow: bool) -> io::Result<()> {
    win_at::open_stream(&entry(path, follow)?, name, FILE_GENERIC_WRITE, true)?.write_all(value)
}

/// Removes the stream `name` of `path`.
///
/// # Errors
///
/// As [`read`], or the refusal of the file system.
pub fn remove(path: &Path, name: &OsStr, follow: bool) -> io::Result<()> {
    win_at::remove_stream(&entry(path, follow)?, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stream_name_strips_prefix_and_suffix() {
        for (reported, name) in [(":foo:$DATA", "foo"), (":caf\u{e9}:$DATA", "caf\u{e9}")] {
            let parsed = parse_stream_name(OsStr::new(reported));
            assert_eq!(parsed, Some(OsString::from(name)));
        }
    }

    #[test]
    fn parse_stream_name_skips_the_primary_and_non_data_streams() {
        for reported in ["::$DATA", ":foo:$INDEX_ALLOCATION", "foo:$DATA", ""] {
            assert_eq!(parse_stream_name(OsStr::new(reported)), None, "{reported}");
        }
    }

    /// Streams written through the ordinary file API are listed by name,
    /// and the file's own contents are not.
    #[test]
    fn list_names_reports_written_streams_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        std::fs::write(&file, b"contents").expect("write");
        assert_eq!(list_names(&file, true).expect("list"), [""; 0]);
        let mut stream = file.clone().into_os_string();
        stream.push(":alpha:$DATA");
        std::fs::write(&stream, b"a").expect("write stream");
        assert_eq!(list_names(&file, true).expect("list"), ["alpha"]);
        assert_eq!(read(&file, "alpha".as_ref(), true).expect("read"), b"a");
    }

    /// More names than one call returns at first are all listed.
    #[test]
    fn list_names_reports_many_streams() {
        let dir = tempfile::tempdir().expect("tempdir");
        let names: Vec<OsString> = (100..200)
            .map(|at| format!("{at}{}", "x".repeat(97)).into())
            .collect();
        for name in &names {
            write(dir.path(), name, b"v", true).expect("write");
        }
        let mut found = list_names(dir.path(), true).expect("list");
        found.sort();
        assert_eq!(found, names);
    }

    #[test]
    fn a_missing_entry_reports_the_os_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing");
        let error = list_names(&missing, true).expect_err("missing path");
        assert_eq!(error.raw_os_error(), Some(2));
        let error = read(dir.path(), "none".as_ref(), true).expect_err("missing stream");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    /// A name that would reach past the stream is no stream name.
    #[test]
    fn a_name_with_a_separator_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["", r"a\b", "a/b", "a:b", "a\0b"] {
            let error = write(dir.path(), name.as_ref(), b"v", true).expect_err(name);
            assert_eq!(error.raw_os_error(), Some(123), "{name:?}");
        }
    }

    /// The streams of a file in a held directory stay with that file when a
    /// link takes the name of the directory.
    #[test]
    fn a_replaced_directory_does_not_lead_the_streams_away() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        for directory in [&root.join("a"), &outside] {
            std::fs::create_dir_all(directory).expect("directory");
            std::fs::write(directory.join("f"), b"x").expect("f");
        }
        crate::confinement::set_entered_destination(&root).expect("enter");
        let file = root.join("a").join("f");
        write(&file, "old".as_ref(), b"1", true).expect("write");
        std::fs::rename(root.join("a"), root.join("moved")).expect("move a");
        crate::win_symlink::create_directory_symlink_or_junction(&outside, &root.join("a"))
            .expect("link");
        write(&file, "new".as_ref(), b"2", true).expect("write");
        remove(&file, "old".as_ref(), true).expect("remove");
        assert_eq!(list_names(&file, true).expect("list"), ["new"]);
        crate::confinement::clear_entered_destination();
        let moved = root.join("moved").join("f");
        assert_eq!(list_names(&moved, true).expect("moved"), ["new"]);
        assert_eq!(
            list_names(&outside.join("f"), true).expect("outside"),
            [""; 0]
        );
    }

    /// Without `follow` the streams are those of the link; with it a link that
    /// leaves the destination is refused.
    #[test]
    fn a_link_keeps_its_own_streams() {
        use std::os::windows::fs::symlink_file;
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("root");
        std::fs::create_dir(&root).expect("root");
        let outside = temp.path().join("outside");
        std::fs::write(&outside, b"x").expect("outside");
        symlink_file(r"..\outside", root.join("link")).expect("link");
        crate::confinement::set_entered_destination(&root).expect("enter");
        let link = root.join("link");
        write(&link, "own".as_ref(), b"1", false).expect("the link");
        assert_eq!(list_names(&link, false).expect("the link"), ["own"]);
        let error = write(&link, "own".as_ref(), b"1", true).expect_err("leaves");
        assert!(crate::is_symlink_refusal(&error), "{error}");
        assert_eq!(list_names(&outside, true).expect("outside"), [""; 0]);
        crate::confinement::clear_entered_destination();
    }
}
