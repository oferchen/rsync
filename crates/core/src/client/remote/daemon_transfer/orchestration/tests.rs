use super::super::connection::DaemonTransferRequest;
use super::arguments::build_full_daemon_args as build_full_daemon_args_os;
use super::server_config::{build_server_config_for_generator, build_server_config_for_receiver};
use super::transfer::{
    DaemonProgressAdapter, is_dry_run_remote_close, read_files_from_for_forwarding,
};

use crate::client::config::ClientConfig;
use crate::client::module_list::DaemonAddress;

use protocol::ProtocolVersion;

/// Test shim rendering the daemon argv (`Vec<OsString>`) as `Vec<String>` for
/// these option-fidelity assertions. `build_full_daemon_args` returns
/// `Vec<OsString>` so a non-UTF-8 operand byte survives to the wire; every
/// operand in these fixtures is ASCII, so the lossy render is exact. A
/// non-UTF-8 operand's byte fidelity is pinned by a dedicated golden test.
fn build_full_daemon_args(
    config: &ClientConfig,
    request: &DaemonTransferRequest,
    protocol: ProtocolVersion,
    is_sender: bool,
) -> Vec<String> {
    build_full_daemon_args_os(config, request, protocol, is_sender)
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

mod protect_args_daemon_tests {
    use super::super::arguments::send_daemon_arguments;
    use super::*;
    use crate::client::config::IconvSetting;

    fn test_daemon_request() -> DaemonTransferRequest {
        DaemonTransferRequest {
            address: DaemonAddress::new("127.0.0.1".to_owned(), 873),
            module: "test".to_owned(),
            path: std::ffi::OsString::new(),
            username: None,
            extra_paths: Vec::new(),
        }
    }

    /// Sends the daemon argv for `config` and splits the wire into its two
    /// phases: NUL-terminated args, each phase ended by an empty arg.
    fn wire_phases(config: &ClientConfig, is_sender: bool) -> (Vec<String>, Vec<String>) {
        let mut wire = Vec::new();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        send_daemon_arguments(
            &mut wire,
            config,
            &test_daemon_request(),
            protocol,
            is_sender,
        )
        .expect("send daemon args");
        let mut fields = wire
            .split(|&byte| byte == 0)
            .map(|field| String::from_utf8_lossy(field).into_owned());
        let phase1 = fields.by_ref().take_while(|f| !f.is_empty()).collect();
        let phase2 = fields.take_while(|f| !f.is_empty()).collect();
        (phase1, phase2)
    }

    /// The compact flag string for `config` with `prefix` letters right after
    /// the `-`; the option and capability letters (per platform) come from
    /// the builders the argument list uses.
    fn flag_string(config: &ClientConfig, is_sender: bool, prefix: &str) -> String {
        let letters = crate::client::remote::flags::build_server_flag_string(config);
        let suffix = transfer::setup::build_capability_string_suffix(
            crate::client::remote::pull_inc_recurse::advertise_inc_recurse(config, !is_sender),
        );
        format!("-{prefix}{}{suffix}", &letters[1..])
    }

    fn utf8_to_latin1(protect_args: bool) -> ClientConfig {
        ClientConfig::builder()
            .protect_args(Some(protect_args))
            .iconv(IconvSetting::Explicit {
                local: "UTF-8".to_owned(),
                remote: Some("ISO-8859-1".to_owned()),
            })
            .build()
    }

    /// upstream: options.c:2850-2986 server_options() - under `-s` the args
    /// before the `NULL` are `--server`, `--sender`, the flag string carrying
    /// the `s` and `--iconv`; clientserver.c:443-450 sends exactly those in
    /// phase 1. The daemon is sent the LOCAL charset because the client's
    /// setup_iconv() truncates `iconv_opt` at the comma first
    /// (clientserver.c:171-172, rsync.c:119-123).
    #[test]
    fn protected_pull_sends_flags_and_local_iconv_in_phase_one() {
        let config = utf8_to_latin1(true);
        let (phase1, _) = wire_phases(&config, true);
        assert_eq!(
            phase1,
            [
                "--server",
                "--sender",
                &flag_string(&config, true, "s"),
                "--iconv=UTF-8"
            ]
        );
    }

    /// rsync.c:284-296 send_protected_args() sends `rsync` and only the args
    /// after the `NULL`. A repeated `--server` makes an rsync 3.5.2 daemon
    /// clear `iconv_opt` (options.c:1535-1547) and close the module `charset`
    /// converters (clientserver.c:1279-1289), so the list goes unconverted.
    #[test]
    fn protected_pull_repeats_nothing_from_phase_one_in_phase_two() {
        let (_, phase2) = wire_phases(&utf8_to_latin1(true), true);
        assert_eq!(phase2, ["rsync", ".", "test/"]);
    }

    #[test]
    fn protected_push_phase_one_has_no_sender_or_iconv_when_unconfigured() {
        let config = ClientConfig::builder().protect_args(Some(true)).build();
        let (phase1, phase2) = wire_phases(&config, false);
        assert_eq!(phase1, ["--server", &flag_string(&config, false, "s")]);
        assert_eq!(phase2, ["rsync", ".", "test/"]);
    }

    /// options.c:2975-2983 - without `-s`, `--iconv` still directly follows
    /// the flag string and names the local charset.
    #[test]
    fn unprotected_pull_sends_local_iconv_after_the_flag_string() {
        let config = utf8_to_latin1(false);
        let (phase1, phase2) = wire_phases(&config, true);
        assert_eq!(
            phase1,
            [
                "--server",
                "--sender",
                &flag_string(&config, true, ""),
                "--iconv=UTF-8",
                ".",
                "test/"
            ]
        );
        assert!(phase2.is_empty());
    }

    /// upstream: options.c:2909-2913, :2969 - the daemon argv for `-HH` is the
    /// `-H` argv with one more `H`; the capability suffix, with oc's private
    /// `Z` letter when OC_CONSECUTIVE_MATCH=1, keeps the same bytes.
    #[test]
    fn doubled_hard_links_leave_the_rest_of_the_daemon_argv_unchanged() {
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        for consecutive in [false, true] {
            let _env = if consecutive {
                platform::env::EnvGuard::set("OC_CONSECUTIVE_MATCH", std::ffi::OsStr::new("1"))
            } else {
                platform::env::EnvGuard::remove("OC_CONSECUTIVE_MATCH")
            };
            let args = |level| {
                let config = ClientConfig::builder().hard_links_level(level).build();
                build_full_daemon_args(&config, &request, protocol, false)
            };
            let (one, two) = (args(1), args(2));
            let cluster_at = |args: &[String]| {
                args.iter()
                    .position(|arg| {
                        arg.starts_with('-') && !arg.starts_with("--") && arg.contains("e.")
                    })
                    .expect("option cluster with the capability suffix")
            };
            let (at_one, at_two) = (cluster_at(&one), cluster_at(&two));
            assert_eq!(
                (at_one, one.len()),
                (at_two, two.len()),
                "{one:?} vs {two:?}"
            );
            assert_eq!(two[at_two], one[at_one].replacen('H', "HH", 1));
            for (index, (a, b)) in one.iter().zip(&two).enumerate() {
                if index != at_one {
                    assert_eq!(a, b, "argument {index}");
                }
            }
            let suffix = &one[at_one][one[at_one].find("e.").expect("suffix")..];
            assert_eq!(suffix.ends_with('Z'), consecutive, "{suffix}");
        }
    }

    #[test]
    fn build_full_args_includes_module_path() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert_eq!(args[0], "--server");
        assert!(args.contains(&".".to_owned()));
        let last = args.last().unwrap();
        assert!(last.starts_with(&request.module));
    }

    /// upstream: clientserver.c:354-392 sends every pull source after `.`,
    /// in operand order, and the first operand's bare module name as
    /// `modname/` (:360-361).
    /// A single-source pull sends exactly the argument list it sent before
    /// later sources were supported: the extra-operand step adds nothing
    /// (pinned byte for byte; the CLI capture against a master build agrees).
    #[test]
    fn build_full_args_for_one_source_are_unchanged() {
        let config = ClientConfig::default();
        let mut request = test_daemon_request();
        request.path = "I".into();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);
        // The capability letters are per platform (Windows advertises no
        // `L`), so they come from the builder the argument list uses.
        let capabilities = format!(
            "-{}",
            transfer::setup::build_capability_string_suffix(
                crate::client::remote::pull_inc_recurse::advertise_inc_recurse(&config, false)
            )
        );
        assert_eq!(args, ["--server", "--sender", &capabilities, ".", "test/I"]);
    }

    #[test]
    fn build_full_args_sends_every_pull_source_in_order() {
        let config = ClientConfig::default();
        let mut request = test_daemon_request();
        request.path = "I".into();
        request.extra_paths = vec!["test/J".into(), "test".into(), "other/K".into()];
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);

        let dot = args.iter().rposition(|a| a == ".").unwrap();
        assert_eq!(args[dot + 1..], ["test/I", "test/J", "test/", "other/K"]);
    }

    #[test]
    fn build_full_args_sender_flag() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert_eq!(args[0], "--server");
        assert_eq!(args[1], "--sender");
    }

    /// `-M` / `--remote-option` values must reach a DAEMON peer, not only a
    /// remote-shell one: upstream builds both argvs with the same
    /// `server_options()` (`options.c:3185-3192` appends `remote_options[]`;
    /// called from `clientserver.c:340` for a daemon and `main.c:624` for a
    /// remote shell). Before this, every `-M` was silently dropped on an
    /// `rsync://` transfer - which also made the daemon's `--insecure-links`
    /// refusal unreachable, since `-M` is the only way to inject it.
    #[test]
    fn build_full_args_forwards_remote_options() {
        let config = ClientConfig::builder()
            .remote_options(vec!["--insecure-links", "--fake-super"])
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.contains(&"--insecure-links".to_owned()),
            "-M values must reach the daemon argv: {args:?}"
        );
        assert!(
            args.contains(&"--fake-super".to_owned()),
            "every -M value must be forwarded, not just the first: {args:?}"
        );

        // upstream appends them AFTER the options and BEFORE the caller's `.`
        // and module path (clientserver.c:340-357), so a peer parsing the argv
        // still sees them as options rather than operands.
        let dot = args.iter().position(|a| a == ".").expect("cwd operand");
        let last_remote_option = args
            .iter()
            .rposition(|a| a == "--fake-super")
            .expect("forwarded option");
        assert!(
            last_remote_option < dot,
            "-M values must precede the cwd operand: {args:?}"
        );
    }

    /// Non-vacuity companion: with no `-M` given, nothing is appended, so the
    /// test above cannot pass by the option arriving from some other source.
    #[test]
    fn build_full_args_appends_nothing_without_remote_options() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);
        assert!(!args.iter().any(|a| a == "--insecure-links"));
    }

    /// Finds the compact flag string in the daemon args (starts with `-`, not `--`).
    fn find_flag_string(args: &[String]) -> &str {
        args.iter()
            .find(|a| a.starts_with('-') && !a.starts_with("--"))
            .map(String::as_str)
            .expect("flag string not found in daemon args")
    }

    #[test]
    fn build_full_args_capability_flags_protocol30() {
        // upstream: options.c:2969 - capability string is embedded in the
        // compact flag string for protocol >= 30.
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        let flags = find_flag_string(&args);
        assert!(
            flags.contains("e."),
            "protocol 30+ must embed capability in flag string: {flags}"
        );
    }

    /// Without a short option, only protocol 30 and later send a word of
    /// letters. A daemon takes a lone `-` for a path, and a push then writes to
    /// the root of the module.
    #[test]
    fn no_short_option_sends_no_lone_dash() {
        let request = test_daemon_request();
        for version in [28, 29, 30u8] {
            let protocol = ProtocolVersion::try_from(version).unwrap();
            for (is_sender, options) in [
                (false, &["--server"][..]),
                (true, &["--server", "--sender"][..]),
            ] {
                let words = |protect| {
                    // The builder presets recursion.
                    let config = ClientConfig::builder()
                        .recursive(false)
                        .protect_args(protect)
                        .build();
                    let args = build_full_daemon_args(&config, &request, protocol, is_sender);
                    let dot = args.iter().position(|arg| arg == ".").expect("a `.`");
                    let (letters, other) = args[..dot]
                        .iter()
                        .cloned()
                        .partition::<Vec<_>, _>(|arg| !arg.starts_with("--"));
                    assert_eq!(other, options, "protocol {version}");
                    letters
                };
                let (plain, secluded) = (words(None), words(Some(true)));
                if version < 30 {
                    assert!(plain.is_empty(), "protocol {version}: {plain:?}");
                    assert_eq!(secluded, ["-s"], "protocol {version}");
                } else {
                    assert!(plain[0].starts_with("-e."), "{plain:?}");
                    assert!(secluded[0].starts_with("-se."), "{secluded:?}");
                }
            }
        }
    }

    #[test]
    fn build_full_args_no_capability_flags_protocol29() {
        let config = ClientConfig::builder().times(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(29u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        let flags = find_flag_string(&args);
        assert!(
            !flags.contains("e."),
            "protocol 29 must not embed capability: {flags}"
        );
    }

    #[test]
    fn build_full_args_push_includes_inc_recurse_capability_by_default() {
        // ISI.h: sender-side INC_RECURSE is default-on, matching upstream
        // rsync 3.4.x. A recursive daemon push capability includes 'i' by
        // default. upstream: the capability string is embedded in the compact
        // flag string.
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let request = test_daemon_request();

        let config_default = ClientConfig::builder().recursive(true).build();
        let args_default = build_full_daemon_args(&config_default, &request, protocol, false);
        let flags_default = find_flag_string(&args_default);
        let caps_default = flags_default
            .split("e.")
            .nth(1)
            .expect("capability suffix present");
        assert!(
            caps_default.contains('i'),
            "default push capability must include 'i': {flags_default}"
        );

        let config_off = ClientConfig::builder()
            .recursive(true)
            .inc_recursive_send(false)
            .build();
        let args_off = build_full_daemon_args(&config_off, &request, protocol, false);
        let flags_off = find_flag_string(&args_off);
        let caps_off = flags_off
            .split("e.")
            .nth(1)
            .expect("capability suffix present");
        assert!(
            !caps_off.contains('i'),
            "--no-inc-recursive must suppress 'i' on push capability: {flags_off}"
        );
    }

    #[test]
    fn build_full_args_push_omits_inc_recurse_without_recursion() {
        // upstream: compat.c:173 set_allow_inc_recurse() clears
        // allow_inc_recurse when `!recurse || use_qsort`, and options.c:3220-3221
        // only emits 'i' when it survives. Verified against rsync 3.4.4 (3.5.1
        // keeps the same rule): a non-recursive push sends `-e.LsfxCIvu` and `-r --qsort` sends
        // `-re.LsfxCIvu`, while `-r` alone sends `-re.iLsfxCIvu`.
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let request = test_daemon_request();

        for (label, config) in [
            ("non-recursive", ClientConfig::default()),
            (
                "--qsort",
                ClientConfig::builder().recursive(true).qsort(true).build(),
            ),
        ] {
            let args = build_full_daemon_args(&config, &request, protocol, false);
            let flags = find_flag_string(&args);
            let caps = flags.split("e.").nth(1).expect("capability suffix present");
            assert!(!caps.contains('i'), "{label} push must omit 'i': {flags}");
        }
    }

    #[test]
    fn build_full_args_pull_advertises_inc_recurse_capability_by_default() {
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let request = test_daemon_request();

        let config_default = ClientConfig::builder().build();
        let args_default = build_full_daemon_args(&config_default, &request, protocol, true);
        let flags_default = find_flag_string(&args_default);
        let caps_default = flags_default
            .split("e.")
            .nth(1)
            .expect("capability suffix present");
        assert!(
            caps_default.contains('i'),
            "pull (daemon-is-sender) must advertise 'i' by default: {flags_default}"
        );

        let config_off = ClientConfig::builder().inc_recursive_send(false).build();
        let args_off = build_full_daemon_args(&config_off, &request, protocol, true);
        let flags_off = find_flag_string(&args_off);
        let caps_off = flags_off
            .split("e.")
            .nth(1)
            .expect("capability suffix present");
        assert!(
            !caps_off.contains('i'),
            "--no-inc-recursive must suppress 'i' on pull capability: {flags_off}"
        );
    }

    // upstream: options.c:2882-2901 - `if (am_sender) { ... } else { if
    // (copy_links) 'L'; if (copy_dirlinks) 'k'; }`. On a PULL the daemon is the
    // sender (is_sender=true, we_are_sender=false), so L/k ride the wire to it -
    // copy_links/copy_dirlinks dereference symlinks on the SENDER. A builder that
    // sent them on a push (to the remote receiver) diverged from upstream.
    #[test]
    fn build_full_args_pull_packs_copy_links_and_dirlinks() {
        let config = ClientConfig::builder()
            .copy_links(true)
            .copy_dirlinks(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);

        let flags = find_flag_string(&args);
        // Isolate the transfer letters from the `e.` capability suffix, which
        // itself carries an 'L' (log_format) that would false-positive.
        let transfer = flags.split("e.").next().expect("transfer letters");
        assert!(
            transfer.contains('L'),
            "pull (daemon-is-sender) must pack 'L' (copy-links): {flags}"
        );
        assert!(
            transfer.contains('k'),
            "pull (daemon-is-sender) must pack 'k' (copy-dirlinks): {flags}"
        );
    }

    // upstream: options.c:2882-2895 - on a PUSH the local client is the sender
    // (is_sender=false, we_are_sender=true), so server_options() takes the
    // `am_sender` branch and never packs L/k. The local sender dereferences
    // symlinks itself; the remote receiver must not receive copy-links.
    #[test]
    fn build_full_args_push_omits_copy_links_and_dirlinks() {
        let config = ClientConfig::builder()
            .copy_links(true)
            .copy_dirlinks(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        let flags = find_flag_string(&args);
        let transfer = flags.split("e.").next().expect("transfer letters");
        assert!(
            !transfer.contains('L'),
            "push must omit 'L' (copy-links rides only to a remote sender): {flags}"
        );
        assert!(
            !transfer.contains('k'),
            "push must omit 'k' (copy-dirlinks rides only to a remote sender): {flags}"
        );
    }

    // upstream: options.c:2866-2867 - `for (i = 0; i < verbose && i < 9; i++)
    // argstr[x++] = 'v';`. The daemon wire must carry one 'v' per verbosity
    // level so the remote half emits matching verbose diagnostics. The `e.`
    // capability suffix also contains a 'v', so the count is checked against
    // the transfer-letter portion only.
    #[test]
    fn build_full_args_packs_verbose_v_per_level() {
        let config = ClientConfig::builder().verbosity(2).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        let flags = find_flag_string(&args);
        let transfer = flags.split("e.").next().expect("transfer letters");
        assert_eq!(
            transfer.matches('v').count(),
            2,
            "verbosity 2 must pack exactly two 'v' in the transfer letters: {flags}"
        );
    }

    #[test]
    fn build_full_args_includes_compare_dest() {
        let config = ClientConfig::builder()
            .compare_destination("/tmp/compare")
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--compare-dest=/tmp/compare"),
            "expected --compare-dest=/tmp/compare in args: {args:?}"
        );
    }

    #[test]
    fn build_full_args_includes_copy_dest() {
        let config = ClientConfig::builder()
            .copy_destination("/tmp/copy")
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--copy-dest=/tmp/copy"),
            "expected --copy-dest=/tmp/copy in args: {args:?}"
        );
    }

    #[test]
    fn build_full_args_includes_link_dest() {
        let config = ClientConfig::builder().link_destination("/prev").build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--link-dest=/prev"),
            "expected --link-dest=/prev in args: {args:?}"
        );
    }

    // upstream: options.c:3109-3110 - --delete-missing-args is always
    // forwarded to the daemon because deleting a missing arg needs both
    // sides to cooperate: the sender emits the mode-0 sentinel and the
    // receiver must have missing_args==2 to accept it (flist.c:1197-1200) and
    // run delete_item (generator.c:1749-1753). Without this the daemon rejects
    // the mode-0 entry with "invalid file mode 00" (upstream #910) or,
    // against an oc daemon, silently keeps the stale destination path.
    #[test]
    fn build_full_args_forwards_delete_missing_args_on_push() {
        let config = ClientConfig::builder().delete_missing_args(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        // is_sender=false => daemon is receiver (client push).
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--delete-missing-args"),
            "push must forward --delete-missing-args so the daemon accepts \
             the mode-0 sentinel and deletes the missing arg: {args:?}"
        );
    }

    #[test]
    fn build_full_args_forwards_delete_missing_args_on_pull() {
        let config = ClientConfig::builder().delete_missing_args(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        // is_sender=true => daemon is sender (client pull). Both sides still
        // need the flag, so it is forwarded regardless of direction.
        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            args.iter().any(|a| a == "--delete-missing-args"),
            "pull must also forward --delete-missing-args (both sides cooperate): {args:?}"
        );
    }

    // upstream: options.c:3111-3112 - --ignore-missing-args is forwarded
    // only when the local side is the receiver (`!am_sender`); a sender can
    // honour ignore by itself and never tells the receiver. Here
    // is_sender=true means the daemon is the sender, so the local side is
    // the receiver and the flag must be forwarded.
    #[test]
    fn build_full_args_forwards_ignore_missing_args_only_on_pull() {
        let config = ClientConfig::builder().ignore_missing_args(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        // Pull (daemon is sender, local side is receiver): forwarded.
        let pull = build_full_daemon_args(&config, &request, protocol, true);
        assert!(
            pull.iter().any(|a| a == "--ignore-missing-args"),
            "pull (local receiver) must forward --ignore-missing-args: {pull:?}"
        );

        // Push (daemon is receiver, local side is sender): NOT forwarded,
        // the sender handles the missing arg locally.
        let push = build_full_daemon_args(&config, &request, protocol, false);
        assert!(
            !push.iter().any(|a| a == "--ignore-missing-args"),
            "push (local sender) must not forward --ignore-missing-args: {push:?}"
        );
    }

    // Mutual exclusivity: with both flags set the builder emits only the
    // delete form (upstream options.c:3109-3112's `if/else if` gives
    // --delete-missing-args precedence, matching options.c:2362-2363 where
    // missing_args==3 is simplified to 2).
    #[test]
    fn build_full_args_delete_wins_over_ignore_missing_args() {
        let config = ClientConfig::builder()
            .delete_missing_args(true)
            .ignore_missing_args(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(args.iter().any(|a| a == "--delete-missing-args"));
        assert!(
            !args.iter().any(|a| a == "--ignore-missing-args"),
            "delete-missing-args must take precedence: {args:?}"
        );
    }

    // upstream: options.c:3093-3094 - `if (am_root > 1) --super`, inside the
    // am_sender block. On a daemon push the client is the sender, so --super is
    // forwarded to the remote receiver which performs the privileged operations.
    // Shared with the SSH builder via flags::sender_super_stats_args.
    #[test]
    fn build_full_args_forwards_super_on_push_only() {
        let config = ClientConfig::builder().super_mode(Some(true)).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        // Push (is_sender=false => daemon is receiver, local side is sender).
        let push = build_full_daemon_args(&config, &request, protocol, false);
        assert!(
            push.iter().any(|a| a == "--super"),
            "daemon push must forward --super: {push:?}"
        );

        // Pull (is_sender=true => daemon is sender): --super is receiver-side and
        // must not be forwarded to the remote sender.
        let pull = build_full_daemon_args(&config, &request, protocol, true);
        assert!(
            !pull.iter().any(|a| a == "--super"),
            "daemon pull must not forward --super: {pull:?}"
        );

        // Not requested: never forwarded.
        let off = ClientConfig::default();
        let args = build_full_daemon_args(&off, &request, protocol, false);
        assert!(!args.iter().any(|a| a == "--super"));
    }

    // upstream: options.c:3097-3098 - `if (do_stats) --stats`, inside the
    // am_sender block. Forwarded only on a daemon push, where the remote
    // receiver/generator computes the transfer statistics.
    #[test]
    fn build_full_args_forwards_stats_on_push_only() {
        let config = ClientConfig::builder().stats(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let push = build_full_daemon_args(&config, &request, protocol, false);
        assert!(
            push.iter().any(|a| a == "--stats"),
            "daemon push must forward --stats: {push:?}"
        );

        let pull = build_full_daemon_args(&config, &request, protocol, true);
        assert!(
            !pull.iter().any(|a| a == "--stats"),
            "daemon pull must not forward --stats: {pull:?}"
        );

        let off = ClientConfig::default();
        let args = build_full_daemon_args(&off, &request, protocol, false);
        assert!(!args.iter().any(|a| a == "--stats"));
    }

    // WHY: the daemon push builder must emit the sender-only --super/--stats
    // trailer with the same spelling and adjacency as the SSH push builder,
    // since both consume flags::sender_super_stats_args. This encodes the
    // SSH<->daemon parity that task #48 established for the SSH path.
    #[test]
    fn build_full_args_super_stats_match_ssh_push_order() {
        let config = ClientConfig::builder()
            .super_mode(Some(true))
            .stats(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        let super_pos = args
            .iter()
            .position(|a| a == "--super")
            .expect("--super must be present");
        let stats_pos = args
            .iter()
            .position(|a| a == "--stats")
            .expect("--stats must be present");
        assert_eq!(
            stats_pos,
            super_pos + 1,
            "--super must immediately precede --stats: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_missing_args_by_default() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args
                .iter()
                .any(|a| a == "--delete-missing-args" || a == "--ignore-missing-args"),
            "no missing-args flag by default: {args:?}"
        );
    }

    #[test]
    fn build_full_args_includes_multiple_reference_dirs() {
        let config = ClientConfig::builder()
            .link_destination("/prev1")
            .link_destination("/prev2")
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--link-dest=/prev1"),
            "expected --link-dest=/prev1 in args: {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "--link-dest=/prev2"),
            "expected --link-dest=/prev2 in args: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_reference_dirs_when_empty() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a.starts_with("--compare-dest=")
                || a.starts_with("--copy-dest=")
                || a.starts_with("--link-dest=")),
            "should not emit reference dir args when empty: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_reference_dirs_in_pull_mode() {
        // upstream: options.c:3182-3191 - reference dirs are inside if(am_sender).
        let config = ClientConfig::builder()
            .compare_destination("/tmp/compare")
            .link_destination("/prev")
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            !args.iter().any(|a| a.starts_with("--compare-dest=")
                || a.starts_with("--copy-dest=")
                || a.starts_with("--link-dest=")),
            "pull mode should not send reference dir args to daemon: {args:?}"
        );
    }

    #[test]
    fn build_full_args_includes_log_format_for_itemize_push() {
        // upstream: options.c:2559-2563,2948-2951 - `-i` alone installs the
        // default "%i %n%L" format, so `stdout_format_has_i` is set and the
        // server arg is --log-format=%i on a push. The CLI models this by
        // setting `out_format_forwards_i`.
        let config = ClientConfig::builder()
            .itemize_changes(true)
            .out_format_forwards_i(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        // is_sender=false means daemon is NOT sender, i.e., client IS sender (push)
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--log-format=%i"),
            "push with itemize should include --log-format=%i: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_log_format_for_itemize_pull() {
        // upstream: options.c:3011 - --log-format only sent when am_sender.
        // In pull mode (daemon is sender), client handles itemize locally.
        let config = ClientConfig::builder()
            .itemize_changes(true)
            .out_format_forwards_i(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        // is_sender=true means daemon IS sender (pull)
        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            !args.iter().any(|a| a == "--log-format=%i"),
            "pull with itemize should not include --log-format=%i: {args:?}"
        );
    }

    #[test]
    fn build_full_args_uses_ii_log_format_for_itemize_unchanged_push() {
        // upstream: options.c:3013-3014 server_options() - `-ii`
        // (stdout_format_has_i > 1) forwards `--log-format=%i%I` so the daemon
        // receiver also itemizes unchanged entries. `-i` alone forwards `%i`.
        let config = ClientConfig::builder()
            .itemize_changes(true)
            .itemize_unchanged(true)
            .out_format_forwards_i(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--log-format=%i%I"),
            "push with -ii should forward --log-format=%i%I: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--log-format=%i"),
            "the -i form must not also appear: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_log_format_without_itemize() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a.starts_with("--log-format")),
            "should not include --log-format without itemize: {args:?}"
        );
    }

    #[test]
    fn build_full_args_forwards_log_format_o_for_operation_push() {
        // upstream: options.c:3017-3018 - an out-format with `%o` (no `%i`)
        // forwards `--log-format=%o` on a push so the daemon emits operation
        // output.
        let config = ClientConfig::builder()
            .out_format_has_operation(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--log-format=%o"),
            "push with %o out-format should forward --log-format=%o: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_log_format_o_on_pull() {
        // upstream: options.c:3011 - the chain is gated on `am_sender`; a pull
        // (daemon is sender) never forwards a --log-format arg.
        let config = ClientConfig::builder()
            .out_format_has_operation(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            !args.iter().any(|a| a.starts_with("--log-format")),
            "pull must not forward --log-format: {args:?}"
        );
    }

    #[test]
    fn build_full_args_out_format_without_i_forwards_o_not_i_with_dash_i() {
        // upstream: options.c:2551-2563 - `stdout_format_has_i` is derived from
        // the resolved out-format string, not the `-i` flag. `--out-format="%o"
        // -i` keeps the explicit "%o" format (no `%i`), so has_i stays 0 and the
        // server arg must be `--log-format=%o`, NOT `%i`. The CLI models this by
        // NOT setting `out_format_forwards_i` when the explicit format lacks %i.
        let config = ClientConfig::builder()
            .itemize_changes(true)
            .out_format_forwards_i(false)
            .out_format_has_operation(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--log-format=%o"),
            "explicit %o out-format must forward --log-format=%o: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a.starts_with("--log-format=%i")),
            "must not forward --log-format=%i when the format lacks %i: {args:?}"
        );
    }

    #[test]
    fn build_full_args_explicit_out_format_with_i_forwards_log_format_i() {
        // upstream: options.c:2551-2555 - an explicit `--out-format="%i"` sets
        // `stdout_format_has_i` even without `-i`, so the server arg is
        // --log-format=%i. The CLI models this via `out_format_forwards_i`.
        let config = ClientConfig::builder().out_format_forwards_i(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--log-format=%i"),
            "explicit %i out-format must forward --log-format=%i: {args:?}"
        );
    }

    #[test]
    fn build_full_args_forwards_log_format_placeholder_when_not_verbose() {
        // upstream: options.c:3019-3020 - an out-format with neither `%i` nor
        // `%o` forwards the placeholder `--log-format=X` for a non-verbose push.
        let config = ClientConfig::builder().out_format_placeholder(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--log-format=X"),
            "push with plain out-format should forward --log-format=X: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_log_format_placeholder_when_verbose() {
        // upstream: options.c:3019 - the `X` placeholder only forwards when the
        // client is not verbose.
        let config = ClientConfig::builder()
            .out_format_placeholder(true)
            .verbosity(1)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a == "--log-format=X"),
            "verbose client must not forward --log-format=X: {args:?}"
        );
    }

    #[test]
    fn build_full_args_forwards_deprecated_remove_sent_files() {
        // upstream: options.c:3231-3234 - the deprecated `--remove-sent-files`
        // spelling is forwarded verbatim; the canonical form must not appear.
        let config = ClientConfig::builder()
            .remove_source_files(true)
            .remove_sent_files(true)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--remove-sent-files"),
            "expected --remove-sent-files in args: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--remove-source-files"),
            "canonical spelling must not also appear: {args:?}"
        );
    }

    #[test]
    fn build_full_args_forwards_canonical_remove_source_files() {
        // upstream: options.c:3231-3232 - the canonical spelling is forwarded
        // when the user did not type the deprecated alias.
        let config = ClientConfig::builder().remove_source_files(true).build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--remove-source-files"),
            "expected --remove-source-files in args: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--remove-sent-files"),
            "deprecated spelling must not appear: {args:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_full_args_forwards_groupmap_wildcard_verbatim() {
        // upstream: options.c:3164-3165 - --groupmap value is shipped verbatim
        // through the daemon secluded-args byte stream. Wildcards like `*`
        // must survive so the receiver's `uidlist.c:parse_name_map()` sees
        // `strpbrk(cp, "*[?")` and installs a `NFLAGS_WILD_NAME_MATCH` rule.
        let group_mapping = ::metadata::GroupMapping::parse("*:1234").expect("parse groupmap");
        let config = ClientConfig::builder()
            .group_mapping(Some(group_mapping))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--groupmap=*:1234"),
            "expected --groupmap=*:1234 verbatim (no backslash escape): {args:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_full_args_forwards_usermap_wildcard_verbatim() {
        let user_mapping = ::metadata::UserMapping::parse("*:5678").expect("parse usermap");
        let config = ClientConfig::builder()
            .user_mapping(Some(user_mapping))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            args.iter().any(|a| a == "--usermap=*:5678"),
            "expected --usermap=*:5678 verbatim: {args:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_full_args_forwards_groupmap_multi_rule_verbatim() {
        // Multi-rule specs (comma-separated) must round-trip without rule
        // reordering or whitespace mangling.
        let group_mapping =
            ::metadata::GroupMapping::parse("100-200:1234,wheel:9999,*:0").expect("parse groupmap");
        let config = ClientConfig::builder()
            .group_mapping(Some(group_mapping))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter()
                .any(|a| a == "--groupmap=100-200:1234,wheel:9999,*:0"),
            "expected multi-rule groupmap verbatim: {args:?}"
        );
    }

    #[test]
    fn build_full_args_omits_groupmap_when_unset() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a.starts_with("--groupmap")),
            "default config must not emit --groupmap: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a.starts_with("--usermap")),
            "default config must not emit --usermap: {args:?}"
        );
    }

    #[test]
    fn secluded_args_round_trip_preserves_groupmap_wildcard() {
        // Wire-byte regression: the secluded-args (protect-args) protocol must
        // ship `--groupmap=*:1234` byte-for-byte from sender to receiver. This
        // mirrors the wire path used when `protect_args` is active and the
        // daemon reads phase-2 args via `recv_secluded_args()` -- the upstream
        // `read_args()` equivalent in oc-rsync.
        use protocol::secluded_args::{recv_secluded_args, send_secluded_args};
        use std::io::Cursor;

        let sent = vec![
            "rsync",
            "--server",
            "--groupmap=*:1234",
            "--usermap=*:5678",
            ".",
            "module/",
        ];
        let mut wire = Vec::new();
        send_secluded_args(&mut wire, &sent, None).expect("send");

        // Wildcard must appear unescaped on the wire.
        assert!(
            wire.windows(b"--groupmap=*:1234\0".len())
                .any(|w| w == b"--groupmap=*:1234\0"),
            "wildcard '*' must reach the wire unescaped"
        );

        let mut cursor = Cursor::new(wire);
        let received = recv_secluded_args(&mut cursor, None, None, None).expect("recv");
        assert_eq!(received, sent);
    }

    // UTS-15.b: the client-side daemon argv builder must never emit
    // `--write-batch` / `--read-batch` / `--only-write-batch`. They are
    // client-local flags (upstream `options.c:813-815`) that drive batch-
    // file tee or replay on the client; routing them to the daemon caused
    // a silent connection close at protocol byte ~2241725 because the
    // daemon rejects them in daemon mode.
    //
    // Today no code path adds them to `build_full_daemon_args`, but the
    // sanitiser at the end of the builder is defense-in-depth: a future
    // refactor that forwards `remote_options` or any other user-supplied
    // list into the daemon path would otherwise reintroduce the leak.
    #[test]
    fn build_full_args_strips_write_batch_flag() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let mut args = build_full_daemon_args(&config, &request, protocol, false);
        // Simulate a defect upstream of the sanitiser: inject the flag.
        args.insert(2, "--write-batch=/tmp/batch.out".to_owned());

        super::super::arguments::tests::strip_for_test(&mut args);

        assert!(
            !args.iter().any(|a| a.starts_with("--write-batch")),
            "--write-batch must not reach the daemon argv: {args:?}"
        );
    }

    #[test]
    fn build_full_args_strips_read_batch_flag_and_orphan_value() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let mut args = build_full_daemon_args(&config, &request, protocol, false);
        // Two-arg form: flag + bare positional value. Both must drop so the
        // value does not become an orphan path argument the daemon would
        // mis-parse as a module-relative source.
        args.insert(2, "--read-batch".to_owned());
        args.insert(3, "/tmp/batch.in".to_owned());

        super::super::arguments::tests::strip_for_test(&mut args);

        assert!(
            !args.iter().any(|a| a == "--read-batch"),
            "--read-batch must not reach the daemon argv: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "/tmp/batch.in"),
            "two-arg value must not orphan-leak: {args:?}"
        );
    }

    #[test]
    fn build_full_args_strips_only_write_batch_flag() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let mut args = build_full_daemon_args(&config, &request, protocol, false);
        args.insert(2, "--only-write-batch=/tmp/dry.out".to_owned());

        super::super::arguments::tests::strip_for_test(&mut args);

        assert!(
            !args.iter().any(|a| a.starts_with("--only-write-batch")),
            "--only-write-batch must not reach the daemon argv: {args:?}"
        );
    }

    #[test]
    fn build_full_args_default_path_emits_no_batch_flags() {
        // upstream: options.c:server_options() never emits write-batch /
        // read-batch tokens; the only related token is the literal
        // `--only-write-batch=X` placeholder at options.c:3026-3027 which
        // upstream only writes when `write_batch < 0`. The default path of
        // our builder must mirror that.
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();
        let args = build_full_daemon_args(&config, &request, protocol, false);

        for arg in &args {
            assert!(
                !arg.starts_with("--write-batch")
                    && !arg.starts_with("--read-batch")
                    && !arg.starts_with("--only-write-batch"),
                "default daemon argv contained batch flag {arg:?}: {args:?}"
            );
        }
    }
}

mod server_config_reference_dirs {
    use super::*;
    use crate::client::config::ReferenceDirectoryKind;

    #[test]
    fn receiver_config_propagates_reference_directories() {
        let config = ClientConfig::builder()
            .compare_destination("/tmp/compare")
            .link_destination("/prev")
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.reference_directories.len(), 2);
        assert_eq!(
            server_config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Compare
        );
        assert_eq!(
            server_config.reference_directories[0]
                .path()
                .to_str()
                .unwrap(),
            "/tmp/compare"
        );
        assert_eq!(
            server_config.reference_directories[1].kind(),
            ReferenceDirectoryKind::Link
        );
        assert_eq!(
            server_config.reference_directories[1]
                .path()
                .to_str()
                .unwrap(),
            "/prev"
        );
    }

    #[test]
    fn generator_config_propagates_reference_directories() {
        let config = ClientConfig::builder()
            .copy_destination("/tmp/copy")
            .build();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.reference_directories.len(), 1);
        assert_eq!(
            server_config.reference_directories[0].kind(),
            ReferenceDirectoryKind::Copy
        );
        assert_eq!(
            server_config.reference_directories[0]
                .path()
                .to_str()
                .unwrap(),
            "/tmp/copy"
        );
    }

    #[test]
    fn receiver_config_empty_reference_dirs_by_default() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.reference_directories.is_empty());
    }

    /// On a daemon pull the local client IS the receiver and runs
    /// backup.c:make_backup() itself. `make_backups` rides in the compact 'b'
    /// letter, but --backup-dir / --suffix are long-form values (upstream
    /// options.c:2448-2493) that must be carried onto the receiver config, else
    /// effective_backup_suffix() falls back to "~" and the backup lands beside the
    /// file instead of in --backup-dir.
    #[test]
    fn receiver_config_propagates_backup_dir_and_suffix() {
        let config = ClientConfig::builder()
            .backup(true)
            .backup_directory(Some("/bak"))
            .backup_suffix(Some(".old"))
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.flags.backup);
        assert_eq!(
            server_config.backup_dir.as_deref(),
            Some(std::path::Path::new("/bak"))
        );
        assert_eq!(server_config.backup_suffix.as_deref(), Some(".old"));
    }

    #[test]
    fn receiver_config_without_backup_has_no_backup_dir() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.flags.backup);
        assert!(server_config.backup_dir.is_none());
        assert!(server_config.backup_suffix.is_none());
    }

    /// On a daemon pull the local client IS the receiver and applies
    /// --ignore-existing itself (upstream generator.c:1821 skips existing dest
    /// files). options.c:3099-3100 forwards the flag to the remote only when
    /// am_sender, so on a pull it never rides the wire and must be carried onto
    /// the receiver config. Regression guard for the daemon pull that overwrote
    /// an existing destination file instead of skipping it.
    #[test]
    fn receiver_config_propagates_ignore_existing() {
        let config = ClientConfig::builder().ignore_existing(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.file_selection.ignore_existing);
    }

    /// Without --ignore-existing the receiver config leaves the flag clear.
    #[test]
    fn receiver_config_without_ignore_existing_stays_clear() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.file_selection.ignore_existing);
    }

    /// On a daemon (rsync://) pull the local client IS the receiver and applies
    /// `--chmod` itself. `--chmod` is never forwarded to the remote daemon
    /// (upstream options.c:1909 parses it into `chmod_modes`, absent from
    /// server_options), so the receiver applies it as it reads each flist entry
    /// (flist.c:1222). The receiver config must carry the parsed modifiers,
    /// distinct from the module `incoming chmod` the far side applies.
    #[test]
    fn receiver_config_propagates_chmod() {
        let modifiers = ::metadata::ChmodModifiers::parse("D2755,F640").expect("parse chmod spec");
        let config = ClientConfig::builder()
            .chmod(Some(modifiers.clone()))
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.chmod.as_ref(), Some(&modifiers));
    }

    /// Without `--chmod` the receiver config carries no chmod modifiers, so the
    /// destination mode is preserved exactly as sent.
    #[test]
    fn receiver_config_without_chmod_has_none() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.chmod.is_none());
    }

    /// On a daemon pull the local client IS the receiver and applies --usermap
    /// itself as it reads the incoming id list. Upstream options.c:3160-3162
    /// forwards --usermap to the remote only when am_sender, so on a pull it
    /// never rides the wire and must be carried onto the receiver config.
    /// Regression guard for the daemon pull that ignored --usermap.
    #[cfg(unix)]
    #[test]
    fn receiver_config_propagates_usermap() {
        let mapping = ::metadata::UserMapping::parse("*:5678").expect("parse usermap");
        let config = ClientConfig::builder()
            .user_mapping(Some(mapping.clone()))
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.user_mapping.as_ref(), Some(&mapping));
    }

    /// The gid counterpart of --usermap (upstream options.c:3164-3165).
    #[cfg(unix)]
    #[test]
    fn receiver_config_propagates_groupmap() {
        let mapping = ::metadata::GroupMapping::parse("*:1234").expect("parse groupmap");
        let config = ClientConfig::builder()
            .group_mapping(Some(mapping.clone()))
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.group_mapping.as_ref(), Some(&mapping));
    }

    /// Without --usermap/--groupmap the receiver config carries no id maps.
    #[test]
    fn receiver_config_without_id_maps_has_none() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.user_mapping.is_none());
        assert!(server_config.group_mapping.is_none());
    }

    /// On a daemon pull the local client IS the receiver and writes file content
    /// in-place into an existing device node under --write-devices. Upstream
    /// options.c:3160-3161 forwards it to the remote only when am_sender, so on a
    /// pull it must be carried onto the receiver config.
    #[test]
    fn receiver_config_propagates_write_devices() {
        let config = ClientConfig::builder().write_devices(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.write.write_devices);
    }

    /// On a daemon pull the local client IS the receiver and follows a
    /// symlink-to-dir at the destination under -K. Upstream options.c:2882-2884
    /// packs the compact 'K' only when am_sender, so on a pull it must be carried
    /// onto the receiver config.
    #[test]
    fn receiver_config_propagates_keep_dirlinks() {
        let config = ClientConfig::builder().keep_dirlinks(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.flags.keep_dirlinks);
    }

    /// On a daemon pull the local client IS the receiver and picks a fuzzy basis
    /// under -y/--fuzzy. Upstream options.c:2891-2895 packs the compact 'y' only
    /// when am_sender, so on a pull the fuzzy level must be carried onto the
    /// receiver config.
    #[test]
    fn receiver_config_propagates_fuzzy_level() {
        let config = ClientConfig::builder().fuzzy_level(2).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.flags.fuzzy_level, 2);
    }

    /// On a daemon pull the local client IS the receiver and stages the temp
    /// file itself (upstream receiver.c:328 get_tmpname() honours tmpdir).
    /// options.c:3106-3109 forwards --temp-dir to the remote only when am_sender,
    /// so on a pull it never rides the wire and must be carried onto the receiver
    /// config, distinct from the module `temp dir` directive the far side
    /// applies. Regression guard for the daemon pull that staged temps in the
    /// destination directory.
    #[test]
    fn receiver_config_propagates_temp_dir() {
        let config = ClientConfig::builder()
            .temp_directory(Some("/var/tmp/rsync"))
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(
            server_config.temp_dir.as_deref(),
            Some(std::path::Path::new("/var/tmp/rsync"))
        );
    }

    /// Without --temp-dir the receiver config leaves temp_dir unset.
    #[test]
    fn receiver_config_without_temp_dir_stays_none() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.temp_dir.is_none());
    }

    /// On a daemon pull the local client IS the receiver and applies
    /// --omit-dir-times itself (upstream rsync.c:719 skips a directory's mtime,
    /// generator.c:2744 gates the retouch pass). options.c:2822-2823 packs the
    /// compact 'O' only when am_sender, so on a pull it never rides the wire and
    /// must be carried onto the receiver config. Regression guard for the daemon
    /// pull that set directory mtimes from the source.
    #[test]
    fn receiver_config_propagates_omit_dir_times() {
        let config = ClientConfig::builder().omit_dir_times(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.flags.omit_dir_times);
    }

    /// Without --omit-dir-times the receiver config leaves the flag clear.
    #[test]
    fn receiver_config_without_omit_dir_times_stays_clear() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.flags.omit_dir_times);
    }

    /// On a daemon (rsync://) pull the local client IS the receiver and applies
    /// --omit-link-times itself (upstream rsync.c:720). options.c:2889-2890
    /// packs the compact 'J' only when am_sender, so on a pull it must be
    /// carried onto the receiver config.
    #[test]
    fn receiver_config_propagates_omit_link_times() {
        let config = ClientConfig::builder().omit_link_times(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.flags.omit_link_times);
    }

    /// Without --omit-link-times the receiver config leaves the flag clear.
    #[test]
    fn receiver_config_without_omit_link_times_stays_clear() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.flags.omit_link_times);
    }

    /// On a daemon (rsync://) pull the local client IS the receiver and applies
    /// -E itself (upstream rsync.c:472 dest_mode()). options.c:2933-2934 packs the
    /// compact 'E' only when am_sender, so on a pull it must be carried onto the
    /// receiver config.
    #[test]
    fn receiver_config_propagates_preserve_executability() {
        let config = ClientConfig::builder().executability(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.flags.preserve_executability);
    }

    /// Without -E the receiver config leaves the flag clear.
    #[test]
    fn receiver_config_without_preserve_executability_stays_clear() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.flags.preserve_executability);
    }

    /// On a daemon (rsync://) pull the local client IS the receiver and creates
    /// the dest-arg path chain itself. `--mkpath` is never forwarded to the
    /// remote daemon (upstream options.c:3245-3246 gates it on am_sender), so the
    /// receiver config must carry it (main.c:759 make_path). Regression guard for
    /// the rsync:// pull that failed with "failed to create destination root ...
    /// No such file or directory" against a missing deep destination.
    #[test]
    fn receiver_config_propagates_mkpath() {
        let config = ClientConfig::builder().mkpath(true).build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.flags.mkpath);
    }

    /// Without `--mkpath` the receiver config leaves the flag clear, so a missing
    /// destination parent stays a fatal error, matching upstream main.c:817-821.
    #[test]
    fn receiver_config_without_mkpath_stays_clear() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.flags.mkpath);
    }

    /// Without -K/-y/--write-devices/--temp-dir/--omit-dir-times/--mkpath the
    /// receiver config leaves those flags clear.
    #[test]
    fn receiver_config_without_receiver_only_flags_stays_clear() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();

        assert!(!server_config.write.write_devices);
        assert!(!server_config.flags.keep_dirlinks);
        assert_eq!(server_config.flags.fuzzy_level, 0);
    }

    /// On a daemon (rsync://) push the local client IS the sender and applies
    /// `--chmod` itself as it builds each outgoing flist entry (upstream
    /// flist.c:1967 send_file_name() -> tweak_mode()). `--chmod` is never
    /// forwarded to the remote daemon receiver, so the generator config must
    /// carry the parsed modifiers, distinct from the module `incoming chmod` the
    /// daemon applies. Regression guard for the daemon push that left every file
    /// at its source mode while local copies and pulls applied `--chmod`.
    #[test]
    fn generator_config_propagates_chmod() {
        let modifiers = ::metadata::ChmodModifiers::parse("D2755,F640").expect("parse chmod spec");
        let config = ClientConfig::builder()
            .chmod(Some(modifiers.clone()))
            .build();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();

        assert_eq!(server_config.chmod.as_ref(), Some(&modifiers));
    }

    /// Without `--chmod` the daemon generator config carries no chmod modifiers,
    /// so the source mode travels unchanged.
    #[test]
    fn generator_config_without_chmod_has_none() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.chmod.is_none());
    }

    #[test]
    fn generator_config_empty_reference_dirs_by_default() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();

        assert!(server_config.reference_directories.is_empty());
    }

    #[test]
    fn generator_config_sets_files_from_for_local_file_push() {
        // upstream: options.c:3211 - when the client is the sender and
        // --files-from points to a local file, the generator reads filenames
        // directly from the file (not via the protocol stream).
        let config = ClientConfig::builder()
            .files_from(crate::client::config::FilesFromSource::LocalFile(
                std::path::PathBuf::from("/tmp/list.txt"),
            ))
            .build();

        let local_paths = vec![std::ffi::OsString::from("src/")];
        let server_config =
            build_server_config_for_generator(&config, &local_paths, Vec::new()).unwrap();

        assert_eq!(
            server_config.file_selection.files_from_path.as_deref(),
            Some("/tmp/list.txt"),
            "generator should read files-from from local file for push"
        );
    }

    #[test]
    fn generator_config_sets_files_from_for_remote_source() {
        let config = ClientConfig::builder()
            .files_from(crate::client::config::FilesFromSource::RemoteFile(
                "/srv/list.txt".to_owned(),
            ))
            .build();

        let local_paths = vec![std::ffi::OsString::from("src/")];
        let server_config =
            build_server_config_for_generator(&config, &local_paths, Vec::new()).unwrap();

        assert_eq!(
            server_config.file_selection.files_from_path.as_deref(),
            Some("-"),
            "generator should read files-from from protocol stream for remote source"
        );
        assert!(
            server_config.file_selection.from0,
            "remote files-from uses NUL-separated wire format"
        );
    }

    #[test]
    fn generator_config_propagates_itemize_flag() {
        // upstream: options.c:3011-3021 - the local ServerConfig must have
        // info_flags.itemize set so the generator's maybe_emit_itemize()
        // produces client-side output via the callback.
        let config = ClientConfig::builder().itemize_changes(true).build();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();

        assert!(
            server_config.flags.info_flags.itemize,
            "itemize_changes should propagate to server config info_flags"
        );
    }

    // WHY: --parallel-delta-scan never goes on the wire, so a push only scans
    // in parallel if this transport's in-process sender config carries it.
    // The remote-shell path once dropped it silently while the daemon and
    // embedded-ssh paths kept it.
    #[test]
    fn daemon_push_sender_config_carries_parallel_delta_scan() {
        let config = ClientConfig::builder().parallel_delta_scan(true).build();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();
        assert!(server_config.flags.parallel_delta_scan);
    }

    #[test]
    fn generator_config_itemize_default_false() {
        let config = ClientConfig::default();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();

        assert!(
            !server_config.flags.info_flags.itemize,
            "itemize should be false by default"
        );
    }
}

mod dry_run_remote_close_tests {
    use super::*;
    use std::io;

    #[test]
    fn broken_pipe_is_remote_close() {
        let err = io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe");
        assert!(is_dry_run_remote_close(&err));
    }

    #[test]
    fn connection_reset_is_remote_close() {
        let err = io::Error::new(io::ErrorKind::ConnectionReset, "connection reset");
        assert!(is_dry_run_remote_close(&err));
    }

    #[test]
    fn connection_aborted_is_remote_close() {
        let err = io::Error::new(io::ErrorKind::ConnectionAborted, "connection aborted");
        assert!(is_dry_run_remote_close(&err));
    }

    #[test]
    fn unexpected_eof_is_remote_close() {
        let err = io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected eof");
        assert!(is_dry_run_remote_close(&err));
    }

    #[test]
    fn timeout_is_not_remote_close() {
        let err = io::Error::new(io::ErrorKind::TimedOut, "timed out");
        assert!(!is_dry_run_remote_close(&err));
    }

    #[test]
    fn permission_denied_is_not_remote_close() {
        let err = io::Error::new(io::ErrorKind::PermissionDenied, "permission denied");
        assert!(!is_dry_run_remote_close(&err));
    }

    #[test]
    fn connection_refused_is_not_remote_close() {
        let err = io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused");
        assert!(!is_dry_run_remote_close(&err));
    }

    #[test]
    fn other_error_is_not_remote_close() {
        let err = io::Error::other("some other error");
        assert!(!is_dry_run_remote_close(&err));
    }
}

mod files_from_daemon_args_tests {
    use super::*;
    use crate::client::config::FilesFromSource;
    use std::path::PathBuf;

    fn test_daemon_request() -> DaemonTransferRequest {
        DaemonTransferRequest {
            address: DaemonAddress::new("127.0.0.1".to_owned(), 873),
            module: "test".to_owned(),
            path: std::ffi::OsString::new(),
            username: None,
            extra_paths: Vec::new(),
        }
    }

    #[test]
    fn push_with_local_file_omits_files_from_arg() {
        // upstream: options.c:3211 - when client is sender and files_from
        // is local, the arg is NOT sent to the daemon.
        let config = ClientConfig::builder()
            .files_from(FilesFromSource::LocalFile(PathBuf::from("/tmp/list.txt")))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a.starts_with("--files-from")),
            "push should not send --files-from to daemon: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a == "--from0"),
            "push should not send --from0 to daemon: {args:?}"
        );
    }

    #[test]
    fn push_with_stdin_omits_files_from_arg() {
        let config = ClientConfig::builder()
            .files_from(FilesFromSource::Stdin)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a.starts_with("--files-from")),
            "push with stdin should not send --files-from to daemon: {args:?}"
        );
    }

    #[test]
    fn pull_with_local_file_sends_files_from_stdin() {
        // upstream: options.c:3211-3220 - when client is receiver (pull), local
        // files are forwarded as --files-from=- with --from0.
        let config = ClientConfig::builder()
            .files_from(FilesFromSource::LocalFile(PathBuf::from("/tmp/list.txt")))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            args.iter().any(|a| a == "--files-from=-"),
            "pull should send --files-from=- to daemon: {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "--from0"),
            "pull should send --from0 to daemon: {args:?}"
        );
    }

    #[test]
    fn pull_with_stdin_sends_files_from_stdin() {
        let config = ClientConfig::builder()
            .files_from(FilesFromSource::Stdin)
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            args.iter().any(|a| a == "--files-from=-"),
            "pull with stdin should send --files-from=- to daemon: {args:?}"
        );
    }

    #[test]
    fn push_with_remote_file_sends_files_from_path() {
        let config = ClientConfig::builder()
            .files_from(FilesFromSource::RemoteFile("/remote/list.txt".to_owned()))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            args.iter().any(|a| a == "--files-from=/remote/list.txt"),
            "should send remote --files-from path: {args:?}"
        );
    }

    #[test]
    fn pull_with_remote_file_sends_files_from_path() {
        let config = ClientConfig::builder()
            .files_from(FilesFromSource::RemoteFile("/remote/list.txt".to_owned()))
            .build();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, true);

        assert!(
            args.iter().any(|a| a == "--files-from=/remote/list.txt"),
            "should send remote --files-from path: {args:?}"
        );
    }

    #[test]
    fn no_files_from_omits_arg() {
        let config = ClientConfig::default();
        let request = test_daemon_request();
        let protocol = ProtocolVersion::try_from(32u8).unwrap();

        let args = build_full_daemon_args(&config, &request, protocol, false);

        assert!(
            !args.iter().any(|a| a.starts_with("--files-from")),
            "should not include --files-from: {args:?}"
        );
    }
}

mod files_from_forwarding_tests {
    use super::*;
    use crate::client::config::{ClientConfigBuilder, FilesFromSource};
    use std::io::Cursor;

    fn test_builder() -> ClientConfigBuilder {
        ClientConfigBuilder::default().transfer_args(["/src", "rsync://host/mod/"])
    }

    #[test]
    fn read_from_local_file_newline_delimited() {
        let dir = test_support::create_tempdir();
        let list_file = dir.path().join("list.txt");
        std::fs::write(&list_file, "file1.txt\nfile2.txt\nsubdir/file3.txt\n").unwrap();

        let config = test_builder()
            .files_from(FilesFromSource::LocalFile(list_file))
            .build();

        let data = read_files_from_for_forwarding(&config).unwrap().wire;

        let mut reader = Cursor::new(&data);
        let filenames = protocol::read_files_from_stream(&mut reader, None).unwrap();
        assert_eq!(
            filenames,
            vec![
                b"file1.txt".to_vec(),
                b"file2.txt".to_vec(),
                b"subdir/file3.txt".to_vec()
            ]
        );
    }

    #[test]
    fn read_from_local_file_nul_delimited() {
        let dir = test_support::create_tempdir();
        let list_file = dir.path().join("list.txt");
        std::fs::write(&list_file, "alpha.txt\0beta.txt\0").unwrap();

        let config = test_builder()
            .files_from(FilesFromSource::LocalFile(list_file))
            .from0(true)
            .build();

        let data = read_files_from_for_forwarding(&config).unwrap().wire;

        let mut reader = Cursor::new(&data);
        let filenames = protocol::read_files_from_stream(&mut reader, None).unwrap();
        assert_eq!(filenames, vec![b"alpha.txt".to_vec(), b"beta.txt".to_vec()]);
    }

    #[test]
    fn read_from_nonexistent_file_returns_error() {
        let config = test_builder()
            .files_from(FilesFromSource::LocalFile(std::path::PathBuf::from(
                "/nonexistent/list.txt",
            )))
            .build();

        let err = read_files_from_for_forwarding(&config).unwrap_err();
        assert!(err.to_string().contains("failed to open --files-from"));
    }

    #[test]
    fn no_forwarding_for_none() {
        let config = test_builder().build();

        let data = read_files_from_for_forwarding(&config).unwrap().wire;
        assert!(data.is_empty());
    }

    #[test]
    fn no_forwarding_for_remote_file() {
        let config = test_builder()
            .files_from(FilesFromSource::RemoteFile("/remote/list.txt".to_owned()))
            .build();

        let data = read_files_from_for_forwarding(&config).unwrap().wire;
        assert!(data.is_empty());
    }

    #[test]
    fn empty_local_file_produces_terminator() {
        let dir = test_support::create_tempdir();
        let list_file = dir.path().join("empty.txt");
        std::fs::write(&list_file, "").unwrap();

        let config = test_builder()
            .files_from(FilesFromSource::LocalFile(list_file))
            .build();

        let data = read_files_from_for_forwarding(&config).unwrap().wire;

        // upstream: io.c:464 ends the list with `ff_lastchar ? 2 : 1` NULs, and
        // `ff_lastchar` starts as NUL (io.c:132), so an empty list is one byte.
        assert_eq!(data, b"\0");

        let mut reader = Cursor::new(&data);
        let filenames = protocol::read_files_from_stream(&mut reader, None).unwrap();
        assert!(filenames.is_empty());
    }

    #[test]
    fn roundtrip_with_crlf_line_endings() {
        let dir = test_support::create_tempdir();
        let list_file = dir.path().join("list.txt");
        std::fs::write(&list_file, "file1.txt\r\nfile2.txt\r\n").unwrap();

        let config = test_builder()
            .files_from(FilesFromSource::LocalFile(list_file))
            .build();

        let data = read_files_from_for_forwarding(&config).unwrap().wire;

        let mut reader = Cursor::new(&data);
        let filenames = protocol::read_files_from_stream(&mut reader, None).unwrap();
        assert_eq!(
            filenames,
            vec![b"file1.txt".to_vec(), b"file2.txt".to_vec()]
        );
    }

    #[test]
    fn files_from_data_on_connection_config() {
        use transfer::config::ConnectionConfig;

        let mut conn = ConnectionConfig::default();
        assert!(conn.files_from_data.is_none());

        conn.files_from_data = Some(b"file1.txt\0file2.txt\0\0".to_vec());
        assert!(conn.files_from_data.is_some());

        let data = conn.files_from_data.take().unwrap();
        assert_eq!(data, b"file1.txt\0file2.txt\0\0");
        assert!(conn.files_from_data.is_none());
    }
}

mod daemon_progress_adapter_tests {
    use super::*;
    use crate::client::progress::{ClientProgressObserver, ClientProgressUpdate};
    use crate::server::{TransferProgressCallback, TransferProgressEvent};
    use std::path::Path;
    use std::time::Instant;

    /// Captures progress updates for assertion in tests.
    struct CapturingObserver {
        updates: Vec<(u64, usize, usize, bool)>,
    }

    impl CapturingObserver {
        fn new() -> Self {
            Self {
                updates: Vec::new(),
            }
        }
    }

    impl ClientProgressObserver for CapturingObserver {
        fn on_progress(&mut self, update: &ClientProgressUpdate) {
            self.updates.push((
                update.overall_transferred(),
                update.index(),
                update.total(),
                update.flist_eof(),
            ));
        }
    }

    #[test]
    fn adapter_accumulates_bytes_across_files() {
        let mut observer = CapturingObserver::new();
        let start = Instant::now();
        let mut adapter = DaemonProgressAdapter::new(&mut observer, start);

        let event1 = TransferProgressEvent {
            path: Path::new("file1.txt"),
            file_bytes: 1000,
            total_file_bytes: Some(1000),
            files_done: 1,
            total_files: 3,
            files_remaining: 2,
            flist_eof: true,
        };
        adapter.on_file_transferred(&event1);

        let event2 = TransferProgressEvent {
            path: Path::new("file2.txt"),
            file_bytes: 2000,
            total_file_bytes: Some(2000),
            files_done: 2,
            total_files: 3,
            files_remaining: 1,
            flist_eof: true,
        };
        adapter.on_file_transferred(&event2);

        assert_eq!(observer.updates.len(), 2);
        // First update: 1000 bytes
        assert_eq!(observer.updates[0].0, 1000);
        assert_eq!(observer.updates[0].1, 1);
        assert_eq!(observer.updates[0].2, 3);
        // Second update: 1000 + 2000 = 3000 bytes cumulative
        assert_eq!(observer.updates[1].0, 3000);
        assert_eq!(observer.updates[1].1, 2);
        assert_eq!(observer.updates[1].2, 3);
    }

    #[test]
    fn adapter_forwards_flist_eof_flag() {
        let mut observer = CapturingObserver::new();
        let start = Instant::now();
        let mut adapter = DaemonProgressAdapter::new(&mut observer, start);

        let event = TransferProgressEvent {
            path: Path::new("inc.txt"),
            file_bytes: 500,
            total_file_bytes: Some(500),
            files_done: 1,
            total_files: 2,
            files_remaining: 1,
            flist_eof: false,
        };
        adapter.on_file_transferred(&event);

        assert_eq!(observer.updates.len(), 1);
        assert!(!observer.updates[0].3, "flist_eof should be false");
    }

    #[test]
    fn adapter_single_file_reports_correct_totals() {
        let mut observer = CapturingObserver::new();
        let start = Instant::now();
        let mut adapter = DaemonProgressAdapter::new(&mut observer, start);

        let event = TransferProgressEvent {
            path: Path::new("only.bin"),
            file_bytes: 4096,
            total_file_bytes: Some(4096),
            files_done: 1,
            total_files: 1,
            files_remaining: 0,
            flist_eof: true,
        };
        adapter.on_file_transferred(&event);

        assert_eq!(observer.updates.len(), 1);
        assert_eq!(observer.updates[0].0, 4096);
        assert_eq!(observer.updates[0].1, 1);
        assert_eq!(observer.updates[0].2, 1);
        assert!(observer.updates[0].3);
    }

    #[test]
    fn adapter_zero_byte_file_handled() {
        let mut observer = CapturingObserver::new();
        let start = Instant::now();
        let mut adapter = DaemonProgressAdapter::new(&mut observer, start);

        let event = TransferProgressEvent {
            path: Path::new("empty.txt"),
            file_bytes: 0,
            total_file_bytes: Some(0),
            files_done: 1,
            total_files: 2,
            files_remaining: 1,
            flist_eof: true,
        };
        adapter.on_file_transferred(&event);

        assert_eq!(observer.updates.len(), 1);
        assert_eq!(observer.updates[0].0, 0);
    }
}

mod iconv_bridge {
    //! Integration tests for the `--iconv` bridge from `IconvSetting`
    //! to `ConnectionConfig.iconv`.

    use super::*;
    use crate::client::config::IconvSetting;

    #[test]
    fn unspecified_setting_leaves_connection_iconv_none() {
        let config = ClientConfig::builder()
            .iconv(IconvSetting::Unspecified)
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();
        assert!(server_config.connection.iconv.is_none());
    }

    #[test]
    fn disabled_setting_leaves_connection_iconv_none() {
        let config = ClientConfig::builder()
            .iconv(IconvSetting::Disabled)
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();
        assert!(server_config.connection.iconv.is_none());
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn explicit_setting_populates_connection_iconv_for_receiver() {
        let config = ClientConfig::builder()
            .iconv(IconvSetting::Explicit {
                local: "UTF-8".to_owned(),
                remote: Some("ISO-8859-1".to_owned()),
            })
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();
        let converter = server_config
            .connection
            .iconv
            .expect("--iconv=utf-8,latin1 must produce a converter on the receiver path");
        // upstream: rsync.c:127-139 setup_iconv() - wire is always UTF-8. When the local
        // charset matches the wire charset, this peer's converter is
        // identity (no transcoding on the local->wire direction). The
        // `remote` half of LOCAL,REMOTE is the peer's local charset and is
        // forwarded to the remote CLI separately, not consumed here.
        assert!(converter.is_identity());
        assert_eq!(converter.local_encoding_name(), "UTF-8");
        assert_eq!(converter.remote_encoding_name(), "UTF-8");
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn explicit_setting_populates_connection_iconv_for_generator() {
        let config = ClientConfig::builder()
            .iconv(IconvSetting::Explicit {
                local: "UTF-8".to_owned(),
                remote: Some("ISO-8859-1".to_owned()),
            })
            .build();
        let server_config = build_server_config_for_generator(
            &config,
            &[std::ffi::OsString::from("src")],
            Vec::new(),
        )
        .unwrap();
        assert!(server_config.connection.iconv.is_some());
    }

    #[cfg(feature = "iconv")]
    #[test]
    fn locale_default_setting_populates_connection_iconv() {
        let config = ClientConfig::builder()
            .iconv(IconvSetting::LocaleDefault)
            .build();
        let server_config = build_server_config_for_receiver(
            &config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();
        let converter = server_config
            .connection
            .iconv
            .expect("--iconv=. must produce a locale-derived converter");
        // converter_from_locale uses UTF-8 on both sides for portability,
        // making it an identity converter on most modern systems.
        assert!(converter.is_identity());
    }
}

// A non-UTF-8 local destination path (here a 0xFF byte, invalid UTF-8) must
// round-trip byte-for-byte through the daemon-transfer local_paths pipeline
// into the receiver ServerConfig args. Before local_paths carried OsString,
// the String view lossily rewrote 0xFF as U+FFFD (EF BF BD), and the daemon
// then failed link_stat on the mangled path. Upstream carries daemon operand
// paths as raw char* end-to-end (clientserver.c), so raw bytes must survive.
#[cfg(unix)]
mod raw_byte_local_paths {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    #[test]
    fn non_utf8_local_dest_round_trips_into_receiver_args() {
        let raw = b"dst/x\xff.txt".to_vec();
        let dest = OsString::from_vec(raw.clone());
        let config = ClientConfig::builder().build();
        let server_config = build_server_config_for_receiver(&config, &[dest], Vec::new()).unwrap();
        assert_eq!(
            server_config.args.len(),
            1,
            "single local dest maps to a single server arg"
        );
        assert_eq!(
            server_config.args[0].as_bytes(),
            raw.as_slice(),
            "the 0xFF byte must survive; a lossy String view would rewrite it to EF BF BD"
        );
    }

    #[test]
    fn non_utf8_local_source_round_trips_into_generator_args() {
        let raw = b"src/y\xff/".to_vec();
        let source = OsString::from_vec(raw.clone());
        let config = ClientConfig::builder().build();
        let server_config =
            build_server_config_for_generator(&config, &[source], Vec::new()).unwrap();
        assert_eq!(server_config.args[0].as_bytes(), raw.as_slice());
    }
}

/// A pulling client whose options need the whole file list up front must
/// refuse a server-set CF_INC_RECURSE instead of receiving an inc-recursive
/// stream it would mis-process (upstream compat.c:175-177, 780-785). Drives the
/// real client receiver-config builder so the option plumbing is under test,
/// not just the predicate.
mod inc_recurse_incompatible_options {
    use super::*;
    use protocol::CompatibilityFlags;
    use transfer::setup::refuse_incompatible_inc_recurse;

    const MESSAGE: &str = "Incompatible options specified for inc-recursive connection.";

    fn check(config: &ClientConfig, compat: CompatibilityFlags) -> Result<(), std::io::Error> {
        let server_config = build_server_config_for_receiver(
            config,
            &[std::ffi::OsString::from("dest")],
            Vec::new(),
        )
        .unwrap();
        refuse_incompatible_inc_recurse(server_config.allows_inc_recurse(), compat, false)
    }

    fn refusing_configs() -> [(&'static str, ClientConfig); 4] {
        let base = || ClientConfig::builder().recursive(true);
        [
            ("--delete-before", base().delete_before(true).build()),
            ("--delete-after", base().delete_after(true).build()),
            ("--delay-updates", base().delay_updates(true).build()),
            ("--prune-empty-dirs", base().prune_empty_dirs(true).build()),
        ]
    }

    #[test]
    fn whole_list_options_refuse_inc_recurse_with_rerr_syntax() {
        for (name, config) in refusing_configs() {
            let err = check(&config, CompatibilityFlags::INC_RECURSE)
                .expect_err(&format!("{name} must refuse CF_INC_RECURSE"));
            assert_eq!(err.to_string(), MESSAGE, "{name}");
            assert_eq!(transfer::error::rerr_for_io_error(&err), 1, "{name}");
        }
    }

    /// Opposed control: without CF_INC_RECURSE the same options are fine, so
    /// the refusal is keyed on the bit, not on the options alone.
    #[test]
    fn whole_list_options_accept_a_flat_list() {
        for (name, config) in refusing_configs() {
            assert!(
                check(&config, CompatibilityFlags::CHECKSUM_SEED_FIX).is_ok(),
                "{name}"
            );
        }
    }

    /// Opposed control: bare --delete resolves to delete_during from protocol
    /// 30 on (compat.c:683-688) and --delete-delay is a during-delete, so both
    /// stay compatible - refusing them would break every inc-recursive pull
    /// with --delete.
    #[test]
    fn during_deletes_accept_inc_recurse() {
        for (name, config) in [
            (
                "--delete",
                ClientConfig::builder().recursive(true).delete(true).build(),
            ),
            (
                "--delete-delay",
                ClientConfig::builder()
                    .recursive(true)
                    .delete_delay(true)
                    .build(),
            ),
            ("-r", ClientConfig::builder().recursive(true).build()),
        ] {
            assert!(
                check(&config, CompatibilityFlags::INC_RECURSE).is_ok(),
                "{name}"
            );
        }
    }
}
