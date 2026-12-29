//! A daemon whose seccomp filter is on passes over a filter file that its user
//! may not read, as it does without the filter.
//!
//! For a filter file above the requested directory the daemon asks the kernel
//! whether the modes or its own sandbox refused the read. A filter that refuses
//! the question itself would end every such transfer.
//!
//! upstream: exclude.c:1721-1741 parse_filter_file()

#![cfg(all(target_os = "linux", feature = "daemon-seccomp"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use test_support::oc_daemon::OcDaemon;

#[test]
fn a_filter_file_of_mode_000_above_the_request_is_passed_over() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    fs::create_dir_all(root.join("m/d")).expect("mkdir");
    for name in ["a", "secret"] {
        fs::write(root.join("m/d").join(name), "data\n").expect("write");
    }
    let rules = root.join("m/.rules");
    fs::write(&rules, "- secret\n").expect("write");
    fs::set_permissions(&rules, fs::Permissions::from_mode(0o000)).expect("chmod");
    // Root reads the file whatever its mode is, and so does the daemon.
    let hidden = fs::read(&rules).is_ok();
    let at = root.display();
    fs::write(
        root.join("conf"),
        format!("use chroot = no\nlog file = {at}/log\n[m]\npath = {at}/m\nfilter = : /.rules\n"),
    )
    .expect("write");

    let daemon = OcDaemon::builder(root.join("conf"))
        .spawn()
        .expect("spawn daemon");
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .arg("-r")
        .arg(format!("rsync://127.0.0.1:{}/m/d/", daemon.port()))
        .arg(root.join("out"))
        .output()
        .expect("run client");

    let log = fs::read_to_string(root.join("log")).expect("daemon log");
    assert!(log.contains("seccomp BPF filter engaged"), "log:\n{log}");
    assert_eq!(output.status.code(), Some(0), "{output:?}\nlog:\n{log}");
    assert!(root.join("out/a").exists(), "{output:?}");
    assert_eq!(root.join("out/secret").exists(), !hidden, "{output:?}");
}
