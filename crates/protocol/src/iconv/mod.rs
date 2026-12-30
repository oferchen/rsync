//! Character encoding conversion for rsync's --iconv=LOCAL,REMOTE option.
//!
//! When the local and remote systems use different character encodings for
//! filenames, this module handles the conversion. This mirrors rsync's `--iconv`
//! option.
//!
//! On Unix the charsets are those of the host's `iconv(3)`, as for rsync. Other
//! systems have no such call and use the tables of `encoding_rs`.
//!
//! # Examples
//!
//! ```no_run
//! use protocol::iconv::FilenameConverter;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let converter = FilenameConverter::new("ISO-8859-1", "UTF-8")?;
//! let local_name = converter.remote_to_local("café".as_bytes())?;
//! # Ok(())
//! # }
//! ```

mod charset;
mod converter;
mod error;
/// Diagnostics for filenames skipped because they cannot be transcoded.
pub mod skip;
/// `--debug=ICONV` producer emissions for charset setup.
pub mod trace;

pub use converter::{ConversionOutcome, FilenameConverter};
pub use error::{ConversionError, ConversionSide, OpenError};
pub use skip::{FullFname, cannot_convert_filename_message, cannot_convert_symlink_message};
pub use trace::{
    IconvRole, trace_conversion_warning, trace_msg_checking_charset,
    trace_msg_checking_via_isprint, trace_peer_charset,
};

/// Whether this build can convert names (upstream: `ICONV_OPTION`).
///
/// Other crates ask here instead of testing a feature of their own, which can
/// be off while this crate converts.
pub const SUPPORTED: bool = cfg!(feature = "iconv");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_names_pass_between_equal_charsets() {
        let conv = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");
        let name = "café.txt".as_bytes();
        assert_eq!(*conv.remote_to_local(name).expect("valid"), *name);
        assert_eq!(*conv.local_to_remote(name).expect("valid"), *name);
        let outcome = conv.local_to_remote_lossy(name);
        assert_eq!(*outcome.output, *name);
        assert!(!outcome.had_replacements);
    }

    /// WHY: rsync converts UTF-8 to UTF-8 too, and so refuses a name that is
    /// not valid. A receiver that took such a name as it is would delete or
    /// create other files than rsync.
    #[cfg(feature = "iconv")]
    #[test]
    fn equal_charsets_still_check_the_name() {
        use platform::iconv::Fault;

        let conv = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");
        for (name, fault) in [
            (&b"caf\xe9.txt"[..], Fault::Invalid),
            (&b"caf\xe9"[..], Fault::Incomplete),
        ] {
            let local = ConversionError {
                side: ConversionSide::Local,
                fault,
            };
            assert_eq!(conv.local_to_remote(name), Err(local), "{name:?}");
            assert_eq!(conv.remote_to_local(name), Err(local), "{name:?}");
        }
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn converts_in_both_directions() {
        let conv = FilenameConverter::new("ISO-8859-1", "UTF-8").expect("converter");
        let received = conv.remote_to_local("café".as_bytes()).expect("convert");
        assert_eq!(*received, *b"caf\xe9");
        let sent = conv.local_to_remote(b"caf\xe9").expect("convert");
        assert_eq!(*sent, *"café".as_bytes());
    }

    /// WHY: the euro sign is in windows-1252 but not in ISO-8859-1. Treating
    /// the two as one stores a name that other programs read as a control
    /// character, where rsync refuses the name.
    #[cfg(feature = "iconv")]
    #[test]
    fn iso_8859_1_and_us_ascii_are_not_windows_1252() {
        for charset in ["ISO-8859-1", "US-ASCII"] {
            let conv = FilenameConverter::new(charset, "UTF-8").expect("converter");
            assert!(conv.remote_to_local("€".as_bytes()).is_err(), "{charset}");
        }
        let conv = FilenameConverter::new("US-ASCII", "UTF-8").expect("converter");
        assert!(conv.remote_to_local("é".as_bytes()).is_err());
        assert!(conv.local_to_remote(b"\xe9").is_err());
        let conv = FilenameConverter::new("windows-1252", "UTF-8").expect("converter");
        let received = conv.remote_to_local("€".as_bytes()).expect("convert");
        assert_eq!(*received, *b"\x80");
    }

    /// WHY: rsync names the process that fails: the sender when the name is not
    /// valid in its own charset, the receiver when its charset lacks a
    /// character.
    #[cfg(feature = "iconv")]
    #[test]
    fn a_failure_names_its_side() {
        let conv = FilenameConverter::new("UTF-8", "ISO-8859-1").expect("converter");
        let side = |name: &[u8]| conv.local_to_remote(name).expect_err("no form").side;
        assert_eq!(side("€".as_bytes()), ConversionSide::Remote);
        assert_eq!(side(b"\xff"), ConversionSide::Local);
    }

    /// WHY: rsync's receiver prints the name it got, which is UTF-8.
    #[cfg(feature = "iconv")]
    #[test]
    fn the_wire_name_is_utf8() {
        let conv = FilenameConverter::new("windows-1252", "ISO-8859-1").expect("converter");
        assert_eq!(conv.wire_name(b"n\x80"), "n€".as_bytes());
    }

    /// WHY: a file name ends at a NUL byte, so `ab` in UTF-16 would become a
    /// file `a` and replace the real one. Windows has no such charset.
    #[cfg(all(unix, feature = "iconv"))]
    #[test]
    fn a_charset_that_writes_nul_bytes_is_refused_for_names() {
        let conv = FilenameConverter::new("UTF-16LE", "UTF-8").expect("converter");
        assert!(conv.remote_to_local(b"ab").is_err());
    }

    /// WHY: a CP1258 name must arrive whole. The last letter is held back until
    /// the conversion is flushed.
    #[cfg(all(feature = "iconv", target_os = "linux", target_env = "gnu"))]
    #[test]
    fn cp1258_names_keep_their_last_letter() {
        let conv = FilenameConverter::new("CP1258", "UTF-8").expect("converter");
        assert_eq!(*conv.local_to_remote(b"na").expect("convert"), *b"na");
        assert_eq!(*conv.local_to_remote_lossy(b"na").output, *b"na");
    }

    #[test]
    fn an_unknown_charset_gives_the_line_of_rsync() {
        for (local, remote) in [("NOSUCH", "UTF-8"), ("UTF-8", "NOSUCH")] {
            let error = FilenameConverter::new(local, remote).expect_err("unknown");
            let line = r#"iconv_open("UTF-8", "NOSUCH") failed"#;
            assert_eq!(error.to_string(), line);
        }
    }

    #[test]
    fn dot_and_the_empty_name_are_the_charset_of_the_locale() {
        // A build without conversion opens UTF-8 only.
        if cfg!(feature = "iconv") {
            for name in [".", ""] {
                let conv = FilenameConverter::new(name, "UTF-8").expect("converter");
                assert_eq!(conv.local_encoding_name(), platform::locale::name_charset());
                assert_eq!(conv.remote_encoding_name(), "UTF-8");
            }
        }
    }

    #[test]
    fn converters_are_equal_by_their_charsets() {
        let one = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");
        let two = FilenameConverter::new("UTF-8", "UTF-8").expect("converter");
        assert_eq!(one, two);
        assert_eq!(one, one.clone());
    }

    /// WHY: threads share one converter, and each name has to be converted as
    /// if it were alone.
    #[cfg(feature = "iconv")]
    #[test]
    fn threads_can_share_a_converter() {
        let conv = FilenameConverter::new("ISO-8859-1", "UTF-8").expect("converter");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..500 {
                        assert!(conv.remote_to_local(b"caf\xc3").is_err());
                        let name = conv.remote_to_local("café".as_bytes());
                        assert_eq!(*name.expect("convert"), *b"caf\xe9");
                    }
                });
            }
        });
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn lossy_remote_to_local_unmappable_chars_verbatim() {
        // Convert UTF-8 with CJK characters to ISO-8859-1 (cannot represent CJK).
        // Under ICB_INCLUDE_BAD upstream copies the unconvertible source bytes
        // verbatim (rsync.c:267 `*obuf++ = *ibuf++`); it does NOT substitute.
        let conv = FilenameConverter::new("ISO-8859-1", "UTF-8").unwrap();
        let utf8_with_cjk = "file_\u{4e16}\u{754c}.txt"; // file_世界.txt
        let outcome = conv.remote_to_local_lossy(utf8_with_cjk.as_bytes());
        assert!(outcome.had_replacements);
        // The raw UTF-8 bytes of 世界 survive verbatim; ASCII parts preserved.
        assert_eq!(
            &*outcome.output,
            &[
                b'f', b'i', b'l', b'e', b'_', 0xe4, 0xb8, 0x96, 0xe7, 0x95, 0x8c, b'.', b't', b'x',
                b't'
            ]
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn lossy_local_to_remote_unmappable_chars_verbatim() {
        // UTF-8 local with CJK -> windows-1252 remote (cannot represent CJK).
        // ICB_INCLUDE_BAD copies the unconvertible source bytes verbatim
        // (rsync.c:267) instead of substituting them.
        let conv = FilenameConverter::new("UTF-8", "windows-1252").unwrap();
        let utf8_with_cjk = "dir_\u{4e16}/file.txt";
        let outcome = conv.local_to_remote_lossy(utf8_with_cjk.as_bytes());
        assert!(outcome.had_replacements);
        // The raw UTF-8 bytes of 世 (E4 B8 96) survive verbatim.
        assert_eq!(
            &*outcome.output,
            &[
                b'd', b'i', b'r', b'_', 0xe4, 0xb8, 0x96, b'/', b'f', b'i', b'l', b'e', b'.', b't',
                b'x', b't'
            ]
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn lossy_strict_fails_where_lossy_succeeds() {
        // Strict conversion should fail for unmappable characters.
        let conv = FilenameConverter::new("ISO-8859-1", "UTF-8").unwrap();
        let utf8_with_cjk = "file_\u{4e16}.txt";

        // Strict: fails.
        let strict_result = conv.remote_to_local(utf8_with_cjk.as_bytes());
        assert!(strict_result.is_err());

        // Lossy: succeeds, copying the unconvertible source bytes verbatim
        // (rsync.c:267) rather than substituting them.
        let lossy_result = conv.remote_to_local_lossy(utf8_with_cjk.as_bytes());
        assert!(lossy_result.had_replacements);
        assert_eq!(
            &*lossy_result.output,
            &[
                b'f', b'i', b'l', b'e', b'_', 0xe4, 0xb8, 0x96, b'.', b't', b'x', b't'
            ]
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn trace_conversion_warning_emits_at_level_1() {
        use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};

        let mut cfg = VerbosityConfig::default();
        cfg.debug.iconv = 1;
        init(cfg);
        let _ = drain_events();

        trace_conversion_warning(
            IconvRole::Client,
            "café_\u{4e16}.txt",
            "UTF-8",
            "windows-1252",
        );

        let events = drain_events();
        let iconv_msgs: Vec<_> = events
            .into_iter()
            .filter_map(|e| match e {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Iconv,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();

        assert_eq!(iconv_msgs.len(), 1);
        assert!(
            iconv_msgs[0].contains("cannot convert filename"),
            "expected conversion warning, got: {}",
            iconv_msgs[0]
        );
        assert!(iconv_msgs[0].contains("UTF-8 -> windows-1252"));
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn trace_conversion_warning_suppressed_at_level_0() {
        use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};

        let mut cfg = VerbosityConfig::default();
        cfg.debug.iconv = 0;
        init(cfg);
        let _ = drain_events();

        trace_conversion_warning(IconvRole::Server, "test.txt", "UTF-8", "ISO-8859-1");

        let events = drain_events();

        assert!(
            events
                .into_iter()
                .find_map(|e| match e {
                    DiagnosticEvent::Debug {
                        flag: DebugFlag::Iconv,
                        ..
                    } => Some(()),
                    _ => None,
                })
                .is_none(),
            "conversion warning must be suppressed at level 0"
        );
    }

    /// WHY this matters: upstream `iconvbufs()` with `ICB_INCLUDE_BAD` copies
    /// unconvertible source bytes straight to the output (`*obuf++ = *ibuf++`,
    /// rsync.c:267) instead of substituting them. Both lossy callers -
    /// `read_line(RL_CONVERT)` (io.c:1562-1563) and `send_protected_args`
    /// (rsync.c:311) - rely on this: a peer must be able to reproduce the
    /// bytes we emit exactly. Substituting invalid bytes with `?`/U+FFFD would
    /// silently corrupt the byte stream, so scattered invalid source bytes
    /// must survive verbatim, byte-for-byte.
    #[cfg(feature = "iconv")]
    #[test]
    fn lossy_include_bad_preserves_scattered_invalid_bytes_verbatim() {
        // local=ISO-8859-1, remote=UTF-8 so the receiver runs a real UTF-8
        // decode over the wire bytes. 0x80 and 0xFF are invalid UTF-8 leads.
        let conv = FilenameConverter::new("ISO-8859-1", "UTF-8").unwrap();
        let input = &[b'a', 0x80, b'b', 0xFF, b'c'];
        let outcome = conv.remote_to_local_lossy(input);
        assert!(outcome.had_replacements);
        // No '?' (0x3F) and no U+FFFD (0xEF 0xBF 0xBD): exact bytes preserved.
        assert_eq!(&*outcome.output, &[b'a', 0x80, b'b', 0xFF, b'c']);
    }
}
