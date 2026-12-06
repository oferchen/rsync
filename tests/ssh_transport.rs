//! Integration tests for SSH transport functionality.
//!
//! These tests verify end-to-end SSH transfer operations including:
//! - Push operations (local → remote)
//! - Pull operations (remote → local)
//! - Error handling for invalid operands
//! - Protocol negotiation over SSH connections

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use tempfile::TempDir;

/// Test helper to create a temporary directory with test files.
fn setup_test_directory() -> TempDir {
    let temp_dir = TempDir::new().expect("Failed to create temp directory");

    // Create some test files
    let file1 = temp_dir.path().join("file1.txt");
    fs::write(&file1, b"Hello, World!").expect("Failed to write file1");

    let file2 = temp_dir.path().join("file2.txt");
    fs::write(&file2, b"Test content 2").expect("Failed to write file2");

    // Create a subdirectory with a file
    let subdir = temp_dir.path().join("subdir");
    fs::create_dir(&subdir).expect("Failed to create subdir");
    let file3 = subdir.join("file3.txt");
    fs::write(&file3, b"Nested file").expect("Failed to write file3");

    temp_dir
}

/// Locates the binary under test.
///
/// `CARGO_BIN_EXE_oc-rsync` is a COMPILE-time variable, so it must be read with
/// `env!`, not `env::var_os`: at run time it is unset and the lookup would fall
/// through to whatever stale `target/debug/oc-rsync` happens to be on disk -
/// silently testing a different build than the one just compiled.
fn oc_rsync_binary() -> PathBuf {
    let built = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
    assert!(
        built.is_file(),
        "oc-rsync binary missing at {}; refusing to fall back to a stale build",
        built.display()
    );
    built
}

/// Returns `--rsync-path=<binary>` so the SSH remote side uses our binary.
fn rsync_path_arg() -> String {
    format!("--rsync-path={}", oc_rsync_binary().display())
}

/// Checks whether SSH to localhost is available (port open + key auth works).
/// Returns false if sshd is not running or authentication would prompt.
fn ssh_localhost_available() -> bool {
    std::process::Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=3",
            "-o",
            "StrictHostKeyChecking=no",
            "localhost",
            "true",
        ])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Maximum time to wait for an SSH transfer test before killing the process.
const SSH_TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs oc-rsync with the given args and a process-level timeout.
/// Returns None if the process times out (killed).
fn run_oc_rsync_with_timeout(args: &[&str]) -> Option<std::process::Output> {
    let mut child = std::process::Command::new(oc_rsync_binary())
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("Failed to spawn oc-rsync");

    let deadline = std::time::Instant::now() + SSH_TEST_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = child.stdout.take().map_or_default(|mut s| {
                    let mut buf = Vec::new();
                    std::io::Read::read_to_end(&mut s, &mut buf).ok();
                    buf
                });
                let stderr = child.stderr.take().map_or_default(|mut s| {
                    let mut buf = Vec::new();
                    std::io::Read::read_to_end(&mut s, &mut buf).ok();
                    buf
                });
                return Some(std::process::Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    child.kill().ok();
                    child.wait().ok();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => {
                child.kill().ok();
                child.wait().ok();
                return None;
            }
        }
    }
}

#[test]
#[ignore = "requires an SSH server on localhost that accepts key-based login"]
fn test_ssh_push_single_file() {
    if !ssh_localhost_available() {
        eprintln!("SSH push test skipped: localhost SSH not available");
        return;
    }

    let source_dir = setup_test_directory();
    let dest_dir = TempDir::new().expect("Failed to create dest directory");

    let source_file = source_dir.path().join("file1.txt");
    let remote_dest = format!("localhost:{}", dest_dir.path().join("file1.txt").display());
    let rsync_path = rsync_path_arg();

    let output = run_oc_rsync_with_timeout(&[
        "--timeout=30",
        &rsync_path,
        &source_file.to_string_lossy(),
        &remote_dest,
    ]);

    let output = output.expect("SSH push timed out - possible deadlock");
    if output.status.success() {
        let dest_file = dest_dir.path().join("file1.txt");
        assert!(dest_file.exists(), "Destination file should exist");
        let content = fs::read_to_string(&dest_file).expect("Failed to read dest file");
        assert_eq!(content, "Hello, World!");
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("SSH push failed: {stderr}");
    }
}

#[test]
#[ignore = "requires an SSH server on localhost that accepts key-based login"]
fn test_ssh_pull_single_file() {
    if !ssh_localhost_available() {
        eprintln!("SSH pull test skipped: localhost SSH not available");
        return;
    }

    let source_dir = setup_test_directory();
    let dest_dir = TempDir::new().expect("Failed to create dest directory");

    let source_file = source_dir.path().join("file2.txt");
    let remote_source = format!("localhost:{}", source_file.display());
    let dest_file = dest_dir.path().join("file2.txt");
    let rsync_path = rsync_path_arg();

    let output = run_oc_rsync_with_timeout(&[
        "--timeout=30",
        &rsync_path,
        &remote_source,
        &dest_file.to_string_lossy(),
    ]);

    let output = output.expect("SSH pull timed out - possible deadlock");
    if output.status.success() {
        assert!(dest_file.exists(), "Destination file should exist");
        let content = fs::read_to_string(&dest_file).expect("Failed to read dest file");
        assert_eq!(content, "Test content 2");
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("SSH pull failed: {stderr}");
    }
}

#[test]
#[ignore = "requires an SSH server on localhost that accepts key-based login"]
fn test_ssh_push_recursive_directory() {
    if !ssh_localhost_available() {
        eprintln!("SSH recursive push test skipped: localhost SSH not available");
        return;
    }

    let source_dir = setup_test_directory();
    let dest_dir = TempDir::new().expect("Failed to create dest directory");

    let remote_dest = format!("localhost:{}/", dest_dir.path().display());
    let source_path = format!("{}/", source_dir.path().display());
    let rsync_path = rsync_path_arg();

    let output = run_oc_rsync_with_timeout(&[
        "--timeout=30",
        &rsync_path,
        "-r",
        &source_path,
        &remote_dest,
    ]);

    let output = output.expect("SSH recursive push timed out - possible deadlock");
    if output.status.success() {
        assert!(dest_dir.path().join("file1.txt").exists());
        assert!(dest_dir.path().join("file2.txt").exists());
        assert!(dest_dir.path().join("subdir").join("file3.txt").exists());
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("SSH recursive push failed: {stderr}");
    }
}

#[test]
fn test_ssh_operand_detection() {
    // This test verifies that SSH operands are correctly detected
    // without requiring an actual SSH connection

    use core::client::remote::operand_is_remote;
    use std::ffi::OsString;

    // Test various SSH operand formats
    assert!(operand_is_remote(&OsString::from("host:path")));
    assert!(operand_is_remote(&OsString::from("user@host:path")));
    assert!(operand_is_remote(&OsString::from(
        "user@host:/absolute/path"
    )));
    assert!(operand_is_remote(&OsString::from("[::1]:path")));
    assert!(operand_is_remote(&OsString::from(
        "user@[2001:db8::1]:path"
    )));
    assert!(operand_is_remote(&OsString::from(
        "rsync://host/module/path"
    )));
    assert!(operand_is_remote(&OsString::from("ssh://host/path")));
    assert!(operand_is_remote(&OsString::from(
        "ssh://user@host/path/to/file"
    )));
    assert!(operand_is_remote(&OsString::from(
        "ssh://user@host:2222/path"
    )));
    assert!(operand_is_remote(&OsString::from("ssh://host/~/data")));
    assert!(operand_is_remote(&OsString::from("host::module/path")));

    // Test non-remote operands
    assert!(!operand_is_remote(&OsString::from("local/path")));
    assert!(!operand_is_remote(&OsString::from("/absolute/local/path")));
    assert!(!operand_is_remote(&OsString::from("./relative/path")));

    #[cfg(windows)]
    {
        // Windows drive letters should not be detected as remote
        assert!(!operand_is_remote(&OsString::from("C:\\path")));
        assert!(!operand_is_remote(&OsString::from("D:/path")));
    }
}

#[test]
fn test_transfer_role_detection() {
    use core::client::remote::{RemoteOperands, RemoteRole, TransferSpec, determine_transfer_role};
    use std::ffi::OsString;

    // Test push detection (local → remote)
    let sources = vec![OsString::from("local.txt")];
    let destination = OsString::from("host:remote.txt");
    let result = determine_transfer_role(&sources, &destination).expect("Should detect push");
    assert_eq!(result.role(), RemoteRole::Sender);
    match result {
        TransferSpec::Push {
            local_sources,
            remote_dest,
        } => {
            assert_eq!(local_sources, vec!["local.txt"]);
            assert_eq!(remote_dest, "host:remote.txt");
        }
        TransferSpec::Pull { .. } => panic!("Expected Push transfer"),
    }

    // Test pull detection (remote → local)
    let sources = vec![OsString::from("host:remote.txt")];
    let destination = OsString::from("local.txt");
    let result = determine_transfer_role(&sources, &destination).expect("Should detect pull");
    assert_eq!(result.role(), RemoteRole::Receiver);
    match result {
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            assert_eq!(local_dest, "local.txt");
            assert_eq!(
                remote_sources,
                RemoteOperands::Single(OsString::from("host:remote.txt"))
            );
        }
        TransferSpec::Push { .. } => panic!("Expected Pull transfer"),
    }

    // Test multiple local sources with remote destination
    let sources = vec![OsString::from("file1.txt"), OsString::from("file2.txt")];
    let destination = OsString::from("host:/dest/");
    let result = determine_transfer_role(&sources, &destination).expect("Should detect push");
    assert_eq!(result.role(), RemoteRole::Sender);
    match result {
        TransferSpec::Push {
            local_sources,
            remote_dest: _,
        } => {
            assert_eq!(local_sources, vec!["file1.txt", "file2.txt"]);
        }
        TransferSpec::Pull { .. } => panic!("Expected Push transfer"),
    }

    // Remote source and remote destination: upstream main.c:1490-1493 refuses
    let sources = vec![OsString::from("host1:file")];
    let destination = OsString::from("host2:file");
    assert!(determine_transfer_role(&sources, &destination).is_err());

    // Neither remote (should use local copy)
    let sources = vec![OsString::from("file1.txt")];
    let destination = OsString::from("file2.txt");
    assert!(determine_transfer_role(&sources, &destination).is_err());

    // Mixed remote and local sources (not supported)
    let sources = vec![
        OsString::from("local.txt"),
        OsString::from("host:remote.txt"),
    ];
    let destination = OsString::from("dest/");
    assert!(determine_transfer_role(&sources, &destination).is_err());
}

#[test]
fn test_remote_invocation_builder() {
    use core::client::{
        ClientConfig,
        remote::{RemoteInvocationBuilder, RemoteRole},
    };

    // Test sender (push) invocation — no --sender flag (upstream options.c:2662)
    let config = ClientConfig::builder()
        .recursive(true)
        .times(true)
        .permissions(true)
        .build();

    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    assert_eq!(args[0].to_string_lossy(), "rsync");
    assert_eq!(args[1].to_string_lossy(), "--server");

    // Push: no --sender flag, flags come right after --server
    let flag_string = args[2].to_string_lossy();
    assert!(flag_string.starts_with('-'));
    assert!(
        flag_string.contains('r'),
        "Should contain 'r' for recursive"
    );
    assert!(flag_string.contains('t'), "Should contain 't' for times");
    assert!(
        flag_string.contains('p'),
        "Should contain 'p' for permissions"
    );

    assert_eq!(args[args.len() - 2].to_string_lossy(), ".");
    assert_eq!(args[args.len() - 1].to_string_lossy(), "/remote/path");

    // Test receiver (pull) invocation — SHOULD have --sender flag
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    assert_eq!(args[0].to_string_lossy(), "rsync");
    assert_eq!(args[1].to_string_lossy(), "--server");
    assert_eq!(args[2].to_string_lossy(), "--sender");

    // Flag string comes after --sender for pull
    let flag_string = args[3].to_string_lossy();
    assert!(flag_string.starts_with('-'));
}

#[test]
fn test_custom_remote_shell_config() {
    use core::client::ClientConfig;

    // Create config with custom remote shell
    let config = ClientConfig::builder()
        .set_remote_shell(vec!["ssh", "-p", "2222", "-i", "/path/to/key"])
        .build();

    // Verify the remote shell is stored correctly
    let shell_args = config.remote_shell().expect("remote_shell should be Some");
    assert_eq!(shell_args.len(), 5);
    assert_eq!(shell_args[0].to_string_lossy(), "ssh");
    assert_eq!(shell_args[1].to_string_lossy(), "-p");
    assert_eq!(shell_args[2].to_string_lossy(), "2222");
    assert_eq!(shell_args[3].to_string_lossy(), "-i");
    assert_eq!(shell_args[4].to_string_lossy(), "/path/to/key");
}

#[test]
fn test_custom_rsync_path_config() {
    use core::client::ClientConfig;

    // Create config with custom rsync path
    let config = ClientConfig::builder()
        .set_rsync_path("/opt/rsync/bin/rsync")
        .build();

    // Verify the rsync path is stored correctly
    let rsync_path = config.rsync_path().expect("rsync_path should be Some");
    assert_eq!(rsync_path.to_string_lossy(), "/opt/rsync/bin/rsync");
}

#[test]
fn test_remote_invocation_with_custom_rsync_path() {
    use core::client::{
        ClientConfig,
        remote::invocation::{RemoteInvocationBuilder, RemoteRole},
    };

    // Create config with custom rsync path
    let config = ClientConfig::builder()
        .set_rsync_path("/usr/local/bin/rsync")
        .build();

    // Build invocation for sender (push) role — no --sender flag
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    // First argument should be the custom rsync path, not "rsync"
    assert_eq!(args[0].to_string_lossy(), "/usr/local/bin/rsync");
    assert_eq!(args[1].to_string_lossy(), "--server");
    // No --sender for push; flags come next
    assert!(args[2].to_string_lossy().starts_with('-'));
}

#[test]
fn test_remote_invocation_with_default_rsync_path() {
    use core::client::{
        ClientConfig,
        remote::invocation::{RemoteInvocationBuilder, RemoteRole},
    };

    // Create config without custom rsync path
    let config = ClientConfig::builder().build();

    // Build invocation for sender role
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Sender);
    let args = builder.build(std::ffi::OsStr::new("/remote/path"));

    // First argument should be default "rsync"
    assert_eq!(args[0].to_string_lossy(), "rsync");
    assert_eq!(args[1].to_string_lossy(), "--server");
}

#[test]
fn test_multiple_sources_same_host() {
    use core::client::remote::{RemoteOperands, RemoteRole, TransferSpec, determine_transfer_role};
    use std::ffi::OsString;

    let sources = vec![
        OsString::from("host:/file1"),
        OsString::from("host:/file2"),
        OsString::from("host:/dir/file3"),
    ];
    let destination = OsString::from("local/");

    let result = determine_transfer_role(&sources, &destination).expect("Should succeed");

    assert_eq!(result.role(), RemoteRole::Receiver);
    match result {
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            assert_eq!(local_dest, "local/");
            assert_eq!(
                remote_sources,
                RemoteOperands::Multiple(vec![
                    OsString::from("host:/file1"),
                    OsString::from("host:/file2"),
                    OsString::from("host:/dir/file3"),
                ])
            );
        }
        TransferSpec::Push { .. } => panic!("Expected Pull transfer"),
    }
}

#[test]
fn test_multiple_sources_with_user_same_host() {
    use core::client::remote::{RemoteOperands, RemoteRole, TransferSpec, determine_transfer_role};
    use std::ffi::OsString;

    let sources = vec![
        OsString::from("user@host:/file1"),
        OsString::from("user@host:/file2"),
    ];
    let destination = OsString::from("local/");

    let result = determine_transfer_role(&sources, &destination).expect("Should succeed");

    assert_eq!(result.role(), RemoteRole::Receiver);
    match result {
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            assert_eq!(local_dest, "local/");
            assert_eq!(
                remote_sources,
                RemoteOperands::Multiple(vec![
                    OsString::from("user@host:/file1"),
                    OsString::from("user@host:/file2"),
                ])
            );
        }
        TransferSpec::Push { .. } => panic!("Expected Pull transfer"),
    }
}

#[test]
fn test_multiple_sources_different_hosts_error() {
    use core::client::remote::determine_transfer_role;
    use std::ffi::OsString;

    let sources = vec![
        OsString::from("host1:/file1"),
        OsString::from("host2:/file2"),
    ];
    let destination = OsString::from("local/");

    let result = determine_transfer_role(&sources, &destination);
    assert!(result.is_err(), "Should reject different hosts");

    let err = result.unwrap_err();
    // upstream: main.c:1596-1597 compares the whole `user@host`.
    assert_eq!(err.exit_code(), 1, "{err}");
    assert_eq!(
        err.cause_line(),
        Some("All source args must come from the same machine."),
        "{err}"
    );
}

#[test]
fn test_multiple_sources_user_mismatch_error() {
    use core::client::remote::determine_transfer_role;
    use std::ffi::OsString;

    let sources = vec![
        OsString::from("alice@host:/file1"),
        OsString::from("bob@host:/file2"),
    ];
    let destination = OsString::from("local/");

    let result = determine_transfer_role(&sources, &destination);
    assert!(result.is_err(), "Should reject different usernames");

    let err = result.unwrap_err();
    // upstream: main.c:1596-1597 compares the whole `user@host`.
    assert_eq!(err.exit_code(), 1, "{err}");
    assert_eq!(
        err.cause_line(),
        Some("All source args must come from the same machine."),
        "{err}"
    );
}

#[test]
fn test_multiple_sources_mixed_explicit_implicit_user_error() {
    use core::client::remote::determine_transfer_role;
    use std::ffi::OsString;

    let sources = vec![
        OsString::from("user@host:/file1"),
        OsString::from("host:/file2"),
    ];
    let destination = OsString::from("local/");

    let result = determine_transfer_role(&sources, &destination);
    assert!(
        result.is_err(),
        "Should reject mixed explicit/implicit username"
    );

    let err = result.unwrap_err();
    // upstream: main.c:1596-1597 compares the whole `user@host`.
    assert_eq!(err.exit_code(), 1, "{err}");
    assert_eq!(
        err.cause_line(),
        Some("All source args must come from the same machine."),
        "{err}"
    );
}

/// Runs `binary` on a pull whose later source has no hostspec and returns
/// its exit code and the stderr lines before the trailer.
fn local_arg_refusal(binary: &std::path::Path) -> (Option<i32>, Vec<String>) {
    let dir = TempDir::new().expect("tempdir");
    let output = std::process::Command::new(binary)
        .current_dir(dir.path())
        .args(["-e", "false", "host:/a", "/local/b", "dst"])
        .output()
        .expect("run binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stderr
        .lines()
        .take_while(|line| !line.contains("error: syntax or usage error"))
        .map(str::to_owned)
        .collect();
    (output.status.code(), lines)
}

/// A later pull source without a hostspec is refused before any connection,
/// with upstream's two lines and exit 1 (main.c:1588-1593, RERR_SYNTAX).
#[test]
fn a_later_source_without_a_hostspec_is_refused_like_upstream() {
    let expected = vec![
        "Unexpected local arg: /local/b".to_owned(),
        "If arg is a remote file/dir, prefix it with a colon (:).".to_owned(),
    ];
    assert_eq!(
        local_arg_refusal(&oc_rsync_binary()),
        (Some(1), expected.clone())
    );

    let Some(upstream) =
        test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
    else {
        return;
    };
    assert_eq!(local_arg_refusal(upstream.binary()), (Some(1), expected));
}

#[test]
fn test_single_remote_source_returns_single_variant() {
    use core::client::remote::{RemoteOperands, RemoteRole, TransferSpec, determine_transfer_role};
    use std::ffi::OsString;

    let sources = vec![OsString::from("host:/single/file")];
    let destination = OsString::from("local/");

    let result = determine_transfer_role(&sources, &destination).expect("Should succeed");

    assert_eq!(result.role(), RemoteRole::Receiver);
    match result {
        TransferSpec::Pull {
            remote_sources,
            local_dest,
        } => {
            assert_eq!(local_dest, "local/");
            assert_eq!(
                remote_sources,
                RemoteOperands::Single(OsString::from("host:/single/file"))
            );
        }
        TransferSpec::Push { .. } => panic!("Expected Pull transfer"),
    }
}

#[test]
fn test_remote_invocation_with_multiple_paths() {
    use core::client::{ClientConfig, remote::RemoteInvocationBuilder, remote::RemoteRole};
    use transfer::setup::build_capability_string_suffix;

    let config = ClientConfig::builder().build();
    let builder = RemoteInvocationBuilder::new(&config, RemoteRole::Receiver);
    let args = builder.build_with_paths(&[
        std::ffi::OsStr::new("/path1"),
        std::ffi::OsStr::new("/path2"),
        std::ffi::OsStr::new("/path3"),
    ]);

    assert_eq!(args[0].to_string_lossy(), "rsync");
    assert_eq!(args[1].to_string_lossy(), "--server");
    // Receiver (pull) -> --sender flag present
    assert_eq!(args[2].to_string_lossy(), "--sender");
    let flags_idx = 3;
    let flags = args[flags_idx].to_string_lossy();
    assert!(flags.starts_with('-'));
    // upstream: options.c:2969 - server_options() embeds maybe_add_e_option()
    // in the compact flag string (e.g. `-re.iLsfxCIvu`), not a separate
    // argument; options.c:3220-3221 adds i whenever compat.c:162-180
    // set_allow_inc_recurse() leaves it enabled, which a recursive pull does.
    let expected_suffix = build_capability_string_suffix(true);
    assert!(
        flags.ends_with(&expected_suffix),
        "capability suffix '{expected_suffix}' must be embedded in flag string: {flags}"
    );
    let dot_idx = flags_idx + 1;
    assert_eq!(args[dot_idx].to_string_lossy(), ".");
    // Paths come after "."
    assert_eq!(args[dot_idx + 1].to_string_lossy(), "/path1");
    assert_eq!(args[dot_idx + 2].to_string_lossy(), "/path2");
    assert_eq!(args[dot_idx + 3].to_string_lossy(), "/path3");
}
