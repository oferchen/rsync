//! `RSYNC_PARTIAL_DIR` and `--partial-dir` in a run that writes in place.
//!
//! upstream: options.c:3055-3082 - an in-place run refuses a `--partial-dir`
//! option, however it is spelled, and never reads the environment variable.

use std::fs;
use std::process::{Command, Output};

/// Copies `s` over `out/s` with `options` and `RSYNC_PARTIAL_DIR=e`; returns
/// the output and the destination afterwards.
fn copy(options: &[&str]) -> (Output, String) {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::write(temp.path().join("s"), "old and new").expect("source");
    fs::create_dir(temp.path().join("out")).expect("destination");
    fs::write(temp.path().join("out/s"), "old").expect("old file");
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .current_dir(temp.path())
        .env("RSYNC_PARTIAL_DIR", "e")
        .args(options)
        .args(["s", "out/"])
        .output()
        .expect("run oc-rsync");
    let copied = fs::read_to_string(temp.path().join("out/s")).expect("destination file");
    (output, copied)
}

#[test]
fn an_in_place_run_does_not_read_the_environment_variable() {
    for options in [
        ["--partial", "--inplace"],
        ["--partial", "--append"],
        ["--partial", "--append-verify"],
        ["--partial", "--write-devices"],
        ["-P", "--inplace"],
    ] {
        let (output, copied) = copy(&options);
        assert_eq!(output.status.code(), Some(0), "{options:?}: {output:?}");
        assert_eq!(copied, "old and new", "{options:?}");
    }
}

#[test]
fn an_in_place_run_refuses_every_spelling_of_the_option() {
    for (options, mode) in [
        (["--inplace", "--partial-dir=p", "--no-partial"], "inplace"),
        (["--inplace", "--partial-dir=.", "--partial"], "inplace"),
        (["--append", "--partial-dir=", "--partial"], "append"),
    ] {
        let (output, copied) = copy(&options);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{options:?}: {stderr}");
        assert!(
            stderr.contains(&format!("--{mode} cannot be used with --partial-dir")),
            "{options:?}: {stderr}"
        );
        assert_eq!(copied, "old", "{options:?}");
    }
}

/// Runs a push with `options` through a remote shell that only writes down its
/// arguments, and returns them.
#[cfg(unix)]
fn server_arguments(options: &[&str]) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let shell = temp.path().join("rsh");
    fs::write(&shell, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").expect("shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("mode");
    fs::write(temp.path().join("s"), "data").expect("source");
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .current_dir(temp.path())
        .env_remove("RSYNC_PARTIAL_DIR")
        .args(options)
        .arg("-e")
        .arg(&shell)
        .args(["s", "host:dst/"])
        .output()
        .expect("run oc-rsync");
    fs::read_to_string(temp.path().join("rsh.args"))
        .unwrap_or_else(|error| panic!("{options:?} started no server: {error}: {output:?}"))
        .lines()
        .map(str::to_owned)
        .collect()
}

/// upstream: options.c:3070, :3628-3629 - an in-place run clears
/// `keep_partial`, so `--partial` does not reach the server.
#[cfg(unix)]
#[test]
fn an_in_place_push_does_not_send_partial() {
    for (options, sent) in [
        (["--partial", "--inplace"], false),
        (["--partial", "--append"], false),
        (["--partial", "--append-verify"], false),
        (["--partial", "--write-devices"], false),
        (["-P", "--inplace"], false),
        (["--partial", "--no-inplace"], true),
    ] {
        let arguments = server_arguments(&options);
        assert_eq!(
            arguments.iter().any(|argument| argument == "--partial"),
            sent,
            "{options:?} sent {arguments:?}"
        );
    }
}
