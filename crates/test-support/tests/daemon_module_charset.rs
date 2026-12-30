//! A daemon module with `charset` must not change how files are numbered when
//! the client sends no `--iconv`.
//!
//! rsync 3.5.2 opens the module's converter early (clientserver.c:799-804) and
//! closes it once the client's options show no `--iconv` (:1315-1326). A daemon
//! that keeps it leaves its file list unsorted while the client sorts its own
//! (flist.c:3157, need_unsorted_flist), so file contents are stored under other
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

/// Creates names in an order that is neither ascending nor descending, so a
/// filesystem that lists entries in creation order, or its reverse, does not
/// return them sorted.
fn fill(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    for n in 0..24 {
        let name = format!("f{:02}", n * 7 % 24);
        fs::write(dir.join(&name), format!("content of {name}")).expect("write");
    }
}

/// Fails when the directory is listed in sorted order: the two sides would
/// then number the files alike and no test here could see the defect. APFS
/// always lists in sorted order, so only Linux can be held to this.
fn assert_listing_is_unsorted(dir: &Path) {
    let names: Vec<_> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert!(
        cfg!(not(target_os = "linux")) || !names.is_sorted(),
        "{} is listed in sorted order",
        dir.display()
    );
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
                "use chroot = false\nlog file = {}\n[m]\n    path = {}\n    read only = false\n    charset = {charset}\n",
                dir.path().join("log").display(),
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
        assert_listing_is_unsorted(&self.path("src"));
        let expected = tree(&self.path("src"));
        let src = format!("{}/", self.path("src").display());
        self.run(client, options, &src, &self.url("pushed"));
        assert_eq!(tree(&self.path("mod/pushed")), expected, "push {options:?}");

        fill(&self.path("mod/served"));
        assert_listing_is_unsorted(&self.path("mod/served"));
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

/// The value of `--backup-dir` is sent as an arg of its own and must not be
/// read as the client's `--no-iconv`.
#[test]
fn an_option_value_that_looks_like_no_iconv_keeps_the_conversion() {
    Fixture::new("iso-8859-1").assert_round_trip(
        &test_support::oc_rsync_bin(),
        &["--iconv=utf-8", "-b", "--backup-dir=--no-iconv"],
    );
}

/// Under `-s` the server parses the client's options in two passes, and only
/// the first decides how files are numbered (options.c:2516-2521). A remote
/// option that adds or clears `--iconv` arrives in the second.
const SECOND_PASS_ICONV: [&[&str]; 2] = [
    &["-s", "--iconv=utf-8", "-M--no-iconv"],
    &["-s", "-M--iconv=utf-8"],
];

#[test]
fn the_second_argument_pass_does_not_change_how_files_are_numbered() {
    for options in SECOND_PASS_ICONV {
        Fixture::new("utf-8").assert_round_trip(&test_support::oc_rsync_bin(), options);
    }
}

#[test]
fn a_remote_shell_server_numbers_files_by_the_first_argument_pass() {
    let oc = test_support::oc_rsync_bin();
    let rsync_path = format!("--rsync-path={}", oc.display());
    for options in SECOND_PASS_ICONV {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = |name: &str| dir.path().join(name);
        fill(&path("src"));
        assert_listing_is_unsorted(&path("src"));
        fs::write(path("rsh"), "shift\nexec \"$@\"\n").expect("write rsh");
        let rsh = format!("sh {}", path("rsh").display());
        let src = path("src").display().to_string();
        for (from, to, written) in [
            (
                format!("{src}/"),
                format!("h:{}/", path("pushed").display()),
                "pushed",
            ),
            (
                format!("h:{src}/"),
                format!("{}/", path("pulled").display()),
                "pulled",
            ),
        ] {
            let output = Command::new(&oc)
                .args(["-r", "-e", &rsh, &rsync_path])
                .args(options)
                .args([&from, &to])
                .output()
                .expect("run client");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{written} {options:?}: {stderr}");
            assert_eq!(
                tree(&path(written)),
                tree(&path("src")),
                "{written} {options:?}"
            );
        }
    }
}

/// rsync 3.5.3 opens the charset as soon as the module is selected
/// (clientserver.c rsync_module()), so one that cannot be opened ends every
/// session with nothing sent. The reason is in the daemon's log only. Serving
/// the module anyway would hide the mistake until a client sends `--iconv`.
#[test]
fn a_charset_that_cannot_be_opened_ends_every_session() {
    let fixture = Fixture::new("no-such-charset");
    fill(&fixture.path("src"));
    fill(&fixture.path("mod/served"));
    fs::create_dir(fixture.path("mod/pushed")).expect("mkdir");
    fs::create_dir(fixture.path("pulled")).expect("mkdir");
    let src = format!("{}/", fixture.path("src").display());
    let pulled = format!("{}/", fixture.path("pulled").display());
    for iconv in [&["--iconv=utf-8"][..], &[]] {
        for (from, to, written) in [
            (&src, &fixture.url("pushed"), "mod/pushed"),
            (&fixture.url("served"), &pulled, "pulled"),
        ] {
            let output = Command::new(test_support::oc_rsync_bin())
                .arg("-r")
                .args(iconv)
                .args([from, to])
                .output()
                .expect("run client");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(5), "{written}: {stderr}");
            assert!(!stderr.contains("no-such-charset"), "{written}: {stderr}");
            assert!(tree(&fixture.path(written)).is_empty(), "{written}");
        }
    }
    let log = fs::read_to_string(fixture.path("log")).expect("read the daemon's log");
    let reason = r#"iconv_open("UTF-8", "no-such-charset") failed"#;
    assert_eq!(log.matches(reason).count(), 4, "{log}");
    assert_eq!(log.matches("(code 4)").count(), 4, "{log}");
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
