//! `--iconv` converts, and refuses, the names that rsync does, on every route.
//!
//! rsync uses the host's `iconv(3)` and converts each name, also when both
//! charsets are UTF-8 (rsync.c setup_iconv(), flist.c send_file_name() and
//! recv_file_entry()). A name that has no exact form is not copied, and
//! `--delete` removes nothing. A wider charset, or a skipped check, would store
//! the file under a name nobody asked for and delete the files beside it.

#![cfg(all(unix, feature = "daemon"))]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;
use test_support::oc_daemon::OcDaemon;
use test_support::oc_rsync_bin;

#[derive(Clone, Copy, Debug)]
enum Route {
    Local,
    Push,
    Pull,
    DaemonPush,
    DaemonPull,
}

const ROUTES: [Route; 5] = [
    Route::Local,
    Route::Push,
    Route::Pull,
    Route::DaemonPush,
    Route::DaemonPull,
];

/// A source with `a` and one more file, and a destination with `old`.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(name: &[u8]) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let fixture = Self { dir };
        fs::create_dir(fixture.path("src")).expect("mkdir src");
        fs::create_dir(fixture.path("dst")).expect("mkdir dst");
        fs::write(fixture.path("src/a"), "a").expect("write a");
        fs::write(fixture.path("dst/old"), "old").expect("write old");
        let named = fixture.path("src").join(OsStr::from_bytes(name));
        fs::write(named, "new").expect("write the named file");
        fs::write(fixture.path("rsh"), "shift\nexec \"$@\"\n").expect("write rsh");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Runs `oc-rsync -rl --delete` with the source names in charset `from` and
    /// the destination names in charset `to`.
    fn run(&self, route: Route, from: &str, to: &str) -> Output {
        let src = format!("{}/", self.path("src").display());
        let dst = format!("{}/", self.path("dst").display());
        let mut command = Command::new(oc_rsync_bin());
        command.args(["-rl", "--delete"]);
        let mut daemon = None;
        match route {
            Route::Local => {
                command.arg(format!("--iconv={from},{to}")).args([src, dst]);
            }
            Route::Push | Route::Pull => {
                command
                    .arg("-e")
                    .arg(format!("sh {}", self.path("rsh").display()))
                    .arg(format!("--rsync-path={}", oc_rsync_bin().display()));
                if matches!(route, Route::Push) {
                    command.arg(format!("--iconv={from},{to}"));
                    command.args([src, format!("h:{dst}")]);
                } else {
                    command.arg(format!("--iconv={to},{from}"));
                    command.args([format!("h:{src}"), dst]);
                }
            }
            Route::DaemonPush => {
                let url = self.serve(&mut daemon, "dst", to);
                command.arg(format!("--iconv={from}")).args([src, url]);
            }
            Route::DaemonPull => {
                let url = self.serve(&mut daemon, "src", from);
                command.arg(format!("--iconv={to}")).args([url, dst]);
            }
        }
        command.output().expect("run oc-rsync")
    }

    /// Serves `dir` as a module with this charset and returns its URL.
    fn serve(&self, daemon: &mut Option<OcDaemon>, dir: &str, charset: &str) -> String {
        let config = self.path("rsyncd.conf");
        let text = format!(
            "use chroot = no\nlog file = {}\n[m]\npath = {}\nread only = no\ncharset = {charset}\n",
            self.path("log").display(),
            self.path(dir).display()
        );
        fs::write(&config, text).expect("write rsyncd.conf");
        let running = daemon.insert(OcDaemon::builder(&config).spawn().expect("daemon"));
        format!("rsync://127.0.0.1:{}/m/", running.port())
    }

    /// Checks that `line` starts one line of the output and no more, and, when
    /// a daemon sent the files, one line of its log.
    fn assert_reported_once(&self, route: Route, output: &Output, line: &str) {
        let cell = format!("{route:?} {line}: {output:?}");
        let text = [output.stdout.as_slice(), &output.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        assert_eq!(text.matches("cannot convert").count(), 1, "{cell}");
        assert!(text.contains(line), "{cell}");
        if matches!(route, Route::DaemonPull) {
            let log = fs::read(self.path("log")).expect("read the daemon's log");
            let log = String::from_utf8_lossy(&log);
            assert_eq!(log.matches(line).count(), 1, "{cell} {log}");
        }
    }

    fn destination_names(&self) -> Vec<Vec<u8>> {
        let mut names: Vec<_> = fs::read_dir(self.path("dst"))
            .expect("read dst")
            .map(|entry| entry.expect("entry").file_name().into_vec())
            .collect();
        names.sort();
        names
    }
}

/// The name cannot be stored, so the run fails, and `old` stays although
/// `--delete` is given. Returns what the run printed.
fn assert_refused(route: Route, from: &str, to: &str, name: &[u8]) -> String {
    let fixture = Fixture::new(name);
    let output = fixture.run(route, from, to);
    let cell = format!("{route:?} {from} to {to} {name:?}: {output:?}");
    assert!(!output.status.success(), "{cell}");
    let text = [output.stdout.as_slice(), &output.stderr].concat();
    let text = String::from_utf8_lossy(&text).into_owned();
    assert!(text.contains("cannot convert filename: "), "{cell}");
    let names = fixture.destination_names();
    assert!(names.contains(&b"old".to_vec()), "{cell} {names:?}");
    let stored = names.iter().any(|name| name != b"a" && name != b"old");
    assert!(!stored, "{cell} {names:?}");
    text
}

/// The euro sign is in windows-1252, not in ISO-8859-1, and `é` is not in
/// US-ASCII.
#[test]
fn a_character_the_charset_lacks_is_refused() {
    for route in ROUTES {
        assert_refused(route, "UTF-8", "ISO-8859-1", "n€".as_bytes());
        assert_refused(route, "UTF-8", "US-ASCII", "né".as_bytes());
    }
}

/// rsync names the process that cannot convert: the second one of a local copy
/// has the charset of the destination.
#[test]
fn a_local_copy_names_the_process_that_refuses() {
    let text = assert_refused(Route::Local, "UTF-8", "ISO-8859-1", "n€".as_bytes());
    let lead = "[Receiver] cannot convert filename: n";
    assert!(text.contains(lead), "{text}");
}

/// Linux only: APFS refuses a file name that is not UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_not_valid_is_refused_between_equal_charsets() {
    for route in ROUTES {
        let text = assert_refused(route, "UTF-8", "UTF-8", b"caf\xe9.txt");
        let line = "[sender] cannot convert filename: caf\\#351.txt (";
        assert!(text.contains(line), "{route:?}: {text}");
    }
}

/// WHY: the sender alone knows which file it leaves out. A client that is not
/// told sees exit 23 without a reason, and the operator of a daemon looks for
/// the line in its log. A second line would name a second fault.
#[test]
fn a_name_the_sender_cannot_convert_is_reported_once() {
    for route in ROUTES {
        let fixture = Fixture::new("né".as_bytes());
        let output = fixture.run(route, "US-ASCII", "UTF-8");
        assert_eq!(output.status.code(), Some(23), "{route:?}: {output:?}");
        let line = "[sender] cannot convert filename: n";
        fixture.assert_reported_once(route, &output, line);
    }
}

/// The line names the symlink with the directory it is in, and a daemon names
/// its module instead of its own path.
///
/// upstream: flist.c send_file_name() prints `full_fname()`.
#[test]
fn a_target_the_sender_cannot_convert_is_reported_once() {
    for route in &ROUTES[1..] {
        let fixture = Fixture::new(b"b");
        let link = fixture.path("src/link");
        std::os::unix::fs::symlink("né", &link).expect("symlink");
        let output = fixture.run(*route, "US-ASCII", "UTF-8");
        assert_eq!(output.status.code(), Some(23), "{route:?}: {output:?}");
        let name = match route {
            Route::DaemonPull => "\"link\" (in m)".to_owned(),
            _ => format!("\"{}\"", link.display()),
        };
        let line = format!("[sender] cannot convert symlink data for: {name} (");
        fixture.assert_reported_once(*route, &output, &line);
        let names = fixture.destination_names();
        assert!(names.contains(&b"old".to_vec()), "{route:?} {names:?}");
        assert!(!names.contains(&b"link".to_vec()), "{route:?} {names:?}");
    }
}

/// The control: names that convert arrive, and `old` goes.
#[cfg(target_os = "linux")]
#[test]
fn names_that_convert_arrive() {
    for route in ROUTES {
        for (from, to, name, stored) in [
            ("UTF-8", "ISO-8859-1", "né".as_bytes(), &b"n\xe9"[..]),
            ("ISO-8859-1", "UTF-8", b"n\xe9", "né".as_bytes()),
            ("UTF-8", "UTF-8", "né".as_bytes(), "né".as_bytes()),
        ] {
            let fixture = Fixture::new(name);
            let output = fixture.run(route, from, to);
            let cell = format!("{route:?} {from} to {to}: {output:?}");
            assert!(output.status.success(), "{cell}");
            let expected = [b"a".to_vec(), stored.to_vec()];
            assert_eq!(fixture.destination_names(), expected, "{cell}");
        }
    }
}

/// Without a comma both processes of a local copy use the one charset, so the
/// destination gets the bytes of the source.
#[test]
fn one_charset_applies_to_both_sides_of_a_local_copy() {
    let fixture = Fixture::new("né".as_bytes());
    let output = Command::new(oc_rsync_bin())
        .args(["-r", "--iconv=ISO-8859-1"])
        .arg(format!("{}/", fixture.path("src").display()))
        .arg(fixture.path("dst"))
        .output()
        .expect("run oc-rsync");
    assert!(output.status.success(), "{output:?}");
    let expected = [b"a".to_vec(), "né".as_bytes().to_vec(), b"old".to_vec()];
    assert_eq!(fixture.destination_names(), expected, "{output:?}");
}
