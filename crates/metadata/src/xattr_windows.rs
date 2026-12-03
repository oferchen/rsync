//! Windows extended-attribute backend backed by NTFS Alternate Data Streams.
//!
//! POSIX-style "extended attributes" map naturally onto NTFS ADS: each named
//! attribute is exposed as an alternate data stream attached to the file.
//! The stream syntax `path:streamname:$DATA` lets standard Win32 file APIs
//! read, write, and delete individual streams. Listing all streams attached
//! to a file requires the dedicated `FindFirstStreamW`/`FindNextStreamW`
//! pair, which iterates every named data stream regardless of size.
//!
//! # Mapping
//!
//! - `list_attributes(path)` enumerates the named data streams through
//!   `fast_io::alternate_streams::list_names`, which drops the unnamed
//!   primary stream `::$DATA` and the `:`/`:$DATA` decoration so the name
//!   matches the POSIX semantics expected by upstream rsync.
//! - `read_attribute(path, name)` opens `path:name:$DATA` with
//!   [`File::open`] and reads the whole stream. `ERROR_FILE_NOT_FOUND` and
//!   `ERROR_PATH_NOT_FOUND` map to `Ok(None)`, mirroring `xattr::get` on
//!   POSIX systems.
//! - `write_attribute(path, name, value)` creates or truncates the stream
//!   (`CREATE_ALWAYS`) and writes the value.
//! - `remove_attribute(path, name)` deletes the stream path. Missing streams
//!   return `Ok(())` so callers can blindly clear stale entries during sync.
//!
//! # Cross-platform parity
//!
//! Stream names are returned as `OsString`s decoded from the UTF-16 buffer
//! supplied by the kernel. The wider `xattr` module converts these to the
//! protocol's UTF-8 byte representation. Non-ASCII names are preserved
//! losslessly via the standard `OsStringExt::from_wide` round-trip.
//!
//! # Upstream Reference
//!
//! Upstream rsync 3.5.1 has no native Windows xattr backend; the closest
//! Unix counterpart is `xattrs.c:rsync_xal_get()`/`set_xattr()`, which we
//! mirror at the higher [`crate::xattr`] layer. This module supplies the
//! per-attribute primitives that the cross-platform layer requires.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use fast_io::to_extended_path;

/// Suffix NTFS appends to the name of every named data stream.
const STREAM_SUFFIX: &str = ":$DATA";

/// Win32 `ERROR_FILE_NOT_FOUND` and `ERROR_PATH_NOT_FOUND`.
const MISSING_ERRORS: [i32; 2] = [2, 3];

/// Converts an [`OsStr`] (a UTF-16 wide string on Windows) into the UTF-8
/// byte sequence used by the cross-platform xattr layer.
///
/// Names that are not valid UTF-8 cannot round-trip through the wire
/// protocol; they are coerced via the standard lossy path so the listing
/// still surfaces them rather than being silently dropped.
pub fn os_name_to_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    name.to_string_lossy().into_owned().into_bytes()
}

/// Builds the path `path:name:$DATA` that opens an alternate data stream as
/// if it were a normal file.
fn stream_path(path: &Path, name: &[u8]) -> io::Result<PathBuf> {
    let name_str = std::str::from_utf8(name).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "xattr stream name must be valid UTF-8 on Windows",
        )
    })?;
    if name_str.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "xattr stream name must not be empty",
        ));
    }
    if name_str.contains(':') || name_str.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "xattr stream name must not contain ':' or NUL",
        ));
    }
    // Prefix the base path with `\\?\` so the assembled stream path retains
    // long-path support when it reaches `CreateFileW` / `DeleteFileW`.
    let mut stream = to_extended_path(path).into_owned().into_os_string();
    stream.push(":");
    stream.push(name_str);
    stream.push(STREAM_SUFFIX);
    Ok(PathBuf::from(stream))
}

/// Returns `true` when an [`io::Error`] indicates the file or stream
/// simply does not exist, so callers can map it to `Ok(None)`.
fn io_error_is_missing(error: &io::Error) -> bool {
    error
        .raw_os_error()
        .is_some_and(|code| MISSING_ERRORS.contains(&code))
}

/// Lists every named alternate data stream attached to `path`.
///
/// The unnamed primary stream `::$DATA` is intentionally omitted because it
/// represents the file's main contents, not a user-visible extended
/// attribute. Returns an empty vector when the volume does not support ADS
/// (e.g. FAT32) or the file simply has no named streams.
///
/// The `_follow_symlinks` parameter is accepted for API parity with the
/// Unix backend; NTFS reparse points are always traversed by the
/// underlying `FindFirstStreamW` call.
pub fn list_attributes(path: &Path, _follow_symlinks: bool) -> io::Result<Vec<OsString>> {
    fast_io::alternate_streams::list_names(path)
}

/// Reads the contents of `path:name:$DATA` and returns them as a byte
/// vector, or `Ok(None)` when the stream does not exist.
///
/// `_follow_symlinks` is ignored on Windows; reparse-point traversal is
/// the default behaviour of `CreateFileW`.
pub fn read_attribute(
    path: &Path,
    name: &[u8],
    _follow_symlinks: bool,
) -> io::Result<Option<Vec<u8>>> {
    let mut file = match File::open(stream_path(path, name)?) {
        Ok(file) => file,
        Err(error) if io_error_is_missing(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut buffer = Vec::with_capacity(256);
    file.read_to_end(&mut buffer)?;
    Ok(Some(buffer))
}

/// Creates or replaces `path:name:$DATA` with the supplied value bytes.
///
/// `_follow_symlinks` is ignored on Windows; reparse-point traversal is
/// the default behaviour of `CreateFileW`.
pub fn write_attribute(
    path: &Path,
    name: &[u8],
    value: &[u8],
    _follow_symlinks: bool,
) -> io::Result<()> {
    // `create` + `truncate` is `CREATE_ALWAYS`: an empty value leaves an
    // empty stream.
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(stream_path(path, name)?)?
        .write_all(value)
}

/// Deletes `path:name:$DATA` from the file. Missing streams are not an
/// error - this matches the POSIX `xattr::remove` semantics callers expect.
///
/// `_follow_symlinks` is ignored on Windows; reparse-point traversal is
/// the default behaviour of `DeleteFileW`.
pub fn remove_attribute(path: &Path, name: &[u8], _follow_symlinks: bool) -> io::Result<()> {
    match fs::remove_file(stream_path(path, name)?) {
        Err(error) if !io_error_is_missing(&error) => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Returns `true` if the temp directory's volume supports alternate data
    /// streams. Used to gracefully skip tests on FAT32-mounted runners.
    fn ads_supported(file: &Path) -> bool {
        match write_attribute(file, b"oc_rsync_ads_probe", b"1", false) {
            Ok(()) => {
                let _ = remove_attribute(file, b"oc_rsync_ads_probe", false);
                true
            }
            Err(_) => false,
        }
    }

    #[test]
    fn stream_path_rejects_colon_in_name() {
        let path = Path::new("C:\\tmp\\f.txt");
        let err = stream_path(path, b"bad:name").expect_err("must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn stream_path_rejects_empty_name() {
        let path = Path::new("C:\\tmp\\f.txt");
        let err = stream_path(path, b"").expect_err("must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn stream_path_rejects_non_utf8() {
        let path = Path::new("C:\\tmp\\f.txt");
        let err = stream_path(path, &[0xff, 0xfe, 0xfd]).expect_err("must reject");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn stream_path_appends_data_suffix() {
        let path = Path::new("C:\\tmp\\f.txt");
        let stream = stream_path(path, b"foo").expect("build");
        let s = stream.to_string_lossy();
        assert!(s.ends_with(":foo:$DATA"), "got {s}");
    }

    #[test]
    fn write_then_read_roundtrip() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-roundtrip.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            eprintln!("ADS not supported on this volume; skipping");
            return;
        }
        write_attribute(&file, b"hello", b"world", false).expect("write attr");
        let value = read_attribute(&file, b"hello", false)
            .expect("read attr")
            .expect("attr present");
        assert_eq!(value, b"world");
    }

    #[test]
    fn list_returns_written_streams() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-list.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            return;
        }
        write_attribute(&file, b"alpha", b"a", false).expect("alpha");
        write_attribute(&file, b"beta", b"bb", false).expect("beta");
        let mut names: Vec<String> = list_attributes(&file, false)
            .expect("list")
            .into_iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert!(names.iter().any(|n| n == "alpha"), "names = {names:?}");
        assert!(names.iter().any(|n| n == "beta"), "names = {names:?}");
    }

    #[test]
    fn remove_makes_stream_disappear() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-remove.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            return;
        }
        write_attribute(&file, b"gone", b"value", false).expect("write");
        remove_attribute(&file, b"gone", false).expect("remove");
        let value = read_attribute(&file, b"gone", false).expect("read after remove");
        assert!(value.is_none());
        let names: Vec<String> = list_attributes(&file, false)
            .expect("list")
            .into_iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| n == "gone"));
    }

    #[test]
    fn remove_missing_stream_is_ok() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-remove-missing.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            return;
        }
        // Removing an attribute that was never written must succeed,
        // matching POSIX xattr::remove behaviour for receiver-side
        // resync passes.
        remove_attribute(&file, b"never-set", false).expect("remove missing");
    }

    #[test]
    fn empty_value_round_trips() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-empty.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            return;
        }
        write_attribute(&file, b"empty", b"", false).expect("write empty");
        let value = read_attribute(&file, b"empty", false)
            .expect("read")
            .expect("present");
        assert!(value.is_empty());
    }

    #[test]
    fn non_ascii_stream_name_round_trips() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-utf8.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            return;
        }
        let name = "café".as_bytes();
        write_attribute(&file, name, b"crema", false).expect("write");
        let value = read_attribute(&file, name, false)
            .expect("read")
            .expect("present");
        assert_eq!(value, b"crema");
        let names: Vec<String> = list_attributes(&file, false)
            .expect("list")
            .into_iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n == "café"), "names = {names:?}");
    }

    #[test]
    fn read_missing_stream_returns_none() {
        let dir = test_support::create_tempdir();
        let file = dir.path().join("ads-missing.txt");
        fs::write(&file, b"primary").expect("write file");
        if !ads_supported(&file) {
            return;
        }
        let value = read_attribute(&file, b"does-not-exist", false).expect("read");
        assert!(value.is_none());
    }

    #[test]
    fn os_name_to_bytes_round_trip() {
        let s = OsString::from("user.test");
        let bytes = os_name_to_bytes(&s);
        assert_eq!(bytes, b"user.test");
    }
}
