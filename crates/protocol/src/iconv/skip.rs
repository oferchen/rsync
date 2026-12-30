//! Diagnostics for filenames skipped because they cannot be transcoded.
//!
//! When `--iconv` is active and a filename (or symlink target) cannot be
//! strictly converted to the peer charset, upstream rsync skips the entry,
//! sets `io_error |= IOERR_GENERAL`, and prints a `cannot convert filename`
//! diagnostic. This module renders that message identically across the local
//! copy, the flist sender, and the flist receiver so all three paths emit the
//! same bytes.
//!
//! # Upstream Reference
//!
//! - `flist.c:2089-2096` `send_file_name()` - sender: `rprintf(FERROR_XFER, "[%s]
//!   cannot convert filename: %s (%s)\n", who_am_i(), f_name(file, fbuf),
//!   strerror(errno))`.
//! - `flist.c:1086-1090` `recv_file_entry()` - receiver: same message via
//!   `rprintf(FERROR_UTF8, ...)`.
//! - `log.c:666-691` `rwrite()` - the sink escapes the line through
//!   `filtered_fwrite()`; `logging::escape` is oc's single port of it.

use platform::iconv::Fault;

/// Formats the upstream `cannot convert filename` diagnostic for `name_bytes`.
///
/// `role` is the `who_am_i()` token: `"sender"`, `"receiver"`, or `"Receiver"`
/// before the fork. The name is left raw: upstream passes it to `rprintf()`
/// unescaped and `rwrite()` escapes the whole line once at the sink
/// (log.c:666-691), so the caller emits the result through a sink that escapes
/// it. The parenthetical is the `strerror(errno)` of the failed conversion.
#[must_use]
pub fn cannot_convert_filename_message(role: &str, name_bytes: &[u8], fault: Fault) -> Vec<u8> {
    diagnostic_line(role, "cannot convert filename: ", name_bytes, fault)
}

/// What upstream's `full_fname()` prints around a name that is relative to its
/// current directory.
///
/// The default is a process that knows neither: the quoted name alone.
///
/// upstream: util1.c:1650-1680
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FullFname {
    dir: String,
    module: Option<String>,
}

impl FullFname {
    /// `dir` is printed directly before the name and carries its own trailing
    /// slash; `module` is the daemon module named after it.
    #[must_use]
    pub const fn new(dir: String, module: Option<String>) -> Self {
        Self { dir, module }
    }

    /// Quotes the raw `name`. An absolute one gets no directory
    /// (util1.c:1662).
    fn render(&self, name: &[u8]) -> Vec<u8> {
        let mut out = vec![b'"'];
        if !name.starts_with(b"/") {
            out.extend_from_slice(self.dir.as_bytes());
        }
        out.extend_from_slice(name);
        out.push(b'"');
        if let Some(module) = &self.module {
            out.extend_from_slice(format!(" (in {module})").as_bytes());
        }
        out
    }
}

/// Formats the upstream `cannot convert symlink data for` diagnostic.
///
/// Emitted when a symlink TARGET cannot be strictly transcoded under `--iconv`
/// while `CF_SYMLINK_ICONV` is negotiated. Unlike the filename diagnostic,
/// upstream renders the referenced pathname through `full_fname()`, so
/// `name_bytes` (the symlink's own path) goes through `fname`. The name is left
/// raw, as in [`cannot_convert_filename_message`].
///
/// # Upstream Reference
///
/// - `flist.c:2106-2110` `send_file_name()` - sender: `rprintf(FERROR_XFER, "[%s]
///   cannot convert symlink data for: %s (%s)\n", who_am_i(),
///   full_fname(fbuf), strerror(errno))`.
/// - `flist.c:1563-1568` `recv_file_entry()` - receiver: same message via
///   `full_fname(thisname)`.
#[must_use]
pub fn cannot_convert_symlink_message(
    role: &str,
    name_bytes: &[u8],
    fname: &FullFname,
    fault: Fault,
) -> Vec<u8> {
    diagnostic_line(
        role,
        "cannot convert symlink data for: ",
        &fname.render(name_bytes),
        fault,
    )
}

/// Builds `[role] <lead><name> (<strerror>)` with `name` raw.
fn diagnostic_line(role: &str, lead: &str, name: &[u8], fault: Fault) -> Vec<u8> {
    let mut line = format!("[{role}] {lead}").into_bytes();
    line.extend_from_slice(name);
    line.extend_from_slice(format!(" ({})", strerror(fault)).as_bytes());
    line
}

/// Returns the text rsync prints for a failed conversion: `strerror(errno)`
/// after `iconv(3)`.
#[cfg(unix)]
pub(super) fn strerror(fault: Fault) -> String {
    logging::upstream_strerror(&fault.os_error())
}

/// Under Cygwin iconv sets Cygwin's own errno values, which no Win32 code maps
/// to. The texts are those of its `_sys_errlist` (winsup/cygwin/errno.cc).
#[cfg(not(unix))]
pub(super) fn strerror(fault: Fault) -> String {
    match fault {
        Fault::Invalid => "Invalid or incomplete multibyte or wide character",
        Fault::Incomplete => "Invalid argument",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line as `rwrite()` would print it, through the one escaper.
    fn printed(line: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        logging::escape::write_terminal_line_bytes(&mut out, line).expect("write to Vec");
        out
    }

    #[test]
    fn strerror_names_each_fault_without_os_error_suffix() {
        let invalid = strerror(Fault::Invalid);
        assert!(!invalid.is_empty());
        assert!(!invalid.contains("os error"), "{invalid}");
        assert_eq!(strerror(Fault::Incomplete), "Invalid argument");
    }

    #[test]
    fn message_carries_the_name_raw_for_the_sink_to_escape() {
        // WHY: upstream escapes once, at rwrite() (log.c:666-691). A name
        // escaped here as well would be escaped twice at the sink.
        let msg = cannot_convert_filename_message("sender", b"caf\xe9.txt", Fault::Invalid);
        assert!(
            msg.starts_with(b"[sender] cannot convert filename: caf\xe9.txt ("),
            "{}",
            String::from_utf8_lossy(&msg)
        );
        assert!(msg.ends_with(b")"));
    }

    /// The forms 3.5.2 prints: a plain receiver, a daemon at its module root
    /// and below it, and an absolute name, which gets no directory.
    #[test]
    fn full_fname_adds_the_directory_and_the_module() {
        let plain = FullFname::new("/work/".into(), None);
        assert_eq!(plain.render(b"a/caf\xe9"), b"\"/work/a/caf\xe9\"");
        assert_eq!(plain.render(b"/abs"), b"\"/abs\"");
        let root = FullFname::new(String::new(), Some("m".into()));
        assert_eq!(root.render(b"t"), b"\"t\" (in m)");
        let below = FullFname::new("/sub/".into(), Some("m".into()));
        assert_eq!(below.render(b"t"), b"\"/sub/t\" (in m)");
    }

    #[test]
    fn symlink_message_shape_matches_upstream() {
        // upstream renders the referenced pathname via `full_fname()`, which
        // wraps it in double quotes; the wording is "symlink data for".
        let msg = cannot_convert_symlink_message(
            "receiver",
            b"link",
            &FullFname::default(),
            Fault::Invalid,
        );
        assert!(
            msg.starts_with(b"[receiver] cannot convert symlink data for: \"link\" ("),
            "{}",
            String::from_utf8_lossy(&msg)
        );
        assert!(msg.ends_with(b")"));
    }

    /// Without `-8` in the C locale, log.c:691 `filtered_fwrite(.., 1, ..)`
    /// escapes a high byte and a control byte, and passes a tab.
    #[test]
    fn printed_name_escapes_high_and_control_bytes() {
        let out = printed(&cannot_convert_filename_message(
            "sender",
            b"caf\xe9\n\tx",
            Fault::Invalid,
        ));
        assert!(
            out.starts_with(b"[sender] cannot convert filename: caf\\#351\\#012\tx ("),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    /// log.c:425-426 escapes the backslash of a literal `\#ddd` in a name, so
    /// the printed line cannot be mistaken for an escape. The former
    /// protocol-local escaper printed `a\#123b` unchanged here.
    #[test]
    fn printed_name_escapes_a_literal_octal_escape() {
        let out = printed(&cannot_convert_filename_message(
            "receiver",
            b"a\\#123b",
            Fault::Invalid,
        ));
        assert!(
            out.starts_with(b"[receiver] cannot convert filename: a\\#134#123b ("),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    /// With `-8`, log.c:691 passes `use_isprint = 0`: a high byte outside
    /// 0x80-0x9F prints raw and a C1 byte is still escaped (log.c:427-428). The
    /// former protocol-local escaper ignored `-8` and escaped both.
    #[test]
    fn printed_name_honours_eight_bit_output() {
        logging::escape::set_eight_bit_output(true);
        let out = printed(&cannot_convert_filename_message(
            "sender",
            b"caf\xe9\x85",
            Fault::Invalid,
        ));
        logging::escape::set_eight_bit_output(false);
        assert!(
            out.starts_with(b"[sender] cannot convert filename: caf\xe9\\#205 ("),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }
}
