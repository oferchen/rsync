//! Windows extended-attribute backend backed by NTFS Alternate Data Streams.
//!
//! POSIX-style "extended attributes" map naturally onto NTFS ADS: each named
//! attribute is exposed as an alternate data stream attached to the file.
//! `fast_io::alternate_streams` opens the entry, and the streams through it.
//!
//! # Mapping
//!
//! - `list_attributes(path)` lists the named data streams without the unnamed
//!   primary stream `::$DATA` and the `:`/`:$DATA` decoration, so the name
//!   matches the POSIX semantics expected by upstream rsync.
//! - `read_attribute(path, name)` reads the whole stream.
//!   `ERROR_FILE_NOT_FOUND` and `ERROR_PATH_NOT_FOUND` map to `Ok(None)`,
//!   mirroring `xattr::get` on POSIX systems.
//! - `write_attribute(path, name, value)` creates or replaces the stream.
//! - `remove_attribute(path, name)` removes the stream. Missing streams
//!   return `Ok(())` so callers can blindly clear stale entries during sync.
//!
//! With `follow_symlinks` false the streams are those of the link itself, as
//! upstream's `sys_lgetxattr()` and its kin act on the link (`lib/sysxattrs.c`).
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

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

use fast_io::alternate_streams;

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

/// The stream that holds the attribute `name`.
fn stream_name(name: &[u8]) -> io::Result<&OsStr> {
    let refused = |reason: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, reason));
    match std::str::from_utf8(name) {
        Err(_) => refused("xattr stream name must be valid UTF-8 on Windows"),
        Ok("") => refused("xattr stream name must not be empty"),
        Ok(name) if name.contains([':', '\0']) => {
            refused("xattr stream name must not contain ':' or NUL")
        }
        Ok(name) => Ok(OsStr::new(name)),
    }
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
pub fn list_attributes(path: &Path, follow_symlinks: bool) -> io::Result<Vec<OsString>> {
    alternate_streams::list_names(path, follow_symlinks)
}

/// Reads the value of the attribute `name`, or `Ok(None)` when it does not
/// exist.
pub fn read_attribute(
    path: &Path,
    name: &[u8],
    follow_symlinks: bool,
) -> io::Result<Option<Vec<u8>>> {
    match alternate_streams::read(path, stream_name(name)?, follow_symlinks) {
        Ok(value) => Ok(Some(value)),
        Err(error) if io_error_is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Creates or replaces the attribute `name` with the supplied value bytes.
pub fn write_attribute(
    path: &Path,
    name: &[u8],
    value: &[u8],
    follow_symlinks: bool,
) -> io::Result<()> {
    alternate_streams::write(path, stream_name(name)?, value, follow_symlinks)
}

/// Removes the attribute `name`. A missing one is not an error - this matches
/// the POSIX `xattr::remove` semantics callers expect.
pub fn remove_attribute(path: &Path, name: &[u8], follow_symlinks: bool) -> io::Result<()> {
    match alternate_streams::remove(path, stream_name(name)?, follow_symlinks) {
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
    fn a_name_that_is_no_stream_name_is_refused() {
        for name in [&b"bad:name"[..], b"", b"a\0b", &[0xff, 0xfe, 0xfd]] {
            let error = stream_name(name).expect_err("must reject");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
        assert_eq!(stream_name(b"foo").expect("a name"), "foo");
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

    /// Without `follow_symlinks` a link has attributes of its own; those of its
    /// target are neither shown nor changed.
    ///
    /// upstream: xattrs.c:162, :200 - `sys_llistxattr()`, `sys_lgetxattr()`.
    #[test]
    fn a_link_does_not_stand_for_its_target() {
        let dir = test_support::create_tempdir();
        let target = dir.path().join("target");
        let link = dir.path().join("link");
        fs::write(&target, b"primary").expect("write file");
        std::os::windows::fs::symlink_file("target", &link).expect("link");
        write_attribute(&target, b"both", b"target", true).expect("write target");
        write_attribute(&target, b"only", b"target", true).expect("write target");

        assert!(list_attributes(&link, false).expect("list link").is_empty());
        let none = read_attribute(&link, b"both", false).expect("read link");
        assert_eq!(none, None);
        write_attribute(&link, b"both", b"link", false).expect("write link");
        remove_attribute(&link, b"only", false).expect("remove from link");

        assert_eq!(list_attributes(&link, false).expect("list link"), ["both"]);
        for (name, follow, value) in [
            ("both", false, "link"),
            ("both", true, "target"),
            ("only", true, "target"),
        ] {
            let found = read_attribute(&link, name.as_bytes(), follow).expect("read");
            assert_eq!(found.as_deref(), Some(value.as_bytes()), "{name} {follow}");
        }
        assert_eq!(fs::read(&target).expect("read target"), b"primary");
    }

    #[test]
    fn os_name_to_bytes_round_trip() {
        let s = OsString::from("user.test");
        let bytes = os_name_to_bytes(&s);
        assert_eq!(bytes, b"user.test");
    }
}
