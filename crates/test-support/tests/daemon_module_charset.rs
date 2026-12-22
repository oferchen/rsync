//! A daemon module with `charset` must not change how files are numbered when
//! the client sends no `--iconv`.
//!
//! rsync 3.5.2 opens the module's converter early (clientserver.c:763-768) and
//! closes it once the client's options show no `--iconv` (:1279-1290). A daemon
//! that keeps it leaves its file list unsorted while the client sorts its own
//! (flist.c:3065, need_unsorted_flist), so file contents are stored under other
//! files' names and the transfer still exits 0.

#![cfg(all(any(target_os = "linux", target_os = "macos"), feature = "daemon"))]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use test_support::oc_daemon::OcDaemon;
use test_support::upstream_compat::{UpstreamVersion, require_upstream_rsync};

type Tree = BTreeMap<OsString, Vec<u8>>;

/// Enough names that directory read order differs from sorted order wherever
/// the filesystem does not return sorted entries.
fn fill(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    for n in 0..24 {
        let name = format!("f{n:02}");
        fs::write(dir.join(&name), format!("content of {name}")).expect("write");
    }
}

fn tree(dir: &Path) -> Tree {
    fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| {
            let entry = entry.expect("entry");
            (entry.file_name(), fs::read(entry.path()).expect("read"))
        })
        .collect()
}

struct Fixture {
    dir: tempfile::TempDir,
    daemon: OcDaemon,
}

impl Fixture {
    fn new(charset: &str) -> Self {
        let dir = tempfile::TempDir::new().expect("tempdir");
        fs::create_dir(dir.path().join("mod")).expect("mkdir");
        let config = dir.path().join("rsyncd.conf");
        fs::write(
            &config,
            format!(
                "use chroot = false\n[m]\n    path = {}\n    read only = false\n    charset = {charset}\n",
                dir.path().join("mod").display()
            ),
        )
        .expect("write config");
        let daemon = OcDaemon::builder(&config).spawn().expect("daemon");
        Self { dir, daemon }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn url(&self, path: &str) -> String {
        format!("rsync://127.0.0.1:{}/m/{path}/", self.daemon.port())
    }

    fn run(&self, client: &Path, options: &[&str], from: &str, to: &str) {
        let output = Command::new(client)
            .arg("-r")
            .args(options)
            .args([from, to])
            .output()
            .expect("run client");
        assert!(
            output.status.success(),
            "{from} -> {to}: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Pushes a tree into the module and pulls it back out, checking each leg
    /// against the source by name and content.
    fn assert_round_trip(&self, client: &Path, options: &[&str]) {
        fill(&self.path("src"));
        let expected = tree(&self.path("src"));
        let src = format!("{}/", self.path("src").display());
        self.run(client, options, &src, &self.url("pushed"));
        assert_eq!(tree(&self.path("mod/pushed")), expected, "push {options:?}");

        fill(&self.path("mod/served"));
        let pulled = format!("{}/", self.path("pulled").display());
        self.run(client, options, &self.url("served"), &pulled);
        assert_eq!(tree(&self.path("pulled")), expected, "pull {options:?}");
    }
}

#[test]
fn contents_stay_with_their_names_without_client_iconv() {
    for charset in ["utf-8", "iso-8859-1"] {
        Fixture::new(charset).assert_round_trip(&test_support::oc_rsync_bin(), &[]);
    }
}

#[test]
fn contents_stay_with_their_names_for_an_rsync_3_5_2_client() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    Fixture::new("utf-8").assert_round_trip(upstream.binary(), &[]);
}

#[test]
fn contents_stay_with_their_names_with_client_iconv() {
    Fixture::new("iso-8859-1").assert_round_trip(&test_support::oc_rsync_bin(), &["--iconv=utf-8"]);
}

/// The module's charset still applies when the client asks for conversion, and
/// only then. Linux only: APFS refuses a name that is not UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn names_are_converted_only_when_the_client_sends_iconv() {
    use std::os::unix::ffi::OsStringExt;

    let fixture = Fixture::new("iso-8859-1");
    fs::create_dir(fixture.path("src")).expect("mkdir");
    fs::write(fixture.path("src").join("caf\u{e9}"), "x").expect("write");
    let src = format!("{}/", fixture.path("src").display());
    let client = test_support::oc_rsync_bin();

    fixture.run(&client, &["--iconv=utf-8"], &src, &fixture.url("converted"));
    fixture.run(&client, &[], &src, &fixture.url("raw"));

    let names = |dir: &str| tree(&fixture.path(dir)).into_keys().collect::<Vec<_>>();
    assert_eq!(
        names("mod/converted"),
        [OsString::from_vec(b"caf\xe9".to_vec())]
    );
    assert_eq!(names("mod/raw"), [OsString::from("caf\u{e9}")]);
}
