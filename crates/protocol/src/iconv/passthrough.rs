//! The conversion of a build without the `iconv` feature: UTF-8 only, and names
//! are not checked.

use std::io;

use platform::iconv::Stopped;

/// Copies names between two spellings of UTF-8.
pub(super) struct Iconv;

impl Iconv {
    /// Opens the pair when both names mean UTF-8.
    pub(super) fn open(to: &str, from: &str) -> io::Result<Self> {
        let is_utf8 =
            |name: &str| name.eq_ignore_ascii_case("utf-8") || name.eq_ignore_ascii_case("utf8");
        if is_utf8(to) && is_utf8(from) {
            Ok(Self)
        } else {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    pub(super) const fn reset(&mut self) {}

    #[allow(clippy::unnecessary_wraps)] // REASON: the interface of `platform::iconv`
    pub(super) fn convert(&mut self, input: &[u8], output: &mut Vec<u8>) -> Result<(), Stopped> {
        output.extend_from_slice(input);
        Ok(())
    }

    pub(super) const fn finish(&mut self, _output: &mut Vec<u8>) {}
}
