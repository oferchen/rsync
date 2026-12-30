//! Filename transcoding for the local-copy executor.
//!
//! Applies the `--iconv=LOCAL,REMOTE` converter attached to
//! [`LocalCopyOptions`](crate::local_copy::LocalCopyOptions) to source
//! filename components before they become destination filesystem entries.
//!
//! In upstream rsync's local-copy mode the sender and receiver share an
//! address space but each opens its own `iconv_t` context (`rsync.c:124-146`).
//! The destination filename is the composition of `ic_send` (LOCAL -> UTF-8
//! wire) and `ic_recv` (UTF-8 wire -> REMOTE), and the converter does both
//! steps. The bridge from `--iconv` to the
//! [`FilenameConverter`](protocol::iconv::FilenameConverter) used here lives
//! in
//! `IconvSetting::resolve_local_copy_converter`.
//!
//! # Upstream Reference
//!
//! - `flist.c:2073-2096` `send_file_name()` - `iconvbufs(ic_send, ...)`
//!   transcodes the filename before it leaves the sender.
//! - `flist.c:1079-1093` `recv_file_entry()` - `iconvbufs(ic_recv, ...)`
//!   transcodes the filename before the receiver hits the filesystem.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};

use protocol::iconv::{ConversionError, ConversionSide, FilenameConverter};

/// Returns the byte representation of a filename component for iconv input.
///
/// Unix `OsStr` values are arbitrary byte strings (`OsStrExt::as_bytes`).
/// On other platforms `OsStr::as_encoded_bytes` returns the WTF-8 encoding
/// used by Rust internally. Either representation is valid input to
/// `FilenameConverter`.
#[inline]
fn os_str_to_bytes(name: &OsStr) -> &[u8] {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes()
    }
    #[cfg(not(unix))]
    {
        name.as_encoded_bytes()
    }
}

/// Reconstructs an `OsString` from converted iconv output bytes.
///
/// On Unix the bytes are passed through verbatim because `OsStr` can hold
/// any byte sequence. On non-Unix platforms `OsString` requires WTF-8 input
/// when constructed via `OsString::from_encoded_bytes_unchecked`. Since the
/// iconv result is encoded in REMOTE charset (which may not be UTF-8 / WTF-8
/// at all), we route non-Unix platforms through `String::from_utf8_lossy`,
/// matching the established receiver-side pattern in
/// `protocol::flist::read::extras` for symlink targets. This trades
/// REMOTE-charset fidelity for safe `OsString` construction on Windows;
/// no behavioural regression vs. the prior implementation because the
/// prior implementation never transcoded local-copy filenames at all.
#[inline]
fn bytes_to_os_string(bytes: Vec<u8>) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes)
    }
    #[cfg(not(unix))]
    {
        let lossy = String::from_utf8_lossy(&bytes);
        OsString::from(lossy.into_owned())
    }
}

/// Transcodes a single filename component using the configured converter.
///
/// Returns `Cow::Borrowed` when the converter is absent. This preserves the
/// no-allocation hot path for transfers without `--iconv`.
///
/// When the converter encounters bytes that cannot be represented in the
/// target encoding, those source bytes are passed through verbatim rather
/// than aborting the transfer, mirroring upstream's `ICB_INCLUDE_BAD`
/// `*obuf++ = *ibuf++` (rsync.c:267). In the real local-copy flow such names
/// are already screened out by the strict [`name_is_convertible`] gate
/// (`flist.c:2083-2090` `ICB_INIT`), so this path only runs for convertible
/// names; the verbatim fallback keeps parity with the shared lossy converter.
/// A warning is emitted via
/// [`trace_conversion_warning`](protocol::iconv::trace_conversion_warning)
/// when pass-through occurs.
#[must_use]
pub(crate) fn transcode_filename_component<'a>(
    name: &'a OsStr,
    converter: Option<&FilenameConverter>,
) -> Cow<'a, OsStr> {
    let Some(converter) = converter else {
        return Cow::Borrowed(name);
    };

    let bytes = os_str_to_bytes(name);
    let outcome = converter.local_to_remote_lossy(bytes);
    if outcome.had_replacements {
        protocol::iconv::trace_conversion_warning(
            protocol::iconv::IconvRole::Client,
            &String::from_utf8_lossy(bytes),
            converter.local_encoding_name(),
            converter.remote_encoding_name(),
        );
    }
    Cow::Owned(bytes_to_os_string(outcome.output.into_owned()))
}

/// Checks that `name` can be strictly transcoded LOCAL -> REMOTE under the
/// configured converter. Without a converter every name passes.
///
/// # Errors
///
/// Returns which side cannot convert the name, and why - the case upstream
/// rsync skips. Equal charsets are checked too, as rsync does.
///
/// # Upstream Reference
///
/// - `flist.c:2073-2096` `send_file_name()` - `iconvbufs(ic_send, ..., ICB_INIT)`
///   uses the strict (non-`ICB_INCLUDE_BAD`) mode; a `< 0` return skips the
///   file rather than substituting replacement bytes.
pub(crate) fn check_convertible(
    name: &OsStr,
    converter: Option<&FilenameConverter>,
) -> Result<(), ConversionError> {
    converter.map_or(Ok(()), |converter| {
        converter.local_to_remote(os_str_to_bytes(name)).map(drop)
    })
}

/// Reports whether [`check_convertible`] accepts `name`.
#[must_use]
pub(crate) fn name_is_convertible(name: &OsStr, converter: Option<&FilenameConverter>) -> bool {
    check_convertible(name, converter).is_ok()
}

/// Emits the upstream `cannot convert filename` diagnostic to stderr.
///
/// `who_am_i()` is `sender` in the process that reads the source's charset and
/// `Receiver` in the one that writes the destination's, which has not split
/// yet. Message formatting is shared with the flist sender/receiver via
/// [`protocol::iconv::cannot_convert_filename_message`].
///
/// The second process prints the name as it received it, in UTF-8.
///
/// # Upstream Reference
///
/// - `flist.c:2093` `send_file_name()` and `flist.c` `recv_file_entry()` -
///   `rprintf(..., "[%s] cannot convert filename: %s (%s)\n", who_am_i(), ...,
///   strerror(errno))`.
pub(crate) fn emit_cannot_convert_filename(
    display: &OsStr,
    error: ConversionError,
    converter: Option<&FilenameConverter>,
) {
    let name = os_str_to_bytes(display);
    let (role, name) = match (error.side, converter) {
        (ConversionSide::Remote, Some(converter)) => ("Receiver", converter.wire_name(name)),
        _ => ("sender", name.to_vec()),
    };
    logging::escape::eprint_terminal_line_bytes(&protocol::iconv::cannot_convert_filename_message(
        role,
        &name,
        error.fault,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_converter_returns_borrowed() {
        let name = OsStr::new("hello.txt");
        let out = transcode_filename_component(name, None);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&*out, OsStr::new("hello.txt"));
    }

    /// WHY: rsync checks names between equal charsets too.
    #[cfg(all(unix, feature = "iconv"))]
    #[test]
    fn equal_charsets_still_refuse_an_invalid_name() {
        use std::os::unix::ffi::OsStrExt;

        let conv = FilenameConverter::new("UTF-8", "UTF-8").expect("ctor");
        let good = OsStr::new("caf\u{e9}.txt");
        assert_eq!(check_convertible(good, Some(&conv)), Ok(()));
        assert_eq!(&*transcode_filename_component(good, Some(&conv)), good);
        let error = check_convertible(OsStr::from_bytes(b"caf\xe9.txt"), Some(&conv))
            .expect_err("not valid UTF-8");
        assert_eq!(error.side, ConversionSide::Local);
    }

    #[cfg(all(unix, feature = "iconv"))]
    #[test]
    fn utf8_to_latin1_emits_latin1_bytes() {
        use std::os::unix::ffi::OsStrExt;

        // Source "café.txt" in UTF-8: c3 a9 for "é".
        let utf8 = OsStr::from_bytes(b"caf\xc3\xa9.txt");
        let conv = FilenameConverter::new("UTF-8", "ISO-8859-1").expect("ctor");
        let out = transcode_filename_component(utf8, Some(&conv));
        // Latin-1 "café.txt" replaces "é" with the single byte 0xe9.
        assert_eq!(out.as_bytes(), b"caf\xe9.txt");
    }

    #[cfg(all(unix, feature = "iconv"))]
    #[test]
    fn latin1_to_utf8_emits_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;

        // Source "café.txt" in Latin-1: e9 for "é".
        let latin1 = OsStr::from_bytes(b"caf\xe9.txt");
        let conv = FilenameConverter::new("ISO-8859-1", "UTF-8").expect("ctor");
        let out = transcode_filename_component(latin1, Some(&conv));
        // UTF-8 "café.txt" expands "é" to c3 a9.
        assert_eq!(out.as_bytes(), b"caf\xc3\xa9.txt");
    }

    #[cfg(all(unix, feature = "iconv"))]
    #[test]
    fn invalid_bytes_passed_through_verbatim() {
        use std::os::unix::ffi::OsStrExt;

        // Lone continuation byte 0x80 is not valid UTF-8. Under ICB_INCLUDE_BAD
        // upstream copies the offending source byte straight through
        // (`*obuf++ = *ibuf++`, rsync.c:267), so 0x80 survives byte-for-byte
        // rather than becoming '?' or U+FFFD.
        let bad = OsStr::from_bytes(b"bad\x80name");
        let conv = FilenameConverter::new("UTF-8", "ISO-8859-1").expect("ctor");
        let out = transcode_filename_component(bad, Some(&conv));
        assert_eq!(out.as_bytes(), b"bad\x80name");
    }

    #[test]
    fn convertible_without_converter_is_true() {
        assert!(name_is_convertible(OsStr::new("caf\u{e9}.txt"), None));
    }

    #[cfg(all(unix, feature = "iconv"))]
    #[test]
    fn unconvertible_name_is_rejected_by_strict_check() {
        use std::os::unix::ffi::OsStrExt;

        // Byte 0xe9 alone is not valid UTF-8, so LOCAL=UTF-8 -> REMOTE=Latin-1
        // strict conversion must fail: this is the entry upstream skips.
        let bad = OsStr::from_bytes(b"caf\xe9.txt");
        let conv = FilenameConverter::new("UTF-8", "ISO-8859-1").expect("ctor");
        assert!(!name_is_convertible(bad, Some(&conv)));

        // A clean name still round-trips.
        let good = OsStr::from_bytes(b"caf\xc3\xa9.txt");
        assert!(name_is_convertible(good, Some(&conv)));
    }
}
