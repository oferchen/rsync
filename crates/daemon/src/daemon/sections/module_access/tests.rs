#[cfg(test)]
mod module_access_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn sanitize_module_identifier_preserves_clean_input() {
        let clean = "my_module-123";
        let result = sanitize_module_identifier(clean);
        assert_eq!(result, clean);
        assert!(matches!(result, Cow::Borrowed(_)));
    }

    #[test]
    fn sanitize_module_identifier_replaces_control_characters() {
        let dirty = "module\nwith\tcontrols\r";
        let result = sanitize_module_identifier(dirty);
        assert_eq!(result, "module?with?controls?");
        assert!(matches!(result, Cow::Owned(_)));
    }

    #[test]
    fn sanitize_module_identifier_handles_mixed_content() {
        let mixed = "mod\x00ule_\x1bname";
        let result = sanitize_module_identifier(mixed);
        assert_eq!(result, "mod?ule_?name");
    }

    #[test]
    fn read_client_arguments_protocol_30_null_terminated() {
        let input = b"--server\0--sender\0-r\0.\0\0";
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("should read arguments");

        assert_eq!(args, vec!["--server", "--sender", "-r", "."]);
    }

    #[test]
    fn read_client_arguments_protocol_30_stops_at_empty() {
        let input = b"--server\0\0more\0data\0";
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("should read arguments");

        assert_eq!(args, vec!["--server"]);
    }

    #[test]
    fn read_client_arguments_protocol_29_newline_terminated() {
        let input = b"--server\n--sender\n-r\n.\n\n";
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V29))
            .expect("should read arguments");

        assert_eq!(args, vec!["--server", "--sender", "-r", "."]);
    }

    #[test]
    fn read_client_arguments_protocol_29_stops_at_empty_line() {
        let input = b"--server\n\nmore\n";
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V29))
            .expect("should read arguments");

        assert_eq!(args, vec!["--server"]);
    }

    #[test]
    fn read_client_arguments_handles_eof() {
        let input = b"--server\0--sender\0";
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("should read arguments");

        assert_eq!(args, vec!["--server", "--sender"]);
    }

    #[test]
    fn read_client_arguments_empty_input() {
        let input = b"";
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("should read arguments");

        assert!(args.is_empty());
    }

    // upstream: io.c:1575-1584 unbackslash_arg().
    #[test]
    fn unbackslash_arg_collapses_backslash_escapes() {
        assert_eq!(unbackslash_arg("plain"), "plain");
        assert_eq!(unbackslash_arg("\\*"), "*");
        assert_eq!(unbackslash_arg("\\;\\&\\|"), ";&|");
        assert_eq!(
            unbackslash_arg("--groupmap=\\*:1234\\;dangerous"),
            "--groupmap=*:1234;dangerous"
        );
        // A lone trailing backslash is preserved verbatim, matching upstream's
        // `if (*f == '\\' && f[1])` guard.
        assert_eq!(unbackslash_arg("trailing\\"), "trailing\\");
        // Double backslash escapes to single, mirroring upstream.
        assert_eq!(unbackslash_arg("\\\\"), "\\");
    }

    // upstream: io.c:1621-1643 - unescape applies only to args before the `.`
    // CWD marker; file args after the dot pass through verbatim because the
    // upstream loop dispatches them through glob_expand() instead.
    #[test]
    fn unescape_phase1_option_args_stops_at_dot_marker() {
        let args = vec![
            "--server".to_owned(),
            "--groupmap=\\*:1234".to_owned(),
            ".".to_owned(),
            "module/file\\*".to_owned(),
        ];
        let out = unescape_phase1_option_args(args);
        assert_eq!(
            out,
            vec![
                "--server".to_owned(),
                "--groupmap=*:1234".to_owned(),
                ".".to_owned(),
                "module/file\\*".to_owned(),
            ]
        );
    }

    // upstream: clientserver.c:1194 - first read_args() call passes
    // `unescape=1` so a non-protect daemon receiver round-trips shell-escaped
    // option values. Without this, --groupmap=*:1234 sent under non-protect
    // arrives at the daemon as the literal "\*:1234".
    #[test]
    fn unescape_phase1_option_args_no_dot_marker_unescapes_all() {
        let args = vec![
            "--usermap=\\*:5678".to_owned(),
            "--groupmap=\\*:1234\\;dangerous".to_owned(),
        ];
        let out = unescape_phase1_option_args(args);
        assert_eq!(
            out,
            vec![
                "--usermap=*:5678".to_owned(),
                "--groupmap=*:1234;dangerous".to_owned(),
            ]
        );
    }

    // upstream: clientserver.c:1194,1204 - the daemon parses BOTH phase 1
    // (cmdline) and phase 2 (stdin / secluded-args) and the union of their
    // options drives the transfer. The compact flag string (`-slogDtprIzxe...`)
    // and the role marker `--sender` live in phase 1; long-form options such
    // as `--groupmap=*:GID` live in phase 2. Dropping phase 1 (the prior
    // oc-rsync behaviour) silently removed `-l`, `-r`, `-z`, `--sender`, ...
    // and broke `daemon-groupmap-wild` under secluded-args mode because
    // compression negotiation diverged before the transfer could start.
    #[test]
    fn merge_secluded_args_prepends_phase1_and_skips_rsync_arg0() {
        let phase1 = vec![
            "--server".to_owned(),
            "--sender".to_owned(),
            "-slogDtprIze.LsfxCIvu".to_owned(),
            "--iconv=UTF-8".to_owned(),
        ];
        let phase2 = vec![
            "rsync".to_owned(),
            "--log-format=%i".to_owned(),
            "--groupmap=*:1000".to_owned(),
            ".".to_owned(),
            "upload/".to_owned(),
        ];
        let merged = merge_secluded_args(phase1, phase2);
        assert_eq!(
            merged,
            vec![
                "--server".to_owned(),
                "--sender".to_owned(),
                "-slogDtprIze.LsfxCIvu".to_owned(),
                "--iconv=UTF-8".to_owned(),
                "--log-format=%i".to_owned(),
                "--groupmap=*:1000".to_owned(),
                ".".to_owned(),
                "upload/".to_owned(),
            ],
        );
    }

    // WHY: below protocol 30 a client sends its paths in both lists. Two `.` in
    // a row of words made the second one a path: the whole module was sent, and
    // `--remove-source-files` emptied it.
    #[test]
    fn merge_secluded_args_takes_the_repeated_words_from_phase2_only() {
        let words = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        for (phase1, phase2, merged) in [
            (
                "--server --sender -sr (null) . m/d/f",
                "rsync . m/d/f",
                "--server --sender -sr . m/d/f",
            ),
            // The value of an option can be a lone `.` too.
            (
                "--server -sr --iconv=. (null) --delete --temp-dir . . m/d/",
                "rsync --delete --temp-dir . . m/d/",
                "--server -sr --iconv=. --delete --temp-dir . . m/d/",
            ),
            (
                "--server --sender -sr . m/d/f",
                "rsync . m/d/f",
                "--server --sender -sr . m/d/f",
            ),
        ] {
            let found = merge_secluded_args(words(phase1), words(phase2));
            assert_eq!(found, words(merged), "{phase1}");
        }
    }

    // Phase 2 wire output drops the "rsync" arg0 only when it really is at
    // index 0 (upstream `rsync.c:301` `args[i] = "rsync"`). A legitimate
    // user-visible arg literally equal to "rsync" never appears at index 0
    // of phase 2 because upstream emits it only as the synthetic arg0; the
    // first arg the client supplies is `--server`, so the heuristic is safe.
    #[test]
    fn merge_secluded_args_passes_phase2_through_when_no_synthetic_arg0() {
        let phase1 = vec!["--server".to_owned(), "-logDtpr".to_owned()];
        let phase2 = vec![".".to_owned(), "mod/".to_owned()];
        let merged = merge_secluded_args(phase1, phase2);
        assert_eq!(
            merged,
            vec![
                "--server".to_owned(),
                "-logDtpr".to_owned(),
                ".".to_owned(),
                "mod/".to_owned(),
            ],
        );
    }

    // upstream issue #829: under secluded-args mode the client emits
    // `--groupmap=*:GID` literally on the phase 2 wire (`safe_arg()` skips
    // the WILD_CHARS escape when `protect_args` is set, `options.c:3258`).
    // After `merge_secluded_args` the daemon's `apply_long_form_args` sees
    // the wildcard intact and `GroupMapping::parse` consumes it without
    // rejecting the `*` matcher.
    //
    // Windows lacks POSIX user/group concepts so the metadata crate ships a
    // `GroupMapping::parse` stub that always returns `Err` (see
    // `metadata/src/mapping_win.rs`). The assertion that `config.group_mapping`
    // is populated therefore only applies on Unix targets.
    #[cfg(unix)]
    #[test]
    fn merge_secluded_args_preserves_groupmap_wildcard_through_apply_long_form() {
        let phase1 = vec!["--server".to_owned(), "-logDtpr".to_owned()];
        let phase2 = vec![
            "rsync".to_owned(),
            "--groupmap=*:1234".to_owned(),
            ".".to_owned(),
            "upload/".to_owned(),
        ];
        let merged = merge_secluded_args(phase1, phase2);

        let mut config = ServerConfig::default();
        let unknown = apply_long_form_args(&merged, &mut config);
        assert!(unknown.is_none());
        let mapping = config.group_mapping.expect("groupmap should be parsed");
        assert_eq!(mapping.spec(), "*:1234");
    }

    // upstream: options.c:2969-2978 - the daemon parses the client-forwarded
    // --log-format to set stdout_format_has_i. `%i` enables itemize of
    // significant items; `%i%I` is the `-ii` level that also itemizes unchanged
    // entries. Without the `%I` -> itemize_unchanged mapping a `-ii` push to an
    // oc daemon drops every unchanged row.
    // upstream: compat.c:179-181 - set_allow_inc_recurse() keys on an explicit
    // --delete-before, so a daemon receiver must keep it apart from the plain
    // --delete / --delete-during it used to fold it into.
    /// options.c:703-705 last-wins tri-state; clientserver.c:1242-1243
    /// turns a client's --fake-super into --super on the daemon.
    #[test]
    fn apply_long_form_args_records_super_mode() {
        let cases: [(&[&str], Option<bool>); 5] = [
            (&[], None),
            (&["--super"], Some(true)),
            (&["--fake-super"], Some(true)),
            (&["--super", "--no-super"], Some(false)),
            (&["--no-super", "--fake-super"], Some(true)),
        ];
        for (args, expected) in cases {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let mut cfg = ServerConfig::default();
            assert!(apply_long_form_args(&args, &mut cfg).is_none());
            assert_eq!(cfg.super_mode, expected, "{args:?}");
            assert!(!cfg.fake_super, "{args:?}");
        }
    }

    #[test]
    fn apply_long_form_args_keeps_delete_before_distinct() {
        let mut before = ServerConfig::default();
        assert!(apply_long_form_args(&["--delete-before".to_owned()], &mut before).is_none());
        assert!(before.flags.delete && before.deletion.delete_before);

        for arg in ["--delete", "--delete-during"] {
            let mut cfg = ServerConfig::default();
            assert!(apply_long_form_args(&[arg.to_owned()], &mut cfg).is_none());
            assert!(cfg.flags.delete, "{arg}");
            assert!(!cfg.deletion.delete_before, "{arg} is not a before-delete");
        }
    }

    #[test]
    fn apply_long_form_args_maps_log_format_itemize_levels() {
        let single = vec!["--log-format=%i".to_owned()];
        let mut cfg = ServerConfig::default();
        assert!(apply_long_form_args(&single, &mut cfg).is_none());
        assert!(cfg.flags.info_flags.itemize, "%i enables itemize");
        assert!(
            !cfg.flags.info_flags.itemize_unchanged,
            "%i alone must not itemize unchanged entries",
        );

        let double = vec!["--log-format=%i%I".to_owned()];
        let mut cfg2 = ServerConfig::default();
        assert!(apply_long_form_args(&double, &mut cfg2).is_none());
        assert!(cfg2.flags.info_flags.itemize, "%i%I enables itemize");
        assert!(
            cfg2.flags.info_flags.itemize_unchanged,
            "%I raises the itemize level to -ii (unchanged rows)",
        );
    }

    // Regression: the phase-1 wire that oc-rsync 0.6.4 and earlier send for
    // a secluded-args daemon push is `[--server, --sender, --secluded-args]`
    // (no standalone `.` or bare `-s`), and phase 2 carries the real
    // compact flag string plus `--groupmap=*:GID`. The previous client
    // emitted a stray `.` in phase 1 which made `apply_long_form_args`'
    // first-`.` dot_position lookup short-circuit the option region, so
    // `--groupmap` was silently dropped before reaching
    // `GroupMapping::parse`. The previous client also emitted a bare `-s`
    // in phase 1 which shadowed phase 2's real compact flag string in
    // `build_server_config`'s first-short-form-arg picker, breaking
    // compression / recursion negotiation. The merged arg list emitted
    // by the fixed client must round-trip `--groupmap=*:GID` intact AND
    // expose phase 2's real compact flag string as the first short-form
    // arg so the daemon's option region parser sees both correctly.
    //
    // upstream: clientserver.c:477-489 phase 1 wire layout
    // upstream: clientserver.c:383-386 `.` and module path land in phase 2
    // upstream: options.c:3475 NULL marker between phase 1 and phase 2
    // upstream: options.c:870 `--secluded-args` long-form alias of `-s`
    //
    // Windows lacks POSIX user/group concepts so the metadata crate ships a
    // `GroupMapping::parse` stub that always returns `Err` (see
    // `metadata/src/mapping_win.rs`). The assertion that `config.group_mapping`
    // is populated therefore only applies on Unix targets.
    #[cfg(unix)]
    #[test]
    fn merge_secluded_args_oc_rsync_client_wire_preserves_groupmap_wildcard() {
        // Phase 1 as oc-rsync 0.6.4 and earlier send it for a daemon-push
        // (client is sender, daemon is receiver). Current clients send the
        // upstream split (`merge_secluded_args_prepends_phase1_and_skips_rsync_arg0`).
        let phase1 = vec![
            "--server".to_owned(),
            "--sender".to_owned(),
            "--secluded-args".to_owned(),
        ];
        // Phase 2 as those clients send it: leading
        // synthetic "rsync" arg0, then `--server`, `--sender`, the real
        // compact flag string, the long-form options including the
        // wildcard `--groupmap`, the `.` separator, and the positional
        // module path. The leading `--server` / `--sender` are duplicated
        // because oc-rsync builds the full arg list once and ships it in
        // phase 2 (vs upstream which splits server_options() output at
        // the NULL marker). The duplication is harmless: `apply_long_form_args`
        // ignores `--server` / `--sender` (role determination uses a
        // separate scan).
        let phase2 = vec![
            "rsync".to_owned(),
            "--server".to_owned(),
            "--sender".to_owned(),
            "-logDtprIze.LsfxCIvu".to_owned(),
            "--log-format=%i".to_owned(),
            "--groupmap=*:4242".to_owned(),
            ".".to_owned(),
            "upload/".to_owned(),
        ];
        let merged = merge_secluded_args(phase1, phase2);

        // `apply_long_form_args` finds the first standalone `.` at the
        // expected position (after `--groupmap`), so the wildcard option
        // is parsed instead of being treated as a positional file arg.
        let mut config = ServerConfig::default();
        let unknown = apply_long_form_args(&merged, &mut config);
        assert!(
            unknown.is_none(),
            "no client-only batch flag should reach the daemon",
        );
        let mapping = config
            .group_mapping
            .expect("groupmap=*:4242 must reach GroupMapping::parse intact");
        assert_eq!(mapping.spec(), "*:4242");

        // The real compact flag string is the first short-form arg in the
        // merged list (the daemon's `build_server_config` picks the first
        // arg matching `starts_with('-') && !starts_with("--")`). A bare
        // `-s` in phase 1 would have shadowed it; `--secluded-args` is
        // long-form and so does not.
        let first_short = merged
            .iter()
            .find(|a| a.starts_with('-') && !a.starts_with("--"))
            .expect("merged args must include a short-form compact flag string");
        assert_eq!(first_short, "-logDtprIze.LsfxCIvu");
    }

    #[test]
    fn pid_file_error_creates_daemon_error_with_correct_code() {
        let path = std::path::Path::new("/var/run/rsyncd.pid");
        let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "test error");
        let err = pid_file_error(path, io_err);
        assert_eq!(err.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
    }

    #[test]
    fn pid_file_error_message_contains_path() {
        let path = std::path::Path::new("/var/run/rsyncd.pid");
        let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied");
        let err = pid_file_error(path, io_err);
        let message = format!("{:?}", err.message());
        assert!(message.contains("/var/run/rsyncd.pid"));
    }

    #[test]
    fn lock_file_error_creates_daemon_error_with_correct_code() {
        let path = std::path::Path::new("/var/lock/rsyncd.lock");
        let io_err = std::io::Error::new(std::io::ErrorKind::AlreadyExists, "locked");
        let err = lock_file_error(path, io_err);
        assert_eq!(err.exit_code(), FEATURE_UNAVAILABLE_EXIT_CODE);
    }

    #[test]
    fn lock_file_error_message_contains_path() {
        let path = std::path::Path::new("/var/lock/rsyncd.lock");
        let io_err = std::io::Error::new(std::io::ErrorKind::AlreadyExists, "file locked");
        let err = lock_file_error(path, io_err);
        let message = format!("{:?}", err.message());
        assert!(message.contains("/var/lock/rsyncd.lock"));
    }

    /// A resolved name is rendered verbatim, whatever the lookup setting.
    #[test]
    fn peer_host_display_returns_the_resolved_name() {
        assert_eq!(peer_host_display(Some("example.com"), true), "example.com");
        assert_eq!(peer_host_display(Some("example.com"), false), "example.com");
    }

    /// A lookup that was ATTEMPTED and produced nothing renders `UNKNOWN`.
    ///
    /// upstream: clientname.c:114 `strlcpy(name_buf, default_name, ...)`.
    #[test]
    fn peer_host_display_reports_unknown_when_the_lookup_failed() {
        assert_eq!(peer_host_display(None, true), "UNKNOWN");
    }

    /// A lookup that was never attempted renders `UNDETERMINED`, a DIFFERENT
    /// string. Collapsing the two is the divergence this replaces: oc printed
    /// one lowercase `unknown` for both, and the bare IP in the access lines.
    ///
    /// upstream: clientserver.c:126 + :1622.
    #[test]
    fn peer_host_display_reports_undetermined_when_no_lookup_ran() {
        assert_eq!(peer_host_display(None, false), "UNDETERMINED");
        assert_ne!(
            peer_host_display(None, false),
            peer_host_display(None, true)
        );
    }

    /// The sentinels must never be an address: the daemon log renders
    /// `<host> (<addr>)` and upstream keeps those two fields distinct even when
    /// the host is unknown. oc previously printed `10.0.0.1 (10.0.0.1)`.
    #[test]
    fn peer_host_display_never_substitutes_the_peer_address() {
        for reverse_lookup in [true, false] {
            let rendered = peer_host_display(None, reverse_lookup);
            assert!(rendered.parse::<std::net::IpAddr>().is_err(), "{rendered}");
        }
    }

    #[test]
    fn determine_server_role_sender_when_sender_flag_present() {
        let args = vec![
            "--server".to_owned(),
            "--sender".to_owned(),
            "-r".to_owned(),
        ];
        assert!(matches!(
            determine_server_role(&args),
            ServerRole::Generator
        ));
    }

    #[test]
    fn determine_server_role_receiver_when_sender_flag_absent() {
        let args = vec!["--server".to_owned(), "-r".to_owned()];
        assert!(matches!(determine_server_role(&args), ServerRole::Receiver));
    }

    #[test]
    fn determine_server_role_receiver_when_empty() {
        let args: Vec<String> = vec![];
        assert!(matches!(determine_server_role(&args), ServerRole::Receiver));
    }

    // upstream: clientserver.c:1412-1439 governs the format_daemon_module_listing
    // wire layout exercised below.

    #[test]
    fn module_listing_format_short_name_padded_to_15() {
        // upstream: %-15s pads short names with trailing spaces
        let line = format_daemon_module_listing("docs", "Documentation");
        assert_eq!(line, "docs           \tDocumentation\n");
    }

    #[test]
    fn module_listing_format_exact_15_char_name() {
        // A name exactly 15 characters wide should have no extra padding
        let line = format_daemon_module_listing("exactly15chars_", "comment");
        assert_eq!(line, "exactly15chars_\tcomment\n");
    }

    #[test]
    fn module_listing_format_name_longer_than_15() {
        // upstream: %-15s does not truncate - names wider than 15 chars extend the field
        let line = format_daemon_module_listing("very_long_module_name", "A long name module");
        assert_eq!(line, "very_long_module_name\tA long name module\n");
    }

    #[test]
    fn module_listing_format_empty_comment() {
        // upstream: lp_comment(i) returns "" for modules without a comment directive
        let line = format_daemon_module_listing("backup", "");
        assert_eq!(line, "backup         \t\n");
    }

    #[test]
    fn module_listing_format_single_char_name() {
        let line = format_daemon_module_listing("x", "tiny");
        assert_eq!(line, "x              \ttiny\n");
    }

    #[test]
    fn module_listing_format_empty_name() {
        // Edge case: empty module name still gets padded to 15 spaces
        let line = format_daemon_module_listing("", "orphan");
        assert_eq!(line, "               \torphan\n");
    }

    #[test]
    fn module_listing_format_tab_separator_present() {
        // The separator between name field and comment must be exactly one tab
        let line = format_daemon_module_listing("test", "hello");
        let parts: Vec<&str> = line.trim_end_matches('\n').splitn(2, '\t').collect();
        assert_eq!(
            parts.len(),
            2,
            "line must contain exactly one tab separator"
        );
        assert_eq!(parts[0], "test           ");
        assert_eq!(parts[1], "hello");
    }

    #[test]
    fn module_listing_format_terminates_with_newline() {
        let line = format_daemon_module_listing("mod", "comment");
        assert!(line.ends_with('\n'), "line must end with newline");
        assert!(!line.ends_with("\n\n"), "line must not have double newline");
    }

    #[cfg(unix)]
    #[test]
    fn check_permissions_accepts_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:pass\n").expect("write");
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o600)).expect("chmod");

        assert!(check_secrets_file_permissions(&secrets).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn check_permissions_rejects_other_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:pass\n").expect("write");
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o604)).expect("chmod");

        let err = check_secrets_file_permissions(&secrets).expect_err("should reject");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("must not be other-accessible"));
    }

    #[cfg(unix)]
    #[test]
    fn check_permissions_rejects_other_writable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:pass\n").expect("write");
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o602)).expect("chmod");

        let err = check_secrets_file_permissions(&secrets).expect_err("should reject");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn check_permissions_allows_group_readable_without_other() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:pass\n").expect("write");
        // upstream: authenticate.c only checks `(mode & 06)` - group bits are allowed
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o640)).expect("chmod");

        assert!(check_secrets_file_permissions(&secrets).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn verify_secret_rejects_other_accessible_when_strict_modes_enabled() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:password123\n").expect("write");
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o644)).expect("chmod");

        let module = ModuleDefinition {
            secrets_file: Some(secrets),
            strict_modes: true,
            ..Default::default()
        };

        // upstream: authenticate.c:229-244 check_secret() - a strict-modes
        // violation is an auth denial, not a fatal error, so the daemon emits
        // `@ERROR: auth failed on module X` rather than dropping the socket.
        let result = verify_secret_response(
            &module,
            "alice",
            None,
            "challenge",
            "response",
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(result, Err(SecretRefusal::IgnoringSecretsFile));
    }

    #[cfg(unix)]
    #[test]
    fn verify_secret_accepts_other_accessible_when_strict_modes_disabled() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:password123\n").expect("write");
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o644)).expect("chmod");

        let module = ModuleDefinition {
            secrets_file: Some(secrets),
            strict_modes: false,
            ..Default::default()
        };

        // With strict_modes disabled, the file is read even though it's world-readable.
        // Authentication fails on the wrong response, not on permissions.
        let result = verify_secret_response(
            &module,
            "alice",
            None,
            "challenge",
            "response",
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(result, Err(SecretRefusal::PasswordMismatch));
    }

    #[cfg(unix)]
    #[test]
    fn verify_secret_succeeds_with_strict_modes_and_correct_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:password123\n").expect("write");
        fs::set_permissions(&secrets, PermissionsExt::from_mode(0o600)).expect("chmod");

        let module = ModuleDefinition {
            secrets_file: Some(secrets),
            strict_modes: true,
            ..Default::default()
        };

        // Permissions are fine, so the file is read. Auth fails on the wrong
        // response, not on permissions.
        let result = verify_secret_response(
            &module,
            "alice",
            None,
            "challenge",
            "response",
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(result, Err(SecretRefusal::PasswordMismatch));
    }

    /// Computes the client digest a member of the authorizing group (or the
    /// user) would send for `secret`, so the shared-secret tests below assert
    /// real authentication rather than a hard-coded string.
    fn client_digest(secret: &str, challenge: &str) -> String {
        core::auth::compute_daemon_auth_response(
            secret.as_bytes(),
            challenge,
            core::auth::DaemonAuthDigest::Md5,
        )
    }

    /// SECURITY: a module whose own `secrets file` is empty refuses the right
    /// password with "no secrets file" even though the global section names a
    /// readable secrets file that holds it. Reading the global file here would
    /// let in a client that rsync 3.5.2 turns away.
    ///
    /// upstream: loadparm.c:351 `FN_LOCAL_STRING` returns the module's `""`;
    /// authenticate.c:216-217 `if (!fname || !*fname) return "no secrets file";`.
    #[test]
    fn empty_module_secrets_file_refuses_the_password_the_global_file_holds() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:password123\n").expect("write secrets");
        let data = dir.path().join("data");
        fs::create_dir(&data).expect("create data dir");
        let config = dir.path().join("rsyncd.conf");
        fs::write(
            &config,
            format!(
                "use chroot = no\nstrict modes = no\nsecrets file = {}\n\
                 [empty]\npath = {data}\nauth users = alice\nsecrets file =\n\
                 [inherits]\npath = {data}\nauth users = alice\n",
                secrets.display(),
                data = data.display(),
            ),
        )
        .expect("write config");
        let parsed = parse_config_modules(&config).expect("parse config");
        let module = |name: &str| {
            parsed
                .modules
                .iter()
                .find(|module| module.name == name)
                .expect("module present")
        };
        let challenge = "challenge";
        let response = client_digest("password123", challenge);
        let check = |name: &str| {
            verify_secret_response(
                module(name),
                "alice",
                None,
                challenge,
                &response,
                DaemonAuthDigest::Md5,
                None,
            )
        };
        assert_eq!(check("empty"), Err(SecretRefusal::NoSecretsFile));
        assert_eq!(check("inherits"), Ok(()));
    }
    /// A shared `@group:secret` line authenticates a member authorized through
    /// that same group token. Upstream matches such a line against the group
    /// name that `auth users` resolved, so the shared entry is the credential
    /// for every member - without this, a `auth users = @grp` + `@grp:pass`
    /// config would authorize the user then wrongly deny at the secret lookup.
    ///
    /// upstream: authenticate.c:260-267 - an `@`-prefixed secrets key is matched
    /// against the authorizing group rather than the username.
    #[test]
    fn verify_secret_matches_group_line_for_group_member() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "@devs:groupsecret\n").expect("write");

        let module = ModuleDefinition {
            secrets_file: Some(secrets),
            strict_modes: false,
            ..Default::default()
        };

        let challenge = "challenge";
        let response = client_digest("groupsecret", challenge);

        // Authorized via the `@devs` token: the group line is the credential.
        let granted = verify_secret_response(
            &module,
            "alice",
            Some("devs"),
            challenge,
            &response,
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(
            granted,
            Ok(()),
            "group member must authenticate via @devs shared secret"
        );

        // upstream: authenticate.c:502 - a plain-username authorization passes a
        // NULL group, so `@group:` lines are never consulted. Denied here.
        let denied = verify_secret_response(
            &module,
            "alice",
            None,
            challenge,
            &response,
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(
            denied,
            Err(SecretRefusal::SecretNotFound),
            "a @group secret must not match when the user was not authorized via that group"
        );
    }

    /// Duplicate username entries: the first key-matching line decides the
    /// outcome. An earlier wrong-password line retires the username, so a later
    /// correct-password line for the same user cannot flip the denial. This
    /// mirrors upstream setting the name pointer to NULL on mismatch.
    ///
    /// upstream: authenticate.c:275-276 - on password mismatch `err =
    /// "password mismatch"; *ptr = NULL;` ends the search for that name.
    #[test]
    fn verify_secret_first_username_match_wins() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(&secrets, "alice:wrongpass\nalice:rightpass\n").expect("write");

        let module = ModuleDefinition {
            secrets_file: Some(secrets),
            strict_modes: false,
            ..Default::default()
        };

        let challenge = "challenge";
        let response = client_digest("rightpass", challenge);

        // The first `alice:` line mismatches, retiring the username; the later
        // `alice:rightpass` duplicate must NOT authenticate.
        let denied = verify_secret_response(
            &module,
            "alice",
            None,
            challenge,
            &response,
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(
            denied,
            Err(SecretRefusal::PasswordMismatch),
            "an earlier wrong-password line must retire the username and deny"
        );

        // Control: when the first line is the correct one, auth succeeds.
        let secrets_ok = dir.path().join("secrets_ok");
        fs::write(&secrets_ok, "alice:rightpass\nalice:wrongpass\n").expect("write");
        let module_ok = ModuleDefinition {
            secrets_file: Some(secrets_ok),
            strict_modes: false,
            ..Default::default()
        };
        let granted = verify_secret_response(
            &module_ok,
            "alice",
            None,
            challenge,
            &response,
            DaemonAuthDigest::Md5,
            None,
        );
        assert_eq!(granted, Ok(()), "a correct first line must authenticate");
    }

    /// The refusals `check_secret()` reaches before and without a key-matching
    /// line each keep their own reason: an operator reads the log to tell a
    /// missing or rejected secrets file from an unknown user.
    ///
    /// upstream: authenticate.c:217-225, :246-250, :253.
    #[test]
    fn verify_secret_names_each_check_secret_refusal() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secrets = dir.path().join("secrets");
        fs::write(
            &secrets,
            "alice:password123
#bob:password123
",
        )
        .expect("write");
        let module = |secrets_file| ModuleDefinition {
            secrets_file,
            strict_modes: false,
            ..Default::default()
        };
        let check = |module: &ModuleDefinition, user| {
            verify_secret_response(module, user, None, "c", "r", DaemonAuthDigest::Md5, None)
        };

        assert_eq!(
            check(&module(None), "alice"),
            Err(SecretRefusal::NoSecretsFile)
        );
        assert_eq!(
            check(&module(Some(dir.path().join("missing"))), "alice"),
            Err(SecretRefusal::NoSecretsFile)
        );
        assert_eq!(
            check(&module(Some(secrets.clone())), "#bob"),
            Err(SecretRefusal::InvalidUsername)
        );
        assert_eq!(
            check(&module(Some(secrets)), "carol"),
            Err(SecretRefusal::SecretNotFound)
        );
    }

    #[test]
    fn read_client_arguments_normal_protocol30() {
        let data = b"--server\0--sender\0-logDtpr\0.\0mod/path\0\0";
        let mut cursor = Cursor::new(&data[..]);
        let mut reader = std::io::BufReader::new(&mut cursor);
        let args =
            read_client_arguments(&mut reader, Some(ProtocolVersion::V32)).expect("should parse");
        assert_eq!(
            args,
            vec!["--server", "--sender", "-logDtpr", ".", "mod/path"]
        );
    }

    #[test]
    fn read_client_arguments_with_secluded_flag() {
        // Phase 1: minimal args with -s
        // Phase 2: full args via secluded-args wire format
        let mut data = Vec::new();
        // Phase 1: --server\0-s\0.\0\0
        data.extend_from_slice(b"--server\0-s\0.\0\0");
        // Phase 2: rsync\0--server\0--sender\0-logDtpr\0.\0mod/path\0\0
        data.extend_from_slice(b"rsync\0--server\0--sender\0-logDtpr\0.\0mod/path\0\0");

        let mut cursor = Cursor::new(&data[..]);
        let mut reader = std::io::BufReader::new(&mut cursor);

        // read_client_arguments only reads phase 1
        let phase1 =
            read_client_arguments(&mut reader, Some(ProtocolVersion::V32)).expect("should parse");
        assert_eq!(phase1, vec!["--server", "-s", "."]);

        // Detect secluded flag
        assert!(has_secluded_args_flag(&phase1));

        // Read phase 2
        let full_args = protocol::secluded_args::recv_secluded_args(&mut reader, None, None, None)
            .expect("should read secluded args");
        assert_eq!(full_args[0], "rsync");
        let effective: Vec<&str> = full_args.iter().skip(1).map(String::as_str).collect();
        assert_eq!(
            effective,
            vec!["--server", "--sender", "-logDtpr", ".", "mod/path"]
        );
    }

    #[test]
    fn read_client_arguments_legacy_protocol29() {
        let data = b"--server\n--sender\n-logDtpr\n.\nmod/path\n\n";
        let mut cursor = Cursor::new(&data[..]);
        let mut reader = std::io::BufReader::new(&mut cursor);
        let args =
            read_client_arguments(&mut reader, Some(ProtocolVersion::V29)).expect("should parse");
        assert_eq!(
            args,
            vec!["--server", "--sender", "-logDtpr", ".", "mod/path"]
        );
    }

    /// upstream: options.c:3584-3585 / generator.c:2963 - a daemon receiver
    /// invoked with `--force` must set the second term of `delete_mode ||
    /// force_delete`, which is what lets a POPULATED directory obstacle be
    /// cleared. This is the SECOND server-arg parser: the stdio `--server` path
    /// never reaches it, so wiring only that one leaves daemon uploads refusing
    /// at 23.
    #[test]
    fn apply_long_form_args_parses_force() {
        let mut without = ServerConfig::default();
        let _ = apply_long_form_args(&["--server".to_owned(), ".".to_owned()], &mut without);
        assert!(!without.flags.force, "default must be false");

        let mut with = ServerConfig::default();
        let _ = apply_long_form_args(
            &["--server".to_owned(), "--force".to_owned(), ".".to_owned()],
            &mut with,
        );
        assert!(with.flags.force, "--force must set the flag");
    }

    #[test]
    fn apply_long_form_args_parses_temp_dir_separate_args() {
        let args = vec![
            "--server".to_owned(),
            "--temp-dir".to_owned(),
            "/tmp/rsync-temp".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(
            config.temp_dir.as_deref(),
            Some(std::path::Path::new("/tmp/rsync-temp"))
        );
    }

    #[test]
    fn apply_long_form_args_parses_temp_dir_equals_format() {
        let args = vec![
            "--server".to_owned(),
            "--temp-dir=/staging/area".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(
            config.temp_dir.as_deref(),
            Some(std::path::Path::new("/staging/area"))
        );
    }

    #[test]
    fn apply_long_form_args_temp_dir_defaults_to_none() {
        let args = vec!["--server".to_owned(), ".".to_owned()];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(config.temp_dir.is_none());
    }

    #[test]
    fn apply_long_form_args_parses_compare_dest_equals_format() {
        let args = vec![
            "--server".to_owned(),
            "--compare-dest=/snapshots/daily".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.reference_directories.len(), 1);
        assert_eq!(
            config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Compare
        );
        assert_eq!(
            config.reference_directories[0].path(),
            std::path::Path::new("/snapshots/daily")
        );
    }

    #[test]
    fn apply_long_form_args_parses_compare_dest_separate_args() {
        let args = vec![
            "--server".to_owned(),
            "--compare-dest".to_owned(),
            "/snapshots/daily".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.reference_directories.len(), 1);
        assert_eq!(
            config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Compare
        );
        assert_eq!(
            config.reference_directories[0].path(),
            std::path::Path::new("/snapshots/daily")
        );
    }

    #[test]
    fn apply_long_form_args_parses_link_dest_equals_format() {
        let args = vec![
            "--server".to_owned(),
            "--link-dest=/prev/backup".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.reference_directories.len(), 1);
        assert_eq!(
            config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Link
        );
        assert_eq!(
            config.reference_directories[0].path(),
            std::path::Path::new("/prev/backup")
        );
    }

    #[test]
    fn apply_long_form_args_parses_link_dest_separate_args() {
        let args = vec![
            "--server".to_owned(),
            "--link-dest".to_owned(),
            "/prev/backup".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.reference_directories.len(), 1);
        assert_eq!(
            config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Link
        );
        assert_eq!(
            config.reference_directories[0].path(),
            std::path::Path::new("/prev/backup")
        );
    }

    #[test]
    fn apply_long_form_args_parses_copy_dest_equals_format() {
        let args = vec![
            "--server".to_owned(),
            "--copy-dest=/cache/warm".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.reference_directories.len(), 1);
        assert_eq!(
            config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Copy
        );
        assert_eq!(
            config.reference_directories[0].path(),
            std::path::Path::new("/cache/warm")
        );
    }

    #[test]
    fn apply_long_form_args_parses_multiple_link_dests() {
        let args = vec![
            "--server".to_owned(),
            "--link-dest=/prev1".to_owned(),
            "--link-dest=/prev2".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.reference_directories.len(), 2);
        assert_eq!(
            config.reference_directories[0].path(),
            std::path::Path::new("/prev1")
        );
        assert_eq!(
            config.reference_directories[1].path(),
            std::path::Path::new("/prev2")
        );
    }

    #[test]
    fn apply_long_form_args_reference_dirs_default_empty() {
        let args = vec!["--server".to_owned(), ".".to_owned()];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(config.reference_directories.is_empty());
    }

    // upstream: options.c:3498-3509 - server_options() sends --log-format=%i
    // when the client uses -i/--itemize-changes. The daemon must parse this
    // to set info_flags.itemize so the receiver emits MSG_INFO itemize frames.

    #[test]
    fn apply_long_form_args_parses_log_format_with_itemize() {
        let args = vec![
            "--server".to_owned(),
            "--log-format=%i".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(config.flags.info_flags.itemize);
        assert!(config.flags.info_flags.out_format_forwards_i);
    }

    #[test]
    fn apply_long_form_args_parses_log_format_with_itemize_and_upper_i() {
        let args = vec![
            "--server".to_owned(),
            "--log-format=%i%I".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(config.flags.info_flags.itemize);
    }

    #[test]
    fn apply_long_form_args_parses_out_format_with_itemize() {
        let args = vec![
            "--server".to_owned(),
            "--out-format=%i".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(config.flags.info_flags.itemize);
    }

    #[test]
    fn apply_long_form_args_log_format_without_itemize() {
        let args = vec![
            "--server".to_owned(),
            "--log-format=%o".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(!config.flags.info_flags.itemize);
        assert!(!config.flags.info_flags.out_format_forwards_i);
    }

    #[test]
    fn apply_long_form_args_log_format_x_no_itemize() {
        let args = vec![
            "--server".to_owned(),
            "--log-format=X".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(!config.flags.info_flags.itemize);
    }

    #[test]
    fn apply_long_form_args_parses_delay_updates() {
        let args = vec![
            "--server".to_owned(),
            "--delay-updates".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(config.write.delay_updates);
    }

    #[test]
    fn apply_long_form_args_delay_updates_defaults_to_false() {
        let args = vec!["--server".to_owned(), ".".to_owned()];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert!(!config.write.delay_updates);
    }

    // Zero-copy is a local decision on each node: the daemon's policy comes
    // from its own startup flag or OC_RSYNC_ZERO_COPY, so a client-supplied
    // `--zero-copy` / `--no-zero-copy` must not steer the daemon's socket
    // writer. The tokens are ignored like any other unknown long option.
    #[test]
    fn apply_long_form_args_ignores_a_client_zero_copy_flag() {
        for flag in ["--zero-copy", "--no-zero-copy"] {
            let args = vec![
                "--server".to_owned(),
                "--sender".to_owned(),
                flag.to_owned(),
                ".".to_owned(),
            ];
            let mut config = ServerConfig::default();
            assert!(apply_long_form_args(&args, &mut config).is_none(), "{flag}");
            assert_eq!(
                config.write.zero_copy_policy,
                fast_io::ZeroCopyPolicy::Auto,
                "{flag} from the client must not set the daemon policy"
            );
        }
    }

    // The module carries the daemon-wide policy resolved at startup; the
    // session config must take it from there, or a daemon started with
    // `--zero-copy` would still serve every pull on plain sends.
    #[test]
    fn module_zero_copy_policy_reaches_the_session_config() {
        for policy in [
            fast_io::ZeroCopyPolicy::Enabled,
            fast_io::ZeroCopyPolicy::Disabled,
            fast_io::ZeroCopyPolicy::Auto,
        ] {
            let module = ModuleDefinition {
                zero_copy_policy: policy,
                ..Default::default()
            };
            let mut cfg = ServerConfig::default();
            apply_module_transfer_directives(&module, &mut cfg);
            assert_eq!(cfg.write.zero_copy_policy, policy);
        }
    }

    // Byte-identical wire-transcript gate: the SEND_ZC writer substitutes the
    // socket write of the same framed buffer, so the bytes the peer receives
    // must be identical WITH (`Enabled`) and WITHOUT (`Auto`) `--zero-copy`.
    // Drives a payload larger than the SEND_ZC dispatch threshold through
    // `daemon_socket_writer` over a loopback TCP pair under each policy and
    // asserts the received bytes match exactly. On a kernel without SEND_ZC
    // both policies use the plain writer, which is the byte-identical baseline;
    // on a SEND_ZC kernel the `Enabled` bytes must still match `Auto` exactly.
    #[cfg(unix)]
    #[test]
    fn daemon_socket_writer_is_byte_identical_across_policies() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        fn transcript(policy: fast_io::ZeroCopyPolicy, payload: &[u8]) -> Vec<u8> {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let payload_owned = payload.to_vec();

            let sender = std::thread::spawn(move || {
                let write_stream = TcpStream::connect(addr).expect("connect");
                let mut writer = daemon_socket_writer(write_stream, policy);
                writer.write_all(&payload_owned).expect("write payload");
                writer.flush().expect("flush");
                // Drop closes the socket so the reader sees EOF.
            });

            let (mut peer, _) = listener.accept().expect("accept");
            let mut received = Vec::new();
            peer.read_to_end(&mut received).expect("read to end");
            sender.join().expect("sender thread");
            received
        }

        // 256 KiB - above the 16 KiB / 4 KiB SEND_ZC dispatch thresholds and
        // the 64 KiB frame buffer, so the write spans multiple submissions.
        let payload: Vec<u8> = (0..256 * 1024).map(|i| (i % 251) as u8).collect();

        let auto = transcript(fast_io::ZeroCopyPolicy::Auto, &payload);
        let enabled = transcript(fast_io::ZeroCopyPolicy::Enabled, &payload);

        assert_eq!(auto, payload, "default (Auto) transcript must equal input");
        assert_eq!(
            enabled, auto,
            "SEND_ZC (--zero-copy) transcript must be byte-identical to the default path"
        );
    }

    /// Writes 1 MiB through `daemon_socket_writer` under `policy` over TCP
    /// loopback, asserts the peer got the exact bytes, and returns the
    /// SEND_ZC counters before and after.
    #[cfg(unix)]
    fn daemon_writer_loopback(
        policy: fast_io::ZeroCopyPolicy,
    ) -> (fast_io::SendZcStats, fast_io::SendZcStats) {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let payload: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
        let payload_owned = payload.clone();

        let before = fast_io::send_zc_stats();
        let sender = std::thread::spawn(move || {
            let write_stream = TcpStream::connect(addr).expect("connect");
            let mut writer = daemon_socket_writer(write_stream, policy);
            writer.write_all(&payload_owned).expect("write payload");
            writer.flush().expect("flush");
        });
        let (mut peer, _) = listener.accept().expect("accept");
        let mut received = Vec::new();
        peer.read_to_end(&mut received).expect("read to end");
        sender.join().expect("sender thread");
        let after = fast_io::send_zc_stats();

        assert_eq!(received, payload, "transcript must equal the payload");
        (before, after)
    }

    /// Prints whether this host can run SEND_ZC and returns `true` if so.
    #[cfg(unix)]
    fn send_zc_runnable(test: &str) -> bool {
        let io_uring = fast_io::io_uring::is_io_uring_available();
        let opcode = fast_io::io_uring::send_zc_supported();
        eprintln!(
            "[send_zc env] {test}: {}",
            match (io_uring, opcode) {
                (false, _) => "io_uring unavailable - SEND_ZC not exercised",
                (true, false) =>
                    "SEND_ZC opcode unsupported (kernel < 6.0) - SEND_ZC not exercised",
                (true, true) => "ok - SEND_ZC can run",
            }
        );
        io_uring && opcode
    }

    // SEND_ZC is compiled in by default but runtime opt-in: default-on measured
    // +44% wall time on a 2 GiB daemon pull. Under the default daemon policy
    // (`Auto`), the daemon-sender's writer
    // must stay on the plain `TcpStream` path even where the kernel could run
    // SEND_ZC, and leave every counter untouched.
    #[cfg(unix)]
    #[test]
    fn daemon_socket_writer_default_never_dispatches_send_zc() {
        send_zc_runnable("daemon_socket_writer_default_never_dispatches_send_zc");
        let (before, after) = daemon_writer_loopback(fast_io::ZeroCopyPolicy::default());
        assert_eq!(
            after, before,
            "the default daemon writer must not touch SEND_ZC: {before:?} -> {after:?}"
        );
    }

    // A daemon started with `--zero-copy` (or OC_RSYNC_ZERO_COPY=on) puts
    // the daemon-sender's payload through `IORING_OP_SEND_ZC` wherever the
    // kernel can run it. Where it cannot, the bytes still match and no SEND_ZC
    // send is counted. Gated on the (default-on) feature that builds SEND_ZC.
    #[cfg(all(unix, feature = "daemon-zero-copy"))]
    #[test]
    fn daemon_socket_writer_dispatches_send_zc_on_request() {
        let runnable = send_zc_runnable("daemon_socket_writer_dispatches_send_zc_on_request");
        let (before, after) = daemon_writer_loopback(fast_io::ZeroCopyPolicy::Enabled);
        if runnable {
            assert!(
                after.sends > before.sends && after.bytes > before.bytes,
                "--zero-copy did not reach SEND_ZC: {before:?} -> {after:?}"
            );
        } else {
            assert_eq!(
                after.sends, before.sends,
                "SEND_ZC cannot run here, so none may be counted"
            );
        }
    }

    /// Resolves the policy a session would serve with: daemon startup
    /// arguments -> module -> session config, the production chain.
    #[cfg(unix)]
    fn session_zero_copy_policy(daemon_args: &[&str]) -> fast_io::ZeroCopyPolicy {
        use crate::test_env::{ENV_LOCK, EnvGuard};

        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _env = EnvGuard::remove(fast_io::ZERO_COPY_ENV);
        let mut args: Vec<OsString> = daemon_args.iter().map(OsString::from).collect();
        args.push(OsString::from("--module"));
        args.push(OsString::from("data=/srv/data"));
        let options = RuntimeOptions::parse(&args).expect("parse");
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&options.modules()[0], &mut cfg);
        cfg.write.zero_copy_policy
    }

    // End of the chain: a daemon started with `--zero-copy` hands its
    // daemon-sender a writer that dispatches SEND_ZC, counted by
    // `fast_io::send_zc_stats`. Where the kernel cannot run SEND_ZC the
    // policy still resolves to Enabled and no send may be counted.
    #[cfg(all(unix, feature = "daemon-zero-copy"))]
    #[test]
    fn daemon_started_with_zero_copy_dispatches_send_zc() {
        let policy = session_zero_copy_policy(&["--zero-copy"]);
        assert_eq!(policy, fast_io::ZeroCopyPolicy::Enabled);
        let runnable = send_zc_runnable("daemon_started_with_zero_copy_dispatches_send_zc");
        let (before, after) = daemon_writer_loopback(policy);
        if runnable {
            assert!(
                after.sends > before.sends && after.bytes > before.bytes,
                "daemon --zero-copy did not reach SEND_ZC: {before:?} -> {after:?}"
            );
        } else {
            assert_eq!(after.sends, before.sends);
        }
    }

    // A daemon started without the flag (and without OC_RSYNC_ZERO_COPY)
    // must never dispatch SEND_ZC, whatever the kernel supports.
    #[cfg(unix)]
    #[test]
    fn daemon_started_without_zero_copy_never_dispatches_send_zc() {
        let policy = session_zero_copy_policy(&[]);
        assert_eq!(policy, fast_io::ZeroCopyPolicy::Auto);
        send_zc_runnable("daemon_started_without_zero_copy_never_dispatches_send_zc");
        let (before, after) = daemon_writer_loopback(policy);
        assert_eq!(after, before, "default daemon touched SEND_ZC");
    }

    // The daemon arg parser must fail loud on a client-only batch
    // flag instead of silently dropping it. Upstream rsync at
    // `options.c:1833-1838` emits `rsync: <BAD>: <err> (in daemon mode)` and
    // exits `RERR_SYNTAX` via `daemon_error:` (options.c:1853-1855). We
    // mirror that surface: the parser returns the offending arg so the
    // caller can write an `@ERROR` frame and reject the connection.
    #[test]
    fn apply_long_form_args_reports_write_batch_kv_as_unknown() {
        let args = vec![
            "--server".to_owned(),
            "--write-batch=/tmp/bad.batch".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let offender = apply_long_form_args(&args, &mut config);
        assert_eq!(
            offender,
            Some(ClientArgRejection::Unrecognized(
                "--write-batch=/tmp/bad.batch".to_owned()
            ))
        );
    }

    #[test]
    fn apply_long_form_args_reports_read_batch_kv_as_unknown() {
        let args = vec![
            "--server".to_owned(),
            "--read-batch=/tmp/in.batch".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let offender = apply_long_form_args(&args, &mut config);
        assert_eq!(
            offender,
            Some(ClientArgRejection::Unrecognized(
                "--read-batch=/tmp/in.batch".to_owned()
            ))
        );
    }

    // `--only-write-batch` is the one member of the batch family upstream
    // deliberately forwards to the server: `options.c:3586-3587` emits the
    // literal `--only-write-batch=X` inside `server_options()`'s `am_sender`
    // block, and `options.c:864` accepts it into the same popt table the daemon
    // runs. Refusing it here turned away a conforming upstream 3.5.0 client with
    // `@ERROR: --only-write-batch=X: unrecognized option (in daemon mode)` and
    // exit 4, where upstream's own daemon completes the push writing nothing.
    //
    // The daemon must take the mode switch from it, not the value: the `X` is a
    // placeholder (`main.c:2156` gates `open_batch_files()` on `!am_server`),
    // while `clientserver.c:1236` sets `dry_run = 1` and `receiver.c:1081-1087`
    // logs each item without touching the destination.
    #[test]
    fn apply_long_form_args_accepts_only_write_batch_and_forces_dry_run() {
        let args = vec![
            "--server".to_owned(),
            "--only-write-batch=X".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        assert_eq!(config.role, ServerRole::Receiver);
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(
            config.flags.only_write_batch,
            "--only-write-batch=X must select the receiver's only-write-batch loop"
        );
        assert!(
            config.flags.dry_run,
            "upstream clientserver.c:1235 forces dry_run when write_batch < 0"
        );
    }

    // `server_options()` emits the token only inside its `am_sender` block, so a
    // daemon serving a PULL is the sender and never sees it. A generator that
    // switched itself into dry-run would stop streaming the data the client
    // needs to record, so the arm must stay inert for that role.
    #[test]
    fn apply_long_form_args_leaves_a_sender_daemon_untouched_by_only_write_batch() {
        let args = vec![
            "--server".to_owned(),
            "--sender".to_owned(),
            "--only-write-batch=X".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig {
            role: ServerRole::Generator,
            ..ServerConfig::default()
        };
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(!config.flags.only_write_batch);
        assert!(!config.flags.dry_run);
    }

    // upstream: options.c:3568-3571 - `server_options()` forwards
    // `--min-size`/`--max-size` only under `if (am_sender)`, i.e. only to a
    // daemon that is RECEIVING a push, because enforcement lives in the
    // generator (generator.c:2562-2577) on the receiving side. Dropping the
    // value made a push deposit exactly the files the client asked to
    // exclude - measured against real rsync 3.5.1, which lands only the small
    // file where oc landed both.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_max_size() {
        let args = vec![
            "--server".to_owned(),
            "-logDtpr".to_owned(),
            "--max-size=100".to_owned(),
            ".".to_owned(),
            "module/".to_owned(),
        ];
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(config.file_selection.max_file_size, Some(100));
    }

    #[test]
    fn apply_long_form_args_honours_a_forwarded_min_size_with_a_suffix() {
        let args = vec![
            "--server".to_owned(),
            "-logDtpr".to_owned(),
            "--min-size=1K".to_owned(),
            ".".to_owned(),
            "module/".to_owned(),
        ];
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(config.file_selection.min_file_size, Some(1024));
    }

    /// Builds the client argv a daemon sees: the compact flag string, then the
    /// long-form options, then the `.` separator upstream's `server_options()`
    /// emits before the module-relative paths.
    fn daemon_argv(flag_string: &str, long_form: &[&str]) -> Vec<String> {
        let mut args = vec!["--server".to_owned(), flag_string.to_owned()];
        args.extend(long_form.iter().map(|a| (*a).to_owned()));
        args.push(".".to_owned());
        args.push("module/".to_owned());
        args
    }

    // Every case below is an option upstream's `server_options()` emits to a
    // daemon and that oc's own `--server` argv parser already honours, but that
    // the daemon's long-form parser dropped. Dropping is silent
    // (`is_client_only_flag_reaching_daemon` only ever fires for the batch
    // family), so each of these was a live behaviour difference between the two
    // transports rather than a diagnostic.

    // upstream: options.c:3478 - `if (list_only > 1) args[ac++] = "--list-only"`.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_list_only() {
        let args = daemon_argv("-logDtpr", &["--list-only"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(config.flags.list_only);
    }

    // The negations below run against a config whose field is already `true`,
    // because that is the state the compact flag string leaves behind:
    // `ServerConfig::from_flag_string_and_args` parses the letters first and
    // `apply_long_form_args` runs on its result. Starting from the struct
    // default would let a missing arm pass, since the default is already the
    // value being asserted.

    // upstream: options.c:3481-3483 - `-d --delete` on the client emits `--no-r`
    // so the remote may delete without `-r`; options.c:663 clears the same
    // `recurse` global the compact `r` letter set.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_no_r() {
        let args = daemon_argv("-logDtpr", &["--no-r"]);
        let mut config = ServerConfig::default();
        config.flags.recursive = true;
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(!config.flags.recursive);
    }

    // upstream: options.c:3490-3494 - `-D` covers devices only, so a client that
    // preserves devices but not specials sends `--no-specials`.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_no_specials() {
        let args = daemon_argv("-logDtpr", &["--no-specials"]);
        let mut config = ServerConfig::default();
        config.flags.specials = true;
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(!config.flags.specials);
    }

    // upstream: options.c:3495-3496 - `--specials` without `-D` is the other
    // half of the same branch: specials preserved, devices not.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_specials() {
        let args = daemon_argv("-logtpr", &["--specials"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(config.flags.specials);
    }

    // upstream: options.c:3512-3515 - the two spellings set the same global to 1
    // and 0. Feeding both in order proves the negation arm exists and wins,
    // which asserting the default alone could not.
    #[test]
    fn apply_long_form_args_honours_both_msgs2stderr_spellings() {
        let mut config = ServerConfig::default();
        let args = daemon_argv("-logDtpr", &["--msgs2stderr"]);
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(config.flags.msgs_to_stderr);

        let args = daemon_argv("-logDtpr", &["--msgs2stderr", "--no-msgs2stderr"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(!config.flags.msgs_to_stderr);
    }

    // upstream: options.c:3629-3630 - `else if (keep_partial && am_sender)`
    // sends the bare `--partial` to a daemon receiver.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_partial() {
        let args = daemon_argv("-logDtpr", &["--partial"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(config.flags.partial);
    }

    // upstream: options.c:3706-3708 - an `--inplace --sparse` sender emits
    // `--no-W` so the receiver still asks for a delta; options.c:801 clears the
    // same `whole_file` global the compact `W` letter set.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_no_whole_file() {
        let args = daemon_argv("-logDtprW", &["--inplace", "--no-W"]);
        let mut config = ServerConfig::default();
        config.flags.whole_file = true;
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(!config.flags.whole_file);
    }

    // upstream: options.c:3721-3722 - a `--files-from` transfer with relative
    // paths off sends `--no-relative`; options.c:740-741 spell it both ways.
    #[test]
    fn apply_long_form_args_honours_both_no_relative_spellings() {
        for spelling in ["--no-relative", "--no-R"] {
            let args = daemon_argv("-logDtprR", &[spelling]);
            let mut config = ServerConfig::default();
            config.flags.relative = true;
            assert!(apply_long_form_args(&args, &mut config).is_none());
            assert!(!config.flags.relative, "{spelling} must clear relative");
        }
    }

    // upstream: options.c:3731-3734 - the daemon SENDER unlinks each source file
    // once the receiver acknowledges it. Dropping this left every source in
    // place on a daemon pull that asked for them to be moved.
    #[test]
    fn apply_long_form_args_honours_both_remove_source_files_spellings() {
        for spelling in ["--remove-source-files", "--remove-sent-files"] {
            let args = daemon_argv("-logDtpr", &[spelling]);
            let mut config = ServerConfig::default();
            assert!(apply_long_form_args(&args, &mut config).is_none());
            assert!(
                config.flags.remove_source_files,
                "{spelling} must request source removal"
            );
        }
    }

    // upstream: options.c:3739-3740 - forwarded to a daemon receiver so it
    // fallocate()s each destination file before writing.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_preallocate() {
        let args = daemon_argv("-logDtpr", &["--preallocate"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(config.flags.preallocate);
    }

    // upstream: options.c:3742-3743 - forwarded so the daemon sender opens
    // source files O_NOATIME.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_open_noatime() {
        let args = daemon_argv("-logDtpr", &["--open-noatime"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert!(config.write.open_noatime);
    }

    // upstream: compat.c:550 - the checksum vstring is sent only when
    // `!checksum_choice`. A daemon that dropped the option kept sending a list
    // its peer had already decided not to read, which desyncs the exchange;
    // this is the wire-affecting member of the set, not a preference.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_checksum_choice() {
        let args = daemon_argv("-logDtpr", &["--checksum-choice=xxh3"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(
            config.checksum_choice,
            Some(::protocol::ChecksumAlgorithm::XXH3)
        );
    }

    // upstream: checksum.c:214-220 - a comma splits the spec into the transfer
    // sum and the whole-file sum; only the transfer half reaches the wire
    // negotiation, so taking the whole string would reject a legal spec.
    #[test]
    fn apply_long_form_args_takes_the_transfer_half_of_a_checksum_choice_pair() {
        let args = daemon_argv("-logDtpr", &["--checksum-choice=xxh3,md5"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(
            config.checksum_choice,
            Some(::protocol::ChecksumAlgorithm::XXH3)
        );
    }

    // upstream: checksum.c:145-158 parse_csum_name() - `auto` is a legal name
    // that resolves to md5, not an error. oc's client resolves `auto,<file>` to
    // MD5 before forwarding it, so the daemon must land on the same algorithm
    // or the two ends disagree about a checksum neither of them negotiated.
    #[test]
    fn apply_long_form_args_resolves_an_auto_checksum_choice_to_md5() {
        let args = daemon_argv("-logDtpr", &["--checksum-choice=auto,md5"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(
            config.checksum_choice,
            Some(::protocol::ChecksumAlgorithm::MD5)
        );
    }

    // upstream: checksum.c:174 - an unknown name is `RERR_UNSUPPORTED`, not a
    // silent fallback. Falling back would pick an algorithm the peer is not
    // using, which corrupts the comparison rather than failing it.
    #[test]
    fn apply_long_form_args_rejects_an_unknown_checksum_choice() {
        let args = daemon_argv("-logDtpr", &["--checksum-choice=nope"]);
        let mut config = ServerConfig::default();
        assert_eq!(
            apply_long_form_args(&args, &mut config),
            Some(ClientArgRejection::InvalidValue(
                "unknown checksum name: nope".to_owned()
            ))
        );
    }

    // upstream: options.c:3616-3619 + compat.c:848-850 - the SERVER picks the
    // seed and writes it on the wire, so a daemon that drops the client's value
    // makes `--checksum-seed` a no-op over a daemon while it works over ssh.
    #[test]
    fn apply_long_form_args_honours_a_forwarded_checksum_seed() {
        let args = daemon_argv("-logDtpr", &["--checksum-seed=12345"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(config.checksum_seed, Some(12345));
    }

    // upstream: options.c:913 is POPT_ARG_INT and options.c:3617 prints `%d`, so
    // the value can be negative. `write_seed` puts it back on the wire as the
    // same 32 bits, so a u32-only parse would drop exactly the values upstream
    // can emit.
    #[test]
    fn apply_long_form_args_accepts_a_negative_checksum_seed() {
        let args = daemon_argv("-logDtpr", &["--checksum-seed=-5"]);
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(config.checksum_seed, Some(-5));
    }

    // upstream: rsync 3.5.3 options.c parse_size_arg() - a size needs a digit.
    // Taken as 0, an empty `--max-size` left out every non-empty file.
    #[test]
    fn apply_long_form_args_refuses_an_empty_max_size() {
        let args = vec!["--server".to_owned(), "--max-size=".to_owned()];
        let mut config = ServerConfig::default();
        assert_eq!(
            apply_long_form_args(&args, &mut config),
            Some(ClientArgRejection::InvalidValue(
                "--max-size= is invalid".to_owned()
            ))
        );
        assert_eq!(config.file_selection.max_file_size, None);
    }

    // upstream: options.c:2089-2098 - a `parse_size_arg` failure aborts option
    // parsing, and options.c:1364 renders `--%s=%s is %s`. Silently ignoring
    // the value would re-open the drop this arm exists to close, so the
    // rejection carries the value's own message rather than the
    // unknown-option one.
    #[test]
    fn apply_long_form_args_rejects_an_unparseable_max_size() {
        let args = vec!["--server".to_owned(), "--max-size=12Q".to_owned()];
        let mut config = ServerConfig::default();
        assert_eq!(
            apply_long_form_args(&args, &mut config),
            Some(ClientArgRejection::InvalidValue(
                "--max-size=12Q is invalid".to_owned()
            ))
        );
        assert_eq!(config.file_selection.max_file_size, None);
    }

    // Boundary MEASURED against real rsync 3.5.1, not derived from the C by
    // reading: upstream's range check compares the strtod `double` with a
    // strict `dsize >= size_max` (options.c:1339-1340), and
    // `(double)(SIZE_MAX / 2)` rounds to 2^63 - so `i64::MAX` itself is
    // already "too large" and the largest accepted value is 2^63 - 1024.
    // An integer comparison would accept that whole band.
    #[test]
    fn apply_long_form_args_rejects_a_min_size_above_upstreams_ceiling() {
        for value in ["9223372036854775807", "9223372036854775806", "8192P"] {
            let args = vec!["--server".to_owned(), format!("--min-size={value}")];
            let mut config = ServerConfig::default();
            assert_eq!(
                apply_long_form_args(&args, &mut config),
                Some(ClientArgRejection::InvalidValue(format!(
                    "--min-size={value} is too large"
                ))),
                "{value} must be refused exactly as upstream refuses it"
            );
            assert_eq!(config.file_selection.min_file_size, None, "{value}");
        }
    }

    // Non-vacuity companion: the greatest value upstream ACCEPTS must still be
    // accepted, so the ceiling cannot pass by rejecting everything large.
    #[test]
    fn apply_long_form_args_accepts_the_largest_value_upstream_allows() {
        for (value, bytes) in [
            ("9223372036854774784", 9_223_372_036_854_774_784u64),
            ("8191P", 8191 * 1024 * 1024 * 1024 * 1024 * 1024),
        ] {
            let args = vec!["--server".to_owned(), format!("--min-size={value}")];
            let mut config = ServerConfig::default();
            assert!(
                apply_long_form_args(&args, &mut config).is_none(),
                "{value} must be accepted exactly as upstream accepts it"
            );
            assert_eq!(config.file_selection.min_file_size, Some(bytes), "{value}");
        }
    }

    // A positional operand that happens to look like the option must not be
    // decoded: everything after the standalone `.` is a path, and upstream
    // consumes it through `glob_expand_module()` instead.
    #[test]
    fn apply_long_form_args_ignores_a_max_size_shaped_operand() {
        let args = vec![
            "--server".to_owned(),
            ".".to_owned(),
            "--max-size=12Q".to_owned(),
        ];
        let mut config = ServerConfig::default();
        assert!(apply_long_form_args(&args, &mut config).is_none());
        assert_eq!(config.file_selection.max_file_size, None);
    }

    // Recognised client args do NOT produce the unknown-arg signal. This
    // guards against regressions that would mis-classify everyday daemon
    // argv such as `--delete`, `--temp-dir=`, and reference-directory
    // values as unknown.
    #[test]
    fn apply_long_form_args_recognised_args_do_not_report_unknown() {
        let args = vec![
            "--server".to_owned(),
            "--sender".to_owned(),
            "-logDtprz".to_owned(),
            "--delete-before".to_owned(),
            "--max-delete=10".to_owned(),
            "--temp-dir=/staging".to_owned(),
            "--link-dest=/prev".to_owned(),
            ".".to_owned(),
            "module/sub".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let offender = apply_long_form_args(&args, &mut config);
        assert!(
            offender.is_none(),
            "no unknown should be reported: {offender:?}"
        );
    }

    // WHY: a client's `--max-delete=0` reaches a daemon as `--max-delete=-1`
    // (options.c:3562-3567) and any negative value means "no deletions"
    // (options.c:2759-2762). Dropping it lets a push delete without a limit.
    #[test]
    fn apply_long_form_args_reads_a_negative_max_delete_as_no_deletions() {
        for (value, limit) in [("-1", 0), ("-7", 0), ("0", 0), ("3", 3)] {
            let args = vec![
                "--server".to_owned(),
                format!("--max-delete={value}"),
                ".".to_owned(),
                "module".to_owned(),
            ];
            let mut config = ServerConfig::default();
            assert!(apply_long_form_args(&args, &mut config).is_none());
            assert_eq!(config.deletion.max_delete, Some(limit), "{value}");
        }
    }

    // Positional path arguments past the `.` separator must not be
    // mis-classified as unknown options - they are dispatched through
    // upstream's `glob_expand_module()` (util1.c:940), not popt.
    #[test]
    fn apply_long_form_args_positional_paths_are_not_classified() {
        let args = vec![
            "--server".to_owned(),
            "-logDtpr".to_owned(),
            ".".to_owned(),
            "module/--write-batch=foo.bin".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let offender = apply_long_form_args(&args, &mut config);
        assert!(
            offender.is_none(),
            "positional paths must not flag: {offender:?}"
        );
    }

    // WHY: upstream token.c:213-219 treats a bare `*` in the dont-compress match
    // list as the whole-stream store signal (not a per-file suffix). A normal
    // suffix list must not be mistaken for it, or ordinary transfers would lose
    // compression.
    #[test]
    fn dont_compress_bare_star_is_match_all() {
        assert!(dont_compress_is_match_all("*"));
        assert!(dont_compress_is_match_all("*.gz *"));
        assert!(!dont_compress_is_match_all("*.gz *.zip"));
        assert!(!dont_compress_is_match_all("gz"));
        assert!(!dont_compress_is_match_all(""));
    }

    #[test]
    fn reopen_module_log_sink_targets_each_modules_log_file() {
        // upstream: log.c:285-320 `log_init(1)` at clientserver.c:996 - selecting
        // a module reopens the daemon log to that module's `log file`, so two
        // modules with distinct `log file` directives write their diagnostics to
        // distinct files rather than sharing one sink.
        let dir = tempfile::tempdir().expect("temp dir");
        let path_a = dir.path().join("a.log");
        let path_b = dir.path().join("b.log");

        let module_a = ModuleDefinition {
            log_file: Some(path_a.clone()),
            ..Default::default()
        };
        let module_b = ModuleDefinition {
            log_file: Some(path_b.clone()),
            ..Default::default()
        };

        let sink_a = reopen_module_log_sink(&module_a, None).expect("module a sink");
        let sink_b = reopen_module_log_sink(&module_b, None).expect("module b sink");
        log_message(&sink_a, &rsync_info!("entry-for-module-a"));
        log_message(&sink_b, &rsync_info!("entry-for-module-b"));
        drop(sink_a);
        drop(sink_b);

        let a = std::fs::read_to_string(&path_a).expect("read a.log");
        let b = std::fs::read_to_string(&path_b).expect("read b.log");
        assert!(a.contains("entry-for-module-a"), "a.log: {a}");
        assert!(!a.contains("entry-for-module-b"), "a.log leaked b: {a}");
        assert!(b.contains("entry-for-module-b"), "b.log: {b}");
        assert!(!b.contains("entry-for-module-a"), "b.log leaked a: {b}");
    }

    #[test]
    fn reopen_module_log_sink_none_without_log_file() {
        // A module with no `log file` leaves the startup sink in place: upstream's
        // `lp_log_file(module_id)` is empty, so `log_init(1)` keeps the current
        // log rather than reopening.
        let module = ModuleDefinition::default();
        assert!(reopen_module_log_sink(&module, None).is_none());
    }

    #[test]
    fn builtin_dont_compress_default_does_not_collapse_stream() {
        // upstream: token.c:213-219 - only a bare `*` in `dont compress`
        // collapses the whole compression stream to store level; the per-suffix
        // lookup in set_compression is compiled out (`#if 0`, token.c:234). The
        // built-in DEFAULT_DONT_COMPRESS list therefore never matches-all, so a
        // module that inherits it still compresses a `.gz` exactly as upstream
        // 3.4.4 does. Seeding the default is config fidelity, not a wire change.
        assert!(!dont_compress_is_match_all(DEFAULT_DONT_COMPRESS));
    }

    fn test_module_with_defaults() -> ModuleRuntime {
        ModuleRuntime::from(ModuleDefinition::default())
    }

    /// `insecure links = yes` must actually reach the ownership walk's opt-out.
    ///
    /// upstream: `syscall.c:153-162` - for a daemon, `symlink_optout_allowed()`
    /// IS `module_id >= 0 && lp_insecure_links(module_id)`. Without this pin the
    /// directive could parse and be stored while the walk stayed fully engaged:
    /// an inert change that every parse-only test would still call green.
    ///
    /// Safe against the process-global `SESSION_OPTOUT` because this workspace
    /// runs under cargo-nextest, which executes each test in its own process.
    #[test]
    fn insecure_links_directive_reaches_the_session_optout() {
        let module = ModuleRuntime::from(ModuleDefinition {
            insecure_links: true,
            ..Default::default()
        });
        publish_module_confinement(&module, std::path::Path::new("/srv/module"), false);
        assert!(
            fast_io::confinement::session_optout_allowed(),
            "`insecure links = yes` must disengage the operator-path walk"
        );
    }

    /// Non-vacuity companion for the pin above: with the directive absent the
    /// confinement stays engaged, so that test measures the directive and not a
    /// predicate that is unconditionally true.
    /// The SAME directive must also release the Landlock sandbox. Without this
    /// the ownership walk opts out while the kernel allowlist - pinned to
    /// `module.path` - still refuses the read, so `insecure links = yes` is
    /// accepted, logged, and silently inoperative. Measured on CI before the
    /// fix: both modules sent identical byte counts and the daemon logged
    /// "landlock fully enforced over 1 root(s)" for the opted-out module.
    #[test]
    fn insecure_links_also_releases_the_landlock_sandbox() {
        let module = ModuleRuntime::from(ModuleDefinition {
            insecure_links: true,
            ..Default::default()
        });
        assert!(
            landlock_skip_reason(&module).is_some(),
            "`insecure links = yes` must skip Landlock; leaving it engaged makes the directive inoperative"
        );
    }

    /// Non-vacuity companion: a default module must still be sandboxed. Without
    /// this the test above also passes if the skip were made unconditional.
    #[test]
    fn a_default_module_is_still_landlock_sandboxed() {
        let module = test_module_with_defaults();
        assert_eq!(
            landlock_skip_reason(&module),
            None,
            "a module with no opt-out and no exec hook must keep Landlock engaged"
        );
    }

    /// The pre-existing arm must survive the extraction - it is a separate
    /// operator decision with a different reason, not a duplicate of the above.
    #[test]
    fn a_configured_exec_hook_still_skips_landlock() {
        let module = ModuleRuntime::from(ModuleDefinition {
            pre_xfer_exec: Some("/usr/local/bin/notify.sh".into()),
            ..Default::default()
        });
        let reason = landlock_skip_reason(&module).expect("exec hook must skip landlock");
        assert!(
            reason.contains("xfer-exec"),
            "the hook arm must report its own reason, got: {reason}"
        );
    }

    /// BOTH kernel layers must stand aside for the same module, from the same
    /// predicate. They used to disagree: Landlock skipped for the operator's
    /// declared hook while the seccomp filter stayed engaged and EPERMed the
    /// `execve` the hook needs, so the hook silently never ran.
    #[test]
    fn an_exec_hook_releases_both_kernel_sandbox_layers() {
        for module in [
            ModuleRuntime::from(ModuleDefinition {
                pre_xfer_exec: Some("/usr/local/bin/before.sh".into()),
                ..Default::default()
            }),
            ModuleRuntime::from(ModuleDefinition {
                post_xfer_exec: Some("/usr/local/bin/after.sh".into()),
                ..Default::default()
            }),
        ] {
            let hook =
                exec_hook_skip_reason(&module).expect("an exec hook must release the layers");
            assert_eq!(
                landlock_skip_reason(&module),
                Some(hook),
                "landlock must skip for the same reason the shared predicate gives"
            );
        }
    }

    /// Non-vacuity companion: without a hook neither layer stands aside, so the
    /// test above cannot pass by making the skip unconditional.
    #[test]
    fn a_module_without_an_exec_hook_keeps_both_layers() {
        let module = test_module_with_defaults();
        assert_eq!(exec_hook_skip_reason(&module), None);
        assert_eq!(landlock_skip_reason(&module), None);
    }

    /// `insecure links` releases Landlock ONLY - it is a path-confinement
    /// decision and says nothing about the syscall filter. Pinning the
    /// asymmetry keeps a future "make both layers agree" edit from widening it.
    #[test]
    fn insecure_links_does_not_release_the_seccomp_layer() {
        let module = ModuleRuntime::from(ModuleDefinition {
            insecure_links: true,
            ..Default::default()
        });
        assert!(landlock_skip_reason(&module).is_some());
        assert_eq!(
            exec_hook_skip_reason(&module),
            None,
            "`insecure links` is about paths, not syscalls; seccomp must stay engaged"
        );
    }

    #[test]
    fn absent_insecure_links_leaves_the_confinement_engaged() {
        let module = test_module_with_defaults();
        publish_module_confinement(&module, std::path::Path::new("/srv/module"), false);
        assert!(
            !fast_io::confinement::session_optout_allowed(),
            "a module without the directive must keep the walk engaged"
        );
    }

    /// A module served WITHOUT chroot keeps the real module path as its
    /// Landlock root - the arm that always worked, pinned so the chroot arms
    /// below cannot be satisfied by making the new root selection
    /// unconditional.
    #[test]
    fn an_unchrooted_module_pins_landlock_to_the_real_module_path() {
        let module = ModuleRuntime::from(ModuleDefinition {
            path: PathBuf::from("/srv/data"),
            ..Default::default()
        });
        assert_eq!(
            landlock_root(&module, &PrivilegeOutcome::not_chrooted()),
            LandlockRoot::Confine(Path::new("/srv/data")),
        );
    }

    /// WHY: `engage_landlock_sandbox` runs AFTER `chroot()`, and
    /// `restrict_to_module_paths` OPENS every root it is given. Handing it the
    /// pre-chroot `module.path` therefore cannot work: the kernel returns
    /// ENOENT and the layer degrades to a warning. MEASURED on Linux 7.0
    /// x86_64 before this pin, with `use chroot = yes` and `path = /srv/data`:
    /// `landlock setup failed: failed to open "/srv/data": No such file or
    /// directory`, the transfer completing with chroot as the only
    /// confinement. So: never the pre-chroot path once chrooted.
    #[test]
    fn a_chrooted_module_never_pins_landlock_to_the_pre_chroot_path() {
        let module = ModuleRuntime::from(ModuleDefinition {
            path: PathBuf::from("/srv/data"),
            ..Default::default()
        });
        for inner in [
            Some(PathBuf::from("/")),
            Some(PathBuf::from("/inner")),
            None,
        ] {
            let outcome = PrivilegeOutcome {
                chroot_applied: true,
                inner_module_path: inner.clone(),
                anchored_root: None,
                served_root: None,
                #[cfg(unix)]
                root_fd: None,
            };
            assert_ne!(
                landlock_root(&module, &outcome),
                LandlockRoot::Confine(Path::new("/srv/data")),
                "post-chroot the pre-chroot path opens nothing; inner={inner:?}"
            );
        }
    }

    /// A chroot whose root IS the module root subsumes the allowlist, so the
    /// layer must stand aside as a TAKEN branch rather than attempt an install
    /// that cannot succeed. Pinning `SubsumedByChroot` (not merely "not the old
    /// path") keeps a future edit from substituting the post-chroot `/`: the
    /// `READONLY_SYSTEM_PATHS` rules resolve inside the jail and a deeper
    /// Landlock rule overrides a shallower one, so a module tree containing
    /// `etc/` or `var/` would silently become read-only.
    ///
    /// upstream: clientserver.c:952-965 sets `module_dir = "/"` then zeroes
    /// `module_dirlen`, so clientserver.c:1133
    /// `use_secure_symlinks = am_daemon && (!am_chrooted || module_dirlen)`
    /// is false here - upstream reaches the same conclusion for its own
    /// path-confinement layer.
    #[test]
    fn a_chroot_at_the_module_root_subsumes_landlock() {
        let module = ModuleRuntime::from(ModuleDefinition {
            path: PathBuf::from("/srv/data"),
            ..Default::default()
        });
        let outcome = PrivilegeOutcome {
            chroot_applied: true,
            inner_module_path: Some(PathBuf::from("/")),
            anchored_root: None,
            served_root: None,
            #[cfg(unix)]
            root_fd: None,
        };
        assert_eq!(
            landlock_root(&module, &outcome),
            LandlockRoot::SubsumedByChroot,
        );
    }

    /// The `/./` shape is the one that genuinely needs Landlock: the chroot
    /// lands on the OUTER path, so nothing kernel-side confines the inner
    /// module boundary. Pin the post-chroot inner directory as the root.
    ///
    /// upstream: clientserver.c:1124-1133 - "the kernel chroot confines the
    /// outer path but not the inner module", which is why upstream keeps its
    /// own secure-symlink path active for exactly this configuration.
    #[test]
    fn a_chroot_with_an_inner_boundary_pins_landlock_to_the_inner_path() {
        let module = ModuleRuntime::from(ModuleDefinition {
            path: PathBuf::from("/srv/outer/./inner"),
            ..Default::default()
        });
        let outcome = PrivilegeOutcome {
            chroot_applied: true,
            inner_module_path: Some(PathBuf::from("/inner")),
            anchored_root: None,
            served_root: None,
            #[cfg(unix)]
            root_fd: None,
        };
        assert_eq!(
            landlock_root(&module, &outcome),
            LandlockRoot::Confine(Path::new("/inner")),
        );
    }

    // WHY: the transfer and the hooks must look for the module's files in the
    // same directory.
    #[test]
    fn the_session_root_is_where_the_module_is_after_the_chroot() {
        let path = |name: &str| Some(PathBuf::from(name));
        for (chroot_applied, inner, anchored, served, root) in [
            (false, None, None, None, None),
            (false, None, None, path("."), Some(".")),
            (true, None, None, None, Some("/")),
            (true, path("/"), None, None, Some("/")),
            (true, path("/inner"), None, None, Some("/inner")),
            (false, None, path("C:/srv"), None, Some("C:/srv")),
        ] {
            let outcome = PrivilegeOutcome {
                chroot_applied,
                inner_module_path: inner,
                anchored_root: anchored,
                served_root: served,
                #[cfg(unix)]
                root_fd: None,
            };
            assert_eq!(outcome.session_root(), root.map(Path::new));
        }
    }

    #[test]
    fn build_daemon_filter_rules_empty_module() {
        let module = test_module_with_defaults();
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert!(rules.is_empty());
    }

    #[test]
    fn build_daemon_filter_rules_exclude_patterns() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["*.tmp".to_string(), "*.bak".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "*.tmp");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "*.bak");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Exclude);
    }

    #[test]
    fn build_daemon_filter_rules_include_patterns() {
        let module = ModuleRuntime::from(ModuleDefinition {
            include: vec!["*.txt".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "*.txt");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
    }

    #[test]
    fn build_daemon_filter_rules_filter_syntax() {
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["- *.log".to_string(), "+ *.rs".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "*.log");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "*.rs");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
    }

    #[test]
    fn build_daemon_filter_rules_word_split_exclude() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["*.tmp *.bak *.log".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern, "*.tmp");
        assert_eq!(rules[1].pattern, "*.bak");
        assert_eq!(rules[2].pattern, "*.log");
    }

    // upstream: exclude.c:1595-1597 - a non-merge `-C` rule triggers
    // `get_cvs_excludes()`, loading the built-in `DEFAULT_CVSIGNORE` set. A
    // module `filter = -C` must therefore hide `*.o`, `core`, `CVS/` and the
    // rest, not drop the rule. The shared parser expands it in place into the
    // CVS ignore list `get_cvs_excludes` builds.
    #[test]
    fn build_daemon_filter_rules_non_merge_cvs_loads_the_defaults() {
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["-C".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        for default in ["*.o", "core"] {
            assert!(
                rules.iter().any(|rule| rule.pattern == default
                    && rule.rule_type == protocol::filters::RuleType::Exclude),
                "-C must exclude {default}: {rules:?}"
            );
        }
        assert!(
            rules.iter().all(|rule| !rule.pattern.is_empty()),
            "no patternless rule may match everything: {rules:?}"
        );
    }

    // The behavioural pin: the pre-open daemon filter gate compiled from a
    // `filter = -C` module HIDES the built-in CVS-ignore names and SERVES a
    // name outside the default set. Reverting the fix (dropping the rule)
    // leaves the gate empty, which allows every name and fails the exclusions
    // below; the `keep` assertion is the non-vacuity companion that a
    // match-nothing gate cannot satisfy on its own.
    #[test]
    fn daemon_cvs_filter_hides_the_built_in_defaults() {
        use std::path::Path;
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["-C".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        let set = daemon_filter_set(&rules).expect("the -C rules compile to a filter set");
        assert!(
            !set.allows(Path::new("foo.o"), false),
            "object files hidden"
        );
        assert!(!set.allows(Path::new("core"), false), "core hidden");
        assert!(
            !set.allows(Path::new("bar~"), false),
            "editor backups hidden"
        );
        assert!(!set.allows(Path::new("CVS"), true), "the CVS dir is hidden");
        assert!(
            set.allows(Path::new("keep"), false),
            "a name outside the default set is still served"
        );
    }

    #[test]
    fn build_daemon_filter_rules_exclude_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let exclude_file = dir.path().join("excludes.txt");
        fs::write(&exclude_file, "*.tmp\n*.bak\n# comment\n\n*.log\n").unwrap();

        let module = ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(exclude_file),
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern, "*.tmp");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "*.bak");
        assert_eq!(rules[2].pattern, "*.log");
    }

    #[test]
    fn build_daemon_filter_rules_include_from_file() {
        let dir = tempfile::tempdir().unwrap();
        let include_file = dir.path().join("includes.txt");
        fs::write(&include_file, "*.rs\n; semicolon comment\n*.toml\n").unwrap();

        let module = ModuleRuntime::from(ModuleDefinition {
            include_from: Some(include_file),
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "*.rs");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[1].pattern, "*.toml");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
    }

    /// The whitespace reaches the RULE, not merely the reader.
    ///
    /// The reader hands the record over verbatim and `add_rule` then decides
    /// anchoring and the `DIR2WILD3` suffix from the pattern text. This pins
    /// the composed result, so a later "tidy the pattern up" in either step
    /// cannot silently undo the fix.
    ///
    /// MEASURED against a real rsync 3.5.1 daemon (module holding `a` and `a `,
    /// `exclude from` file holding the one line `a `): upstream served `a` and
    /// hid `a `; oc at f054c633b served `a ` and hid `a`.
    #[test]
    fn build_daemon_filter_rules_exclude_from_keeps_trailing_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let exclude_file = dir.path().join("excludes.txt");
        fs::write(&exclude_file, "a \n  #kept\n").unwrap();

        let module = ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(exclude_file),
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "a ");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "  #kept");
    }

    #[test]
    fn build_daemon_filter_rules_missing_file_returns_error() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(PathBuf::from("/nonexistent/excludes.txt")),
            ..Default::default()
        });
        let result = build_daemon_filter_rules(&module);
        assert!(result.is_err());
    }

    #[test]
    fn build_daemon_filter_rules_ordering_filter_include_exclude_files() {
        let dir = tempfile::tempdir().unwrap();
        let include_file = dir.path().join("includes.txt");
        fs::write(&include_file, "*.rs\n").unwrap();
        let exclude_file = dir.path().join("excludes.txt");
        fs::write(&exclude_file, "*.log\n").unwrap();

        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["- *.tmp".to_string()],
            include: vec!["*.toml".to_string()],
            exclude: vec!["*.bak".to_string()],
            include_from: Some(include_file),
            exclude_from: Some(exclude_file),
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();

        // upstream: clientserver.c:973-992 - order is:
        // filter, include_from, include, exclude_from, exclude
        assert_eq!(rules.len(), 5);
        assert_eq!(rules[0].pattern, "*.tmp");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "*.rs");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[2].pattern, "*.toml");
        assert_eq!(rules[2].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[3].pattern, "*.log");
        assert_eq!(rules[3].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[4].pattern, "*.bak");
        assert_eq!(rules[4].rule_type, protocol::filters::RuleType::Exclude);
    }

    #[test]
    fn build_daemon_filter_rules_anchored_pattern() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["/secret".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "secret");
        assert!(rules[0].anchored);
    }

    #[test]
    fn build_daemon_filter_rules_directory_only_exclude_gets_dir2wild3() {
        // upstream: exclude.c:308-314 - XFLG_DIR2WILD3 converts directory-only
        // exclude patterns from "dir/" to "dir/***" and clears FILTRULE_DIRECTORY.
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["cache/".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "cache/***");
        assert!(!rules[0].directory_only);
    }

    #[test]
    fn build_daemon_filter_rules_directory_only_include_stays_directory_only() {
        // upstream: exclude.c:310 - DIR2WILD3 only applies to exclude rules,
        // not include rules (BITS_SETnUNSET(FILTRULE_DIRECTORY, FILTRULE_INCLUDE)).
        let module = ModuleRuntime::from(ModuleDefinition {
            include: vec!["cache/".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "cache");
        assert!(rules[0].directory_only);
    }

    #[test]
    fn build_daemon_filter_rules_filter_directive_with_keyword() {
        // This is the exact case from the interop test: filter = exclude *.bak
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["exclude *.bak".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[0].pattern, "*.bak");
    }

    #[test]
    fn build_daemon_filter_rules_mixed_directives_with_keywords() {
        // Simulates: exclude = *.tmp, exclude = *.log, filter = exclude *.bak
        // Upstream order: filter first, then include, then exclude.
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["*.tmp".to_string(), "*.log".to_string()],
            filter: vec!["exclude *.bak".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 3);
        // filter rules are processed first (upstream: clientserver.c:973)
        assert_eq!(rules[0].pattern, "*.bak");
        // then excludes (upstream: clientserver.c:990)
        assert_eq!(rules[1].pattern, "*.tmp");
        assert_eq!(rules[2].pattern, "*.log");
        // All should be excludes
        for rule in &rules {
            assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        }
    }

    /// Comments and EMPTY records are skipped - a whitespace-only record is
    /// neither.
    ///
    /// upstream: `exclude.c:1826` tests `*line` and `line[0]` on the untrimmed
    /// record, so `  ` is not empty and becomes a pattern matching a file
    /// literally named `  `. MEASURED against an rsync 3.5.1 daemon whose
    /// `exclude from` file holds the single line `   `: the module's file named
    /// `   ` is hidden.
    #[test]
    fn build_daemon_filter_rules_from_file_skips_comments_and_blanks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("patterns.txt");
        fs::write(
            &file,
            "# header comment\n\n  \n*.tmp\n; another comment\n*.bak\n\n",
        )
        .unwrap();

        let module = ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(file),
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern, "  ");
        assert_eq!(rules[1].pattern, "*.tmp");
        assert_eq!(rules[2].pattern, "*.bak");
    }

    /// Helper: build the rules for a module whose `exclude from` file holds
    /// exactly `contents`.
    fn exclude_from_rules(
        dir: &tempfile::TempDir,
        contents: &str,
    ) -> Result<Vec<FilterRuleWireFormat>, ModuleFilterRefusal> {
        let file = dir.path().join("excludes.txt");
        fs::write(&file, contents).unwrap();
        build_daemon_filter_rules(&ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(file),
            ..Default::default()
        }))
    }

    /// Helper: build the rules for a module whose `include from` file holds
    /// exactly `contents`.
    fn include_from_rules(
        dir: &tempfile::TempDir,
        contents: &str,
    ) -> Result<Vec<FilterRuleWireFormat>, ModuleFilterRefusal> {
        let file = dir.path().join("includes.txt");
        fs::write(&file, contents).unwrap();
        build_daemon_filter_rules(&ModuleRuntime::from(ModuleDefinition {
            include_from: Some(file),
            ..Default::default()
        }))
    }

    /// A leading `- ` in an `exclude from` file is an ACTION PREFIX.
    ///
    /// upstream: `clientserver.c:990-992` reads `exclude from` with
    /// `XFLG_OLD_PREFIXES`, and `exclude.c:1277-1279` strips the two bytes.
    ///
    /// MEASURED against real rsync 3.5.0 and oc daemons on loopback (module
    /// holding `foo` and `keep`, `exclude from` file holding the one line
    /// `- foo`): upstream served only `keep`; oc served `foo` AND `keep`, at
    /// exit 0 with no diagnostic - a file the operator told the daemon to hide.
    #[test]
    fn exclude_from_strips_the_old_dash_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "- foo\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// A leading `+ ` in an `include from` file is an ACTION PREFIX.
    ///
    /// upstream: `exclude.c:1280-1282`.
    #[test]
    fn include_from_strips_the_old_plus_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let rules = include_from_rules(&dir, "+ foo\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
    }

    /// The prefix OVERRIDES the template, it does not merely decorate it.
    ///
    /// upstream: `exclude.c:1278` clears `FILTRULE_INCLUDE` on the rule even
    /// though `include from`'s template (`clientserver.c:977-979`) sets it.
    #[test]
    fn include_from_dash_prefix_overrides_the_include_template() {
        let dir = tempfile::tempdir().unwrap();
        let rules = include_from_rules(&dir, "- foo\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// NEGATIVE CONTROL: exactly ONE strip happens, never two.
    ///
    /// upstream spells a pattern that legitimately begins with a literal `-` as
    /// `- - foo`: `exclude.c:1277-1279` consumes the first `- ` and
    /// `exclude.c:1465` then takes `strlen(s)` over the remainder without
    /// re-testing for a prefix. Without this row a suite that only asserts
    /// stripping would also pass for an over-eager parser that strips twice and
    /// silently stops hiding the file.
    #[test]
    fn exclude_from_strips_the_prefix_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "- - foo\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "- foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// A `-` NOT followed by a space is ordinary pattern text.
    ///
    /// upstream: `exclude.c:1277` tests `*s == '-' && s[1] == ' '`, both bytes.
    #[test]
    fn exclude_from_dash_without_a_space_is_pattern_text() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "-foo\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "-foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// A record that is exactly `!` clears the list.
    ///
    /// upstream: `exclude.c:1283-1284` sets `FILTRULE_CLEAR_LIST`,
    /// `exclude.c:1472-1473` keeps it only when the measured length is 1, and
    /// `exclude.c:1542-1551` empties the list on the spot.
    #[test]
    fn exclude_from_bare_bang_clears_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "*.tmp\n!\n*.bak\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "*.bak");
    }

    /// `!` with anything after it is a PATTERN, and it keeps the `!`.
    ///
    /// upstream: `exclude.c:1283` does NOT advance the cursor, so
    /// `exclude.c:1465`'s `strlen(s)` counts the `!` itself; `exclude.c:1472-1473`
    /// then clears the tentative flag because the length exceeds 1. The `!` is
    /// therefore part of the pattern, which is what makes this the companion
    /// that stops the clear arm from swallowing every `!`-prefixed name.
    #[test]
    fn exclude_from_bang_with_trailing_text_is_a_pattern() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "!foo\n").unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "!foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// A FILE record left empty by the strip is upstream's fatal syntax error.
    ///
    /// This cell is reachable only because the reader hands the record over
    /// UNTRIMMED (`exclude.c:1786-1788`) and the strip then consumes its two
    /// bytes: `"- "` becomes `""`. Trim or split before stripping and the
    /// refusal goes unreachable, so this pins the ORDER as much as the check.
    ///
    /// upstream: `exclude.c:1474-1475` -> `filter_rule_err()` -> exit
    /// `RERR_SYNTAX` (`exclude.c:133-137`), fatal because the two `* from`
    /// parameters carry `XFLG_FATAL_ERRORS` (`clientserver.c:977-979,986-988`).
    #[test]
    fn exclude_from_empty_after_the_prefix_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let error = exclude_from_rules(&dir, "- \n").unwrap_err();
        assert!(
            error.to_string().contains("unexpected end of filter rule"),
            "unexpected message: {error}"
        );
    }

    /// A FILE refusal carries upstream's provenance envelope, not the rule.
    ///
    /// upstream: `filter_rule_err` renders through the `rule_text()` chokepoint
    /// (`exclude.c:133-136`), and while `parse_filter_file` reads an
    /// `exclude from` file `rule_src_file` is the file's GIVEN name and
    /// `rule_src_line` counts PHYSICAL lines, comments and blanks included
    /// (`exclude.c:1772-1778`). MEASURED against rsync 3.5.1: a
    /// module whose `exclude from` file holds `- ` is refused with
    /// `unexpected end of filter rule: <rule from FILE line 1>` at
    /// `RERR_SYNTAX`. Only the TEXT is in scope here; the delivery shape
    /// (@ERROR framing, exit 5 vs 12) is the iobuf work, tracked separately.
    ///
    /// The comment and blank line ahead of the bad rule are the counter's
    /// probe: number the KEPT rules instead of the records and this reports
    /// line 2, so the operator opens the wrong line of the file.
    #[test]
    fn exclude_from_refusal_names_the_file_and_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("excludes.txt");
        fs::write(&file, "# comment\n\n+ good\n- \n").unwrap();
        let error = build_daemon_filter_rules(&ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(file.clone()),
            ..Default::default()
        }))
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "unexpected end of filter rule: <rule from {} line 4>",
                file.display()
            ),
        );
    }

    /// The `include from` twin: both file parameters share the one provenance
    /// path, and the envelope replaces the rule's text entirely.
    #[test]
    fn include_from_refusal_names_the_file_and_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("includes.txt");
        fs::write(&file, "+ \n").unwrap();
        let error = build_daemon_filter_rules(&ModuleRuntime::from(ModuleDefinition {
            include_from: Some(file.clone()),
            ..Default::default()
        }))
        .unwrap_err();
        let message = error.to_string();
        assert_eq!(
            message,
            format!(
                "unexpected end of filter rule: <rule from {} line 1>",
                file.display()
            ),
        );
        assert!(
            !message.contains("+ "),
            "a file's contents must not be echoed: {message}"
        );
    }

    /// A LATER record carries its own prefix - the strip is re-run per record.
    ///
    /// upstream: `parse_filter_file` calls `parse_rule_tok` once per line
    /// (`exclude.c:1786-1788`), and that re-runs the whole `XFLG_OLD_PREFIXES`
    /// block (`exclude.c:1276-1284`) at each new cursor. So record 2's `- `
    /// overrides the template exactly as record 1's `+ ` did, rather than
    /// inheriting record 1's polarity.
    ///
    /// The exposure direction is what makes this worth a cell: hoist the
    /// prefix decision to the caller and `secret.txt` inherits record 1's
    /// INCLUDE, so the file the operator hid is served.
    #[test]
    fn exclude_from_a_later_record_carries_its_own_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "+ keep.txt\n- secret.txt\n").unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "keep.txt");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[1].pattern, "secret.txt");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// The same property in the availability direction, same fixture family.
    #[test]
    fn exclude_from_a_later_record_prefix_can_re_include() {
        let dir = tempfile::tempdir().unwrap();
        let rules = exclude_from_rules(&dir, "- secret.txt\n+ keep.txt\n").unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "secret.txt");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "keep.txt");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
    }

    /// A LATER token carries its own prefix - the string half of the same
    /// upstream property.
    ///
    /// upstream: `parse_filter_str` loops over `parse_rule_tok`
    /// (`exclude.c:1516-1531`), advancing the cursor each pass, so the
    /// `XFLG_OLD_PREFIXES` block runs again at `+ b`.
    ///
    /// `exclude = + keep.txt *` cannot cover this: its second token has no
    /// prefix, so an implementation that reads the prefix ONCE and applies the
    /// template to everything after still passes that cell while failing this
    /// one.
    #[test]
    fn exclude_string_a_later_token_carries_its_own_prefix() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["- a + b".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "a");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "b");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
    }

    /// `filter` is the ONE module parameter upstream does not give
    /// `XFLG_OLD_PREFIXES`, and this is the control that can actually fail.
    ///
    /// `- x`, `+ x` and a bare `!` are handled IDENTICALLY by both parsers, so
    /// none of them discriminates: in the modern grammar `!` falls to the
    /// `default:` arm (`exclude.c:1325-1326`) and reaches
    /// `case '!' -> FILTRULE_CLEAR_LIST` (`exclude.c:1359-1361`), which is what
    /// the OLD_PREFIXES arm does at `exclude.c:1283-1284`.
    ///
    /// The KEYWORD forms are modern-only. `hide` maps to `'H'`
    /// (`exclude.c:1301-1304`) which sets `FILTRULE_SENDER_SIDE`
    /// (`exclude.c:1348-1350`); `protect` maps to `'P'` (`exclude.c:1313-1316`)
    /// which sets `FILTRULE_RECEIVER_SIDE` (`exclude.c:1355-1357`). Route
    /// `filter` through the old-prefix stripper and both collapse to plain
    /// excludes carrying the keyword as pattern text with no side flag - and a
    /// side flag is something no pattern rule can produce.
    #[test]
    fn filter_keywords_are_not_routed_through_the_old_prefix_stripper() {
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["hide *.log".to_string(), "protect secret".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        // Mis-routed through the old-prefix stripper, BOTH lines would survive
        // as literal excludes of `hide *.log` / `protect secret`. Parsed as
        // keywords, `hide` is dropped at add time (exclude.c:279-285 with
        // am_sender still 0) and `protect` is kept side-blind.
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "secret");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert!(
            !rules[0].sender_side && !rules[0].receiver_side,
            "a kept daemon rule matches side-blind"
        );
    }

    /// A token left empty by the strip is upstream's fatal syntax error.
    ///
    /// upstream: `exclude.c:1474-1475` calls `filter_rule_err()`, which exits
    /// with `RERR_SYNTAX`; the two FILE spellings additionally pass
    /// `XFLG_FATAL_ERRORS` (`clientserver.c:977-979` and `:986-988`), which the
    /// string parameters do not. The caller turns this error
    /// into a module abort - dropping the rule instead would serve everything
    /// it named.
    ///
    /// ⚠ This is pinned on the STRING parameter, not on `exclude from`. oc's
    /// `read_patterns_from_file` trims each record (`helpers.rs`), so a `"- "`
    /// LINE reaches the prefix strip as `"-"` and becomes the literal pattern
    /// `-` instead - the empty-after-prefix state is unreachable through the
    /// file spellings today. Upstream's `parse_filter_file` (`exclude.c:1788`)
    /// only stops at the newline and keeps the trailing space, so it does
    /// refuse that line; that trim is a separate, pre-existing divergence and
    /// is deliberately not changed here.
    #[test]
    fn exclude_string_empty_after_the_prefix_is_refused() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["- ".to_string()],
            ..Default::default()
        });
        let error = build_daemon_filter_rules(&module).unwrap_err();
        assert!(
            error.to_string().contains("unexpected end of filter rule"),
            "unexpected message: {error}"
        );
    }

    /// A STRING parameter's refusal shows the operator's own text VERBATIM.
    ///
    /// upstream: `rule_text()` redacts only text that came out of a file's
    /// contents (`TEXT_FROM_FILE`, `exclude.c:67-69,110-117`);
    /// `rule_src_in_file` is 0 while `parse_filter_str` runs on the daemon's
    /// string parameters (clientserver.c:973-992), so a bad `filter =` value
    /// is echoed as typed with no `<rule from ...>` envelope. This is the
    /// non-vacuity companion to the file cells above: a blanket "wrap
    /// everything" implementation passes those and fails here.
    #[test]
    fn filter_string_refusal_shows_the_rule_verbatim() {
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["-".to_string()],
            ..Default::default()
        });
        let error = build_daemon_filter_rules(&module).unwrap_err();
        assert_eq!(error.to_string(), "unexpected end of filter rule: -");
    }

    /// The same property on the old-prefix string path, which shares
    /// `unexpected_end_of_filter_rule` with the file readers: its
    /// [`filters::RuleSource::Argument`] arm is what keeps this verbatim.
    #[test]
    fn exclude_string_refusal_shows_the_token_verbatim() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["- ".to_string()],
            ..Default::default()
        });
        let error = build_daemon_filter_rules(&module).unwrap_err();
        assert_eq!(error.to_string(), "unexpected end of filter rule: - ");
    }

    /// The STRING parameters carry `XFLG_OLD_PREFIXES` too - and they are
    /// word-split, so the prefix binds to the next token only.
    ///
    /// upstream: `clientserver.c:990-992` passes both `FILTRULE_WORD_SPLIT`
    /// (via the template) and `XFLG_OLD_PREFIXES`; `exclude.c:1458-1462` ends
    /// the pattern at the next whitespace, so `bar` falls back to the template.
    #[test]
    fn exclude_string_prefix_binds_to_one_token_only() {
        let module = ModuleRuntime::from(ModuleDefinition {
            exclude: vec!["+ foo bar".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "foo");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[1].pattern, "bar");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Exclude);
    }

    /// A `!` token in a word-split `include` value clears the list.
    ///
    /// upstream: `exclude.c:1458-1462` measures the token to the next
    /// whitespace, so this `!` has length 1 and `exclude.c:1472-1473` leaves
    /// `FILTRULE_CLEAR_LIST` set.
    #[test]
    fn include_string_bare_bang_token_clears_the_list() {
        let module = ModuleRuntime::from(ModuleDefinition {
            include: vec!["*.rs ! *.toml".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "*.toml");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
    }

    /// The rules one `filter` directive value builds, through the module parse.
    fn filter_directive_rules(
        text: &str,
    ) -> Result<Vec<FilterRuleWireFormat>, ModuleFilterRefusal> {
        build_daemon_filter_rules(&ModuleRuntime::from(ModuleDefinition {
            filter: vec![text.to_owned()],
            ..Default::default()
        }))
    }

    /// One `filter` token: the rule it adds, `None` when it adds none, or the
    /// refusal.
    fn filter_token(token: &str) -> Result<Option<FilterRuleWireFormat>, ModuleFilterRefusal> {
        let mut rules = filter_directive_rules(token)?;
        assert!(rules.len() <= 1, "{token:?} built {rules:?}");
        Ok(rules.pop())
    }

    /// A token the parser accepts and turns into a rule.
    ///
    /// Panics on a refusal AND on an empty token, so a cell using this can
    /// never pass by silently skipping the token it means to assert about.
    fn accepted_rule(token: &str) -> FilterRuleWireFormat {
        filter_token(token)
            .expect("token refused")
            .expect("token produced no rule")
    }

    /// A token the parser accepts and adds no rule for, not a refusal.
    fn is_skipped(token: &str) -> bool {
        matches!(filter_token(token), Ok(None))
    }

    /// The patternless CVS dir-merge, both spellings.
    ///
    /// upstream: exclude.c:1474-1476 exempts a FILTRULE_CVS_IGNORE rule from
    /// the empty-pattern refusal, and exclude.c:1553-1557 then substitutes
    /// `.cvsignore` as the merge filename. Refusing instead served NOTHING
    /// from a module whose config says `filter = :C`. MEASURED against rsync
    /// 3.5.0 (module `keep1`+`core`+`foo.o`+`rootbait`+`.cvsignore` holding
    /// `rootbait`, plus a `sub/` mirror): upstream serves everything except
    /// the names each directory's own `.cvsignore` lists - the CVS DEFAULT
    /// set is NOT loaded (`core`/`foo.o` served; get_cvs_excludes needs
    /// `!FILTRULE_MERGE_FILE`, exclude.c:1595-1597).
    #[test]
    fn a_patternless_cvs_dir_merge_defaults_to_cvsignore_with_cvs_semantics() {
        for token in [":C", "dir-merge,C"] {
            let rule = accepted_rule(token);
            assert_eq!(
                rule.rule_type,
                protocol::filters::RuleType::DirMerge,
                "{token} is a per-directory merge"
            );
            assert_eq!(
                rule.pattern, ".cvsignore",
                "{token}: exclude.c:1553-1557 substitutes the default name"
            );
            // upstream: exclude.c:1402-1409 - `C` raises NO_PREFIXES |
            // WORD_SPLIT | NO_INHERIT | CVS_IGNORE together. Dropping any of
            // the implied three reads the merged `.cvsignore` with the wrong
            // grammar (one-rule-per-line, inheriting, prefix-parsing).
            assert!(rule.cvs_exclude, "{token} carries CVS_IGNORE");
            assert!(rule.word_split, "{token} implies WORD_SPLIT");
            assert!(rule.no_inherit, "{token} implies NO_INHERIT");
            assert!(rule.no_prefixes, "{token} implies NO_PREFIXES");
            assert!(
                !rule.no_prefixes_include,
                "{token}: CVS records are EXCLUDES"
            );
            // Only the explicit `e` modifier sets EXCLUDE_SELF
            // (exclude.c:1410-1414). MEASURED: upstream SERVES the
            // `.cvsignore` files themselves under `filter = :C`.
            assert!(
                !rule.exclude_from_merge,
                "{token} must not hide the merge file itself"
            );
        }
    }

    /// `filter = -C`: the patternless non-merge CVS rule.
    ///
    /// upstream accepts it (the exclude.c:1474-1476 exemption again), its own
    /// pattern never matches - `check_filter` short-circuits CVS_IGNORE rules
    /// to the global CVS list (exclude.c:1201-1206) - and it loads the built-in
    /// `DEFAULT_CVSIGNORE` set through `get_cvs_excludes` (exclude.c:1595-1597).
    /// The parser expands it in place into that default set.
    #[test]
    fn a_patternless_non_merge_cvs_rule_loads_the_defaults() {
        let rules = filter_directive_rules("-C").expect("-C accepted");
        assert!(
            rules.iter().any(|rule| rule.pattern == "*.o"),
            "-C loads the defaults: {rules:?}"
        );
        assert!(rules.iter().all(|rule| !rule.pattern.is_empty()));
    }

    /// The NO_PREFIXES interlock on the CVS modifier.
    ///
    /// upstream: exclude.c:1381-1391 refuses `-`/`+` once NO_PREFIXES is set
    /// (BITS_SETnUNSET), and exclude.c:1402-1404 refuses `C` the same way -
    /// and `C` itself SETS the bit, so every pairing refuses. A scan that does
    /// not raise NO_PREFIXES from `C` accepts `:C-`, which upstream exits
    /// RERR_SYNTAX on.
    #[test]
    fn cvs_modifier_pairs_with_no_prefixes_refuse() {
        for token in [":C-", ":C+", ":CC", ":-C", ":+C"] {
            assert!(
                filter_token(token).is_err(),
                "{token} must refuse like upstream's goto invalid"
            );
        }
    }

    #[test]
    fn parse_daemon_filter_token_exclude() {
        let rule = accepted_rule("- *.tmp");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "*.tmp");
    }

    #[test]
    fn parse_daemon_filter_token_include() {
        let rule = accepted_rule("+ *.rs");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rule.pattern, "*.rs");
    }

    /// ⚠ FLIPPED from `..._bare_pattern_defaults_to_exclude`, which asserted an
    /// exclude of the literal `*.bak`. There is no bare-pattern reading on this
    /// directive: `filter` is the one of the five module parameters upstream does
    /// not give `XFLG_OLD_PREFIXES` (clientserver.c:973-975), so `*` reaches the
    /// `default:` arm as a RULE CHARACTER, fails the second `switch (ch)`, and
    /// exits `RERR_SYNTAX` (`exclude.c:1363`).
    ///
    /// MEASURED, loopback TCP: `filter = *.bak` is rc 5 upstream, was rc 0 in oc.
    /// The `exclude`/`include` parameters DO take bare patterns and are parsed by
    /// `push_old_prefix_token_rules`, not by this function - so nothing here
    /// narrows them.
    #[test]
    fn parse_daemon_filter_token_bare_pattern_is_refused() {
        assert!(
            filter_token("*.bak").is_err(),
            "a bare pattern is not a `filter` rule"
        );
    }

    #[test]
    fn parse_daemon_filter_token_empty_returns_none() {
        assert!(is_skipped(""));
    }

    #[test]
    fn a_bare_rule_character_with_no_pattern_is_refused() {
        // RENAMED from `parse_daemon_filter_token_prefix_only_returns_none`,
        // which pinned oc's old `Ok(None)`. That was NOT upstream's behaviour:
        // the modifier scan ends immediately on an empty remainder, leaving
        // `len == 0`, and `else if (!len && !CVS_IGNORE)` refuses
        // (exclude.c:1474-1476).
        //
        // ⚠ This row is read from the C, not from the differential oracle -
        // the oracle for this change covered `-foo`, `+foo` and `!name`. It is
        // in scope anyway because removing the separator-less fallback moved
        // this token off its old path regardless; leaving it would have made
        // a bare `-` an EXCLUDE OF THE LITERAL STRING `-`, which is neither
        // the old behaviour nor upstream's.
        for token in ["-", "+"] {
            let err = filter_token(token).expect_err("must refuse");
            assert!(
                err.to_string().starts_with("unexpected end of filter rule"),
                "{token}: {err}"
            );
        }
    }

    #[test]
    fn parse_daemon_filter_token_exclude_keyword() {
        let rule = accepted_rule("exclude *.bak");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "*.bak");
    }

    /// FLIPPED from `parse_daemon_filter_token_exclude_keyword_comma_sep`,
    /// which pinned `exclude,*.bak` as an exclude of `*.bak` on the claim
    /// "RULE_STRCMP accepts comma as separator". The premise is upstream's;
    /// the conclusion is not. `rule_strcmp` returns the COMMA's OWN address
    /// for that terminator (`exclude.c:1224-1225`), one byte further along
    /// than the `- 1` it returns for a space, so the scan at
    /// `exclude.c:1365-1443` reads what follows as MODIFIER characters.
    ///
    /// MEASURED against a real rsync 3.5.0 daemon (module `foo`+`bar`+`keep`
    /// +`ctl`, 3.5.0 client, loopback TCP, list and push): `filter =
    /// exclude,*.bak` and `filter = exclude,foo` are BOTH rc 5, serving
    /// nothing, in both directions.
    ///
    /// ⚠ This refusal is a by-product: separating the modifier run from the
    /// pattern is what the parser needed, and an invalid modifier character
    /// cannot then be anything but a refusal.
    #[test]
    fn a_comma_joined_word_after_a_keyword_is_refused() {
        // The messages below are the daemon-log lines the real 3.5.0 binary
        // produced, byte for byte. oc served every one of these modules (rc 0)
        // - including, for the `hide` cell, the file the operator's own rule
        // names.
        for (token, msg) in [
            (
                "exclude,*.bak",
                "invalid modifier '*' at position 8 in filter rule: exclude,*.bak",
            ),
            (
                "exclude,foo",
                "invalid modifier 'f' at position 8 in filter rule: exclude,foo",
            ),
            (
                "hide,keep",
                "invalid modifier 'k' at position 5 in filter rule: hide,keep",
            ),
            (
                "show,keep",
                "invalid modifier 'k' at position 5 in filter rule: show,keep",
            ),
            (
                "protect,keep",
                "invalid modifier 'k' at position 8 in filter rule: protect,keep",
            ),
            (
                "risk,keep",
                "invalid modifier 'k' at position 5 in filter rule: risk,keep",
            ),
            (
                "include,bar",
                "invalid modifier 'b' at position 8 in filter rule: include,bar",
            ),
        ] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(err.to_string(), msg, "{token}");
        }
    }

    #[test]
    fn a_side_modifier_on_a_side_keyword_is_refused() {
        // upstream: the `r`/`s` modifier arms refuse when the keyword already
        // names a side (`prefix_specifies_side`, exclude.c:1424-1425,
        // :1429-1430); `C` refuses likewise (exclude.c:1403-1404). MEASURED:
        //   filter = hide,r keep  -> rc 5 "invalid modifier 'r' at position 5..."
        //   filter = hide,C keep  -> rc 5 "invalid modifier 'C' at position 5..."
        let err = filter_token("hide,r keep").expect_err("must refuse");
        assert_eq!(
            err.to_string(),
            "invalid modifier 'r' at position 5 in filter rule: hide,r keep"
        );
        let err = filter_token("hide,C keep").expect_err("must refuse");
        assert_eq!(
            err.to_string(),
            "invalid modifier 'C' at position 5 in filter rule: hide,C keep"
        );
    }

    #[test]
    fn a_valid_modifier_run_after_a_comma_stays_accepted() {
        // NON-VACUITY for the refusals above: the modifier scan must not
        // become a blanket comma ban. MEASURED against rsync 3.5.1, all rc 0:
        //   filter = hide, keep    (empty modifier run)
        //   filter = hide,p keep   (perishable)
        //   filter = hide,x keep   (xattr)
        //   filter = hide,/ keep   (abs-path)
        // upstream drops the hide at add time and serves everything; oc's
        // `Ok(None)` drop is the same observable.
        for token in ["hide, keep", "hide,p keep", "hide,x keep", "hide,/ keep"] {
            assert!(is_skipped(token), "{token}");
        }
        // `r`/`s`/`C` stay legal where no side is pre-named. MEASURED:
        // `filter = exclude,r keep` is accepted (rc 0) and upstream keeps the
        // rule side-blind, excluding `keep`.
        //
        // ⚠ This assertion previously read `"r keep"` - the modifier run glued
        // into the pattern text, which matches no file at all - and was pinned
        // as a known divergence pending the run/pattern split. That split is
        // this change; the pattern is now what follows the ONE separator
        // upstream consumes (`if (*s) s++`, exclude.c:1444-1445).
        let rule = accepted_rule("exclude,r keep");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "keep");
    }

    /// ARM 1: a one-character side prefix is the keyword it abbreviates.
    ///
    /// upstream: `parse_rule_tok`'s `default:` arm (`exclude.c:1325-1329`)
    /// takes ANY single character as `ch`, and the second switch
    /// (`exclude.c:1345-1358`) gives `H`/`S` FILTRULE_SENDER_SIDE and
    /// `P`/`R` FILTRULE_RECEIVER_SIDE - exactly what `hide`/`show` and
    /// `protect`/`risk` set. oc recognised NEITHER character, so all four fell
    /// through to the bare-pattern arm and became a literal exclude of e.g.
    /// `P bar`, a pattern no file can match.
    ///
    /// ⚠ NON-VACUITY: `P` is the discriminating one, because the daemon list
    /// keeps receiver-side rules and matches them SIDE-BLIND (see
    /// `build_prefixed_rule`). MEASURED against rsync 3.5.0, module holding
    /// BAIT `bar` and CONTROL `ctl`:
    ///   filter = P bar  -> list rc 0 serving foo,keep,ctl (bar HIDDEN);
    ///                      push rc 23, `bar` refused, ctl written
    /// oc served `bar` in both directions. `H`/`S` are the opposite arm - they
    /// are DROPPED at add time - so their own served set cannot discriminate;
    /// the `R bar - b*` and `S bar - b*` cells below do it instead.
    #[test]
    fn a_short_side_prefix_is_the_keyword_it_abbreviates() {
        let rule = accepted_rule("P bar");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "bar");
        assert_eq!(accepted_rule("protect bar").pattern, rule.pattern);

        let rule = accepted_rule("R keep");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rule.pattern, "keep");

        // `H`/`S` name the SENDER side, which the daemon parse drops at add
        // time because `am_sender` is still 0 (exclude.c:279-285). MEASURED:
        // `filter = H bar` and `filter = S bar` serve every file, and
        // `filter = H bar - b*` hides `bar` through the `- b*` rule alone.
        assert!(is_skipped("H bar"), "H");
        assert!(is_skipped("S bar"), "S");
        assert!(is_skipped("hide bar"), "hide control");

        // The `_` terminator reaches the same arm.
        assert_eq!(accepted_rule("P_bar").pattern, "bar");
    }

    /// ⚠ FLIPPED from `an_uppercase_bare_word_is_still_a_literal_pattern`, whose
    /// own note said refusing these "would be upstream-correct ... but it is the
    /// bare-word change, not this one". This is that change.
    ///
    /// Each word is a side rule character followed by an invalid modifier, which
    /// `exclude.c:1371-1380` refuses. MEASURED per spelling, loopback TCP:
    /// upstream rc 5 and oc rc 0 for all four - and for `Pictures` and `README`
    /// the oc served set was MISSING that very file, so oc was hiding a literal
    /// bare pattern out of a config upstream refuses outright.
    #[test]
    fn an_uppercase_bare_word_in_rule_position_is_refused() {
        for token in ["Pictures", "README", "Series7", "Home"] {
            assert!(filter_token(token).is_err(), "{token} must be refused");
        }
    }

    /// ARM 2: a modifier run after a SHORT prefix is accepted, with or
    /// without the comma.
    ///
    /// upstream: `default:` leaves `s` ON the rule character (or on the `,`
    /// after it), so the scan's first `*++s` (`exclude.c:1365`) reads the very
    /// next byte as a modifier. oc refused every such spelling.
    ///
    /// ⚠ NON-VACUITY: these are cells upstream ACCEPTS, so the pin is that the
    /// BAIT is hidden and the CONTROL is served - not merely that nothing
    /// errors. MEASURED against rsync 3.5.0:
    ///   filter = -p foo   -> list rc 0 serving bar,keep,ctl (BAIT `foo` hidden)
    ///   filter = -,p foo  -> identical
    ///   filter = +p foo   -> list rc 0 serving all four (an include alone
    ///                        hides nothing; the pin here is rc 0, not a set)
    ///   filter = -/ keep  -> list rc 0 serving foo,bar,ctl (BAIT `keep` hidden)
    /// oc answered rc 5 - a module REFUSAL - on all four.
    #[test]
    fn a_modifier_run_after_a_short_prefix_is_accepted() {
        let rule = accepted_rule("-p foo");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "foo");

        let rule = accepted_rule("-,p foo");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "foo");

        let rule = accepted_rule("+p foo");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rule.pattern, "foo");

        // `/` presets FILTRULE_ABS_PATH (exclude.c:1392-1394): the rule matches
        // the name below the module root (exclude.c:1022-1027).
        let rule = accepted_rule("-/ keep");
        assert_eq!(rule.pattern, "keep");
        assert!(rule.abs_path, "-/ keep must match the absolute path");

        // A side-naming short prefix takes a modifier run too.
        assert_eq!(accepted_rule("P,p bar").pattern, "bar");
        assert_eq!(accepted_rule("P/ bar").pattern, "bar");
    }

    /// The refusals arm 2 must NOT swallow.
    ///
    /// `-foo` and `-,foo` stay refusals, at upstream's own byte offsets:
    /// `s - *rulestr_ptr` is 1 without the comma and 2 with it, because
    /// `if (s[1] == ',') s++` consumed the comma as part of the prefix.
    /// MEASURED: both are rc 5 upstream. A bare `-`/`+`/`P` and a modifier run
    /// that never reaches a pattern (`-p`, `P,`) are the empty-pattern refusal
    /// instead (`exclude.c:1474-1476`), also rc 5 upstream.
    #[test]
    fn a_short_prefix_with_an_invalid_modifier_is_still_refused() {
        for (token, msg) in [
            (
                "-foo",
                "invalid modifier 'f' at position 1 in filter rule: -foo",
            ),
            (
                "-,foo",
                "invalid modifier 'f' at position 2 in filter rule: -,foo",
            ),
            (
                "-p!e foo",
                "invalid modifier 'e' at position 3 in filter rule: -p!e foo",
            ),
        ] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(err.to_string(), msg, "{token}");
        }
        for token in ["-", "+", "P", "-p", "P,"] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(
                err.to_string(),
                format!("unexpected end of filter rule: {token}"),
                "{token}"
            );
        }
    }

    /// A side modifier on a prefix that ALREADY names a side is refused.
    ///
    /// upstream: `prefix_specifies_side` gates `r`, `s` (`exclude.c:1424-1425`, `:1429-1430`)
    /// and `C` (`exclude.c:1403-1404`). MEASURED: `filter = P,r bar` and
    /// `filter = hide,r keep` are both rc 5 upstream.
    ///
    /// ⚠ The `P,r bar` cell is why the failed-scan fall-through checks for a
    /// leading `,`: a comma TERMINATES the prefix, so there is no bare word to
    /// fall back to, and taking the fall-through served a module upstream
    /// refuses.
    #[test]
    fn a_side_modifier_on_a_side_naming_prefix_is_refused() {
        for (token, msg) in [
            (
                "P,r bar",
                "invalid modifier 'r' at position 2 in filter rule: P,r bar",
            ),
            (
                "hide,r keep",
                "invalid modifier 'r' at position 5 in filter rule: hide,r keep",
            ),
            (
                "S,s bar",
                "invalid modifier 's' at position 2 in filter rule: S,s bar",
            ),
        ] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(err.to_string(), msg, "{token}");
        }
    }

    /// ARM 3: the modifier run is not part of the pattern.
    ///
    /// upstream consumes the run, then ONE separator (`if (*s) s++`,
    /// `exclude.c:1444-1445`), and the PATTERN is what is left. oc glued the
    /// whole remainder in, so `exclude,r keep` became an exclude of the literal
    /// text `r keep` - a pattern no file matches.
    ///
    /// ⚠ NON-VACUITY: `keep` is the BAIT and `foo`/`bar`/`ctl` the controls.
    /// MEASURED against rsync 3.5.0:
    ///   filter = exclude,r keep  -> list rc 0 serving foo,bar,ctl; push rc 23
    ///                               with `keep` refused    (BAIT hidden)
    ///   filter = exclude,p keep  -> same
    ///   filter = exclude,/ keep  -> same
    ///   filter = exclude,rp keep -> same
    /// oc served `keep` on every one of them.
    #[test]
    fn a_comma_modifier_run_is_not_part_of_the_pattern() {
        for token in [
            "exclude,r keep",
            "exclude,p keep",
            "exclude,rp keep",
            "exclude, keep",
        ] {
            let rule = accepted_rule(token);
            assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
            assert_eq!(rule.pattern, "keep", "{token}");
        }
        let rule = accepted_rule("exclude,/ keep");
        assert_eq!(rule.pattern, "keep");
        assert!(rule.abs_path, "exclude,/ keep must match the absolute path");
    }

    /// The `s` modifier is the add-time DROP, and `r` is not.
    ///
    /// upstream: `add_rule` drops a rule whose sides equal
    /// `am_sender ? RECEIVER : SENDER` (`exclude.c:279-285`), and the daemon
    /// parse runs with `am_sender == 0` whatever the transfer later does.
    ///
    /// ⚠ This is the CONTROL for the row above, and it is the pair that makes
    /// the split observable rather than cosmetic: with the modifier glued into
    /// the pattern BOTH tokens served `keep`. MEASURED:
    ///   filter = exclude,s keep -> serves all four, BOTH directions
    ///   filter = exclude,r keep -> hides `keep`, BOTH directions
    #[test]
    fn the_sender_side_modifier_drops_the_rule_and_the_receiver_one_keeps_it() {
        assert!(is_skipped("exclude,s keep"), "s drops");
        assert!(is_skipped("-,s keep"), "s drops on a short prefix too");
        assert_eq!(accepted_rule("exclude,r keep").pattern, "keep");
    }

    /// `!` and `x` are ACCEPTED by upstream and carried on the rule.
    ///
    /// `x` makes an xattr-name rule, which never matches a file name, and `!`
    /// negates the match. MEASURED against rsync 3.5.0, both directions:
    ///   filter = exclude,x keep -> rc 0, ALL FOUR served
    ///   filter = exclude,! keep -> rc 0, ONLY `keep` served
    /// Both reach the daemon's matchers through the same rule flags a client's
    /// rules carry.
    #[test]
    fn the_negate_and_xattr_modifiers_are_carried_on_the_rule() {
        for token in ["exclude,x keep", "-x keep"] {
            assert!(accepted_rule(token).xattr_only, "{token}");
        }
        for token in ["exclude,! keep", "-,! keep", "-! keep"] {
            let rule = accepted_rule(token);
            assert!(rule.negate, "{token}");
            assert_eq!(rule.pattern, "keep", "{token}");
        }
    }

    #[test]
    fn parse_daemon_filter_token_include_keyword() {
        let rule = accepted_rule("include *.rs");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rule.pattern, "*.rs");
    }

    /// `hide`/`show` are dropped when the daemon list is BUILT, not kept for a
    /// match-time side test: `add_rule` frees a sender-side rule under
    /// XFLG_ABS_IF_SLASH with `am_sender` still 0 (exclude.c:279-285;
    /// clientserver.c:973 parses the directives 227 lines before
    /// parse_arguments at :1200 can set `am_sender`).
    ///
    /// MEASURED against rsync 3.5.1: `filter = hide bar` on a module holding
    /// `bar` + `keep` serves BOTH files upstream; oc served only `keep` while
    /// it kept the rule and applied it at match time.
    #[test]
    fn parse_daemon_filter_token_hide_keyword_dropped_at_add_time() {
        assert!(is_skipped("hide *.secret"));
    }

    #[test]
    fn parse_daemon_filter_token_show_keyword_dropped_at_add_time() {
        assert!(is_skipped("show *.pub"));
    }

    /// `protect`/`risk` are KEPT and side-BLIND. upstream keeps a
    /// receiver-side rule at add time (exclude.c:279-285 drops only the
    /// sender side) and never side-tests the daemon list at match time - the
    /// only match-time side mechanism, `elide` (exclude.c:1010), is armed
    /// exclusively by `send_rules` (exclude.c:1932) and the daemon list is
    /// never transmitted.
    ///
    /// MEASURED against rsync 3.5.0: `filter = protect bar` HIDES `bar` from
    /// a pulling client's listing - a receiver-side rule enforced while the
    /// daemon is the SENDER. Copying the receiver-side bit onto the wire rule
    /// made oc's match-time DecisionContext skip it there and serve the file
    /// the operator wrote the rule to protect.
    #[test]
    fn parse_daemon_filter_token_protect_keyword_is_side_blind() {
        let rule = accepted_rule("protect *.conf");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "*.conf");
        assert!(!rule.sender_side);
        assert!(!rule.receiver_side);
    }

    #[test]
    fn parse_daemon_filter_token_risk_keyword_is_side_blind() {
        let rule = accepted_rule("risk *.tmp");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rule.pattern, "*.tmp");
        assert!(!rule.sender_side);
        assert!(!rule.receiver_side);
    }

    /// upstream: exclude.c:1542-1551 - a clear empties the list as it is
    /// parsed, so no clear rule survives.
    #[test]
    fn parse_daemon_filter_token_clear_keyword() {
        assert!(is_skipped("clear"));
        assert!(filter_directive_rules("- foo clear").unwrap().is_empty());
    }

    /// Both spellings of a per-directory merge produce a `DirMerge` rule whose
    /// pattern is the merge FILENAME, verbatim.
    ///
    /// upstream: `exclude.c:1331-1338` - `case ':'` sets FILTRULE_PERDIR_MERGE
    /// and falls through to `case '.'` for FILTRULE_MERGE_FILE;
    /// `exclude.c:1294-1295` maps the `dir-merge` keyword onto `:`.
    ///
    /// ⚠ `rule_type` is the load-bearing assertion, not the pattern text. A
    /// parser that produced an EXCLUDE whose pattern happened to be
    /// `.rsync-filter` would satisfy every served-file expectation of a module
    /// that has no file by that name, so asserting only the pattern cannot tell
    /// a real per-directory merge from a mangled exclude.
    #[test]
    fn a_dir_merge_token_produces_a_dir_merge_rule() {
        for token in [": .rsync-filter", "dir-merge .rsync-filter"] {
            let rule = accepted_rule(token);
            assert_eq!(
                rule.rule_type,
                protocol::filters::RuleType::DirMerge,
                "{token} must be a per-directory merge, not an include/exclude"
            );
            assert_eq!(rule.pattern, ".rsync-filter", "{token}");
            // A merge FILENAME is not a match pattern: upstream's
            // ABS_PATH-from-slash branch skips FILTRULE_MERGE_FILE rules
            // (exclude.c:297-300), so only the `/` MODIFIER anchors one.
            assert!(!rule.anchored, "{token}");
            assert!(!rule.directory_only, "{token}");
        }
    }

    /// The merge FILENAME escapes `build_pattern_rule`'s pattern rewrites.
    ///
    /// upstream: `add_rule`'s ABS_PATH-from-slash branch tests
    /// `!(rule->rflags & (FILTRULE_ABS_PATH | FILTRULE_MERGE_FILE))`
    /// (exclude.c:297-300) and XFLG_DIR2WILD3 applies only to a directory-only
    /// EXCLUDE (exclude.c:309-310), so neither rewrite can reach a merge rule.
    /// Routing a merge token through that helper would turn
    /// `: sub/.rsync-filter` into an anchored rule and `: rules/` into
    /// `rules/***`, and `setup_merge_file` would then look for a file that does
    /// not exist.
    #[test]
    fn a_dir_merge_filename_is_not_rewritten_as_a_pattern() {
        let nested = accepted_rule(": sub/.rsync-filter");
        assert_eq!(nested.rule_type, protocol::filters::RuleType::DirMerge);
        assert!(nested.pattern.to_string_lossy().ends_with(".rsync-filter"));
        assert!(
            !nested.anchored,
            "an embedded slash in a merge filename sets nothing"
        );
    }

    /// Every modifier upstream's grammar accepts on a `:` rule, and where each
    /// one lands on the wire rule.
    ///
    /// upstream: the merge-gated arms of the modifier switch - `-`/`+`
    /// (exclude.c:1381-1391), `/` (:1392-1394), `e` (:1411-1414), `n`
    /// (:1415-1418), `p` (:1421-1423), `r` (:1424-1427), `w` (:1433-1436), `C`
    /// (:1395-1403).
    #[test]
    fn dir_merge_modifiers_map_onto_the_wire_rule() {
        /// Reads back the one flag the token under test is expected to set.
        type ModifierSet = fn(&FilterRuleWireFormat) -> bool;

        let cases: &[(&str, ModifierSet)] = &[
            (":n .filt", |r| r.no_inherit),
            (":w .filt", |r| r.word_split),
            (":p .filt", |r| r.perishable),
            (":r .filt", |r| r.receiver_side),
            (":C .filt", |r| r.cvs_exclude),
            (":/ .filt", |r| r.anchored),
            (":- .filt", |r| r.no_prefixes && !r.no_prefixes_include),
            (":+ .filt", |r| r.no_prefixes && r.no_prefixes_include),
        ];
        for (token, holds) in cases {
            let rule = accepted_rule(token);
            assert_eq!(
                rule.rule_type,
                protocol::filters::RuleType::DirMerge,
                "{token}"
            );
            assert_eq!(rule.pattern, ".filt", "{token}");
            assert!(holds(&rule), "{token} did not set its modifier flag");
        }
    }

    /// `:s` is dropped at ADD time, not carried as a sender-side rule.
    ///
    /// upstream: `add_rule` drops a rule whose side flags equal
    /// `am_sender ? FILTRULE_RECEIVER_SIDE : FILTRULE_SENDER_SIDE`
    /// (exclude.c:279-285). Every daemon module directive passes
    /// XFLG_ABS_IF_SLASH (clientserver.c:973-992) and parses before
    /// `parse_arguments` runs, so `am_sender` is still its static 0 whatever
    /// role the transfer later takes - the same drop `hide`/`show` and the `s`
    /// modifier already take on a non-merge rule.
    ///
    /// SOURCE-DERIVED for the `:s` spelling specifically: the 12-cell daemon
    /// harness was not re-run for it. The mechanism is the one already measured
    /// for `exclude,s` and `hide`, which share this code path.
    #[test]
    fn a_sender_side_dir_merge_is_dropped_at_add_time() {
        assert!(is_skipped(":s .rsync-filter"));
        assert!(is_skipped("dir-merge,s .rsync-filter"));
    }

    /// A `:` whose modifier run is invalid REFUSES; it does not fall through to
    /// a bare-word exclude.
    ///
    /// upstream: the modifier loop sends any unrecognised byte to `invalid:`,
    /// which reports `"invalid modifier '%c' at position %d"` and exits
    /// RERR_SYNTAX (exclude.c:1370-1379). `:` therefore joins the `+`/`-` class
    /// rather than the `P R S H` class that competes with bare words - there is
    /// no plausible bare pattern beginning with `:`.
    ///
    /// `!` is the one character the merge half CLOSES: it is NEGATE on a plain
    /// rule but `goto invalid` on a merge rule, because "negation really goes
    /// with the pattern, so it isn't useful as a merge-file default"
    /// (exclude.c:1404-1410).
    #[test]
    fn an_invalid_dir_merge_modifier_is_refused_not_served() {
        for (token, msg) in [
            (
                ":g .filt",
                "invalid modifier 'g' at position 1 in filter rule: :g .filt",
            ),
            (
                ":! .filt",
                "invalid modifier '!' at position 1 in filter rule: :! .filt",
            ),
        ] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(err.to_string(), msg, "{token}");
        }
        // A patternless merge rule is the same refusal every other prefix gets
        // (exclude.c:1474-1476).
        assert!(filter_token(":").is_err());
        assert!(filter_token("dir-merge").is_err());
    }

    /// The merge-only modifiers stay REFUSED on a non-merge rule.
    ///
    /// upstream: `-`/`+`, `e`, `n` and `w` all `goto invalid` unless
    /// FILTRULE_MERGE_FILE is set (exclude.c:1381-1391, :1411-1418, :1433-1436).
    /// Opening them for `:` must not open them for `-`/`exclude`, or the daemon
    /// would serve a module upstream refuses.
    #[test]
    fn merge_only_modifiers_are_still_invalid_on_a_plain_rule() {
        for token in ["-,e keep", "-,n keep", "-,w keep", "exclude,e keep"] {
            assert!(
                filter_token(token).is_err(),
                "{token} must stay refused on a non-merge rule"
            );
        }
    }

    /// A leading `.` in RULE position is REFUSED; in PATTERN position it is text.
    ///
    /// ⚠ THIS ASSERTION WAS FLIPPED, exactly as its predecessor instructed. It
    /// used to read `accepted_rule(".git")` and pin a literal exclude, under a
    /// note calling itself "a KNOWN DIVERGENCE, NOT FIDELITY ... must be
    /// FLIPPED, not deleted, when that arm lands".
    ///
    /// Upstream refuses `filter = .git` - `.` is a rule character and `g` is
    /// then an invalid modifier (`exclude.c:1370-1379`). MEASURED rc 5.
    ///
    /// The neighbouring spelling is unaffected: `- .git` is ONE rule whose
    /// pattern is `.git`, rc 0 on both, because the `.` is pattern text there.
    /// MEASURED `filter = - foo .git`: rc 5 upstream, rc 0 before (every file
    /// served), rc 5 now - the positional walk is what puts that `.git` in rule
    /// position instead of gluing it onto `foo`.
    #[test]
    fn a_leading_dot_token_in_rule_position_is_refused() {
        assert!(
            filter_token(".git").is_err(),
            "`.git` in rule position must be refused"
        );

        let prefixed = accepted_rule("- .git");
        assert_eq!(prefixed.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(prefixed.pattern, ".git");
    }

    /// Recognising `:` as a rule PREFIX must not make it a token BOUNDARY.
    ///
    /// The two are separate mechanisms: the rule parser decides what a token
    /// that ALREADY begins a rule means, while the word-split walk decides
    /// where a new token starts. Upstream keeps them separate - `parse_rule_tok`
    /// dispatches on the first character of a rule it has already been handed
    /// (exclude.c:1325-1338), and the word-split loop is what hands rules over.
    ///
    /// If `:` became an opener, `filter = - :foo` would split into a patternless
    /// `-` plus a `:foo` rule and the `-` would be refused
    /// (`exclude.c:1474-1476`), turning a config upstream serves into an error.
    /// The `.` spelling is the same hazard and the reason `.` is not an opener
    /// either.
    ///
    /// MEASURED against rsync 3.5.0, module holding `.git`, `:foo`, `keep.txt`:
    ///
    /// ```text
    /// filter = - .git     rc 0, serves `:foo` + `keep.txt`
    /// filter = - :foo     rc 0, serves `.git` + `keep.txt`
    /// ```
    ///
    /// oc matches on both, before AND after the `:` prefix arm - the pattern
    /// text is untouched.
    #[test]
    fn a_colon_in_pattern_text_is_not_a_token_boundary() {
        let rule = accepted_rule("- :foo");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(
            rule.pattern, ":foo",
            "`:` after a prefix is PATTERN text, not a second rule"
        );
    }

    #[test]
    fn a_clear_with_a_comma_joined_trailer_is_refused() {
        // upstream: `clear` maps to `!`, the modifier scan is SKIPPED
        // (`while (ch != '!' && ...)`, exclude.c:1365), and the trailing-text
        // check after it refuses any non-empty remainder (exclude.c:1467-1470).
        //
        // MEASURED against rsync 3.5.0 (module foo+keep+bar, 3.5.0 client):
        //   filter = - foo clear,- keep -> rc 5 "'!' rule has trailing characters: clear,- keep"
        //   filter = clear,x            -> rc 5 "'!' rule has trailing characters: clear,x"
        //   filter = clear_             -> rc 5 "'!' rule has trailing characters: clear_"
        // On the first cell oc built the clear, WIPED the operator's `- foo`
        // exclude, and served every file of a module upstream refuses.
        for (token, msg) in [
            (
                "clear,- keep",
                "'!' rule has trailing characters: clear,- keep",
            ),
            ("clear,x", "'!' rule has trailing characters: clear,x"),
            ("clear_", "'!' rule has trailing characters: clear_"),
        ] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(err.to_string(), msg, "{token}");
        }
    }

    #[test]
    fn a_clear_with_a_bare_comma_stays_a_clear_rule() {
        // NON-VACUITY for the trailer refusal: `clear,` is upstream-VALID -
        // `rule_strcmp` leaves `s` on the comma and `if (*s) s++`
        // (exclude.c:1444-1445) consumes it, ending the token at `len == 0`.
        // MEASURED: `filter = - foo clear,` is rc 0 with every file served.
        assert!(filter_directive_rules("- foo clear,").unwrap().is_empty());
        // The FOLLOWING word is upstream's next rule, not this rule's trailer:
        // `filter = clear P keep` is a clear plus a `P keep` protect.
        let rule = accepted_rule("clear P keep");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "keep");
    }

    /// ⚠ FLIPPED: `excluder` used to become a literal pattern. `rule_strcmp`
    /// returning NULL does not demote the word to a pattern - upstream assigns
    /// `s = RULE_STRCMP(...)` unconditionally, so a miss leaves `ch == 0` and
    /// reaches `filter_rule_err("Unknown filter rule")` (`exclude.c:1363`).
    ///
    /// MEASURED: `filter = excluder *.tmp` is rc 5 upstream, was rc 0 in oc.
    /// The keyword test itself is unchanged and still non-partial, which the
    /// `exclude` control below pins.
    #[test]
    fn parse_daemon_filter_token_keyword_not_partial_match() {
        assert!(
            filter_token("excluder").is_err(),
            "`excluder` is not the `exclude` keyword"
        );
        // NON-VACUITY CONTROL: the real keyword still parses, so the refusal
        // above is about the TERMINATOR and not about keywords in general.
        let rule = accepted_rule("exclude *.tmp");
        assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rule.pattern, "*.tmp");
    }

    #[test]
    fn a_patternless_keyword_is_refused() {
        // FLIPPED from `parse_daemon_filter_token_keyword_empty_pattern_returns_none`,
        // which pinned the fail-open: a keyword that never reaches a pattern
        // was silently skipped and the module served. upstream refuses it -
        // `else if (!len && !CVS_IGNORE)` (exclude.c:1474-1476).
        //
        // MEASURED against rsync 3.5.0 (module foo+keep+bar, 3.5.0 client):
        //   filter = - foo hide  -> rc 5 "unexpected end of filter rule: hide"
        //   filter = exclude     -> rc 5 "unexpected end of filter rule: exclude"
        //   filter = protect     -> rc 5 "unexpected end of filter rule: protect"
        //   filter = hide,       -> rc 5 "unexpected end of filter rule: hide,"
        // On the first cell oc served `keep` AND `bar` with `foo` silently
        // hidden - a successful-looking transfer of a module upstream refuses
        // to serve at all.
        for token in ["hide", "exclude", "include", "protect", "hide,"] {
            let err = filter_token(token).expect_err("must refuse");
            assert_eq!(
                err.to_string(),
                format!("unexpected end of filter rule: {token}"),
                "{token:?}"
            );
        }
        // The old pin's second row, kept refusing: a keyword whose "pattern"
        // is only whitespace. (Real tokens are trimmed by the splitter; this
        // spelling reaches the parser only through direct calls.)
        let err = filter_token("include ").expect_err("must refuse");
        assert!(
            err.to_string().starts_with("unexpected end of filter rule"),
            "{err}"
        );
    }

    // Separator-less rule prefixes. Upstream's `parse_rule_tok` reads the
    // rule character, then scans MODIFIER characters up to the first space
    // and refuses any byte that is not a known modifier
    // (`exclude.c:1365-1380`), so `-foo` refuses on `f`.
    //
    // MEASURED against the real rsync 3.5.0 binary, oc's daemon serving the
    // same module against the same client: upstream exits 5 and serves
    // nothing; oc exited 0, served the module, and silently applied the rule.

    #[test]
    fn a_minus_prefix_without_a_separator_is_refused() {
        // The severe row: oc SILENTLY EXCLUDED `foo` from a module that
        // upstream refuses to serve at all, so the operator saw a successful
        // transfer with a file missing from it.
        //
        // The message names the offending BYTE and its offset, as upstream's
        // modifier arm does - a bare "invalid rule" would not tell an
        // operator which character of their config is wrong.
        let err = filter_token("-foo").expect_err("must refuse");
        assert_eq!(
            err.to_string(),
            "invalid modifier 'f' at position 1 in filter rule: -foo"
        );
    }

    #[test]
    fn a_plus_prefix_without_a_separator_is_refused() {
        let err = filter_token("+foo").expect_err("must refuse");
        assert_eq!(
            err.to_string(),
            "invalid modifier 'f' at position 1 in filter rule: +foo"
        );
    }

    #[test]
    fn a_bang_carrying_a_pattern_is_refused() {
        // `!` takes no pattern. oc fell through to the bare-pattern arm, so
        // `!name` became an exclude of `name` and the module was served.
        //
        // ⚠ This reports the TRAILING-CHARACTERS text, not the modifier text:
        // upstream's modifier scan is `while (ch != '!' && ...)` and so never
        // runs for `!`. The two arms are distinct, and asserting the wrong
        // one here would pin a message upstream cannot produce for this token.
        let err = filter_token("!name").expect_err("must refuse");
        assert_eq!(err.to_string(), "'!' rule has trailing characters: !name");
    }

    #[test]
    fn a_bare_bang_is_the_clear_rule() {
        // WAS `a_bare_bang_keeps_its_existing_behaviour`, which pinned the
        // divergence as a scope boundary: a bare `!` reached the bare-pattern
        // arm and became an EXCLUDE of the literal pattern `!`.
        //
        // MEASURED against a real rsync 3.5.0 daemon over loopback TCP, module
        // holding `bait` + `keep` + `ctl` and a file literally named `!`:
        // `filter = !` serves every one of them, `!` included. oc hid the file
        // named `!` - a planted bait the wrong rule matched exactly.
        assert!(is_skipped("!"));
        assert!(filter_directive_rules("- bait !").unwrap().is_empty());
    }

    #[test]
    fn the_bang_comma_spelling_is_the_clear_rule() {
        // The `,` is consumed as part of the prefix (`if (s[1] == ',') s++`,
        // exclude.c:1327-1328), so `!,` reaches the trailing-characters check
        // with `len == 0` and clears. MEASURED: `filter = !,` is rc 0 upstream
        // with every file served; oc REFUSED the module, because the guard this
        // replaced fired on any token longer than one byte.
        assert!(is_skipped("!,"));
        assert!(filter_directive_rules("- bait !,").unwrap().is_empty());
    }

    /// A module whose `filter` parameter is `value`, rooted at `root`.
    fn filter_module(root: &Path, value: &str) -> ModuleRuntime {
        ModuleRuntime::from(ModuleDefinition {
            path: root.to_path_buf(),
            filter: vec![value.to_string()],
            ..Default::default()
        })
    }

    /// The rules `filter = <value>` builds, or the refusal it earns.
    fn filter_rules(
        root: &Path,
        value: &str,
    ) -> Result<Vec<FilterRuleWireFormat>, ModuleFilterRefusal> {
        build_daemon_filter_rules(&filter_module(root, value))
    }

    /// The patterns of the rules `filter = <value>` builds, refusal fatal.
    fn filter_patterns(root: &Path, value: &str) -> Vec<String> {
        filter_rules(root, value)
            .expect("filter refused")
            .into_iter()
            .map(|rule| rule.pattern.to_string_lossy().into_owned())
            .collect()
    }

    /// Spells `path` the way a daemon parameter spells one: `/`-separated.
    ///
    /// `Path::display()` would emit the host separator, and a daemon filter path
    /// has exactly one separator - upstream's `parse_merge_name` finds the
    /// basename by scanning back to the last `/` (exclude.c:1568-1569) and oc mirrors
    /// that, so a backslash-spelled path hides the basename from the `e`
    /// modifier. Only the host separator is rewritten, never a byte that could
    /// be part of a legitimate name.
    ///
    /// Every test that puts a temp-dir path into a filter directive spells it
    /// through here. On Windows `dir.join(..)` yields backslashes, and a
    /// directive spelled that way behaves differently from the same directive
    /// on Unix - which is a property of the fixture, not of the daemon.
    fn daemon_filter_path(path: &Path) -> String {
        path.to_str()
            .expect("utf-8 merge path")
            .replace(std::path::MAIN_SEPARATOR, "/")
    }

    /// Writes a merge file under `dir` and returns its daemon-spelled path.
    fn merge_file(dir: &Path, name: &str, content: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, content).expect("write merge file");
        daemon_filter_path(&path)
    }

    #[test]
    fn a_merge_token_expands_to_the_named_files_rules() {
        // ROW A's red arm. MEASURED against a real rsync 3.5.1 daemon over
        // loopback TCP, module holding `bait` + `keep` + `ctl` and a merge file
        // holding `- bait`: upstream hides `bait` and serves the other two. oc
        // built ONE rule - an exclude of the literal pattern `merge <path>` -
        // which matches no file at all, so every file the operator's merge file
        // named was served.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        let rules = filter_rules(dir.path(), &format!("merge {path}")).expect("merge refused");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[0].pattern, "bait");
    }

    #[test]
    fn the_dot_spelling_expands_the_same_file() {
        // upstream: `merge` is a pure alias for `.` (exclude.c:1310-1311).
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!(". {path}")),
            vec!["bait".to_string()]
        );
    }

    #[test]
    fn a_merge_keeps_the_rules_around_it_and_their_order() {
        // upstream splices the file's rules in at the merge rule's own
        // position (exclude.c:1583-1590). MEASURED: `filter = - ctl merge FILE`
        // over a merge file holding `- bait` hides BOTH.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("- ctl merge {path} - keep")),
            vec!["ctl".to_string(), "bait".to_string(), "keep".to_string()]
        );
    }

    #[test]
    fn a_merge_file_carries_the_full_rule_grammar() {
        // Records are parsed as rules, not as bare patterns: a leading `+` is
        // an include and a `;`/`#` record is a comment (`exclude.c:1826`).
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "# note\n; note\n\n+ keep\n- *\n");
        let rules = filter_rules(dir.path(), &format!("merge {path}")).expect("merge refused");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[0].pattern, "keep");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "*");
    }

    #[test]
    fn a_bang_record_inside_a_merge_file_clears_the_list() {
        // MEASURED: a merge file holding `- bait`, `!`, `- ctl` serves `bait`
        // and hides `ctl` - the clear reaches the SAME list the daemon
        // directive builds.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n!\n- ctl\n");
        let rules = filter_rules(dir.path(), &format!("merge {path}")).expect("merge refused");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "ctl");
    }

    #[test]
    fn a_merge_files_sender_side_rule_is_kept() {
        // The add-time side drop needs XFLG_ABS_IF_SLASH (exclude.c:279-285),
        // which a merge file's records do not carry. MEASURED: `filter = H bait`
        // SERVES `bait`, while a merge file holding `H bait` HIDES it.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "H bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge {path}")),
            vec!["bait".to_string()]
        );
        // The non-vacuity companion: the same rule written as the DIRECTIVE is
        // still dropped, so this cell is about the merge context, not about
        // `H` having stopped being sender-side.
        assert!(filter_patterns(dir.path(), "H bait").is_empty());
    }

    #[test]
    fn a_merge_file_pattern_is_not_slash_anchored_or_wild3_suffixed() {
        // Both transformations are gated on the daemon directive's xflags
        // (exclude.c:297-306, :308-314). MEASURED: a merge file holding
        // `- sub/f` hides `sub/f` AND `deep/sub/f`.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- sub/f\n- d/\n");
        let rules = filter_rules(dir.path(), &format!("merge {path}")).expect("merge refused");
        assert!(!rules[0].anchored, "an embedded slash must not anchor");
        assert!(
            !rules[0].abs_path,
            "a merge file passes no XFLG_ABS_IF_SLASH"
        );
        assert_eq!(rules[1].pattern, "d", "no /*** suffix in a merge file");
        assert!(rules[1].directory_only);
        // Non-vacuity: the DIRECTIVE spelling sets the abs-path flag and the
        // /*** suffix. The flag judges the module-relative path
        // (exclude.c:1022-1027) but anchors nothing: only a leading `/` does
        // (exclude.c:1041-1044), so `sub/f` still matches at every depth.
        let direct = filter_rules(dir.path(), "- sub/f - d/").expect("directive refused");
        assert!(direct[0].abs_path);
        assert!(!direct[0].anchored, "an embedded slash must not anchor");
        assert_eq!(direct[0].pattern, "sub/f");
        assert_eq!(direct[1].pattern, "d/***");
    }

    #[test]
    fn a_merge_file_pattern_keeps_its_trailing_whitespace() {
        // upstream takes `strlen(s)` for a line-parsed rule (exclude.c:1465).
        // MEASURED: a merge file holding `- bait ` over a module holding `bait`
        // SERVES `bait`.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait \n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge {path}")),
            vec!["bait ".to_string()]
        );
    }

    #[test]
    fn a_merge_file_that_cannot_be_read_refuses_the_module() {
        // XFLG_FATAL_ERRORS (exclude.c:1732-1737). MEASURED: rc 5 upstream,
        // where oc served the module with the operator's rules silently absent.
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("nosuch").display().to_string();
        let err = filter_rules(dir.path(), &format!("merge {missing}")).expect_err("must refuse");
        assert!(
            err.to_string().contains("failed to open exclude file"),
            "unexpected refusal: {err}"
        );
    }

    /// The log tells the operator which rules are lost and why. A file that was
    /// opened must not be reported as one that was not: the two have different
    /// remedies.
    ///
    /// upstream: exclude.c parse_filter_file() - the line after `ferror()`. The
    /// contents of `outer` name the last file, so its name is withheld.
    #[cfg(unix)]
    #[test]
    fn a_filter_file_that_opens_and_is_not_read_refuses_the_module() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).expect("mkdir");
        let sub = sub.display().to_string();
        let outer = merge_file(dir.path(), "outer", &format!("merge {sub}\n"));
        let eisdir = io::Error::from_raw_os_error(libc::EISDIR);
        let named = format!(
            "failed to read filter file {sub}: {}",
            logging::upstream_errno_text(&eisdir)
        );
        let withheld =
            format!("failed to read filter file <rule from a file named at {outer} line 1>");
        let merged = filter_rules(dir.path(), &format!("merge {sub}"));
        let listed = exclude_from_file_patterns(Path::new(&sub));
        let nested = filter_rules(dir.path(), &format!("merge {outer}"));
        for (refusal, text) in [
            (merged.expect_err("merge"), &named),
            (listed.expect_err("exclude from"), &named),
            (nested.expect_err("nested"), &withheld),
        ] {
            assert_eq!(&refusal.to_string(), text);
            assert_eq!(refusal.exit_code(), ExitCode::FileIo, "{text}");
        }
    }

    #[test]
    fn a_merge_with_no_name_refuses_the_module() {
        // MEASURED: `filter = merge` and `filter = merge,` are both rc 5,
        // `unexpected end of filter rule`.
        let dir = tempfile::tempdir().expect("temp dir");
        for value in ["merge", "merge,", "."] {
            let err = filter_rules(dir.path(), value).expect_err("must refuse");
            assert_eq!(
                err.to_string(),
                format!("unexpected end of filter rule: {value}")
            );
        }
    }

    #[test]
    fn a_self_naming_merge_file_hits_the_depth_limit() {
        // upstream: exclude.c:1634-1643, fatal under XFLG_FATAL_ERRORS.
        // MEASURED: rc 5 upstream, where oc-base served the module.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("rules").display().to_string();
        let path = merge_file(dir.path(), "rules", &format!("merge {path}\n"));
        let err = filter_rules(dir.path(), &format!("merge {path}")).expect_err("must refuse");
        assert!(
            err.to_string().contains("depth limit"),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn a_relative_merge_name_with_a_slash_resolves_against_the_module() {
        // upstream: parse_merge_name prepends `dirbuf` once the name has a
        // slash (exclude.c:704-746). MEASURED: `filter = merge ./rules` reads
        // the module's own `rules`.
        let dir = tempfile::tempdir().expect("temp dir");
        merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), "merge ./rules"),
            vec!["bait".to_string()]
        );
    }

    #[test]
    fn a_relative_merge_name_without_a_slash_is_not_module_relative() {
        // upstream returns such a name UNCHANGED (exclude.c:704-715), so the
        // open resolves against the daemon's working directory. MEASURED:
        // `filter = merge rules` is rc 5 `failed to open exclude file rules`
        // even with a `rules` file sitting in the module root - which is
        // exactly the fixture this builds.
        let dir = tempfile::tempdir().expect("temp dir");
        merge_file(dir.path(), "rules", "- bait\n");
        let err = filter_rules(dir.path(), "merge rules").expect_err("must refuse");
        assert!(
            err.to_string().contains("failed to open exclude file"),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn the_exclude_self_modifier_hides_the_merge_files_basename() {
        // upstream: exclude.c:1557-1567 - `e` adds an exclude of the merge
        // file's BASENAME before the file is read, and that rule lands in the
        // SAME list `parse_filter_file`'s pre-open gate consults
        // (exclude.c:1654-1679). The file is therefore hidden from the very
        // parse that was about to read it, and `filter = .e FILE` adds the
        // basename exclude and reads NOTHING.
        //
        // MEASURED against a real rsync 3.5.1 daemon (module holding `bait` +
        // `keep`, merge file holding `- bait`): rc 0 with `bait` SERVED and only
        // the merge file itself hidden.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!(".e {path}")),
            vec!["rules".to_string()]
        );
    }

    #[test]
    fn a_merge_file_the_daemon_rules_do_not_hide_is_still_read() {
        // NON-VACUITY COMPANION to the cell above: the gate must fire on the
        // NAME, not on "a merge rule was reached". Rules already in the list
        // that do NOT match the merge file leave it readable.
        //
        // MEASURED: `filter = - keep merge MERGEF` over a merge file holding
        // `- bait` hides BOTH `keep` and `bait` on rsync 3.5.0.
        //
        // ⚠ The `.` spelling of the same value is NOT interchangeable here:
        // `split_filter_tokens` does not open a token on a bare `.`, so
        // `- keep . FILE` becomes ONE exclude of the literal pattern
        // `keep . FILE`. That is a separate, still-open divergence in the
        // TOKENISER, measured against rsync 3.5.1 and deliberately untouched by
        // this gate - which is why this cell uses the keyword spelling.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("- keep merge {path}")),
            vec!["keep".to_string(), "bait".to_string()]
        );
    }

    #[test]
    fn the_first_merge_rule_in_a_module_is_never_gated() {
        // upstream guards the whole block on `if (daemon_filter_list.head)`
        // (exclude.c:1654), so a merge that is the module's FIRST filter rule
        // has no list to be hidden by and is always opened. Without this row a
        // gate that fired unconditionally would still pass the `.e` cell.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge {path}")),
            vec!["bait".to_string()]
        );
    }

    #[test]
    fn a_self_excluded_merge_file_that_does_not_exist_is_not_a_refusal() {
        // The gate returns BEFORE the open, so `XFLG_FATAL_ERRORS` is never
        // reached and an absent file cannot refuse the module
        // (exclude.c:1654-1679 returns as if the file did not exist).
        //
        // MEASURED against rsync 3.5.1: `filter = .e NOSUCHFILE` is rc 0 with
        // every file served, while `filter = merge NOSUCHFILE` is rc 5.
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = daemon_filter_path(&dir.path().join("nosuchfile"));
        assert_eq!(
            filter_patterns(dir.path(), &format!(".e {missing}")),
            vec!["nosuchfile".to_string()]
        );
        // NON-VACUITY: without `e` there is no self-exclude, nothing hides the
        // name, the open happens and it is fatal.
        filter_rules(dir.path(), &format!("merge {missing}")).expect_err("must refuse");
    }

    #[test]
    fn a_rule_after_a_self_excluded_merge_still_lands() {
        // The gate skips the FILE, not the rest of the directive: upstream
        // returns from `parse_filter_file` and `parse_filter_str` carries on
        // with the next token.
        //
        // MEASURED: `filter = .e MERGEF - other` on rsync 3.5.1 hides the merge
        // file and `other`, and serves `bait`.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!(".e {path} - other")),
            vec!["rules".to_string(), "other".to_string()]
        );
    }

    // A backslash is an ordinary filename byte on this platform, which is the
    // only place the rule can be exercised: Windows rejects it in a name, and
    // the daemon refuses to run there at all.
    #[cfg(unix)]
    #[test]
    fn the_exclude_self_basename_does_not_split_on_a_backslash() {
        // upstream: exclude.c:1557-1567 finds the basename with
        // `strrchr(name, '/')` - `/` is the ONLY separator, so a backslash is
        // pattern text. Same rule as the daemon glob expander (util1.c:885).
        // This is what makes `merge_file`'s `/` spelling load-bearing rather
        // than cosmetic: split on the host separator instead and a Windows-
        // spelled path yields no basename at all.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), r"a\b", "- bait\n");
        // The self-exclude is the WHOLE `a\b`, and the pre-open gate then hides
        // the file by that name - so, as with any `e` merge, nothing is read.
        // Split on the host separator instead and the basename would be `b`,
        // which matches neither the file nor this assertion.
        assert_eq!(
            filter_patterns(dir.path(), &format!(".e {path}")),
            vec![r"a\b".to_string()]
        );
    }

    #[test]
    fn a_no_prefix_merge_reads_every_record_as_a_pattern() {
        // upstream: `-`/`+`/`C` set FILTRULE_NO_PREFIXES (exclude.c:1381-1391,
        // :1409-1415). MEASURED: `filter = .- FILE` over a file holding
        // `- bait` serves every file, because the pattern is the whole `- bait`.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!(".- {path}")),
            vec!["- bait".to_string()]
        );
        let bare = merge_file(dir.path(), "bare", "bait\n");
        let included = filter_rules(dir.path(), &format!(".+ {bare}")).expect("merge refused");
        assert_eq!(included[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge,- {path}")),
            vec!["- bait".to_string()]
        );
    }

    #[test]
    fn a_bang_modifier_on_a_merge_rule_is_refused() {
        // upstream: exclude.c:1396-1399 - negation "isn't useful as a
        // merge-file default". MEASURED: rc 5, `invalid modifier '!' at
        // position 1`.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        let err = filter_rules(dir.path(), &format!(".! {path}")).expect_err("must refuse");
        assert!(
            err.to_string()
                .starts_with("invalid modifier '!' at position 1"),
            "unexpected refusal: {err}"
        );
    }

    #[test]
    fn the_w_modifier_word_splits_the_merge_files_records() {
        // upstream: `w` raises `FILTRULE_WORD_SPLIT` (exclude.c:1433-1437), and
        // `parse_filter_file` reads that flag off the merge rule
        // (exclude.c:1621) to change BOTH halves of its record loop: a record
        // ends at any `isspace` (exclude.c:1786-1787) instead of at a newline,
        // and the `word_split ||` disjunct (exclude.c:1826) stops treating a
        // leading `;`/`#` as a comment.
        //
        // `_` is upstream's in-word separator (exclude.c:1218-1227), so
        // `-_bait` is a complete rule inside one whitespace-delimited word.
        // Every word must be one: a merge file has no bare-word fall-through,
        // so a lone `ctl` word is `Unknown filter rule` - which is why BOTH
        // words here carry their own prefix.
        // MEASURED against rsync 3.5.1: `filter = merge,w FILE` over a file
        // holding `-_bait -_ctl` hides `bait` and `ctl`.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "-_bait -_ctl\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge,w {path}")),
            vec!["bait".to_string(), "ctl".to_string()]
        );
        // The `.` spelling carries the same modifier run.
        assert_eq!(
            filter_patterns(dir.path(), &format!(".,w {path}")),
            vec!["bait".to_string(), "ctl".to_string()]
        );
    }

    #[test]
    fn without_w_a_merge_files_line_is_one_record() {
        // NON-VACUITY COMPANION: the split must come from the `w` MODIFIER, not
        // from how oc reads merge files generally. The same file read without
        // `w` is one rule whose pattern is the whole line.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "-_bait -_ctl\n");
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge {path}")),
            vec!["bait -_ctl".to_string()]
        );
    }

    #[test]
    fn a_w_merge_files_word_must_be_a_whole_rule() {
        // A word-split file whose action prefix is separated from its pattern
        // by a SPACE leaves a patternless `-`, which upstream refuses
        // (exclude.c:1474-1476 `unexpected end of filter rule`).
        //
        // MEASURED: `filter = merge,w FILE` over a file holding `- bait` is
        // rc 5 on rsync 3.5.0, while the same file read WITHOUT `w` is rc 0.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait - other\n");
        let err = filter_rules(dir.path(), &format!("merge,w {path}")).expect_err("must refuse");
        assert!(
            err.to_string().contains("unexpected end of filter rule"),
            "unexpected refusal: {err}"
        );
        assert_eq!(
            filter_patterns(dir.path(), &format!("merge {path}")),
            vec!["bait - other".to_string()]
        );
    }

    #[test]
    fn a_w_merge_file_has_no_comments() {
        // upstream: exclude.c:1826 - the comment test is `word_split || (*line
        // != ';' && *line != '#')`, so under `w` a leading `#` is rule text,
        // and a bare word in a merge file is `Unknown filter rule`
        // (exclude.c:1363). The SAME file therefore reads as a comment without
        // `w` and refuses the module with it, which is what makes this cell a
        // discriminator for the comment half rather than for the split half.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "#note\n");
        assert!(filter_patterns(dir.path(), &format!("merge {path}")).is_empty());
        let err = filter_rules(dir.path(), &format!("merge,w {path}")).expect_err("must refuse");
        // MEASURED against rsync 3.5.1: the daemon log reads
        // `Unknown filter rule: <rule from FILE>` - a word-split read has no
        // line count (exclude.c:71-86).
        assert_eq!(
            err.to_string(),
            format!(
                "Unknown filter rule: <rule from {}>",
                dir.path().join("rules").display()
            )
        );
    }

    #[test]
    fn the_inert_merge_modifiers_still_merge() {
        // MEASURED: `.n`, `.p`, `.x`, `.s`, `.r` and `./` are each rc 0 with
        // `bait` hidden - indistinguishable from a plain merge on this list.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "- bait\n");
        for modifier in ["n", "p", "x", "s", "r", "/"] {
            assert_eq!(
                filter_patterns(dir.path(), &format!(".{modifier} {path}")),
                vec!["bait".to_string()],
                "modifier {modifier} must not change the merged rule"
            );
        }
    }

    /// An `e`-modified dir-merge plants its basename self-exclude in the
    /// daemon list, BEFORE the merge rule.
    ///
    /// upstream: exclude.c:1558-1571 - FILTRULE_EXCLUDE_SELF adds an exclude
    /// of the merge file's basename (exclude.c:1568-1570) to the CONTAINING
    /// list before the file is ever read; for a module `filter` directive that
    /// list is `daemon_filter_list` (clientserver.c:974-976). That one rule is
    /// what hides the merge file from the served set, refuses it as an
    /// incoming name, and - through the exclude.c:1654-1680 open gate - stops
    /// the daemon's own dir-merge from reading its file.
    ///
    /// MEASURED against a real rsync 3.5.1 daemon, module holding
    /// `bait`+`ctl`+`keep` (and the same under `sub/`) with a `rules` file
    /// holding `- ctl` in both directories:
    /// * `filter = dir-merge,e rules` -> list serves EVERYTHING but the
    ///   `rules` files themselves; `ctl` is SERVED because the self-exclude
    ///   gates the read. A push of a file NAMED `rules` is rc 23,
    ///   `daemon refused to receive file "rules"`.
    /// * `filter = dir-merge rules` (control) -> `ctl` and `sub/ctl` hidden,
    ///   the `rules` files served, a pushed `rules` accepted.
    #[test]
    fn an_e_dir_merge_plants_its_self_exclude_in_the_daemon_list() {
        let dir = tempfile::tempdir().expect("temp dir");
        for token in ["dir-merge,e rules", ":e rules"] {
            let rules = filter_rules(dir.path(), token).expect("token refused");
            assert_eq!(rules.len(), 2, "{token} must expand to exclude + merge");
            assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
            assert_eq!(rules[0].pattern, "rules", "{token}");
            assert!(
                !rules[0].anchored,
                "{token}: the self-exclude matches the basename everywhere"
            );
            assert_eq!(rules[1].rule_type, protocol::filters::RuleType::DirMerge);
            // exclude.c:1571 clears FILTRULE_EXCLUDE_SELF once the exclude is
            // in place, so the merge rule itself no longer carries it.
            assert!(!rules[1].exclude_from_merge, "{token}");
        }

        // A path-bearing merge name self-excludes only its BASENAME, and the
        // slash must not anchor it (upstream's excl_self template carries no
        // xflags, so add_rule's ABS_IF_SLASH branch never sees it).
        let nested = filter_rules(dir.path(), ":e sub/rules").expect("token refused");
        assert_eq!(nested[0].pattern, "rules");
        assert!(!nested[0].anchored);

        // NON-VACUITY CONTROL: without `e` no extra rule is planted.
        let plain = filter_rules(dir.path(), "dir-merge rules").expect("token refused");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].rule_type, protocol::filters::RuleType::DirMerge);
    }

    #[test]
    fn an_unknown_record_inside_a_merge_file_refuses_the_module() {
        // upstream: "Unknown filter rule" (exclude.c:1363), fatal. MEASURED:
        // rc 5 for a merge file holding the bare word `bait`, where oc-base
        // excluded `bait`.
        //
        // ⚠ THE SECOND HALF FLIPPED. It used to assert that the DIRECTIVE kept a
        // bare-word fall-through (`filter = bait` -> an exclude of `bait`). Both
        // spellings refuse now, because both reach the same one parser: the merge
        // FILE never had a gluing splitter, and the directive no longer has one
        // either. MEASURED: `filter = bait` is rc 5 upstream and was rc 0 in oc.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = merge_file(dir.path(), "rules", "bait\n");
        let err = filter_rules(dir.path(), &format!("merge {path}")).expect_err("must refuse");
        // MEASURED against rsync 3.5.1: a rule read from a FILE is reported
        // by where it came from, never echoed (exclude.c:71-136).
        assert_eq!(
            err.to_string(),
            format!(
                "Unknown filter rule: <rule from {} line 1>",
                dir.path().join("rules").display()
            )
        );
        let err = filter_rules(dir.path(), "bait").expect_err("directive must refuse too");
        assert_eq!(err.to_string(), "Unknown filter rule: bait");
    }

    #[test]
    fn a_trailing_bang_token_clears_the_rules_before_it() {
        // ROW B's red arm. MEASURED: `filter = - bait - ctl !` serves every
        // file upstream. oc-base never opened a token on the `!`, so the whole
        // value collapsed into `- bait` plus an exclude of the literal pattern
        // `ctl !` - `bait` stayed hidden.
        let dir = tempfile::tempdir().expect("temp dir");
        let rules = filter_rules(dir.path(), "- bait - ctl !").expect("filter refused");
        assert!(rules.is_empty(), "{rules:?}");
        // MEASURED: `filter = - keep ! - ctl` serves `keep` and hides `ctl`.
        let after = filter_rules(dir.path(), "- keep ! - ctl").expect("filter refused");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].pattern, "ctl");
    }

    #[test]
    fn a_bang_that_opens_a_pattern_is_not_a_token_boundary() {
        // The non-vacuity companion to the cell above.
        // MEASURED: `filter = - !bait` is ONE rule whose pattern is `!bait`
        // (rc 0, every file served). Opening a token on every leading `!` would
        // leave a patternless `-` and refuse it.
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            filter_patterns(dir.path(), "- !bait"),
            vec!["!bait".to_string()]
        );
    }

    #[test]
    fn the_separator_spelling_is_still_accepted() {
        // The non-vacuity companion for the three cells above: without it
        // they would also pass if the parser refused EVERY `+`/`-`/`!` token.
        assert_eq!(accepted_rule("- foo").pattern, "foo");
        assert_eq!(accepted_rule("+ foo").pattern, "foo");
    }

    #[test]
    fn a_malformed_filter_rule_refuses_the_whole_module() {
        // The refusal has to reach the CALLER to matter - a rule the parser
        // rejects while `build_daemon_filter_rules` returns `Ok` would leave
        // the module served with the rule merely dropped, which is the
        // pre-fix behaviour wearing a new error type.
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["-foo".to_string()],
            ..Default::default()
        });
        let err = build_daemon_filter_rules(&module).expect_err("must refuse");
        // upstream: filter_rule_err() exits RERR_SYNTAX (exclude.c:133-137).
        assert_eq!(err.exit_code(), ExitCode::Syntax);
        assert_eq!(
            err.to_string(),
            "invalid modifier 'f' at position 1 in filter rule: -foo"
        );
    }

    #[test]
    fn a_well_formed_filter_rule_still_builds() {
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["- *.tmp".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).expect("must accept");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern, "*.tmp");
    }

    /// The patterns an `exclude from` file holding `contents` adds.
    fn exclude_from_patterns(contents: &str) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("patterns.txt");
        fs::write(&file, contents).unwrap();
        exclude_from_file_patterns(&file).unwrap()
    }

    /// The patterns the `exclude from` file at `file` adds, all excludes.
    fn exclude_from_file_patterns(file: &Path) -> Result<Vec<String>, ModuleFilterRefusal> {
        let rules = build_daemon_filter_rules(&ModuleRuntime::from(ModuleDefinition {
            exclude_from: Some(file.to_path_buf()),
            ..Default::default()
        }))?;
        Ok(rules
            .into_iter()
            .map(|rule| {
                assert_eq!(rule.rule_type, protocol::filters::RuleType::Exclude);
                rule.pattern.to_string_lossy().into_owned()
            })
            .collect())
    }

    #[test]
    fn exclude_from_reads_one_pattern_per_line() {
        assert_eq!(exclude_from_patterns("*.tmp\n*.bak\n"), ["*.tmp", "*.bak"]);
    }

    #[test]
    fn exclude_from_skips_comments() {
        assert_eq!(
            exclude_from_patterns("# comment\n*.tmp\n; another\n*.bak\n"),
            ["*.tmp", "*.bak"]
        );
    }

    #[test]
    fn exclude_from_skips_empty_lines() {
        assert_eq!(
            exclude_from_patterns("\n*.tmp\n\n*.bak\n"),
            ["*.tmp", "*.bak"]
        );
    }

    /// A rule's trailing whitespace is PATTERN TEXT, not decoration.
    ///
    /// upstream: `clientserver.c:987` reads `exclude from` with
    /// `parse_filter_file()`, whose reader stops at the terminator and hands the
    /// record over verbatim (`exclude.c:1806-1828`); `parse_rule_tok` then takes
    /// `len = strlen(s)` (`exclude.c:1465`). No end is trimmed.
    ///
    /// MEASURED against rsync 3.5.1: a module whose `exclude from` file holds
    /// the single line `a ` over a directory holding `a` and `a ` serves `a` and
    /// hides `a `.
    #[test]
    fn exclude_from_keeps_trailing_whitespace() {
        assert_eq!(
            exclude_from_patterns("a \nb\t\n *.log\n"),
            ["a ", "b\t", " *.log"]
        );
    }

    /// A whitespace-only record is a PATTERN, not a blank line.
    ///
    /// upstream: `exclude.c:1826` tests `*line` - the FIRST BYTE - so `   ` is
    /// not empty and becomes a rule matching a file literally named `   `.
    #[test]
    fn exclude_from_keeps_a_whitespace_only_record() {
        assert_eq!(exclude_from_patterns("   \n*.tmp\n"), ["   ", "*.tmp"]);
    }

    /// `#`/`;` open a comment only in COLUMN ZERO.
    ///
    /// upstream: `exclude.c:1826` tests `*line != ';' && *line != '#'` on the
    /// untrimmed record, so ` #a` is a pattern.
    #[test]
    fn exclude_from_comment_marker_counts_only_in_column_zero() {
        assert_eq!(
            exclude_from_patterns("#dropped\n  #kept\n ;kept\n;dropped\n"),
            ["  #kept", " ;kept"]
        );
    }

    /// A lone `\r` ends a record, and `\r\n` ends exactly one.
    ///
    /// upstream: `exclude.c:1788-1805`.
    #[test]
    fn exclude_from_splits_on_a_lone_carriage_return() {
        assert_eq!(
            exclude_from_patterns("a \r*.tmp\r\n*.bak\n"),
            ["a ", "*.tmp", "*.bak"]
        );
    }

    /// upstream: `clientserver.c:990-992` passes XFLG_FATAL_ERRORS, so a
    /// missing file refuses the module (exclude.c:1721-1738).
    #[test]
    fn exclude_from_a_missing_file_refuses() {
        let err = exclude_from_file_patterns(Path::new("/nonexistent/file.txt"))
            .expect_err("a missing exclude-from file is fatal");
        assert!(
            err.to_string()
                .starts_with("failed to open exclude file /nonexistent/file.txt"),
            "{err}"
        );
    }

    /// The reader takes the OPERATOR arm of the ownership walk, not the
    /// CONFINED one, so an operator file reached through a symlink this uid
    /// owns is still read.
    ///
    /// ⚠ THIS IS THE NON-VACUITY COMPANION FOR THE OWNERSHIP-WALK ROUTING, AND
    /// IT IS THE ONLY HALF THAT IS PORTABLE. The walk refuses a symlink
    /// component owned by neither uid 0 nor the euid, so the ESCAPE it blocks
    /// needs root plus a second uid and cannot be reproduced in a single-uid
    /// test process. What this cell pins is the half a single uid CAN decide:
    /// that routing through the walk did NOT become a blanket symlink refusal.
    #[cfg(unix)]
    #[test]
    fn exclude_from_follows_a_trusted_owner_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("real-excludes");
        std::fs::write(&target, "keep\n").expect("write target");

        let link = dir.path().join("link-excludes");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        let patterns =
            exclude_from_file_patterns(&link).expect("trusted-owner symlink is followed");
        assert_eq!(patterns, ["keep"]);
    }

    #[test]
    fn secluded_args_flag_standalone() {
        let args: Vec<String> = vec!["--server", "-s", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_flag_bundled_compact() {
        let args: Vec<String> = vec!["--server", "-logDtprs", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_flag_long_protect_args() {
        let args: Vec<String> = vec!["--server", "--protect-args", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_flag_long_secluded_args() {
        let args: Vec<String> = vec!["--server", "--secluded-args", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_flag_absent() {
        let args: Vec<String> = vec!["--server", "-logDtpr", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_flag_not_in_long_option() {
        // `--some-option` should not match even if it contains 's'
        let args: Vec<String> = vec!["--server", "--sender", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_flag_empty_args() {
        let args: Vec<String> = vec![];
        assert!(!has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_not_in_capability_string() {
        // The 's' in `.iLsfxCIvu` is SYMLINK_ICONV, not secluded-args.
        // `-e` consumes the rest as its parameter, so scanning must stop at 'e'.
        // upstream: options.c uses popt which knows `-e` takes an argument.
        let args: Vec<String> = vec!["--server", "-vlogDtpre.iLsfxCIvu", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!has_secluded_args_flag(&args));
    }

    #[test]
    fn secluded_args_before_e_in_compact_flags() {
        // `-s` appearing before `-e` in compact flags should still be detected.
        let args: Vec<String> = vec!["--server", "-vlogDtprse.iLfxCIvu", "."]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(has_secluded_args_flag(&args));
    }

    #[test]
    fn apply_long_form_args_parses_backup_dir_two_arg() {
        let args = vec![
            "--server".to_owned(),
            "--backup-dir".to_owned(),
            ".backups".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(
            config.backup_dir.as_deref(),
            Some(std::path::Path::new(".backups"))
        );
        assert!(config.flags.backup);
    }

    #[test]
    fn apply_long_form_args_parses_backup_dir_equals() {
        let args = vec![
            "--server".to_owned(),
            "--backup-dir=.backups".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(
            config.backup_dir.as_deref(),
            Some(std::path::Path::new(".backups"))
        );
        assert!(config.flags.backup);
    }

    #[test]
    fn apply_long_form_args_backup_dir_effective_suffix_is_empty() {
        // upstream: options.c:2918-2919 - when --backup-dir is set and no
        // explicit --suffix is sent, the default suffix is "" (empty).
        let args = vec![
            "--server".to_owned(),
            "--backup-dir".to_owned(),
            ".backups".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(config.effective_backup_suffix(), "");
    }

    #[test]
    fn apply_long_form_args_backup_dir_with_explicit_suffix() {
        let args = vec![
            "--server".to_owned(),
            "--backup-dir".to_owned(),
            ".backups".to_owned(),
            "--suffix".to_owned(),
            ".old".to_owned(),
            ".".to_owned(),
        ];
        let mut config = ServerConfig::default();
        let _ = apply_long_form_args(&args, &mut config);
        assert_eq!(
            config.backup_dir.as_deref(),
            Some(std::path::Path::new(".backups"))
        );
        assert_eq!(config.effective_backup_suffix(), ".old");
    }

    /// END-TO-END: a word in RULE position that names no rule is REFUSED.
    ///
    /// upstream: `exclude.c:1363` `filter_rule_err("Unknown filter rule")` ->
    /// `RERR_SYNTAX`. `filter` is the one of the five module directives upstream
    /// does not give `XFLG_OLD_PREFIXES` (clientserver.c:973-975), so no
    /// bare-pattern reading is available to it.
    ///
    /// ⚠ The tokenizer cells above cannot show this. Splitting `- foo bar` in
    /// two is necessary but not sufficient: `bar` still has to be REFUSED rather
    /// than become a second literal exclude, which would hide a file upstream
    /// serves. This is the assertion that catches it from the outside.
    #[test]
    fn build_daemon_filter_rules_refuses_a_word_in_rule_position() {
        for filter in [
            "- foo bar",
            "- foo Pictures",
            "- foo hideout",
            "shoo foo",
            "*.bak",
            "exclude\tfoo",
        ] {
            let module = ModuleRuntime::from(ModuleDefinition {
                filter: vec![filter.to_string()],
                ..Default::default()
            });
            assert!(
                build_daemon_filter_rules(&module).is_err(),
                "expected a refusal for {filter:?}"
            );
        }
    }

    /// NON-VACUITY CONTROL for the refusal above: the shapes upstream SERVES
    /// must still build, and must still build the SAME rules.
    ///
    /// Each row puts a byte that is a rule character in RULE position into
    /// PATTERN position instead. That is precisely the distinction a boundary
    /// scanner cannot draw and the positional walk draws by construction, so
    /// these rows are what stop the refusal above from being over-broad.
    /// MEASURED rc 0 against rsync 3.5.1 for every row.
    #[test]
    fn build_daemon_filter_rules_still_serves_the_shapes_upstream_accepts() {
        let cases: &[(&str, usize, &str)] = &[
            // `!` in PATTERN position is a pattern, not a list clear.
            ("- !bait", 1, "!bait"),
            // `.` in PATTERN position is a pattern, not an eager merge.
            ("- .git", 1, ".git"),
            // A side prefix in RULE position really is a second rule.
            ("- foo P bar", 2, "foo"),
        ];
        for &(filter, want_len, want_first) in cases {
            let module = ModuleRuntime::from(ModuleDefinition {
                filter: vec![filter.to_string()],
                ..Default::default()
            });
            let rules = build_daemon_filter_rules(&module)
                .unwrap_or_else(|e| panic!("{filter:?} must build: {e}"));
            assert_eq!(rules.len(), want_len, "{filter:?}: {rules:?}");
            assert_eq!(rules[0].pattern, want_first, "{filter:?}");
        }
    }

    /// The END-TO-END cell: a line-final `clear` must empty the rule list, not
    /// become pattern text.
    ///
    /// The tokenizer cells above cannot show this on their own - splitting the
    /// token is necessary but not sufficient, since the token still has to
    /// parse into a rule. This is the assertion that would have caught the
    /// defect from the outside.
    #[test]
    fn build_daemon_filter_rules_line_final_clear_empties_the_list() {
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["- foo clear".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert!(rules.is_empty(), "the clear empties the list: {rules:?}");
    }

    #[test]
    fn build_daemon_filter_rules_filter_word_split_include_exclude() {
        // Matches the test_daemon_filter_include_exclude_star interop test
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["+ *.txt + *.rs + */ - *".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].pattern, "*.txt");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[1].pattern, "*.rs");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[2].pattern, "*");
        assert!(rules[2].directory_only);
        assert_eq!(rules[2].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[3].pattern, "*");
        assert_eq!(rules[3].rule_type, protocol::filters::RuleType::Exclude);
    }

    #[test]
    fn build_daemon_filter_rules_filter_word_split_excludes() {
        // Matches the test_daemon_filter_directive_types interop test
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["- *.tmp - *.bak - *.cache".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern, "*.tmp");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[1].pattern, "*.bak");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[2].pattern, "*.cache");
        assert_eq!(rules[2].rule_type, protocol::filters::RuleType::Exclude);
    }

    #[test]
    fn build_daemon_filter_rules_filter_word_split_overlapping() {
        // Matches the test_daemon_filter_overlapping_rules interop test
        let module = ModuleRuntime::from(ModuleDefinition {
            filter: vec!["+ important.log + .keep.tmp - *.log - *.tmp".to_string()],
            ..Default::default()
        });
        let rules = build_daemon_filter_rules(&module).unwrap();
        assert_eq!(rules.len(), 4);
        assert_eq!(rules[0].pattern, "important.log");
        assert_eq!(rules[0].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[1].pattern, ".keep.tmp");
        assert_eq!(rules[1].rule_type, protocol::filters::RuleType::Include);
        assert_eq!(rules[2].pattern, "*.log");
        assert_eq!(rules[2].rule_type, protocol::filters::RuleType::Exclude);
        assert_eq!(rules[3].pattern, "*.tmp");
        assert_eq!(rules[3].rule_type, protocol::filters::RuleType::Exclude);
    }

    // upstream: util1.c:949-950 (glob_expand_module) - parity tests for the
    // chdir-symlink-race fix that wires the client's positional dest through
    // to the receiver, instead of silently routing every write into the
    // module root.

    #[test]
    fn extract_module_relative_paths_strips_module_prefix() {
        let args = vec![
            "--server".to_owned(),
            "-vve.LsfxCIvu".to_owned(),
            ".".to_owned(),
            "upload/realdir/".to_owned(),
        ];
        let paths = extract_module_relative_paths(&args, "upload");
        assert_eq!(paths, vec!["realdir/".to_owned()]);
    }

    #[test]
    fn extract_module_relative_paths_handles_bare_module_arg() {
        let args = vec![
            "--server".to_owned(),
            "-vve.LsfxCIvu".to_owned(),
            ".".to_owned(),
            "upload/".to_owned(),
        ];
        let paths = extract_module_relative_paths(&args, "upload");
        assert_eq!(paths, vec![String::new()]);
    }

    #[test]
    fn extract_module_relative_paths_returns_empty_without_dot() {
        // No dot separator means nothing positional was sent (e.g. a probe
        // request that exits before the file list).
        let args = vec!["--server".to_owned(), "-vve.LsfxCIvu".to_owned()];
        let paths = extract_module_relative_paths(&args, "upload");
        assert!(paths.is_empty());
    }

    #[test]
    fn extract_module_relative_paths_does_not_chop_sibling_prefix() {
        // The module is "upload"; an arg starting with "uploads/" must NOT
        // be stripped - that arg belongs to a different module sharing a
        // string prefix and stripping it would mis-route the request.
        let args = vec![".".to_owned(), "uploads/x/".to_owned()];
        let paths = extract_module_relative_paths(&args, "upload");
        assert_eq!(paths, vec!["uploads/x/".to_owned()]);
    }

    fn receiver_dest(
        module_path: &std::path::Path,
        client_args: &[String],
        module_name: &str,
        relative_paths: bool,
    ) -> std::path::PathBuf {
        let paths = expand_request_paths(client_args, module_name, module_path, None);
        resolve_receiver_dest(module_path, paths.operands(), relative_paths)
    }

    fn sender_sources(
        module_path: &std::path::Path,
        client_args: &[String],
        module_name: &str,
        relative_paths: bool,
        rules: Option<&filters::FilterSet>,
    ) -> Vec<std::path::PathBuf> {
        let paths = expand_request_paths(client_args, module_name, module_path, rules);
        resolve_sender_sources(module_path, paths.operands(), relative_paths)
    }

    /// [`sender_sources`], sorted: matches come in the order of the directory.
    fn matched_sources(
        module_path: &std::path::Path,
        client_args: &[String],
        module_name: &str,
        relative_paths: bool,
        rules: Option<&filters::FilterSet>,
    ) -> Vec<std::path::PathBuf> {
        let mut sources =
            sender_sources(module_path, client_args, module_name, relative_paths, rules);
        sources.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
        sources
    }

    #[test]
    fn resolve_receiver_dest_joins_subpath_with_module_root() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/realdir/".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload/realdir/"));
    }

    // A `\` in a peer-requested path is an ordinary filename byte on Unix, not
    // a separator. Upstream's `sanitize_path` (util1.c) tests `== '/'` at every
    // separator check and has no `\` arm, so it copies the byte through as part
    // of the component. oc used to split on it, which relocated the file: with
    // `a` present the request landed at `a/b`, and without it the open failed
    // ENOENT and the connection died. MEASURED against real upstream 3.5.1.
    // upstream main.c:784 `get_local_name()`: `trailing_slash = cp && !cp[1]`,
    // and `file_total > 1 || trailing_slash` takes the make-a-directory branch
    // (mkdir + chdir + NULL local_name), so a single source file lands INSIDE.
    // Without the slash the dest names the file itself. oc's local path already
    // honours that rule; the daemon was dropping the slash before the receiver
    // could see it, so a peer asking for a DIRECTORY silently got a FILE.
    //
    // ⚠ Asserts on the raw OsStr, NOT on Path equality: `Path::new("a/") ==
    // Path::new("a")` is TRUE because Path compares components and discards a
    // trailing separator. A Path-equality assertion here would pass both before
    // and after the fix - it cannot see the thing under test.
    #[test]
    fn resolve_receiver_dest_preserves_a_trailing_slash() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/realdir/".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(
            dest.as_os_str(),
            std::ffi::OsStr::new("/srv/upload/realdir/")
        );
    }

    // Non-vacuity companion: the SAME tail without the slash must NOT gain one,
    // or the fix would just be appending a slash unconditionally.
    //
    // Spelled out rather than built with `join`, for the same reason the arm
    // itself uses `join_module_relative`: a module-relative path joins with a
    // literal `/` on every host, matching upstream `pathjoin()`. `PathBuf::join`
    // would emit a backslash on Windows and so could not express the contract.
    #[test]
    fn resolve_receiver_dest_does_not_invent_a_trailing_slash() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/realdir".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(
            dest.as_os_str(),
            std::ffi::OsStr::new("/srv/upload/realdir")
        );
    }

    // The slash must survive `..` collapsing, which is what strips it.
    #[test]
    fn resolve_receiver_dest_keeps_the_slash_through_a_dotdot_collapse() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/x/../y/".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest.as_os_str(), std::ffi::OsStr::new("/srv/upload/y/"));
    }

    // Not on Windows: a `\` separates there, and comparing `Path`s would hide
    // the difference. `a_backslash_does_not_carry_an_operand_out_of_the_module`
    // has the Windows rule.
    #[cfg(not(windows))]
    #[test]
    fn resolve_receiver_dest_keeps_a_backslash_as_a_filename_byte() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/a\\b".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        // The whole `a\b` is ONE component. Splitting would give `/srv/upload/a/b`.
        assert_eq!(dest.as_os_str(), "/srv/upload/a\\b");
    }

    #[cfg(not(windows))]
    #[test]
    fn resolve_receiver_dest_keeps_a_trailing_backslash() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/sub\\".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        // Treating the trailing `\` as a separator silently stripped it,
        // yielding `/srv/upload/sub` for a peer that asked for `sub\`.
        assert_eq!(dest.as_os_str(), "/srv/upload/sub\\");
    }

    // Non-vacuity companion: `/` MUST still split, and `..` must still collapse
    // per upstream's depth-0 sanitize_path. Without this a fix that stopped
    // splitting on every separator would also pass the two tests above.
    #[test]
    fn resolve_receiver_dest_still_splits_and_collapses_on_slash() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/x/../y/z".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload/y/z"));
    }

    // A `\` must not smuggle a traversal past the `..` collapse either: the
    // collapse sees ONE component named `..\..`, which is not `..`, so it is
    // kept as a literal name rather than popping two levels. Windows climbs at
    // such a name when it opens the path, so there the `..` are collapsed; see
    // `a_backslash_does_not_carry_an_operand_out_of_the_module`.
    #[cfg(not(windows))]
    #[test]
    fn resolve_receiver_dest_backslash_does_not_form_a_dotdot_component() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/..\\..\\etc".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest.as_os_str(), "/srv/upload/..\\..\\etc");
        assert!(dest.starts_with(module_path));
    }

    #[test]
    fn resolve_receiver_dest_falls_back_to_module_root_for_bare_module() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload"));
    }

    #[test]
    fn resolve_receiver_dest_falls_back_to_module_root_when_no_positional() {
        let module_path = std::path::Path::new("/srv/upload");
        let args: Vec<String> = vec![];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload"));
    }

    #[test]
    fn resolve_receiver_dest_uses_the_first_path() {
        // upstream: main.c:1361-1362 takes argv[0]. A push names no sources, so
        // several paths are several destinations.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![
            ".".to_owned(),
            "upload/destdir/".to_owned(),
            "upload/other/".to_owned(),
        ];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload/destdir/"));
    }

    #[test]
    fn resolve_receiver_dest_rejoins_absolute_path_under_module_root() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "/etc/passwd".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        // Absolute path is forced under the module root - no escape.
        assert_eq!(dest, std::path::Path::new("/srv/upload/etc/passwd"));
    }

    #[test]
    fn resolve_receiver_dest_collapses_parent_dir_under_module_root() {
        // upstream util1.c:1402 with depth 0: a `..` with nothing to pop is
        // DISCARDED, not refused, so the escape clamps at the module root and
        // is served. Refusing here rejected a request both 3.4.4 and 3.5.0
        // accept.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/../../etc/passwd".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload/etc/passwd"));
    }

    #[test]
    fn resolve_receiver_dest_collapses_in_tree_parent_dir() {
        // The case the old reject broke for legitimate clients: `a/../b` is an
        // ordinary in-tree path that never leaves the module.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/a/../b".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, std::path::Path::new("/srv/upload/b"));
    }

    #[test]
    fn resolve_receiver_dest_collapses_to_module_root_when_fully_consumed() {
        // Every component popped: upstream's `if (sanp == dest) *sanp++ = '.'`
        // (util1.c:1424) yields the module root itself.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/a/../..".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(dest, module_path);
    }

    // URV-5.b.REOPEN: classify_client_path_against_module is the pure helper
    // that decides whether a raw client-supplied path goes into the Landlock
    // allowlist (Ok(Some(canonical))), is silently accepted as relative
    // (Ok(None)), or is rejected (Err(())). These tests pin the trust
    // boundary so widening the allowlist cannot accidentally admit
    // out-of-module paths.

    #[test]
    fn classify_client_path_relative_path_returns_none() {
        let module_root = std::path::Path::new("/srv/module");
        let result = classify_client_path_against_module(".rsync-tmp", module_root);
        // Relative paths resolve under the module root or chroot cwd; they
        // never need an explicit allowlist entry.
        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn classify_client_path_in_module_absolute_is_admitted() {
        // Use the OS tempdir so the canonicalisation actually succeeds on
        // the platform running the test, then probe a sub-path that we
        // construct beneath it (which need not exist).
        let module = tempfile::TempDir::new().expect("module tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let in_module = module_root.join("alt-basis");
        let raw = in_module.to_string_lossy().into_owned();
        let result = classify_client_path_against_module(&raw, &module_root);
        match result {
            Ok(Some(p)) => assert!(
                p.starts_with(&module_root),
                "admitted path '{}' must start with module root '{}'",
                p.display(),
                module_root.display(),
            ),
            other => panic!("expected admitted in-module path, got {other:?}"),
        }
    }

    #[test]
    fn classify_client_path_out_of_module_absolute_is_rejected() {
        let module = tempfile::TempDir::new().expect("module tempdir");
        let outside = tempfile::TempDir::new().expect("outside tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let outside_root = outside.path().canonicalize().expect("canonicalise outside");
        let raw = outside_root.to_string_lossy().into_owned();
        let result = classify_client_path_against_module(&raw, &module_root);
        // The whole point of SEC-1.p: an attacker-supplied prefix that
        // escapes the module root must be rejected, never admitted.
        assert!(matches!(result, Err(())));
    }

    #[test]
    fn confine_basis_drops_absolute_out_of_module() {
        // CI-MASTER-INTEROP regression pin (standalone:link-dest /
        // standalone:copy-dest): the upstream interop harness sends an
        // absolute `--link-dest` that canonicalises *outside* the module
        // root (a sibling path `<module>/../linkdest-ref-daemon`). The
        // daemon must silently drop the basis so the receiver re-transfers
        // instead of aborting with `@ERROR` - aborting broke the standalone
        // suite on master. upstream `main.c:934 check_alt_basis_dirs` warns
        // on a missing/out-of-tree basis but never aborts.
        let module = tempfile::TempDir::new().expect("module tempdir");
        let outside = tempfile::TempDir::new().expect("outside tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let outside_root = outside.path().canonicalize().expect("canonicalise outside");

        // upstream rewrites rather than refuses: util1.c:1364-1371 re-roots an
        // absolute arg at `module_dir` with depth forced to 0, so the basis
        // lands under the module and check_alt_basis_dirs then warns that it
        // does not exist. The out-of-module directory is never reached.
        let clamped = clamp_basis_to_module(&outside_root, &module_root, &module_root);
        assert!(
            clamped.starts_with(&module_root),
            "absolute out-of-module basis must be clamped under the module, got {clamped:?}",
        );
        assert!(
            !clamped.exists(),
            "the clamped basis must not resolve to a real out-of-tree dir"
        );
    }

    #[test]
    fn confine_basis_re_roots_absolute_in_module_the_way_upstream_does() {
        // An ABSOLUTE basis is re-rooted at the module unconditionally -
        // upstream `util1.c:1364-1371` takes the `*p == '/'` branch, sets
        // `rootdir = module_dir` and `depth = 0`, with no
        // already-under-the-root special case. So even a path that already
        // names an in-module directory gets the module prefix a second time
        // and then fails to exist.
        //
        // MEASURED against real 3.5.0 over a daemon push, not inferred: with
        // module `<B>/mod` and `--link-dest=<B>/mod/snap` (a directory that
        // really exists), upstream prints
        //   `--link-dest arg does not exist: <B>/mod<B>/mod/snap`
        // and oc now prints the same bytes. Addressing an in-module basis
        // from a daemon client therefore requires the RELATIVE spelling -
        // which is what the sibling `../01` tests cover.
        let module = tempfile::TempDir::new().expect("module tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let in_module = module_root.join("snap");
        std::fs::create_dir(&in_module).expect("create in-module snap dir");

        let resolved = clamp_basis_to_module(&in_module, &module_root, &module_root);

        // Asserted as OBSERVABLE PROPERTIES, not by recomputing the component
        // walk: re-deriving the expected value with the same rule the function
        // uses would pass for any rule at all. Spelling the root prefix by hand
        // (`strip_prefix("/")`) is not portable either - an absolute path is
        // `C:\...` on Windows, so that form panicked there while passing on
        // Unix.
        assert!(
            resolved.starts_with(&module_root),
            "the clamp must stay under the module root, got {resolved:?}",
        );
        assert_ne!(
            resolved, in_module,
            "an absolute basis is RE-ROOTED, not passed through - that is the \
             whole divergence this test pins",
        );
        assert_eq!(
            resolved.file_name(),
            in_module.file_name(),
            "re-rooting preserves the components, it only moves them",
        );
        assert!(
            !resolved.exists(),
            "the re-rooted path names nothing, which is why upstream warns \
             `arg does not exist` even though `{in_module:?}` really exists",
        );
    }

    #[test]
    fn confine_basis_drops_absolute_dotdot_escape_to_sibling() {
        // The exact failure shape from the CI standalone:link-dest fixture:
        // the client sends `--link-dest=<module>/../linkdest-ref-daemon`,
        // which canonicalises to a sibling of the module root. Must be
        // silently dropped.
        let parent = tempfile::TempDir::new().expect("parent tempdir");
        let module_root = parent.path().join("linkdest-dest");
        std::fs::create_dir(&module_root).expect("create module root");
        let sibling = parent.path().join("linkdest-ref-daemon");
        std::fs::create_dir(&sibling).expect("create sibling");
        let module_root = module_root.canonicalize().expect("canonicalise module");

        // Lexical escape via `..` that resolves to a real sibling on disk.
        let escape = module_root.join("..").join("linkdest-ref-daemon");
        let clamped = clamp_basis_to_module(&escape, &module_root, &module_root);
        assert!(
            clamped.starts_with(&module_root),
            "absolute `..` escape must be clamped under the module, got {clamped:?}",
        );
        assert_ne!(clamped, sibling, "the real sibling must never be reached");
    }

    #[test]
    fn confine_basis_joins_relative_under_resolve_base() {
        // Relative basis paths still resolve under the receiver's dest dir
        // (the `resolve_base`), matching upstream `main.c:1362-1373`
        // post-`get_local_name` chdir behaviour. This pins the legacy
        // relative branch so the absolute-path extension doesn't regress it.
        let module = tempfile::TempDir::new().expect("module tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let dest = module_root.join("00");
        std::fs::create_dir(&dest).expect("create dest 00");
        let sibling = module_root.join("01");
        std::fs::create_dir(&sibling).expect("create sibling 01");

        let resolved = clamp_basis_to_module(std::path::Path::new("../01"), &dest, &module_root);
        // Lexically normalised: dest/../01 -> module_root/01.
        assert_eq!(resolved, module_root.join("01"));
    }

    #[test]
    fn classify_client_path_existing_dotdot_escape_is_rejected() {
        // `..` traversal against an *existing* path canonicalises to the
        // resolved target; if the target is outside the module root, the
        // helper rejects it. (URV-5.a / #3617 separately covers the
        // non-existent `..` escape via `RESOLVE_BENEATH`; this test pins
        // the existing-path branch the widening relies on.)
        let module = tempfile::TempDir::new().expect("module tempdir");
        let outside = tempfile::TempDir::new().expect("outside tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let outside_root = outside.path().canonicalize().expect("canonicalise outside");
        // Build a traversal that canonicalises out of the module tree by
        // walking up to the shared tempdir parent and back down into the
        // sibling temp directory.
        let escape = format!(
            "{}/../{}",
            module_root.display(),
            outside_root
                .file_name()
                .expect("outside basename")
                .to_string_lossy(),
        );
        let result = classify_client_path_against_module(&escape, &module_root);
        assert!(matches!(result, Err(())));
    }

    // UTS-NEXTEST-EDGE.m link-dest module-escape security pins.
    //
    // Ports the upstream `alt-dest-symlink-race.test` / `link-dest-module-
    // escape` security scenario into the daemon's path-validation invariant.
    // Upstream's defence is `secure_relative_open()` at receiver basis-lookup
    // time; oc-rsync's daemon-side defence is `confine_basis_under_module`,
    // which drops the basis before the request ever reaches the receiver.
    //
    // Behavioural divergence from the upstream test: upstream's daemon never
    // emits a literal "outside the module" `@ERROR` for these scenarios. Its
    // `util1.c:1357 sanitize_path` collapses `..` against the module root
    // depth (rewriting the path under the module) and `main.c:934
    // check_alt_basis_dirs` only warns when the resulting basis is missing.
    // PR #5778 aligned the oc-rsync daemon with that contract by switching
    // from a hard `@ERROR` reject to a silent drop. These tests pin the
    // silent-drop contract so a future regression to either the old
    // `@ERROR` reject path or to admitting the escape cannot ship.

    #[test]
    fn confine_basis_link_dest_relative_etc_passwd_escape_is_dropped() {
        // Negative scenario from the upstream link-dest-module-escape pin:
        // the client sends `--link-dest=../etc/passwd` from a dest under the
        // module root that has fewer path components than the lexical climb.
        // The lexical normalisation collapses `<dest>/../etc/passwd` past
        // the module root to `<module_parent>/etc/passwd`, which `starts_with
        // (module_root)` rejects. The basis must be dropped so the receiver
        // re-transfers rather than hard-linking from outside the module.
        let parent = tempfile::TempDir::new().expect("parent tempdir");
        let module_root = parent.path().join("upload");
        std::fs::create_dir(&module_root).expect("create module root");
        let module_root = module_root.canonicalize().expect("canonicalise module");
        // resolve_base is the module root itself (receiver dest = module
        // root for a bare-module push), so `../etc/passwd` climbs one level
        // above the module and lands on a sibling path.
        let resolve_base = module_root.clone();
        let escape = std::path::Path::new("../etc/passwd");

        // Upstream's depth-0 sanitize DISCARDS the unpoppable `..` rather than
        // refusing, so the basis becomes the in-module `etc/passwd` - which
        // does not exist, drawing the `arg does not exist` warning. The point
        // is that `<module_parent>/etc/passwd` is never addressed.
        let clamped = clamp_basis_to_module(escape, &resolve_base, &module_root);
        assert_eq!(clamped, module_root.join("etc/passwd"));
        assert!(
            clamped.starts_with(&module_root),
            "relative climb past the module root must be clamped, got {clamped:?}",
        );
    }

    #[test]
    fn confine_basis_link_dest_relative_in_module_sibling_is_accepted() {
        // Positive control paired with the `../etc/passwd` negative case
        // above. A relative basis that resolves to an in-module sibling
        // must survive so operator-permitted snapshot layouts (e.g. the
        // upstream `dest/00 + --link-dest=../01` pattern from
        // main.c:955-968) still hard-link instead of re-transferring.
        let module = tempfile::TempDir::new().expect("module tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        let dest = module_root.join("00");
        std::fs::create_dir(&dest).expect("create dest 00");
        let sibling = module_root.join("01");
        std::fs::create_dir(&sibling).expect("create sibling 01");

        let resolved = clamp_basis_to_module(std::path::Path::new("../01"), &dest, &module_root);
        assert_eq!(resolved, module_root.join("01"));
    }

    #[test]
    #[cfg(unix)]
    fn confine_basis_link_dest_in_module_symlink_to_outside_is_dropped() {
        // Ports the exact attack shape from upstream
        // `alt-dest-symlink-race.test`: an in-module symlink (`mod/cd ->
        // /outside`) used as a relative `--link-dest=cd` target. The
        // canonicalisation step in `confine_basis_under_module` follows the
        // symlink, finds the target outside the module root, and the
        // containment check rejects it. Without this defence the receiver
        // would hard-link the destination to attacker-readable files
        // outside the module (the rsync delta-rolling read-disclosure
        // primitive the upstream test guards against).
        let parent = tempfile::TempDir::new().expect("parent tempdir");
        let module_root = parent.path().join("upload");
        std::fs::create_dir(&module_root).expect("create module root");
        let outside = parent.path().join("outside");
        std::fs::create_dir(&outside).expect("create outside dir");
        let module_root = module_root.canonicalize().expect("canonicalise module");
        let outside = outside.canonicalize().expect("canonicalise outside");

        // Plant the attacker's symlink trap inside the module.
        let trap = module_root.join("cd");
        std::os::unix::fs::symlink(&outside, &trap).expect("plant in-module symlink trap");

        // Client sends `--link-dest=cd`; resolve_base is the module root
        // (the receiver dest for the bare-module push the upstream test
        // uses). The symlink resolution must be detected and the basis
        // dropped.
        // The clamp is LEXICAL, so `cd` stays module-relative on paper; the
        // separate symlink-resolution rule is what refuses it. Asserting both
        // halves keeps a future simplification from collapsing them: a clamp
        // alone would admit the escape.
        let clamped = clamp_basis_to_module(std::path::Path::new("cd"), &module_root, &module_root);
        assert_eq!(
            clamped, trap,
            "the lexical clamp alone does NOT refuse this"
        );
        assert!(
            basis_resolves_outside_module(&clamped, &module_root),
            "in-module symlink whose target escapes the module must be dropped \
             (upstream alt-dest-symlink-race attack shape)",
        );
    }

    #[test]
    fn confine_basis_link_dest_absolute_etc_passwd_is_dropped() {
        // Companion to the relative-path test above for the absolute form
        // the upstream test family also exercises (`--link-dest=/etc/passwd`).
        // The path canonicalises (or, when missing, falls through the
        // lexical branch) to a location outside the module root, so the
        // basis must be dropped.
        let module = tempfile::TempDir::new().expect("module tempdir");
        let module_root = module.path().canonicalize().expect("canonicalise module");
        // `/etc/passwd` typically exists on Unix CI and macOS; on Windows
        // the canonical form lives under `C:\Windows\System32\...`. Use a
        // path under a sibling tempdir so the test is portable and never
        // depends on whether `/etc/passwd` exists or is readable in CI.
        let outside_parent = tempfile::TempDir::new().expect("outside tempdir");
        let outside = outside_parent
            .path()
            .canonicalize()
            .expect("canonicalise outside")
            .join("passwd");
        std::fs::write(&outside, b"root:x:0:0:root:/root:/bin/sh\n").expect("write outside file");

        let clamped = clamp_basis_to_module(&outside, &module_root, &module_root);
        assert!(
            clamped.starts_with(&module_root),
            "absolute --link-dest pointing outside the module root must be clamped, got {clamped:?}",
        );
        assert!(
            !clamped.exists(),
            "the clamped basis must not name the real outside file"
        );
    }

    #[test]
    fn resolve_sender_sources_returns_module_root_without_positional() {
        // upstream: clientserver.c:1194 - bare module request (no sub-path)
        // means the sender walks the module root directly. The trailing `/`
        // signals "transfer the module contents" so the engine's
        // non_relative_walk_base keeps base == path and the walk emits a
        // `.` entry with FLAG_TOP_DIR (upstream `flist.c:2912-2922`
        // `DOTDIR_NAME` branch). Without the trailing slash, the engine
        // would split on the last `/` and emit `upload`/`upload/...`
        // instead of `./...`.
        let module_path = std::path::Path::new("/srv/upload");
        let args: Vec<String> = vec![];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(sources, vec![std::path::PathBuf::from("/srv/upload/")]);
    }

    #[test]
    fn resolve_sender_sources_returns_module_root_for_empty_subpath() {
        // upstream: util1.c:949-950 - `module/` strips to "" after
        // glob_expand_module; the daemon sender should still walk the module
        // root and emit "." with FLAG_TOP_DIR. The trailing slash is the
        // engine-side `DOTDIR_NAME` signal (see the bare-module test).
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(sources, vec![std::path::PathBuf::from("/srv/upload/")]);
    }

    /// The `/./` pivot survives the daemon's argv sanitize under `--relative`.
    ///
    /// upstream: `options.c:2885` sanitizes every daemon positional with
    /// `SP_KEEP_DOT_DIRS`, and `util1.c:1362` turns that into
    /// `drop_dot_dirs = !relative_paths`. Under `--relative` the `.` component
    /// therefore survives all the way to `flist.c:2951`'s
    /// `strstr(fbuf, "/./")`, which splits the operand into `dir = sub` and
    /// `fn = file.txt` - so the wire name is `file.txt`.
    ///
    /// Dropping it here shipped `sub/file.txt` instead, and the receiver's
    /// `flist.c:1393` "rejecting unrequested file-list name: sub" killed the
    /// transfer with exit 4. Measured against the 3.5.1 daemon over
    /// `rsync://host/mod/sub/./file.txt`.
    #[test]
    fn resolve_sender_sources_keeps_the_dot_pivot_under_relative() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/sub/./file.txt".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", true, None);
        // Compared as raw bytes, NOT as `Path`: `Path::eq` walks `components()`,
        // which silently skips a `.`, so `sub/./file.txt` and `sub/file.txt`
        // compare EQUAL and the assertion could not fail. The kept dot is the
        // entire subject of this cell.
        let rendered: Vec<&std::ffi::OsStr> = sources.iter().map(|p| p.as_os_str()).collect();
        assert_eq!(
            rendered,
            vec![std::ffi::OsStr::new("/srv/upload/sub/./file.txt")]
        );
    }

    /// Without `--relative` the same operand loses the pivot, because
    /// upstream's `drop_dot_dirs` is `!relative_paths` and nothing downstream
    /// reads a `/./` split when `relative_paths` is off (`flist.c:2936` takes
    /// the `strrchr(fbuf, '/')` arm instead).
    #[test]
    fn resolve_sender_sources_drops_the_dot_pivot_without_relative() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/sub/./file.txt".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        // Raw bytes for the same reason as the `--relative` cell above.
        let rendered: Vec<&std::ffi::OsStr> = sources.iter().map(|p| p.as_os_str()).collect();
        assert_eq!(
            rendered,
            vec![std::ffi::OsStr::new("/srv/upload/sub/file.txt")]
        );
    }

    /// The axis is `--relative`, never the module root: a `..` is still
    /// collapsed under `--relative`, so `SP_KEEP_DOT_DIRS` cannot be read as
    /// "sanitize less". upstream: `util1.c:1402` - the `..` arm sits outside
    /// the `drop_dot_dirs` guard entirely.
    #[test]
    fn resolve_sender_sources_still_collapses_dotdot_under_relative() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/../../etc/passwd".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", true, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from("/srv/upload/etc/passwd")]
        );
    }

    /// A bare module root still resolves to the root under `--relative`; the
    /// kept `.` must not turn `mod` into a `mod/.` operand that the engine
    /// would walk through a different branch.
    #[test]
    fn resolve_sender_sources_module_root_unchanged_under_relative() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", true, None);
        // Raw bytes: `components()` also drops a TRAILING separator, and that
        // slash is the DOTDIR marker the engine reads (flist.c:2917-2922).
        let rendered: Vec<&std::ffi::OsStr> = sources.iter().map(|p| p.as_os_str()).collect();
        assert_eq!(rendered, vec![std::ffi::OsStr::new("/srv/upload/")]);
    }

    /// The receiver's destination rides the same axis - upstream sanitizes
    /// EVERY positional at `options.c:2882-2885`, dest included, so a
    /// `--relative` push keeps the dot component that `main.c:767`
    /// (`get_local_name`) then re-reads with `SP_KEEP_DOT_DIRS` as well.
    #[test]
    fn resolve_receiver_dest_keeps_the_dot_component_under_relative() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/dest/.".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", true);
        // Raw bytes: as a `Path`, `dest/.` and `dest` compare equal.
        assert_eq!(dest.as_os_str(), std::ffi::OsStr::new("/srv/upload/dest/."));
    }

    #[test]
    fn resolve_sender_sources_joins_single_file_subpath_with_module_root() {
        // upstream: flist.c:2908-2934 - a single-file sub-path positional is
        // joined with module_path so the sender walks exactly that one path
        // and the per-positional dir/fn split emits the basename.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/d1/d2/f2".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from("/srv/upload/d1/d2/f2")]
        );
    }

    #[test]
    fn resolve_sender_sources_preserves_trailing_slash_on_subdir() {
        // upstream: flist.c:2912-2922 - a trailing slash promotes the source
        // to DOTDIR_NAME; we must keep the slash intact so the sender's walk
        // emits "." with FLAG_TOP_DIR for the sub-directory's contents.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/d1/d2/".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        let lossy: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(lossy, vec!["/srv/upload/d1/d2/".to_owned()]);
    }

    // Upstream's `sanitize_path` copies each component THROUGH its trailing
    // slash (util1.c:1420) and only then examines the next one, so discarding a
    // `.` (util1.c:1382-1391) leaves that slash in the output: `d1/.` sanitizes
    // to `d1/`, not `d1`. The surviving slash is upstream's DOTDIR marker
    // (flist.c:2917-2922), and it is the `name_type != NORMAL_NAME` disjunct of
    // `link_stat(fbuf, &st, copy_dirlinks || name_type != NORMAL_NAME)`
    // (flist.c:3030) - so losing it makes a symlinked directory ship as a
    // symlink instead of its contents. oc split on `/`, dropped the `.` segment
    // AND its separator, and re-attached a slash only when the RAW tail ended in
    // one, which `d1/.` does not.
    //
    // ⚠ Asserts on the lossy STRING, not on PathBuf equality: `Path::new("a/")
    // == Path::new("a")` is TRUE because Path compares components and discards
    // a trailing separator, so a PathBuf assertion would pass both before and
    // after the fix and could not see the thing under test.
    #[test]
    fn resolve_sender_sources_keeps_the_dotdir_marker_on_a_trailing_dot() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/d1/d2/.".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        let lossy: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(lossy, vec!["/srv/upload/d1/d2/".to_owned()]);
    }

    // Same rule reached through the `..` arm: upstream backs `sanp` up to just
    // past the previous separator (util1.c:1405-1409), so `d1/d2/..` also ends
    // in a slash and also carries the marker.
    #[test]
    fn resolve_sender_sources_keeps_the_dotdir_marker_through_a_dotdot_collapse() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/d1/d2/..".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        let lossy: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(lossy, vec!["/srv/upload/d1/".to_owned()]);
    }

    // Non-vacuity companion for the two cells above: the marker must be EARNED,
    // never appended. Its verdict does not depend on the fix, so a green
    // companion beside a red pin proves the assertion is about the marker and
    // not about a resolver that decorates every source with a slash.
    #[test]
    fn resolve_sender_sources_does_not_invent_a_dotdir_marker() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/d1/d2".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        let lossy: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(lossy, vec!["/srv/upload/d1/d2".to_owned()]);
    }

    // The filed claim for the second defect was that every `.` operand is
    // stripped and nothing transfers. It is not: a lone `.` is short-circuited
    // to the module root WITH the marker before the collapse is ever reached.
    // Pinned so the claim cannot become true later.
    #[test]
    fn resolve_sender_sources_bare_dot_operand_keeps_the_module_root_marker() {
        let module_path = std::path::Path::new("/srv/upload");
        for tail in ["upload/.", "upload/./", "upload/./."] {
            let args = vec![".".to_owned(), tail.to_owned()];
            let sources = sender_sources(module_path, &args, "upload", false, None);
            let lossy: Vec<String> = sources
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                lossy,
                vec!["/srv/upload/".to_owned()],
                "`{tail}` names the module root with upstream's DOTDIR marker \
                 (flist.c:2929-2932); an empty list is the stripped-to-nothing \
                 shape the note claimed"
            );
        }
    }

    // Receiver-side counterpart of the sender pin: the same `sanitize_path`
    // rule feeds `get_local_name()`'s `trailing_slash` (main.c:784), which
    // decides whether a single incoming file lands INSIDE the destination or
    // renames it.
    #[test]
    fn resolve_receiver_dest_keeps_the_slash_through_a_trailing_dot_dir() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/realdir/.".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        assert_eq!(
            dest.as_os_str(),
            std::ffi::OsStr::new("/srv/upload/realdir/")
        );
    }

    #[test]
    fn resolve_sender_sources_collapses_parent_dir_under_module_root() {
        // The escape clamps at the module root instead of being refused, which
        // is what upstream serves. Containment still holds: the resolved source
        // is inside `/srv/upload`, so a chroot-less daemon leaks nothing.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/../etc/passwd".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from("/srv/upload/etc/passwd")]
        );
    }

    #[test]
    fn resolve_sender_sources_collapses_mid_path_parent_dir() {
        // `d1/../../secret`: `d1` is popped by the first `..`, the second has
        // nothing to pop and is discarded - upstream util1.c:1402-1410.
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload/d1/../../secret".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from("/srv/upload/secret")]
        );
    }

    #[test]
    fn resolve_sender_sources_collapse_never_escapes_the_module_root() {
        // CLASS assertion, not a single case: no amount of `..` may produce a
        // path outside the module root. This is the security property the old
        // reject was protecting, restated so the collapse must uphold it.
        let module_path = std::path::Path::new("/srv/upload");
        for tail in [
            "upload/..",
            "upload/../..",
            "upload/../../../../../../etc/shadow",
            "upload/a/../../../b",
            "upload/./../.././x",
        ] {
            let args = vec![".".to_owned(), tail.to_owned()];
            for src in sender_sources(module_path, &args, "upload", false, None) {
                assert!(
                    src.starts_with(module_path),
                    "{tail} resolved to {src:?}, which escapes {module_path:?}"
                );
            }
        }
    }

    #[test]
    fn resolve_sender_sources_strips_leading_slash_before_join() {
        let module_path = std::path::Path::new("/srv/upload");
        let args = vec![".".to_owned(), "upload//d1/d2/f2".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from("/srv/upload/d1/d2/f2")]
        );
    }

    // Glob expansion - upstream util1.c:940 glob_expand_module + util1.c:891
    // glob_expand. These tests cover the regression that surfaced as the
    // upstream `daemon` testsuite hanging on subtest 4 (`test-from/f*`):
    // without glob expansion the daemon walked a literal `<mod>/f*` that
    // did not exist, shipped an empty file list, and wire-deadlocked.

    #[test]
    fn resolve_sender_sources_glob_expands_module_relative_pattern() {
        // Recreate the upstream `daemon` testsuite layout: a module dir
        // with `foo/` and `bar/` subdirs. `test-from/f*` must expand to
        // `<mod>/foo` and leave `bar` alone, matching upstream's
        // glob_expand_module() behaviour.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::create_dir(module_path.join("foo")).expect("foo dir");
        std::fs::create_dir(module_path.join("bar")).expect("bar dir");
        std::fs::write(module_path.join("foo").join("one"), b"one\n").expect("foo/one");

        let args = vec![".".to_owned(), "mod/f*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("foo")]);
    }

    // WHY: the slash at the end asks for the contents of the directories. A
    // file is no match there, and `./` marks where names begin with -R. The
    // values are those of rsync 3.5.2.
    #[test]
    fn resolve_sender_sources_glob_keeps_the_spelling_of_the_pattern() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        for name in ["a", "b"] {
            std::fs::create_dir(module_path.join(name)).expect("mkdir");
            std::fs::write(module_path.join(name).join("x"), "").expect("file");
        }
        std::fs::write(module_path.join("plain"), "").expect("file");
        for (request, relative, sources) in [
            ("m/*/", false, &["a/", "b/"][..]),
            ("m/*/x", false, &["a/x", "b/x"]),
            ("m/*", false, &["a", "b", "plain"]),
            ("m/a/./*", true, &["a/./x"]),
            ("m/./*/x", true, &["./a/x", "./b/x"]),
        ] {
            let args = vec![".".to_owned(), request.to_owned()];
            let found = matched_sources(module_path, &args, "m", relative, None);
            let found: Vec<_> = found.iter().map(|path| path.as_os_str()).collect();
            let expected = sources.iter();
            let expected = expected.map(|path| format!("{}/{path}", module_path.display()).into());
            assert_eq!(
                found,
                expected.collect::<Vec<std::ffi::OsString>>(),
                "{request}"
            );
        }
    }

    // WHY: a wildcard must not name or send what the module hides. The rules
    // see the name without `./`.
    #[test]
    fn resolve_sender_sources_glob_leaves_out_hidden_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        for name in ["a", "b"] {
            std::fs::create_dir(module_path.join(name)).expect("mkdir");
            for file in ["x", "y"] {
                std::fs::write(module_path.join(name).join(file), "").expect("file");
            }
        }
        let hidden = ["b", "a/x"].map(|name| filters::FilterRule::exclude(name).anchor_to_root());
        let rules = filters::FilterSet::from_rules(hidden).expect("rules");
        for (request, sources) in [
            ("m/*", &["a"][..]),
            ("m/*/*", &["a/y"]),
            ("m/a/./*", &["a/./y"]),
            // Nothing matches, so the pattern itself is the source.
            ("m/b/*", &["b/*"]),
        ] {
            let args = vec![".".to_owned(), request.to_owned()];
            let found = matched_sources(module_path, &args, "m", true, Some(&rules));
            let found: Vec<_> = found.iter().map(|path| path.as_os_str()).collect();
            let expected = sources.iter();
            let expected = expected.map(|path| format!("{}/{path}", module_path.display()).into());
            assert_eq!(
                found,
                expected.collect::<Vec<std::ffi::OsString>>(),
                "{request}"
            );
        }
    }

    // WHY: the pattern was taken for a name, so a push to `d*` created a
    // directory `d*` next to the one it means.
    #[test]
    fn resolve_receiver_dest_expands_a_wildcard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::create_dir_all(module_path.join("d1/sub")).expect("mkdir");
        let rules = filters::FilterSet::from_rules([filters::FilterRule::exclude("/d1")]);
        let rules = rules.expect("rules");
        for (request, rules, relative, dest) in [
            ("m/d*", None, false, "d1"),
            ("m/d*/", None, false, "d1/"),
            ("m/./d*", None, false, "d1"),
            ("m/./d*", None, true, "./d1"),
            ("m/d*/s*", None, false, "d1/sub"),
            ("m/no*", None, false, "no*"),
            ("m/d*", Some(&rules), false, "d*"),
        ] {
            let args = vec![".".to_owned(), request.to_owned()];
            let paths = expand_request_paths(&args, "m", module_path, rules);
            let found = resolve_receiver_dest(module_path, paths.operands(), relative);
            let expected = format!("{}/{dest}", module_path.display());
            assert_eq!(found.as_os_str(), expected.as_str(), "{request}");
        }
    }

    // WHY: rsync 3.5.2 sends `--temp-dir . . m/d/` for `-T .`. A push that took
    // the word behind the first `.` wrote to the root of the module.
    #[test]
    fn a_dot_that_is_a_value_is_no_path() {
        let root = std::path::Path::new("/srv/m");
        for sent in [
            "--server -r --temp-dir . . m/d/",
            "--server -r --link-dest . --copy-dest . . m/d/",
            "--server -r -T . . m/d/",
            "--server -rT . . m/d/",
            "--server -r --temp-dir . --delete . m/d/",
            "--server -r --temp-dir=. . m/d/",
            "--server -re.iLsfxCIvu --partial . m/d/",
        ] {
            let args: Vec<String> = sent.split(' ').map(str::to_owned).collect();
            let dest = receiver_dest(root, &args, "m", false);
            assert_eq!(dest.as_os_str(), "/srv/m/d/", "{sent}");
            let sources = sender_sources(root, &args, "m", false, None);
            assert_eq!(sources, [std::path::PathBuf::from("/srv/m/d/")], "{sent}");
        }
        // No operand is left.
        for sent in ["--server --temp-dir .", "--server --temp-dir", "--server"] {
            let args: Vec<String> = sent.split(' ').map(str::to_owned).collect();
            assert_eq!(receiver_dest(root, &args, "m", false), root, "{sent}");
        }
    }

    // WHY: a name is only bytes; one that is not valid UTF-8 was left out. APFS
    // refuses such a name.
    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[test]
    fn resolve_sender_sources_glob_finds_a_name_that_is_not_utf_8() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let name = tmp.path().join(std::ffi::OsStr::from_bytes(b"\xe9"));
        std::fs::write(&name, "").expect("file");
        let args = vec![".".to_owned(), "m/*".to_owned()];
        let sources = matched_sources(tmp.path(), &args, "m", false, None);
        assert_eq!(sources, [name]);
    }

    #[test]
    fn resolve_sender_sources_glob_keeps_literal_when_no_match() {
        // upstream: util1.c:1000 - `glob.argc == save_argc` branch preserves
        // the literal arg when nothing matches so the sender surfaces a
        // normal link_stat failure (exit 23) instead of dropping silently.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::create_dir(module_path.join("bar")).expect("bar dir");

        let args = vec![".".to_owned(), "mod/z*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("z*")]);
    }

    #[test]
    fn resolve_sender_sources_glob_handles_question_mark() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::write(module_path.join("a"), b"a").expect("a");
        std::fs::write(module_path.join("ab"), b"ab").expect("ab");
        std::fs::write(module_path.join("b"), b"b").expect("b");

        // `?` matches exactly one character; `?b` must match only `ab`.
        let args = vec![".".to_owned(), "mod/?b".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("ab")]);
    }

    #[test]
    fn resolve_sender_sources_glob_handles_char_class() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::write(module_path.join("a"), b"a").expect("a");
        std::fs::write(module_path.join("b"), b"b").expect("b");
        std::fs::write(module_path.join("c"), b"c").expect("c");

        // `[ab]` matches `a` or `b` but not `c`.
        let args = vec![".".to_owned(), "mod/[ab]".to_owned()];
        let mut sources = matched_sources(module_path, &args, "mod", false, None);
        sources.sort();
        assert_eq!(sources, vec![module_path.join("a"), module_path.join("b")]);
    }

    #[test]
    fn resolve_sender_sources_glob_matches_dotfiles_like_upstream() {
        // upstream: util1.c:896-902 - the daemon glob is wildmatch() over a
        // readdir() loop that skips ONLY `.` and `..`, never other dotfiles
        // (it is not POSIX glob(3)). Measured against upstream 3.5.0: a
        // daemon pull of `mod/*` serves `.hidden` alongside `visible`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::write(module_path.join(".hidden"), b"hidden").expect(".hidden");
        std::fs::write(module_path.join("visible"), b"visible").expect("visible");

        let args = vec![".".to_owned(), "mod/*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(
            sources,
            vec![module_path.join(".hidden"), module_path.join("visible")]
        );
    }

    // Unix-only: the fixture name `a*` is unrepresentable on Windows
    // filesystems, so the scenario cannot arise on a Windows-hosted module.
    #[cfg(unix)]
    #[test]
    fn resolve_sender_sources_glob_backslash_escapes_star() {
        // upstream: util1.c:901 - the daemon glob matches each dirent with
        // wildmatch(), where a pattern `\` escapes the next char
        // (lib/wildmatch.c:86). `a\*` must match only the literal name `a*`.
        // Measured against upstream 3.5.0: a daemon pull of `mod/a\*` serves
        // the file literally named `a*` and nothing else.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::write(module_path.join("a*"), b"star").expect("a*");
        std::fs::write(module_path.join("ab.txt"), b"ab").expect("ab.txt");

        let args = vec![".".to_owned(), "mod/a\\*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("a*")]);
    }

    // Unix-only: a Windows filename cannot contain `\`, so the
    // literal-backslash fixture `a\b.txt` is unrepresentable there.
    #[cfg(unix)]
    #[test]
    fn resolve_sender_sources_glob_backslash_escapes_literal_char() {
        // upstream: lib/wildmatch.c:86-91 - `\b` in a pattern means a literal
        // `b`, NOT a literal backslash. `a\b*` therefore matches `ab.txt` and
        // must NOT match the literal-backslash name `a\b.txt`. Measured
        // against upstream 3.5.0: the daemon serves `ab.txt` for `mod/a\b*`
        // (the client's own implied-include rule then rejects it - that side
        // is pinned in the filters crate).
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::write(module_path.join("a\\b.txt"), b"bs").expect("a\\b.txt");
        std::fs::write(module_path.join("ab.txt"), b"ab").expect("ab.txt");

        let args = vec![".".to_owned(), "mod/a\\b*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("ab.txt")]);
    }

    // Runs on EVERY platform, unlike the two escape tests above: `[`, `]` and
    // `x` are all legal in a Windows filename, so the fixture is
    // representable there and this is a live Windows assertion rather than a
    // reasoned one.
    //
    // It was `#[cfg(unix)]` while `expand_relative_glob` walked
    // `std::path::Component`s, because on Windows that split `[\]]*` at the
    // `\` into the segments `[` and `]]*` and the pattern never reached the
    // matcher intact. Splitting on `/` alone (upstream util1.c:885) closes
    // that, so the gate comes off and the Windows CI cell now executes it.
    #[test]
    fn resolve_sender_sources_glob_class_with_escaped_bracket() {
        // upstream: lib/wildmatch.c:154-161 - inside a `[...]` class a `\`
        // escapes the next char, so `[\]]*` is a class holding `]`. Measured
        // against upstream 3.5.0: a daemon pull of `mod/[\]]*` serves the
        // file named `]x`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::write(module_path.join("]x"), b"bracket").expect("]x");
        std::fs::write(module_path.join("ax"), b"ax").expect("ax");

        let args = vec![".".to_owned(), "mod/[\\]]*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("]x")]);
    }

    #[test]
    fn resolve_sender_sources_non_glob_paths_bypass_expansion() {
        // Plain paths without glob metachars must fall through unchanged,
        // even when the file does not exist on disk - upstream defers the
        // existence check to the sender's link_stat.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();

        let args = vec![".".to_owned(), "mod/missing/file".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("missing/file")]);
    }

    #[test]
    fn resolve_sender_sources_glob_expands_a_nested_segment() {
        // upstream: util1.c:885 - `glob_match()` peels one `/`-separated
        // segment per recursion, so a metacharacter in a LATER segment expands
        // against the directory the earlier literal segments reached. Runs on
        // every platform: `/` is a separator everywhere, so this pins that
        // moving off `Path::components()` did not cost multi-segment globbing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::create_dir(module_path.join("d1")).expect("d1");
        std::fs::write(module_path.join("d1").join("f1"), b"1").expect("f1");
        std::fs::write(module_path.join("d1").join("other"), b"o").expect("other");

        let args = vec![".".to_owned(), "mod/d1/f*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, vec![module_path.join("d1").join("f1")]);
    }

    // The Windows arm of the backslash-escape rule. It needs no odd fixture
    // name, so unlike the three `#[cfg(unix)]` escape tests above it is
    // expressible on a Windows filesystem.
    //
    // ⚠ This test is compile-checked from the development host via
    // `cargo check -p daemon --all-targets --target x86_64-pc-windows-msvc`;
    // it is executed only by the `Windows (stable)` CI cell.
    #[cfg(windows)]
    #[test]
    fn resolve_sender_sources_glob_backslash_is_escape_not_separator_windows() {
        // upstream: util1.c:885 `glob_match()` finds segment boundaries with
        // `strchr(arg, '/')` and has no `\` arm on any platform, while
        // lib/wildmatch.c:86 makes `\` escape the following pattern byte. So
        // `a\*` is ONE segment denoting the literal name `a*`. A Windows
        // filesystem cannot hold a file named `a*`, so upstream matches
        // nothing and `glob_expand()` preserves the literal arg
        // (util1.c:1000, the `glob.argc == save_argc` branch).
        //
        // `Path::components()` splits on `\` as well as `/` on Windows, so the
        // previous implementation read `a\*` as the segments `a` and `*`,
        // descended into the directory `a` and served every entry it held -
        // files the client never named. That is the escape/separator
        // conflation this pins closed.
        let tmp = tempfile::tempdir().expect("tempdir");
        let module_path = tmp.path();
        std::fs::create_dir(module_path.join("a")).expect("dir a");
        std::fs::write(module_path.join("a").join("x"), b"x").expect("a/x");

        let args = vec![".".to_owned(), "mod/a\\*".to_owned()];
        let sources = matched_sources(module_path, &args, "mod", false, None);

        let literal = std::path::PathBuf::from(format!("{}/a\\*", module_path.display()));
        assert_eq!(
            sources,
            vec![literal],
            "an unmatched escaped pattern must survive verbatim"
        );
        assert!(
            !sources.contains(&module_path.join("a").join("x")),
            "the `\\` escape was consumed as a path separator and leaked <mod>/a/x"
        );
    }

    // Cross-platform parity for daemon sub-path resolution.
    //
    // The oc-rsync daemon never runs on Windows (preflight refuses), but a
    // Windows CLIENT can connect to a Linux daemon and trigger the same
    // `resolve_sender_sources` / `resolve_receiver_dest` helpers server-side.
    // These tests pin that the resolvers produce semantically-correct paths
    // when the module's on-disk path is in Windows drive-letter form, so a
    // future refactor that ports the daemon to Windows (or that runs these
    // helpers from a Windows host for any reason) cannot silently regress.
    //
    // The helpers join module-relative tails with a literal `/` regardless of
    // host OS (upstream `util1.c pathjoin()`), and Windows accepts mixed `/`
    // and `\` separators inside Win32 paths. The asserts below lock the exact
    // byte sequence the resolver must emit so the trailing-slash preservation
    // (upstream `flist.c:2912-2922 DOTDIR_NAME`) and the leading-separator
    // strip both survive Windows path encodings.
    //
    // This is the Windows cross-platform parity attestation - no wire-format change, no
    // separator translation, just bytes-in / bytes-out coverage.

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_sender_sources_joins_with_forward_slash_on_windows_module_root() {
        // Windows daemon-mode module path with backslash separators must
        // accept module-relative positional tails and emit a joined path
        // whose suffix is exactly the literal `/<tail>` upstream's
        // pathjoin() would produce. Windows treats `C:\srv\upload/d1/d2/f2`
        // as a valid path so the sender's symlink_metadata call resolves
        // correctly without per-host separator translation.
        let module_path = std::path::Path::new(r"C:\srv\upload");
        let args = vec![".".to_owned(), "upload/d1/d2/f2".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from(r"C:\srv\upload/d1/d2/f2")]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_sender_sources_preserves_trailing_slash_on_windows_module_root() {
        // Trailing-slash promotion to DOTDIR_NAME (upstream flist.c:2912-2922)
        // must survive on Windows hosts. The resolver detects the trailing
        // separator via byte-level check that already accepts both `/` and
        // `\` (client_args.rs:478), so a Windows client request like
        // `rsync://h/mod/d1/d2/` round-trips with the slash intact.
        let module_path = std::path::Path::new(r"C:\srv\upload");
        let args = vec![".".to_owned(), "upload/d1/d2/".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        let lossy: Vec<String> = sources
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(lossy, vec![r"C:\srv\upload/d1/d2/".to_owned()]);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_sender_sources_accepts_backslash_terminated_module_root_on_windows() {
        // If the on-disk module path ends in `\` (e.g. an admin pasted
        // `C:\srv\upload\` into oc-rsyncd.conf), the resolver must NOT
        // double-insert a separator before the sub-path tail. The
        // needs_leading_sep check accepts trailing `\` as a valid separator
        // for Windows roots, so the joined output stays semantically equal
        // to the no-trailing-slash form rather than producing `C:\srv\upload\\d1`.
        let module_path = std::path::Path::new(r"C:\srv\upload\");
        let args = vec![".".to_owned(), "upload/d1/d2/f2".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        // The exact emitted bytes are `C:\srv\upload\` + `d1/d2/f2` because
        // the resolver detects the trailing `\` as an existing separator and
        // suppresses its own `/` insertion. The result is still a valid
        // Windows path: Win32 accepts mixed `/` and `\`.
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from(r"C:\srv\upload\d1/d2/f2")]
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_sender_sources_collapses_parent_dir_on_windows() {
        // The collapse must behave identically on every host, and must still
        // join with a literal `/` (upstream pathjoin) rather than `\`, because
        // the result is compared against module-relative wire names.
        let module_path = std::path::Path::new(r"C:\srv\upload");
        let args = vec![".".to_owned(), "upload/../etc/passwd".to_owned()];
        let sources = sender_sources(module_path, &args, "upload", false, None);
        assert_eq!(
            sources,
            vec![std::path::PathBuf::from(r"C:\srv\upload/etc/passwd")]
        );
    }

    /// A `\` before `..` separates once Windows opens the path. The operand
    /// must stay in the module as one with `/` does.
    #[cfg(windows)]
    #[test]
    fn a_backslash_does_not_carry_an_operand_out_of_the_module() {
        let module_path = std::path::Path::new(r"C:\srv\mod.");
        let args = vec![".".to_owned(), r"mod/a\..\..\x".to_owned()];
        let sources = sender_sources(module_path, &args, "mod", false, None);
        assert_eq!(sources, [std::path::PathBuf::from(r"C:\srv\mod./x")]);
        let dest = receiver_dest(module_path, &args, "mod", false);
        assert_eq!(dest, std::path::Path::new(r"C:\srv\mod./x"));
    }

    /// A wildcard anywhere in the operand sends it through the expansion, which
    /// joins one segment at a time. The segment before the wildcard names a
    /// real directory outside the module here.
    #[cfg(windows)]
    #[test]
    fn a_wildcard_operand_does_not_leave_the_module() {
        let temp = tempfile::tempdir().expect("tempdir");
        let module = temp.path().join("mod");
        let outside = temp.path().join("outside");
        for dir in [&module, &outside] {
            std::fs::create_dir(dir).expect("create directory");
        }
        std::fs::write(outside.join("f"), "f").expect("write outside");
        std::fs::write(module.join("f"), "f").expect("write inside");
        let outside = outside.to_str().expect("UTF-8 path");
        let expand = |tail: &str| {
            let args = vec![".".to_owned(), format!("mod/{tail}/*")];
            sender_sources(&module, &args, "mod", false, None)
        };
        assert_eq!(expand("."), [module.join("f")], "the expansion works");
        for tail in [
            outside,
            &outside[2..],
            &format!(r"\\localhost\{}${}", &outside[..1], &outside[2..]),
            &outside.replace('\\', "/"),
            "C:",
            r"..\outside",
        ] {
            for source in expand(tail) {
                assert!(source.starts_with(&module), "{tail}: {source:?}");
                assert!(!source.is_file(), "{tail}: {source:?}");
            }
        }
    }

    /// `f::$DATA` is another name for the contents of `f`, which a rule that
    /// hides `f` does not match.
    #[cfg(windows)]
    #[test]
    fn an_operand_names_no_data_stream() {
        let module = std::path::Path::new(r"C:\srv\mod");
        for tail in ["f::$DATA", "C:x", "a/C:/x"] {
            let args = vec![".".to_owned(), format!("mod/{tail}")];
            let stored = tail.replace(':', "\u{f03a}");
            let wanted = std::path::PathBuf::from(format!(r"C:\srv\mod/{stored}"));
            let sources = sender_sources(module, &args, "mod", false, None);
            assert_eq!(sources, std::slice::from_ref(&wanted));
            assert_eq!(receiver_dest(module, &args, "mod", false), wanted);
        }
    }

    /// Every option that names a directory or a list goes through one
    /// function. None of these values may name the drive.
    #[cfg(windows)]
    #[test]
    fn an_option_directory_does_not_name_a_drive() {
        use std::path::Path;

        let root = Path::new(r"\\?\C:\srv\mod.");
        let dest = Path::new("C:/srv/mod./sub/");
        for given in [
            r"C:\x",
            "C:x",
            r"\x",
            r"\\srv\share\x",
            "/C:/x",
            "/a/C:/x",
            "a/C:/x",
            "./C:/x",
            "x/../C:/y",
            r"a\C:\x",
            "file::$DATA",
        ] {
            let given = Path::new(given);
            for path in [
                clamp_basis_to_module(given, dest, root),
                sanitize_files_from(given, root),
            ] {
                assert!(path.starts_with(root), "{given:?}: {path:?}");
            }
            for path in [
                clamp_basis_to_module(given, dest, root),
                sanitize_files_from(given, root),
                sanitize_partial_dir(given, dest, root),
                sanitize_backup_dir(given, root),
            ] {
                // A value that is not below the module is a relative one.
                let below = path.strip_prefix(root).unwrap_or(&path);
                assert!(!below.has_root(), "{given:?}: {path:?}");
                assert!(
                    !below.to_string_lossy().contains(':'),
                    "{given:?}: {path:?}"
                );
            }
        }
    }

    /// The module's rules are asked about the path that is opened, below the
    /// module root. A spelling with a drive or a share must name a directory
    /// there and nothing else.
    #[cfg(windows)]
    #[test]
    fn every_spelling_of_a_basis_directory_opens_one_below_the_module() {
        use std::path::Path;

        let root = Path::new(r"\\?\C:\srv\mod");
        for (given, name) in [
            ("secret", "secret"),
            ("x/../secret", "secret"),
            (r"x\..\secret", "secret"),
            ("C:secret", "secret"),
            (r"C:\secret", "secret"),
            (r"\\srv\share\secret", "secret"),
            (r"\\?\C:\secret", "secret"),
            (r"\\?\C:\/secret", "secret"),
            (r"\\?\C:\/x/y/secret", r"x\y\secret"),
            (r"\\?\C:\a\/x/y", r"a\x\y"),
            (r"\\?\C:\x/../secret", "secret"),
            (r"\\?\C:\x/..\secret", "secret"),
            (r"\\?\C:\a/./secret", r"a\secret"),
            (r"\\?\C:\/", ""),
            (r"\\?\C:\//", ""),
            (r"\\?\C:\a/C:/secret", "a\\C\u{f03a}\\secret"),
            (r"\\?\UNC\srv\share\/x/y/secret", r"x\y\secret"),
            ("old.", "old."),
            ("a b ", "a b "),
            ("a/C:x", "a\\C\u{f03a}x"),
        ] {
            assert_eq!(
                clamp_basis_to_module(Path::new(given), root, root),
                root.join(name),
                "{given:?}"
            );
        }
    }

    /// The one join of a client's name onto the module, for a root in either
    /// form.
    #[cfg(windows)]
    #[test]
    fn a_joined_name_stays_below_the_module() {
        for root in [r"C:\srv\mod.", r"\\?\C:\srv\mod."] {
            let root = std::path::Path::new(root);
            for (name, below) in [
                ("a/f", r"a\f"),
                ("a/./f", r"a\f"),
                (r"a\.\f", r"a\f"),
                ("a//f", r"a\f"),
                (r"a\\f", r"a\f"),
                (r"C:\x", "C\u{f03a}\\x"),
                ("C:x", "C\u{f03a}x"),
                (r"\x", "x"),
                (r"\\srv\share\x", r"srv\share\x"),
                (r"..\x", "x"),
                (r"a\..\..\x", "x"),
                (r"\\?\/..\/..\/..\x", "x"),
                ("f::$DATA", "f\u{f03a}\u{f03a}$DATA"),
                ("", ""),
            ] {
                assert_eq!(
                    join_module_relative(root, name),
                    root.join(below),
                    "{name:?} below {root:?}"
                );
            }
        }
        // As text, because `Path` equality skips a `.` part: only `/./` is a
        // place where `--relative` splits.
        let text = |name| join_module_relative(std::path::Path::new("C:/m"), name);
        for (name, joined) in [
            ("a/./f", "C:/m/a/./f"),
            (r"a\.\f", "C:/m/a/f"),
            (r"a\\f", "C:/m/a/f"),
            (r".\f", "C:/m/f"),
            (r"a\", "C:/m/a"),
            (r"a\x\..\.\f", "C:/m/a/f"),
        ] {
            assert_eq!(text(name).as_os_str(), joined, "{name:?}");
        }
    }

    /// Outside Windows `:` and `\` are bytes of a name, and the join adds
    /// nothing but one `/`.
    #[cfg(unix)]
    #[test]
    fn a_joined_name_keeps_its_bytes_on_unix() {
        use std::os::unix::ffi::OsStrExt;

        for name in [&b"C:\\x"[..], b"f::$DATA", b"a\\..\\x/", b"\xff"] {
            let joined = join_module_relative(
                std::path::Path::new("/srv/mod"),
                std::ffi::OsStr::from_bytes(name),
            );
            assert_eq!(
                joined.as_os_str().as_bytes(),
                [&b"/srv/mod/"[..], name].concat()
            );
        }
    }

    /// A rule that hides a file also hides it from an option that names it in
    /// a way only Windows resolves.
    #[cfg(windows)]
    #[test]
    fn a_hidden_rule_file_is_refused_under_every_spelling() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("hid")).expect("create directory");
        std::fs::write(temp.path().join("hid/rules"), "- x\n").expect("write rules");
        let literal = fast_io::literal_path(temp.path()).expect("literal root");
        let plain = fast_io::plain_path(&literal);
        let hide = [FilterRuleWireFormat::exclude("/hid/rules".to_owned())];
        for root in [&*literal, &*plain] {
            for name in [
                r"hid/rules",
                r"hid\rules",
                r"x\..\hid\rules",
                r".\hid\rules",
                r"hid\.\rules",
                r"hid\\rules",
            ] {
                let args = [format!("--exclude-from={name}")];
                assert!(
                    matches!(
                        build_argv_filter_rules(&args, &hide, root),
                        Err(ArgvFilterRefusal::Rejected)
                    ),
                    "{name} below {root:?}"
                );
            }
        }
    }

    /// The canonical root is a `\\?\` path and the operand is not. Compared as
    /// they stand, a destination that does not exist yet would count as the
    /// module root, and `../01` would name another directory.
    #[cfg(windows)]
    #[test]
    fn a_new_destination_is_found_below_the_literal_module_root() {
        let root = std::path::Path::new(r"\\?\C:\srv\mod.");
        let dest = std::path::Path::new("C:/srv/mod./sub/new/");
        assert_eq!(
            destination_below_root(dest, root),
            std::path::Path::new(r"sub\new")
        );
        assert_eq!(
            clamp_basis_to_module(std::path::Path::new("../01"), dest, root),
            std::path::Path::new(r"\\?\C:\srv\mod.\sub\01")
        );
    }

    /// A name from the client's options reads no file outside the module.
    #[cfg(windows)]
    #[test]
    fn a_client_filter_file_does_not_leave_the_module() {
        let temp = tempfile::tempdir().expect("tempdir");
        let module = temp.path().join("mod");
        std::fs::create_dir(&module).expect("create module");
        std::fs::write(module.join("rules"), "- in\n").expect("write rules");
        let outside = temp.path().join("outside");
        std::fs::write(&outside, "- out\n").expect("write outside");
        let root = fast_io::literal_path(&module).expect("literal root");
        assert!(open_module_file(&root, "rules").is_ok());
        for name in [
            r"..\outside",
            outside.to_str().expect("UTF-8 path"),
            "rules::$DATA",
        ] {
            let refused = open_module_file(&root, name)
                .err()
                .map(|error| error.kind());
            assert_eq!(refused, Some(std::io::ErrorKind::NotFound), "{name}");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_receiver_dest_joins_subpath_with_windows_module_root() {
        // Receiver-side parity: the Windows client's push destination must
        // resolve under the module root with the trailing slash preserved
        // so `--delete` and the receiver's `get_local_name` branch behave
        // the same way they do on Linux.
        let module_path = std::path::Path::new(r"C:\srv\upload");
        let args = vec![".".to_owned(), "upload/realdir/".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        // Path::join uses the host separator on Windows, so a trailing
        // slash on the positional collapses into a backslash-terminated
        // PathBuf. The assertion compares via Path equality so the
        // platform's path-normalisation rules (case-insensitive drive
        // letter, separator equivalence) decide equality.
        assert_eq!(dest, std::path::PathBuf::from(r"C:\srv\upload\realdir/"));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_receiver_dest_rejoins_unix_absolute_under_windows_module_root() {
        // A client-supplied positional that starts with `/` is host-absolute
        // on Linux but drive-relative on Windows. Either way the resolver
        // strips the leading separator and rejoins so the destination cannot
        // escape the module root. This pins the cross-platform SEC-1.q
        // containment guarantee on Windows hosts.
        let module_path = std::path::Path::new(r"C:\srv\upload");
        let args = vec![".".to_owned(), "/etc/passwd".to_owned()];
        let dest = receiver_dest(module_path, &args, "upload", false);
        // After stripping the leading `/`, the resolver hands the bare
        // string `etc/passwd` to Path::join, which prepends the host
        // separator (`\` on Windows) but does not rewrite the embedded
        // `/`. The result is byte-identical to `C:\srv\upload\etc/passwd`,
        // which Windows still treats as a valid path because Win32 accepts
        // mixed separators.
        assert_eq!(dest, std::path::PathBuf::from(r"C:\srv\upload\etc/passwd"));
        // The destination must still live under the module root regardless
        // of separator mixing - this is the SEC-1.q containment guarantee.
        assert!(dest.starts_with(module_path));
    }

    // Ground-truth `safe_arg` reference port of upstream
    // `options.c:2548-2603` (rsync 3.4.4), option-arg branch only:
    //
    //   opt != NULL  =>  is_filename_arg = 0
    //   escapes = WILD_CHARS SHELL_CHARS
    //   WILD_CHARS  = "*?[]"
    //   SHELL_CHARS = "!#$&;|<>(){}\"'` \t\\"
    //
    // Used by the round-trip parity tests below to assert that the daemon's
    // `unbackslash_arg` reverses every character upstream's client-side
    // `safe_arg` is allowed to emit. Independent of the oc-rsync
    // `safe_arg_for_daemon` implementation so the contract is locked
    // against upstream wire output rather than against our own escape code.
    fn upstream_safe_arg_option(opt: &str, value: &str) -> String {
        const SHELL_CHARS: &[u8] = b"!#$&;|<>(){}\"'` \t\\";
        const WILD_CHARS: &[u8] = b"*?[]";
        let mut out = String::with_capacity(opt.len() + value.len() + 8);
        out.push_str(opt);
        if !opt.is_empty() {
            out.push('=');
        }
        for &byte in value.as_bytes() {
            if byte == b'\\' {
                // upstream options.c:3300-3302 - option args
                // (is_filename_arg=0) always double a literal backslash.
                out.push('\\');
            } else if WILD_CHARS.contains(&byte) || SHELL_CHARS.contains(&byte) {
                out.push('\\');
            }
            out.push(byte as char);
        }
        out
    }

    // Lock the contract that the daemon's `unbackslash_arg`
    // reverses every escape upstream's `safe_arg` can emit for an option
    // arg. The asymmetric case is `--groupmap=*:GID` (upstream issue #829):
    // a 3.4.3+ non-protect_args client wraps the value with
    // `safe_arg("--groupmap", ...)`, which backslash-escapes `*` (a
    // `WILD_CHARS` member). The daemon must reverse the escape before
    // option parsing, or `--groupmap=\*:GID` reaches `parse_name_map()`
    // and the wildcard silently mismatches.
    //
    // upstream: options.c:3246-3310 safe_arg() (client-side escape)
    // upstream: io.c:1575-1584 unbackslash_arg() (daemon-side un-escape)
    #[test]
    fn unbackslash_arg_reverses_upstream_safe_arg_groupmap_wildcard() {
        let original = "--groupmap=*:42";
        let escaped = upstream_safe_arg_option("--groupmap", "*:42");
        assert_eq!(escaped, "--groupmap=\\*:42");
        assert_eq!(unbackslash_arg(&escaped), original);
    }

    // upstream: options.c:3251 - `escapes = WILD_CHARS SHELL_CHARS`
    // for option args. The daemon's `unbackslash_arg` must reverse every
    // member of that set: `*?[]` (wildcards) plus `!#$&;|<>(){}\"'` \t\\`
    // (shell). A regression that drops any character from the un-escape
    // set would resurface upstream #829 for that character.
    #[test]
    fn unbackslash_arg_reverses_every_safe_arg_escape_character() {
        let escape_chars = [
            '*', '?', '[', ']', '!', '#', '$', '&', ';', '|', '<', '>', '(', ')', '{', '}', '"',
            '\'', '`', ' ', '\t', '\\',
        ];
        for &ch in &escape_chars {
            let value = format!("prefix{ch}suffix");
            let escaped = upstream_safe_arg_option("--groupmap", &value);
            // Every escape char must appear backslash-prefixed in the
            // upstream escape output so the round-trip below exercises
            // that specific char.
            assert!(
                escaped.contains(&format!("\\{ch}")),
                "upstream safe_arg should backslash-escape {ch:?}; got {escaped:?}",
            );
            let round_trip = unbackslash_arg(&escaped);
            assert_eq!(
                round_trip,
                format!("--groupmap={value}"),
                "unbackslash_arg must reverse safe_arg escape for {ch:?}",
            );
        }
    }

    // Round-trip parity for the wildcard family across `--usermap` and
    // `--groupmap` together. Mirrors upstream `options.c:3657-3660` which
    // routes both options through `safe_arg("--usermap"|"--groupmap", ...)`.
    #[test]
    fn unbackslash_arg_round_trips_usermap_groupmap_wildcards() {
        for (opt, value) in [
            ("--usermap", "*:1234"),
            ("--groupmap", "*:1234"),
            ("--usermap", "alice:bob,*:1234"),
            ("--groupmap", "wheel:0,*:1234"),
            ("--groupmap", "*:1234;dangerous"),
        ] {
            let original = format!("{opt}={value}");
            let escaped = upstream_safe_arg_option(opt, value);
            assert_eq!(
                unbackslash_arg(&escaped),
                original,
                "round-trip failed for {original:?} (escaped to {escaped:?})",
            );
        }
    }

    // upstream: authenticate.c:529-532 - an authenticated user's `:ro` suffix
    // forces read_only=1, `:rw` forces read_only=0. The per-user override must
    // win over the module's own `read only` for the session; otherwise a
    // `name:rw` user could never push to a `read only = yes` module and, worse,
    // a `name:ro` user could write to a `read only = no` module (a privilege
    // escalation). These tests pin that the override is honoured in both
    // directions and that an unsuffixed user leaves the module default intact.
    #[test]
    fn auth_ro_suffix_forces_read_only_for_session() {
        // `read only = no` module, but the user is pinned to `:ro`.
        assert!(access_effective_read_only(false, UserAccessLevel::ReadOnly));
    }

    #[test]
    fn auth_rw_suffix_forces_writable_for_session() {
        // `read only = yes` module, but the user is pinned to `:rw`.
        assert!(!access_effective_read_only(
            true,
            UserAccessLevel::ReadWrite
        ));
    }

    #[test]
    fn auth_default_access_preserves_module_read_only() {
        // No suffix: the module's own `read only` setting stands unchanged.
        assert!(access_effective_read_only(true, UserAccessLevel::Default));
        assert!(!access_effective_read_only(false, UserAccessLevel::Default));
    }

    #[test]
    fn auth_deny_access_preserves_module_read_only() {
        // `:deny` is refused before reaching read-only resolution, so it never
        // relaxes the module default: a denied user must not gain write access.
        assert!(access_effective_read_only(true, UserAccessLevel::Deny));
    }

    // upstream: clientserver.c:1233-1234 - `if (lp_ignore_errors(module_id))
    // ignore_errors = 1;` forces error-tolerant deletion for the session.
    #[test]
    fn module_ignore_errors_forces_config_flag() {
        let module = ModuleDefinition {
            ignore_errors: true,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        assert!(!cfg.deletion.ignore_errors);
        apply_module_transfer_directives(&module, &mut cfg);
        assert!(cfg.deletion.ignore_errors);
    }

    #[test]
    fn module_without_ignore_errors_leaves_config_untouched() {
        let module = ModuleDefinition::default();
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&module, &mut cfg);
        assert!(!cfg.deletion.ignore_errors);
    }

    // upstream: clientserver.c:1211-1213 - "The default is to use the user's
    // setting unless the module sets True or False": an unset `open noatime`
    // keeps the client's --open-noatime / --no-open-noatime, while yes and no
    // both replace it. Rows: (module value, client flag, session flag).
    #[test]
    fn module_open_noatime_overrides_the_client_only_when_set() {
        for (module_value, client, expected) in [
            (None, false, false),
            (None, true, true),
            (Some(true), false, true),
            (Some(true), true, true),
            (Some(false), false, false),
            (Some(false), true, false),
        ] {
            let module = ModuleDefinition {
                open_noatime: module_value,
                ..Default::default()
            };
            let mut cfg = ServerConfig::default();
            cfg.write.open_noatime = client;
            apply_module_transfer_directives(&module, &mut cfg);
            assert_eq!(
                cfg.write.open_noatime, expected,
                "module {module_value:?}, client {client}"
            );
        }
    }

    // upstream: clientserver.c:1328-1331 - `numeric ids = yes` forces
    // `numeric_ids = -1` for the session (NOT `1`), except under chroot when a
    // `name converter` is configured (the converter maps names inside the
    // chroot). The `-1` sentinel is load-bearing: it suppresses local name
    // resolution but keeps the uid/gid name-list on the wire, so a real
    // upstream client (whose own `numeric_ids` is `0`) still transmits the
    // list and the receiver must read it. Collapsing this into the explicit
    // `1` state (which drops the list) desyncs the receiver: it skips the
    // name-list read and misreads those bytes as the next NDX. This test pins
    // the daemon-forced state to `DaemonForced` so a future refactor cannot
    // silently reintroduce the wire desync.
    /// upstream: clientserver.c:922-935, 1328-1331 - a rootless daemon whose
    /// chroot probe fails runs the module unchrooted, so an unset `numeric ids`
    /// is not forced and names still map.
    #[test]
    fn failed_chroot_probe_leaves_unset_numeric_ids_unforced() {
        let unset = ModuleDefinition {
            use_chroot: true,
            use_chroot_explicit: false,
            ..Default::default()
        };
        let settled = settle_use_chroot(&unset, None, || Err(io::Error::from_raw_os_error(1)));
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&settled, &mut cfg);
        assert!(cfg.flags.numeric_ids.is_off());
    }

    #[test]
    fn module_numeric_ids_forces_daemon_forced_state() {
        let module = ModuleDefinition {
            numeric_ids: Some(true),
            use_chroot: false,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        assert!(cfg.flags.numeric_ids.is_off());
        apply_module_transfer_directives(&module, &mut cfg);
        // Daemon-forced, not client-explicit: keeps the wire name-list.
        assert_eq!(
            cfg.flags.numeric_ids,
            core::server::NumericIds::DaemonForced
        );
        // Local name resolution is suppressed (numeric owner preserved) ...
        assert!(cfg.flags.numeric_ids.maps_numeric());
        // ... but the wire name-list is NOT dropped (upstream `numeric_ids <= 0`).
        assert!(!cfg.flags.numeric_ids.is_explicit());
    }

    // A client that explicitly passed --numeric-ids is already in the Explicit
    // state; the daemon directive must not downgrade it and the wire list stays
    // dropped (upstream `!numeric_ids` at clientserver.c:1328 is false for `1`).
    #[test]
    fn client_explicit_numeric_ids_not_downgraded_by_module() {
        let module = ModuleDefinition {
            numeric_ids: Some(true),
            use_chroot: false,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        cfg.flags.numeric_ids = core::server::NumericIds::Explicit;
        apply_module_transfer_directives(&module, &mut cfg);
        assert_eq!(cfg.flags.numeric_ids, core::server::NumericIds::Explicit);
        assert!(cfg.flags.numeric_ids.is_explicit());
    }

    #[test]
    fn module_numeric_ids_suppressed_by_chroot_name_converter() {
        // upstream: under chroot, a configured name converter means names can
        // still be mapped, so numeric ids is NOT forced on.
        let module = ModuleDefinition {
            numeric_ids: Some(true),
            use_chroot: true,
            name_converter: Some("/usr/bin/nc".to_owned()),
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&module, &mut cfg);
        assert!(cfg.flags.numeric_ids.is_off());
    }

    #[test]
    fn module_numeric_ids_forced_under_chroot_without_name_converter() {
        let module = ModuleDefinition {
            numeric_ids: Some(true),
            use_chroot: true,
            name_converter: None,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&module, &mut cfg);
        assert_eq!(
            cfg.flags.numeric_ids,
            core::server::NumericIds::DaemonForced
        );
    }

    #[test]
    fn module_without_numeric_ids_leaves_config_untouched() {
        let module = ModuleDefinition {
            numeric_ids: Some(false),
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&module, &mut cfg);
        assert!(cfg.flags.numeric_ids.is_off());
    }

    // upstream: clientserver.c:1328-1331 - under chroot the BOOL3 test is
    // `lp_numeric_ids(module_id) != False`, so an UNSET `numeric ids`
    // (`None`, the daemon default) forces numeric ids on. Inside the chroot
    // there is no `/etc/passwd`, so name<->id resolution is impossible and the
    // transfer must fall back to numeric ids. A default-config chrooted module
    // must therefore behave as `numeric ids = yes`, not do name-based mapping.
    #[test]
    fn module_unset_numeric_ids_forced_under_chroot() {
        let module = ModuleDefinition {
            numeric_ids: None,
            use_chroot: true,
            name_converter: None,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        assert!(cfg.flags.numeric_ids.is_off());
        apply_module_transfer_directives(&module, &mut cfg);
        assert_eq!(
            cfg.flags.numeric_ids,
            core::server::NumericIds::DaemonForced
        );
    }

    // upstream: clientserver.c:1328-1331 - an explicit `numeric ids = no`
    // (BOOL3 `False`) is NOT overridden even under chroot, because
    // `lp_numeric_ids(module_id) != False` is false for an explicit `False`.
    #[test]
    fn module_explicit_false_numeric_ids_not_forced_under_chroot() {
        let module = ModuleDefinition {
            numeric_ids: Some(false),
            use_chroot: true,
            name_converter: None,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&module, &mut cfg);
        assert!(cfg.flags.numeric_ids.is_off());
    }

    // upstream: clientserver.c:1328-1331 - without chroot the BOOL3 test is
    // `lp_numeric_ids(module_id) == True`, so an UNSET `numeric ids` stays at
    // the client's default and is NOT forced on.
    #[test]
    fn module_unset_numeric_ids_not_forced_without_chroot() {
        let module = ModuleDefinition {
            numeric_ids: None,
            use_chroot: false,
            name_converter: None,
            ..Default::default()
        };
        let mut cfg = ServerConfig::default();
        apply_module_transfer_directives(&module, &mut cfg);
        assert!(cfg.flags.numeric_ids.is_off());
    }
}

/// Pins upstream's `MAX_DAEMON_ARGS` ceiling on the phase-1 argument read.
///
/// upstream: `io.c:1610-1613` - `if (mod_name && argc >= MAX_DAEMON_ARGS - 1)`
/// then `rprintf(FERROR, "too many daemon arguments\n")` and
/// `exit_cleanup(RERR_PROTOCOL)`.
#[cfg(test)]
mod daemon_argv_limit_tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn null_terminated_args(count: usize) -> Vec<u8> {
        let mut buf = Vec::with_capacity(count * 2 + 1);
        for _ in 0..count {
            buf.extend_from_slice(b"a\0");
        }
        buf.push(0);
        buf
    }

    #[test]
    fn read_client_arguments_refuses_past_the_daemon_ceiling() {
        let input = null_terminated_args(protocol::secluded_args::MAX_DAEMON_ARGS + 10);
        let mut reader = BufReader::new(Cursor::new(input));

        let err = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect_err("the daemon must refuse an unbounded argument vector");

        assert_eq!(err.to_string(), "too many daemon arguments");
    }

    /// Non-vacuity companion: an ordinary vector still reads. Without it the
    /// refusal above would also pass if the reader had stopped working.
    #[test]
    fn read_client_arguments_still_accepts_an_ordinary_vector() {
        let input = null_terminated_args(64);
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("an ordinary argument vector must still be read");

        assert_eq!(args.len(), 64);
    }

    /// Bytes of one argument the daemon keeps: upstream `read_line()` stores at
    /// most `bufsiz - 1` of them (`io.c:1536,1548-1549`).
    const ARG_CAP: usize = protocol::secluded_args::BIGPATHBUFLEN - 1;

    /// An oversized argument is cut to the daemon line buffer, and the bytes
    /// past the cut are still consumed so the next argument stays aligned.
    ///
    /// upstream: `io.c:1538-1549` - `read_line()` reads on to the terminator
    /// whatever the length and drops what does not fit; it never refuses.
    #[test]
    fn read_client_arguments_truncates_an_oversized_arg_and_stays_aligned() {
        let mut input = vec![b'x'; 1 << 20];
        input.extend_from_slice(b"\0-v\0\0");
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("an oversized argument is truncated, not refused");

        assert_eq!(args.len(), 2);
        assert_eq!(args[0].len(), ARG_CAP);
        assert_eq!(args[1], "-v");
    }

    /// The pre-30 newline-terminated form takes the same cap.
    #[test]
    fn read_client_arguments_truncates_an_oversized_line_before_protocol_30() {
        let mut input = vec![b'x'; 1 << 20];
        input.extend_from_slice(b"\n-v\n\n");
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V29))
            .expect("an oversized line is truncated, not refused");

        assert_eq!(args.len(), 2);
        assert_eq!(args[0].len(), ARG_CAP);
        assert_eq!(args[1], "-v");
    }

    /// An argument the peer never terminates is held to the same cap up to EOF.
    #[test]
    fn read_client_arguments_caps_an_unterminated_arg() {
        let input = vec![b'x'; 64 << 20];
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("EOF ends the argument list");

        assert_eq!(args.len(), 1);
        assert_eq!(args[0].len(), ARG_CAP);
    }

    /// Boundary: an argument of exactly `bufsiz - 1` bytes survives whole.
    #[test]
    fn read_client_arguments_keeps_an_arg_that_fits_the_buffer() {
        let mut input = vec![b'x'; ARG_CAP];
        input.extend_from_slice(b"\0\0");
        let mut reader = BufReader::new(Cursor::new(input));

        let args = read_client_arguments(&mut reader, Some(ProtocolVersion::V30))
            .expect("an argument that fits is read");

        assert_eq!(args, vec!["x".repeat(ARG_CAP)]);
    }
}

/// Pins what a peer can and cannot get appended to the operator's log file
/// through the daemon's per-request line.
///
/// upstream: io.c:1620-1629 - `request` is assembled from the argv entries
/// AFTER the `.` cwd marker, so a client's OPTION args never reach the log at
/// any verbosity, while its file operands do, exactly as upstream writes them.
#[cfg(test)]
mod daemon_client_arg_logging_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));

    fn line_for(args: &[&str]) -> String {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let request = daemon_request(&owned).expect("an operand follows the marker");
        daemon_request_log_line(
            &request,
            ServerRole::Generator,
            None,
            "client.example",
            PEER,
        )
    }

    #[test]
    fn option_arguments_never_reach_the_log_line() {
        let payload = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let line = line_for(&["--server", payload, "-e.LsfxCIu", ".", "data/f"]);

        assert!(
            !line.contains(payload),
            "a peer-supplied option argument reached the daemon log: {line}"
        );
        assert!(
            !line.contains("--server"),
            "a peer-supplied option argument reached the daemon log: {line}"
        );
        assert_eq!(line, "rsync on data/f from client.example (203.0.113.7)");
    }

    /// Non-vacuity companion: the operand IS carried, so the assertions above
    /// are not passing merely because the line is constant text.
    #[test]
    fn the_operand_is_carried_verbatim() {
        assert_eq!(
            line_for(&["--server", ".", "data/other"]),
            "rsync on data/other from client.example (203.0.113.7)",
        );
    }
}
