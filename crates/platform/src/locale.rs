//! Process locale initialisation.
//!
//! upstream: main.c:2123-2124 calls `setlocale(LC_CTYPE, "")` before it parses
//! any option, and rsync.c:76-85 `default_charset()` then names the active
//! codeset with `nl_langinfo(CODESET)`. The codeset decides which name bytes
//! the client's terminal output treats as printable (rsync.c:100-103, log.c:666).

/// Adopts the environment's `LC_CTYPE` locale and returns its codeset name.
///
/// Mirrors upstream's `setlocale(LC_CTYPE, "")` followed by
/// `nl_langinfo(CODESET)`. When the environment names a locale the system
/// does not have, `setlocale` leaves the `C` locale in place, exactly as it
/// does for upstream, and the `C` codeset is returned.
///
/// Must be called once, before any thread exists: `setlocale` is not
/// thread-safe. Returns `None` when the codeset cannot be read.
#[cfg(unix)]
#[allow(unsafe_code)]
#[must_use]
pub fn init_ctype_locale() -> Option<String> {
    // SAFETY: `setlocale` takes a valid category and a NUL-terminated string
    // that outlives the call; the caller guarantees no other thread exists, so
    // no concurrent locale query can observe the switch. Neither `nix` nor
    // `rustix` wraps `setlocale`.
    unsafe { libc::setlocale(libc::LC_CTYPE, c"".as_ptr()) };
    ctype_codeset()
}

/// Returns the codeset name of the current `LC_CTYPE` locale.
#[cfg(unix)]
#[allow(unsafe_code)]
fn ctype_codeset() -> Option<String> {
    // SAFETY: `nl_langinfo` returns a pointer to a NUL-terminated string owned
    // by the C library that stays valid until the next locale change; it is
    // copied out before this function returns. A NULL return is handled.
    // Neither `nix` nor `rustix` wraps `nl_langinfo`.
    let codeset = unsafe { libc::nl_langinfo(libc::CODESET) };
    if codeset.is_null() {
        return None;
    }
    // SAFETY: `codeset` is non-null and NUL-terminated (see above).
    let name = unsafe { std::ffi::CStr::from_ptr(codeset) };
    Some(name.to_string_lossy().into_owned())
}

/// Returns the charset that `--iconv=.` stands for.
///
/// upstream: rsync.c get_locale_charset() - `nl_langinfo(CODESET)`.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[must_use]
pub fn name_charset() -> String {
    ctype_codeset().unwrap_or_else(|| "UTF-8".to_owned())
}

/// Returns the charset that `--iconv=.` stands for.
///
/// upstream: rsync.c get_locale_charset() - on macOS libcharset answers
/// `UTF-8` in every locale. Windows has no `LC_CTYPE` locale; UTF-8 is the
/// default of Cygwin, under which rsync runs there.
#[cfg(any(not(unix), target_vendor = "apple"))]
#[must_use]
pub fn name_charset() -> String {
    "UTF-8".to_owned()
}

/// Windows has no C-library `LC_CTYPE` locale to adopt, so no codeset is
/// reported and callers keep the conservative escaping of an unknown codeset.
#[cfg(not(unix))]
#[must_use]
pub fn init_ctype_locale() -> Option<String> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::{init_ctype_locale, name_charset};

    /// WHY: the codeset drives which name bytes reach the terminal raw, so the
    /// call must report one on every Unix this crate builds for.
    #[test]
    fn reports_a_codeset() {
        let codeset = init_ctype_locale().expect("nl_langinfo(CODESET)");
        assert_ne!(codeset, "");
    }

    /// WHY: `--iconv=.` opens this name, so the host has to know it.
    #[test]
    fn the_name_charset_can_be_opened() {
        let charset = name_charset();
        assert!(
            crate::iconv::Iconv::open("UTF-8", &charset).is_ok(),
            "{charset}"
        );
    }
}
