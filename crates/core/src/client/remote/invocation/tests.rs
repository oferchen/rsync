//! Tests for remote invocation builder and transfer role detection.

use std::ffi::OsString;
use std::time::SystemTime;

use compress::algorithm::CompressionAlgorithm;
use transfer::setup::build_capability_string_suffix;

use super::builder::RemoteInvocationBuilder;
use super::transfer_role::{
    determine_transfer_role, determine_transfer_role_with_port, operand_is_remote,
};
use super::{RemoteOperands, RemoteRole, TransferSpec};
use crate::client::config::{ClientConfig, IconvSetting, TransferTimeout};

#[test]
fn builds_receiver_invocation_with_sender_flag() {
    // Pull: local is receiver -> remote needs --sender (upstream options.c:3343-3344).
    // upstream: options.c:3458 - capability string is embedded in the compact
    // flag string, producing one argument like `-re.iLsfxCIvu`.
    // Pulling clients advertise 'i' by default under upstream's conditions
    // (compat.c:167-185, options.c:3788).
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    assert_eq!(args[0], "rsync");
    assert_eq!(args[1], "--server");
    assert_eq!(args[2], "--sender");
    let flags = args[3].to_string_lossy();
    assert!(flags.starts_with('-'), "flags should start with -: {flags}");
    let expected_suffix = build_capability_string_suffix(true);
    assert!(
        flags.contains(&expected_suffix),
        "capability suffix '{expected_suffix}' must be embedded in flag string: {flags}"
    );
    assert_eq!(args[4], ".");
    assert_eq!(args[5], "/remote/path");
}

#[test]
fn builds_sender_invocation_no_sender_flag() {
    // Push: local is sender -> remote is receiver, no --sender flag.
    // upstream: options.c:3458 - capability string is embedded in the compact
    // flag string, producing one argument like `-re.iLsfxCIvu`.
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    assert_eq!(args[0], "rsync");
    assert_eq!(args[1], "--server");
    // No --sender flag for push - flags come next.
    let flags = args[2].to_string_lossy();
    assert!(flags.starts_with('-'), "flags should start with -: {flags}");
    let expected_suffix = build_capability_string_suffix(true);
    assert!(
        flags.contains(&expected_suffix),
        "capability suffix '{expected_suffix}' must be embedded in flag string: {flags}"
    );
    assert_eq!(args[3], ".");
    assert_eq!(args[4], "/remote/path");
}

#[test]
fn ssh_sender_includes_inc_recurse_capability_by_default() {
    // ISI.h: sender-side INC_RECURSE is default-on, matching upstream rsync
    // 3.4.x. SSH push transfers include the 'i' capability bit by default.
    // upstream: the capability string is embedded in the compact flag string.
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    // Capability string is now embedded in the compact flag string, not separate.
    let flag_str = args[2].to_string_lossy();
    assert!(
        flag_str.contains("e."),
        "flag string must contain embedded capability: {flag_str}"
    );
    // Extract the capability portion after "e."
    let caps_portion = flag_str.split("e.").nth(1).expect("e. separator");
    assert!(
        caps_portion.contains('i'),
        "default sender capability string must include 'i': {flag_str}"
    );
}

#[test]
fn ssh_sender_omits_inc_recurse_when_no_inc_recursive_set() {
    // `--no-inc-recursive` clears `allow_inc_recurse`; the capability bit
    // is suppressed in both transfer directions. Tracker #1862.
    // upstream: capability string is embedded in the compact flag string.
    let config = ClientConfig::builder().inc_recursive_send(false).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    let flag_str = args[2].to_string_lossy();
    assert!(
        flag_str.contains("e."),
        "flag string must contain embedded capability: {flag_str}"
    );
    let caps_portion = flag_str.split("e.").nth(1).expect("e. separator");
    assert!(
        !caps_portion.contains('i'),
        "--no-inc-recursive must suppress 'i' on sender capability: {flag_str}"
    );
}

#[test]
fn ssh_sender_omits_inc_recurse_without_recursion_or_under_qsort() {
    // upstream: compat.c:177 set_allow_inc_recurse() runs `if (!recurse ||
    // use_qsort) allow_inc_recurse = 0;` from server_options() right before
    // maybe_add_e_option(), so a non-recursive push never advertises 'i' even
    // though `allow_inc_recurse` initializes to 1 (options.c:129).
    //
    // Ground truth from rsync 3.4.4 (protocol 32), server argv captured with a
    // stub `-e` shell:
    //   rsync src/a.txt host:dst/     -> --server -e.LsfxCIvu
    //   rsync -d src/ host:dst/       -> --server -de.LsfxCIvu
    //   rsync -r --qsort src/ host:dst/ -> --server -re.LsfxCIvu --use-qsort
    //   rsync -r src/ host:dst/       -> --server -re.iLsfxCIvu
    for (label, config) in [
        (
            "non-recursive",
            ClientConfig::builder().recursive(false).build(),
        ),
        (
            "--dirs without -r",
            ClientConfig::builder().recursive(false).dirs(true).build(),
        ),
        ("--qsort", ClientConfig::builder().qsort(true).build()),
    ] {
        let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
        let args = builder.build(std::ffi::OsStr::new("/remote/path"));
        let flag_str = args[2].to_string_lossy();
        let caps_portion = flag_str.split("e.").nth(1).expect("e. separator");
        assert!(
            !caps_portion.contains('i'),
            "{label} sender must omit 'i': {flag_str}"
        );
    }
}

#[test]
fn ssh_receiver_advertises_inc_recurse_capability_by_default() {
    // Pulling clients advertise 'i' by default whenever allow_inc_recurse
    // permits it (upstream compat.c:167-185, options.c:3788).
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    // Pull: args[3] is the flag string (after --server, --sender)
    let flag_str = args[3].to_string_lossy();
    assert!(
        flag_str.contains("e."),
        "flag string must contain embedded capability: {flag_str}"
    );
    let caps_portion = flag_str.split("e.").nth(1).expect("e. separator");
    assert!(
        caps_portion.contains('i'),
        "receiver capability string must include 'i' by default: {flag_str}"
    );
}

#[test]
fn ssh_receiver_omits_inc_recurse_when_no_inc_recursive_set() {
    // `--no-inc-recursive` applies to both directions, matching upstream's
    // single `allow_inc_recurse` global.
    // upstream: capability string is embedded in the compact flag string.
    let config = ClientConfig::builder().inc_recursive_send(false).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    // Pull: args[3] is the flag string (after --server, --sender)
    let flag_str = args[3].to_string_lossy();
    assert!(
        flag_str.contains("e."),
        "flag string must contain embedded capability: {flag_str}"
    );
    let caps_portion = flag_str.split("e.").nth(1).expect("e. separator");
    assert!(
        !caps_portion.contains('i'),
        "--no-inc-recursive must suppress 'i' on receiver capability: {flag_str}"
    );
}

#[test]
fn includes_recursive_flag_when_enabled() {
    let config = ClientConfig::builder().recursive(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    // Push layout: rsync --server -flags . /path
    let flags = args[2].to_string_lossy();
    assert!(flags.contains('r'), "expected 'r' in flags: {flags}");
}

#[test]
fn includes_multiple_preservation_flags() {
    let config = ClientConfig::builder()
        .times(true)
        .permissions(true)
        .owner(true)
        .group(true)
        .build();

    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('t'), "expected 't' in flags: {flags}");
    assert!(flags.contains('p'), "expected 'p' in flags: {flags}");
    assert!(flags.contains('o'), "expected 'o' in flags: {flags}");
    assert!(flags.contains('g'), "expected 'g' in flags: {flags}");
}

#[test]
fn includes_compress_flag() {
    let config = ClientConfig::builder().compress(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('z'), "expected 'z' in flags: {flags}");
}

// upstream: options.c:3452-3453 - the compact 'z' is packed only for
// do_compression == CPRES_ZLIB. An explicit non-zlib --compress-choice is
// forwarded as a long-form arg and must NOT also pack 'z'.
#[cfg(feature = "zstd")]
#[test]
fn omits_compress_flag_for_zstd() {
    let config = ClientConfig::builder()
        .compress(true)
        .compression_algorithm(compress::algorithm::CompressionAlgorithm::Zstd)
        .build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    let flags = args[2].to_string_lossy();
    assert!(!flags.contains('z'), "must not pack 'z' for zstd: {flags}");
}

#[test]
fn omits_compress_flag_for_zlibx() {
    // zlibx folds onto CompressionAlgorithm::Zlib, but the raw choice name
    // keeps it distinct; upstream sends it via --new-compress, never 'z'.
    let config = ClientConfig::builder()
        .compress(true)
        .compression_algorithm(compress::algorithm::CompressionAlgorithm::Zlib)
        .compress_choice_name(Some("zlibx".to_owned()))
        .build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    let flags = args[2].to_string_lossy();
    assert!(!flags.contains('z'), "must not pack 'z' for zlibx: {flags}");
}

#[test]
fn includes_log_format_for_itemize() {
    // upstream: options.c:2967-2980,3500-3510 - `-i` alone installs the default
    // "%i %n%L" format, so `stdout_format_has_i` is set and the server arg is
    // --log-format=%i. The CLI models this by setting `out_format_forwards_i`.
    let config = ClientConfig::builder()
        .itemize_changes(true)
        .out_format_forwards_i(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let args_str: Vec<_> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        args_str.contains(&"--log-format=%i".to_string()),
        "expected --log-format=%i in args: {args_str:?}"
    );
    // Itemize must NOT appear as a transfer-flag character in the compact
    // flag string. The `i` in the capability suffix (`e.iLsfxCIvu`) is the
    // INC_RECURSE bit, not the itemize flag - so we check only the transfer
    // portion (before `e.`).
    let flags = args[2].to_string_lossy();
    let transfer_portion = transfer_flags_portion(&flags);
    assert!(
        !transfer_portion.contains('i'),
        "itemize should not be a compact transfer flag: {flags}"
    );
}

#[test]
fn includes_ii_log_format_for_itemize_unchanged() {
    // upstream: options.c:3502-3503 server_options - `-ii` forwards
    // `--log-format=%i%I` so the remote generator also itemizes unchanged rows.
    let config = ClientConfig::builder()
        .itemize_changes(true)
        .itemize_unchanged(true)
        .out_format_forwards_i(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let args_str: Vec<_> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        args_str.contains(&"--log-format=%i%I".to_string()),
        "expected --log-format=%i%I in args: {args_str:?}"
    );
    assert!(
        !args_str.contains(&"--log-format=%i".to_string()),
        "the -i form must not also appear: {args_str:?}"
    );
}

#[test]
fn omits_log_format_when_itemize_disabled() {
    let config = ClientConfig::builder().itemize_changes(false).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let args_str: Vec<_> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        !args_str.contains(&"--log-format=%i".to_string()),
        "unexpected --log-format=%i in args: {args_str:?}"
    );
}

#[test]
fn detects_push_when_destination_remote() {
    let sources = vec![OsString::from("local.txt")];
    let destination = OsString::from("user@host:/remote.txt");

    let result = determine_transfer_role(&sources, &destination).unwrap();

    assert_eq!(result.role(), RemoteRole::Sender);
    match result {
        TransferSpec::Push {
            local_sources,
            remote_dest,
        } => {
            assert_eq!(local_sources, vec!["local.txt"]);
            assert_eq!(remote_dest, "user@host:/remote.txt");
        }
        TransferSpec::Pull { .. } => panic!("Expected Push transfer"),
    }
}

#[test]
fn detects_pull_when_source_remote() {
    let sources = vec![OsString::from("user@host:/remote.txt")];
    let destination = OsString::from("local.txt");

    let result = determine_transfer_role(&sources, &destination).unwrap();

    assert_eq!(result.role(), RemoteRole::Receiver);
    match result {
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            assert_eq!(local_dest, "local.txt");
            assert_eq!(
                remote_sources,
                RemoteOperands::Single(OsString::from("user@host:/remote.txt"))
            );
        }
        TransferSpec::Push { .. } => panic!("Expected Pull transfer"),
    }
}

#[test]
fn detects_push_with_multiple_sources() {
    let sources = vec![OsString::from("file1.txt"), OsString::from("file2.txt")];
    let destination = OsString::from("host:/dest/");

    let result = determine_transfer_role(&sources, &destination).unwrap();

    assert_eq!(result.role(), RemoteRole::Sender);
    match result {
        TransferSpec::Push {
            local_sources,
            remote_dest,
        } => {
            assert_eq!(local_sources, vec!["file1.txt", "file2.txt"]);
            assert_eq!(remote_dest, "host:/dest/");
        }
        TransferSpec::Pull { .. } => panic!("Expected Push transfer"),
    }
}

#[test]
fn rejects_remote_source_with_remote_destination() {
    // upstream: main.c:1618-1621 - two remote operands are a syntax error,
    // refused before any connection is opened.
    let sources = vec![OsString::from("host1:/file")];
    let destination = OsString::from("host2:/file");

    let err = determine_transfer_role(&sources, &destination).unwrap_err();
    assert_eq!(err.exit_code(), 1);
    assert!(
        err.to_string()
            .contains("The source and destination cannot both be remote."),
        "unexpected message: {err}"
    );
}

#[test]
fn rejects_neither_remote() {
    let sources = vec![OsString::from("local1.txt")];
    let destination = OsString::from("local2.txt");

    let result = determine_transfer_role(&sources, &destination);
    assert!(result.is_err());
}

#[test]
fn rejects_mixed_remote_and_local_sources() {
    let sources = vec![
        OsString::from("local.txt"),
        OsString::from("host:/remote.txt"),
    ];
    let destination = OsString::from("dest/");

    let result = determine_transfer_role(&sources, &destination);
    assert!(result.is_err());
}

#[test]
fn accepts_multiple_remote_sources_same_host() {
    let sources = vec![OsString::from("host:/file1"), OsString::from("host:/file2")];
    let destination = OsString::from("dest/");

    let result = determine_transfer_role(&sources, &destination).unwrap();
    assert_eq!(result.role(), RemoteRole::Receiver);
    match result {
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            assert_eq!(local_dest, "dest/");
            assert_eq!(
                remote_sources,
                RemoteOperands::Multiple(vec![
                    OsString::from("host:/file1"),
                    OsString::from("host:/file2")
                ])
            );
        }
        TransferSpec::Push { .. } => panic!("Expected Pull transfer"),
    }
}

#[test]
fn rejects_multiple_remote_sources_different_hosts() {
    let sources = vec![
        OsString::from("host1:/file1"),
        OsString::from("host2:/file2"),
    ];
    let destination = OsString::from("dest/");

    let result = determine_transfer_role(&sources, &destination);
    assert!(result.is_err());
}

#[test]
fn includes_ignore_errors_flag_when_set() {
    let config = ClientConfig::builder().ignore_errors(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--ignore-errors"),
        "expected --ignore-errors in args: {args:?}"
    );
}

#[test]
fn omits_ignore_errors_flag_when_not_set() {
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args.iter().any(|a| a == "--ignore-errors"),
        "unexpected --ignore-errors in args: {args:?}"
    );
}

// WHY: upstream options.c:3679-3680 (`if (do_fsync)`) emits --fsync inside the
// am_sender block, so it rides only on a PUSH (RemoteRole::Sender) where the remote
// receiver fsyncs the files it writes. On a PULL the remote sender writes no
// destination files, so forwarding --fsync would be meaningless (and upstream
// never does), while the local receiver still fsyncs its own writes.
#[test]
fn fsync_forwarded_on_push_only() {
    let config = ClientConfig::builder().fsync(true).build();

    let push = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        push.iter().any(|a| a == "--fsync"),
        "push must forward --fsync: {push:?}"
    );

    let pull = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !pull.iter().any(|a| a == "--fsync"),
        "pull must not forward --fsync to the remote sender: {pull:?}"
    );
}

#[test]
fn omits_fsync_flag_when_not_set() {
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args.iter().any(|a| a == "--fsync"),
        "unexpected --fsync in args: {args:?}"
    );
}

/// Allowlist of long-form argument prefixes that upstream rsync 3.x recognises
/// in `--server` mode.  Any long flag emitted by `RemoteInvocationBuilder`
/// whose prefix is NOT on this list would break interop with stock rsync.
/// Arguments with `=value` suffixes are matched by prefix (e.g. `--timeout=30`
/// matches the `--timeout` prefix).
const UPSTREAM_SERVER_LONG_ARGS: &[&str] = &[
    "--server",
    "--sender",
    "--ignore-errors",
    "--fsync",
    "--delete-before",
    "--delete-during",
    "--delete-after",
    "--delete-delay",
    "--delete-excluded",
    "--force",
    "--max-delete",
    "--max-size",
    "--min-size",
    "--modify-window",
    "--compress-level",
    "--compress-choice",
    "--checksum-choice",
    "--block-size",
    "--timeout",
    "--bwlimit",
    "--partial-dir",
    "--temp-dir",
    "--inplace",
    "--append",
    "--append-verify",
    "--copy-unsafe-links",
    "--safe-links",
    "--munge-links",
    "--numeric-ids",
    "--checksum-seed",
    "--partial",
    "--specials",
    "--no-specials",
    "--size-only",
    "--ignore-existing",
    "--existing",
    "--ignore-missing-args",
    "--delete-missing-args",
    "--remove-source-files",
    "--no-implied-dirs",
    "--list-only",
    "--msgs2stderr",
    "--no-msgs2stderr",
    "--fake-super",
    "--omit-dir-times",
    "--omit-link-times",
    "--delay-updates",
    "--backup",
    "--backup-dir",
    "--suffix",
    "--compare-dest",
    "--copy-dest",
    "--link-dest",
    "--copy-devices",
    "--write-devices",
    "--open-noatime",
    "--preallocate",
];

/// Returns whether a long-form argument matches one of the upstream allowlist
/// entries, accounting for `=value` suffixes.
fn is_upstream_compatible_long_arg(arg: &str) -> bool {
    UPSTREAM_SERVER_LONG_ARGS
        .iter()
        .any(|&allowed| arg == allowed || arg.starts_with(&format!("{allowed}=")))
}

/// Validate that every argument sent to the remote server is compatible
/// with upstream rsync's `--server` mode.  This catches regressions where
/// an oc-rsync-only flag accidentally leaks into the remote invocation.
#[test]
fn remote_invocation_only_sends_upstream_compatible_args() {
    // Build a config with every oc-rsync extension enabled so we can
    // verify none of them leak into the remote argument vector.
    let config = ClientConfig::builder()
        .fsync(true)
        .ignore_errors(true)
        .recursive(true)
        .links(true)
        .owner(true)
        .group(true)
        .times(true)
        .permissions(true)
        .compress(true)
        .checksum(true)
        .sparse(true)
        .build();

    for role in [RemoteRole::Sender, RemoteRole::Receiver] {
        let builder = RemoteInvocationBuilder::new(&config, role);
        let args = builder.build(std::ffi::OsStr::new("/path"));

        for arg in &args {
            let s = arg.to_string_lossy();

            // Skip the program name, the "." placeholder, and remote paths
            if s == "rsync" || s == "." || !s.starts_with('-') {
                continue;
            }

            // Compact flag strings (single dash, not "--") are upstream-compatible
            // by construction - they use the same single-char flags as upstream.
            if s.starts_with('-') && !s.starts_with("--") {
                continue;
            }

            // Long-form args must be on the upstream allowlist
            assert!(
                is_upstream_compatible_long_arg(&s),
                "remote invocation contains non-upstream long arg {s:?} \
                 (role={role:?}, full args={args:?}). \
                 If this is intentional, add it to UPSTREAM_SERVER_LONG_ARGS \
                 after verifying upstream rsync accepts it."
            );
        }
    }
}

#[test]
fn includes_delete_before_long_arg() {
    let config = ClientConfig::builder().delete_before(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--delete-before"),
        "expected --delete-before in args: {args:?}"
    );
}

#[test]
fn includes_delete_after_long_arg() {
    let config = ClientConfig::builder().delete_after(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--delete-after"),
        "expected --delete-after in args: {args:?}"
    );
}

#[test]
fn includes_delete_excluded_long_arg() {
    let config = ClientConfig::builder().delete_excluded(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--delete-excluded"),
        "expected --delete-excluded in args: {args:?}"
    );
}

/// Builds a `ClientConfig` carrying the requested batch mode.
fn config_with_batch_mode(mode: engine::batch::BatchMode) -> ClientConfig {
    ClientConfig::builder()
        .batch_config(Some(engine::batch::BatchConfig::new(
            mode,
            "/tmp/batch".to_owned(),
            32,
        )))
        .build()
}

/// upstream: `options.c:3586-3587` - the sender half of server_options() emits
/// `args[ac++] = "--only-write-batch=X"`. It is the only signal that
/// puts the remote receiver into `dry_run` (`main.c:2163`), which is what stops
/// it from updating the destination and from waiting on a token stream the
/// sender is diverting into its batch file (`sender.c:557`). Without this
/// argument a `--only-write-batch` push writes the remote destination.
#[test]
fn only_write_batch_sender_emits_placeholder_arg() {
    let config = config_with_batch_mode(engine::batch::BatchMode::OnlyWrite);
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--only-write-batch=X"),
        "expected the --only-write-batch=X placeholder in args: {args:?}"
    );
}

/// upstream: `options.c:3586-3587` - `args[ac++] = "--only-write-batch=X"` sits
/// inside the am_sender block, so a PULL never forwards it. Leaking it would
/// put the remote SENDER into dry-run
/// and it would stop sending file data entirely.
#[test]
fn only_write_batch_is_not_forwarded_on_a_pull() {
    let config = config_with_batch_mode(engine::batch::BatchMode::OnlyWrite);
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args.iter().any(|a| a == "--only-write-batch=X"),
        "--only-write-batch=X must stay inside the am_sender block: {args:?}"
    );
}

/// upstream gates the placeholder on `write_batch < 0`, so plain
/// `--write-batch` (`write_batch > 0`) forwards nothing: that mode performs a
/// real transfer AND records it, and the remote receiver must stay live.
#[test]
fn plain_write_batch_sender_emits_no_placeholder_arg() {
    let config = config_with_batch_mode(engine::batch::BatchMode::Write);
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("--only-write-batch")),
        "--write-batch must not put the remote receiver into dry-run: {args:?}"
    );
}

#[test]
fn includes_timeout_long_arg() {
    use std::num::NonZeroU64;
    let config = ClientConfig::builder()
        .timeout(TransferTimeout::Seconds(NonZeroU64::new(30).unwrap()))
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--timeout=30"),
        "expected --timeout=30 in args: {args:?}"
    );
}

#[test]
fn includes_bwlimit_long_arg() {
    use crate::client::config::BandwidthLimit;
    use std::num::NonZeroU64;
    let config = ClientConfig::builder()
        .bandwidth_limit(Some(BandwidthLimit::from_bytes_per_second(
            NonZeroU64::new(1024).unwrap(),
        )))
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter()
            .any(|a| a.to_string_lossy().starts_with("--bwlimit=")),
        "expected --bwlimit=... in args: {args:?}"
    );
}

#[test]
fn includes_inplace_long_arg() {
    let config = ClientConfig::builder().inplace(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--inplace"),
        "expected --inplace in args: {args:?}"
    );
}

#[test]
fn no_w_emitted_for_inplace_sparse_push() {
    // upstream: options.c:server_options - `else if (inplace) { --inplace; if
    // (sparse_files && !whole_file && am_sender) --no-W }`. On a PUSH the
    // remote receiver is an older-rsync workaround target: --inplace --sparse
    // must be paired with --no-W so the remote does a delta (not whole-file)
    // transfer. WHY: without --no-W an older remote silently switches to
    // whole-file mode for --inplace --sparse, defeating the delta the client
    // asked for.
    let config = ClientConfig::builder().inplace(true).sparse(true).build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--inplace"),
        "expected --inplace in args: {args:?}"
    );
    assert!(
        args.iter().any(|a| a == "--no-W"),
        "expected --no-W for inplace+sparse push: {args:?}"
    );
}

#[test]
fn no_w_suppressed_on_pull_and_without_sparse_or_whole_file() {
    // upstream: options.c:server_options - the --no-W guard is
    // `sparse_files && !whole_file && am_sender`. Each missing conjunct
    // suppresses it: a PULL (remote is the sender, !am_sender), no --sparse,
    // and an explicit --whole-file (`whole_file == 1`) each drop the flag.
    // WHY: --no-W only patches a receiver-side whole-file bug, so it is
    // meaningless on a pull, without sparse, or when whole-file is intended.

    // PULL with inplace+sparse: remote is the sender, no --no-W.
    let pull = ClientConfig::builder().inplace(true).sparse(true).build();
    let pull_args = RemoteInvocationBuilder::new(&pull, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !pull_args.iter().any(|a| a == "--no-W"),
        "--no-W must not be sent on a pull: {pull_args:?}"
    );

    // PUSH with inplace but no sparse: no --no-W.
    let no_sparse = ClientConfig::builder().inplace(true).build();
    let no_sparse_args = RemoteInvocationBuilder::new(&no_sparse, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !no_sparse_args.iter().any(|a| a == "--no-W"),
        "--no-W must not be sent without --sparse: {no_sparse_args:?}"
    );

    // PUSH with inplace+sparse but explicit --whole-file: no --no-W.
    let whole = ClientConfig::builder()
        .inplace(true)
        .sparse(true)
        .whole_file_option(Some(true))
        .build();
    let whole_args = RemoteInvocationBuilder::new(&whole, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !whole_args.iter().any(|a| a == "--no-W"),
        "--no-W must not be sent when whole-file is explicitly requested: {whole_args:?}"
    );
}

#[test]
fn ignore_missing_args_is_pull_only_delete_missing_is_both() {
    // upstream: options.c:3602-3607 - "--delete-missing-args needs the
    // cooperation of both sides, but the sender can handle
    // --ignore-missing-args by itself." WHY: forwarding --ignore-missing-args
    // on a PUSH would steer the remote receiver for a decision the local
    // sender already makes, so it is emitted only on a PULL (!am_sender);
    // --delete-missing-args always goes both directions.
    let ignore = ClientConfig::builder().ignore_missing_args(true).build();
    let pull = RemoteInvocationBuilder::new(&ignore, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        pull.iter().any(|a| a == "--ignore-missing-args"),
        "--ignore-missing-args must be forwarded on a pull: {pull:?}"
    );
    let push = RemoteInvocationBuilder::new(&ignore, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !push.iter().any(|a| a == "--ignore-missing-args"),
        "--ignore-missing-args must NOT be forwarded on a push: {push:?}"
    );

    let delete = ClientConfig::builder().delete_missing_args(true).build();
    let del_pull = RemoteInvocationBuilder::new(&delete, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    let del_push = RemoteInvocationBuilder::new(&delete, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        del_pull.iter().any(|a| a == "--delete-missing-args"),
        "--delete-missing-args must be forwarded on a pull: {del_pull:?}"
    );
    assert!(
        del_push.iter().any(|a| a == "--delete-missing-args"),
        "--delete-missing-args must be forwarded on a push: {del_push:?}"
    );
}

#[test]
fn includes_partial_dir_long_arg() {
    let config = ClientConfig::builder()
        .partial_directory(Some(".rsync-partial"))
        .build();
    let args = build_sender_args(&config);

    assert!(
        has_split_arg(&args, "--partial-dir", ".rsync-partial"),
        "expected --partial-dir .rsync-partial in args: {args:?}"
    );
}

#[test]
fn includes_checksum_choice_long_arg() {
    use crate::client::config::StrongChecksumChoice;
    let choice = StrongChecksumChoice::parse("md5").unwrap();
    let config = ClientConfig::builder().checksum_choice(choice).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter()
            .any(|a| a.to_string_lossy().starts_with("--checksum-choice=")),
        "expected --checksum-choice=... in args: {args:?}"
    );
}

#[test]
fn includes_copy_links_flag() {
    // upstream: options.c:3385-3387 - copy_links ('L') is a receiver-branch
    // compact letter: it is forwarded to the remote only when the remote is the
    // sender (a pull), so the builder must run in the Receiver role to emit it.
    let config = ClientConfig::builder().copy_links(true).build();
    let flags = receiver_flag_string(&config);
    assert!(flags.contains('L'), "expected 'L' in flags: {flags}");
}

#[test]
fn includes_keep_dirlinks_flag() {
    let config = ClientConfig::builder().keep_dirlinks(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('K'), "expected 'K' in flags: {flags}");
}

#[test]
fn includes_executability_flag() {
    let config = ClientConfig::builder().executability(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('E'), "expected 'E' in flags: {flags}");
}

/// upstream: options.c:3422-3423 - 'E' is only sent when preserve_perms is false.
#[test]
fn executability_suppressed_when_permissions_set() {
    let config = ClientConfig::builder()
        .permissions(true)
        .executability(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('p'), "expected 'p' in flags: {flags}");
    assert!(
        !flags.contains('E'),
        "'E' must not appear when 'p' is set: {flags}"
    );
}

#[test]
fn includes_fuzzy_flag() {
    let config = ClientConfig::builder().fuzzy(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('y'), "expected 'y' in flags: {flags}");
}

#[test]
fn includes_double_fuzzy_flag() {
    let config = ClientConfig::builder().fuzzy_level(2).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains("yy"), "expected 'yy' in flags: {flags}");
}

#[test]
fn includes_prune_empty_dirs_flag() {
    let config = ClientConfig::builder().prune_empty_dirs(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('m'), "expected 'm' in flags: {flags}");
}

#[test]
fn includes_verbosity_flags() {
    let config = ClientConfig::builder().verbosity(3).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    // Count 'v' only in the transfer-flag portion, excluding the embedded
    // capability suffix (which contains its own 'v' in e.g. `e.iLsfxCIvu`).
    let flags = args[2].to_string_lossy();
    let transfer_portion = transfer_flags_portion(&flags);
    let v_count = transfer_portion.chars().filter(|c| *c == 'v').count();
    assert_eq!(v_count, 3, "expected 3 'v' chars in flags: {flags}");
}

/// upstream: options.c:3355 - `for (i = 0; i < verbose && i < 9; i++)
/// argstr[x++] = 'v';`. The server's compact flag string carries at most nine
/// 'v's however many the user typed, so a remote shell invocation built from
/// `-v` x 12 must match upstream's argv byte for byte.
#[test]
fn verbosity_letters_are_capped_at_nine() {
    for (verbosity, expected) in [(9u8, 9usize), (10, 9), (255, 9)] {
        let config = ClientConfig::builder().verbosity(verbosity).build();
        let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
        let args = builder.build(std::ffi::OsStr::new("/path"));
        let flags = args[2].to_string_lossy();
        let v_count = transfer_flags_portion(&flags)
            .chars()
            .filter(|c| *c == 'v')
            .count();
        assert_eq!(v_count, expected, "verbosity {verbosity}: {flags}");
    }
}

#[test]
fn includes_backup_related_args() {
    let config = ClientConfig::builder()
        .backup(true)
        .backup_directory(Some("/backup"))
        .backup_suffix(Some(".bak"))
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));
    let string_args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    // upstream: options.c:3360-3361 - `make_backups` rides in the compact
    // flag string as `b`, NOT as a standalone `--backup` long arg.
    let flag_string = find_flag_string(&string_args);
    assert!(
        transfer_flags_portion(flag_string).contains('b'),
        "expected 'b' in transfer flags portion: {flag_string}"
    );
    assert!(
        !args.iter().any(|a| a == "--backup"),
        "must not emit --backup as a long arg (upstream emits 'b' in flag \
         string instead, options.c:3177-3178): {args:?}"
    );
    assert!(
        has_split_arg(&string_args, "--backup-dir", "/backup"),
        "expected --backup-dir /backup in args: {args:?}"
    );
    assert!(
        args.iter().any(|a| a.to_string_lossy() == "--suffix=.bak"),
        "expected --suffix=.bak in args: {args:?}"
    );
}

/// upstream: options.c:3542-3543 - `--suffix` is sent only when it differs
/// from the default (`""` with a backup dir, `~` without), so the server
/// derives the same suffix from its own default.
#[test]
fn default_backup_suffix_is_not_forwarded() {
    let tilde = ClientConfig::builder()
        .backup(true)
        .backup_suffix(Some("~"))
        .build();
    assert!(!names_option(&build_sender_args(&tilde), "--suffix"));
    let empty_with_dir = ClientConfig::builder()
        .backup(true)
        .backup_directory(Some("/backup"))
        .backup_suffix(Some(""))
        .build();
    assert!(!names_option(
        &build_sender_args(&empty_with_dir),
        "--suffix"
    ));
    let tilde_with_dir = ClientConfig::builder()
        .backup(true)
        .backup_directory(Some("/backup"))
        .backup_suffix(Some("~"))
        .build();
    assert!(
        build_sender_args(&tilde_with_dir)
            .iter()
            .any(|a| a == "--suffix=~")
    );
}

#[test]
fn includes_link_dest_via_reference_directories() {
    let config = ClientConfig::builder().link_destination("/prev").build();
    let args = build_sender_args(&config);

    assert!(
        has_split_arg(&args, "--link-dest", "/prev"),
        "expected --link-dest /prev in args: {args:?}"
    );
}

// upstream: options.c:3682-3691 - basis-dir args (--link-dest/--copy-dest/
// --compare-dest) live inside the `if (am_sender)` block, so they are forwarded
// only on a PUSH. On a PULL (RemoteRole::Receiver) the local receiver applies
// them locally and must NOT forward them, or the remote sender would link_stat()
// the flag as a source path. oc previously forwarded them unconditionally.
#[test]
fn reference_directories_not_forwarded_on_pull() {
    let config = ClientConfig::builder()
        .link_destination("/prev")
        .copy_destination("/cpd")
        .compare_destination("/cmp")
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args.iter().any(|a| {
            let s = a.to_string_lossy();
            s.starts_with("--link-dest")
                || s.starts_with("--copy-dest")
                || s.starts_with("--compare-dest")
        }),
        "pull must not forward basis-dir args: {args:?}"
    );
}

// upstream: options.c:3656-3657 - only `--super` (am_root > 1) is forwarded,
// solely on a push. `--fake-super` (am_root == -1) is receiver-local and is
// never forwarded in either direction. Covered by
// `fake_super_not_forwarded_on_pull` / `fake_super_not_forwarded_on_push`.

#[test]
fn forwards_write_devices_to_remote_receiver_only() {
    // upstream: options.c:3728-3729 - `if (write_devices && am_sender) args[ac++] =
    // "--write-devices"`. am_sender is a PUSH, so the flag reaches the remote
    // receiver (RemoteRole::Sender) but never a remote sender (a PULL).
    let config = ClientConfig::builder().write_devices(true).build();

    let push = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        push.iter().any(|a| a == "--write-devices"),
        "expected --write-devices forwarded on a push: {push:?}"
    );

    let pull = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !pull.iter().any(|a| a == "--write-devices"),
        "did not expect --write-devices forwarded on a pull: {pull:?}"
    );
}

#[test]
fn forwards_copy_devices_to_remote_sender_only() {
    // upstream: options.c:3736-3737 - `if (copy_devices && !am_sender) args[ac++] =
    // "--copy-devices"`. !am_sender is a PULL, so the flag reaches the remote
    // sender (RemoteRole::Receiver) but never a remote receiver (a PUSH).
    let config = ClientConfig::builder().copy_devices(true).build();

    let pull = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        pull.iter().any(|a| a == "--copy-devices"),
        "expected --copy-devices forwarded on a pull: {pull:?}"
    );

    let push = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !push.iter().any(|a| a == "--copy-devices"),
        "did not expect --copy-devices forwarded on a push: {push:?}"
    );
}

#[test]
fn includes_delay_updates_long_arg() {
    let config = ClientConfig::builder().delay_updates(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--delay-updates"),
        "expected --delay-updates in args: {args:?}"
    );
}

#[test]
fn partial_dir_not_forwarded_on_pull_receiver() {
    // upstream: options.c:3622 - `if (partial_dir && am_sender)`. On a pull the
    // client is the receiver, so --partial-dir stays local and must NOT be
    // forwarded to the remote sender (upstream turns it into an implied exclude
    // of that dir on the sender, so forwarding it would change file selection).
    let config = ClientConfig::builder()
        .partial_directory(Some(".rsync-partial"))
        .build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("--partial-dir")),
        "--partial-dir must not be forwarded on a pull (receiver): {args:?}"
    );
}

#[test]
fn delay_updates_not_forwarded_on_pull_receiver() {
    // upstream: options.c:3627-3628 - --delay-updates is emitted only inside the
    // `partial_dir && am_sender` block. On a pull the receiver applies it
    // locally and must not forward it to the remote sender.
    let config = ClientConfig::builder().delay_updates(true).build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !args.iter().any(|a| a == "--delay-updates"),
        "--delay-updates must not be forwarded on a pull (receiver): {args:?}"
    );
}

#[test]
fn inplace_suppressed_when_append_mode() {
    // upstream: options.c:3700-3709 - `if (append_mode) {...} else if (inplace)`.
    // append_mode takes precedence, so --inplace must not accompany --append.
    let config = ClientConfig::builder().inplace(true).append(true).build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        !args.iter().any(|a| a == "--inplace"),
        "--inplace must be suppressed when --append is set: {args:?}"
    );
    assert!(
        args.iter().any(|a| a == "--append"),
        "--append must still be emitted: {args:?}"
    );
}

#[test]
fn includes_remove_source_files_long_arg() {
    let config = ClientConfig::builder().remove_source_files(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--remove-source-files"),
        "expected --remove-source-files in args: {args:?}"
    );
}

#[test]
fn forwards_deprecated_remove_sent_files_spelling() {
    // upstream: options.c:3731-3734 - the deprecated `--remove-sent-files`
    // spelling is forwarded verbatim; the canonical form must not also appear.
    let config = ClientConfig::builder()
        .remove_source_files(true)
        .remove_sent_files(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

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
fn forwards_log_format_o_when_out_format_has_operation() {
    // upstream: options.c:3506-3507 - an out-format with `%o` (and no `%i`)
    // forwards `--log-format=%o` so the remote emits operation output.
    let config = ClientConfig::builder()
        .out_format_has_operation(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args: Vec<_> = builder
        .build(std::ffi::OsStr::new("/path"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        args.contains(&"--log-format=%o".to_string()),
        "expected --log-format=%o in args: {args:?}"
    );
}

#[test]
fn omits_log_format_o_on_pull() {
    // upstream: options.c:3500 - the whole chain is gated on `am_sender`; a pull
    // (RemoteRole::Receiver) never forwards a --log-format arg.
    let config = ClientConfig::builder()
        .out_format_has_operation(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args: Vec<_> = builder
        .build(std::ffi::OsStr::new("/path"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        !args.iter().any(|a| a.starts_with("--log-format")),
        "pull must not forward --log-format: {args:?}"
    );
}

#[test]
fn forwards_log_format_placeholder_when_not_verbose() {
    // upstream: options.c:3508-3509 - an out-format with neither `%i` nor `%o`
    // forwards the placeholder `--log-format=X` for a non-verbose client.
    let config = ClientConfig::builder().out_format_placeholder(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args: Vec<_> = builder
        .build(std::ffi::OsStr::new("/path"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        args.contains(&"--log-format=X".to_string()),
        "expected --log-format=X in args: {args:?}"
    );
}

#[test]
fn omits_log_format_placeholder_when_verbose() {
    // upstream: options.c:3508-3509 - the `X` placeholder is only forwarded when the
    // client is not verbose (`else if (!verbose)`).
    let config = ClientConfig::builder()
        .out_format_placeholder(true)
        .verbosity(1)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args: Vec<_> = builder
        .build(std::ffi::OsStr::new("/path"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        !args.contains(&"--log-format=X".to_string()),
        "verbose client must not forward --log-format=X: {args:?}"
    );
}

#[test]
fn out_format_without_i_forwards_o_not_i_even_with_dash_i() {
    // upstream: options.c:2967-2980 - `stdout_format_has_i` is derived from the
    // resolved out-format string, not the `-i` flag. `--out-format="%o" -i`
    // leaves the explicit "%o" format in place (no `%i`), so has_i stays 0 and
    // the server arg must be `--log-format=%o`, NOT `%i`. The CLI models this by
    // NOT setting `out_format_forwards_i` when the explicit format lacks `%i`.
    let config = ClientConfig::builder()
        .itemize_changes(true)
        .out_format_forwards_i(false)
        .out_format_has_operation(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args: Vec<_> = builder
        .build(std::ffi::OsStr::new("/path"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        args.contains(&"--log-format=%o".to_string()),
        "explicit %o out-format must forward --log-format=%o: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("--log-format=%i")),
        "must not forward --log-format=%i when the format lacks %i: {args:?}"
    );
}

#[test]
fn explicit_out_format_with_i_forwards_log_format_i() {
    // upstream: options.c:2970-2971 - an explicit `--out-format="%i"` sets
    // `stdout_format_has_i` even without `-i`, so the server arg is
    // --log-format=%i. The CLI models this by setting `out_format_forwards_i`.
    let config = ClientConfig::builder().out_format_forwards_i(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args: Vec<_> = builder
        .build(std::ffi::OsStr::new("/path"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        args.contains(&"--log-format=%i".to_string()),
        "explicit %i out-format must forward --log-format=%i: {args:?}"
    );
}

#[test]
fn includes_size_only_long_arg() {
    let config = ClientConfig::builder().size_only(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--size-only"),
        "expected --size-only in args: {args:?}"
    );
}

#[test]
fn includes_no_implied_dirs_when_disabled() {
    // upstream: options.c:3725 - `--no-implied-dirs` is forwarded only when
    // relative paths are active, so the disabled case must also enable
    // relative paths to reproduce upstream's emission.
    let config = ClientConfig::builder()
        .relative_paths(true)
        .implied_dirs(false)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        args.iter().any(|a| a == "--no-implied-dirs"),
        "expected --no-implied-dirs in args: {args:?}"
    );
}

#[test]
fn omits_no_implied_dirs_when_default() {
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args.iter().any(|a| a == "--no-implied-dirs"),
        "unexpected --no-implied-dirs in args: {args:?}"
    );
}

#[test]
fn omits_no_implied_dirs_when_disabled_without_relative_paths() {
    // upstream: options.c:2784-2785 forces `implied_dirs = 0` when relative
    // paths are off, and options.c:3725 gates the `--no-implied-dirs`
    // forwarding on `relative_paths`. A non-relative transfer must therefore
    // never forward `--no-implied-dirs`; otherwise the remote sender
    // link_stat()s the flag as a source path and fails with exit 23.
    let config = ClientConfig::builder().implied_dirs(false).build();
    assert!(!config.relative_paths());
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    assert!(
        !args.iter().any(|a| a == "--no-implied-dirs"),
        "unexpected --no-implied-dirs in non-relative args: {args:?}"
    );
}

#[test]
fn includes_dry_run_flag() {
    let config = ClientConfig::builder().dry_run(true).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/path"));

    let flags = args[2].to_string_lossy();
    assert!(flags.contains('n'), "expected 'n' in flags: {flags}");
}

#[test]
fn secluded_invocation_disabled_returns_normal_args() {
    let config = ClientConfig::builder().protect_args(None).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path")]);

    assert!(
        secluded.stdin_args.is_empty(),
        "stdin_args should be empty when protect_args is off"
    );
    assert!(
        secluded.command_line_args.iter().any(|a| a == "/path"),
        "command_line_args should contain the remote path"
    );
}

#[test]
fn secluded_invocation_enabled_keeps_flags_and_capability_on_command_line() {
    // upstream: options.c:3321-3475 server_options() keeps `--server`, the
    // compact flag string (with 's' and the capability suffix), and
    // `--iconv` on the actual spawned command line even under
    // `--secluded-args`; only the long-form tail, `.`, and the path
    // arguments are deferred to the stdin stream after the
    // `protect_args && !local_server` NULL cutoff (rsync.c:289-326
    // send_protected_args()).
    let config = ClientConfig::builder().protect_args(Some(true)).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path/to/files")]);

    let cmd_strs: Vec<String> = secluded
        .command_line_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(cmd_strs.contains(&"rsync".to_owned()));
    assert!(cmd_strs.contains(&"--server".to_owned()));

    let flag_string = cmd_strs
        .iter()
        .find(|a| a.starts_with('-') && !a.starts_with("--"))
        .unwrap_or_else(|| panic!("command line must contain a compact flag string: {cmd_strs:?}"));
    assert!(
        flag_string.starts_with("-s"),
        "'s' must be the first transfer-flag letter, packed with the rest \
         into a single argv slot (not a standalone -s token): {flag_string}"
    );

    assert!(
        !cmd_strs.contains(&".".to_owned()),
        "the '.' separator is deferred to stdin, not the command line: {cmd_strs:?}"
    );
    assert!(
        !cmd_strs.contains(&"/path/to/files".to_owned()),
        "command line should not contain remote path in secluded mode"
    );

    assert!(
        !secluded.stdin_args.is_empty(),
        "stdin_args should not be empty when protect_args is on"
    );
    assert!(
        secluded.stdin_args.iter().any(|a| a == "/path/to/files"),
        "stdin_args should contain the remote path"
    );
    assert!(
        secluded.stdin_args.iter().any(|a| a == "."),
        "stdin_args should contain the '.' separator"
    );
    assert!(
        !secluded.stdin_args.iter().any(|a| {
            let a = a.to_string_lossy();
            a.starts_with('-') && a.contains('s') && a.len() > 2
        }),
        "the compact flag string must not be duplicated over stdin: {:?}",
        secluded.stdin_args
    );
}

#[test]
fn secluded_invocation_pull_includes_sender_flag() {
    let config = ClientConfig::builder().protect_args(Some(true)).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/remote/src")]);

    let cmd_strs: Vec<String> = secluded
        .command_line_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert!(
        cmd_strs.contains(&"--sender".to_owned()),
        "pull secluded invocation should include --sender on command line"
    );
    assert!(
        cmd_strs
            .iter()
            .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('s')),
        "secluded invocation should include the 's' letter in the compact flag string"
    );

    assert!(
        !secluded.stdin_args.iter().any(|a| a == "--sender"),
        "--sender must not be duplicated over stdin; it is already on the command line"
    );
}

#[test]
fn secluded_invocation_stdin_args_omit_flag_string_and_defer_long_form() {
    // The compact flag string ('r', 't') now lives on the command line
    // (see secluded_invocation_enabled_keeps_flags_and_capability_on_command_line);
    // stdin only carries the deferred long-form tail, '.', and paths.
    let config = ClientConfig::builder()
        .protect_args(Some(true))
        .recursive(true)
        .times(true)
        .ignore_errors(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/data")]);

    assert!(
        !secluded.stdin_args.iter().any(|a| {
            let a = a.to_string_lossy();
            a.starts_with('-') && !a.starts_with("--") && a.len() > 1
        }),
        "stdin_args must not contain the compact flag string: {:?}",
        secluded.stdin_args
    );
    assert!(
        secluded.stdin_args.iter().any(|a| a == "--ignore-errors"),
        "stdin_args should still carry deferred long-form options: {:?}",
        secluded.stdin_args
    );

    let cmd_strs: Vec<String> = secluded
        .command_line_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let flag_string = cmd_strs
        .iter()
        .find(|a| a.starts_with('-') && !a.starts_with("--"))
        .expect("flag string must be on the command line");
    assert!(flag_string.contains('r'), "expected 'r': {flag_string}");
    assert!(flag_string.contains('t'), "expected 't': {flag_string}");
}

#[test]
fn secluded_invocation_explicitly_disabled_returns_normal() {
    let config = ClientConfig::builder().protect_args(Some(false)).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path")]);

    assert!(
        secluded.stdin_args.is_empty(),
        "stdin_args should be empty when protect_args is explicitly false"
    );
}

/// Locks the exact cmdline-vs-stdin split for a representative
/// `--secluded-args` push invocation with an `--iconv` charset configured.
///
/// upstream: `options.c:3321-3475 server_options()` builds `--server`, the
/// compact flag string (`s` first, then transfer flags, then the
/// capability suffix), and `--iconv` before the `protect_args &&
/// !local_server` NULL cutoff; everything emitted afterward (here just
/// `--ignore-errors`, `.`, and the destination path) is deferred to
/// `send_protected_args()` (`rsync.c:289-326`).
#[test]
fn secluded_invocation_locks_cmdline_and_stdin_sequence() {
    let config = ClientConfig::builder()
        .protect_args(Some(true))
        .recursive(true)
        .times(true)
        .ignore_errors(true)
        .iconv(IconvSetting::Explicit {
            local: "UTF-8".to_owned(),
            remote: Some("ISO-8859-1".to_owned()),
        })
        .inc_recursive_send(false)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/data")]);

    let cmd_strs: Vec<String> = secluded
        .command_line_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // build_flag_string() emits 't' (preserve_mtimes) before 'r' (recurse);
    // 's' is inserted immediately after the leading '-', giving "-str...".
    let expected_flags = format!("-str{}", build_capability_string_suffix(false));
    assert_eq!(
        cmd_strs,
        vec![
            "rsync".to_owned(),
            "--server".to_owned(),
            expected_flags,
            "--iconv=ISO-8859-1".to_owned(),
        ],
        "cmdline must hold exactly --server, the compact flag string \
         (with 's' and the capability suffix), and --iconv"
    );

    assert_eq!(
        secluded.stdin_args,
        vec![
            OsString::from("rsync"),
            OsString::from("--ignore-errors"),
            OsString::from("."),
            OsString::from("/data"),
        ],
        "stdin must hold exactly the synthetic arg0, the deferred \
         long-form tail, the '.' separator, and the path"
    );
}

//
// These tests verify that every CLI flag supported by the builder is correctly
// forwarded to the remote server invocation. Each test constructs a config with
// a specific flag, builds the invocation, and asserts the expected argument
// appears in the output.

/// Helper: builds a push (Sender) invocation and returns the args vector.
fn build_sender_args(config: &ClientConfig) -> Vec<String> {
    let builder = RemoteInvocationBuilder::new(config, RemoteRole::Sender);
    builder
        .build(std::ffi::OsStr::new("/path"))
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// Helper: whether `args` holds `opt` followed by `value`, upstream's split
/// form for path values (options.c:3536-3538).
fn has_split_arg(args: &[String], opt: &str, value: &str) -> bool {
    args.windows(2).any(|w| w[0] == opt && w[1] == value)
}

/// Helper: whether `args` names `opt` in its split or joined form.
fn names_option(args: &[String], opt: &str) -> bool {
    args.iter().any(|a| {
        a == opt
            || a.strip_prefix(opt)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

/// Helper: finds the compact flag string in an args vector.
///
/// The flag string starts with `-` but not `--`. Since the capability string
/// is now embedded in the flag string (e.g. `-re.iLsfxCIvu`), this returns
/// the combined string. Variable positioning is handled by skipping `--xxx` args.
fn find_flag_string(args: &[String]) -> &str {
    args.iter()
        .find(|a| a.starts_with('-') && !a.starts_with("--"))
        .map(String::as_str)
        .expect("flag string not found in args")
}

/// Helper: extracts the transfer-flag portion of the compact flag string
/// (everything before `e.`), excluding the embedded capability suffix.
///
/// upstream: the compact flag string is `-<transfer-flags>e.<capabilities>`.
/// This returns only the `<transfer-flags>` portion so counting and negative
/// assertions are not affected by the capability characters.
fn transfer_flags_portion(flag_string: &str) -> &str {
    // The capability string starts at the first 'e.' after the leading '-'.
    if let Some(pos) = flag_string[1..].find("e.") {
        &flag_string[..=pos]
    } else {
        flag_string
    }
}

/// Helper: extracts the transfer-flag portion from a push (Sender) invocation.
///
/// Returns only the transfer flags (before `e.`), excluding the embedded
/// capability suffix, so that per-flag assertions are not affected by
/// capability characters like `v`, `x`, `L`.
fn sender_flag_string(config: &ClientConfig) -> String {
    let args = build_sender_args(config);
    transfer_flags_portion(find_flag_string(&args)).to_owned()
}

/// Helper: builds a pull (Receiver) invocation and returns the args vector.
fn build_receiver_args(config: &ClientConfig) -> Vec<String> {
    let builder = RemoteInvocationBuilder::new(config, RemoteRole::Receiver);
    builder
        .build(std::ffi::OsStr::new("/path"))
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

/// Helper: extracts the transfer-flag portion from a pull (Receiver) invocation.
///
/// Returns only the transfer flags (before `e.`), excluding the embedded
/// capability suffix.
fn receiver_flag_string(config: &ClientConfig) -> String {
    let args = build_receiver_args(config);
    transfer_flags_portion(find_flag_string(&args)).to_owned()
}

#[test]
fn default_config_produces_expected_flags() {
    // ClientConfig::builder() sets recursive=true by default, and
    // whole_file() returns true when the raw option is None (auto-detect).
    let config = ClientConfig::builder().build();
    let flags = sender_flag_string(&config);
    assert!(
        flags.contains('r'),
        "default builder enables recursive: {flags}"
    );
    // upstream: options.c:3392-3396 - 'W' is only sent when explicitly set.
    // The default for remote transfers is no-whole-file.
    assert!(
        !flags.contains('W'),
        "default whole_file (auto) must not send 'W': {flags}"
    );
}

#[test]
fn default_config_has_no_long_form_args() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    for arg in &args {
        assert!(
            !(arg.starts_with("--") && arg != "--server"),
            "default config should not emit long-form arg: {arg}"
        );
    }
}

#[test]
fn archive_mode_flags_all_present() {
    // -a is equivalent to -rlptgoD
    let config = ClientConfig::builder()
        .recursive(true)
        .links(true)
        .permissions(true)
        .times(true)
        .group(true)
        .owner(true)
        .devices(true)
        .specials(true)
        .build();

    let flags = sender_flag_string(&config);
    assert!(flags.contains('r'), "archive: missing 'r' in {flags}");
    assert!(flags.contains('l'), "archive: missing 'l' in {flags}");
    assert!(flags.contains('p'), "archive: missing 'p' in {flags}");
    assert!(flags.contains('t'), "archive: missing 't' in {flags}");
    assert!(flags.contains('g'), "archive: missing 'g' in {flags}");
    assert!(flags.contains('o'), "archive: missing 'o' in {flags}");
    assert!(flags.contains('D'), "archive: missing 'D' in {flags}");
}

#[test]
fn includes_links_flag() {
    let config = ClientConfig::builder().links(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('l'), "expected 'l' in flags: {flags}");
}

#[test]
fn includes_copy_dirlinks_flag() {
    // upstream: options.c:3388-3389 - copy_dirlinks ('k') is a receiver-branch
    // compact letter, emitted only when the remote is the sender (a pull).
    let config = ClientConfig::builder().copy_dirlinks(true).build();
    let flags = receiver_flag_string(&config);
    assert!(flags.contains('k'), "expected 'k' in flags: {flags}");
}

#[test]
fn includes_devices_flag() {
    let config = ClientConfig::builder().devices(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('D'), "expected 'D' in flags: {flags}");
}

// upstream: options.c:3407-3408 - the compact 'D' letter tracks preserve_devices
// ONLY. specials-only sends NO 'D'; specials ride as the long-form --specials
// (options.c:3491-3496). oc previously packed 'D' for specials, diverging.
#[test]
fn specials_only_emits_long_form_specials_not_compact_d() {
    let config = ClientConfig::builder().specials(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('D'),
        "specials-only must not pack compact 'D': {flags}"
    );
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--specials"),
        "specials-only must emit long-form --specials: {args:?}"
    );
}

// upstream: options.c:3407-3408,3491-3496 - devices sets 'D'; when devices are
// preserved but specials are not, --no-specials is sent (never --devices).
#[test]
fn devices_without_specials_emits_d_and_no_specials() {
    let config = ClientConfig::builder().devices(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('D'), "devices must pack 'D': {flags}");
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--no-specials"),
        "devices-without-specials must emit --no-specials: {args:?}"
    );
}

#[test]
fn devices_and_specials_produce_single_d_flag() {
    let config = ClientConfig::builder().devices(true).specials(true).build();
    let flags = sender_flag_string(&config);
    let d_count = flags.chars().filter(|c| *c == 'D').count();
    assert_eq!(
        d_count, 1,
        "devices+specials should produce single 'D', got {d_count} in {flags}"
    );
    let args = build_sender_args(&config);
    // Both preserved: -D carries devices, specials is implied, so neither
    // --specials nor --no-specials is sent (upstream sends nothing here).
    assert!(
        !args
            .iter()
            .any(|a| a == "--specials" || a == "--no-specials"),
        "devices+specials must not emit any specials long-form: {args:?}"
    );
}

#[test]
fn includes_atimes_flag() {
    let config = ClientConfig::builder().atimes(1).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('U'), "expected 'U' in flags: {flags}");
}

// upstream: options.c:3411-3415 - `if (preserve_atimes) { 'U'; if
// (preserve_atimes > 1) 'U'; }`. Level 1 emits a single `-U`, level 2 must emit
// the doubled `-UU` so the remote also preserves directory access times.
// WHY: dropping the doubled letter silently downgrades `-UU` to `-U`, so the
// peer skips directory atimes the user explicitly requested.
#[test]
fn atimes_level_one_emits_single_u() {
    let config = ClientConfig::builder().atimes(1).build();
    let flags = sender_flag_string(&config);
    assert_eq!(
        flags.matches('U').count(),
        1,
        "-U (level 1) must emit exactly one 'U': {flags}"
    );
}

#[test]
fn atimes_level_two_emits_doubled_uu() {
    let config = ClientConfig::builder().atimes(2).build();
    let flags = sender_flag_string(&config);
    assert_eq!(
        flags.matches('U').count(),
        2,
        "-UU (level 2) must emit doubled 'UU': {flags}"
    );
}

// upstream: options.c:3428-3434 - `if (preserve_xattrs) { 'X'; if
// (preserve_xattrs > 1) 'X'; }`. WHY: a `-XX` request that collapses to `-X`
// tells the remote to omit xattrs in a fake-super store, diverging from the
// user's explicit level-2 intent.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn xattrs_level_one_emits_single_x() {
    let config = ClientConfig::builder().xattrs(1).build();
    let flags = sender_flag_string(&config);
    assert_eq!(
        flags.matches('X').count(),
        1,
        "-X (level 1) must emit exactly one 'X': {flags}"
    );
}

#[cfg(all(unix, feature = "xattr"))]
#[test]
fn xattrs_level_two_emits_doubled_xx() {
    let config = ClientConfig::builder().xattrs(2).build();
    let flags = sender_flag_string(&config);
    assert_eq!(
        flags.matches('X').count(),
        2,
        "-XX (level 2) must emit doubled 'XX': {flags}"
    );
}

// The doubled letter is only useful if the server half recovers the level from
// it: the sender gates the `rsync.%FOO` fake-super store on `preserve_xattrs <
// 2` (xattrs.c:275-282). Both the in-process server config and a remote peer are
// built by re-parsing this same string, so a level that survives emission but
// not parsing still leaves `-XX` behaving as `-X`.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn xattrs_level_survives_the_flag_string_round_trip() {
    use transfer::ParsedServerFlags;

    for (level, expected) in [(1u8, 1u8), (2, 2)] {
        let config = ClientConfig::builder().xattrs(level).build();
        let flag_string = sender_flag_string(&config);
        let parsed = ParsedServerFlags::parse(&flag_string).expect("flag string must parse");
        assert!(parsed.xattrs, "level {level} must set the xattrs bool");
        assert_eq!(
            parsed.xattrs_level, expected,
            "level {level} must round-trip through {flag_string}"
        );
    }
}

// upstream: options.c:3439-3440 - `if (cvs_exclude) argstr[x++] = 'C';`. The
// letter is forwarded unconditionally (outside the am_sender block) so the
// remote peer runs get_cvs_excludes() itself. WHY: without the letter, an
// upstream peer never activates its own CVS-ignore handling ($HOME/.cvsignore,
// $CVSIGNORE), diverging from a real `rsync -C` invocation.
#[test]
fn cvs_exclude_forwards_compact_c_letter() {
    let config = ClientConfig::builder().cvs_exclude(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        flags.contains('C'),
        "-C must forward the compact 'C' letter: {flags}"
    );
}

#[test]
fn cvs_exclude_absent_by_default() {
    let config = ClientConfig::builder().build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('C'),
        "default config must not emit the 'C' letter: {flags}"
    );
}

// upstream: options.c:3594-3597 - `else { if (skip_compress)
// safe_arg("--skip-compress", skip_compress); }`. Emitted only in the
// `!am_sender` (PULL) branch so the remote sender skips the same suffixes.
// WHY: an explicit `--skip-compress` list that is not forwarded makes the
// remote sender re-compress already-compressed data, wasting CPU and diverging
// from upstream's wire output.
#[test]
fn skip_compress_forwarded_on_pull_when_set() {
    let config = ClientConfig::builder()
        .skip_compress_spec(Some("gz/zip/mp4".into()))
        .build();
    let args = build_receiver_args(&config);
    assert!(
        args.iter().any(|a| a == "--skip-compress=gz/zip/mp4"),
        "explicit --skip-compress must be forwarded on a pull: {args:?}"
    );
}

/// upstream: options.c:3595-3596 hands the option's own bytes to `safe_arg()`;
/// a value that is not UTF-8 reaches the remote sender unchanged.
#[cfg(unix)]
#[test]
fn skip_compress_forwards_non_utf8_bytes_on_pull() {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let config = ClientConfig::builder()
        .skip_compress_spec(Some(OsString::from_vec(b"g\xffz".to_vec())))
        .build();
    let args = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/path"));
    assert!(
        args.iter()
            .any(|a| a.as_bytes() == b"--skip-compress=g\xffz"),
        "{args:?}"
    );
}

#[test]
fn skip_compress_not_forwarded_when_default() {
    let config = ClientConfig::builder().build();
    let args = build_receiver_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--skip-compress")),
        "default (built-in) skip-compress list must not be forwarded: {args:?}"
    );
}

#[test]
fn skip_compress_not_forwarded_on_push() {
    // upstream: the `--skip-compress` arg lives in the `else` (!am_sender)
    // branch, so a PUSH (local sender) never forwards it.
    let config = ClientConfig::builder()
        .skip_compress_spec(Some("gz/zip".into()))
        .build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--skip-compress")),
        "--skip-compress must not be forwarded on a push: {args:?}"
    );
}

#[test]
fn includes_hard_links_flag() {
    let config = ClientConfig::builder().hard_links(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('H'), "expected 'H' in flags: {flags}");
}

/// upstream: options.c:3398-3402 - a `-H` count above 1 sends `HH`.
#[test]
fn doubled_hard_links_send_two_letters() {
    for (level, expected) in [(1, 1), (2, 2)] {
        let config = ClientConfig::builder().hard_links_level(level).build();
        let flags = sender_flag_string(&config);
        assert_eq!(
            flags.matches('H').count(),
            expected,
            "level {level}: {flags}"
        );
    }
}

/// upstream: options.c:3398-3402 doubles `H` inside the compact cluster and
/// maybe_add_e_option() (options.c:3458) appends the capability string after
/// it. `-HH` changes nothing else in the remote-shell argv: it equals the `-H`
/// argv with one more `H`, and the `e.` suffix - with oc's private `Z` letter
/// when OC_CONSECUTIVE_MATCH=1 - keeps the same bytes.
#[test]
fn doubled_hard_links_leave_the_rest_of_the_argv_unchanged() {
    for consecutive in [false, true] {
        let _env = if consecutive {
            platform::env::EnvGuard::set("OC_CONSECUTIVE_MATCH", std::ffi::OsStr::new("1"))
        } else {
            platform::env::EnvGuard::remove("OC_CONSECUTIVE_MATCH")
        };
        let one = build_sender_args(&ClientConfig::builder().hard_links_level(1).build());
        let two = build_sender_args(&ClientConfig::builder().hard_links_level(2).build());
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
fn numeric_ids_is_long_form_not_in_flag_string() {
    // upstream: numeric_ids is sent as --numeric-ids long-form arg, never as 'n' flag.
    // 'n' in compact flags means dry_run.
    let config = ClientConfig::builder().numeric_ids(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('n'),
        "'n' should NOT appear for numeric_ids: {flags}"
    );
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--numeric-ids"),
        "expected --numeric-ids in long-form args: {args:?}"
    );
}

// upstream: server_options() NEVER forwards --trust-sender. It
// only sets internal trust_sender/trust_sender_args locals; the server always
// trusts the client (am_server implies trust). oc previously forwarded it,
// diverging from every upstream server invocation.
#[test]
fn never_forwards_trust_sender_even_when_set() {
    let config = ClientConfig::builder().trust_sender(true).build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--trust-sender"),
        "--trust-sender must never be forwarded to the server: {args:?}"
    );
}

#[test]
fn omits_trust_sender_when_not_set() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--trust-sender"),
        "unexpected --trust-sender in args: {args:?}"
    );
}

#[test]
fn includes_checksum_seed_long_arg() {
    let config = ClientConfig::builder().checksum_seed(Some(12345)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--checksum-seed=12345"),
        "expected --checksum-seed=12345 in args: {args:?}"
    );
}

#[test]
fn omits_checksum_seed_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--checksum-seed=")),
        "unexpected --checksum-seed in args: {args:?}"
    );
}

#[test]
fn includes_whole_file_flag() {
    let config = ClientConfig::builder().whole_file(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('W'), "expected 'W' in flags: {flags}");
}

#[test]
fn includes_one_file_system_flag() {
    let config = ClientConfig::builder().one_file_system(1).build();
    let flags = sender_flag_string(&config);
    let x_count = flags.chars().filter(|c| *c == 'x').count();
    assert_eq!(x_count, 1, "expected 1 'x' in flags: {flags}");
}

#[test]
fn includes_double_one_file_system_flag() {
    let config = ClientConfig::builder().one_file_system(2).build();
    let flags = sender_flag_string(&config);
    let x_count = flags.chars().filter(|c| *c == 'x').count();
    assert_eq!(x_count, 2, "expected 2 'x' in flags: {flags}");
}

#[test]
fn includes_relative_paths_flag() {
    let config = ClientConfig::builder().relative_paths(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('R'), "expected 'R' in flags: {flags}");
}

// upstream: options.c has NO compact 'P' letter. keep_partial rides as the
// long-form --partial, emitted only on a PUSH (am_sender) without --partial-dir
// (options.c:3622-3630). oc previously packed 'P', diverging from upstream.
#[test]
fn partial_emits_long_form_not_compact_p_on_push() {
    let config = ClientConfig::builder().partial(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('P'),
        "compact 'P' must never be packed: {flags}"
    );
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--partial"),
        "push with --partial (no partial-dir) must emit long-form --partial: {args:?}"
    );
}

// upstream: options.c:3622-3630 - the whole partial block is gated on am_sender,
// so a PULL (local is receiver, RemoteRole::Receiver) forwards neither 'P' nor
// --partial; the local receiver keeps partials itself.
#[test]
fn partial_not_forwarded_on_pull() {
    let config = ClientConfig::builder().partial(true).build();
    let flags = receiver_flag_string(&config);
    assert!(!flags.contains('P'), "pull must not pack 'P': {flags}");
    let args = build_receiver_args(&config);
    assert!(
        !args.iter().any(|a| a == "--partial"),
        "pull must not forward --partial: {args:?}"
    );
}

#[test]
fn includes_update_flag() {
    let config = ClientConfig::builder().update(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('u'), "expected 'u' in flags: {flags}");
}

// upstream: options.c:3364-3365 - the compact 'n' letter tracks `!do_xfers`,
// which is set by dry_run ONLY (options.c:2988-2989), never by list_only
// (the "Note: NOT dry_run!" comment). list_only == 1 packs neither 'n' nor
// --list-only. Guards against regressing 'n' back onto the list-only path.
#[test]
fn list_only_does_not_pack_dry_run_n() {
    let config = ClientConfig::builder().list_only(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('n'),
        "list_only must not pack the dry-run 'n' letter: {flags}"
    );
}

// upstream: options.c:2988-2989 - dry_run (and only dry_run) sets do_xfers=0,
// which packs 'n'. The real dry-run path must be preserved.
#[test]
fn dry_run_still_packs_n() {
    let config = ClientConfig::builder().dry_run(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('n'), "dry_run must pack 'n': {flags}");
}

// upstream: options.c:3477-3478 - `if (list_only > 1) "--list-only"`. An
// explicit `--list-only` on a pull forwards the long flag and NEVER packs 'n'
// (list_only does not set do_xfers=0). Sealed argv:
// `-logDtpre.iLsfxCIvu --list-only`.
#[test]
fn list_only_arg_forwards_long_flag_without_n_on_pull() {
    let config = ClientConfig::builder()
        .list_only(true)
        .list_only_arg(true)
        .build();
    let args = build_receiver_args(&config);
    assert!(
        args.iter().any(|a| a == "--list-only"),
        "explicit --list-only must forward the long flag: {args:?}"
    );
    let flags = receiver_flag_string(&config);
    assert!(
        !flags.contains('n'),
        "list-only must not pack the dry-run 'n' letter: {flags}"
    );
}

// upstream: options.c:3477 - `list_only > 1`. The IMPLICIT single-source
// listing (list_only == 1, `list_only_arg` false) is never forwarded.
#[test]
fn implicit_list_only_does_not_forward_long_flag() {
    let config = ClientConfig::builder().list_only(true).build();
    let args = build_receiver_args(&config);
    assert!(
        !args.iter().any(|a| a == "--list-only"),
        "implicit list-only must not forward --list-only: {args:?}"
    );
}

// upstream: options.c:3656-3657 - only `--super` (am_root > 1) is forwarded,
// and only on a push (am_sender). `--fake-super` (am_root == -1) is a
// receiver-local storage mode and is NEVER forwarded in either direction.
#[test]
fn fake_super_not_forwarded_on_pull() {
    let config = ClientConfig::builder().fake_super(true).build();
    let args = build_receiver_args(&config);
    assert!(
        !args.iter().any(|a| a == "--fake-super"),
        "--fake-super must never be forwarded to a remote sender (pull): {args:?}"
    );
}

#[test]
fn fake_super_not_forwarded_on_push() {
    let config = ClientConfig::builder().fake_super(true).build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--fake-super"),
        "--fake-super must never be forwarded to a remote receiver (push): {args:?}"
    );
}

// upstream: options.c:3358-3359 - `if (quiet && msgs2stderr) 'q'`. Default
// msgs2stderr is 2 (nonzero), so plain `-q` packs 'q'. Sealed argv:
// `-qe.LsfxCIvu --msgs2stderr` (with --msgs2stderr) / `-q...` (plain quiet).
#[test]
fn quiet_with_default_msgs2stderr_packs_q() {
    let config = ClientConfig::builder().quiet(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('q'), "quiet must pack 'q': {flags}");
}

// upstream: options.c:3358-3359 - `--no-msgs2stderr` (msgs2stderr == 0) suppresses
// the 'q' letter even when quiet is set.
#[test]
fn quiet_with_no_msgs2stderr_does_not_pack_q() {
    let config = ClientConfig::builder()
        .quiet(true)
        .msgs2stderr(Some(false))
        .build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('q'),
        "quiet + --no-msgs2stderr must not pack 'q': {flags}"
    );
}

// upstream: options.c:3512-3515 - `--msgs2stderr` (== 1) forwarded long-form.
#[test]
fn msgs2stderr_forwarded_long_form() {
    let config = ClientConfig::builder().msgs2stderr(Some(true)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--msgs2stderr"),
        "--msgs2stderr must be forwarded: {args:?}"
    );
    assert!(!args.iter().any(|a| a == "--no-msgs2stderr"));
}

// upstream: options.c:3514-3515 - `--no-msgs2stderr` (== 0) forwarded long-form.
#[test]
fn no_msgs2stderr_forwarded_long_form() {
    let config = ClientConfig::builder().msgs2stderr(Some(false)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--no-msgs2stderr"),
        "--no-msgs2stderr must be forwarded: {args:?}"
    );
    assert!(!args.iter().any(|a| a == "--msgs2stderr"));
}

// upstream: options.c:3358-3359,3512-3515 - the default (no -q, msgs2stderr == 2) packs
// neither 'q' nor any msgs2stderr long flag. Guards the `-a`-matches seal.
#[test]
fn default_config_no_q_no_msgs2stderr() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args
            .iter()
            .any(|a| a == "--msgs2stderr" || a == "--no-msgs2stderr")
    );
    let flags = sender_flag_string(&config);
    assert!(!flags.contains('q'), "default must not pack 'q': {flags}");
}

#[test]
fn includes_crtimes_flag() {
    let config = ClientConfig::builder().crtimes(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('N'), "expected 'N' in flags: {flags}");
}

#[test]
fn includes_checksum_flag() {
    let config = ClientConfig::builder().checksum(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('c'), "expected 'c' in flags: {flags}");
}

#[test]
fn includes_sparse_flag() {
    let config = ClientConfig::builder().sparse(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('S'), "expected 'S' in flags: {flags}");
}

#[test]
fn delete_mode_is_long_form_not_in_flag_string() {
    // upstream: delete is sent as --delete-* long-form arg, never as 'd' flag.
    // 'd' in compact flags means --dirs (xfer_dirs without recursion).
    let config = ClientConfig::builder().delete_before(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('d'),
        "'d' should NOT appear for delete mode: {flags}"
    );
}

#[test]
fn delete_excluded_is_long_form_not_in_flag_string() {
    // upstream: delete_excluded is sent as --delete-excluded long-form arg.
    let config = ClientConfig::builder().delete_excluded(true).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('d'),
        "'d' should NOT appear for delete_excluded: {flags}"
    );
}

#[cfg(all(any(unix, windows), feature = "acl"))]
#[test]
fn includes_acl_flag() {
    let config = ClientConfig::builder().acls(true).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('A'), "expected 'A' in flags: {flags}");
}

#[cfg(all(unix, feature = "xattr"))]
#[test]
fn includes_xattr_flag() {
    let config = ClientConfig::builder().xattrs(1).build();
    let flags = sender_flag_string(&config);
    assert!(flags.contains('X'), "expected 'X' in flags: {flags}");
}

#[test]
fn includes_delete_during_long_arg() {
    let config = ClientConfig::builder().delete_during().build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--delete-during"),
        "expected --delete-during in args: {args:?}"
    );
}

#[test]
fn includes_delete_delay_long_arg() {
    let config = ClientConfig::builder().delete_delay(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--delete-delay"),
        "expected --delete-delay in args: {args:?}"
    );
}

#[test]
fn includes_force_long_arg() {
    let config = ClientConfig::builder().force_replacements(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--force"),
        "expected --force in args: {args:?}"
    );
}

#[test]
fn includes_max_delete_long_arg() {
    let config = ClientConfig::builder().max_delete(Some(100)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--max-delete=100"),
        "expected --max-delete=100 in args: {args:?}"
    );
}

#[test]
fn includes_max_size_long_arg() {
    let config = ClientConfig::builder().max_file_size(Some(1048576)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--max-size=1048576"),
        "expected --max-size=1048576 in args: {args:?}"
    );
}

#[test]
fn includes_min_size_long_arg() {
    let config = ClientConfig::builder().min_file_size(Some(1024)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--min-size=1024"),
        "expected --min-size=1024 in args: {args:?}"
    );
}

#[test]
fn includes_max_alloc_long_arg() {
    let config = ClientConfig::builder()
        .max_alloc(Some(512 * 1024 * 1024))
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--max-alloc=536870912"),
        "expected --max-alloc=536870912 in args: {args:?}"
    );
}

#[test]
fn omits_max_alloc_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--max-alloc=")),
        "should not emit --max-alloc= when none: {args:?}"
    );
}

#[test]
fn includes_modify_window_long_arg() {
    let config = ClientConfig::builder().modify_window(Some(2)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--modify-window=2"),
        "expected --modify-window=2 in args: {args:?}"
    );
}

#[test]
fn negative_modify_window_uses_short_at_spelling() {
    // WHY: upstream options.c:3610 forwards a negative modify_window via the
    // short `-@%d` spelling (`-@-1`), NOT `--modify-window=-1`, so a stock
    // upstream `--server` receiver honours nanosecond-exact comparison. The
    // long form would be rejected as an invalid unsigned value on the peer.
    let config = ClientConfig::builder().modify_window(Some(-1)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "-@-1"),
        "expected -@-1 in sender args for a negative window: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("--modify-window=")),
        "negative window must not use the long spelling: {args:?}"
    );
}

#[test]
fn modify_window_not_forwarded_on_pull() {
    // WHY: upstream options.c:3609 gates the forwarded arg on `am_sender`. On a
    // pull the local client is the receiver and runs the mtime quick-check
    // itself, so nothing is sent to the remote sender. Forwarding it would
    // diverge from upstream's argv byte-for-byte.
    let config = ClientConfig::builder().modify_window(Some(2)).build();
    let args = build_receiver_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--modify-window=")),
        "pull must not forward --modify-window: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("-@")),
        "pull must not forward -@ window: {args:?}"
    );
}

#[test]
fn includes_compress_level_long_arg() {
    let config = ClientConfig::builder()
        .compress(true)
        .compression_level(Some(compress::zlib::CompressionLevel::Best))
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--compress-level=9"),
        "expected --compress-level=9 in args: {args:?}"
    );
}

#[test]
fn includes_compress_level_fast() {
    let config = ClientConfig::builder()
        .compress(true)
        .compression_level(Some(compress::zlib::CompressionLevel::Fast))
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--compress-level=1"),
        "expected --compress-level=1 in args: {args:?}"
    );
}

#[test]
fn includes_compress_level_default() {
    let config = ClientConfig::builder()
        .compress(true)
        .compression_level(Some(compress::zlib::CompressionLevel::Default))
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--compress-level=6"),
        "expected --compress-level=6 in args: {args:?}"
    );
}

#[test]
fn includes_old_compress_for_explicit_zlib() {
    // upstream: options.c:3550-3551 - explicit zlib sent as --old-compress
    let config = ClientConfig::builder()
        .compression_algorithm(CompressionAlgorithm::Zlib)
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--old-compress"),
        "expected --old-compress for explicit zlib in args: {args:?}"
    );
}

#[test]
fn omits_compress_choice_when_not_explicitly_set() {
    // Default config (no explicit --compress-choice) should not send any
    // compress-choice argument, even if the default algorithm is non-zlib.
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--compress-choice=")
            || a == "--old-compress"
            || a == "--new-compress"),
        "should not emit compress-choice args when not explicitly set: {args:?}"
    );
}

#[test]
fn includes_compress_choice_for_explicit_default_algorithm() {
    // Even when the user explicitly chooses the default algorithm (e.g.
    // --compress-choice=zstd when zstd is the default), it should still
    // be forwarded to the remote side.
    let config = ClientConfig::builder()
        .compression_algorithm(CompressionAlgorithm::default_algorithm())
        .build();
    let args = build_sender_args(&config);
    let has_compress_arg = args.iter().any(|a| {
        a.starts_with("--compress-choice=") || a == "--old-compress" || a == "--new-compress"
    });
    assert!(
        has_compress_arg,
        "explicitly choosing the default algorithm should still forward it: {args:?}"
    );
}

#[cfg(feature = "lz4")]
#[test]
fn includes_compress_choice_for_lz4() {
    let config = ClientConfig::builder()
        .compression_algorithm(CompressionAlgorithm::Lz4)
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter()
            .any(|a| a.starts_with("--compress-choice=") && a.contains("lz4")),
        "expected --compress-choice=lz4 in args: {args:?}"
    );
}

#[test]
fn includes_new_compress_for_explicit_zlibx() {
    // upstream: options.c:3548-3549 - zlibx sent as --new-compress
    let config = ClientConfig::builder()
        .compression_algorithm(compress::algorithm::CompressionAlgorithm::Zlib)
        .build();
    // Note: the compress crate maps both "zlib" and "zlibx" to Zlib.
    // The wire name of CompressionAlgorithm::Zlib is "zlib", so this
    // should emit --old-compress, not --new-compress.
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--old-compress"),
        "expected --old-compress for zlib algorithm: {args:?}"
    );
}

#[test]
fn includes_block_size_short_arg() {
    use std::num::NonZeroU32;
    let config = ClientConfig::builder()
        .block_size_override(Some(NonZeroU32::new(8192).unwrap()))
        .build();
    let args = build_sender_args(&config);
    // upstream: options.c:3517-3521 - block_size forwards as the SHORT `-B%u` token,
    // never a long `--block-size=` flag (which the server parser would leak as
    // a positional destination path).
    assert!(
        args.iter().any(|a| a == "-B8192"),
        "expected -B8192 in args: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("--block-size")),
        "must not emit the non-upstream long --block-size spelling: {args:?}"
    );
}

#[test]
fn includes_temp_dir_long_arg() {
    let config = ClientConfig::builder()
        .temp_directory(Some("/tmp/staging"))
        .build();
    let args = build_sender_args(&config);
    assert!(
        has_split_arg(&args, "--temp-dir", "/tmp/staging"),
        "expected --temp-dir /tmp/staging in args: {args:?}"
    );
}

#[test]
fn includes_append_long_arg() {
    // Plain --append (append_mode == 1) emits exactly one --append and never
    // --append-verify. upstream: options.c:3700-3703 server_options().
    let config = ClientConfig::builder().append(true).build();
    let args = build_sender_args(&config);
    let count = args.iter().filter(|a| *a == "--append").count();
    assert_eq!(
        count, 1,
        "plain --append should emit one --append: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--append-verify"),
        "must not forward --append-verify to the server: {args:?}"
    );
}

#[test]
fn append_verify_emits_doubled_append() {
    // --append-verify (append_mode == 2) is encoded on the wire as two bare
    // --append flags, never --append-verify. The server's OPT_APPEND increments
    // append_mode on am_server, so the second flag is what selects verify mode.
    // upstream: options.c:3700-3703 server_options() + options.c:2126-2131.
    let config = ClientConfig::builder().append_verify(true).build();
    let args = build_sender_args(&config);
    let count = args.iter().filter(|a| *a == "--append").count();
    assert_eq!(
        count, 2,
        "append_verify should emit two --append flags: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--append-verify"),
        "must not forward --append-verify to the server: {args:?}"
    );
}

#[test]
fn includes_copy_unsafe_links_long_arg() {
    let config = ClientConfig::builder().copy_unsafe_links(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--copy-unsafe-links"),
        "expected --copy-unsafe-links in args: {args:?}"
    );
}

#[test]
fn includes_safe_links_long_arg() {
    let config = ClientConfig::builder().safe_links(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--safe-links"),
        "expected --safe-links in args: {args:?}"
    );
}

/// upstream: `--munge-links` never appears in `server_options()` (options.c) -
/// it is applied locally where the symlink is written and is gated on
/// `!am_daemon` (options.c:2851), so the remote is never told about it.
#[test]
fn omits_munge_links_long_arg() {
    let config = ClientConfig::builder().munge_links(true).build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--munge-links"),
        "--munge-links must not be forwarded to the remote: {args:?}"
    );
}

/// upstream: options.c:3641 - `--insecure-links` is deliberately absent from
/// `server_options()`. It is a LOCAL-ONLY opt-out: a peer that received it
/// could relax its own confinement on the client's say-so, which is exactly
/// what the daemon's hard refusal (options.c:1152) exists to prevent. A
/// forwarding leak is therefore the security-relevant failure here, so it is
/// pinned on BOTH roles and in BOTH the set and the unset state.
#[test]
fn never_forwards_insecure_links_to_the_remote() {
    for set in [false, true] {
        let config = ClientConfig::builder().insecure_links(set).build();
        for (role, args) in [
            ("sender", build_sender_args(&config)),
            ("receiver", build_receiver_args(&config)),
        ] {
            assert!(
                !args.iter().any(|a| a.contains("insecure-links")),
                "--insecure-links (set={set}) must never reach the {role} argv: {args:?}"
            );
        }
    }
}

/// upstream: `confine_root` is a local global consulted by `confinement_root()`
/// (syscall.c:183-191) and never appears in `server_options()`. A daemon
/// ignores a peer-supplied one outright (options.c:2865-2866), and a restricted
/// shell wrapper - not rsync - is what appends `--confine-root=DIR` to a server
/// argv, so the client forwarding it would be a second, unaudited source.
#[test]
fn never_forwards_confine_root_to_the_remote() {
    let config = ClientConfig::builder()
        .confine_root(Some(std::path::PathBuf::from("/srv/restricted")))
        .build();
    for (role, args) in [
        ("sender", build_sender_args(&config)),
        ("receiver", build_receiver_args(&config)),
    ] {
        assert!(
            !args.iter().any(|a| a.contains("confine-root")),
            "--confine-root must never reach the {role} argv: {args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains("/srv/restricted")),
            "the confinement root must not leak as an operand on the {role} argv: {args:?}"
        );
    }
}

/// upstream: options.c:3441-3442 - `--ignore-times` is emitted as the compact
/// `I` letter in the flag string, never as a long-form `--ignore-times` arg.
/// The long form leaks onto the remote server's positional path list
/// (`link_stat "--ignore-times" failed`), so the compact letter is required.
#[test]
fn ignore_times_rides_compact_flag_not_long_arg() {
    let config = ClientConfig::builder().ignore_times(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter()
            .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains('I')),
        "expected 'I' in the compact flag string: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--ignore-times"),
        "must not emit long-form --ignore-times: {args:?}"
    );
}

#[test]
fn includes_ignore_existing_long_arg() {
    let config = ClientConfig::builder().ignore_existing(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--ignore-existing"),
        "expected --ignore-existing in args: {args:?}"
    );
}

#[test]
fn includes_existing_only_long_arg() {
    let config = ClientConfig::builder().existing_only(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--existing"),
        "expected --existing in args: {args:?}"
    );
}

#[test]
fn includes_omit_dir_times_compact_flag() {
    // upstream: options.c:3441-3442 - omit_dir_times rides the compact flag
    // string as 'O' inside the am_sender block, not as a standalone long arg.
    let config = ClientConfig::builder().omit_dir_times(true).build();
    let args = build_sender_args(&config);
    let flags = transfer_flags_portion(find_flag_string(&args));
    assert!(
        flags.contains('O'),
        "expected 'O' (omit-dir-times) in compact flags {flags:?}: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--omit-dir-times"),
        "omit-dir-times must not appear as a long arg: {args:?}"
    );
}

#[test]
fn includes_omit_link_times_compact_flag() {
    // upstream: options.c:3378-3379 - omit_link_times rides the compact flag
    // string as 'J' inside the am_sender block, not as a standalone long arg.
    let config = ClientConfig::builder().omit_link_times(true).build();
    let args = build_sender_args(&config);
    let flags = transfer_flags_portion(find_flag_string(&args));
    assert!(
        flags.contains('J'),
        "expected 'J' (omit-link-times) in compact flags {flags:?}: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--omit-link-times"),
        "omit-link-times must not appear as a long arg: {args:?}"
    );
}

#[test]
fn includes_compare_dest_long_arg() {
    let config = ClientConfig::builder()
        .compare_destination("/tmp/compare")
        .build();
    let args = build_sender_args(&config);
    assert!(
        has_split_arg(&args, "--compare-dest", "/tmp/compare"),
        "expected --compare-dest /tmp/compare in args: {args:?}"
    );
}

#[test]
fn includes_copy_dest_long_arg() {
    let config = ClientConfig::builder()
        .copy_destination("/tmp/copy")
        .build();
    let args = build_sender_args(&config);
    assert!(
        has_split_arg(&args, "--copy-dest", "/tmp/copy"),
        "expected --copy-dest /tmp/copy in args: {args:?}"
    );
}

#[test]
fn includes_write_devices_long_arg() {
    let config = ClientConfig::builder().write_devices(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--write-devices"),
        "expected --write-devices in args: {args:?}"
    );
}

#[test]
fn includes_open_noatime_long_arg() {
    let config = ClientConfig::builder().open_noatime(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--open-noatime"),
        "expected --open-noatime in args: {args:?}"
    );
}

#[test]
fn includes_preallocate_long_arg() {
    let config = ClientConfig::builder().preallocate(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--preallocate"),
        "expected --preallocate in args: {args:?}"
    );
}

#[test]
fn custom_rsync_path_used_as_program_name() {
    let config = ClientConfig::builder()
        .set_rsync_path("/opt/rsync/bin/rsync")
        .build();
    let args = build_sender_args(&config);
    assert_eq!(
        args[0], "/opt/rsync/bin/rsync",
        "first arg should be custom rsync path"
    );
}

#[test]
fn default_rsync_path_is_rsync() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert_eq!(args[0], "rsync", "default program name should be 'rsync'");
}

#[test]
fn capability_string_embedded_in_sender_flag_string() {
    // upstream: options.c:3458 - capability suffix is embedded in the compact
    // flag string, not sent as a separate argument.
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    let expected_suffix = build_capability_string_suffix(true);
    let flag_str = find_flag_string(&args);
    assert!(
        flag_str.ends_with(&expected_suffix),
        "expected capability suffix '{expected_suffix}' embedded in flag string '{flag_str}'"
    );
    // Must NOT appear as a standalone `-e.xxx` argument.
    let standalone = format!("-{expected_suffix}");
    assert!(
        !args.iter().any(|a| a == &standalone),
        "capability string must not be a separate argument: {args:?}"
    );
}

#[test]
fn capability_string_embedded_in_receiver_flag_string() {
    // upstream: options.c:3458 - capability suffix is embedded in the compact
    // flag string, not sent as a separate argument.
    // Pulling clients advertise 'i' by default under upstream's conditions
    // (compat.c:167-185, options.c:3788).
    let config = ClientConfig::builder().build();
    let args = build_receiver_args(&config);
    let expected_suffix = build_capability_string_suffix(true);
    let flag_str = find_flag_string(&args);
    assert!(
        flag_str.ends_with(&expected_suffix),
        "expected capability suffix '{expected_suffix}' embedded in flag string '{flag_str}'"
    );
    let standalone = format!("-{expected_suffix}");
    assert!(
        !args.iter().any(|a| a == &standalone),
        "capability string must not be a separate argument: {args:?}"
    );
}

#[test]
fn dot_placeholder_precedes_remote_path_in_sender() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    let dot_idx = args.iter().position(|a| a == ".").unwrap();
    let path_idx = args.iter().position(|a| a == "/path").unwrap();
    assert_eq!(
        path_idx,
        dot_idx + 1,
        "remote path should immediately follow '.' placeholder"
    );
}

#[test]
fn dot_placeholder_precedes_remote_path_in_receiver() {
    let config = ClientConfig::builder().build();
    let args = build_receiver_args(&config);
    let dot_idx = args.iter().position(|a| a == ".").unwrap();
    let path_idx = args.iter().position(|a| a == "/path").unwrap();
    assert_eq!(
        path_idx,
        dot_idx + 1,
        "remote path should immediately follow '.' placeholder"
    );
}

#[test]
fn build_with_multiple_paths() {
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args: Vec<String> = builder
        .build_with_paths(&[
            std::ffi::OsStr::new("/src1"),
            std::ffi::OsStr::new("/src2"),
            std::ffi::OsStr::new("/src3"),
        ])
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    let dot_idx = args.iter().position(|a| a == ".").unwrap();
    assert_eq!(args[dot_idx + 1], "/src1");
    assert_eq!(args[dot_idx + 2], "/src2");
    assert_eq!(args[dot_idx + 3], "/src3");
}

#[test]
fn receiver_flag_string_matches_sender_for_same_config() {
    let config = ClientConfig::builder()
        .recursive(true)
        .links(true)
        .times(true)
        .compress(true)
        .build();

    let s_flags = sender_flag_string(&config);
    let r_flags = receiver_flag_string(&config);
    assert_eq!(
        s_flags, r_flags,
        "flag strings should be identical for sender and receiver with same config"
    );
}

#[test]
fn only_one_delete_mode_emitted() {
    let config = ClientConfig::builder().delete_before(true).build();
    let args = build_sender_args(&config);
    let delete_args: Vec<&String> = args.iter().filter(|a| a.starts_with("--delete-")).collect();
    assert_eq!(
        delete_args.len(),
        1,
        "only one --delete-* arg should be emitted, got: {delete_args:?}"
    );
    assert_eq!(delete_args[0], "--delete-before");
}

#[test]
fn delete_during_emits_only_during() {
    let config = ClientConfig::builder().delete_during().build();
    let args = build_sender_args(&config);
    let delete_args: Vec<&String> = args.iter().filter(|a| a.starts_with("--delete-")).collect();
    assert_eq!(delete_args.len(), 1);
    assert_eq!(delete_args[0], "--delete-during");
}

#[test]
fn delete_delay_emits_only_delay() {
    let config = ClientConfig::builder().delete_delay(true).build();
    let args = build_sender_args(&config);
    let delete_args: Vec<&String> = args
        .iter()
        .filter(|a| a.starts_with("--delete-") && !a.starts_with("--delete-excluded"))
        .collect();
    assert_eq!(delete_args.len(), 1);
    assert_eq!(delete_args[0], "--delete-delay");
}

#[test]
fn compress_with_level_emits_both_flag_and_level() {
    let config = ClientConfig::builder()
        .compress(true)
        .compression_level(Some(compress::zlib::CompressionLevel::Best))
        .build();
    let flags = sender_flag_string(&config);
    assert!(
        flags.contains('z'),
        "expected 'z' flag for compress: {flags}"
    );
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--compress-level=9"),
        "expected --compress-level=9 in args: {args:?}"
    );
}

// upstream: options.c:3622-3630 - `if (partial_dir && am_sender) { --partial-dir
// ... } else if (keep_partial && am_sender) --partial`. With --partial-dir set,
// the else-if is not taken: --partial-dir is emitted and bare --partial is NOT,
// and there is never a compact 'P'.
#[test]
fn partial_dir_emits_partial_dir_not_compact_p_nor_bare_partial() {
    let config = ClientConfig::builder()
        .partial_directory(Some(".rsync-partial"))
        .build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('P'),
        "partial-dir must not pack compact 'P': {flags}"
    );
    let args = build_sender_args(&config);
    assert!(
        has_split_arg(&args, "--partial-dir", ".rsync-partial"),
        "expected --partial-dir .rsync-partial: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--partial"),
        "bare --partial must not be emitted when --partial-dir is set: {args:?}"
    );
}

#[test]
fn backup_without_dir_or_suffix_emits_only_b_short_flag() {
    let config = ClientConfig::builder().backup(true).build();
    let args = build_sender_args(&config);
    // upstream: options.c:3360-3361 - bare `--backup` is `b` in the compact
    // flag string, not a standalone long arg.
    let flag_string = find_flag_string(&args);
    assert!(
        transfer_flags_portion(flag_string).contains('b'),
        "expected 'b' in transfer flags portion: {flag_string}"
    );
    assert!(!args.iter().any(|a| a == "--backup"));
    assert!(!names_option(&args, "--backup-dir"));
    assert!(!names_option(&args, "--suffix"));
}

#[test]
fn omits_compress_flag_when_disabled() {
    let config = ClientConfig::builder().build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('z'),
        "should not contain 'z' when compress is off: {flags}"
    );
}

#[test]
fn omits_recursive_flag_when_explicitly_disabled() {
    let config = ClientConfig::builder().recursive(false).build();
    let flags = sender_flag_string(&config);
    assert!(
        !flags.contains('r'),
        "should not contain 'r' when recursive=false: {flags}"
    );
}

#[test]
fn omits_delete_long_args_when_disabled() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--delete")),
        "should not emit --delete-* when delete is disabled: {args:?}"
    );
}

#[test]
fn omits_timeout_when_default() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--timeout=")),
        "should not emit --timeout= when default: {args:?}"
    );
}

#[test]
fn omits_bwlimit_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--bwlimit=")),
        "should not emit --bwlimit= when none: {args:?}"
    );
}

#[test]
fn omits_block_size_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("-B") || a.starts_with("--block-size")),
        "should not emit a block-size token when none: {args:?}"
    );
}

#[test]
fn omits_max_delete_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--max-delete=")),
        "should not emit --max-delete= when none: {args:?}"
    );
}

#[test]
fn omits_max_size_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--max-size=")),
        "should not emit --max-size= when none: {args:?}"
    );
}

#[test]
fn omits_min_size_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--min-size=")),
        "should not emit --min-size= when none: {args:?}"
    );
}

#[test]
fn omits_modify_window_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--modify-window=")),
        "should not emit --modify-window= when none: {args:?}"
    );
}

#[test]
fn omits_compress_level_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--compress-level=")),
        "should not emit --compress-level= when none: {args:?}"
    );
}

#[test]
fn omits_checksum_choice_when_auto() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--checksum-choice=")),
        "should not emit --checksum-choice= when auto: {args:?}"
    );
}

#[test]
fn omits_partial_dir_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !names_option(&args, "--partial-dir"),
        "should not emit --partial-dir when none: {args:?}"
    );
}

#[test]
fn omits_temp_dir_when_none() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !names_option(&args, "--temp-dir"),
        "should not emit --temp-dir when none: {args:?}"
    );
}

#[test]
fn omits_backup_args_when_disabled() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--backup"),
        "should not emit --backup when disabled: {args:?}"
    );
    let flag_string = find_flag_string(&args);
    assert!(
        !transfer_flags_portion(flag_string).contains('b'),
        "should not contain 'b' in transfer flags when disabled: {flag_string}"
    );
}

#[test]
fn omits_reference_dirs_when_empty() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !["--compare-dest", "--copy-dest", "--link-dest"]
            .iter()
            .any(|opt| names_option(&args, opt)),
        "should not emit reference dir args when empty: {args:?}"
    );
}

#[test]
fn all_flags_enabled_produces_valid_invocation() {
    use crate::client::config::{BandwidthLimit, StrongChecksumChoice};
    use std::num::{NonZeroU32, NonZeroU64};

    let choice = StrongChecksumChoice::parse("md5").unwrap();
    let config = ClientConfig::builder()
        // Short flags
        .links(true)
        .copy_links(true)
        .copy_dirlinks(true)
        .keep_dirlinks(true)
        .owner(true)
        .group(true)
        .devices(true)
        .specials(true)
        .times(true)
        .atimes(1)
        .permissions(true)
        .executability(true)
        .recursive(true)
        .compress(true)
        .checksum(true)
        .hard_links(true)
        .acls(true)
        .xattrs(1)
        .numeric_ids(true)
        .trust_sender(true)
        .checksum_seed(Some(42))
        .dry_run(true)
        .delete_before(true)
        .whole_file(true)
        .sparse(true)
        .fuzzy(true)
        .one_file_system(2)
        .relative_paths(true)
        .partial(true)
        .update(true)
        .crtimes(true)
        .prune_empty_dirs(true)
        .verbosity(2)
        // Long-form args
        .ignore_errors(true)
        .fsync(true)
        .delete_excluded(true)
        .force_replacements(true)
        .max_delete(Some(50))
        .max_file_size(Some(1000000))
        .min_file_size(Some(100))
        .modify_window(Some(1))
        .compression_level(Some(compress::zlib::CompressionLevel::Best))
        .compression_algorithm(CompressionAlgorithm::Zlib)
        .checksum_choice(choice)
        .block_size_override(Some(NonZeroU32::new(4096).unwrap()))
        .timeout(TransferTimeout::Seconds(NonZeroU64::new(60).unwrap()))
        .bandwidth_limit(Some(BandwidthLimit::from_bytes_per_second(
            NonZeroU64::new(1024).unwrap(),
        )))
        .partial_directory(Some(".partial"))
        .temp_directory(Some("/tmp/rsync"))
        .inplace(true)
        .copy_unsafe_links(true)
        .safe_links(true)
        .munge_links(true)
        .size_only(true)
        .ignore_times(true)
        .ignore_existing(true)
        .existing_only(true)
        .remove_source_files(true)
        .implied_dirs(false)
        .fake_super(true)
        .omit_dir_times(true)
        .omit_link_times(true)
        .delay_updates(true)
        .backup(true)
        .backup_directory(Some("/backup"))
        .backup_suffix(Some(".bak"))
        .link_destination("/prev")
        .compare_destination("/cmp")
        .copy_destination("/cpd")
        .copy_devices(true)
        .write_devices(true)
        .open_noatime(true)
        .preallocate(true)
        .stop_at(Some(
            SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(525960),
        ))
        .set_rsync_path("/custom/rsync")
        .inc_recursive_send(true)
        .build();

    let args = build_sender_args(&config);

    // Structural layout: program name, --server, flags, capability, dot, path
    assert_eq!(args[0], "/custom/rsync");
    assert_eq!(args[1], "--server");

    assert!(args.contains(&"--ignore-errors".to_owned()));
    assert!(args.contains(&"--fsync".to_owned()));

    let full_flags = find_flag_string(&args);
    let flags = transfer_flags_portion(full_flags);
    // upstream: options.c:3385-3390 - copy_links ('L') and copy_dirlinks ('k')
    // are receiver-branch compact letters, so a Sender (push) invocation like
    // this one does NOT emit them. keep_dirlinks ('K') is sender-branch and is
    // present.
    for (ch, name) in [
        ('l', "links"),
        ('K', "keep_dirlinks"),
        ('o', "owner"),
        ('g', "group"),
        ('D', "devices/specials"),
        ('t', "times"),
        ('U', "atimes"),
        ('p', "permissions"),
        // upstream: options.c:3422-3423 - 'E' is only sent when preserve_perms
        // is false (else-if), so it is absent when 'p' is also set.
        ('r', "recursive"),
        ('z', "compress"),
        ('c', "checksum"),
        // upstream: options.c:3506-3507 - ignore_times rides as compact 'I'.
        ('I', "ignore_times"),
        ('H', "hard_links"),
        ('n', "dry_run"),
        ('W', "whole_file"),
        ('S', "sparse"),
        ('y', "fuzzy"),
        ('R', "relative_paths"),
        // upstream: options.c has no compact 'P' letter; --partial rides
        // long-form (and here --partial-dir is set, so neither is emitted).
        ('b', "backup"),
        ('u', "update"),
        ('N', "crtimes"),
        ('m', "prune_empty_dirs"),
        // upstream: options.c:3376-3379 - omit_dir_times ('O') and
        // omit_link_times ('J') ride in the compact flag string inside the
        // am_sender block, never as standalone long args.
        ('O', "omit_dir_times"),
        ('J', "omit_link_times"),
    ] {
        assert!(
            flags.contains(ch),
            "all-flags test: missing '{ch}' ({name}) in flags: {flags}"
        );
    }

    let x_count = flags.chars().filter(|c| *c == 'x').count();
    assert_eq!(x_count, 2, "expected 2 'x' flags for one_file_system=2");

    let v_count = flags.chars().filter(|c| *c == 'v').count();
    assert_eq!(v_count, 2, "expected 2 'v' flags for verbosity=2");

    let expected_long_args = [
        "--delete-before",
        "--delete-excluded",
        "--force",
        "--numeric-ids",
        "--checksum-seed=42",
        "--max-delete=50",
        "--max-size=1000000",
        "--min-size=100",
        "--modify-window=1",
        "--compress-level=9",
        "--timeout=60",
        "--inplace",
        "--copy-unsafe-links",
        "--safe-links",
        "--size-only",
        "--ignore-existing",
        "--existing",
        "--remove-source-files",
        "--no-implied-dirs",
        "--delay-updates",
        "--write-devices",
        "--open-noatime",
        "--preallocate",
    ];

    for expected in expected_long_args {
        assert!(
            args.iter().any(|a| a == expected),
            "all-flags test: missing {expected} in args: {args:?}"
        );
    }

    // upstream: options.c:3517-3521 - block_size forwards as the SHORT `-B%u` token.
    assert!(
        args.iter().any(|a| a == "-B4096"),
        "all-flags test: missing -B4096 in args: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("--block-size")),
        "all-flags test: must not emit the non-upstream long --block-size spelling: {args:?}"
    );

    // upstream: `--munge-links` is absent from server_options() entirely - it is
    // applied locally where the symlink is written (options.c:2851, gated on
    // !am_daemon), so it must never reach the remote.
    assert!(
        !args.iter().any(|a| a == "--munge-links"),
        "all-flags test: --munge-links must not be forwarded to the remote: {args:?}"
    );

    // upstream: options.c:3555,3588-3589 - the super flag is forwarded only in
    // the am_sender branch (to a remote receiver), so a remote-sender (pull)
    // invocation never carries --fake-super even with fake_super(true).
    assert!(
        !args.iter().any(|a| a == "--fake-super"),
        "all-flags test: --fake-super must not be forwarded to a remote sender: {args:?}"
    );

    // upstream: options.c:3736 - `if (copy_devices && !am_sender)`. This is a
    // push (client is the sender), so --copy-devices is a pull-only flag and
    // must not appear even with copy_devices(true).
    assert!(
        !args.iter().any(|a| a == "--copy-devices"),
        "all-flags test: --copy-devices must not be forwarded on a push: {args:?}"
    );

    // upstream: options.c:3550-3551 - explicit zlib is sent as --old-compress
    assert!(
        args.iter().any(|a| a == "--old-compress"),
        "all-flags test: expected --old-compress for explicit zlib: {args:?}"
    );

    for prefix in ["--checksum-choice=", "--bwlimit=", "--suffix="] {
        assert!(
            args.iter().any(|a| a.starts_with(prefix)),
            "all-flags test: missing arg with prefix {prefix} in args: {args:?}"
        );
    }
    for (opt, value) in [
        ("--partial-dir", ".partial"),
        ("--temp-dir", "/tmp/rsync"),
        ("--backup-dir", "/backup"),
        ("--link-dest", "/prev"),
        ("--compare-dest", "/cmp"),
        ("--copy-dest", "/cpd"),
    ] {
        assert!(
            has_split_arg(&args, opt, value),
            "all-flags test: missing split {opt} {value} in args: {args:?}"
        );
    }

    // upstream: options.c:3458 - capability suffix is embedded in flag string.
    let expected_suffix = build_capability_string_suffix(true);
    let flag_str = find_flag_string(&args);
    assert!(
        flag_str.ends_with(&expected_suffix),
        "all-flags test: capability suffix '{expected_suffix}' must be in flag string '{flag_str}'"
    );
    assert!(args.contains(&".".to_owned()));
    assert!(args.contains(&"/path".to_owned()));
}

#[test]
fn local_absolute_path_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("/tmp/foo")));
}

#[test]
fn local_relative_path_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("./relative/path")));
}

#[test]
fn local_bare_filename_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("file.txt")));
}

#[test]
fn local_path_with_colon_after_slash_is_not_remote() {
    // Colon appears after a slash, so the before-colon part contains '/'.
    // upstream: main.c - only treat as remote if no slash before colon.
    assert!(!operand_is_remote(std::ffi::OsStr::new("/foo:bar")));
}

#[test]
fn local_path_with_colon_after_backslash_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("dir\\sub:file")));
}

#[test]
fn local_path_nested_colon_after_slash_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("/a/b/c:d")));
}

#[test]
fn local_dot_path_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new(".")));
}

#[test]
fn local_parent_path_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("..")));
}

#[cfg(windows)]
#[test]
fn windows_drive_letter_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new(
        "C:\\Windows\\path"
    )));
}

#[cfg(windows)]
#[test]
fn windows_drive_letter_forward_slash_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("D:/Users/test")));
}

#[cfg(not(windows))]
#[test]
fn single_letter_colon_on_unix_is_remote() {
    // On Unix, "C:" looks like host:path with empty path - treated as remote.
    // Only Windows has the drive letter exemption.
    assert!(operand_is_remote(std::ffi::OsStr::new("C:")));
}

#[test]
fn rsync_url_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new(
        "rsync://host/module/path"
    )));
}

#[test]
fn rsync_url_with_user_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new(
        "rsync://user@host/module"
    )));
}

#[test]
fn rsync_url_bare_host_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("rsync://host")));
}

#[test]
fn ssh_url_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("ssh://host/path")));
}

#[test]
fn ssh_url_with_user_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new(
        "ssh://user@host/path"
    )));
}

#[test]
fn ssh_url_with_port_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new(
        "ssh://user@host:22/path"
    )));
}

#[test]
fn ssh_url_bare_host_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("ssh://host")));
}

#[test]
fn host_colon_path_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("host:path")));
}

#[test]
fn user_at_host_colon_path_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("user@host:path")));
}

#[test]
fn host_colon_empty_path_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("host:")));
}

#[test]
fn ip_colon_path_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("192.168.1.1:/data")));
}

#[test]
fn host_double_colon_module_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("host::module")));
}

#[test]
fn user_at_host_double_colon_module_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new("user@host::module")));
}

#[test]
fn host_double_colon_module_path_is_remote() {
    assert!(operand_is_remote(std::ffi::OsStr::new(
        "host::module/subdir"
    )));
}

#[test]
fn empty_string_is_not_remote() {
    assert!(!operand_is_remote(std::ffi::OsStr::new("")));
}

#[test]
fn http_url_is_not_classified_as_ssh() {
    // "http://foo" has a colon, but the before-colon part ("http") contains
    // no '/' or '\', so it is treated as host:path (remote).
    // This matches upstream rsync behavior - http:// is not special-cased.
    assert!(operand_is_remote(std::ffi::OsStr::new("http://foo")));
}

#[test]
fn ftp_url_is_not_special_cased() {
    // Same as http:// - upstream rsync treats any host:path as remote.
    assert!(operand_is_remote(std::ffi::OsStr::new("ftp://foo")));
}

#[test]
fn uppercase_ssh_url_is_not_recognized() {
    // Only lowercase "ssh://" triggers the URL check. Uppercase "SSH://"
    // falls through to the colon-based check where "SSH" has no '/' or '\'
    // before the colon, so it is treated as host:path (remote) anyway.
    assert!(operand_is_remote(std::ffi::OsStr::new("SSH://host/path")));
}

#[test]
fn uppercase_rsync_url_is_not_recognized_as_url() {
    // "RSYNC://host" - "RSYNC" has no slash before colon, treated as remote.
    assert!(operand_is_remote(std::ffi::OsStr::new("RSYNC://host")));
}

#[test]
fn path_with_only_colons_double_is_remote() {
    // "::" contains double-colon, so it is treated as remote daemon syntax.
    assert!(operand_is_remote(std::ffi::OsStr::new("::")));
}

#[test]
fn path_with_single_colon_only_is_remote() {
    // ":" has a colon with empty before and after parts. Empty before has no
    // '/' or '\', so it falls through to remote classification.
    assert!(operand_is_remote(std::ffi::OsStr::new(":")));
}

#[test]
fn local_to_ssh_url_is_push() {
    let sources = vec![OsString::from("/tmp/data")];
    let dest = OsString::from("ssh://user@host/remote/path");
    let spec = determine_transfer_role(&sources, &dest).unwrap();
    assert_eq!(spec.role(), RemoteRole::Sender);
    match spec {
        TransferSpec::Push {
            local_sources,
            remote_dest,
        } => {
            assert_eq!(local_sources, vec!["/tmp/data"]);
            assert_eq!(remote_dest, "ssh://user@host/remote/path");
        }
        TransferSpec::Pull { .. } => panic!("expected Push for local -> ssh:// transfer"),
    }
}

#[test]
fn ssh_url_to_local_is_pull() {
    let sources = vec![OsString::from("ssh://host/remote/file")];
    let dest = OsString::from("/tmp/local");
    let spec = determine_transfer_role(&sources, &dest).unwrap();
    assert_eq!(spec.role(), RemoteRole::Receiver);
}

#[test]
fn rsync_url_to_local_is_pull() {
    let sources = vec![OsString::from("rsync://host/module/file")];
    let dest = OsString::from("./local_dir");
    let spec = determine_transfer_role(&sources, &dest).unwrap();
    assert_eq!(spec.role(), RemoteRole::Receiver);
}

#[test]
fn local_path_with_colon_after_slash_is_local_in_transfer() {
    // Both operands are local (colon after slash is not remote).
    let sources = vec![OsString::from("/data:backup/files")];
    let dest = OsString::from("/tmp/dest");
    let result = determine_transfer_role(&sources, &dest);
    assert!(
        result.is_err(),
        "two local operands should produce 'no remote operand' error"
    );
}

#[test]
fn daemon_double_colon_to_local_is_pull() {
    let sources = vec![OsString::from("host::module/path")];
    let dest = OsString::from("/tmp/local");
    let spec = determine_transfer_role(&sources, &dest).unwrap();
    assert_eq!(spec.role(), RemoteRole::Receiver);
}

// --iconv server-arg forwarding tests.
// upstream: options.c:3463-3472 - the post-comma half of iconv_opt is
// forwarded; without a comma the whole spec is forwarded; --iconv=- and the
// default forward nothing because options.c:2516-2518 nulls iconv_opt.

#[test]
fn iconv_unspecified_omits_iconv_arg() {
    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("--iconv")),
        "default config must not forward --iconv: {args:?}"
    );
}

#[test]
fn iconv_disabled_omits_iconv_arg() {
    let config = ClientConfig::builder()
        .iconv(IconvSetting::Disabled)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("--iconv")),
        "Disabled iconv must not forward --iconv: {args:?}"
    );
}

#[test]
fn iconv_locale_default_forwards_dot() {
    let config = ClientConfig::builder()
        .iconv(IconvSetting::LocaleDefault)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        args.iter().any(|a| a == "--iconv=."),
        "LocaleDefault must forward --iconv=.: {args:?}"
    );
}

#[test]
fn iconv_explicit_pair_forwards_only_remote_half() {
    // upstream: options.c:3465-3469 - `set = strchr(iconv_opt, ','); if (set)
    // set++;` so only the post-comma half (the remote charset) reaches the
    // server. The local charset stays on the client side.
    let config = ClientConfig::builder()
        .iconv(IconvSetting::Explicit {
            local: "UTF-8".to_owned(),
            remote: Some("ISO-8859-1".to_owned()),
        })
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        args.iter().any(|a| a == "--iconv=ISO-8859-1"),
        "Explicit pair must forward only the remote half: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--iconv=UTF-8,ISO-8859-1"),
        "Explicit pair must not forward the swapped pair: {args:?}"
    );
}

#[test]
fn iconv_explicit_single_forwards_whole_spec() {
    // upstream: options.c:3468-3469 - `else set = iconv_opt;` so when there
    // is no comma the entire spec is forwarded as the remote charset.
    let config = ClientConfig::builder()
        .iconv(IconvSetting::Explicit {
            local: "UTF-8".to_owned(),
            remote: None,
        })
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        args.iter().any(|a| a == "--iconv=UTF-8"),
        "Explicit single must forward the whole spec: {args:?}"
    );
}

// Shell-escaping of filename arguments (safe_arg)
// upstream: options.c:safe_arg(NULL, path) backslash-escapes SHELL_CHARS in
// filename args when protect_args is off. These tests verify that oc-rsync
// produces the same escaping, matching the lsh.sh `eval "$@"` contract.

use super::super::safe_arg::filename_arg;

/// `&str` test wrappers around the byte-native escape helpers.
fn shell_safe(arg: &str) -> OsString {
    filename_arg(std::ffi::OsStr::new(arg), false)
}
fn shell_safe_tilde(arg: &str, escape_leading_tilde: bool) -> OsString {
    filename_arg(std::ffi::OsStr::new(arg), escape_leading_tilde)
}

#[test]
fn shell_safe_simple_path_unchanged() {
    assert_eq!(shell_safe("/simple/path"), "/simple/path");
}

/// A newline in a filename argument must be backslash-escaped, so the remote
/// shell's `eval "$@"` sees one literal token instead of a command terminator
/// followed by a second command.
///
/// upstream: options.c:3248 `SHELL_CHARS` includes `\n` and `\r`. oc's set was
/// a byte-exact port of 3.4.4's, which has neither, so `needs_escaping` was
/// false and the raw newline reached the argv verbatim.
#[test]
fn shell_safe_escapes_newline_and_carriage_return() {
    // The injection shape: everything after the newline would run as its own
    // command if the newline survived unescaped.
    assert_eq!(shell_safe("/tmp/a\ntouch pwned"), "/tmp/a\\\ntouch\\ pwned");
    assert_eq!(shell_safe("/tmp/a\rb"), "/tmp/a\\\rb");
}

/// Non-vacuity companion for `shell_safe_escapes_newline_and_carriage_return`:
/// a name carrying no metacharacter at all must still pass through untouched,
/// so the test above cannot pass merely because escaping became unconditional.
#[test]
fn shell_safe_leaves_a_metacharacter_free_name_alone() {
    assert_eq!(shell_safe("/tmp/plain-name.txt"), "/tmp/plain-name.txt");
}

/// A non-UTF-8 operand round-trips byte-identically through
/// `determine_transfer_role` -> `filename_arg`: the raw path byte
/// (`0xFF`, a legal Unix filename byte rsync carries as `char*`) survives, and
/// the ASCII shell metacharacter beside it is still escaped. Fails pre-fix,
/// where the operand was lossily decoded to U+FFFD before escaping ran.
#[cfg(unix)]
#[test]
fn shell_safe_preserves_non_utf8_operand_bytes() {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    // Operand `host:/a<FF>b)c` as it arrives from argv.
    let mut operand = b"host:/a".to_vec();
    operand.push(0xFF);
    operand.extend_from_slice(b"b)c");
    let sources = [OsString::from_vec(operand)];
    let dest = OsString::from("/local/dest");

    let spec = determine_transfer_role(&sources, &dest).unwrap();
    let TransferSpec::Pull { remote_sources, .. } = spec else {
        panic!("expected a pull");
    };
    let RemoteOperands::Single(operand) = remote_sources else {
        panic!("expected a single source");
    };

    let parsed = rsync_io::ssh::parse_ssh_operand(&operand).unwrap();
    let escaped = filename_arg(parsed.path(), false);

    // `)` is escaped; the raw 0xFF byte is preserved verbatim.
    let mut expected = b"/a".to_vec();
    expected.push(0xFF);
    expected.extend_from_slice(b"b\\)c");
    assert_eq!(escaped.as_bytes(), &expected[..]);
}

#[test]
fn shell_safe_escapes_parentheses() {
    // upstream: SHELL_CHARS includes '(' and ')'
    assert_eq!(
        shell_safe("/dir/A weird)name/file"),
        "/dir/A\\ weird\\)name/file"
    );
}

#[test]
fn shell_safe_escapes_spaces() {
    assert_eq!(shell_safe("/dir/has space/file"), "/dir/has\\ space/file");
}

#[test]
fn shell_safe_escapes_shell_metacharacters() {
    assert_eq!(shell_safe("a&b"), "a\\&b");
    assert_eq!(shell_safe("a;b"), "a\\;b");
    assert_eq!(shell_safe("a|b"), "a\\|b");
    assert_eq!(shell_safe("a<b"), "a\\<b");
    assert_eq!(shell_safe("a>b"), "a\\>b");
    assert_eq!(shell_safe("a{b}"), "a\\{b\\}");
    assert_eq!(shell_safe("a\"b"), "a\\\"b");
    assert_eq!(shell_safe("a'b"), "a\\'b");
    assert_eq!(shell_safe("a`b"), "a\\`b");
    assert_eq!(shell_safe("a#b"), "a\\#b");
    assert_eq!(shell_safe("a$b"), "a\\$b");
    assert_eq!(shell_safe("a!b"), "a\\!b");
}

#[test]
fn shell_safe_escapes_tab() {
    assert_eq!(shell_safe("a\tb"), "a\\\tb");
}

#[test]
fn shell_safe_leading_dash_gets_dot_slash() {
    // upstream: safe_arg prepends "./" to prevent option interpretation
    assert_eq!(shell_safe("-file"), "./-file");
}

#[test]
fn shell_safe_leading_tilde_unescaped_when_not_requested() {
    // The plain wrapper - and a push, where escape_leading_tilde is false -
    // leaves a leading ~ untouched, matching upstream which lets the remote
    // expand ~ on the destination.
    assert_eq!(shell_safe("~foo"), "~foo");
    assert_eq!(shell_safe_tilde("~foo", false), "~foo");
}

#[test]
fn shell_safe_leading_tilde_escaped_when_requested() {
    // upstream: options.c:3260-3265 / :3297-3298 - on a pull the leading ~ of a
    // bare-name source path is backslash-escaped to \~foo so the remote shell
    // does not tilde-expand a path literally named ~foo.
    assert_eq!(shell_safe_tilde("~foo", true), "\\~foo");
}

#[test]
fn shell_safe_tilde_escape_only_affects_leading_tilde() {
    // A ~ that is not the first character is ordinary (not a SHELL_CHARS
    // member) and is left as-is even when tilde escaping is requested.
    assert_eq!(shell_safe_tilde("a~b", true), "a~b");
}

#[test]
fn shell_safe_backslash_not_before_wildcard_is_escaped() {
    // upstream: backslash is escaped unless followed by a wildcard char
    assert_eq!(shell_safe("a\\b"), "a\\\\b");
}

#[test]
fn shell_safe_backslash_before_wildcard_is_preserved() {
    // upstream: backslash before wildcard chars (*?[]) is NOT escaped
    assert_eq!(shell_safe("a\\*b"), "a\\*b");
    assert_eq!(shell_safe("a\\?b"), "a\\?b");
    assert_eq!(shell_safe("a\\[b"), "a\\[b");
    assert_eq!(shell_safe("a\\]b"), "a\\]b");
}

#[test]
fn shell_safe_no_escaping_in_secluded_mode() {
    // When protect_args is active, stdin_args should NOT be shell-escaped
    let config = ClientConfig::builder().protect_args(Some(true)).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path/A weird)name/")]);

    assert!(
        secluded
            .stdin_args
            .iter()
            .any(|a| a == "/path/A weird)name/"),
        "secluded stdin_args should contain unescaped path: {:?}",
        secluded.stdin_args
    );
}

#[test]
fn shell_safe_escaping_in_normal_mode() {
    // When protect_args is off, command_line_args should have escaped paths
    let config = ClientConfig::builder().protect_args(None).build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path/A weird)name/")]);

    assert!(
        secluded
            .command_line_args
            .iter()
            .any(|a| a.to_string_lossy() == "/path/A\\ weird\\)name/"),
        "normal command_line_args should contain escaped path: {:?}",
        secluded.command_line_args
    );
}

#[test]
fn old_args_level_one_skips_filename_escaping() {
    // upstream: options.c:3258 safe_arg() - for a filename arg the escape gate
    // is `!protect_args && old_style_args == 0`, so a single `--old-args`
    // (level 1) already passes the path through unescaped and the remote
    // shell's `eval` performs the pre-3.0 word-splitting the user asked for.
    let config = ClientConfig::builder()
        .protect_args(None)
        .old_args(Some(1))
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path/A weird)name/")]);

    assert!(
        secluded
            .command_line_args
            .iter()
            .any(|a| a.to_string_lossy() == "/path/A weird)name/"),
        "level 1 must leave the path unescaped: {:?}",
        secluded.command_line_args
    );
}

#[test]
fn old_args_level_two_skips_filename_escaping() {
    // upstream: options.c:3258 - the doubled `--old-args` (level 2) is the
    // terminal state where the `old_style_args < 2` gate drops every remaining
    // safe_arg escape. A boolean flag could never reach it; the doubled counter
    // must still leave filename args verbatim (never re-escaping at level 2).
    let config = ClientConfig::builder()
        .protect_args(None)
        .old_args(Some(2))
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path/A weird)name/")]);

    assert!(
        secluded
            .command_line_args
            .iter()
            .any(|a| a.to_string_lossy() == "/path/A weird)name/"),
        "level 2 must leave the path unescaped: {:?}",
        secluded.command_line_args
    );
}

// --usermap / --groupmap forwarding tests

#[cfg(unix)]
#[test]
fn includes_groupmap_wildcard_escaped() {
    // upstream: options.c:3659-3660 - `safe_arg("--groupmap", groupmap)`
    // escapes the `*` so the remote shell does not glob it; the server sees
    // `*:1234` and `uidlist.c:parse_name_map()` installs a wildcard rule.
    let mapping = ::metadata::GroupMapping::parse("*:1234").expect("parse");
    let config = ClientConfig::builder().group_mapping(Some(mapping)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--groupmap=\\*:1234"),
        "expected --groupmap=\\*:1234: {args:?}"
    );
}

#[cfg(unix)]
#[test]
fn includes_usermap_wildcard_escaped() {
    let mapping = ::metadata::UserMapping::parse("*:5678").expect("parse");
    let config = ClientConfig::builder().user_mapping(Some(mapping)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--usermap=\\*:5678"),
        "expected --usermap=\\*:5678: {args:?}"
    );
}

#[test]
fn omits_usermap_and_groupmap_when_unset() {
    let config = ClientConfig::builder().build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a.starts_with("--usermap")),
        "default config must not emit --usermap: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.starts_with("--groupmap")),
        "default config must not emit --groupmap: {args:?}"
    );
}

#[cfg(unix)]
#[test]
fn forwards_multi_rule_groupmap_in_order() {
    let mapping = ::metadata::GroupMapping::parse("100-200:1234,wheel:9999,*:0").expect("parse");
    let config = ClientConfig::builder().group_mapping(Some(mapping)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter()
            .any(|a| a == "--groupmap=100-200:1234,wheel:9999,\\*:0"),
        "expected multi-rule groupmap in order (no rule reordering): {args:?}"
    );
}

// --stop-at / --stop-after are never forwarded
//
// upstream: options.c:server_options() has no stop_at_utime emission, so an
// upstream client never puts --stop-at on the server's command line. Each
// side enforces only its own deadline (io.c:1013). Forwarding a wall-clock
// value makes an upstream server east of UTC reject it as "--stop-at time is
// not in the future" (options.c:2346) and fail the whole transfer.

#[test]
fn stop_at_is_not_forwarded_to_a_receiver_server() {
    use std::time::{Duration, SystemTime};

    let deadline = SystemTime::now() + Duration::from_secs(3_600);
    let config = ClientConfig::builder().stop_at(Some(deadline)).build();
    let args = build_sender_args(&config);
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--stop-at") || a.starts_with("--stop-after")),
        "upstream server_options() never forwards the deadline: {args:?}"
    );
}

#[test]
fn stop_at_is_not_forwarded_to_a_sender_server() {
    use std::time::{Duration, SystemTime};

    let deadline = SystemTime::now() + Duration::from_secs(3_600);
    let config = ClientConfig::builder().stop_at(Some(deadline)).build();
    let args = build_receiver_args(&config);
    assert!(
        !args
            .iter()
            .any(|a| a.starts_with("--stop-at") || a.starts_with("--stop-after")),
        "upstream server_options() never forwards the deadline: {args:?}"
    );
}

#[test]
fn stop_at_is_not_forwarded_in_secluded_mode() {
    use std::time::{Duration, SystemTime};

    let deadline = SystemTime::now() + Duration::from_secs(3_600);
    let config = ClientConfig::builder()
        .stop_at(Some(deadline))
        .protect_args(Some(true))
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/path")]);

    assert!(
        !secluded
            .stdin_args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("--stop-at")),
        "secluded stdin_args must not carry --stop-at: {:?}",
        secluded.stdin_args
    );
}

// Remote option (-M / --remote-option) forwarding

#[test]
fn remote_options_appended_to_sender_invocation() {
    // upstream: options.c:3751-3759 - remote_options[] appended after all
    // other server args, before "." and remote paths.
    let config = ClientConfig::builder()
        .remote_options(vec!["--bwlimit=100", "--compress-level=1"])
        .build();
    let args = build_sender_args(&config);

    assert!(
        args.iter().any(|a| a == "--bwlimit=100"),
        "expected --bwlimit=100 from -M in args: {args:?}"
    );
    assert!(
        args.iter().any(|a| a == "--compress-level=1"),
        "expected --compress-level=1 from -M in args: {args:?}"
    );
}

#[test]
fn remote_options_appended_to_receiver_invocation() {
    let config = ClientConfig::builder()
        .remote_options(vec!["--timeout=60"])
        .build();
    let args = build_receiver_args(&config);

    assert!(
        args.iter().any(|a| a == "--timeout=60"),
        "expected --timeout=60 from -M in args: {args:?}"
    );
}

#[test]
fn remote_options_appear_before_dot_placeholder() {
    // upstream: server_options() appends remote_options before returning,
    // then do_cmd() appends "." and paths. So remote options must precede ".".
    let config = ClientConfig::builder()
        .remote_options(vec!["--bwlimit=200"])
        .build();
    let args = build_sender_args(&config);

    let dot_idx = args.iter().position(|a| a == ".").unwrap();
    let opt_idx = args.iter().position(|a| a == "--bwlimit=200").unwrap();
    assert!(
        opt_idx < dot_idx,
        "remote option should appear before '.' placeholder: {args:?}"
    );
}

#[test]
fn remote_options_appear_after_locally_derived_args() {
    // Remote options should come after all locally-derived long-form args
    // but before "." and paths.
    let config = ClientConfig::builder()
        .numeric_ids(true)
        .remote_options(vec!["--max-delete=50"])
        .build();
    let args = build_sender_args(&config);

    let numeric_idx = args.iter().position(|a| a == "--numeric-ids").unwrap();
    let remote_idx = args.iter().position(|a| a == "--max-delete=50").unwrap();
    assert!(
        remote_idx > numeric_idx,
        "remote option should appear after locally-derived args: {args:?}"
    );
}

#[test]
fn empty_remote_options_adds_nothing() {
    let config_with = ClientConfig::builder()
        .remote_options(Vec::<&str>::new())
        .build();
    let config_without = ClientConfig::builder().build();
    let args_with = build_sender_args(&config_with);
    let args_without = build_sender_args(&config_without);

    assert_eq!(
        args_with, args_without,
        "empty remote_options should produce identical invocation"
    );
}

#[test]
fn multiple_remote_options_preserve_order() {
    let config = ClientConfig::builder()
        .remote_options(vec!["--first", "--second", "--third"])
        .build();
    let args = build_sender_args(&config);

    let first_idx = args.iter().position(|a| a == "--first").unwrap();
    let second_idx = args.iter().position(|a| a == "--second").unwrap();
    let third_idx = args.iter().position(|a| a == "--third").unwrap();
    assert!(
        first_idx < second_idx && second_idx < third_idx,
        "remote options must preserve insertion order: {args:?}"
    );
}

#[test]
fn remote_options_included_in_secluded_stdin_args() {
    // When protect_args is active, remote options must appear in the
    // stdin_args (the full argument list), not on the SSH command line.
    let config = ClientConfig::builder()
        .protect_args(Some(true))
        .remote_options(vec!["--bwlimit=500"])
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let secluded = builder.build_secluded(&[std::ffi::OsStr::new("/data")]);

    assert!(
        secluded.stdin_args.iter().any(|a| a == "--bwlimit=500"),
        "secluded stdin_args should contain remote option: {:?}",
        secluded.stdin_args
    );
    // The minimal SSH command line should NOT contain the remote option.
    assert!(
        !secluded
            .command_line_args
            .iter()
            .any(|a| a.to_string_lossy() == "--bwlimit=500"),
        "secluded command_line_args should NOT contain remote option: {:?}",
        secluded.command_line_args
    );
}

#[test]
fn remote_option_short_flag_forwarded_verbatim() {
    // -M can forward short flags like -v or compound options.
    let config = ClientConfig::builder().remote_options(vec!["-v"]).build();
    let args = build_sender_args(&config);

    assert!(
        args.iter().any(|a| a == "-v"),
        "expected short flag -v from -M in args: {args:?}"
    );
}

/// SSH push with a local `--files-from` must NOT forward the option to the
/// remote receiver. Upstream's `options.c:3711` gate
/// `if (files_from && (!am_sender || filesfrom_host))` skips emission when
/// the client is the sender and the list lives locally. The local sender
/// reads the file directly to build the file list; emitting
/// `--files-from=-` would make the remote receiver wait for entries that
/// the sender's main loop never forwards.
#[test]
fn push_with_local_files_from_omits_remote_arg() {
    use crate::client::config::FilesFromSource;
    use std::path::PathBuf;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::LocalFile(PathBuf::from("/tmp/list.txt")))
        .build();
    // RemoteRole::Sender == local is sender (push).
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/dest"));

    assert!(
        !args.iter().any(|a| {
            let s = a.to_string_lossy();
            s.starts_with("--files-from")
        }),
        "PUSH with local files-from must not send --files-from to the remote: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--from0"),
        "PUSH with local files-from must not send --from0 to the remote: {args:?}"
    );
}

/// SSH push with `--files-from=-` (stdin) is treated identically to a local
/// file source: the local sender consumes stdin to build the list and the
/// remote receiver gets no `--files-from` arg.
#[test]
fn push_with_stdin_files_from_omits_remote_arg() {
    use crate::client::config::FilesFromSource;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::Stdin)
        .from0(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/dest"));

    assert!(
        !args.iter().any(|a| {
            let s = a.to_string_lossy();
            s.starts_with("--files-from")
        }),
        "PUSH with stdin files-from must not send --files-from to the remote: {args:?}"
    );
}

/// SSH push with a remote-hosted `--files-from` (`host:path` or `:path`)
/// forwards the path to the remote receiver, which opens the file and
/// forwards its bytes back over the wire via `start_filesfrom_forwarding`.
#[test]
fn push_with_remote_files_from_forwards_path() {
    use crate::client::config::FilesFromSource;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::RemoteFile("/remote/list.txt".to_owned()))
        .build();
    let args = build_sender_args(&config);

    assert!(
        has_split_arg(&args, "--files-from", "/remote/list.txt"),
        "PUSH with remote files-from must forward the path to the remote: {args:?}"
    );
}

/// SSH pull with a local `--files-from` must forward `--files-from=- --from0`
/// to the remote sender, which reads filenames from the wire. The receiver
/// (us) forwards the file's bytes after sending the filter list.
#[test]
fn pull_with_local_files_from_sends_files_from_stdin_to_remote() {
    use crate::client::config::FilesFromSource;
    use std::path::PathBuf;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::LocalFile(PathBuf::from("/tmp/list.txt")))
        .build();
    // RemoteRole::Receiver == local is receiver (pull).
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/source"));

    assert!(
        args.iter().any(|a| a == "--files-from=-"),
        "PULL with local files-from must forward --files-from=- to the remote: {args:?}"
    );
    assert!(
        args.iter().any(|a| a == "--from0"),
        "PULL with local files-from must forward --from0 to the remote: {args:?}"
    );
}

/// upstream: options.c:3721-3722 - a PULL with `--files-from --no-relative`
/// (relative_paths resolved off) must forward `--no-relative` to the remote
/// sender AND must NOT pack the compact `R` letter. Without this the remote
/// defaults relative_paths=1 (options.c:2782-2783) and keeps the leading path
/// components (`sub/file` instead of the flattened `file`).
#[test]
fn pull_with_files_from_no_relative_forwards_no_relative_and_omits_r() {
    use crate::client::config::FilesFromSource;
    use std::path::PathBuf;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::LocalFile(PathBuf::from("/tmp/list.txt")))
        .relative_paths(false)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/source"));

    assert!(
        args.iter().any(|a| a == "--no-relative"),
        "files-from + non-relative must forward --no-relative: {args:?}"
    );
    let flags = receiver_flag_string(&config);
    assert!(
        !flags.contains('R'),
        "files-from + non-relative must NOT pack compact 'R': {flags}"
    );
}

/// upstream: options.c:3443-3444 - a PULL with `--files-from` defaulting to
/// relative (relative_paths resolved on) packs the compact `R` letter and does
/// NOT forward `--no-relative`.
#[test]
fn pull_with_files_from_relative_packs_r_and_omits_no_relative() {
    use crate::client::config::FilesFromSource;
    use std::path::PathBuf;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::LocalFile(PathBuf::from("/tmp/list.txt")))
        .relative_paths(true)
        .build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/source"));

    assert!(
        !args.iter().any(|a| a == "--no-relative"),
        "relative files-from must NOT forward --no-relative: {args:?}"
    );
    let flags = receiver_flag_string(&config);
    assert!(
        flags.contains('R'),
        "relative files-from must pack compact 'R': {flags}"
    );
}

/// SSH pull with a remote-hosted `--files-from` forwards the absolute path
/// (matching upstream `options.c:3714 safe_arg("", files_from)`).
#[test]
fn pull_with_remote_files_from_forwards_path() {
    use crate::client::config::FilesFromSource;

    let config = ClientConfig::builder()
        .files_from(FilesFromSource::RemoteFile("/remote/list.txt".to_owned()))
        .build();
    let args = build_receiver_args(&config);

    assert!(
        has_split_arg(&args, "--files-from", "/remote/list.txt"),
        "PULL with remote files-from must forward the path to the remote: {args:?}"
    );
}

// WHY: `--use-qsort` must reach the peer so both sides sort file lists with
// the same comparator; upstream forwards it unconditionally (options.c:3652-3653).
#[test]
fn ssh_forwards_use_qsort_when_set() {
    let config = ClientConfig::builder().qsort(true).build();
    for role in [RemoteRole::Sender, RemoteRole::Receiver] {
        let builder = RemoteInvocationBuilder::new(&config, role);
        let args = builder.build(std::ffi::OsStr::new("/remote/path"));
        assert!(
            args.iter().any(|a| a == "--use-qsort"),
            "qsort must forward --use-qsort ({role:?}): {args:?}"
        );
    }
    let off = ClientConfig::builder().build();
    let args = RemoteInvocationBuilder::new(&off, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(!args.iter().any(|a| a == "--use-qsort"));
}

// WHY: `--super` (explicit, upstream am_root > 1) is forwarded only on a push,
// where the remote receiver performs the privileged operations
// (options.c:3588-3589, inside the am_sender block).
#[test]
fn ssh_forwards_super_on_push_only() {
    let config = ClientConfig::builder().super_mode(Some(true)).build();
    let push = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        push.iter().any(|a| a == "--super"),
        "push must forward --super: {push:?}"
    );
    let pull = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        !pull.iter().any(|a| a == "--super"),
        "pull must not forward --super: {pull:?}"
    );
    // Not requested: never forwarded.
    let off = ClientConfig::builder().build();
    let args = RemoteInvocationBuilder::new(&off, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(!args.iter().any(|a| a == "--super"));
}

// WHY: `--stats` is forwarded only on a push, where the remote
// receiver/generator computes the transfer statistics (options.c:3592-3593, inside
// the am_sender block).
#[test]
fn ssh_forwards_stats_on_push_only() {
    let config = ClientConfig::builder().stats(true).build();
    let push = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        push.iter().any(|a| a == "--stats"),
        "push must forward --stats: {push:?}"
    );
    let pull = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        !pull.iter().any(|a| a == "--stats"),
        "pull must not forward --stats: {pull:?}"
    );
    let off = ClientConfig::builder().build();
    let args = RemoteInvocationBuilder::new(&off, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(!args.iter().any(|a| a == "--stats"));
}

// WHY: explicitly-set --info levels must reach the peer so its diagnostic
// output matches the user's request, while --debug never does:
// server_options() calls make_output_option() for info_words only
// (upstream: options.c:3694-3698). `del` is receiver-side, so on a push it
// forwards as `--info=del`.
#[test]
fn ssh_forwards_info_but_never_debug() {
    let config = ClientConfig::builder()
        .info_flags([OsString::from("del1")])
        .debug_flags([OsString::from("send1")])
        .build();
    let push = RemoteInvocationBuilder::new(&config, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        push.iter().any(|a| a == "--info=del"),
        "push must forward receiver-side --info=del: {push:?}"
    );
    let pull = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver)
        .build(std::ffi::OsStr::new("/remote/path"));
    for argv in [&push, &pull] {
        assert!(
            !argv
                .iter()
                .any(|a| a.to_string_lossy().starts_with("--debug")),
            "--debug must never reach the peer: {argv:?}"
        );
    }

    // Nothing set: no --info / --debug argument at all.
    let off = ClientConfig::builder().build();
    let args = RemoteInvocationBuilder::new(&off, RemoteRole::Sender)
        .build(std::ffi::OsStr::new("/remote/path"));
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().starts_with("--info=")
                || a.to_string_lossy().starts_with("--debug=")),
        "no info/debug flags must yield no --info/--debug arg: {args:?}"
    );
}

// WHY (OPT-GAP-01, HIGH DATA-LOSS): upstream options.c:3562-3567 remaps a
// max-delete ceiling of 0 to `--max-delete=-1` before forwarding. The remote
// receiver folds the negative value back to 0 ("no deletions",
// options.c:2759-2762), so `--max-delete=0 --delete` - meaning "delete
// NOTHING" - reaches the remote as the same "delete nothing" ceiling.
#[test]
fn max_delete_zero_forwards_minus_one_not_zero_on_push() {
    let config = ClientConfig::builder().max_delete(Some(0)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--max-delete=-1"),
        "max-delete=0 must forward as --max-delete=-1 (unlimited-cap inversion): {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--max-delete=0"),
        "max-delete=0 must NEVER reach the remote verbatim (deletes everything): {args:?}"
    );
}

// WHY (OPT-GAP-01): a positive ceiling is forwarded unchanged, matching
// upstream's `if (max_delete > 0) --max-delete=N` branch.
#[test]
fn max_delete_positive_forwarded_verbatim_on_push() {
    let config = ClientConfig::builder().max_delete(Some(7)).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--max-delete=7"),
        "positive max-delete must forward verbatim: {args:?}"
    );
}

// WHY (OPT-GAP-01 + OPT-GAP-05): every option in upstream's `if (am_sender)`
// block (options.c:3555-3594) is receiver-steering, so on a PULL (the local
// process is the receiver, RemoteRole::Receiver) NONE of them may be forwarded
// to the remote sender. In particular --max-delete=0 must not leak even in its
// remapped form, because the remote sender performs no deletion at all.
#[test]
fn sender_only_delete_and_size_options_not_forwarded_on_pull() {
    let config = ClientConfig::builder()
        .max_delete(Some(0))
        .max_file_size(Some(1_048_576))
        .min_file_size(Some(1024))
        .delete_before(true)
        .force_replacements(true)
        .size_only(true)
        .build();
    let pull = build_receiver_args(&config);
    for needle in [
        "--max-delete=-1",
        "--max-delete=0",
        "--max-size=1048576",
        "--min-size=1024",
        "--delete-before",
        "--force",
        "--size-only",
    ] {
        assert!(
            !pull.iter().any(|a| a == needle),
            "PULL must not forward am_sender-only {needle} to the remote sender: {pull:?}"
        );
    }

    // Same config on a PUSH forwards them (the remote receiver needs them).
    let push = build_sender_args(&config);
    assert!(
        push.iter().any(|a| a == "--delete-before") && push.iter().any(|a| a == "--size-only"),
        "PUSH must still forward the am_sender-only options: {push:?}"
    );
}

// WHY (OPT-GAP-05, most-important leak): upstream options.c:3582-3583 emits
// --delete-excluded only inside `if (am_sender)`. On a PULL, forwarding it
// rewrites the remote sender's send_rules so excluded files vanish from the
// file list, corrupting what the receiver sees. It must ride only on a PUSH.
#[test]
fn delete_excluded_forwarded_on_push_only() {
    let config = ClientConfig::builder()
        .delete_excluded(true)
        .delete_before(true)
        .build();

    let push = build_sender_args(&config);
    assert!(
        push.iter().any(|a| a == "--delete-excluded"),
        "PUSH must forward --delete-excluded: {push:?}"
    );

    let pull = build_receiver_args(&config);
    assert!(
        !pull.iter().any(|a| a == "--delete-excluded"),
        "PULL must NOT forward --delete-excluded (it rewrites the remote sender's send_rules): {pull:?}"
    );
}

// WHY (OPT-GAP-05): --usermap / --groupmap, --ignore-existing / --existing,
// --temp-dir and --preallocate all live in upstream's `if (am_sender)` block
// (options.c:3655-3692). They steer the remote receiver, so a PULL must
// not forward them to the remote sender.
#[cfg(unix)]
#[test]
fn sender_only_mapping_and_dest_options_not_forwarded_on_pull() {
    let user = ::metadata::UserMapping::parse("*:5678").expect("parse");
    let group = ::metadata::GroupMapping::parse("*:1234").expect("parse");
    let config = ClientConfig::builder()
        .user_mapping(Some(user))
        .group_mapping(Some(group))
        .ignore_existing(true)
        .existing_only(true)
        .temp_directory(Some("/tmp/staging"))
        .preallocate(true)
        .build();

    let options = [
        "--usermap",
        "--groupmap",
        "--ignore-existing",
        "--existing",
        "--temp-dir",
        "--preallocate",
    ];
    let pull = build_receiver_args(&config);
    for opt in options {
        assert!(
            !names_option(&pull, opt),
            "PULL must not forward am_sender-only {opt}: {pull:?}"
        );
    }

    let push = build_sender_args(&config);
    for opt in options {
        assert!(
            names_option(&push, opt),
            "PUSH must forward am_sender-only {opt}: {push:?}"
        );
    }
}

// WHY (OPT-GAP-02): upstream options.c:3529-3533 forwards `--bwlimit=%d` in whole KiB
// (options.c:2122 `bwlimit = (size + 512) / 1024`), NOT bytes/sec. The remote
// peer re-parses the value with a default `K` suffix (options.c:2118), so a raw
// byte count is scaled up 1024x and the throttle effectively vanishes. A rate of
// 1 MiB/s (1048576 B/s) must travel as `--bwlimit=1024`.
#[test]
fn bwlimit_forwarded_in_kib_not_bytes() {
    use crate::client::config::BandwidthLimit;
    use std::num::NonZeroU64;
    let config = ClientConfig::builder()
        .bandwidth_limit(Some(BandwidthLimit::from_bytes_per_second(
            NonZeroU64::new(1_048_576).unwrap(),
        )))
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--bwlimit=1024"),
        "bwlimit must forward as whole KiB: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a == "--bwlimit=1048576"),
        "bwlimit must NOT forward the raw byte count: {args:?}"
    );
}

// upstream: options.c:3480-3483 - `--no-r` tells the remote receiver that a
// dirs-mode delete (`-d --delete`) is NOT recursive. Without it the receiver
// could re-enable recursion and delete beyond the top level, so the flag is
// load-bearing for delete correctness, not cosmetic.
#[test]
fn dirs_delete_push_forwards_no_r() {
    // `ClientConfig::builder()` presets recursion on, so a `-d --delete` (no
    // `-r`) transfer must explicitly clear it to reach the guard.
    let config = ClientConfig::builder()
        .recursive(false)
        .dirs(true)
        .delete(true)
        .build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--no-r"),
        "expected --no-r for -d --delete push: {args:?}"
    );
}

// upstream: options.c:3482 - the guard requires !recurse; with recursion on the
// receiver already recurses, so --no-r must NOT be sent.
#[test]
fn recursive_delete_push_omits_no_r() {
    let config = ClientConfig::builder()
        .dirs(true)
        .recursive(true)
        .delete(true)
        .build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--no-r"),
        "recursive delete must NOT send --no-r: {args:?}"
    );
}

// upstream: options.c:3482 - the guard requires delete_mode; without --delete
// there is nothing to protect, so --no-r must NOT be sent.
#[test]
fn dirs_push_without_delete_omits_no_r() {
    let config = ClientConfig::builder().recursive(false).dirs(true).build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--no-r"),
        "dirs push without --delete must NOT send --no-r: {args:?}"
    );
}

// upstream: options.c:3482 - the guard requires am_sender; on a PULL the local
// process is the receiver, so --no-r must NOT be forwarded to the remote sender.
#[test]
fn dirs_delete_pull_omits_no_r() {
    let config = ClientConfig::builder()
        .recursive(false)
        .dirs(true)
        .delete(true)
        .build();
    let args = build_receiver_args(&config);
    assert!(
        !args.iter().any(|a| a == "--no-r"),
        "dirs delete PULL must NOT send --no-r: {args:?}"
    );
}

// upstream: options.c:3742 - `if (open_noatime && preserve_atimes <= 1)`. Plain
// --open-noatime (no -U) is below the threshold, so the flag is forwarded.
#[test]
fn open_noatime_forwarded_without_atimes() {
    let config = ClientConfig::builder().open_noatime(true).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--open-noatime"),
        "expected --open-noatime: {args:?}"
    );
}

// upstream: options.c:3742 - a single -U (preserve_atimes == 1) is still <= 1,
// so --open-noatime is forwarded.
#[test]
fn open_noatime_forwarded_with_single_atimes() {
    let config = ClientConfig::builder().open_noatime(true).atimes(1).build();
    let args = build_sender_args(&config);
    assert!(
        args.iter().any(|a| a == "--open-noatime"),
        "expected --open-noatime with -U: {args:?}"
    );
}

// upstream: options.c:3742 - `-UU` (preserve_atimes == 2) exceeds the threshold,
// so --open-noatime is suppressed even though open_noatime is set.
#[test]
fn open_noatime_suppressed_with_double_atimes() {
    let config = ClientConfig::builder().open_noatime(true).atimes(2).build();
    let args = build_sender_args(&config);
    assert!(
        !args.iter().any(|a| a == "--open-noatime"),
        "-UU must suppress --open-noatime: {args:?}"
    );
}

// upstream: options.c:3774-3777 maybe_add_e_option() - "checking the
// pre-negotiated value allows the user to use a --protocol=29 override to avoid
// the use of this -eFLAGS opt". At protocol 28/29 the compact flag string must
// carry the transfer letters ONLY; a stock 3.4.4 client sends `-r`, not
// `-re.iLsfxCIvu`. Without this the requested version never reaches the server
// argv and every pre-30 code path stays unreachable from the client side.
#[test]
fn capability_suffix_omitted_below_protocol_30() {
    for requested in [28u8, 29] {
        let version = protocol::ProtocolVersion::try_from(requested).expect("supported version");
        let config = ClientConfig::builder()
            .recursive(true)
            .protocol_version(Some(version))
            .build();
        assert_eq!(
            build_sender_args(&config),
            vec!["rsync", "--server", "-r", ".", "/path"],
            "protocol {requested} push argv must match upstream"
        );
        assert_eq!(
            build_receiver_args(&config),
            vec!["rsync", "--server", "--sender", "-r", ".", "/path"],
            "protocol {requested} pull argv must match upstream"
        );
    }
}

// upstream: options.c:3777 - the `>= 30` gate keeps the suffix for every
// protocol the capability string is defined for, so a 30/31/32 request is
// wire-identical to the uncapped default.
#[test]
fn capability_suffix_retained_at_protocol_30_and_above() {
    let suffix = build_capability_string_suffix(true);
    for requested in [None, Some(30u8), Some(31), Some(32)] {
        let version = requested
            .map(|raw| protocol::ProtocolVersion::try_from(raw).expect("supported version"));
        let config = ClientConfig::builder()
            .recursive(true)
            .protocol_version(version)
            .build();
        assert_eq!(
            build_sender_args(&config),
            vec![
                "rsync".to_owned(),
                "--server".to_owned(),
                format!("-r{suffix}"),
                ".".to_owned(),
                "/path".to_owned()
            ],
            "protocol {requested:?} must still advertise capabilities"
        );
    }
}

// upstream: options.c:3460-3461 - `if (x > 1) args[ac++] = argstr;`. Once the
// capability suffix is gated on protocol >= 30 the compact flag string can
// collapse to a bare `-`, which upstream never places on the command line.
#[test]
fn empty_flag_string_omitted_below_protocol_30() {
    let version = protocol::ProtocolVersion::try_from(28).expect("supported version");
    let config = ClientConfig::builder()
        .recursive(false)
        .protocol_version(Some(version))
        .build();
    assert_eq!(
        build_sender_args(&config),
        vec!["rsync", "--server", ".", "/path"],
        "a bare '-' must never be emitted"
    );
}

// upstream: options.c:3725 - `if (relative_paths && !implied_dirs && (!am_sender
// || protocol_version >= 30))`. The `am_sender` half of the guard drops
// --no-implied-dirs on a PUSH below protocol 30; a PULL forwards it at every
// version.
#[test]
fn no_implied_dirs_gated_on_protocol_for_push_only() {
    let version = protocol::ProtocolVersion::try_from(28).expect("supported version");
    let config = ClientConfig::builder()
        .relative_paths(true)
        .implied_dirs(false)
        .protocol_version(Some(version))
        .build();
    assert!(
        !build_sender_args(&config)
            .iter()
            .any(|a| a == "--no-implied-dirs"),
        "push below protocol 30 must not forward --no-implied-dirs"
    );
    assert!(
        build_receiver_args(&config)
            .iter()
            .any(|a| a == "--no-implied-dirs"),
        "pull forwards --no-implied-dirs at every protocol"
    );

    let modern = ClientConfig::builder()
        .relative_paths(true)
        .implied_dirs(false)
        .build();
    assert!(
        build_sender_args(&modern)
            .iter()
            .any(|a| a == "--no-implied-dirs"),
        "push at protocol 30+ forwards --no-implied-dirs"
    );
}

mod oc_flag_forwarding {
    use std::num::{NonZeroU8, NonZeroUsize};

    use super::super::RemoteRole;
    use super::super::builder::RemoteInvocationBuilder;
    use crate::client::config::{ClientConfig, TcpFastOpenMode};

    /// Long options recognized by upstream rsync 3.4.4 (options.c
    /// long_options[]) that the remote invocation builder may emit. Upstream's
    /// `rsync --server` aborts the whole transfer on the first unknown option,
    /// so every `--` token in the built argv MUST appear in this allowlist.
    /// oc-invented tuning flags (--io-uring-depth, --zero-copy, ...) are local
    /// resource knobs and must never reach the peer argv.
    const UPSTREAM_SERVER_LONG_OPTS: &[&str] = &[
        "--append",
        "--append-verify",
        "--backup-dir",
        "--block-size",
        "--bwlimit",
        "--checksum-choice",
        "--checksum-seed",
        "--compare-dest",
        "--compress-choice",
        "--compress-level",
        "--copy-dest",
        "--copy-devices",
        "--copy-unsafe-links",
        "--debug",
        "--delay-updates",
        "--delete",
        "--delete-after",
        "--delete-before",
        "--delete-delay",
        "--delete-during",
        "--delete-excluded",
        "--delete-missing-args",
        "--existing",
        "--files-from",
        "--force",
        "--from0",
        "--fsync",
        "--groupmap",
        "--iconv",
        "--ignore-errors",
        "--ignore-existing",
        "--ignore-missing-args",
        "--ignore-times",
        "--info",
        "--inplace",
        "--link-dest",
        "--list-only",
        "--log-format",
        "--max-alloc",
        "--max-delete",
        "--max-size",
        "--min-size",
        "--mkpath",
        "--modify-window",
        "--msgs2stderr",
        "--new-compress",
        "--no-implied-dirs",
        "--no-msgs2stderr",
        "--no-r",
        "--no-relative",
        "--no-specials",
        "--numeric-ids",
        "--old-compress",
        "--only-write-batch",
        "--open-noatime",
        "--partial",
        "--partial-dir",
        "--preallocate",
        "--read-batch",
        "--remove-sent-files",
        "--remove-source-files",
        "--safe-links",
        "--secluded-args",
        "--sender",
        "--server",
        "--size-only",
        "--skip-compress",
        "--specials",
        "--stop-at",
        "--suffix",
        "--temp-dir",
        "--timeout",
        // upstream: options.c:3652-3653 - server_options() spells the qsort
        // request as `--use-qsort` even though the popt table entry is
        // `qsort`; we mirror the emitted spelling.
        "--use-qsort",
        "--usermap",
        "--write-batch",
        "--write-devices",
    ];

    /// Sets every oc-invented tuning knob to a non-default value. These are
    /// local resource knobs with no upstream counterpart; a real upstream
    /// 3.4.4 server rejects any of them with an unknown-option error.
    fn kitchen_sink_config() -> ClientConfig {
        let builder = ClientConfig::builder()
            .io_uring_policy(fast_io::IoUringPolicy::Enabled)
            .io_uring_depth(Some(128))
            .cow_policy(fast_io::CowPolicy::Required)
            .zero_copy_policy(fast_io::ZeroCopyPolicy::Enabled)
            .parallel_delta_scan(true)
            .compression_threads(NonZeroU8::new(4))
            .rayon_threads(NonZeroUsize::new(8))
            .tokio_threads(NonZeroUsize::new(4))
            .sparse_detect(engine::SparseDetectStrategy::Map)
            .tcp_fastopen(TcpFastOpenMode::On);
        // `--quic-cc`/`--quic-window` are client-local QUIC transport tuning;
        // like the knobs above they must never alter the remote `--server`
        // argv.
        #[cfg(feature = "quic")]
        let builder = builder
            .quic_cc(Some(rsync_io::quic::CongestionAlgorithm::Cubic))
            .quic_window(Some(32 * 1024 * 1024));
        builder.build()
    }

    fn build_args(config: &ClientConfig, role: RemoteRole) -> Vec<String> {
        RemoteInvocationBuilder::new(config, role)
            .build(std::ffi::OsStr::new("/remote/path"))
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn assert_upstream_recognized(args: &[String]) {
        for arg in args {
            if let Some(rest) = arg.strip_prefix("--") {
                let name = rest.split('=').next().unwrap_or(rest);
                let long = format!("--{name}");
                assert!(
                    UPSTREAM_SERVER_LONG_OPTS.contains(&long.as_str()),
                    "`{arg}` is not an upstream rsync 3.4.4 option; an \
                     upstream `--server` peer aborts the transfer on it \
                     (full argv: {args:?})"
                );
            }
        }
    }

    #[test]
    fn oc_tuning_flags_never_reach_ssh_pull_argv() {
        let baseline = build_args(&ClientConfig::builder().build(), RemoteRole::Receiver);
        let args = build_args(&kitchen_sink_config(), RemoteRole::Receiver);
        assert_upstream_recognized(&args);
        assert_eq!(
            args, baseline,
            "oc-invented tuning knobs must not alter the remote --server argv"
        );
    }

    /// Zero-copy is a local decision on each node: neither `--zero-copy` nor
    /// `--no-zero-copy` may change a single `--server` argv token, the `-e.`
    /// capability string included, in either direction.
    #[test]
    fn zero_copy_policy_never_reaches_ssh_server_argv() {
        for role in [RemoteRole::Receiver, RemoteRole::Sender] {
            let baseline = build_args(&ClientConfig::builder().build(), role);
            for policy in [
                fast_io::ZeroCopyPolicy::Enabled,
                fast_io::ZeroCopyPolicy::Disabled,
            ] {
                let config = ClientConfig::builder().zero_copy_policy(policy).build();
                assert_eq!(build_args(&config, role), baseline, "{policy:?}");
            }
        }
    }

    #[test]
    fn oc_tuning_flags_never_reach_ssh_push_argv() {
        let baseline = build_args(&ClientConfig::builder().build(), RemoteRole::Sender);
        let args = build_args(&kitchen_sink_config(), RemoteRole::Sender);
        assert_upstream_recognized(&args);
        assert_eq!(
            args, baseline,
            "oc-invented tuning knobs must not alter the remote --server argv"
        );
    }

    /// `--quic-cc`/`--quic-window` are client-local QUIC transport tuning and
    /// must never be spelled into the forwarded `--server` argv (the recurring
    /// option-leak bug class). Asserted for both roles: the tuned argv equals
    /// the untuned baseline and contains no `quic` token at all.
    #[cfg(feature = "quic")]
    #[test]
    fn quic_transport_tuning_never_reaches_server_argv() {
        let tuned = ClientConfig::builder()
            .quic_cc(Some(rsync_io::quic::CongestionAlgorithm::NewReno))
            .quic_window(Some(64 * 1024 * 1024))
            .build();
        for role in [RemoteRole::Receiver, RemoteRole::Sender] {
            let baseline = build_args(&ClientConfig::builder().build(), role);
            let args = build_args(&tuned, role);
            assert_eq!(
                args, baseline,
                "QUIC transport tuning must not alter the remote --server argv ({role:?})"
            );
            assert!(
                args.iter().all(|arg| !arg.contains("quic")),
                "no QUIC token may leak into the --server argv ({role:?}): {args:?}"
            );
        }
    }
}

/// Every later source of a pull is checked against the first, with
/// upstream's own refusal text and RERR_SYNTAX (main.c:1778-1800).
mod multi_source_pull {
    use super::*;

    fn role(sources: &[&str], port: Option<u16>) -> Result<TransferSpec, String> {
        let sources: Vec<OsString> = sources.iter().map(OsString::from).collect();
        determine_transfer_role_with_port(&sources, &OsString::from("dst/"), port).map_err(|e| {
            assert_eq!(e.exit_code(), 1, "{e}");
            assert!(
                e.to_string()
                    .starts_with("rsync error: syntax or usage error (code 1) at "),
                "{e}"
            );
            e.cause_lines().join("\n")
        })
    }

    fn refused(sources: &[&str], port: Option<u16>, message: &str) {
        let err = role(sources, port).expect_err("must be refused");
        assert_eq!(err, message);
    }

    fn accepted(sources: &[&str], port: Option<u16>) {
        match role(sources, port).expect("must be accepted") {
            TransferSpec::Pull {
                remote_sources: RemoteOperands::Multiple(all),
                ..
            } => assert_eq!(all.len(), sources.len()),
            other => panic!("expected a multi-source pull, got {other:?}"),
        }
    }

    #[test]
    fn same_host_daemon_sources_are_one_pull() {
        accepted(
            &[
                "rsync://host:9/mod/I",
                "rsync://host:9/mod/J",
                "rsync://host:9/mod/K",
            ],
            None,
        );
        accepted(&["host::mod/I", "host::mod/J"], None);
    }

    #[test]
    fn a_source_without_host_or_port_inherits_the_first_ones() {
        // main.c:1778 carries dummy_port, and an empty host matches any.
        accepted(&["rsync://host:9/mod/I", "host::mod/J"], None);
        accepted(&["rsync://host:9/mod/I", "rsync:///mod/J"], None);
        accepted(&["rsync://host:9/mod/I", "::mod/J"], None);
        accepted(&["host::mod/I", "rsync://host/mod/J"], Some(9));
    }

    #[test]
    fn a_different_host_is_refused() {
        refused(
            &["rsync://host:9/mod/I", "rsync://other:9/mod/J"],
            None,
            "All source args must come from the same machine.",
        );
    }

    #[test]
    fn a_different_port_is_refused() {
        refused(
            &["rsync://host:9/mod/I", "rsync://host:10/mod/J"],
            None,
            "All source args must use the same port number.",
        );
        // --port sets rsync_port, so a URL naming another port differs.
        refused(
            &["host::mod/I", "rsync://host:10/mod/J"],
            Some(9),
            "All source args must use the same port number.",
        );
    }

    /// `quic://` has no counterpart in rsync 3.5.2 and follows `rsync://`.
    #[test]
    fn a_quic_url_follows_the_rule_of_an_rsync_url() {
        // No host is a single letter: on Windows `h::m/x` is a path on drive H.
        let machine = "All source args must come from the same machine.";
        let port = "All source args must use the same port number.";
        let format = "All source args must use the same hostspec format.";
        for scheme in ["rsync", "quic", "QUIC", "Quic"] {
            let url = |rest: &str| format!("{scheme}://{rest}");
            for (first, later) in [
                (url("host/m/x"), url("host/m/y")),
                (url("host:9/m/x"), url("host:9/m/y")),
                (url("host:9/m/x"), url("host/m/y")),
                (url("bob@host/m/x"), url("bob@host/m/y")),
                (url("[::1]:9/m/x"), url("[::1]:9/m/y")),
                (url("host:9/m/x"), url("/m/y")),
                (url("host:9/m/x"), "::m/y".to_owned()),
                (url("host:9/m/x"), "host::m/y".to_owned()),
            ] {
                accepted(&[&first, &later], None);
            }
            for (first, later, message) in [
                (url("host/m/x"), url("other/m/y"), machine),
                (url("host:9/m/x"), url("other:10/m/y"), machine),
                (url("bob@host/m/x"), url("eve@host/m/y"), machine),
                (url("host/m/x"), url("bob@host/m/y"), machine),
                (url("host:9/m/x"), url("host:10/m/y"), port),
                (url("host/m/x"), "host:/m/y".to_owned(), format),
            ] {
                refused(&[&first, &later], None, message);
            }
            refused(
                &[&url("host/m/x"), &url("host/m/y"), &url("other/m/z")],
                None,
                machine,
            );
        }
        for sources in [
            ["quic://host/m/x", "rsync://host/m/y"],
            ["rsync://host/m/x", "quic://host/m/y"],
            ["host::m/x", "quic://host/m/y"],
            ["quic://host:9/m/x", "rsync://host:10/m/y"],
        ] {
            refused(&sources, None, format);
        }
        refused(&["quic://host/m/x", "rsync://other/m/y"], None, machine);
    }

    #[test]
    fn a_shell_source_after_a_daemon_source_is_refused() {
        refused(
            &["host::mod/I", "host:/p/J"],
            None,
            "All source args must use the same hostspec format.",
        );
    }

    #[test]
    fn a_local_source_after_a_remote_one_is_refused() {
        refused(
            &["host::mod/I", "/abs/J"],
            None,
            "Unexpected local arg: /abs/J\nIf arg is a remote file/dir, prefix it with a colon (:).",
        );
    }

    #[test]
    fn a_remote_source_after_a_local_one_is_refused() {
        refused(
            &["I", "host::mod/J"],
            None,
            "Unexpected remote arg: host::mod/J",
        );
    }
}
