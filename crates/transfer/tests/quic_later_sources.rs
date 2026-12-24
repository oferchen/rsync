//! A pull with several `quic://` sources uses one connection, so every source
//! must name the same machine, port and user, as for `rsync://`
//! (upstream: main.c:1776-1800). Reading a later source from the first host
//! gives the wrong file, and `--remove-source-files` deletes it there.
//!
//! The daemons log to stderr. The test waits for the line of its last request
//! as an event, so no wait depends on how fast the host is.

#![cfg(all(unix, feature = "quic"))]

use std::fs;
use std::io::PipeReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;
use test_support::LogLines;
use test_support::oc_daemon::OcDaemon;

const FILES: [&str; 3] = ["x", "y", "last"];

/// A QUIC daemon whose module `mod` holds [`FILES`], each with the daemon's name.
struct Host {
    module: PathBuf,
    daemon: OcDaemon,
    log: LogLines,
}

impl Host {
    /// Forks the daemon. [`Host::ready`] starts a thread for its log, so every
    /// daemon is forked before the first of them.
    fn fork(root: &Path, name: &str) -> (PathBuf, OcDaemon, PipeReader) {
        let dir = root.join(name);
        let module = dir.join("mod");
        fs::create_dir_all(&module).expect("mkdir");
        for file in FILES {
            fs::write(module.join(file), format!("{file} of {name}")).expect("file");
        }
        let config = dir.join("rsyncd.conf");
        let text = format!(
            "pid file = {dir}/pid\nlock file = {dir}/lock\nlog file = /dev/stderr\n\
             use chroot = false\nquic cert file = {root}/cert.pem\n\
             quic key file = {root}/key.pem\n[mod]\npath = {module}\nread only = false\n",
            dir = dir.display(),
            root = root.display(),
            module = module.display(),
        );
        fs::write(&config, text).expect("config");
        let (daemon, stderr) = OcDaemon::builder(&config)
            .quic()
            .spawn_capturing_stderr()
            .expect("start the daemon");
        (module, daemon, stderr)
    }

    fn ready((module, daemon, stderr): (PathBuf, OcDaemon, PipeReader)) -> Self {
        let mut log = LogLines::spawn(stderr);
        let serving = format!("QUIC listener serving on 127.0.0.1:{}", daemon.quic_port());
        log.wait_for(&serving).expect("QUIC listener");
        Self {
            module,
            daemon,
            log,
        }
    }

    /// `[USER@]HOST:PORT` of this daemon.
    fn at(&self, host: &str) -> String {
        format!("{host}:{}", self.daemon.quic_port())
    }

    /// The number of sessions up to the one that asked for `last`.
    fn sessions(&mut self) -> usize {
        self.log.wait_for("rsync on mod/last").expect("last pull");
        let lines = self.log.seen().iter();
        lines.filter(|line| line.contains("connect from")).count()
    }
}

/// Pulls `sources` into a new directory; returns the output and the contents of
/// the files `x`, `y` and `last` that arrived.
fn pull(root: &Path, options: &[&str], sources: &[&str]) -> (Output, Vec<String>) {
    let dest = tempfile::tempdir_in(root).expect("dest");
    let output = Command::new(test_support::oc_rsync_bin())
        .args(["-r", "-4", "--quic-ca"])
        .arg(root.join("cert.pem"))
        .args(options)
        .args(sources)
        .arg(dest.path())
        .stdin(Stdio::null())
        .output()
        .expect("client");
    let copied = FILES.iter();
    let copied = copied.filter_map(|file| fs::read_to_string(dest.path().join(file)).ok());
    (output, copied.collect())
}

#[test]
fn later_quic_sources_name_the_host_of_the_first_one() {
    let root = TempDir::new().expect("tempdir");
    let root = root.path();
    let pem = test_support::quic_cert::localhost_self_signed();
    fs::write(root.join("cert.pem"), pem.cert_pem.as_bytes()).expect("cert");
    fs::write(root.join("key.pem"), pem.key_pem.as_bytes()).expect("key");
    let [mut a, mut b] = ["a", "b"]
        .map(|name| Host::fork(root, name))
        .map(Host::ready);

    let (here, there) = (a.at("localhost"), b.at("localhost"));
    let first = format!("quic://{here}/mod/x");
    let machine = "All source args must come from the same machine.";
    let port = "All source args must use the same port number.";
    let format = "All source args must use the same hostspec format.";
    let refused = [
        (
            first.clone(),
            format!("quic://{}/mod/y", b.at("127.0.0.1")),
            machine,
        ),
        (first.clone(), format!("quic://{there}/mod/y"), port),
        (
            format!("quic://bob@{here}/mod/x"),
            format!("quic://eve@{here}/mod/y"),
            machine,
        ),
        (first.clone(), format!("quic://bob@{here}/mod/y"), machine),
        (first.clone(), format!("rsync://{here}/mod/y"), format),
        (
            format!("rsync://{here}/mod/x"),
            format!("quic://{here}/mod/y"),
            format,
        ),
    ];
    for (one, two, message) in &refused {
        let (output, copied) = pull(root, &["--remove-source-files"], &[one, two]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{one} {two}\n{stderr}");
        assert!(stderr.contains(message), "{one} {two}\n{stderr}");
        assert!(copied.is_empty(), "{one} {two}: {copied:?}");
        for file in FILES {
            assert!(a.module.join(file).exists(), "{one} {two}: {file}");
            assert!(b.module.join(file).exists(), "{one} {two}: {file}");
        }
    }

    let accepted = [
        format!("quic://{here}/mod/y"),
        "quic:///mod/y".to_owned(),
        "::mod/y".to_owned(),
        "localhost::mod/y".to_owned(),
    ];
    let mixed_case = format!("Quic://{here}/mod/x");
    let mixed_case_y = format!("QUIC://{here}/mod/y");
    let accepted = accepted.iter().map(|two| (&first, two));
    let accepted: Vec<_> = accepted.chain([(&mixed_case, &mixed_case_y)]).collect();
    for (one, two) in &accepted {
        let (output, copied) = pull(root, &[], &[one, two]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{one} {two}\n{stderr}");
        assert_eq!(copied, ["x of a", "y of a"], "{one} {two}");
    }

    // A refused command must not reach a daemon at all.
    for (host, name) in [(&here, "a"), (&there, "b")] {
        let (_, copied) = pull(root, &[], &[&format!("quic://{host}/mod/last")]);
        assert_eq!(copied, [format!("last of {name}")]);
    }
    assert_eq!(a.sessions(), accepted.len() + 1, "{}", a.log.transcript());
    assert_eq!(b.sessions(), 1, "{}", b.log.transcript());
}
