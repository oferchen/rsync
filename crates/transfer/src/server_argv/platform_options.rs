//! Options that rsync 3.5.2 refuses where the platform cannot honour them.

use std::fmt;

/// An option of 3.5.2's table that this platform cannot honour.
///
/// Displays the way upstream names it in a refusal: `--crtimes (-N)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformOption {
    /// The long name, without the leading `--`.
    pub long: &'static str,
    /// The short letter.
    pub letter: char,
}

impl fmt::Display for PlatformOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "--{} (-{})", self.long, self.letter)
    }
}

/// Whether `metadata::set_crtime()` can set a file's creation time here.
///
/// upstream: rsync.h:644-646 defines `SUPPORT_CRTIMES` with `getattrlist()`
/// (macOS) or on Cygwin.
pub const SUPPORTS_CRTIMES: bool = cfg!(any(target_os = "macos", windows));

/// The options every role refuses on this platform.
///
/// The other rows upstream guards this way (`atimes`, `link-dest`, `stop-at`,
/// `outbuf`) work on every platform oc-rsync supports.
///
/// upstream: options.c:1108-1125 `set_refuse_options()`.
pub const UNSUPPORTED_OPTIONS: &[PlatformOption] = if SUPPORTS_CRTIMES {
    &[]
} else {
    &[PlatformOption {
        long: "crtimes",
        letter: 'N',
    }]
};

/// The unsupported option with the long name `name`, if there is one.
#[must_use]
pub fn unsupported_long_option(name: &str) -> Option<&'static PlatformOption> {
    UNSUPPORTED_OPTIONS
        .iter()
        .find(|option| option.long == name)
}

/// The unsupported option with the short letter `letter`, if there is one.
#[must_use]
pub fn unsupported_short_option(letter: char) -> Option<&'static PlatformOption> {
    UNSUPPORTED_OPTIONS
        .iter()
        .find(|option| option.letter == letter)
}
