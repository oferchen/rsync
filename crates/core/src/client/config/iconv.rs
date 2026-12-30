use protocol::iconv::{FilenameConverter, IconvRole, OpenError, trace_peer_charset};

/// Describes the requested iconv charset conversion behaviour.
#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub enum IconvSetting {
    /// No explicit iconv request was provided.
    #[default]
    Unspecified,
    /// Charset conversion is explicitly disabled (`--no-iconv` or `--iconv=-`).
    Disabled,
    /// Charset conversion should use the locale defaults (`--iconv=.`).
    LocaleDefault,
    /// Charset conversion should use the provided local charset and optional remote charset.
    Explicit {
        /// Charset used for local filenames.
        local: String,
        /// Optional charset requested for the remote side; defaults to locale when absent.
        remote: Option<String>,
    },
}

impl IconvSetting {
    /// Parses the value of `--iconv`.
    ///
    /// Every value is accepted. An empty charset is the locale's, on either side
    /// of the comma, and a name is taken as it is, blanks included.
    ///
    /// upstream: rsync.c setup_iconv(), options.c:2517 for a lone `-`.
    #[must_use]
    pub fn parse(spec: &str) -> Self {
        match (spec, spec.split_once(',')) {
            ("-", _) => Self::Disabled,
            (".", _) => Self::LocaleDefault,
            (_, Some((local, remote))) => Self::Explicit {
                local: local.to_owned(),
                remote: Some(remote.to_owned()),
            },
            (_, None) => Self::Explicit {
                local: spec.to_owned(),
                remote: None,
            },
        }
    }

    /// Returns whether the setting explicitly disables iconv conversion.
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Returns whether the setting was not explicitly configured.
    #[must_use]
    pub const fn is_unspecified(&self) -> bool {
        matches!(self, Self::Unspecified)
    }

    /// Returns the CLI value that should be forwarded to downstream invocations.
    pub fn cli_value(&self) -> Option<String> {
        match self {
            Self::Unspecified | Self::Disabled => None,
            Self::LocaleDefault => Some(".".to_owned()),
            Self::Explicit { local, remote } => {
                if let Some(remote) = remote {
                    Some(format!("{local},{remote}"))
                } else {
                    Some(local.clone())
                }
            }
        }
    }

    /// The charset the client itself uses, `.` standing for the locale's.
    fn client_charset(&self) -> Option<&str> {
        match self {
            Self::Unspecified | Self::Disabled => None,
            Self::LocaleDefault => Some("."),
            Self::Explicit { local, .. } => Some(local),
        }
    }

    /// The charset the other process uses: the part after the comma, or the
    /// whole value when there is no comma.
    ///
    /// upstream: rsync.c setup_iconv() - `if (am_server) iconv_opt = cp + 1`
    fn peer_charset(&self) -> Option<&str> {
        match self {
            Self::Explicit {
                remote: Some(remote),
                ..
            } => Some(remote),
            _ => self.client_charset(),
        }
    }

    /// Checks that the client can open its own charset.
    ///
    /// Upstream performs this check once at startup: `setup_iconv()` opens both
    /// directions and calls `exit_cleanup(RERR_UNSUPPORTED)` if one of them
    /// fails, so an unusable charset stops the run before a single file is
    /// examined. The charset after the comma is not checked here: only the peer
    /// knows its charsets, and it ends the run itself.
    ///
    /// # Errors
    ///
    /// Returns the pair that cannot be opened, with upstream's text.
    pub fn check_client_charset(&self) -> Result<(), OpenError> {
        open_wire_converter(self.client_charset()).map(drop)
    }

    /// Checks the charset of the destination of a local copy, which upstream's
    /// second process opens.
    ///
    /// # Errors
    ///
    /// Returns the pair that cannot be opened, with upstream's text.
    pub fn check_destination_charset(&self) -> Result<(), OpenError> {
        open_wire_converter(self.peer_charset()).map(drop)
    }

    /// Opens the converter of a `--server`.
    ///
    /// # Errors
    ///
    /// Returns the pair that cannot be opened, with upstream's text.
    ///
    /// # Upstream Reference
    ///
    /// - `options.c:2517` - `-` turns conversion off only `if (!am_server)`. For
    ///   a server it is a charset name like any other, and cannot be opened.
    pub fn open_server_converter(&self) -> Result<Option<FilenameConverter>, OpenError> {
        let charset = if self.is_disabled() {
            Some("-")
        } else {
            self.peer_charset()
        };
        let converter = open_wire_converter(charset)?;
        if converter.is_some() {
            self.trace(charset);
        }
        Ok(converter)
    }

    /// Resolves the CLI-side iconv setting into a transfer-side
    /// [`FilenameConverter`].
    ///
    /// The converter pairs the client's own charset with UTF-8, the charset of
    /// every name on the wire. The part of `--iconv=LOCAL,REMOTE` after the
    /// comma is the peer's and goes to the remote command line instead.
    ///
    /// Returns `None` when `--iconv` is absent or turned off. A charset that
    /// cannot be opened has already ended the run in
    /// [`IconvSetting::check_client_charset`].
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:93-153` `setup_iconv()` - wire is always UTF-8; it also
    ///   splits `--iconv=LOCAL,REMOTE` (`rsync.c:124-129`).
    /// - `flist.c:1080-1096` `recv_file_entry()` and `flist.c:2075-2113`
    ///   `send_file_list()` - file-list name transcoding.
    /// - `compat.c:753-755` - `CF_SYMLINK_ICONV` is set whenever the build has
    ///   `ICONV_OPTION`, independent of `--iconv`.
    pub fn resolve_converter(&self) -> Option<FilenameConverter> {
        let charset = self.client_charset();
        let converter = open_wire_converter(charset).ok()??;
        self.trace(charset);
        Some(converter)
    }

    /// Resolves the iconv setting into a [`FilenameConverter`] that maps
    /// source names to destination names for a local copy.
    ///
    /// Upstream runs two processes here. The first converts LOCAL to UTF-8, the
    /// second UTF-8 to REMOTE, and the converter does both steps. Without a
    /// comma both processes read the same value, so LOCAL is also the charset
    /// of the destination.
    ///
    /// # Upstream Reference
    ///
    /// - `rsync.c:124-129` - LOCAL/REMOTE split between client and server.
    /// - `rsync.c:136-146` - `ic_send`/`ic_recv` `iconv_open` calls.
    /// - `flist.c:2075-2113` - sender applies `ic_send` to filenames.
    /// - `flist.c:1080-1096` - receiver applies `ic_recv` to filenames.
    pub fn resolve_local_copy_converter(&self) -> Option<FilenameConverter> {
        FilenameConverter::new(self.client_charset()?, self.peer_charset()?).ok()
    }

    /// Announces the opened charset at `--debug=ICONV`.
    ///
    /// upstream: rsync.c:148-151
    fn trace(&self, charset: Option<&str>) {
        let named = charset.filter(|_| *self != Self::LocaleDefault);
        trace_peer_charset(IconvRole::Client, named);
    }
}

/// Opens `charset` against the UTF-8 wire.
fn open_wire_converter(charset: Option<&str>) -> Result<Option<FilenameConverter>, OpenError> {
    charset
        .map(|charset| FilenameConverter::new(charset, "UTF-8"))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::IconvSetting;
    #[cfg(feature = "iconv")]
    use protocol::iconv::FilenameConverter;

    fn explicit(local: &str, remote: Option<&str>) -> IconvSetting {
        IconvSetting::Explicit {
            local: local.to_owned(),
            remote: remote.map(str::to_owned),
        }
    }

    /// The converter of one process with this charset.
    #[cfg(feature = "iconv")]
    fn wire(charset: &str) -> FilenameConverter {
        FilenameConverter::new(charset, "UTF-8").expect("the host knows the charset")
    }

    #[test]
    fn parse_locale_default() {
        let setting = IconvSetting::parse(".");
        assert_eq!(setting, IconvSetting::LocaleDefault);
        assert_eq!(setting.cli_value().as_deref(), Some("."));
    }

    #[test]
    fn parse_disabled() {
        let setting = IconvSetting::parse("-");
        assert!(setting.is_disabled());
        assert!(setting.cli_value().is_none());
    }

    #[test]
    fn parse_explicit_pair() {
        let setting = IconvSetting::parse("utf8,iso88591");
        assert_eq!(
            setting,
            IconvSetting::Explicit {
                local: "utf8".to_owned(),
                remote: Some("iso88591".to_owned()),
            }
        );
        assert_eq!(setting.cli_value().as_deref(), Some("utf8,iso88591"));
    }

    #[test]
    fn parse_single_charset() {
        let setting = IconvSetting::parse("utf8");
        assert_eq!(
            setting,
            IconvSetting::Explicit {
                local: "utf8".to_owned(),
                remote: None,
            }
        );
        assert_eq!(setting.cli_value().as_deref(), Some("utf8"));
    }

    /// Measured on rsync 3.5.3: an empty part is the charset of the locale, and
    /// ` UTF-8` is a name that `iconv_open()` does not know.
    #[test]
    fn parse_keeps_each_part_as_given() {
        for (spec, local, remote) in [
            ("", "", None),
            (",", "", Some("")),
            ("UTF-8,", "UTF-8", Some("")),
            (",UTF-8", "", Some("UTF-8")),
            (" UTF-8", " UTF-8", None),
            ("-,", "-", Some("")),
        ] {
            let setting = IconvSetting::parse(spec);
            assert_eq!(setting, explicit(local, remote), "{spec:?}");
            assert_eq!(setting.cli_value().as_deref(), Some(spec), "{spec:?}");
        }
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn an_empty_part_is_the_charset_of_the_locale() {
        let locale = wire(".");
        let setting = IconvSetting::parse(",UTF-8");
        assert_eq!(setting.resolve_converter(), Some(locale.clone()));
        let setting = IconvSetting::parse("UTF-8,");
        assert_eq!(setting.open_server_converter(), Ok(Some(locale)));
    }

    #[test]
    fn resolve_converter_unspecified_is_none() {
        assert!(IconvSetting::Unspecified.resolve_converter().is_none());
    }

    #[test]
    fn resolve_converter_disabled_is_none() {
        assert!(IconvSetting::Disabled.resolve_converter().is_none());
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_converter_locale_default_opens_the_locale_charset() {
        let converter = IconvSetting::LocaleDefault
            .resolve_converter()
            .expect("locale-default should produce a converter");
        assert_eq!(converter, wire("."));
    }

    /// upstream: rsync.c:136-146 - the wire is always UTF-8, and the remote
    /// half of LOCAL,REMOTE is the peer's charset.
    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_converter_pairs_the_local_charset_with_the_wire() {
        for (local, remote) in [
            ("UTF-8", Some("ISO-8859-1")),
            ("ISO-8859-1", Some("UTF-8")),
            ("ISO-8859-1", None),
        ] {
            assert_eq!(
                explicit(local, remote).resolve_converter(),
                Some(wire(local))
            );
        }
    }

    /// WHY: a server uses the part after the comma. Reading the first part
    /// would store names in the client's charset.
    #[cfg(feature = "iconv")]
    #[test]
    fn a_server_opens_the_charset_after_the_comma() {
        let setting = explicit("UTF-8", Some("ISO-8859-1"));
        assert_eq!(
            setting.open_server_converter(),
            Ok(Some(wire("ISO-8859-1")))
        );
        let setting = explicit("ISO-8859-1", None);
        assert_eq!(
            setting.open_server_converter(),
            Ok(Some(wire("ISO-8859-1")))
        );
        assert_eq!(IconvSetting::Unspecified.open_server_converter(), Ok(None));
    }

    /// WHY: the peer may know a charset that this host does not, so only the
    /// peer can refuse it.
    #[test]
    fn the_client_checks_only_its_own_charset() {
        let setting = explicit("UTF-8", Some("NOSUCH"));
        assert_eq!(setting.check_client_charset(), Ok(()));
        let refusal = setting.check_destination_charset().expect_err("unknown");
        assert_eq!(
            refusal.to_string(),
            r#"iconv_open("UTF-8", "NOSUCH") failed"#
        );
        assert!(
            explicit("NOSUCH", Some("UTF-8"))
                .check_client_charset()
                .is_err()
        );
    }

    #[test]
    fn resolve_converter_malformed_local_falls_back_to_none() {
        let setting = IconvSetting::Explicit {
            local: "definitely-not-a-real-charset".to_owned(),
            remote: Some("UTF-8".to_owned()),
        };
        assert!(setting.resolve_converter().is_none());
    }

    #[test]
    fn resolve_local_copy_converter_unspecified_is_none() {
        assert!(
            IconvSetting::Unspecified
                .resolve_local_copy_converter()
                .is_none()
        );
    }

    #[test]
    fn resolve_local_copy_converter_disabled_is_none() {
        assert!(
            IconvSetting::Disabled
                .resolve_local_copy_converter()
                .is_none()
        );
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_local_copy_converter_locale_default_uses_it_on_both_sides() {
        let converter = IconvSetting::LocaleDefault
            .resolve_local_copy_converter()
            .expect("locale-default produces a converter");
        let locale = wire(".");
        assert_eq!(
            converter.local_encoding_name(),
            locale.local_encoding_name()
        );
        assert_eq!(
            converter.remote_encoding_name(),
            locale.local_encoding_name()
        );
    }

    /// WHY: without a comma both of upstream's processes read the same value,
    /// so the destination keeps the source's bytes. Pairing it with UTF-8 would
    /// change every name.
    #[cfg(feature = "iconv")]
    #[test]
    fn resolve_local_copy_converter_uses_both_sides() {
        for (local, remote, destination) in [
            ("UTF-8", Some("ISO-8859-1"), "ISO-8859-1"),
            ("ISO-8859-1", None, "ISO-8859-1"),
        ] {
            let converter = explicit(local, remote)
                .resolve_local_copy_converter()
                .expect("both charsets are known");
            assert_eq!(converter.local_encoding_name(), local);
            assert_eq!(converter.remote_encoding_name(), destination);
        }
    }

    #[test]
    fn resolve_local_copy_converter_malformed_falls_back_to_none() {
        let setting = IconvSetting::Explicit {
            local: "definitely-not-a-real-charset".to_owned(),
            remote: Some("UTF-8".to_owned()),
        };
        assert!(setting.resolve_local_copy_converter().is_none());
    }

    mod debug_iconv_emissions {
        //! Pinning tests for `--debug=ICONV,1` producer wiring at
        //! converter-construction time. The emission shape and gating
        //! tests live in `protocol::iconv::trace`; this module verifies
        //! that `IconvSetting::resolve_converter` invokes the producer
        //! once per successful converter.

        use super::IconvSetting;
        use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};

        fn init_iconv(level: u8) {
            let mut cfg = VerbosityConfig::default();
            cfg.debug.iconv = level;
            init(cfg);
            let _ = drain_events();
        }

        fn iconv_messages() -> Vec<String> {
            drain_events()
                .into_iter()
                .filter_map(|event| match event {
                    DiagnosticEvent::Debug {
                        flag: DebugFlag::Iconv,
                        message,
                        ..
                    } => Some(message),
                    _ => None,
                })
                .collect()
        }

        #[cfg(feature = "iconv")]
        #[test]
        fn locale_default_emits_locale_placeholder() {
            // upstream: rsync.c:148-151 - `--iconv=.` renders charset as
            // "[LOCALE]" because *charset evaluates to NUL after
            // setup_iconv resolves the default.
            init_iconv(1);
            let _ = IconvSetting::LocaleDefault.resolve_converter();
            let m = iconv_messages();
            assert!(
                m.iter().any(|s| s == "[client] charset: [LOCALE]"),
                "missing locale-default emission: {m:?}"
            );
        }

        #[cfg(feature = "iconv")]
        #[test]
        fn explicit_charset_emits_charset_name() {
            // upstream: rsync.c:148-151 - explicit `--iconv=LOCAL` (or
            // LOCAL,REMOTE) names the charset directly.
            init_iconv(1);
            let setting = IconvSetting::Explicit {
                local: "ISO-8859-1".to_owned(),
                remote: Some("UTF-8".to_owned()),
            };
            let _ = setting.resolve_converter();
            let m = iconv_messages();
            assert!(
                m.iter().any(|s| s == "[client] charset: ISO-8859-1"),
                "missing explicit-charset emission: {m:?}"
            );
        }

        #[test]
        fn unspecified_and_disabled_do_not_emit() {
            // upstream: setup_iconv early-returns when iconv_opt is unset
            // (rsync.c:121-122); no DEBUG_GTE(ICONV, 1) fires.
            init_iconv(2);
            let _ = IconvSetting::Unspecified.resolve_converter();
            let _ = IconvSetting::Disabled.resolve_converter();
            assert!(
                iconv_messages().is_empty(),
                "unspecified/disabled must not emit"
            );
        }

        #[test]
        fn level0_suppresses_resolve_converter_emission() {
            // upstream: DEBUG_GTE(ICONV, 1) is false when --debug=ICONV is off.
            init_iconv(0);
            let _ = IconvSetting::LocaleDefault.resolve_converter();
            assert!(
                iconv_messages().is_empty(),
                "level-0 must gate the resolve_converter emission"
            );
        }

        #[test]
        fn malformed_charset_does_not_emit() {
            // upstream: rsync.c:136-140 - iconv_open failure aborts via
            // exit_cleanup before the DEBUG_GTE(ICONV, 1) emission. We
            // mirror the same ordering by skipping the trace when
            // FilenameConverter::new errors out.
            init_iconv(1);
            let setting = IconvSetting::Explicit {
                local: "definitely-not-a-real-charset".to_owned(),
                remote: Some("UTF-8".to_owned()),
            };
            assert!(setting.resolve_converter().is_none());
            assert!(
                iconv_messages().is_empty(),
                "failed conversion must not emit the success-path level-1 line"
            );
        }
    }
}
