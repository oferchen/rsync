//! Conversion tables for hosts without `iconv(3)`, which is Windows.
//!
//! The tables are those of the WHATWG Encoding Standard. That standard reads
//! the names of several ISO charsets as the larger Windows code page, so the
//! two parts that differ are handled here: `ISO-8859-1`, `ISO-8859-9` and
//! `ISO-8859-11` have control characters at 0x80 to 0x9F, and `US-ASCII` ends at
//! 0x7F.

use std::io;

use encoding_rs::{DecoderResult, Encoding, WINDOWS_874, WINDOWS_1252, WINDOWS_1254};
use platform::iconv::{Fault, Stopped};

/// The part of a table that a charset name stands for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Extent {
    /// The whole table.
    Full,
    /// The table with control characters at 0x80 to 0x9F.
    IsoControls,
    /// Only 0x00 to 0x7F.
    Ascii,
}

#[derive(Clone, Copy)]
struct Table {
    encoding: &'static Encoding,
    extent: Extent,
}

impl Table {
    /// Finds the table for a charset name.
    ///
    /// Every table must hold ASCII as single bytes and work in both directions,
    /// which leaves out UTF-16 and ISO-2022-JP.
    fn find(name: &str) -> Option<Self> {
        let encoding = Encoding::for_label(name.as_bytes())?;
        if !encoding.is_ascii_compatible() || encoding.output_encoding() != encoding {
            return None;
        }
        let name = name.to_ascii_lowercase();
        let has_iso_names = [WINDOWS_1252, WINDOWS_1254, WINDOWS_874].contains(&encoding);
        let is_code_page =
            name.starts_with("windows") || name.contains("cp125") || name == "dos-874";
        let extent = if !has_iso_names || is_code_page {
            Extent::Full
        } else if name.contains("ascii") || name.starts_with("ansi_x3.4") {
            Extent::Ascii
        } else {
            Extent::IsoControls
        };
        Some(Self { encoding, extent })
    }

    /// Reads the first character of `input` into `text` and returns how many
    /// bytes it has.
    fn read(self, input: &[u8], text: &mut String) -> Result<usize, Fault> {
        match (self.extent, input[0]) {
            (_, byte @ 0..=0x7f) | (Extent::IsoControls, byte @ 0x80..=0x9f) => {
                text.push(char::from(byte));
                return Ok(1);
            }
            (Extent::Ascii, _) => return Err(Fault::Invalid),
            _ => {}
        }
        let mut decoder = self.encoding.new_decoder_without_bom_handling();
        let mut character = [0; 16];
        for index in 0..input.len() {
            let (result, _, written) = decoder.decode_to_utf8_without_replacement(
                &input[index..=index],
                &mut character,
                false,
            );
            if matches!(result, DecoderResult::Malformed(..)) {
                return Err(Fault::Invalid);
            }
            if written > 0 {
                text.push_str(&String::from_utf8_lossy(&character[..written]));
                return Ok(index + 1);
            }
        }
        Err(Fault::Incomplete)
    }

    /// Appends `text` to `output` if this charset has it.
    fn write(self, text: &str, output: &mut Vec<u8>) -> Result<(), Fault> {
        let is_control = |character: char| ('\u{80}'..='\u{9f}').contains(&character);
        match self.extent {
            Extent::Ascii if !text.is_ascii() => return Err(Fault::Invalid),
            Extent::IsoControls if text.chars().all(is_control) => {
                output.extend(text.chars().map(|control| control as u8));
                return Ok(());
            }
            _ => {}
        }
        let (bytes, _, unmappable) = self.encoding.encode(text);
        let beyond = self.extent == Extent::IsoControls && matches!(bytes[0], 0x80..=0x9f);
        if unmappable || beyond {
            return Err(Fault::Invalid);
        }
        output.extend_from_slice(&bytes);
        Ok(())
    }
}

/// An open conversion with the interface of [`platform::iconv`]'s.
///
/// No table here keeps state from one character to the next.
pub(super) struct Iconv {
    from: Table,
    to: Table,
}

impl Iconv {
    pub(super) fn open(to: &str, from: &str) -> io::Result<Self> {
        let find = |name| Table::find(name).ok_or(io::ErrorKind::Unsupported);
        Ok(Self {
            from: find(from)?,
            to: find(to)?,
        })
    }

    pub(super) const fn reset(&mut self) {}

    pub(super) fn convert(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<(), Stopped> {
        let mut text = String::new();
        let mut consumed = 0;
        while consumed < input.len() {
            text.clear();
            let taken = self
                .from
                .read(&input[consumed..], &mut text)
                .and_then(|taken| self.to.write(&text, output).map(|()| taken))
                .map_err(|fault| Stopped { consumed, fault })?;
            consumed += taken;
        }
        Ok(())
    }

    pub(super) const fn finish(&mut self, _output: &mut Vec<u8>) {}
}

#[cfg(test)]
mod tests {
    use super::{Fault, Iconv, Stopped};

    fn convert(to: &str, from: &str, input: &[u8]) -> Result<Vec<u8>, Fault> {
        let mut output = Vec::new();
        Iconv::open(to, from)
            .expect("both names have a table")
            .convert(input, &mut output)
            .map(|()| output)
            .map_err(|Stopped { fault, .. }| fault)
    }

    /// WHY: these names have no euro sign. Reading them as the Windows code
    /// page stores a name that the peer reads as another one.
    #[test]
    fn iso_names_are_not_read_as_code_pages() {
        for charset in ["ISO-8859-1", "latin1", "ISO-8859-9", "TIS-620"] {
            let euro = convert(charset, "UTF-8", "€".as_bytes());
            assert_eq!(euro, Err(Fault::Invalid), "{charset}");
            let control = convert(charset, "UTF-8", "\u{80}".as_bytes());
            assert_eq!(control, Ok(vec![0x80]), "{charset}");
        }
        for charset in ["windows-1252", "CP1252", "windows-1254"] {
            let euro = convert(charset, "UTF-8", "€".as_bytes());
            assert_eq!(euro, Ok(vec![0x80]), "{charset}");
        }
    }

    #[test]
    fn ascii_ends_at_0x7f() {
        assert_eq!(convert("UTF-8", "US-ASCII", b"a\xe9"), Err(Fault::Invalid));
        let accent = convert("US-ASCII", "UTF-8", "é".as_bytes());
        assert_eq!(accent, Err(Fault::Invalid));
        assert_eq!(convert("US-ASCII", "UTF-8", b"a"), Ok(b"a".to_vec()));
    }

    #[test]
    fn a_cut_character_differs_from_an_invalid_one() {
        assert_eq!(convert("UTF-8", "UTF-8", b"a\xc3"), Err(Fault::Incomplete));
        assert_eq!(convert("UTF-8", "UTF-8", b"a\xc3."), Err(Fault::Invalid));
    }

    #[test]
    fn charsets_without_a_table_for_both_directions_are_refused() {
        for charset in ["NOSUCH", "UTF-16LE", "ISO-2022-JP", "replacement"] {
            assert!(Iconv::open("UTF-8", charset).is_err(), "{charset}");
        }
    }
}
