//! `--delay-updates --backup`: a file whose backup fails keeps its old
//! contents, and the run says so with exit 23.
//!
//! rsync 3.5.3, receiver.c `handle_delayed_updates()`:
//!
//! ```text
//! if (make_backups > 0 && !make_backup(fname, False))
//!         continue;
//! ```
//!
//! The rename is skipped, so the old file is not lost, and the new data stays
//! in `.~tmp~`. `make_backup()` prints its reason at `FERROR_XFER`, so the run
//! exits 23. oc-rsync exited 0 on a push and a pull: a script took a
//! destination full of old files for an updated one.
//!
//! Every route has its own receiver or its own way to report: a local copy
//! uses the engine's executor, a push the server, a pull the client, and a
//! daemon frames the message for its client.

#![cfg(unix)]

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use test_support::inetd_server::{InetdCommand, InetdServer};

const OLD: &str = "pre-transfer contents\n";
const NEW: &str = "replacement contents that are longer\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

fn oc_rsync_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// `f` and `sub/f` are old in `dst`, `new` exists only in `src`.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        for dir in ["src/sub", "dst/sub", "dst/bak"] {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        for name in ["f", "sub/f", "new"] {
            fs::write(root.join("src").join(name), NEW).expect("write src");
        }
        for name in ["f", "sub/f"] {
            let old = root.join("dst").join(name);
            fs::write(&old, OLD).expect("write dst");
            test_support::file_times::set_file_mtime(
                &old,
                filetime::FileTime::from_unix_time(1_000_000, 0),
            )
            .expect("backdate dst");
        }
        // The client runs `<rsh> <host> <command...>`; drop the host.
        fs::write(root.join("rsh"), "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        set_mode(&root.join("rsh"), 0o755);
        let at = root.display();
        fs::write(
            root.join("conf"),
            format!(
                "use chroot = no\nread only = no\npid file = {at}/pid\nlog file = {at}/log\n\
                 [src]\npath = {at}/src\n[dst]\npath = {at}/dst\n"
            ),
        )
        .expect("write conf");
        Self { _temp: temp, root }
    }

    /// Root ignores the mode bits that make the backup fail.
    fn is_root(&self) -> bool {
        fs::metadata(&self.root).expect("stat tempdir").uid() == 0
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
    }

    /// Serves the modules `src` and `dst`, one per tree.
    fn daemon(&self) -> InetdServer {
        let command = InetdCommand::discarding_stderr(oc_rsync_binary())
            .expect("open /dev/null")
            .arg(format!("--config={}", self.root.join("conf").display()));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind listener");
        InetdServer::start(listener, command).expect("start daemon")
    }

    /// Copies `src/` to `dst/` and returns the exit code with stderr.
    fn run(&self, route: Route, backup_dir: &str) -> (Option<i32>, String) {
        let binary = oc_rsync_binary();
        let (mut src, mut dst) = (
            format!("{}/src/", self.root.display()),
            format!("{}/dst/", self.root.display()),
        );
        let daemon = matches!(route, Route::DaemonPush | Route::DaemonPull).then(|| self.daemon());
        let module = |name: &str| {
            let port = daemon.as_ref().expect("a daemon route").port();
            format!("rsync://127.0.0.1:{port}/{name}/")
        };
        match route {
            Route::Local => {}
            Route::Push => dst.insert_str(0, "localhost:"),
            Route::Pull => src.insert_str(0, "localhost:"),
            Route::DaemonPush => dst = module("dst"),
            Route::DaemonPull => src = module("src"),
        }
        let mut client = test_support::OcRsyncCliRunner::new()
            .binary(&binary)
            .args(["-r", "--delay-updates", "--backup", "--remove-source-files"])
            .arg(format!("--backup-dir={backup_dir}"));
        if matches!(route, Route::Push | Route::Pull) {
            client = client
                .arg("-e")
                .arg(self.root.join("rsh"))
                .arg(format!("--rsync-path={}", binary.display()));
        }
        let output = client.args([src, dst]).run().expect("the copy finishes");
        if let Some(daemon) = daemon {
            daemon.finish().expect("the daemon session ends");
        }
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status, stderr)
    }

    /// Both old files and their sources stay, the rest of the run is done.
    fn assert_only_the_updates_are_missing(&self, route: Route, stderr: &str) {
        for name in ["f", "sub/f"] {
            assert_eq!(
                self.read(&format!("dst/{name}")),
                OLD,
                "{route:?}: {name} has no backup, so it must stay: {stderr}"
            );
            assert_eq!(
                self.read(&format!("src/{name}")),
                NEW,
                "{route:?}: --remove-source-files must keep an undelivered {name}"
            );
        }
        assert_eq!(self.read("dst/new"), NEW, "{route:?}: the run goes on");
        // A local copy makes the backup before it copies, so it stages nothing.
        if route != Route::Local {
            assert_eq!(self.read("dst/.~tmp~/f"), NEW, "{route:?}");
            assert_eq!(self.read("dst/sub/.~tmp~/f"), NEW, "{route:?}");
        }
    }
}

#[test]
fn a_backup_directory_that_cannot_be_written_ends_with_exit_23() {
    for route in ROUTES {
        let fx = Fixture::new();
        if fx.is_root() {
            eprintln!("SKIPPED: root may write into a directory of mode 555");
            return;
        }
        let bak = fx.root.join("dst/bak");
        set_mode(&bak, 0o555);
        let (status, stderr) = fx.run(route, "bak");
        set_mode(&bak, 0o755);

        assert_eq!(status, Some(23), "{route:?}: {stderr}");
        fx.assert_only_the_updates_are_missing(route, &stderr);
        // upstream: rsync 3.5.3 backup.c copy_valid_path() for the missing
        // directory, make_backup_inner() for the file itself.
        assert!(
            stderr.contains(
                "rsync: [receiver] backup mkdir bak/sub failed: Permission denied (13)\n"
            ),
            "{route:?}: {stderr}"
        );
        assert!(
            stderr.lines().any(|line| {
                line.starts_with("rsync: [receiver] keep_backup failed: \"")
                    && line.ends_with(" -> \"bak/f\": Permission denied (13)")
            }),
            "{route:?}: {stderr}"
        );
        assert_eq!(
            fs::read_dir(&bak).expect("read bak").count(),
            0,
            "{route:?}: the cell needs a backup that cannot be placed"
        );
    }
}

/// rsync 3.5.3 prints nothing for a `--backup-dir` that cannot be made and
/// exits 0 with every old file in place. oc-rsync does not copy that.
#[test]
fn a_backup_directory_that_cannot_be_made_is_named_and_ends_with_exit_23() {
    for route in ROUTES {
        let fx = Fixture::new();
        if fx.is_root() {
            eprintln!("SKIPPED: root may write into a directory of mode 555");
            return;
        }
        let closed = fx.root.join("dst/bak");
        set_mode(&closed, 0o555);
        let (status, stderr) = fx.run(route, "bak/new");
        set_mode(&closed, 0o755);

        assert_eq!(status, Some(23), "{route:?}: {stderr}");
        fx.assert_only_the_updates_are_missing(route, &stderr);
        let named = stderr
            .lines()
            .filter(|line| line.contains("backup mkdir") && line.contains("bak/new"))
            .count();
        assert_eq!(named, 2, "{route:?}: one line per file: {stderr}");
    }
}

/// With a usable backup directory the same copies replace both files, so the
/// tests above do not pass because nothing was copied.
#[test]
fn a_usable_backup_directory_updates_every_file() {
    for route in ROUTES {
        let fx = Fixture::new();
        let (status, stderr) = fx.run(route, "bak");

        assert_eq!(status, Some(0), "{route:?}: {stderr}");
        for name in ["f", "sub/f"] {
            assert_eq!(fx.read(&format!("dst/{name}")), NEW, "{route:?}");
            assert_eq!(fx.read(&format!("dst/bak/{name}")), OLD, "{route:?}");
        }
        for staging in ["dst/.~tmp~", "dst/sub/.~tmp~"] {
            assert!(!fx.root.join(staging).exists(), "{route:?}: {staging}");
        }
    }
}
