//! A daemon's `--bwlimit` paces what the daemon sends in a transfer.
//!
//! The texts before the transfer are not limited, so nothing but the transfer
//! shows whether the daemon's own limit still arrives there when the client
//! asks for none.
//!
//! # Upstream Reference
//!
//! - `options.c` `parse_arguments()` - `if (daemon_bwlimit && (!bwlimit ||
//!   bwlimit > daemon_bwlimit)) bwlimit = daemon_bwlimit;`
//! - `io.c` `sleep_for_bwlimit()`

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use test_support::inetd_server::{InetdCommand, InetdServer, reserve_port};

#[test]
fn a_pull_from_a_limited_daemon_is_paced() {
    let binary = Path::new(env!("CARGO_BIN_EXE_oc-rsync"));
    let tmp = tempfile::tempdir().expect("tempdir");
    let module = tmp.path().join("module");
    fs::create_dir(&module).expect("create module");
    // Bytes that `-z` could not shorten either; two seconds' worth.
    let content: Vec<u8> = (0..128 * 1024_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    fs::write(module.join("f"), &content).expect("write source");
    let port = reserve_port().expect("a loopback port");
    let config = tmp.path().join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "port = {port}\nuse chroot = no\n[m]\n\tpath = {}\n",
            module.display()
        ),
    )
    .expect("write config");
    let command = InetdCommand::discarding_stderr(binary)
        .expect("open /dev/null")
        .arg("--bwlimit=64")
        .arg(format!("--config={}", config.display()));
    let _daemon = InetdServer::start_reserved(port, command).expect("start daemon");

    let copy = tmp.path().join("copy");
    let started = Instant::now();
    let output = Command::new(binary)
        .arg(format!("rsync://127.0.0.1:{port}/m/f"))
        .arg(&copy)
        .output()
        .expect("run the client");
    let elapsed = started.elapsed();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read(&copy).expect("read copy"), content);
    // A lower bound only: a busy host makes the pull slower, never faster.
    // The last pieces, less than half a second's worth, need no pause.
    assert!(
        elapsed >= Duration::from_millis(1500),
        "128 KiB at 64 KiB/s arrived in {elapsed:?}"
    );
}
