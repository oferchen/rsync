//! `--compress-level` takes any number, and the codec is known only after the
//! two sides have negotiated. zlib has the levels 1 to 9. With a higher one the
//! sender aborted: the client of a push, or the daemon's process of a pull.
//!
//! upstream: token.c:101-104 - the level is brought into the range of the codec.
#![cfg(unix)]

use std::fmt::Write as _;
use std::fs;
use std::process::Command;

use test_support::oc_daemon::OcDaemon;
use test_support::oc_rsync_bin;

#[test]
fn a_transfer_with_zlib_takes_any_level() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| temp.path().join(name);
    let text = (0..20_000).fold(String::new(), |mut text, n| {
        let _ = writeln!(text, "{n}");
        text
    });
    fs::create_dir(path("m")).expect("mkdir");
    fs::write(path("m/f"), &text).expect("write");
    fs::write(
        path("conf"),
        format!(
            "use chroot = no\n[m]\npath = {}\nread only = no\n",
            path("m").display()
        ),
    )
    .expect("write config");
    let daemon = OcDaemon::builder(path("conf"))
        .env("OC_RSYNC_DAEMON_SECCOMP", "0")
        .spawn()
        .expect("spawn daemon");
    let url = |name: &str| format!("rsync://127.0.0.1:{}/m/{name}", daemon.port());
    let source = path("m/f").display().to_string();
    let batch = format!("--write-batch={}", path("batch").display());

    let mut copies = 0;
    let mut check = |options: &[&str], from: &str, to: &str, copy: &str| {
        let output = Command::new(oc_rsync_bin())
            .args(["--timeout=20", "--ignore-times"])
            .args(options)
            .args([from, to])
            .output()
            .expect("run the client");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{options:?} {from}: {stderr}");
        let copied = fs::read_to_string(path(copy)).unwrap_or_default();
        assert!(copied == text, "{options:?} {from}: other content");
        fs::remove_file(path(copy)).expect("remove the copy");
        copies += 1;
    };
    for level in ["-5", "-1", "10", "19", "255", "300"] {
        let level = format!("--compress-level={level}");
        for choice in ["zlib", "zlibx"] {
            let options = [&format!("--compress-choice={choice}")[..], &level];
            let local = path("pulled").display().to_string();
            check(&options, &url("f"), &local, "pulled");
            check(&options, &source, &url("pushed"), "m/pushed");
        }
        // Without a choice of the user, protocol 29 means zlib.
        let local = path("local").display().to_string();
        check(
            &["-z", "--protocol=29", &level, &batch],
            &source,
            &local,
            "local",
        );
    }
    assert_eq!(copies, 30);
}
