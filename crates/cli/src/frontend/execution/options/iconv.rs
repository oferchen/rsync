//! Iconv charset specification parsing for `--iconv` and `--no-iconv` arguments.

use std::ffi::OsStr;

use core::{
    client::IconvSetting,
    message::{Message, Role},
    rsync_error,
};

/// Resolves the iconv setting from `--iconv` and `--no-iconv` arguments.
///
/// - If `spec` is `Some`, parses the charset specification. A `local_copy` also
///   needs the charset after the comma, which a remote peer opens itself.
/// - If `disable` is `true` and no spec is given, returns `Disabled`.
/// - Otherwise returns `Unspecified`.
///
/// When the `iconv` cargo feature is disabled, an explicit `--iconv=...` is a
/// hard error rather than a silent no-op that would pass non-ASCII filenames
/// through untranscoded.
///
/// # Errors
///
/// Returns a client-role `Message` for a charset that cannot be opened (exit 4,
/// or 12 for the destination of a local copy), or an iconv-disabled build
/// (exit 1).
///
/// upstream: options.c:892 (`--iconv` is a plain string option), options.c:2515-2525
/// (`-` clears it on the client), rsync.c:setup_iconv() (splits `LOCAL,REMOTE` and
/// opens the converters).
pub(crate) fn resolve_iconv_setting(
    spec: Option<&OsStr>,
    disable: bool,
    local_copy: bool,
) -> Result<IconvSetting, Message> {
    if let Some(value) = spec {
        accept_parsed_setting(IconvSetting::parse(&value.to_string_lossy()), local_copy)
    } else if disable {
        Ok(IconvSetting::Disabled)
    } else {
        Ok(IconvSetting::Unspecified)
    }
}

/// Accepts a parsed setting when the `iconv` feature is enabled, after
/// checking that this process can open the charsets it needs.
///
/// Upstream refuses to start when `iconv_open` fails, exiting
/// `RERR_UNSUPPORTED` (4) from `setup_iconv()` (`rsync.c:136-146`). Like the
/// `#[cfg(not(feature = "iconv"))]` twin below, this refuses rather than
/// completing the transfer with filenames silently untranscoded; only the exit
/// code differs, each matching its own upstream site.
#[cfg(feature = "iconv")]
fn accept_parsed_setting(setting: IconvSetting, local_copy: bool) -> Result<IconvSetting, Message> {
    // upstream: rsync.c:139 - `exit_cleanup(RERR_UNSUPPORTED)`.
    setting
        .check_client_charset()
        .map_err(|refusal| rsync_error!(4, refusal.to_string()).with_role(Role::Client))?;
    // upstream: the destination's charset is opened by the second process of a
    // local copy (pipe.c local_child()). Its exit closes the stream, and the
    // first process ends with RERR_STREAMIO.
    if local_copy {
        setting
            .check_destination_charset()
            .map_err(|refusal| rsync_error!(12, refusal.to_string()).with_role(Role::Client))?;
    }
    Ok(setting)
}

/// Rejects an explicit iconv setting with a hard error when the `iconv`
/// feature was disabled at build time.
///
/// upstream: options.c:1167-1169 - a build without `ICONV_OPTION` refuses
/// `--iconv` as an unsupported option.
#[cfg(not(feature = "iconv"))]
fn accept_parsed_setting(
    _setting: IconvSetting,
    _local_copy: bool,
) -> Result<IconvSetting, Message> {
    Err(rsync_error!(
        1,
        "--iconv requires the iconv feature, which was disabled at build time".to_owned()
    )
    .with_role(Role::Client))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn resolve_iconv_setting_none_not_disabled() {
        let result = resolve_iconv_setting(None, false, true).unwrap();
        assert_eq!(result, IconvSetting::Unspecified);
    }

    /// An unopenable charset must ABORT with upstream's exit code and text,
    /// never resolve to "no conversion".
    ///
    /// Upstream `setup_iconv()` calls `exit_cleanup(RERR_UNSUPPORTED)` when
    /// `iconv_open` fails (`rsync.c:136-146`) and prints
    /// `iconv_open("UTF-8", "<charset>") failed`. Measured against a built
    /// rsync 3.5.0: `--iconv=NOSUCHCHARSET` gives exit 4 and transfers
    /// nothing, where oc used to give exit 0 having copied every file with
    /// the conversion silently dropped.
    ///
    /// Asserts the exit code AND the message, because on a path whose whole
    /// purpose is telling the operator what went wrong, exit-4-with-other-
    /// wording is a half-fix.
    #[cfg(feature = "iconv")]
    #[test]
    fn unopenable_charset_exits_4_with_upstream_text() {
        let error = resolve_iconv_setting(Some(&os("NOSUCHCHARSET")), false, true)
            .expect_err("an unopenable charset must not resolve to a setting");

        assert_eq!(
            error.code(),
            Some(4),
            "upstream: rsync.c:139 RERR_UNSUPPORTED"
        );
        assert!(
            error
                .to_string()
                .contains(r#"iconv_open("UTF-8", "NOSUCHCHARSET") failed"#),
            "message must match upstream rsync.c:136-137, got: {error}"
        );
    }

    /// The post-comma half names the charset of the other process. A local copy
    /// runs both halves here and exits as upstream's first process does when
    /// the second one is gone; with a remote peer only the peer can tell.
    #[cfg(feature = "iconv")]
    #[test]
    fn unopenable_remote_charset_is_rejected_too() {
        let error = resolve_iconv_setting(Some(&os("UTF-8,NOSUCHCHARSET")), false, true)
            .expect_err("an unopenable remote charset must not resolve to a setting");

        assert_eq!(error.code(), Some(12));
        assert!(
            error
                .to_string()
                .contains(r#"iconv_open("UTF-8", "NOSUCHCHARSET") failed"#),
            "the failing charset must be named, got: {error}"
        );
        resolve_iconv_setting(Some(&os("UTF-8,NOSUCHCHARSET")), false, false)
            .expect("the peer decides about its own charset");
    }

    /// Non-vacuity: a charset that CAN be opened still resolves, so the two
    /// assertions above are detecting the rejection rather than a parser
    /// that rejects every explicit spec.
    #[cfg(feature = "iconv")]
    #[test]
    fn openable_charset_still_resolves() {
        resolve_iconv_setting(Some(&os("UTF-8,UTF-8")), false, true)
            .expect("a charset pair that opens must be accepted");
    }

    #[test]
    fn resolve_iconv_setting_none_disabled() {
        let result = resolve_iconv_setting(None, true, true).unwrap();
        assert_eq!(result, IconvSetting::Disabled);
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_iconv_setting_valid_spec() {
        let result = resolve_iconv_setting(Some(&os("UTF-8")), false, true).unwrap();
        assert_eq!(
            result,
            IconvSetting::Explicit {
                local: "UTF-8".to_owned(),
                remote: None,
            }
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_iconv_setting_both_charsets() {
        let result = resolve_iconv_setting(Some(&os("UTF-8,ISO-8859-1")), false, true).unwrap();
        assert_eq!(
            result,
            IconvSetting::Explicit {
                local: "UTF-8".to_owned(),
                remote: Some("ISO-8859-1".to_owned()),
            }
        );
    }

    /// rsync 3.5.3 takes the locale's charset for an empty part and exits 0.
    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_iconv_setting_accepts_empty_parts() {
        for spec in ["", ",", "UTF-8,", ",UTF-8"] {
            let result = resolve_iconv_setting(Some(&os(spec)), false, true);
            assert!(result.is_ok(), "{spec:?}");
        }
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_iconv_setting_locale_default() {
        let result = resolve_iconv_setting(Some(&os(".")), false, true).unwrap();
        assert_eq!(result, IconvSetting::LocaleDefault);
    }

    #[cfg(not(feature = "iconv"))]
    #[test]
    fn resolve_iconv_setting_rejects_explicit_when_feature_off() {
        // When the iconv feature is compiled out, an
        // explicit --iconv=LOCAL,REMOTE must produce a hard error rather
        // than silently no-opping.
        let result = resolve_iconv_setting(Some(&os("UTF-8,ISO-8859-1")), false, true);
        assert!(result.is_err());
    }

    #[cfg(not(feature = "iconv"))]
    #[test]
    fn resolve_iconv_setting_rejects_locale_default_when_feature_off() {
        let result = resolve_iconv_setting(Some(&os(".")), false, true);
        assert!(result.is_err());
    }

    #[cfg(not(feature = "iconv"))]
    #[test]
    fn resolve_iconv_setting_accepts_no_iconv_when_feature_off() {
        // --no-iconv must always succeed regardless of feature gating.
        let result = resolve_iconv_setting(None, true, true).unwrap();
        assert_eq!(result, IconvSetting::Disabled);
    }

    #[cfg(not(feature = "iconv"))]
    #[test]
    fn resolve_iconv_setting_accepts_absence_when_feature_off() {
        let result = resolve_iconv_setting(None, false, true).unwrap();
        assert_eq!(result, IconvSetting::Unspecified);
    }
}
