//! `--timeout` with a remote shell whose server stops answering.
//!
//! The fake server sends its protocol version and nothing more, or not even that, so
//! the timeout has to end the run. It goes away after 30 seconds, which ends a client
//! without one as well, but with another exit code.
//!
//! upstream: io.c check_timeout(), rsync.c who_am_i()

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// WHY: a user, or a script, that looks for rsync's line and exit code must find
/// them, and the line once. The client has to give up by itself: killing the
/// remote shell to end a blocked read would report that instead.
#[test]
fn a_silent_remote_side_ends_the_client_with_the_line_of_rsync() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let shells = [
        ("no-version", "exec sleep 30"),
        ("version", "printf '\\037\\000\\000\\000'\nexec sleep 30"),
    ]
    .map(|(name, script)| {
        let shell = root.join(name);
        fs::write(&shell, format!("#!/bin/sh\n{script}\n")).expect("write the fake shell");
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");
        shell
    });
    let file = root.join("file");
    fs::write(&file, b"data").expect("write source");
    let file = file.display().to_string();
    let here = format!("{}/", root.join("new").display());

    for shell in &shells {
        let silence = shell.display();
        for (from, to, who) in [
            (file.as_str(), "localhost:/nowhere/", "sender"),
            ("localhost:/nowhere/file", here.as_str(), "Receiver"),
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
                .arg("-e")
                .arg(shell)
                .args(["--timeout=1", from, to])
                .output()
                .expect("run oc-rsync");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let context = format!("{silence}: {who}: {stderr}");
            assert_eq!(output.status.code(), Some(30), "{context}");
            let lines: Vec<_> = stderr
                .lines()
                .filter(|line| line.contains("io timeout"))
                .collect();
            let [line] = lines[..] else {
                panic!("one line for the timeout: {context}");
            };
            // The seconds are those without any I/O: more on a busy machine.
            let seconds = line
                .strip_prefix(&format!("[{who}] io timeout after "))
                .and_then(|rest| rest.strip_suffix(" seconds -- exiting"))
                .and_then(|seconds| seconds.parse::<u64>().ok());
            assert!(seconds.is_some_and(|seconds| seconds >= 1), "{context}");
        }
    }
}
