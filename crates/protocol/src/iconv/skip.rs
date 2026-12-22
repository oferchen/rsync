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
//! - `flist.c:2016-2023` `send_file_name()` - sender: `rprintf(FERROR_XFER, "[%s]
//!   cannot convert filename: %s (%s)\n", who_am_i(), f_name(file, fbuf),
//!   strerror(errno))`.
//! - `flist.c:1065-1069` `recv_file_entry()` - receiver: same message via
//!   `rprintf(FERROR_UTF8, ...)`.
//! - `log.c:476-499` `rwrite()` - the sink escapes the line through
//!   `filtered_fwrite()`; `logging::escape` is oc's single port of it.

/// Formats the upstream `cannot convert filename` diagnostic for `name_bytes`.
///
/// `role` is the `who_am_i()` token: `"sender"`, `"receiver"`, or `"Receiver"`
/// before the fork. The name is left raw: upstream passes it to `rprintf()`
/// unescaped and `rwrite()` escapes the whole line once at the sink
/// (log.c:476-499), so the caller emits the result through a sink that escapes
/// it. The parenthetical is
/// `strerror(EILSEQ)` - the errno `iconv(3)` sets when a byte sequence has no
/// representation in the target charset.
#[must_use]
pub fn cannot_convert_filename_message(role: &str, name_bytes: &[u8]) -> Vec<u8> {
    diagnostic_line(role, "cannot convert filename: ", name_bytes)
}

/// What upstream's `full_fname()` prints around a name that is relative to its
/// current directory.
///
/// The default is a process that knows neither: the quoted name alone.
///
/// upstream: util1.c:1528-1558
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
    /// (util1.c:1540).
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
/// - `flist.c:2033-2037` `send_file_name()` - sender: `rprintf(FERROR_XFER, "[%s]
///   cannot convert symlink data for: %s (%s)\n", who_am_i(),
///   full_fname(fbuf), strerror(errno))`.
/// - `flist.c:1540-1545` `recv_file_entry()` - receiver: same message via
///   `full_fname(thisname)`.
#[must_use]
pub fn cannot_convert_symlink_message(role: &str, name_bytes: &[u8], fname: &FullFname) -> Vec<u8> {
    diagnostic_line(
        role,
        "cannot convert symlink data for: ",
        &fname.render(name_bytes),
    )
}

/// Builds `[role] <lead><name> (strerror(EILSEQ))` with `name` raw.
fn diagnostic_line(role: &str, lead: &str, name: &[u8]) -> Vec<u8> {
    let mut line = format!("[{role}] {lead}").into_bytes();
    line.extend_from_slice(name);
    line.extend_from_slice(format!(" ({})", eilseq_strerror()).as_bytes());
    line
}

/// Returns the platform `strerror(EILSEQ)` text used in the parenthetical of
/// the `cannot convert filename` diagnostic.
///
/// `iconv(3)` sets `errno` to `EILSEQ` when an input byte sequence has no
/// representation in the target charset; upstream prints `strerror(errno)`.
/// The errno value differs per platform, so it is resolved from the OS.
#[must_use]
pub fn eilseq_strerror() -> String {
    #[cfg(target_os = "linux")]
    const EILSEQ: i32 = 84;
    #[cfg(target_os = "macos")]
    const EILSEQ: i32 = 92;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    const EILSEQ: i32 = 84;

    // Under Cygwin iconv reports its own EILSEQ (138), which no Win32 code
    // maps to; the text is Cygwin's _sys_errlist[138] (winsup/cygwin/errno.cc).
    #[cfg(windows)]
    return String::from("Invalid or incomplete multibyte or wide character");
    #[cfg(not(windows))]
    logging::upstream_strerror(&std::io::Error::from_raw_os_error(EILSEQ))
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
    fn strerror_is_non_empty_without_os_error_suffix() {
        let s = eilseq_strerror();
        assert!(!s.is_empty());
        assert!(!s.contains("os error"), "{s}");
    }

    #[test]
    fn message_carries_the_name_raw_for_the_sink_to_escape() {
        // WHY: upstream escapes once, at rwrite() (log.c:476-499). A name
        // escaped here as well would be escaped twice at the sink.
        let msg = cannot_convert_filename_message("sender", b"caf\xe9.txt");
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
        let msg = cannot_convert_symlink_message("receiver", b"link", &FullFname::default());
        assert!(
            msg.starts_with(b"[receiver] cannot convert symlink data for: \"link\" ("),
            "{}",
            String::from_utf8_lossy(&msg)
        );
        assert!(msg.ends_with(b")"));
    }

    /// Without `-8` in the C locale, log.c:499 `filtered_fwrite(.., 1, ..)`
    /// escapes a high byte and a control byte, and passes a tab.
    #[test]
    fn printed_name_escapes_high_and_control_bytes() {
        let out = printed(&cannot_convert_filename_message("sender", b"caf\xe9\n\tx"));
        assert!(
            out.starts_with(b"[sender] cannot convert filename: caf\\#351\\#012\tx ("),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    /// log.c:288-289 escapes the backslash of a literal `\#ddd` in a name, so
    /// the printed line cannot be mistaken for an escape. The former
    /// protocol-local escaper printed `a\#123b` unchanged here.
    #[test]
    fn printed_name_escapes_a_literal_octal_escape() {
        let out = printed(&cannot_convert_filename_message("receiver", b"a\\#123b"));
        assert!(
            out.starts_with(b"[receiver] cannot convert filename: a\\#134#123b ("),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }

    /// With `-8`, log.c:499 passes `use_isprint = 0`: a high byte outside
    /// 0x80-0x9F prints raw and a C1 byte is still escaped (log.c:290-291). The
    /// former protocol-local escaper ignored `-8` and escaped both.
    #[test]
    fn printed_name_honours_eight_bit_output() {
        logging::escape::set_eight_bit_output(true);
        let out = printed(&cannot_convert_filename_message("sender", b"caf\xe9\x85"));
        logging::escape::set_eight_bit_output(false);
        assert!(
            out.starts_with(b"[sender] cannot convert filename: caf\xe9\\#205 ("),
            "{}",
            String::from_utf8_lossy(&out)
        );
    }
}
