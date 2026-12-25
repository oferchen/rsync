//! A client without a short option reaches the path it names in a daemon.
//!
//! Below protocol 30 no letters follow the `-` then. A daemon takes a lone `-`
//! for the first path: a push wrote to the root of the module and overwrote a
//! file there, exit 0, and a pull failed.
//!
//! upstream: options.c:2971-2972 - the word is sent only when it holds a letter.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use test_support::oc_rsync_bin;
use test_support::upstream_compat::{UpstreamVersion, require_upstream_rsync};

#[test]
fn a_push_and_a_pull_reach_the_named_path() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let oc = oc_rsync_bin();
    for client in [upstream.binary(), oc.as_path()] {
        for protocol in [28, 29, 30] {
            for options in [&[][..], &["--stats"], &["-s"], &["-t"]] {
                let label = format!("{} {protocol} {options:?}", client.display());
                let temp = tempfile::tempdir().expect("tempdir");
                let write = |name: &str, text: &str| {
                    fs::write(temp.path().join(name), text).expect("write");
                };
                let read =
                    |name: &str| fs::read_to_string(temp.path().join(name)).unwrap_or_default();
                fs::create_dir_all(temp.path().join("m/dst")).expect("mkdir");
                write("m/f", "in the root");
                write("m/dst/f", "old");
                write("f", "new data");
                write(
                    "conf",
                    &format!(
                        "use chroot = no\n[m]\npath = {}\nread only = no\n",
                        temp.path().join("m").display()
                    ),
                );
                let run = |from: &str, to: &str| {
                    let daemon = format!(
                        "{} --daemon --config={} --protocol={protocol}",
                        upstream.binary().display(),
                        temp.path().join("conf").display()
                    );
                    run_client(client, temp.path(), &daemon, options, [from, to], &label);
                };

                run("f", "rsync://localhost/m/dst/");
                assert_eq!(read("m/f"), "in the root", "{label}");
                assert_eq!(read("m/dst/f"), "new data", "{label}");

                run("rsync://localhost/m/dst/f", "pulled");
                assert_eq!(read("pulled"), "new data", "{label}");
            }
        }
    }
}

fn run_client(
    client: &Path,
    dir: &Path,
    daemon: &str,
    options: &[&str],
    operands: [&str; 2],
    label: &str,
) {
    let output = Command::new(client)
        .current_dir(dir)
        .env("RSYNC_CONNECT_PROG", daemon)
        .arg("--timeout=20")
        .args(options)
        .args(operands)
        .output()
        .expect("run the client");
    assert!(
        output.status.success(),
        "{label} {operands:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
