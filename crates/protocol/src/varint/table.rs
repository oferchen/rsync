/// Additional byte count lookup used by rsync's variable-length integer codec.
///
/// The table mirrors `int_byte_extra` from upstream `io.c:185`. Each entry
/// specifies how many extra bytes follow the leading tag for a particular
/// high-bit pattern.
pub(super) const INT_BYTE_EXTRA: [u8; 64] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // (0x00-0x3F) / 4
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // (0x40-0x7F) / 4
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // (0x80-0xBF) / 4
    2, 2, 2, 2, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 6, // (0xC0-0xFF) / 4
];

/// Maximum number of additional bytes read after the leading tag.
pub(super) const MAX_EXTRA_BYTES: usize = 4;

pub(super) fn invalid_data(message: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// A variable-length integer whose tag byte asks for more bytes than the type
/// holds.
///
/// upstream: io.c `read_varint()` and `read_varlong()` print the line of
/// [`Self::cause_line`] and call `exit_cleanup(RERR_STREAMIO)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VarintOverflow(&'static str);

impl VarintOverflow {
    /// The line upstream prints before it exits.
    #[must_use]
    pub fn cause_line(&self) -> String {
        format!("Overflow in {}()", self.0)
    }
}

impl std::fmt::Display for VarintOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "overflow in {}", self.0)
    }
}

impl std::error::Error for VarintOverflow {}

pub(super) fn varint_overflow(reader: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, VarintOverflow(reader))
}
