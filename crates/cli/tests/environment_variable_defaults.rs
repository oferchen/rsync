//! Tests for environment variable influence on argument defaults.
//!
//! Validates that environment variables correctly set default values for
//! options when not explicitly specified on the command line.

#![deny(unsafe_code)]

use cli::test_utils::parse_args;
use platform::env::EnvGuard;
use serial_test::serial;

#[test]
#[serial]
fn test_rsync_protect_args_env_enables_protect_args() {
    let _guard = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.protect_args,
        Some(true),
        "RSYNC_PROTECT_ARGS should enable protect_args by default"
    );
}

// upstream: options.c:2427 - getenv(RSYNC_PROTECT_ARGS) != NULL && *arg
// requires a non-empty value; an empty string falls through to the compile
// default, which oc leaves unresolved (None) for the caller to decide.
#[test]
#[serial]
fn test_rsync_protect_args_empty_uses_compile_default() {
    let _guard = EnvGuard::set("RSYNC_PROTECT_ARGS", "");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.protect_args, None,
        "RSYNC_PROTECT_ARGS='' should fall through to the compile default"
    );
}

#[test]
#[serial]
fn test_rsync_protect_args_zero_disables_protect_args() {
    let _guard = EnvGuard::set("RSYNC_PROTECT_ARGS", "0");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.protect_args,
        Some(false),
        "RSYNC_PROTECT_ARGS=0 should disable protect_args"
    );
}

#[test]
#[serial]
fn test_protect_args_flag_overrides_env() {
    let _guard = EnvGuard::set("RSYNC_PROTECT_ARGS", "0");
    let args = parse_args(["oc-rsync", "--protect-args", "src", "dest"]).unwrap();
    assert_eq!(
        args.protect_args,
        Some(true),
        "--protect-args should override RSYNC_PROTECT_ARGS env"
    );
}

#[test]
#[serial]
fn test_no_protect_args_flag_overrides_env() {
    let _guard = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
    let args = parse_args(["oc-rsync", "--no-protect-args", "src", "dest"]).unwrap();
    assert_eq!(
        args.protect_args,
        Some(false),
        "--no-protect-args should override RSYNC_PROTECT_ARGS env"
    );
}

#[test]
#[serial]
fn test_no_rsync_protect_args_env() {
    let _guard = EnvGuard::remove("RSYNC_PROTECT_ARGS");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    // Without environment variable and without explicit flag, protect_args defaults to None
    assert!(
        args.protect_args.is_none() || args.protect_args == Some(true),
        "Without RSYNC_PROTECT_ARGS, protect_args should use default behavior"
    );
}

#[test]
#[serial]
fn test_rsync_rsh_env_sets_remote_shell() {
    let _guard = EnvGuard::set("RSYNC_RSH", "/usr/bin/ssh");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.remote_shell,
        Some("/usr/bin/ssh".into()),
        "RSYNC_RSH should set remote_shell default"
    );
    assert!(
        args.remote_shell_from_env,
        "a shell taken from RSYNC_RSH is a default, not an explicit -e"
    );
}

#[test]
#[serial]
fn test_explicit_rsh_is_not_an_env_default() {
    // upstream: options.c:889 - only -e sets shell_cmd, which is what routes a
    // daemon operand through a remote shell (main.c:1633).
    let _guard = EnvGuard::set("RSYNC_RSH", "/usr/bin/ssh");
    let args = parse_args(["oc-rsync", "-e", "rsh", "src", "dest"]).unwrap();
    assert_eq!(args.remote_shell, Some("rsh".into()));
    assert!(!args.remote_shell_from_env);
}

#[test]
#[serial]
fn test_rsync_rsh_env_with_options() {
    let _guard = EnvGuard::set("RSYNC_RSH", "ssh -p 2222");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.remote_shell,
        Some("ssh -p 2222".into()),
        "RSYNC_RSH should preserve shell options"
    );
}

#[test]
#[serial]
fn test_rsync_rsh_empty_ignored() {
    let _guard = EnvGuard::set("RSYNC_RSH", "");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(args.remote_shell, None, "Empty RSYNC_RSH should be ignored");
}

#[test]
#[serial]
fn test_rsh_flag_overrides_rsync_rsh_env() {
    let _guard = EnvGuard::set("RSYNC_RSH", "/usr/bin/ssh");
    let args = parse_args(["oc-rsync", "-e", "rsh", "src", "dest"]).unwrap();
    assert_eq!(
        args.remote_shell,
        Some("rsh".into()),
        "-e flag should override RSYNC_RSH env"
    );
}

#[test]
#[serial]
fn test_no_rsync_rsh_env() {
    let _guard = EnvGuard::remove("RSYNC_RSH");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.remote_shell, None,
        "Without RSYNC_RSH, remote_shell should be None"
    );
}

#[test]
#[serial]
fn test_rsync_partial_dir_env_sets_partial_dir_with_partial() {
    // upstream: options.c:3079-3082 - RSYNC_PARTIAL_DIR is consulted only when
    // keep_partial is active (--partial/-P) and no explicit --partial-dir given.
    let _guard = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp/.rsync-partial");
    let args = parse_args(["oc-rsync", "--partial", "src", "dest"]).unwrap();
    assert_eq!(
        args.partial_dir,
        Some("/tmp/.rsync-partial".into()),
        "RSYNC_PARTIAL_DIR should set partial_dir when --partial is active"
    );
}

#[test]
#[serial]
fn test_rsync_partial_dir_env_ignored_without_partial() {
    // upstream: options.c:3079 `if (keep_partial && !partial_dir && !am_server)`
    // - without --partial/-P the env var is ignored and does not enable partial.
    let _guard = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp/.rsync-partial");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert!(
        !args.partial,
        "RSYNC_PARTIAL_DIR must not enable partial without --partial"
    );
    assert_eq!(
        args.partial_dir, None,
        "RSYNC_PARTIAL_DIR must be ignored without --partial"
    );
}

#[test]
#[serial]
fn test_rsync_partial_dir_empty_ignored() {
    let _guard = EnvGuard::set("RSYNC_PARTIAL_DIR", "");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.partial_dir, None,
        "Empty RSYNC_PARTIAL_DIR should be ignored"
    );
}

#[test]
#[serial]
fn test_partial_dir_flag_overrides_rsync_partial_dir_env() {
    let _guard = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp/.rsync-partial");
    let args = parse_args(["oc-rsync", "--partial-dir=/var/tmp", "src", "dest"]).unwrap();
    assert_eq!(
        args.partial_dir,
        Some("/var/tmp".into()),
        "--partial-dir flag should override RSYNC_PARTIAL_DIR env"
    );
}

// upstream: options.c:3079 - `!am_server`. The client has already sent its own
// choice, so the server's environment must not add a directory to it.
#[test]
#[serial]
fn test_server_ignores_rsync_partial_dir_env() {
    let _guard = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp/.rsync-partial");
    let args = parse_args(["oc-rsync", "--server", "--partial", ".", "dest"]).unwrap();
    assert!(args.partial, "the server keeps the client's --partial");
    assert_eq!(args.partial_dir, None, "the server reads no variable");
}

#[test]
#[serial]
fn test_no_partial_clears_rsync_partial_dir_env() {
    let _guard = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp/.rsync-partial");
    let args = parse_args(["oc-rsync", "--no-partial", "src", "dest"]).unwrap();
    assert_eq!(
        args.partial_dir, None,
        "--no-partial should clear partial_dir from RSYNC_PARTIAL_DIR env"
    );
    assert!(!args.partial, "--no-partial should disable partial mode");
}

#[test]
#[serial]
fn test_no_rsync_partial_dir_env() {
    let _guard = EnvGuard::remove("RSYNC_PARTIAL_DIR");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(
        args.partial_dir, None,
        "Without RSYNC_PARTIAL_DIR, partial_dir should be None"
    );
}

#[test]
#[serial]
fn test_multiple_env_vars_together() {
    let _guard1 = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
    let _guard2 = EnvGuard::set("RSYNC_RSH", "ssh");
    let _guard3 = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp");

    // upstream: options.c:3079-3082 - RSYNC_PARTIAL_DIR is consulted only when
    // keep_partial is active (--partial/-P) and no explicit --partial-dir was
    // given, so --partial is supplied for the env dir to take effect.
    let args = parse_args(["oc-rsync", "--partial", "src", "dest"]).unwrap();

    assert_eq!(args.protect_args, Some(true));
    assert_eq!(args.remote_shell, Some("ssh".into()));
    assert_eq!(args.partial_dir, Some("/tmp".into()));
    assert!(args.partial);
}

#[test]
#[serial]
fn test_flags_override_all_env_vars() {
    let _guard1 = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
    let _guard2 = EnvGuard::set("RSYNC_RSH", "ssh");
    let _guard3 = EnvGuard::set("RSYNC_PARTIAL_DIR", "/tmp");

    let args = parse_args([
        "oc-rsync",
        "--no-protect-args",
        "-e",
        "rsh",
        "--partial-dir=/var",
        "src",
        "dest",
    ])
    .unwrap();

    assert_eq!(
        args.protect_args,
        Some(false),
        "Flag should override RSYNC_PROTECT_ARGS"
    );
    assert_eq!(
        args.remote_shell,
        Some("rsh".into()),
        "Flag should override RSYNC_RSH"
    );
    assert_eq!(
        args.partial_dir,
        Some("/var".into()),
        "Flag should override RSYNC_PARTIAL_DIR"
    );
}

// upstream: options.c:2409-2414 reads RSYNC_OLD_ARGS before options.c:2424-2437
// reads RSYNC_PROTECT_ARGS, and a set RSYNC_OLD_ARGS pins secluded args off.
#[test]
#[serial]
fn rsync_old_args_env_wins_over_rsync_protect_args_env() {
    let _protect = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
    let _old = EnvGuard::set("RSYNC_OLD_ARGS", "1");
    let args = parse_args(["oc-rsync", "src", "dest"]).unwrap();
    assert_eq!(args.protect_args, Some(false));
    assert_eq!(args.old_args, Some(1));
}

// upstream: options.c:2415-2420 - an explicit --old-args turns secluded args off
// before RSYNC_PROTECT_ARGS is consulted, so the pair is not a conflict.
#[test]
#[serial]
fn explicit_old_args_overrides_rsync_protect_args_env() {
    let _protect = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
    let _old = EnvGuard::remove("RSYNC_OLD_ARGS");
    let args = parse_args(["oc-rsync", "--old-args", "src", "dest"]).unwrap();
    assert_eq!(args.protect_args, Some(false));
    assert_eq!(args.old_args, Some(1));
}
