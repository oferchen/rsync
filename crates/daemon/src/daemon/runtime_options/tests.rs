// Tests use Unix-style paths and daemon functionality designed for Unix
#[cfg(all(test, unix))]
mod runtime_options_tests {
    use super::*;
    use std::ffi::OsString;
    use std::fs;

    use tempfile::{NamedTempFile, TempDir};

    #[cfg(unix)]
    fn set_owner_only_permissions(path: &Path) {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(path).expect("metadata").permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions).expect("set permissions");
    }

    #[cfg(not(unix))]
    fn set_owner_only_permissions(_path: &Path) {}

    #[test]
    fn default_has_expected_bind_address() {
        let options = RuntimeOptions::default();
        assert_eq!(options.bind_address(), DEFAULT_BIND_ADDRESS);
    }

    #[test]
    fn default_has_expected_port() {
        let options = RuntimeOptions::default();
        assert_eq!(options.port, DEFAULT_PORT);
    }

    #[test]
    fn default_has_no_modules() {
        let options = RuntimeOptions::default();
        assert!(options.modules().is_empty());
    }

    #[test]
    fn default_has_no_bandwidth_limit() {
        let options = RuntimeOptions::default();
        assert!(options.bandwidth_limit().is_none());
    }

    #[test]
    fn default_has_no_address_family() {
        let options = RuntimeOptions::default();
        assert!(options.address_family().is_none());
    }

    #[test]
    fn default_has_reverse_lookup_enabled() {
        let options = RuntimeOptions::default();
        assert!(options.reverse_lookup());
    }

    #[test]
    fn default_has_no_log_file() {
        let options = RuntimeOptions::default();
        assert!(options.log_file().is_none());
    }

    #[test]
    fn default_has_no_pid_file() {
        let options = RuntimeOptions::default();
        assert!(options.pid_file().is_none());
    }

    #[test]
    fn default_has_no_lock_file() {
        let options = RuntimeOptions::default();
        assert!(options.lock_file().is_none());
    }

    #[test]
    fn default_has_empty_motd() {
        let options = RuntimeOptions::default();
        assert_eq!(*options.motd(), Motd::default());
    }

    #[test]
    fn parse_port_option() {
        let args = vec![OsString::from("--port"), OsString::from("8873")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.port, 8873);
    }

    #[test]
    fn parse_port_default_when_not_specified() {
        let args: Vec<OsString> = vec![];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.port, DEFAULT_PORT);
    }

    #[test]
    fn parse_port_zero_coerces_to_well_known_rsync_port() {
        // upstream: clientserver.c:1935-1936 -
        //   `if (rsync_port == 0 && (rsync_port = lp_rsync_port()) == 0)
        //        rsync_port = RSYNC_PORT;`
        // A resolved port of 0 (from `--port 0`) falls back to the well-known
        // rsync port 873 rather than binding a kernel-assigned ephemeral port.
        let args = vec![OsString::from("--port"), OsString::from("0")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.port, DEFAULT_PORT,
            "--port 0 must coerce to the well-known rsync port 873, matching upstream"
        );
    }

    #[test]
    fn parse_ipv4_option_sets_address_family() {
        let args = vec![OsString::from("--ipv4")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.address_family(), Some(AddressFamily::Ipv4));
    }

    #[test]
    fn parse_ipv6_option_sets_address_family() {
        let args = vec![OsString::from("--ipv6")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.address_family(), Some(AddressFamily::Ipv6));
    }

    #[test]
    fn ipv4_then_ipv6_enables_dual_stack() {
        // UTS-DD-daemon-exit10: `--ipv4 --ipv6` together is the explicit
        // opt-in for the upstream `default_af_hint = 0` semantic: bind one
        // listener per family and tolerate per-family failure. The flag
        // pair must succeed and surface as `dual_stack = true` rather than
        // being rejected as a conflict.
        let args = vec![OsString::from("--ipv4"), OsString::from("--ipv6")];
        let options = RuntimeOptions::parse(&args).expect("--ipv4 --ipv6 must parse");
        assert!(
            options.dual_stack(),
            "dual_stack must be set when both family flags are given"
        );
        assert_eq!(options.address_family(), Some(AddressFamily::Ipv4));
    }

    #[test]
    fn ipv6_then_ipv4_enables_dual_stack() {
        // Companion to `ipv4_then_ipv6_enables_dual_stack`: the order of
        // the family flags must not change the resulting dual-stack
        // request.
        let args = vec![OsString::from("--ipv6"), OsString::from("--ipv4")];
        let options = RuntimeOptions::parse(&args).expect("--ipv6 --ipv4 must parse");
        assert!(
            options.dual_stack(),
            "dual_stack must be set regardless of family-flag order"
        );
        assert_eq!(options.address_family(), Some(AddressFamily::Ipv6));
    }

    #[test]
    fn dual_stack_default_is_false() {
        // Default daemon startup (no flags, no explicit bind address) must
        // not enable dual-stack so the accept loop binds IPv4 only and
        // avoids the GitHub Actions exit-10 IPv6-then-fail pattern.
        let options = RuntimeOptions::default();
        assert!(!options.dual_stack());
    }

    #[test]
    fn parse_bind_address_option() {
        let args = vec![OsString::from("--address"), OsString::from("127.0.0.1")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.bind_address(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn parse_bind_option_alias() {
        let args = vec![OsString::from("--bind"), OsString::from("192.168.1.1")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.bind_address(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))
        );
    }

    #[test]
    fn ipv6_bind_with_ipv4_flag_is_rejected() {
        let args = vec![
            OsString::from("--ipv4"),
            OsString::from("--address"),
            OsString::from("::1"),
        ];
        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn ipv4_bind_with_ipv6_flag_is_rejected() {
        let args = vec![
            OsString::from("--ipv6"),
            OsString::from("--address"),
            OsString::from("127.0.0.1"),
        ];
        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn parse_once_sets_max_sessions_to_one() {
        let args = vec![OsString::from("--once")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.max_sessions, Some(NonZeroUsize::new(1).unwrap()));
    }

    #[test]
    fn parse_max_sessions_option() {
        let args = vec![OsString::from("--max-sessions"), OsString::from("10")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.max_sessions, Some(NonZeroUsize::new(10).unwrap()));
    }

    #[test]
    fn parse_max_connections_option() {
        let args = vec![OsString::from("--max-connections"), OsString::from("4")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.max_connections, Some(NonZeroUsize::new(4).unwrap()));
    }

    #[test]
    fn parse_max_connections_zero_is_rejected() {
        let args = vec![OsString::from("--max-connections"), OsString::from("0")];
        assert!(RuntimeOptions::parse(&args).is_err());
    }

    #[test]
    fn parse_max_connections_non_numeric_is_rejected() {
        let args = vec![OsString::from("--max-connections"), OsString::from("nope")];
        assert!(RuntimeOptions::parse(&args).is_err());
    }

    #[test]
    fn duplicate_max_connections_is_rejected() {
        let args = vec![
            OsString::from("--max-connections"),
            OsString::from("2"),
            OsString::from("--max-connections"),
            OsString::from("3"),
        ];
        assert!(RuntimeOptions::parse(&args).is_err());
    }

    #[test]
    fn tcp_fastopen_defaults_to_auto() {
        let options = RuntimeOptions::parse(&[]).expect("parse");
        assert_eq!(options.tcp_fastopen(), TcpFastOpenMode::Auto);
    }

    #[test]
    fn parse_tcp_fastopen_on() {
        let args = vec![OsString::from("--tcp-fastopen"), OsString::from("on")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.tcp_fastopen(), TcpFastOpenMode::On);
    }

    #[test]
    fn parse_tcp_fastopen_off() {
        let args = vec![OsString::from("--tcp-fastopen=off")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.tcp_fastopen(), TcpFastOpenMode::Off);
    }

    /// Parses `arguments` with `OC_RSYNC_ZERO_COPY` set to `env` (or removed)
    /// and returns the zero-copy policy stamped on the single `--module`.
    fn module_zero_copy_policy(arguments: &[&str], env: Option<&str>) -> fast_io::ZeroCopyPolicy {
        use crate::test_env::{ENV_LOCK, EnvGuard};

        let _lock = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _env = match env {
            Some(value) => EnvGuard::set(fast_io::ZERO_COPY_ENV, std::ffi::OsStr::new(value)),
            None => EnvGuard::remove(fast_io::ZERO_COPY_ENV),
        };
        let mut args: Vec<OsString> = arguments.iter().map(OsString::from).collect();
        args.push(OsString::from("--module"));
        args.push(OsString::from("data=/srv/data"));
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.modules().len(), 1);
        options.modules()[0].zero_copy_policy
    }

    // A daemon is a server: zero-copy stays off unless its operator opts in,
    // whatever any client wants.
    #[test]
    fn daemon_zero_copy_defaults_off() {
        assert_eq!(
            module_zero_copy_policy(&[], None),
            fast_io::ZeroCopyPolicy::Auto
        );
    }

    #[test]
    fn daemon_zero_copy_flag_sets_the_module_policy() {
        assert_eq!(
            module_zero_copy_policy(&["--zero-copy"], None),
            fast_io::ZeroCopyPolicy::Enabled
        );
        assert_eq!(
            module_zero_copy_policy(&["--no-zero-copy"], None),
            fast_io::ZeroCopyPolicy::Disabled
        );
    }

    #[test]
    fn daemon_zero_copy_env_sets_the_module_policy() {
        assert_eq!(
            module_zero_copy_policy(&[], Some("on")),
            fast_io::ZeroCopyPolicy::Enabled
        );
        assert_eq!(
            module_zero_copy_policy(&[], Some("off")),
            fast_io::ZeroCopyPolicy::Disabled
        );
    }

    // The flag is the operator's decision for this daemon and must override an
    // inherited environment value in both directions.
    #[test]
    fn daemon_zero_copy_flag_beats_env() {
        assert_eq!(
            module_zero_copy_policy(&["--no-zero-copy"], Some("on")),
            fast_io::ZeroCopyPolicy::Disabled
        );
        assert_eq!(
            module_zero_copy_policy(&["--zero-copy"], Some("off")),
            fast_io::ZeroCopyPolicy::Enabled
        );
    }

    #[test]
    fn parse_tcp_fastopen_rejects_unknown_value() {
        let args = vec![OsString::from("--tcp-fastopen=maybe")];
        assert!(RuntimeOptions::parse(&args).is_err());
    }

    #[test]
    fn parse_bwlimit_option() {
        let args = vec![OsString::from("--bwlimit"), OsString::from("1000")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(options.bandwidth_limit().is_some());
    }

    #[test]
    fn parse_no_bwlimit_clears_limit() {
        let args = vec![OsString::from("--no-bwlimit")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(options.bandwidth_limit().is_none());
    }

    #[test]
    fn the_last_bwlimit_counts() {
        for (args, kib) in [
            (["--bwlimit=1000", "--bwlimit=2000"], Some(2000)),
            (["--bwlimit=2000", "--bwlimit=1000"], Some(1000)),
            (["--bwlimit=1000", "--bwlimit=0"], None),
            (["--bwlimit=1000", "--no-bwlimit"], None),
            (["--no-bwlimit", "--bwlimit=0x10"], Some(16)),
        ] {
            let options = RuntimeOptions::parse(&args.map(OsString::from)).expect("parse");
            let expected = kib.and_then(|kib: u64| NonZeroU64::new(kib * 1024));
            assert_eq!(options.bandwidth_limit(), expected, "{args:?}");
        }
    }

    /// An operator who appends an option to a daemon's command line replaces
    /// the earlier one, as with rsync. The family of an address that no longer
    /// counts must not refuse the new one, but `--ipv4` still does.
    ///
    /// upstream: options.c long_daemon_options[] stores each value in one
    /// variable; only `-4` and `-6` set `default_af_hint`.
    #[test]
    fn the_last_address_counts() {
        let args = ["--address=127.0.0.1", "--address=::1"].map(OsString::from);
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.bind_address(), IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(options.address_family(), Some(AddressFamily::Ipv6));

        let args = ["--address=127.0.0.1", "--ipv4", "--address=::1"].map(OsString::from);
        assert!(RuntimeOptions::parse(&args).is_err());
    }

    #[test]
    fn parse_log_file_option() {
        let args = vec![
            OsString::from("--log-file"),
            OsString::from("/var/log/rsyncd.log"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.log_file(),
            Some(&PathBuf::from("/var/log/rsyncd.log"))
        );
    }

    #[test]
    fn the_last_log_file_counts() {
        let args = vec![
            OsString::from("--log-file"),
            OsString::from("/var/log/first.log"),
            OsString::from("--log-file"),
            OsString::from("/var/log/second.log"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.log_file(),
            Some(&PathBuf::from("/var/log/second.log"))
        );
    }

    /// A global `log file` must reach the daemon-wide sink, not just the
    /// per-module default.
    ///
    /// upstream: `log file` is a Locals entry (daemon-parm.txt:35), but
    /// `FN_LOCAL_STRING(lp_log_file, log_file)` falls back to the global value
    /// at `module_id < 0` and `daemon_main` calls `log_init(0)`
    /// (clientserver.c:1940) before accepting anything. So the global value
    /// opens a log at startup, and every diagnostic emitted before a module is
    /// selected - the listening banner, the proxy-protocol rejection at
    /// clientserver.c:1475 - lands in it.
    ///
    /// Recording the directive only as a module default left `log_file` `None`,
    /// so the sink was never opened and those lines went to stderr or nowhere.
    /// Measured against rsync 3.5.1 on the same config: upstream wrote three
    /// lines to the file and nothing to stderr; oc created no file at all.
    #[test]
    fn global_log_file_directive_opens_the_daemon_log() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(
            file,
            "log file = /var/log/global.log\n\n[share]\npath = /srv"
        )
        .expect("write config");

        let args = vec![
            OsString::from("--config"),
            OsString::from(file.path().as_os_str()),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");

        assert_eq!(
            options.log_file(),
            Some(&PathBuf::from("/var/log/global.log")),
            "the global `log file` must open the daemon-wide log"
        );
    }

    /// A global `timeout` must reach the daemon-wide handshake bound, not just
    /// the per-module default.
    ///
    /// upstream: `timeout` is `P_LOCAL` like `log file`, but
    /// `daemon_handshake_timeout(-1)` (clientserver.c:96-104) reads
    /// `lp_timeout(-1)` - the GLOBAL value - and clientserver.c:1535 arms it
    /// before ANY peer input is read, while no module has been selected.
    ///
    /// Recording the directive only as a module default left this `None`, so
    /// the pre-module phase silently took the 60s built-in bound instead of the
    /// configured one. The upstream testsuite's `daemon-handshake-timeout` cell configures
    /// exactly this shape - a global `timeout = 2` with no module involved -
    /// and observes the greeting phase end at ~2s.
    #[test]
    fn a_global_timeout_directive_bounds_the_handshake() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "timeout = 2\n\n[share]\npath = /srv").expect("write config");

        let args = vec![
            OsString::from("--config"),
            OsString::from(file.path().as_os_str()),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");

        assert_eq!(
            options.daemon_timeout(),
            NonZeroU64::new(2),
            "the global `timeout` must reach the handshake bound"
        );
    }

    /// With no `timeout` directive the bound is unset, and the handshake takes
    /// upstream's built-in `DAEMON_HANDSHAKE_TIMEOUT`.
    ///
    /// Non-vacuity companion for the test above: without it, an accessor that
    /// always returned `Some(2)` would satisfy that assertion too.
    #[test]
    fn an_absent_timeout_directive_leaves_the_handshake_bound_unset() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[share]\npath = /srv").expect("write config");

        let args = vec![
            OsString::from("--config"),
            OsString::from(file.path().as_os_str()),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");

        assert_eq!(options.daemon_timeout(), None);
    }

    /// `--log-file` outranks the config global, in either argument order.
    ///
    /// upstream: log.c:315-316 - `if (am_daemon && !logfile_name) logfile_name =
    /// lp_log_file(module_id)`. The command line fills `logfile_name` first and
    /// the config value only fills a still-empty slot, so order cannot matter.
    #[test]
    fn cli_log_file_overrides_the_config_global_in_either_order() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(
            file,
            "log file = /var/log/global.log\n\n[share]\npath = /srv"
        )
        .expect("write config");
        let config = OsString::from(file.path().as_os_str());
        let cli = PathBuf::from("/var/log/cli.log");

        for args in [
            vec![
                OsString::from("--config"),
                config.clone(),
                OsString::from("--log-file"),
                OsString::from(&cli),
            ],
            vec![
                OsString::from("--log-file"),
                OsString::from(&cli),
                OsString::from("--config"),
                config,
            ],
        ] {
            let options = RuntimeOptions::parse(&args).expect("parse");
            assert_eq!(
                options.log_file(),
                Some(&cli),
                "--log-file must win over the config global regardless of order"
            );
        }
    }

    /// A repeated global `log file` inside ONE file is last-wins, not an error.
    ///
    /// upstream: params.c:506 Parse() assigns each directive as it is read, so a
    /// second occurrence simply overwrites the first. Mirrors the same rule the
    /// other global path directives follow through `store_global_directive`.
    #[test]
    fn a_repeated_global_log_file_in_one_file_is_last_wins() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(
            file,
            "log file = /var/log/first.log\nlog file = /var/log/second.log\n\n[share]\npath = /srv"
        )
        .expect("write config");

        let args = vec![
            OsString::from("--config"),
            OsString::from(file.path().as_os_str()),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.log_file(),
            Some(&PathBuf::from("/var/log/second.log"))
        );
    }

    /// Two `--config` files naming DIFFERENT global `log file` paths are a
    /// config error, the same way `lock file` and `pid file` treat the shape.
    #[test]
    fn conflicting_global_log_file_directives_across_configs_are_rejected() {
        let mut first = NamedTempFile::new().expect("config file");
        writeln!(first, "log file = /var/log/first.log\n\n[a]\npath = /srv/a")
            .expect("write config");
        let mut second = NamedTempFile::new().expect("config file");
        writeln!(
            second,
            "log file = /var/log/second.log\n\n[b]\npath = /srv/b"
        )
        .expect("write config");

        let args = vec![
            OsString::from("--config"),
            OsString::from(first.path().as_os_str()),
            OsString::from("--config"),
            OsString::from(second.path().as_os_str()),
        ];
        assert!(RuntimeOptions::parse(&args).is_err());
    }

    #[test]
    fn parse_lock_file_option() {
        let args = vec![
            OsString::from("--lock-file"),
            OsString::from("/var/run/rsyncd.lock"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.lock_file(), Some(Path::new("/var/run/rsyncd.lock")));
    }

    #[test]
    fn duplicate_lock_file_is_rejected() {
        let args = vec![
            OsString::from("--lock-file"),
            OsString::from("/first.lock"),
            OsString::from("--lock-file"),
            OsString::from("/second.lock"),
        ];
        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn parse_pid_file_option() {
        let args = vec![
            OsString::from("--pid-file"),
            OsString::from("/var/run/rsyncd.pid"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.pid_file(), Some(Path::new("/var/run/rsyncd.pid")));
    }

    #[test]
    fn duplicate_pid_file_is_rejected() {
        let args = vec![
            OsString::from("--pid-file"),
            OsString::from("/first.pid"),
            OsString::from("--pid-file"),
            OsString::from("/second.pid"),
        ];
        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn parse_detach_sets_flag() {
        let args = vec![OsString::from("--detach")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(options.detach());
    }

    #[test]
    fn parse_no_detach_clears_flag() {
        let args = vec![OsString::from("--no-detach")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(!options.detach());
    }

    #[test]
    fn detach_default_matches_platform() {
        let args: Vec<OsString> = vec![];
        let options = RuntimeOptions::parse(&args).expect("parse");
        #[cfg(unix)]
        assert!(options.detach());
        #[cfg(windows)]
        assert!(!options.detach());
    }

    #[test]
    fn last_detach_flag_wins() {
        let args = vec![OsString::from("--no-detach"), OsString::from("--detach")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(options.detach());
    }

    #[test]
    fn parse_config_loads_modules_from_file() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[share]\npath = /srv/share\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.modules().len(), 1);
        assert_eq!(options.modules()[0].name, "share");
    }

    #[test]
    fn parse_config_stores_config_path_for_sighup_reload() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[reload_test]\npath = /srv/reload\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(
            options.config_path().is_some(),
            "config_path should be set when --config is used"
        );
        assert_eq!(options.config_path().unwrap(), file.path());
    }

    #[test]
    fn no_config_flag_yields_no_config_path() {
        let args: Vec<OsString> = vec![OsString::from("--port"), OsString::from("9999")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(
            options.config_path().is_none(),
            "config_path should be None when no --config is used"
        );
    }

    #[test]
    fn parse_config_inline_form_loads_modules() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[data]\npath = /srv/data\n").expect("write config");

        let inline_arg = format!("--config={}", file.path().display());
        let args = vec![OsString::from(inline_arg)];
        let options = RuntimeOptions::parse(&args).expect("parse inline config");
        assert_eq!(options.modules().len(), 1);
        assert_eq!(options.modules()[0].name, "data");
    }

    #[test]
    fn parse_config_with_other_options() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[files]\npath = /srv/files\n").expect("write config");

        let args = vec![
            OsString::from("--port"),
            OsString::from("9999"),
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
            OsString::from("--once"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.port, 9999);
        assert_eq!(options.modules().len(), 1);
        assert_eq!(options.modules()[0].name, "files");
    }

    #[test]
    fn parse_config_without_listen_backlog_leaves_option_unset() {
        // upstream: daemon-parm.txt declares `INTEGER listen_backlog 5`. An
        // absent directive must leave the option unset so the accept loop
        // falls back to DEFAULT_LISTEN_BACKLOG, pinned at upstream's 5 by
        // default_listen_backlog_matches_upstream.
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[share]\npath = /srv/share\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.listen_backlog(), None);
    }

    #[test]
    fn parse_config_listen_backlog_directive_overrides_default() {
        // upstream: socket.c:717 passes lp_listen_backlog() to listen(2), so
        // a configured `listen backlog` must reach RuntimeOptions intact or
        // the directive is cosmetic and the accept queue silently stays at 5.
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "listen backlog = 128\n[share]\npath = /srv/share\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.listen_backlog(), Some(128));
    }

    #[test]
    fn unsupported_option_is_rejected() {
        let args = vec![OsString::from("--unknown-option")];
        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn parses_short_verbose_stack() {
        let options = RuntimeOptions::parse(&[OsString::from("-vvv")]).expect("parse -vvv");
        assert_eq!(options.verbosity(), 3);
    }

    #[test]
    fn parses_long_verbose_and_reset() {
        let options = RuntimeOptions::parse(&[
            OsString::from("--verbose"),
            OsString::from("-v"),
            OsString::from("--verbose"),
        ])
        .expect("parse stacked verbose");
        assert_eq!(options.verbosity(), 3);

        let reset = RuntimeOptions::parse(&[OsString::from("-vv"), OsString::from("--no-verbose")])
            .expect("parse with reset");
        assert_eq!(reset.verbosity(), 0);
    }

    #[test]
    fn parse_motd_line_adds_to_motd() {
        let args = vec![
            OsString::from("--motd-line"),
            OsString::from("Welcome to the server"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        let mut expected = Motd::default();
        expected.append_line("Welcome to the server");
        assert_eq!(*options.motd(), expected);
    }

    #[test]
    fn parse_multiple_motd_lines() {
        let args = vec![
            OsString::from("--motd-line"),
            OsString::from("Line 1"),
            OsString::from("--motd-line"),
            OsString::from("Line 2"),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        let mut expected = Motd::default();
        expected.append_line("Line 1");
        expected.append_line("Line 2");
        assert_eq!(*options.motd(), expected);
    }

    #[test]
    fn parse_motd_file() {
        let motd = NamedTempFile::new().expect("motd file");
        fs::write(motd.path(), "Hello\nWorld\n").expect("write motd");

        let args = vec![
            OsString::from("--motd-file"),
            motd.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        let mut expected = Motd::default();
        expected.append_line("Hello");
        expected.append_line("World");
        assert_eq!(*options.motd(), expected);
    }

    /// An unreadable `--motd-file` is reported as a motd failure. Naming it
    /// "config" sent operators to the wrong file.
    #[test]
    fn parse_motd_file_failure_names_the_motd() {
        let dir = TempDir::new().expect("temp dir");
        let missing = dir.path().join("missing.motd");

        let error = RuntimeOptions::parse(&[
            OsString::from("--motd-file"),
            missing.as_os_str().to_os_string(),
        ])
        .expect_err("a missing motd file must fail");
        let text = error.to_string();

        assert!(
            text.contains(&format!("failed to read motd file '{}'", missing.display())),
            "{text}"
        );
        assert!(!text.contains("config"), "{text}");
    }

    #[test]
    fn cli_secrets_file_sets_global_default_for_inline_modules() {
        let secrets = NamedTempFile::new().expect("secrets file");
        set_owner_only_permissions(secrets.path());

        let module_root = TempDir::new().expect("module path");
        let module_path = module_root.path().join("data");
        fs::create_dir_all(&module_path).expect("module dir");

        let args = vec![
            OsString::from("--secrets-file"),
            secrets.path().as_os_str().to_os_string(),
            OsString::from("--module"),
            OsString::from(format!("docs={};auth users=alice", module_path.display())),
        ];

        let options = RuntimeOptions::parse(&args).expect("parse");
        let module = options.modules().first().expect("module added");

        assert_eq!(module.secrets_file(), Some(secrets.path()));
    }

    #[test]
    fn duplicate_cli_secrets_file_is_rejected() {
        let first = NamedTempFile::new().expect("first secrets");
        let second = NamedTempFile::new().expect("second secrets");
        set_owner_only_permissions(first.path());
        set_owner_only_permissions(second.path());

        let args = vec![
            OsString::from("--secrets-file"),
            first.path().as_os_str().to_os_string(),
            OsString::from("--secrets-file"),
            second.path().as_os_str().to_os_string(),
        ];

        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn parse_inline_module() {
        let module_root = TempDir::new().expect("module path");
        let module_path = module_root.path().join("data");
        fs::create_dir_all(&module_path).expect("module dir");

        let args = vec![
            OsString::from("--module"),
            OsString::from(format!("testmod={}", module_path.display())),
        ];

        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.modules().len(), 1);
        assert_eq!(options.modules()[0].name, "testmod");
    }

    #[test]
    fn duplicate_module_name_is_rejected() {
        let module_root = TempDir::new().expect("module path");
        let module_path = module_root.path().join("data");
        fs::create_dir_all(&module_path).expect("module dir");

        let args = vec![
            OsString::from("--module"),
            OsString::from(format!("testmod={}", module_path.display())),
            OsString::from("--module"),
            OsString::from(format!("testmod={}", module_path.display())),
        ];

        let result = RuntimeOptions::parse(&args);
        assert!(result.is_err());
    }

    #[test]
    fn runtime_options_clone_preserves_values() {
        let args = vec![OsString::from("--port"), OsString::from("9999")];
        let options = RuntimeOptions::parse(&args).expect("parse");
        let cloned = options.clone();
        assert_eq!(cloned.port, options.port);
        assert_eq!(cloned.brand(), options.brand());
    }

    #[test]
    fn runtime_options_debug_format() {
        let options = RuntimeOptions::default();
        let debug = format!("{options:?}");
        assert!(debug.contains("RuntimeOptions"));
    }

    #[test]
    fn runtime_options_equality() {
        let a = RuntimeOptions::default();
        let b = RuntimeOptions::default();
        assert_eq!(a, b);
    }

    #[test]
    fn default_has_no_syslog_config() {
        let options = RuntimeOptions::default();
        assert!(options.syslog_facility.is_none());
        assert!(options.syslog_tag.is_none());
    }

    #[test]
    fn syslog_config_loaded_from_config_file() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(
            file,
            "syslog facility = local5\nsyslog tag = my-daemon\n[m]\npath = /srv/m\n"
        )
        .expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.syslog_facility.as_deref(), Some("local5"));
        assert_eq!(options.syslog_tag.as_deref(), Some("my-daemon"));
    }

    #[test]
    fn syslog_config_defaults_to_none_when_absent() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert!(options.syslog_facility.is_none());
        assert!(options.syslog_tag.is_none());
    }

    #[test]
    fn address_from_config_sets_bind_address() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "address = 10.0.0.5\n[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.bind_address(),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))
        );
        assert!(options.bind_address_overridden);
    }

    #[test]
    fn cli_address_overrides_config_address() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "address = 10.0.0.5\n[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--address"),
            OsString::from("192.168.1.1"),
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(
            options.bind_address(),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))
        );
    }

    #[test]
    fn config_without_address_keeps_default() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.bind_address(), DEFAULT_BIND_ADDRESS);
        assert!(!options.bind_address_overridden);
    }

    #[test]
    fn port_from_config_sets_binding_port() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "port = 8873\n[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.port, 8873);
        assert_eq!(options.rsync_port, Some(8873));
    }

    #[test]
    fn cli_port_overrides_config_port() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "port = 8873\n[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--port"),
            OsString::from("9999"),
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.port, 9999);
    }

    #[test]
    fn config_without_port_keeps_default() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[m]\npath = /srv/m\n").expect("write config");

        let args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.port, DEFAULT_PORT);
        assert!(options.rsync_port.is_none());
    }

    fn parse_with_module_config(extra: &[&str], module_body: &str) -> RuntimeOptions {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[share]\npath = /srv/share\n{module_body}").expect("write config");
        let mut args = vec![
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        args.extend(extra.iter().map(OsString::from));
        RuntimeOptions::parse(&args).expect("parse")
    }

    /// upstream: options.c:939 accepts `--log-file-format` on the daemon
    /// command line and stores it in the `logfile_format` global. Both the
    /// `=VALUE` and the separate-argument spellings must reach it.
    #[test]
    fn parse_log_file_format_option_in_both_spellings() {
        for extra in [
            &["--log-file-format=%i %n%L"][..],
            &["--log-file-format", "%i %n%L"][..],
        ] {
            let options = parse_with_module_config(extra, "");
            let module = &options.modules()[0];
            assert!(
                module.transfer_logging,
                "{extra:?} must enable transfer logging"
            );
            assert_eq!(module.log_format.as_deref(), Some("%i %n%L"));
        }
    }

    /// upstream: clientserver.c:863 only falls back to the module's `log
    /// format` when `logfile_format` is still NULL, so the command-line value
    /// wins over the module's own format and logs even when the module leaves
    /// `transfer logging` off. rsyncd.conf(5): the option "also enables
    /// transfer logging".
    #[test]
    fn log_file_format_overrides_module_format_and_enables_logging() {
        let options = parse_with_module_config(
            &["--log-file-format=%o %f"],
            "transfer logging = no\nlog format = %f %l\n",
        );
        let module = &options.modules()[0];
        assert!(module.transfer_logging);
        assert_eq!(module.log_format.as_deref(), Some("%o %f"));
    }

    /// The override is applied after every `--config` has been read, so it
    /// wins even when it precedes `--config` on the command line.
    #[test]
    fn log_file_format_before_config_still_overrides() {
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(file, "[share]\npath = /srv/share\nlog format = %f\n").expect("write");
        let args = vec![
            OsString::from("--log-file-format=%n"),
            OsString::from("--config"),
            file.path().as_os_str().to_os_string(),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.modules()[0].log_format.as_deref(), Some("%n"));
    }

    /// Without the option, the module's own `transfer logging` and `log
    /// format` settings stand unchanged.
    #[test]
    fn modules_keep_their_logging_settings_without_log_file_format() {
        let options = parse_with_module_config(&[], "log format = %f\n");
        let module = &options.modules()[0];
        assert!(!module.transfer_logging);
        assert_eq!(module.log_format.as_deref(), Some("%f"));
    }

    /// Writes `config` to a temp file and parses the daemon arguments built by
    /// `args`, which receives that file's path.
    fn parse_with_config(
        config: &str,
        args: impl FnOnce(OsString) -> Vec<OsString>,
    ) -> Result<RuntimeOptions, DaemonError> {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("rsyncd.conf");
        fs::write(&path, config).expect("write config");
        RuntimeOptions::parse(&args(path.into_os_string()))
    }

    const DPARAM_CONFIG: &str =
        "use chroot = no\n[a]\npath = /srv/a\n[global]\nread only = yes\n[b]\npath = /srv/b\n";

    #[test]
    fn dparam_overrides_the_config_where_upstream_applies_it() {
        // upstream: loadparm.c:636-639 - set_dparams(0) runs when the first
        // module section opens, so `a` copies the override and a later
        // global line still changes it for `b`.
        for form in [["--dparam", "read only=no"], ["-M", "read only=no"]] {
            let options = parse_with_config(DPARAM_CONFIG, |path| {
                vec![
                    OsString::from(form[0]),
                    OsString::from(form[1]),
                    OsString::from("--config"),
                    path,
                ]
            })
            .expect("parse");
            let modules = options.modules();
            assert!(!modules[0].read_only, "{form:?}: a copies the override");
            assert!(modules[1].read_only, "{form:?}: b follows the later global");
        }
    }

    #[test]
    fn dparam_after_config_still_applies() {
        // upstream: options.c collects every --dparam before lp_load() runs,
        // so its position relative to --config does not matter.
        let options = parse_with_config(DPARAM_CONFIG, |path| {
            vec![
                OsString::from("--config"),
                path,
                OsString::from("-Mread only=no"),
            ]
        })
        .expect("parse");
        assert!(!options.modules()[0].read_only);
    }

    #[test]
    fn dparam_sets_daemon_values_of_a_config_without_modules() {
        // upstream: clientserver.c:1912-1916 daemon_main() applies the
        // overrides after reading the global section.
        let options = parse_with_config("pid file = /run/a.pid\n", |path| {
            vec![
                OsString::from("--config"),
                path,
                OsString::from("--dparam=pid file=/run/b.pid"),
            ]
        })
        .expect("parse");
        assert_eq!(options.pid_file(), Some(Path::new("/run/b.pid")));
    }

    #[test]
    fn dparam_without_equals_is_refused() {
        // upstream: options.c:1810-1814 and :1853-1855.
        let error = RuntimeOptions::parse(&[OsString::from("--dparam=noequals")])
            .expect_err("missing '=' must fail");
        let text = error.to_string();
        assert!(
            text.contains("--dparam value is missing an '=': noequals"),
            "{text}"
        );
        assert!(
            text.contains("--daemon --help\" for assistance with daemon mode."),
            "{text}"
        );
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn dparam_with_an_unknown_name_is_refused() {
        // upstream: options.c:1842-1843 set_dparams(1) - `Unknown parameter`.
        let error = RuntimeOptions::parse(&[OsString::from("--dparam=no such thing=1")])
            .expect_err("unknown name must fail");
        assert!(
            error
                .to_string()
                .contains("Unknown parameter \"no such thing\""),
            "{error}"
        );
        assert_eq!(error.exit_code(), 1);
    }

    #[test]
    fn sockopts_replaces_the_config_socket_options() {
        // upstream: socket.c:608-611 - a given --sockopts is used instead of
        // `socket options`, even when it is empty.
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("rsyncd.conf");
        fs::write(&path, "socket options = SO_KEEPALIVE\n").expect("write config");

        for (flag, expected) in [
            ("--sockopts=SO_SNDBUF=65536", Some("SO_SNDBUF=65536")),
            ("--sockopts=", Some("")),
        ] {
            let options = RuntimeOptions::parse(&[
                OsString::from("--config"),
                path.clone().into_os_string(),
                OsString::from(flag),
            ])
            .expect("parse");
            assert_eq!(options.socket_options(), expected, "{flag}");
        }

        let options = RuntimeOptions::parse(&[OsString::from("--config"), path.into_os_string()])
            .expect("parse");
        assert_eq!(options.socket_options(), Some("SO_KEEPALIVE"));
    }

    #[test]
    fn listener_settings_come_from_the_globals_before_the_first_module() {
        // upstream: clientserver.c:1912 load_config(1) stops at the first
        // module header, so a later [global] block changes neither the port
        // nor the pid file the listening daemon uses.
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("rsyncd.conf");
        fs::write(
            &path,
            "port = 1111\n[m]\npath = /srv/m\n[global]\nport = 2222\npid file = /run/late.pid\n",
        )
        .expect("write config");

        let options = RuntimeOptions::parse(&[OsString::from("--config"), path.into_os_string()])
            .expect("parse");
        assert_eq!(options.port, 1111);
        assert_eq!(options.pid_file(), None);
        assert_eq!(options.modules().len(), 1);
    }

    // upstream: a global `lock file =` / `syslog tag =` stores "" (loadparm.c
    // string_set), replacing the DEFAULT_LOCK_FILE / "rsyncd" defaults and
    // overriding an earlier global value; later modules copy "". A limited
    // module then fails claim_connection("") with "@ERROR: failed to open
    // lock file" (verified against a live 3.5.1 daemon).
    #[test]
    fn empty_global_lock_file_and_syslog_tag_store_empty_not_default() {
        let dir = TempDir::new().expect("tempdir");
        let data = dir.path().join("data");
        fs::create_dir(&data).expect("create data dir");
        let mut file = NamedTempFile::new().expect("config file");
        writeln!(
            file,
            "lock file = {}\nlock file =\nsyslog tag =\n[limited]\npath = {}\nmax connections = 1",
            dir.path().join("first.lock").display(),
            data.display()
        )
        .expect("write config");
        let args = vec![
            OsString::from("--config"),
            OsString::from(file.path().as_os_str()),
        ];
        let options = RuntimeOptions::parse(&args).expect("parse");
        assert_eq!(options.lock_file(), Some(Path::new("")));
        assert_eq!(options.syslog_tag(), "");
        assert_eq!(options.modules()[0].syslog_tag.as_deref(), Some(""));

        let (runtimes, _limiter) = crate::daemon::build_module_runtimes_with_lock_file(
            options.modules().to_vec(),
            options.lock_file().map(Path::to_path_buf),
        )
        .expect("build runtimes");
        match runtimes[0].try_acquire_connection() {
            Err(ModuleConnectionError::Io(_)) => {}
            _ => panic!("an empty global lock file must fail to open, not use the default"),
        }
    }

    /// A `daemon uid` or `daemon gid` the host cannot resolve loads: the value
    /// is kept for the per-connection refusal, and the gid wins when both
    /// fail, in either order, because upstream checks the gid first.
    ///
    /// upstream: clientserver.c:1593-1619 `start_daemon()`.
    #[test]
    fn runtime_options_defers_an_unresolvable_daemon_id() {
        let user = || UnresolvedId::Uid("oc_no_such_user_zz".to_owned());
        let group = || UnresolvedId::Gid("oc_no_such_group_zz".to_owned());
        let cases = [
            ("daemon uid = oc_no_such_user_zz\n", user()),
            ("daemon gid = oc_no_such_group_zz\n", group()),
            (
                "daemon uid = oc_no_such_user_zz\ndaemon gid = oc_no_such_group_zz\n",
                group(),
            ),
            (
                "daemon gid = oc_no_such_group_zz\ndaemon uid = oc_no_such_user_zz\n",
                group(),
            ),
            ("daemon gid = 0\ndaemon uid = oc_no_such_user_zz\n", user()),
        ];
        for (text, expected) in cases {
            let dir = TempDir::new().expect("config dir");
            let config = dir.path().join("rsyncd.conf");
            fs::write(&config, text).expect("write config");
            let options =
                RuntimeOptions::parse(&[OsString::from("--config"), config.into_os_string()])
                    .expect("an unresolvable daemon id must load");
            assert_eq!(options.unresolved_daemon_id, Some(expected), "{text}");
            assert_eq!(options.daemon_uid, None, "{text}");
        }
    }

    /// What a module ends up with for one string parameter.
    type Probe = fn(&ModuleDefinition) -> String;

    /// Every string parameter a module copies from the global section: its
    /// folded name, two values, whether its built-in default is NULL, and the
    /// value the module ends up with.
    ///
    /// upstream: daemon-parm.txt `Locals:` - the `STRING` and `PATH` entries.
    const LOCAL_STRINGS: &[(&str, [&str; 2], bool, Probe)] = &[
        ("authdigest", ["sha512", "sha256"], true, |m| {
            format!("{:?}", m.auth_digest)
        }),
        ("authusers", ["alice", "bob"], true, |m| {
            format!("{:?}", m.auth_users)
        }),
        ("charset", ["utf-8", "latin1"], true, |m| {
            format!("{:?}", m.charset)
        }),
        ("comment", ["one", "two"], true, |m| {
            format!("{:?}", m.comment)
        }),
        ("dontcompress", ["*.a", "*.b"], false, |m| {
            format!("{:?}", m.dont_compress)
        }),
        ("earlyexec", ["one", "two"], true, |m| {
            format!("{:?}", m.early_exec)
        }),
        ("exclude", ["*.a", "*.b"], true, |m| {
            format!("{:?}", m.exclude)
        }),
        ("excludefrom", ["/a", "/b"], true, |m| {
            format!("{:?}", m.exclude_from)
        }),
        ("filter", ["- *.a", "- *.b"], true, |m| {
            format!("{:?}", m.filter)
        }),
        ("gid", ["1", "2"], true, |m| format!("{:?}", m.gid)),
        ("hostsallow", ["10.0.0.1", "10.0.0.2"], true, |m| {
            format!("{:?}", m.hosts_allow)
        }),
        ("hostsdeny", ["10.0.0.1", "10.0.0.2"], true, |m| {
            format!("{:?}", m.hosts_deny)
        }),
        ("include", ["*.a", "*.b"], true, |m| {
            format!("{:?}", m.include)
        }),
        ("includefrom", ["/a", "/b"], true, |m| {
            format!("{:?}", m.include_from)
        }),
        ("incomingchmod", ["F600", "F640"], true, |m| {
            format!("{:?}", m.incoming_chmod)
        }),
        ("logfile", ["/a", "/b"], true, |m| {
            format!("{:?}", m.log_file)
        }),
        ("logformat", ["%f", "%l"], false, |m| {
            format!("{:?}", m.log_format)
        }),
        ("nameconverter", ["one", "two"], true, |m| {
            format!("{:?}", m.name_converter)
        }),
        ("outgoingchmod", ["F600", "F640"], true, |m| {
            format!("{:?}", m.outgoing_chmod)
        }),
        ("path", ["/srv/a", "/srv/b"], true, |m| {
            format!("{:?}", m.path)
        }),
        ("post-xferexec", ["one", "two"], true, |m| {
            format!("{:?}", m.post_xfer_exec)
        }),
        ("pre-xferexec", ["one", "two"], true, |m| {
            format!("{:?}", m.pre_xfer_exec)
        }),
        ("refuseoptions", ["delete", "compress"], true, |m| {
            format!("{:?}", m.refuse_options)
        }),
        ("secretsfile", ["/a", "/b"], true, |m| {
            format!("{:?}", m.secrets_file)
        }),
        ("syslogtag", ["one", "two"], false, |m| {
            format!("{:?}", m.syslog_tag)
        }),
        ("tempdir", ["/a", "/b"], true, |m| {
            format!("{:?}", m.temp_dir)
        }),
        ("uid", ["1", "2"], true, |m| format!("{:?}", m.uid)),
    ];

    /// The parameters that need no row in `LOCAL_STRINGS`: every section sets
    /// its own `name`, the global `lock file` is resolved when the daemon
    /// starts, and the others are global or hold no string.
    const NOT_LOCAL_STRINGS: &[&str] = &[
        "name",
        "lockfile",
        "address",
        "daemonchroot",
        "daemongid",
        "daemonuid",
        "motdfile",
        "pidfile",
        "proxyprotocolhosts",
        "socketoptions",
        "listenbacklog",
        "port",
        "proxyprotocol",
        "maxconnections",
        "maxverbosity",
        "timeout",
        "syslogfacility",
        "fakesuper",
        "forwardlookup",
        "ignoreerrors",
        "ignorenonreadable",
        "insecurelinks",
        "list",
        "readonly",
        "reverselookup",
        "strictmodes",
        "transferlogging",
        "writeonly",
        "mungesymlinks",
        "numericids",
        "opennoatime",
        "usechroot",
        "usepam",
        "paralleldeltascan",
    ];

    /// Returns `probe` of a module that sets `own`, in a config whose global
    /// section says `before` above it and `after` below it.
    fn probe_module(before: &str, own: &str, after: &str, probe: Probe) -> String {
        let dir = TempDir::new().expect("config dir");
        let config = dir.path().join("rsyncd.conf");
        // A secrets file only reaches a module that authenticates.
        let auth = if [before, own, after].concat().contains("secretsfile") {
            "auth users = alice"
        } else {
            ""
        };
        fs::write(
            &config,
            format!("{before}\n[m]\n{auth}\n{own}\n[global]\n{after}\n"),
        )
        .expect("write config");
        let options = RuntimeOptions::parse(&[OsString::from("--config"), config.into_os_string()])
            .expect("the config loads");
        probe(&options.modules()[0])
    }

    /// A string parameter that is set to nothing is set: a module's empty value
    /// switches the global one off, and an empty global value a module copied
    /// is not replaced by a later one. Losing that distinction applied a global
    /// `incoming chmod` or `refuse options` the module had switched off.
    ///
    /// upstream: loadparm.c:350-351 FN_LOCAL_STRING takes the section's value
    /// whenever it is not NULL; loadparm.c:397-401 init_section() copies the
    /// global value when the section starts.
    #[test]
    fn an_empty_string_parameter_is_a_set_value() {
        for &(key, [first, second], default_is_null, probe) in LOCAL_STRINGS {
            let set = |value: &str| format!("{key} = {value}");
            let nothing = probe_module("", &set(""), "", probe);
            let one = probe_module("", &set(first), "", probe);
            let two = probe_module("", &set(second), "", probe);
            let unset = probe_module("", "", "", probe);
            assert_ne!(one, nothing, "{key}: the probe tells the values apart");
            assert_ne!(one, two, "{key}: the probe tells the values apart");

            let late = if default_is_null { &one } else { &unset };
            let cases = [
                (
                    "the module's empty value",
                    set(first),
                    set(""),
                    String::new(),
                    &nothing,
                ),
                (
                    "an empty value, global below",
                    String::new(),
                    set(""),
                    set(first),
                    &nothing,
                ),
                (
                    "the module's own value",
                    set(first),
                    set(second),
                    String::new(),
                    &two,
                ),
                (
                    "the global value above",
                    set(first),
                    String::new(),
                    String::new(),
                    &one,
                ),
                (
                    "the first global value",
                    set(first),
                    String::new(),
                    set(second),
                    &one,
                ),
                (
                    "an empty global value",
                    set(""),
                    String::new(),
                    set(first),
                    &nothing,
                ),
                (
                    "the global value below",
                    String::new(),
                    String::new(),
                    set(first),
                    late,
                ),
            ];
            for (rule, before, own, after, expected) in cases {
                assert_eq!(
                    &probe_module(&before, &own, &after, probe),
                    expected,
                    "{key}: {rule} wins"
                );
            }
        }
    }

    /// A new daemon parameter must either join the table above or be named as
    /// one that does not belong there.
    #[test]
    fn every_parameter_is_covered_by_the_string_table_or_exempt() {
        let mut listed: Vec<&str> = LOCAL_STRINGS.iter().map(|row| row.0).collect();
        listed.extend(NOT_LOCAL_STRINGS);
        listed.sort_unstable();
        let mut known: Vec<&str> = PARAMETER_NAMES
            .iter()
            .copied()
            .filter(|name| !name.starts_with("quic"))
            .collect();
        known.sort_unstable();
        assert_eq!(listed, known);
    }

    /// A `--module` takes the config's global values wherever it stands on the
    /// command line, keeps its own empty `refuse options`, and stays in its
    /// place among the modules.
    #[test]
    fn a_command_line_module_starts_from_the_global_values() {
        let dir = TempDir::new().expect("config dir");
        let config = dir.path().join("rsyncd.conf");
        fs::write(
            &config,
            "refuse options = delete\nincoming chmod = F600\n[c]\npath = /srv/c\n",
        )
        .expect("write config");
        let options = RuntimeOptions::parse(&[
            OsString::from("--module"),
            OsString::from("a=/srv/a"),
            OsString::from("--config"),
            config.into_os_string(),
            OsString::from("--module"),
            OsString::from("z=/srv/z;refuse options="),
        ])
        .expect("parse");
        let seen: Vec<_> = options
            .modules()
            .iter()
            .map(|m| (m.name.as_str(), m.refuse_options.len(), m.incoming_chmod()))
            .collect();
        assert_eq!(
            seen,
            [
                ("a", 1, Some("F600")),
                ("c", 1, Some("F600")),
                ("z", 0, Some("F600")),
            ]
        );
    }
}
