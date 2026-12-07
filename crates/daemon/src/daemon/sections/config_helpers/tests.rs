#[cfg(test)]
mod config_helpers_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::num::NonZeroU32;

    /// Helper to extract usernames from AuthUser list for test comparisons.
    fn usernames(users: &[AuthUser]) -> Vec<&str> {
        users.iter().map(|u| u.username.as_str()).collect()
    }

    #[test]
    fn parse_auth_user_list_single() {
        let result = parse_auth_user_list("alice");
        assert_eq!(usernames(&result), vec!["alice"]);
        assert_eq!(result[0].access_level, UserAccessLevel::Default);
    }

    #[test]
    fn parse_auth_user_list_multiple_comma() {
        let result = parse_auth_user_list("alice, bob, charlie");
        assert_eq!(usernames(&result), vec!["alice", "bob", "charlie"]);
    }

    #[test]
    fn parse_auth_user_list_multiple_whitespace() {
        let result = parse_auth_user_list("alice bob charlie");
        assert_eq!(usernames(&result), vec!["alice", "bob", "charlie"]);
    }

    #[test]
    fn parse_auth_user_list_keeps_every_rule_in_order() {
        // upstream: authenticate.c:351-402 tries every token in order with the
        // case-sensitive wildmatch. Dropping `b*:deny` as a case-folded
        // duplicate of `B*` let `bob` fall through to `*` and log in.
        let result = parse_auth_user_list("B*:rw b*:deny *");
        assert_eq!(usernames(&result), vec!["B*", "b*", "*"]);
        assert_eq!(result[1].access_level, UserAccessLevel::Deny);
    }

    #[test]
    fn parse_auth_user_list_cuts_the_name_at_the_first_colon() {
        // upstream: authenticate.c:354-366 - the name ends at the first `:`,
        // then one letter (`d`) or two (`ro`, `rw`) are read without regard to
        // case. An exact lower-case suffix match left `alice:Deny` as a name
        // nobody has, so alice was let in by a later `*`.
        let cases = [
            ("alice:Deny", "alice", UserAccessLevel::Deny),
            ("alice:DENY", "alice", UserAccessLevel::Deny),
            ("alice:d", "alice", UserAccessLevel::Deny),
            ("alice:denied", "alice", UserAccessLevel::Deny),
            ("alice:RO", "alice", UserAccessLevel::ReadOnly),
            ("alice:Rw", "alice", UserAccessLevel::ReadWrite),
            ("alice:rwx", "alice", UserAccessLevel::ReadWrite),
            ("alice:r", "alice", UserAccessLevel::Default),
            ("alice:x", "alice", UserAccessLevel::Default),
            ("a:b:ro", "a", UserAccessLevel::Default),
        ];
        for (entry, name, level) in cases {
            let result = parse_auth_user_list(entry);
            assert_eq!(usernames(&result), vec![name], "{entry}");
            assert_eq!(result[0].access_level, level, "{entry}");
        }
    }

    #[test]
    fn parse_auth_user_list_empty_value_lets_anyone_in() {
        // upstream: authenticate.c:297-298.
        assert!(parse_auth_user_list("").is_empty());
    }

    #[test]
    fn parse_auth_user_list_of_separators_demands_a_login_nobody_passes() {
        // upstream: the value is non-empty, so auth_server() asks for a login,
        // and with no token every user ends in "no matching rule". Rejecting
        // the config, or reading it as "no restriction", are both wrong.
        for value in ["   ", " , ,  ", "\t"] {
            let rules = parse_auth_user_list(value);
            assert_eq!(
                usernames(&rules),
                vec![AuthUser::nobody().username.as_str()],
                "{value:?}"
            );
        }
    }

    #[test]
    fn parse_auth_user_list_keeps_a_rule_with_an_empty_name() {
        // upstream: `:deny` leaves an empty pattern that matches only an empty
        // username; the list still continues to `*` for everyone else.
        let rules = parse_auth_user_list(":deny *");
        assert_eq!(usernames(&rules), vec!["", "*"]);
        assert_eq!(rules[0].access_level, UserAccessLevel::Deny);
    }

    #[test]
    fn parse_auth_user_list_with_ro_suffix() {
        let result = parse_auth_user_list("alice:ro");
        assert_eq!(usernames(&result), vec!["alice"]);
        assert_eq!(result[0].access_level, UserAccessLevel::ReadOnly);
    }

    #[test]
    fn parse_auth_user_list_with_rw_suffix() {
        let result = parse_auth_user_list("alice:rw");
        assert_eq!(usernames(&result), vec!["alice"]);
        assert_eq!(result[0].access_level, UserAccessLevel::ReadWrite);
    }

    #[test]
    fn parse_auth_user_list_with_deny_suffix() {
        let result = parse_auth_user_list("alice:deny");
        assert_eq!(usernames(&result), vec!["alice"]);
        assert_eq!(result[0].access_level, UserAccessLevel::Deny);
    }

    #[test]
    fn parse_auth_user_list_mixed_access_levels() {
        let result = parse_auth_user_list("alice:rw, bob:ro, charlie:deny, dave");
        assert_eq!(usernames(&result), vec!["alice", "bob", "charlie", "dave"]);
        assert_eq!(result[0].access_level, UserAccessLevel::ReadWrite);
        assert_eq!(result[1].access_level, UserAccessLevel::ReadOnly);
        assert_eq!(result[2].access_level, UserAccessLevel::Deny);
        assert_eq!(result[3].access_level, UserAccessLevel::Default);
    }

    #[test]
    fn parse_refuse_option_list_single() {
        assert_eq!(parse_refuse_option_list("delete"), vec!["delete"]);
    }

    #[test]
    fn parse_refuse_option_list_multiple() {
        assert_eq!(
            parse_refuse_option_list("  delete  chmod chown "),
            vec!["delete", "chmod", "chown"]
        );
    }

    #[test]
    fn parse_refuse_option_list_keeps_case_order_and_repeats() {
        // upstream: options.c:1079-1093 applies every token in order and
        // matches with the case-sensitive wildmatch. Lower-casing turned `H`
        // (--hard-links) into `h`, and de-duplication dropped the final
        // `delete` that re-refuses after `!delete`.
        assert_eq!(
            parse_refuse_option_list("H no-H delete !delete delete"),
            vec!["H", "no-H", "delete", "!delete", "delete"]
        );
    }

    #[test]
    fn parse_refuse_option_list_splits_on_the_space_character_only() {
        // upstream: options.c:1080-1083 - a comma or tab stays in its token.
        assert_eq!(
            parse_refuse_option_list("delete, compress"),
            vec!["delete,", "compress"]
        );
        assert_eq!(
            parse_refuse_option_list("delete\tcompress"),
            vec!["delete\tcompress"]
        );
    }

    #[test]
    fn parse_refuse_option_list_without_tokens_is_empty() {
        assert!(parse_refuse_option_list("").is_empty());
        assert!(parse_refuse_option_list("   ").is_empty());
    }

    #[test]
    fn parse_boolean_directive_true_variants() {
        assert_eq!(parse_boolean_directive("1"), Some(true));
        assert_eq!(parse_boolean_directive("true"), Some(true));
        assert_eq!(parse_boolean_directive("TRUE"), Some(true));
        assert_eq!(parse_boolean_directive("yes"), Some(true));
        assert_eq!(parse_boolean_directive("YES"), Some(true));
    }

    #[test]
    fn parse_boolean_directive_false_variants() {
        assert_eq!(parse_boolean_directive("0"), Some(false));
        assert_eq!(parse_boolean_directive("false"), Some(false));
        assert_eq!(parse_boolean_directive("FALSE"), Some(false));
        assert_eq!(parse_boolean_directive("no"), Some(false));
        assert_eq!(parse_boolean_directive("NO"), Some(false));
    }

    #[test]
    fn parse_boolean_directive_rejects_on_off() {
        // upstream: loadparm.c:484-487 set_boolean() accepts only
        // yes/true/1 and no/false/0 - it never recognizes on/off. Accepting
        // them would let a config parse a value upstream rsync rejects.
        assert_eq!(parse_boolean_directive("on"), None);
        assert_eq!(parse_boolean_directive("ON"), None);
        assert_eq!(parse_boolean_directive("off"), None);
        assert_eq!(parse_boolean_directive("OFF"), None);
    }

    #[test]
    fn parse_boolean_directive_invalid() {
        assert_eq!(parse_boolean_directive("maybe"), None);
        assert_eq!(parse_boolean_directive("2"), None);
        assert_eq!(parse_boolean_directive(""), None);
    }

    #[test]
    fn classify_boolean_directive_bool3_unset_is_valid() {
        // upstream: loadparm.c:488 - a P_BOOL3 directive (use chroot, numeric
        // ids, munge symlinks, open noatime) treats `unset`/`-1` as a valid
        // tri-state, distinct from a badly formed value.
        assert!(matches!(
            classify_boolean_directive("unset", true),
            BooleanDirective::Unset
        ));
        assert!(matches!(
            classify_boolean_directive("-1", true),
            BooleanDirective::Unset
        ));
        // A plain P_BOOL directive does not accept the tri-state.
        assert!(matches!(
            classify_boolean_directive("unset", false),
            BooleanDirective::Malformed
        ));
        // Concrete values are unaffected by allow_unset.
        assert!(matches!(
            classify_boolean_directive("yes", true),
            BooleanDirective::Value(true)
        ));
    }

    #[test]
    fn apply_boolean_directive_malformed_keeps_default() {
        // upstream: loadparm.c:537-543 do_parameter() ignores set_boolean()'s
        // failure, so a badly formed boolean warns and retains the default
        // rather than aborting. Here that surfaces as `None` (no value to set).
        let path = std::path::Path::new("rsyncd.conf");
        assert_eq!(
            apply_boolean_directive("maybe", false, "read only", path, 1),
            None
        );
        // A BOOL3 `unset` also yields None (leave the setting at its default).
        assert_eq!(
            apply_boolean_directive("unset", true, "use chroot", path, 1),
            None
        );
        // Concrete values are returned for the caller to apply.
        assert_eq!(
            apply_boolean_directive("yes", false, "read only", path, 1),
            Some(true)
        );
    }

    #[test]
    fn parse_atoi_matches_c_leniency() {
        // upstream: loadparm.c:550-552 stores atoi(parmvalue) for P_INTEGER
        // directives, so a trailing non-digit suffix is tolerated.
        assert_eq!(parse_atoi("5x"), 5);
        assert_eq!(parse_atoi("30 seconds"), 30);
        assert_eq!(parse_atoi("  42"), 42);
        assert_eq!(parse_atoi("-7"), -7);
        assert_eq!(parse_atoi("abc"), 0);
        assert_eq!(parse_atoi(""), 0);
    }

    #[test]
    fn parse_boolean_directive_with_whitespace() {
        assert_eq!(parse_boolean_directive("  true  "), Some(true));
        assert_eq!(parse_boolean_directive("\tfalse\t"), Some(false));
    }

    #[test]
    fn parse_numeric_identifier_valid() {
        assert_eq!(parse_numeric_identifier("0"), Some(0));
        assert_eq!(parse_numeric_identifier("1000"), Some(1000));
        assert_eq!(parse_numeric_identifier("65534"), Some(65534));
    }

    #[test]
    fn parse_numeric_identifier_with_whitespace() {
        assert_eq!(parse_numeric_identifier("  1000  "), Some(1000));
    }

    #[test]
    fn parse_numeric_identifier_empty() {
        assert_eq!(parse_numeric_identifier(""), None);
        assert_eq!(parse_numeric_identifier("   "), None);
    }

    #[test]
    fn parse_numeric_identifier_invalid() {
        assert_eq!(parse_numeric_identifier("abc"), None);
        assert_eq!(parse_numeric_identifier("-1"), None);
    }

    /// WHY: upstream clientserver.c:848-875 - a module `gid` is a
    /// whitespace/comma-separated list. Every entry must reach `setgroups`, so
    /// the parser must preserve order and count rather than collapse to one gid.
    #[test]
    fn parse_gid_setting_accepts_list() {
        assert_eq!(
            parse_gid_setting("100"),
            Ok(GidSetting::List(vec![100])),
            "single gid parses to a one-element list"
        );
        assert_eq!(
            parse_gid_setting("100, 200 300"),
            Ok(GidSetting::List(vec![100, 200, 300])),
            "comma and whitespace both separate gid list entries"
        );
    }

    /// WHY: upstream clientserver.c:850-862 - a leading `*` requests all of the
    /// target user's groups (`want_all_groups`), and may be followed by extra
    /// explicit gids.
    #[test]
    fn parse_gid_setting_accepts_star() {
        assert_eq!(
            parse_gid_setting("*"),
            Ok(GidSetting::AllUserGroups { extra: vec![] })
        );
        assert_eq!(
            parse_gid_setting("*, 42"),
            Ok(GidSetting::AllUserGroups { extra: vec![42] })
        );
    }

    /// WHY: upstream clientserver.c:850 - `The "*" gid must be the first item in
    /// the list.` A `*` appearing later is a configuration error.
    #[test]
    fn parse_gid_setting_rejects_non_leading_star() {
        assert!(parse_gid_setting("100, *").is_err());
    }

    #[test]
    fn parse_gid_setting_rejects_empty_and_unresolvable() {
        assert!(parse_gid_setting("   ").is_err());
        // WHY: upstream group_to_gid() fails when getgrnam() cannot resolve the
        // name, so a name guaranteed absent from the group database must error
        // rather than default silently. The `\0`-free control name below is not
        // a valid group anywhere.
        assert!(parse_gid_setting("oc_definitely_absent_group").is_err());
    }

    /// WHY: the canonical rsyncd.conf ships `uid = nobody` / `gid = nogroup`.
    /// upstream resolves both a numeric id and a name (user_to_uid /
    /// group_to_gid with num_ok=True); oc must accept the name form too or the
    /// default config fails to parse. `root`/gid 0 exist on every POSIX host,
    /// giving a deterministic name to resolve.
    #[test]
    #[cfg(unix)]
    fn parse_uid_setting_resolves_root_name_and_numeric() {
        assert_eq!(parse_uid_setting("0"), Some(0));
        assert_eq!(parse_uid_setting("65534"), Some(65534));
        assert_eq!(
            parse_uid_setting("root"),
            Some(0),
            "the username 'root' must resolve to uid 0"
        );
    }

    /// WHY: a name that resolves nowhere must surface as a parse failure (the
    /// caller wraps `None` into `invalid uid '<value>'`), never a silent
    /// default. Mirrors upstream `@ERROR: invalid uid <name>`.
    #[test]
    fn parse_uid_setting_rejects_empty_and_unresolvable() {
        assert_eq!(parse_uid_setting(""), None);
        assert_eq!(parse_uid_setting("   "), None);
        assert_eq!(parse_uid_setting("oc_definitely_absent_user"), None);
    }

    /// WHY: `nobody`/`nogroup` are the canonical daemon defaults. They exist on
    /// most hosts but not all CI images, so resolve-or-skip rather than assert a
    /// fixed id; when present, the resolved value must be a real numeric id.
    #[test]
    #[cfg(unix)]
    fn parse_uid_setting_resolves_nobody_when_present() {
        if let Some(uid) = parse_uid_setting("nobody") {
            assert_eq!(parse_uid_setting(&uid.to_string()), Some(uid));
        }
        if let Ok(GidSetting::List(gids)) = parse_gid_setting("nogroup") {
            assert_eq!(gids.len(), 1, "a single group name yields one gid");
        }
    }

    /// WHY: a group name resolves the same as a numeric gid. `root`/`wheel` gid 0
    /// exists on every POSIX host under one of those two names.
    #[test]
    #[cfg(unix)]
    fn parse_gid_setting_resolves_group_name() {
        let by_name = parse_gid_setting("root")
            .or_else(|_| parse_gid_setting("wheel"))
            .expect("gid 0 is named root or wheel on every POSIX host");
        assert_eq!(by_name, GidSetting::List(vec![0]));
    }

    #[test]
    fn parse_timeout_seconds_zero() {
        assert_eq!(parse_timeout_seconds("0"), Some(None));
    }

    #[test]
    fn parse_timeout_seconds_positive() {
        let result = parse_timeout_seconds("30").unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().get(), 30);
    }

    #[test]
    fn parse_timeout_seconds_empty_disables() {
        // upstream: `timeout` is P_INTEGER, so atoi("") == 0 disables it.
        assert_eq!(parse_timeout_seconds(""), Some(None));
    }

    #[test]
    fn parse_timeout_seconds_atoi_leniency() {
        // upstream: atoi("abc") == 0 (disabled); atoi("30x") == 30.
        assert_eq!(parse_timeout_seconds("abc"), Some(None));
        assert_eq!(parse_timeout_seconds("30x").unwrap().unwrap().get(), 30);
    }

    #[test]
    fn parse_max_connections_directive_zero() {
        // upstream: connection.c:30 claim_connection() returns success for a zero
        // limit before the lock file is opened, so zero means unlimited.
        assert_eq!(
            parse_max_connections_directive("0"),
            Some(MaxConnections::Unlimited)
        );
    }

    #[test]
    fn parse_max_connections_directive_positive() {
        // upstream: connection.c:39 scans `[0, max_connections)`, so a positive
        // value is a slot count.
        assert_eq!(
            parse_max_connections_directive("10"),
            Some(MaxConnections::Limited(
                NonZeroU32::new(10).expect("non-zero")
            ))
        );
    }

    #[test]
    fn parse_max_connections_directive_empty_is_unlimited() {
        // upstream: `max connections` is P_INTEGER, so atoi("") == 0 (unlimited).
        assert_eq!(
            parse_max_connections_directive(""),
            Some(MaxConnections::Unlimited)
        );
    }

    #[test]
    fn parse_max_connections_directive_negative_disables_module() {
        // upstream: a negative limit never satisfies `i < max_connections`
        // (connection.c:39), so the slot scan is empty and every connection is
        // refused - rsyncd.conf.5: "A negative value disables the module".
        // Clamping the sign away would silently serve the module unlimited.
        assert_eq!(
            parse_max_connections_directive("-1"),
            Some(MaxConnections::Disabled(-1))
        );
    }

    #[test]
    fn parse_max_connections_directive_atoi_leniency() {
        // upstream: atoi("abc") == 0 (unlimited); atoi("10x") == 10; the same
        // leniency applies to the disabling form, atoi("-7 trailing") == -7.
        assert_eq!(
            parse_max_connections_directive("abc"),
            Some(MaxConnections::Unlimited)
        );
        assert_eq!(
            parse_max_connections_directive("10x"),
            Some(MaxConnections::Limited(
                NonZeroU32::new(10).expect("non-zero")
            ))
        );
        assert_eq!(
            parse_max_connections_directive("-7 trailing"),
            Some(MaxConnections::Disabled(-7))
        );
    }

    #[test]
    fn host_pattern_parse_any_star() {
        let pattern = HostPattern::parse("*").unwrap();
        assert_eq!(pattern, HostPattern::Any);
    }

    /// WHY: access.c has no `all` keyword; the word is a host name like any
    /// other (access.c:61). Measured against rsync 3.5.2: `hosts allow = all`
    /// refuses a peer named `peer.example`, and `hosts deny = all` with
    /// `forward lookup = no` admits it. Reading `all` as "every host" would
    /// admit peers upstream refuses.
    #[test]
    fn all_is_a_host_name_not_a_keyword() {
        for token in ["all", "ALL"] {
            let pattern = HostPattern::parse(token).unwrap();
            assert_ne!(pattern, HostPattern::Any);
            assert_eq!(
                pattern,
                HostPattern::Hostname(HostnamePattern::parse(token).unwrap())
            );
        }
        let name = HostnamePattern::parse("all").unwrap();
        assert!(name.matches("all"));
        assert!(!name.matches("peer.example"));
    }

    #[test]
    fn host_pattern_parse_ipv4_no_prefix() {
        let pattern = HostPattern::parse("192.168.1.1").unwrap();
        if let HostPattern::Ipv4 { network, prefix } = pattern {
            assert_eq!(network, Ipv4Addr::new(192, 168, 1, 1));
            assert_eq!(prefix, 32);
        } else {
            panic!("expected Ipv4 pattern");
        }
    }

    #[test]
    fn host_pattern_parse_ipv4_with_prefix() {
        let pattern = HostPattern::parse("192.168.0.0/16").unwrap();
        if let HostPattern::Ipv4 { network, prefix } = pattern {
            assert_eq!(network, Ipv4Addr::new(192, 168, 0, 0));
            assert_eq!(prefix, 16);
        } else {
            panic!("expected Ipv4 pattern");
        }
    }

    #[test]
    fn host_pattern_parse_ipv6() {
        let pattern = HostPattern::parse("::1").unwrap();
        if let HostPattern::Ipv6 { network, prefix } = pattern {
            assert_eq!(network, Ipv6Addr::LOCALHOST);
            assert_eq!(prefix, 128);
        } else {
            panic!("expected Ipv6 pattern");
        }
    }

    #[test]
    fn host_pattern_parse_hostname() {
        let pattern = HostPattern::parse("example.com").unwrap();
        assert!(matches!(pattern, HostPattern::Hostname(_)));
    }

    #[test]
    fn host_pattern_parse_empty() {
        let result = HostPattern::parse("");
        assert!(result.is_err());
    }

    // WHY: operators centrally manage trusted hosts via netgroups. A `@name`
    // token must parse into the dedicated netgroup variant (upstream
    // access.c:44-45) rather than a literal hostname, and the name must be
    // lowercased to match upstream's `strlower(list2)` (access.c:332).
    #[test]
    fn host_pattern_parse_netgroup_token() {
        let pattern = HostPattern::parse("@Trusted").unwrap();
        assert_eq!(pattern, HostPattern::Netgroup("trusted".to_owned()));
    }

    // WHY: upstream requires `tok[1]` before treating `@` as a netgroup
    // (access.c:44). A bare `@` is therefore not a netgroup; it falls through
    // to an ordinary hostname token that can never match a real hostname.
    #[test]
    fn host_pattern_parse_bare_at_is_not_netgroup() {
        let pattern = HostPattern::parse("@").unwrap();
        assert!(matches!(pattern, HostPattern::Hostname(_)));
    }

    // WHY: upstream access.c:52-58 folds an IDN `hosts allow`/`hosts deny`
    // token to its A-label form before matching, because the peer's name
    // arrives from DNS as ASCII. Without the fold a Unicode entry can never
    // name its host; without the feature the token is kept as typed.
    #[test]
    fn host_pattern_folds_an_idn_token_to_its_a_label() {
        let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let fullwidth = HostPattern::parse("\u{ff2c}\u{ff4f}\u{ff23}\u{ff41}\u{ff4c}").unwrap();
        assert_eq!(fullwidth.matches(addr, "local"), core::idn::SUPPORTED);
        let u_label = HostPattern::parse("\u{10c}i\u{10d}ku.example").unwrap();
        assert_eq!(
            u_label.matches(addr, "xn--iku-eqab.example"),
            core::idn::SUPPORTED
        );
    }

    // WHY: the IDNA mapping folds U+FF0A onto `*` and U+FF0F onto `/`. A
    // token that gained wildcard or mask syntax its author never typed would
    // widen the rule, so such a token is kept as typed and matches nothing
    // (UTS daemon-access-idn: wide-star, wide-star-dom, wide-mask, bad-idn).
    #[test]
    fn host_pattern_idn_fold_never_widens_a_token() {
        let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for token in [
            "\u{ff0a}",
            "\u{ff0a}.example",
            "127.0.0.0\u{ff0f}8",
            "\u{200b}.example",
        ] {
            let pattern = HostPattern::parse(token).unwrap();
            for host in ["localhost", "a.example", "127.0.0.0"] {
                assert!(!pattern.matches(addr, host), "{token:?} matched {host}");
            }
        }
    }

    #[test]
    fn host_pattern_parse_invalid_prefix() {
        let result = HostPattern::parse("192.168.1.1/abc");
        assert!(result.is_err());
    }

    #[test]
    fn host_pattern_parse_ipv4_prefix_too_large() {
        let result = HostPattern::parse("192.168.1.1/33");
        assert!(result.is_err());
    }

    #[test]
    fn host_pattern_parse_ipv6_prefix_too_large() {
        let result = HostPattern::parse("::1/129");
        assert!(result.is_err());
    }

    #[test]
    fn address_family_from_ip_v4() {
        let family = AddressFamily::from_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(family, AddressFamily::Ipv4);
    }

    #[test]
    fn address_family_from_ip_v6() {
        let family = AddressFamily::from_ip(IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(family, AddressFamily::Ipv6);
    }

    #[test]
    fn address_family_matches_v4() {
        assert!(AddressFamily::Ipv4.matches(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!AddressFamily::Ipv4.matches(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn address_family_matches_v6() {
        assert!(AddressFamily::Ipv6.matches(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!AddressFamily::Ipv6.matches(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }

    /// WHY: the `*`/`?` behaviour operators already depend on must survive the
    /// move onto the shared upstream matcher, so the cases the hand-rolled
    /// matcher covered are re-asserted through the parse/match path that
    /// production uses.
    #[test]
    fn hostname_glob_star_and_question_mark() {
        let matches =
            |pattern: &str, host: &str| HostnamePattern::parse(pattern).unwrap().matches(host);

        assert!(matches("h?llo", "hello"));
        assert!(matches("h?llo", "hallo"));
        assert!(!matches("h?llo", "hllo"));
        assert!(matches("*.com", "example.com"));
        assert!(matches("hello*", "hello world"));
        assert!(matches("*", "anything"));
        assert!(matches("h*o", "hello"));
        assert!(matches("h*o", "ho"));
        assert!(matches("*.*", "a.b"));
        assert!(!matches("*.*", "abc"));
        assert!(matches("*.*.*", "a.b.c"));
    }

    /// WHY: upstream matches every `hosts allow`/`hosts deny` token with
    /// `iwildmatch()` (access.c:57), so a bracket expression is a glob. oc used
    /// to classify a bracket token as a literal name, which no real hostname
    /// can equal - a deny rule written `bad[0-9].example.com` matched nothing
    /// and the access check failed open.
    #[test]
    fn hostname_bracket_expression_is_a_glob_not_a_literal() {
        let pattern = HostnamePattern::parse("host[0-9].example.com").unwrap();
        assert!(pattern.matches("host7.example.com"));
        assert!(!pattern.matches("hostx.example.com"));
        assert!(!pattern.matches("host[0-9].example.com"));

        let negated = HostnamePattern::parse("host[!0-9].example.com").unwrap();
        assert!(negated.matches("hostx.example.com"));
        assert!(!negated.matches("host7.example.com"));
    }

    /// WHY: upstream `strlower()` folds ASCII only (util1.c:926-933): a
    /// `hosts allow` list may hold UTF-8, and folding its bytes through a
    /// locale (or Unicode case mapping) would rewrite the name the operator
    /// wrote. Non-ASCII letters must survive the parse unchanged and must not
    /// match their lower-case forms, on either the token or the peer side.
    /// With IDN support the plain token is first folded to its A-label
    /// (access.c:48-54), so only the wildcard token, which the fold keeps as
    /// typed, still reaches the ASCII-only comparison.
    #[test]
    fn hostname_pattern_folds_ascii_only() {
        let pattern = HostnamePattern::parse("\u{10c}ESKO.Example").unwrap();
        if core::idn::SUPPORTED {
            assert!(pattern.matches("xn--esko-fua.example"));
            assert!(!pattern.matches("\u{10c}esko.example"));
        } else {
            assert!(pattern.matches("\u{10c}esko.example"));
            assert!(pattern.matches("\u{10c}ESKO.EXAMPLE"));
            assert!(!pattern.matches("\u{10d}esko.example"));
        }

        let lower = HostnamePattern::parse("\u{e4}*.example").unwrap();
        assert!(lower.matches("\u{e4}x.example"));
        assert!(!lower.matches("\u{c4}x.example"));
    }

    /// WHY: the config token is lower-cased at parse (mirroring upstream's
    /// `strlower(list2)`, access.c:268) and the resolved peer name is
    /// lower-cased at lookup, so an operator's capitalisation must not change
    /// which peers a rule covers - on either side, and inside brackets.
    #[test]
    fn hostname_glob_matching_ignores_operator_capitalisation() {
        for token in [
            "*.EXAMPLE.COM",
            "*.example.com",
            "HOST[0-9].EXAMPLE.COM",
            "host[0-9].example.com",
            "*.[Ee]xample.com",
        ] {
            let pattern = HostnamePattern::parse(token).unwrap();
            let host = if token.contains('[') && token.contains("0-9") {
                "host7.example.com"
            } else {
                "www.example.com"
            };
            assert!(
                pattern.matches(host),
                "token {token} failed to match {host}"
            );
        }
    }

    #[test]
    fn hostname_pattern_exact_match() {
        let pattern = HostnamePattern::parse("example.com").unwrap();
        assert!(pattern.matches("example.com"));
        assert!(!pattern.matches("www.example.com"));
        assert!(!pattern.matches("example.org"));
    }

    /// WHY: access.c:61 matches a token with `iwildmatch(tok, host)` and
    /// nothing else, so a leading dot is a literal character. Reading
    /// `.example.com` as "any host under example.com" would admit hosts through
    /// `hosts allow` that rsync 3.5.2 refuses.
    #[test]
    fn a_leading_dot_token_is_a_literal_name() {
        let pattern = HostnamePattern::parse(".example.com").unwrap();
        assert!(!pattern.matches("www.example.com"));
        assert!(!pattern.matches("example.com"));
        assert!(pattern.matches(".example.com"));
    }

    /// WHY: measured against rsync 3.5.2 with a peer the resolver names
    /// `dotted.example.`: `hosts allow = dotted.example.` admits it and
    /// `hosts allow = dotted.example` refuses it. The root dot is part of both
    /// the token and the name.
    #[test]
    fn a_root_dot_is_part_of_the_token_and_of_the_name() {
        let matches =
            |token: &str, host: &str| HostnamePattern::parse(token).unwrap().matches(host);

        assert!(matches("dotted.example.", "dotted.example."));
        assert!(!matches("dotted.example", "dotted.example."));
        assert!(!matches("dotted.example.", "dotted.example"));
        assert!(matches("DOTTED.Example.", "Dotted.EXAMPLE."));
        assert!(matches("*.example.", "dotted.example."));
        assert!(!matches("*.example", "dotted.example."));
    }

    #[test]
    fn hostname_pattern_wildcard() {
        let pattern = HostnamePattern::parse("*.example.com").unwrap();
        assert!(pattern.matches("www.example.com"));
        assert!(!pattern.matches("example.com"));
    }

    fn trusted_proxy_policy(tokens: &[&str]) -> ProxyProtocolPolicy {
        let patterns = tokens
            .iter()
            .map(|token| HostPattern::parse(token).expect("valid trusted-proxy token"))
            .collect();
        ProxyProtocolPolicy::new(true, patterns)
    }

    #[test]
    fn an_unlisted_direct_peer_may_not_supply_a_proxy_header() {
        let policy = trusted_proxy_policy(&["10.0.0.1"]);

        assert_eq!(
            policy.decide("127.0.0.1".parse().unwrap()),
            ProxyHeaderDecision::Untrusted
        );
    }

    #[test]
    fn a_listed_trusted_proxy_may_supply_a_proxy_header() {
        let policy = trusted_proxy_policy(&["10.0.0.1"]);

        assert_eq!(
            policy.decide("10.0.0.1".parse().unwrap()),
            ProxyHeaderDecision::Trusted
        );
    }

    #[test]
    fn proxy_protocol_with_no_trusted_hosts_rejects_every_peer() {
        // upstream: access.c:377-378 `if (!list || !*list) return 0;` - the
        // empty list is fail-closed, and clientserver.c:1771 warns about it
        // precisely because it is silent otherwise.
        let policy = ProxyProtocolPolicy::new(true, Vec::new());

        assert!(policy.rejects_every_peer());
        assert_eq!(
            policy.decide("10.0.0.1".parse().unwrap()),
            ProxyHeaderDecision::Untrusted
        );
    }

    #[test]
    fn the_gate_is_inert_when_proxy_protocol_is_off() {
        // The availability half: with the feature off no header is expected,
        // so the trust gate must not refuse anyone. Upstream reaches
        // `proxy_peer_allowed()` only inside `if (lp_proxy_protocol())`
        // (clientserver.c:1443-1444).
        let policy = ProxyProtocolPolicy::new(false, Vec::new());

        assert!(!policy.rejects_every_peer());
        assert_eq!(
            policy.decide("203.0.113.9".parse().unwrap()),
            ProxyHeaderDecision::NotRequired
        );
    }

    #[test]
    fn a_cidr_trusted_proxy_token_admits_its_range_and_nothing_else() {
        let policy = trusted_proxy_policy(&["10.0.0.0/24"]);

        assert_eq!(
            policy.decide("10.0.0.7".parse().unwrap()),
            ProxyHeaderDecision::Trusted
        );
        assert_eq!(
            policy.decide("10.0.1.7".parse().unwrap()),
            ProxyHeaderDecision::Untrusted
        );
    }

    #[test]
    fn a_hostname_trusted_proxy_token_matches_no_real_peer() {
        // upstream: access.c:377 sets `allow_forward_dns = 0` and
        // clientserver.c:1391-1393 passes the `UNDETERMINED` sentinel rather
        // than a resolved name, so `match_hostname` can only ever compare a
        // token against that sentinel. A name-based trusted-proxy token is
        // therefore inert - and oc must reproduce that rather than resolve,
        // or the gate would consult DNS where upstream deliberately does not.
        let policy = trusted_proxy_policy(&["proxy.example.com"]);

        assert_eq!(
            policy.decide("10.0.0.1".parse().unwrap()),
            ProxyHeaderDecision::Untrusted
        );
    }
}
