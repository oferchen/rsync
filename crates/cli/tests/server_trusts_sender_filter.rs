//! A server that receives does not check the names it gets against the filter
//! rules its client passed with `-M`.
//!
//! Such rules protect files from deletion on the receiving side. The client
//! that sends them also sends the files, so a name they match is no sign of a
//! misbehaving sender.
//!
//! upstream: options.c:2730-2731 sets `trust_sender_filter` for `trust_sender
//! || am_server || read_batch`, and flist.c:1367-1371 refuses an excluded name
//! only without it. The refusal stays for a client that pulls, and a module's
//! own `exclude` still refuses each file it hides (generator.c:1700-1711).
//!
//! Every cell asserts the rsync 3.5.2 result. When the 3.5.2 oracle resolves
//! (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under `OC_RSYNC_UPSTREAM_COMPAT=1`),
//! each cell also runs with 3.5.2 at either end and at both.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// How the client reaches the server.
#[derive(Clone, Copy, Debug)]
enum Transport {
    /// The module `m`, which has no rules of its own.
    Daemon,
    /// The module `hidden`, whose `exclude` hides the file `f`.
    HidingDaemon,
    RemoteShell,
}

const PROTOCOLS: [&str; 2] = ["--protocol=33", "--protocol=29"];

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

/// The names and contents in `dir`, sorted.
fn contents(dir: &Path) -> String {
    let mut files: Vec<String> = fs::read_dir(dir)
        .expect("read destination")
        .map(|entry| {
            let entry = entry.expect("destination entry");
            let text = fs::read_to_string(entry.path()).expect("read file");
            format!("{}={text}", entry.file_name().to_string_lossy())
        })
        .collect();
    files.sort();
    files.join(" ")
}

/// A sending and a receiving directory, and the ways to reach the far one.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    /// `from/f` is new; `to` holds an older `f` of another size, the extra
    /// file `x` and the rule file `rules`, which excludes `f`.
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::create_dir(root.join("from")).expect("mkdir from");
        fs::create_dir(root.join("to")).expect("mkdir to");
        fs::write(root.join("from/f"), "new").expect("write source");
        fs::write(root.join("to/f"), "older").expect("write old copy");
        fs::write(root.join("to/x"), "extra").expect("write extra file");
        fs::write(root.join("to/rules"), "f").expect("write rule file");
        script(&root.join("rsh"), "shift\nexec sh -c \"$*\"");
        fs::write(
            root.join("rsyncd.conf"),
            format!(
                "use chroot = no\n[m]\npath = {0}/to\nread only = no\n\
                 [hidden]\npath = {0}/to\nread only = no\nexclude = /f\n",
                root.display()
            ),
        )
        .expect("write config");
        Self { dir }
    }

    fn push(&self, client: &Path, server: &Path, transport: Transport, options: &[&str]) -> Output {
        let root = self.dir.path().display();
        let mut command = Command::new(client);
        command.arg("-rt").args(options);
        let destination = match transport {
            Transport::RemoteShell => {
                command
                    .arg(format!("--rsh={root}/rsh"))
                    .arg(format!("--rsync-path={}", server.display()));
                format!("h:{root}/to/")
            }
            Transport::Daemon | Transport::HidingDaemon => {
                let shell = self.dir.path().join("daemon-rsh");
                script(
                    &shell,
                    &format!(
                        "exec \"{}\" --config={root}/rsyncd.conf --server --daemon .",
                        server.display()
                    ),
                );
                command.arg(format!("--rsh={}", shell.display()));
                match transport {
                    Transport::HidingDaemon => "h::hidden/".to_owned(),
                    _ => "h::m/".to_owned(),
                }
            }
        };
        command
            .arg(format!("{root}/from/"))
            .arg(destination)
            .output()
            .expect("run client")
    }

    fn received(&self) -> String {
        contents(&self.dir.path().join("to"))
    }
}

/// Calls `check` with a name, a client and a server for every pairing.
fn every_pairing(check: impl Fn(&str, &Path, &Path)) {
    let mut binaries: Vec<(&str, PathBuf)> = vec![("oc", oc_rsync_bin())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        binaries.push(("3.5.2", upstream.binary().to_path_buf()));
    }
    for (client_name, client) in &binaries {
        for (server_name, server) in &binaries {
            check(
                &format!("{client_name} client, {server_name} server"),
                client,
                server,
            );
        }
    }
}

/// Pushes under each rule set, deletion timing and protocol. The file must
/// arrive, and the extra files the rules do not protect must go.
fn assert_copied(transport: Transport, rows: &[(&[&str], &str)]) {
    every_pairing(|pair, client, server| {
        for (rules, expected) in rows {
            for timing in ["--delete", "--delete-after"] {
                for protocol in PROTOCOLS {
                    let fixture = Fixture::new();
                    let mut options = vec![timing, protocol];
                    options.extend_from_slice(rules);
                    let output = fixture.push(client, server, transport, &options);
                    assert_eq!(
                        (output.status.code(), fixture.received().as_str()),
                        (Some(0), *expected),
                        "{pair}, {transport:?}, {options:?}: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
        }
    });
}

#[test]
fn a_daemon_accepts_a_file_that_a_remote_rule_excludes() {
    assert_copied(
        Transport::Daemon,
        &[
            (&["-M--exclude=f"], "f=new"),
            (&["-M--filter=-_f"], "f=new"),
            (&["-M--exclude-from=/rules"], "f=new"),
            (&["-M--include=x", "-M--exclude=*"], "f=new rules=f"),
        ],
    );
}

#[test]
fn a_remote_shell_server_accepts_a_file_that_a_remote_rule_excludes() {
    assert_copied(
        Transport::RemoteShell,
        &[
            (&["-M--exclude=f"], "f=new"),
            (&["-M--filter=-_f"], "f=new"),
            (&["-M--include=x", "-M--exclude=*"], "f=new rules=f"),
        ],
    );
}

/// The module's own rules are a separate check and still hold: the file is
/// refused by name, and the rest of the run goes on.
#[test]
fn a_module_exclude_still_refuses_the_file() {
    every_pairing(|pair, client, server| {
        for timing in ["--delete", "--delete-after"] {
            for protocol in PROTOCOLS {
                let fixture = Fixture::new();
                let options = [timing, protocol, "-M--exclude=f"];
                let output = fixture.push(client, server, Transport::HidingDaemon, &options);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_eq!(
                    fixture.received(),
                    "f=older",
                    "{pair}, {options:?}: {stderr}"
                );
                assert!(
                    stderr
                        .lines()
                        .any(|line| line == "ERROR: daemon refused to receive file \"f\""),
                    "{pair}, {options:?}: the refusal is missing: {stderr}"
                );
            }
        }
    });
}

/// A client that pulls still refuses a name its own rules exclude. The sender
/// has `--include=f` from `-M` ahead of the client's `--exclude=f`, so it sends
/// the file.
#[test]
fn a_pulling_client_still_refuses_an_excluded_name() {
    every_pairing(|pair, client, server| {
        for protocol in PROTOCOLS {
            let fixture = Fixture::new();
            let root = fixture.dir.path().display();
            let output = Command::new(client)
                .args(["-rt", "--delete", protocol, "-M--include=f", "--exclude=f"])
                .arg(format!("--rsh={root}/rsh"))
                .arg(format!("--rsync-path={}", server.display()))
                .arg(format!("h:{root}/from/"))
                .arg(format!("{root}/to/"))
                .output()
                .expect("run client");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(4),
                "{pair}, {protocol}: {stderr}"
            );
            assert!(
                stderr
                    .lines()
                    .any(|line| line == "ERROR: rejecting excluded file-list name: f"),
                "{pair}, {protocol}: the refusal is missing: {stderr}"
            );
            assert_eq!(
                fixture.received(),
                "f=older rules=f x=extra",
                "{pair}, {protocol}: the destination changed"
            );
        }
    });
}
