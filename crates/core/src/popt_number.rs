//! Numbers on the command line, read as upstream's popt reads them.
//!
//! The client, the remote-shell server and the daemon share these, so a value
//! means the same and is refused with the same words by all of them.

/// The text for a value that is no number.
///
/// upstream: popt/popt.c poptStrerror() `POPT_ERROR_BADNUMBER`.
pub const BAD_NUMBER: &str = "invalid numeric value";

/// The text for a number outside the option's type.
///
/// upstream: popt/popt.c poptStrerror() `POPT_ERROR_OVERFLOW`.
pub const OVERFLOW: &str = "number too large or too small";

/// Reads a value the way popt reads a `POPT_ARG_INT`.
///
/// upstream: popt/popt.c:1099-1114 `poptParseInteger()` reads the value with
/// `strtoll(val, &end, 0)` - optional leading whitespace and sign, then a hex
/// (`0x`), octal (leading `0`) or decimal number - and rejects any unparsed
/// tail; popt.c:1167-1170 then refuses a value outside `int`. The error strings
/// are popt.c:1656-1659 `poptStrerror()`. An empty value converts nothing and
/// leaves `end` at a NUL, so popt accepts it as 0.
///
/// # Errors
///
/// Returns [`BAD_NUMBER`] or [`OVERFLOW`].
pub fn parse_popt_int(value: &str) -> Result<i32, &'static str> {
    if value.is_empty() {
        return Ok(0);
    }
    let unsigned = value.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, unsigned) = match unsigned.as_bytes().first() {
        Some(b'-') => (true, &unsigned[1..]),
        Some(b'+') => (false, &unsigned[1..]),
        _ => (false, unsigned),
    };
    let (radix, digits) = match unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        Some(hex) if hex.starts_with(|c: char| c.is_ascii_hexdigit()) => (16, hex),
        _ if unsigned.len() > 1 && unsigned.starts_with('0') => (8, &unsigned[1..]),
        _ => (10, unsigned),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(BAD_NUMBER);
    }
    // A magnitude beyond i64 saturates in strtoll and is then out of int range.
    let magnitude = i64::from_str_radix(digits, radix).map_err(|_| OVERFLOW)?;
    let signed = if negative { -magnitude } else { magnitude };
    i32::try_from(signed).map_err(|_| OVERFLOW)
}

/// Reads a `--port` value: a number popt accepts that is also a TCP port.
///
/// A deliberate difference from rsync 3.5.2, which checks no range: it turns
/// a negative port into the default (main.c:1803-1804) and hands any other
/// value to getaddrinfo() in decimal (socket.c:396), where glibc keeps the low
/// 16 bits and `--port=70000` dials 4464. A value outside 0-65535 is refused
/// here instead, with popt's overflow text, as upstream has no line for it.
///
/// # Errors
///
/// Returns [`BAD_NUMBER`] or [`OVERFLOW`].
pub fn parse_popt_port(value: &str) -> Result<u16, &'static str> {
    u16::try_from(parse_popt_int(value)?).map_err(|_| OVERFLOW)
}
