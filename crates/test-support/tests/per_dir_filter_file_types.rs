//! What stands at the name of a per-directory filter file is chosen by whoever
//! can write to the scanned directory.
//!
//! A FIFO there must not block a transfer, and `--delete` must not remove what
//! its rules may protect, so the run ends with exit 11, or with 12 where 3.5.2's
//! client does not learn its peer's code. rsync 3.5.2 waits for a writer
//! (exclude.c:1698), so only oc-rsync runs those cells. A file that opens and
//! cannot be read, such as a directory, ends the run as in 3.5.3; 3.5.2 took it
//! for an empty file, so again only oc-rsync runs. Everything else that has no
//! rules to read is passed over, as in both.
//!
//! When the 3.5.2 oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required
//! under `OC_RSYNC_UPSTREAM_COMPAT=1`) the other cells also run with 3.5.2.

#![cfg(all(unix, feature = "daemon"))]

use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tempfile::TempDir;
use test_support::oc_daemon::OcDaemon;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

const ENTRIES: [&str; 4] = ["secret", "sub/secret", "extra", "sub/extra"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    Local,
    Push,
    Pull,
    /// The client names the per-directory rule.
    DaemonPush,
    /// The module names it.
    ModuleRule,
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("write fixture");
}

/// `dst/m` holds [`ENTRIES`], which `src/m` lacks. `.more` protects `secret`.
fn fixture() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    for name in ["keep", "sub/keep"] {
        write(&root.join("src/m").join(name), "new\n");
    }
    for name in ENTRIES {
        write(&root.join("dst/m").join(name), "only here\n");
    }
    for side in ["src", "dst"] {
        write(&root.join(side).join("m/.more"), "- secret\n");
    }
    dir
}

fn left(root: &Path) -> Vec<&'static str> {
    ENTRIES
        .into_iter()
        .filter(|name| root.join("dst/m").join(name).exists())
        .collect()
}

/// Copies `src/` to `dst/` with `program` on both ends.
fn copy(program: &Path, root: &Path, route: Route, options: &[&str]) -> Output {
    let program_name = program.display();
    let at = root.display();
    let rule = if route == Route::ModuleRule {
        "filter = : .rules\n"
    } else {
        ""
    };
    write(
        &root.join("conf"),
        &format!(
            "use chroot = no\nlog file = {at}/log\n[dst]\npath = {at}/dst\nread only = no\ntransfer logging = yes\nlog format = %o %f\n{rule}"
        ),
    );
    let command = match route {
        Route::DaemonPush | Route::ModuleRule => {
            // Not `exec`: the shell stays to collect the daemon and to say so.
            // The traps keep a signal from the client away from the shell.
            format!(
                "trap : HUP TERM USR1 USR2\n{program_name} --server --daemon --config={at}/conf .\necho $? > {at}/ended"
            )
        }
        // The client runs `<rsh> <host> <command...>`; drop the host.
        _ => "shift\nexec \"$@\"".to_owned(),
    };
    let rsh = root.join("lsh");
    write(&rsh, &format!("#!/bin/sh\n{command}\n"));
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod");

    let (src, dst) = (format!("{at}/src/"), format!("{at}/dst/"));
    let (from, to) = match route {
        Route::Local => (src, dst),
        Route::Push => (src, format!("localhost:{dst}")),
        Route::Pull => (format!("localhost:{src}"), dst),
        Route::DaemonPush | Route::ModuleRule => (src, "localhost::dst/".to_owned()),
    };
    Command::new(program)
        .arg("-r")
        .args(options)
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path={program_name}"))
        .arg(from)
        .arg(to)
        .output()
        .expect("run rsync")
}

/// Runs `run`, and opens both ends of `fifo` when it hangs, so that a blocked
/// reader ends. Returns the output and whether that was needed.
fn unblocking(fifo: PathBuf, run: impl FnOnce() -> Output) -> (Output, bool) {
    let (done, finished) = mpsc::channel::<()>();
    let watch = thread::spawn(move || {
        let mut wait = Duration::from_secs(60);
        let mut hung = false;
        while finished.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
            hung = true;
            wait = Duration::from_millis(20);
            let _ = fs::OpenOptions::new().read(true).write(true).open(&fifo);
        }
        hung
    });
    let output = run();
    drop(done);
    (output, watch.join().expect("watch"))
}

/// Receives the daemon's exit status once its parent has collected it.
fn daemon_end(root: &Path) -> mpsc::Receiver<String> {
    let ended = root.join("ended");
    fast_io::mkfifo(&ended, 0o600_u32).expect("mkfifo");
    let (send, status) = mpsc::channel();
    // Not joined: without a daemon the open never returns.
    thread::spawn(move || send.send(fs::read_to_string(ended).expect("read status")));
    status
}

/// A FIFO, or a symlink to one, at `m/.rules` on either side.
fn check_fifo(route: Route) {
    let oc = oc_rsync_bin();
    let sides: &[&str] = match route {
        // The module's rule is read in the module only.
        Route::ModuleRule => &["dst"],
        _ => &["src", "dst"],
    };
    for side in sides {
        for linked in [false, true] {
            for mode in ["--delete", "--delete-before", "--delete-delay"] {
                let dir = fixture();
                let root = dir.path();
                let rules = root.join(side).join("m/.rules");
                let fifo = if linked {
                    // Inside the side: a server does not read outside it.
                    symlink("../pipe", &rules).expect("symlink");
                    root.join(side).join("pipe")
                } else {
                    rules
                };
                fast_io::mkfifo(&fifo, 0o600_u32).expect("mkfifo");
                let mut options = vec![mode, "--filter=P /pipe"];
                if route != Route::ModuleRule {
                    options.push("--filter=: .rules");
                }
                let daemon = matches!(route, Route::DaemonPush | Route::ModuleRule)
                    .then(|| daemon_end(root));
                let (output, hung) = unblocking(fifo, || copy(&oc, root, route, &options));
                let cell = format!("{route:?}, FIFO in {side}, linked {linked}, {mode}");
                assert!(!hung, "{cell}: hangs");
                // upstream: cleanup.c:273 - a sender does not flush its
                // MSG_ERROR_EXIT, so the client sees only the connection close.
                let code = if route == Route::Pull && *side == "src" {
                    12
                } else {
                    11
                };
                assert_eq!(output.status.code(), Some(code), "{cell}: {output:?}");
                assert_eq!(left(root), ENTRIES, "{cell}");
                let printed = String::from_utf8_lossy(&output.stderr);
                if let Some(daemon) = daemon {
                    let status = daemon
                        .recv_timeout(Duration::from_secs(60))
                        .unwrap_or_else(|error| panic!("{cell}: daemon still runs: {error}"));
                    let module = root.join("dst").display().to_string();
                    assert!(!printed.contains(&module), "{cell}: {printed}");
                    if *side == "dst" {
                        assert_eq!(status.trim(), "11", "{cell}");
                        let line = "failed to open exclude file m/.rules: it is a FIFO";
                        let log = fs::read_to_string(root.join("log")).expect("daemon log");
                        assert!(log.contains(line), "{cell}: {log}");
                        assert!(printed.contains(line), "{cell}: {printed}");
                    }
                } else {
                    assert!(
                        printed.contains("failed to open exclude file ")
                            && printed.contains("/m/.rules: it is a FIFO"),
                        "{cell}: {printed}"
                    );
                }
                if route == Route::Local {
                    // upstream: rsync.c who_am_i() names the side that reads.
                    let role = match *side {
                        "src" => "sender",
                        _ => "generator",
                    };
                    let line = format!("rsync: [{role}] failed to open exclude file ");
                    assert!(printed.contains(&line), "{cell}: {printed}");
                }
            }
        }
    }
}

#[test]
fn a_fifo_stops_a_local_copy() {
    check_fifo(Route::Local);
}

/// With a source like `later/`, a local copy reads all sources before it deletes
/// or copies anything. A FIFO found there, also below the top, ends the run at
/// once: without its rules, the copy cannot know what it may delete.
#[test]
fn a_fifo_in_a_later_source_stops_a_local_copy_before_it_deletes() {
    let dir = fixture();
    let root = dir.path();
    write(&root.join("later/z/keep"), "new\n");
    let fifo = root.join("later/z/.rules");
    fast_io::mkfifo(&fifo, 0o600_u32).expect("mkfifo");

    let (output, hung) = unblocking(fifo, || {
        Command::new(oc_rsync_bin())
            .args(["-r", "--delete-before", "--filter=: .rules"])
            .arg(root.join("src/m"))
            .arg(root.join("later/"))
            .arg(root.join("dst"))
            .output()
            .expect("run oc-rsync")
    });

    assert!(!hung, "hangs");
    assert_eq!(output.status.code(), Some(11), "{output:?}");
    let printed = String::from_utf8_lossy(&output.stderr);
    assert!(
        printed.contains("rsync: [sender] failed to open exclude file ")
            && printed.contains("/z/.rules: it is a FIFO"),
        "{printed}"
    );
    assert_eq!(left(root), ENTRIES, "nothing is deleted");
    assert!(!root.join("dst/m/keep").exists(), "nothing is copied");
}

#[test]
fn a_fifo_stops_a_push() {
    check_fifo(Route::Push);
}

#[test]
fn a_fifo_stops_a_pull() {
    check_fifo(Route::Pull);
}

#[test]
fn a_fifo_stops_a_daemon_push() {
    check_fifo(Route::DaemonPush);
}

#[test]
fn a_fifo_at_the_name_in_a_modules_rule_stops_a_push() {
    check_fifo(Route::ModuleRule);
}

/// The side that stops says so under its own role, also when it is the client:
/// the sender for a file in the source, the generator for one in the
/// destination, before and after the receiving side forks.
///
/// upstream: exclude.c:1729-1734 - rsyserr() names the program, the role, the
/// file and the reason, and exit_cleanup(RERR_FILEIO) ends the run. 3.5.2 waits
/// at a FIFO, so its exit code and role come from a filter file that names a
/// missing file.
#[test]
fn the_clients_own_stop_is_reported_under_its_role() {
    let oc = oc_rsync_bin();
    let oracle = require_upstream_rsync(UpstreamVersion::V3_5_2);
    for (route, side, role) in [
        (Route::Push, "src", "sender"),
        (Route::DaemonPush, "src", "sender"),
        (Route::Pull, "dst", "generator"),
    ] {
        for protocol in ["--protocol=29", "--protocol=30", "--protocol=32"] {
            let options = ["--delete", "--filter=: .rules", protocol];
            let cell = format!("{route:?}, {side}, {protocol}");
            let trailer = |printed: &str, name: &str| {
                printed.lines().any(|line| {
                    line.starts_with(&format!("{name} error: error in file IO (code 11) at "))
                        && line.contains(&format!(" [{role}="))
                })
            };

            let dir = fixture();
            let root = dir.path();
            let fifo = root.join(side).join("m/.rules");
            fast_io::mkfifo(&fifo, 0o600_u32).expect("mkfifo");
            let (output, hung) = unblocking(fifo, || copy(&oc, root, route, &options));
            assert!(!hung, "{cell}: hangs");
            let printed = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(11), "{cell}: {printed}");
            let start = format!("oc-rsync: [{role}] failed to open exclude file ");
            let end = format!("/{side}/m/.rules: it is a FIFO");
            assert!(
                printed
                    .lines()
                    .any(|line| line.starts_with(&start) && line.ends_with(&end)),
                "{cell}: {printed}"
            );
            assert!(trailer(&printed, "oc-rsync"), "{cell}: {printed}");

            if let Some(rsync) = &oracle {
                let dir = fixture();
                let root = dir.path();
                write(&root.join(side).join("m/.rules"), ". missing\n");
                let output = copy(rsync.binary(), root, route, &options);
                let printed = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(11), "3.5.2, {cell}: {printed}");
                assert!(trailer(&printed, "rsync"), "3.5.2, {cell}: {printed}");
            }
        }
    }
}

/// The daemon closes a session it stops, also where the client is not told to
/// exit and would wait for it.
///
/// upstream: cleanup.c:265-278 - below protocol 31 a generator sends no
/// `MSG_ERROR_EXIT`.
#[test]
fn a_fifo_ends_a_daemon_session_at_every_protocol() {
    for (protocol, code) in [(29, 12), (30, 12), (31, 11), (32, 11), (33, 11)] {
        let dir = fixture();
        let root = dir.path();
        fast_io::mkfifo(&root.join("dst/m/.rules"), 0o600_u32).expect("mkfifo");
        let session = daemon_end(root);
        let at = root.display();
        let conf = root.join("conf");
        write(
            &conf,
            &format!(
                "use chroot = no\nlog file = {at}/log\n[dst]\npath = {at}/dst\nread only = no\n\
                 post-xfer exec = echo $RSYNC_EXIT_STATUS > {at}/ended\n"
            ),
        );
        let daemon = OcDaemon::builder(&conf).spawn().expect("spawn daemon");
        let output = Command::new(oc_rsync_bin())
            .args(["-r", "--delete", "--filter=: .rules"])
            .arg(format!("--protocol={protocol}"))
            // Ends a client whose daemon keeps the connection, with exit 30.
            .arg("--timeout=60")
            .arg(format!("{at}/src/"))
            .arg(format!("rsync://127.0.0.1:{}/dst/", daemon.port()))
            .output()
            .expect("run client");
        assert_eq!(output.status.code(), Some(code), "{protocol}: {output:?}");
        assert_eq!(left(root), ENTRIES, "{protocol}");
        let printed = String::from_utf8_lossy(&output.stderr);
        let line = "failed to open exclude file m/.rules: it is a FIFO";
        assert!(printed.contains(line), "{protocol}: {printed}");
        let status = session
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|error| panic!("{protocol}: session still runs: {error}"));
        assert_eq!(status.trim(), "11", "{protocol}");
    }
}

/// Passes one connection on to `daemon`, and nothing the client sends once the
/// daemon has printed `text`. The daemon's side stays open until it closes it.
fn silencing_relay(daemon: u16, text: &'static str) -> (u16, JoinHandle<io::Result<bool>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind relay");
    let port = listener.local_addr().expect("relay address").port();
    let relay = thread::spawn(move || -> io::Result<bool> {
        let (mut client, _) = listener.accept()?;
        let mut server = TcpStream::connect(("127.0.0.1", daemon))?;
        let silent = Arc::new(AtomicBool::new(false));
        let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
        let silenced = Arc::clone(&silent);
        thread::spawn(move || -> io::Result<()> {
            let mut buffer = [0; 4096];
            loop {
                let count = from_client.read(&mut buffer)?;
                if count == 0 {
                    return Ok(());
                }
                if !silenced.load(Ordering::SeqCst) {
                    to_server.write_all(&buffer[..count])?;
                }
            }
        });
        let mut seen = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = server.read(&mut buffer).unwrap_or(0);
            if count == 0 {
                // Fails when the client has already gone.
                let _ = client.shutdown(Shutdown::Both);
                return Ok(silent.load(Ordering::SeqCst));
            }
            seen.extend_from_slice(&buffer[..count]);
            if seen.windows(text.len()).any(|part| part == text.as_bytes()) {
                silent.store(true, Ordering::SeqCst);
            }
            // A client that has gone does not end the daemon's side.
            let _ = client.write_all(&buffer[..count]);
        }
    });
    (port, relay)
}

/// A client that neither answers nor hangs up does not hold a stopped session.
///
/// upstream: main.c:1248-1255 - after the fork the generator reads its receiver,
/// so noop_io_until_death() (cleanup.c:274) does not wait for the client.
#[test]
fn a_silent_client_does_not_hold_a_stopped_session() {
    for protocol in 28..=33 {
        let dir = fixture();
        let root = dir.path();
        fast_io::mkfifo(&root.join("dst/m/.rules"), 0o600_u32).expect("mkfifo");
        let session = daemon_end(root);
        let at = root.display();
        let conf = root.join("conf");
        write(
            &conf,
            &format!(
                "use chroot = no\nlog file = {at}/log\n[dst]\npath = {at}/dst\nread only = no\n\
                 filter = : .rules\npost-xfer exec = echo $RSYNC_EXIT_STATUS > {at}/ended\n"
            ),
        );
        let daemon = OcDaemon::builder(&conf).spawn().expect("spawn daemon");
        let (port, relay) = silencing_relay(daemon.port(), "it is a FIFO");
        let mut client = Command::new(oc_rsync_bin())
            .args(["-r", "--delete"])
            .arg(format!("--protocol={protocol}"))
            .arg(format!("{at}/src/"))
            .arg(format!("rsync://127.0.0.1:{port}/dst/"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn client");
        // Only ends a failing test, before a wait bounded at 60 seconds would.
        let status = session.recv_timeout(Duration::from_secs(45));
        let _ = client.kill();
        client.wait().expect("reap client");
        let status = status.unwrap_or_else(|error| panic!("{protocol}: session runs: {error}"));
        assert_eq!(status.trim(), "11", "{protocol}");
        // Without this a client that was never silenced would pass too.
        let silenced = relay.join().expect("join relay").expect("relay runs");
        assert!(silenced, "{protocol}: the client was still heard");
        assert_eq!(left(root), ENTRIES, "{protocol}");
    }
}

/// WHY: what was deleted before the run stopped is gone, so its `deleting` line
/// and its line in the daemon log must not be lost with the run.
///
/// No filter file is a FIFO when the pass starts. The backup of the FIFO `x`
/// is named `z/bak/x.rules`, and the extra directory `z/bak` is removed later.
/// It must be found there also when the module's path leads through a symlink,
/// so that the backup directory and the destination are spelled differently.
#[test]
fn deletions_before_the_stop_are_still_reported() {
    let oc = oc_rsync_bin();
    for (route, linked) in [
        (Route::Push, false),
        (Route::Pull, false),
        (Route::DaemonPush, false),
        (Route::DaemonPush, true),
    ] {
        // `--max-delete` deletes one entry at a time, not one directory per task.
        for serial in [false, true] {
            for mode in ["--delete-before", "--delete-after", "--delete-delay"] {
                if mode == "--delete-delay" && !serial {
                    // This pass reads no filter file again.
                    continue;
                }
                let dir = TempDir::new().expect("tempdir");
                let link = dir.path().join("link");
                let root = if linked {
                    fs::create_dir(dir.path().join("real")).expect("mkdir");
                    symlink("real", &link).expect("symlink");
                    &link
                } else {
                    dir.path()
                };
                write(&root.join("src/z/keep"), "new\n");
                write(&root.join("dst/old"), "only here\n");
                write(&root.join("dst/z/bak/in"), "only here\n");
                fast_io::mkfifo(&root.join("dst/x"), 0o600_u32).expect("mkfifo");
                let backups = if route == Route::DaemonPush {
                    "/z/bak".to_owned()
                } else {
                    root.join("dst/z/bak").display().to_string()
                };
                let backups = format!("--backup-dir={backups}");
                let mut options = vec![
                    mode,
                    "-iD",
                    "--backup",
                    &backups,
                    "--suffix=.rules",
                    "--no-inc-recursive",
                    "--filter=: x.rules",
                ];
                if serial {
                    options.push("--max-delete=100");
                }
                let output = copy(&oc, root, route, &options);
                let cell =
                    format!("{route:?} {mode}, linked {linked}, serial {serial}: {output:?}");
                assert_eq!(output.status.code(), Some(11), "{cell}");
                assert!(root.join("dst/z/bak/in").exists(), "{cell}");
                let printed = String::from_utf8_lossy(&output.stdout);
                let log = fs::read_to_string(root.join("log")).unwrap_or_default();
                for name in ["x", "old"] {
                    assert!(!root.join("dst").join(name).exists(), "{cell}");
                    let row = format!("*deleting   {name}");
                    assert_eq!(
                        printed.lines().filter(|line| *line == row).count(),
                        1,
                        "{cell}"
                    );
                    if route == Route::DaemonPush {
                        let row = format!("del. {name}");
                        let rows = log.lines().filter(|line| line.ends_with(&row)).count();
                        assert_eq!(rows, 1, "{cell}: {log}");
                    }
                }
            }
        }
    }
}

/// A backup directory inside the destination is itself deleted, and by then it
/// holds the backups made a moment before. They are backed up again, whatever
/// the spelling of `--backup-dir`.
///
/// upstream: delete.c:169 delete_dir_contents() lists a directory when it gets
/// there.
#[test]
fn a_backup_directory_inside_the_destination_is_known_by_any_spelling() {
    for program in programs() {
        for route in [Route::Push, Route::Pull] {
            for spelled in ["dst", "src/../dst", "link/dst"] {
                for mode in ["--delete-before", "--delete-during", "--delete-after"] {
                    let dir = TempDir::new().expect("tempdir");
                    let root = dir.path();
                    symlink(".", root.join("link")).expect("symlink");
                    write(&root.join("src/z/keep"), "new\n");
                    for name in ["x", "old", "z/bak/in"] {
                        write(&root.join("dst").join(name), "only here\n");
                    }
                    let backups = format!("--backup-dir={}/{spelled}/z/bak", root.display());
                    let options = [mode, "--backup", &backups, "--no-inc-recursive"];
                    let output = copy(&program, root, route, &options);
                    let cell = format!(
                        "{} {route:?} {spelled} {mode}: {output:?}",
                        program.display()
                    );
                    assert_eq!(output.status.code(), Some(0), "{cell}");
                    let bak = root.join("dst/z/bak");
                    for name in ["x", "old", "in"] {
                        assert!(bak.join("z/bak").join(name).exists(), "{name}: {cell}");
                        assert!(!bak.join(name).exists(), "{name}: {cell}");
                    }
                }
            }
        }
    }
}

fn programs() -> Vec<PathBuf> {
    let mut programs = vec![oc_rsync_bin()];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        programs.push(upstream.binary().to_path_buf());
    }
    programs
}

/// A filter file the user names may be a pipe, as from `<(...)`.
///
/// upstream: exclude.c:1698 - the same blocking open for every filter file.
#[test]
fn rules_are_read_from_a_pipe_the_user_names() {
    for program in programs() {
        for route in [Route::Local, Route::Push, Route::Pull] {
            for option in ["--exclude-from=", "--filter=. "] {
                let dir = fixture();
                let root = dir.path();
                let pipe = root.join("pipe");
                fast_io::mkfifo(&pipe, 0o600_u32).expect("mkfifo");
                let named = format!("{option}{}", pipe.display());
                // Blocks until the program opens the pipe; not joined, as a
                // program that never does would then hang the test.
                thread::spawn(move || fs::write(pipe, "- secret\n"));
                let output = copy(&program, root, route, &[&named, "--delete"]);
                let cell = format!("{route:?} {option} {}", program.display());
                assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
                assert_eq!(left(root), ["secret", "sub/secret"], "{cell}");
            }
        }
    }
}

/// The exit code of a run that the reader of a filter file in `side` ends.
///
/// upstream: cleanup.c:273 - a sender does not flush its MSG_ERROR_EXIT, so the
/// client of a pull sees only the connection close.
fn stop_code(route: Route, side: &str) -> i32 {
    if route == Route::Pull && side == "src" {
        12
    } else {
        11
    }
}

/// A directory at `m/.rules` opens, and reading it fails. Its rules may protect
/// the files that `--delete` is about to remove, so nothing there may go, and
/// the user has to learn which file it was. A dry run must not promise anything
/// else than the real one does.
///
/// upstream: exclude.c parse_filter_file() - `ferror()` ends the run whether or
/// not the caller passed `XFLG_FATAL_ERRORS`.
#[test]
fn a_directory_at_the_name_stops_the_side_that_reads_it() {
    let oc = oc_rsync_bin();
    for route in [
        Route::Local,
        Route::Push,
        Route::Pull,
        Route::DaemonPush,
        Route::ModuleRule,
    ] {
        for side in ["src", "dst"] {
            if route == Route::ModuleRule && side == "src" {
                // The module's rule is read in the module only.
                continue;
            }
            for modes in [
                &["--delete-before"][..],
                &["--delete-during"],
                &["--delete-delay"],
                &["--delete-after"],
                &["--delete", "-n"],
            ] {
                let dir = fixture();
                let root = dir.path();
                fs::create_dir(root.join(side).join("m/.rules")).expect("mkdir");
                let mut options = modes.to_vec();
                if route != Route::ModuleRule {
                    options.push("--filter=: .rules");
                }
                let output = copy(&oc, root, route, &options);

                let cell = format!("{route:?}, {side}, {modes:?}: {output:?}");
                let code = stop_code(route, side);
                assert_eq!(output.status.code(), Some(code), "{cell}");
                assert_eq!(left(root), ENTRIES, "{cell}");
                let printed = String::from_utf8_lossy(&output.stderr);
                let in_daemon =
                    side == "dst" && matches!(route, Route::DaemonPush | Route::ModuleRule);
                if in_daemon {
                    let line = "failed to read filter file m/.rules: ";
                    assert!(printed.contains(line), "{cell}");
                    let module = root.join("dst").display().to_string();
                    assert!(!printed.contains(&module), "{cell}");
                } else {
                    let role = if side == "src" { "sender" } else { "generator" };
                    let line = format!("rsync: [{role}] failed to read filter file ");
                    assert!(printed.contains(&line), "{cell}");
                    let name = format!("/{side}/m/.rules: ");
                    assert!(printed.contains(&name), "{cell}");
                }
            }
        }
    }
}

/// A file that a rule in `.rules` names stops the run in the same way, but its
/// name and the reason are withheld: whoever wrote `.rules` chose the name and
/// could ask what exists where.
///
/// upstream: exclude.c parse_filter_file() - rprintf() with rule_text(), so the
/// line names no process either.
#[test]
fn a_file_named_in_a_filter_file_stops_the_run_without_its_name() {
    for route in [Route::Local, Route::Push, Route::Pull, Route::DaemonPush] {
        for side in ["src", "dst"] {
            let dir = fixture();
            let root = dir.path();
            let at = root.join(side).join("m");
            write(&at.join(".rules"), ": .named\n");
            fs::create_dir(at.join(".named")).expect("mkdir");
            let options = ["--delete", "--filter=: .rules"];
            let output = copy(&oc_rsync_bin(), root, route, &options);

            let cell = format!("{route:?}, {side}: {output:?}");
            let code = stop_code(route, side);
            assert_eq!(output.status.code(), Some(code), "{cell}");
            assert_eq!(left(root), ENTRIES, "{cell}");
            let printed = String::from_utf8_lossy(&output.stderr);
            let line = "failed to read filter file <rule from a file read earlier>";
            assert!(printed.lines().any(|printed| printed == line), "{cell}");
            assert!(!printed.contains(".named"), "{cell}");
        }
    }
}

/// The same for a file that a local copy reads at once, for a `. FILE` rule.
/// Here the place of the rule is still known.
#[test]
fn a_file_merged_into_a_filter_file_stops_a_local_copy() {
    for side in ["src", "dst"] {
        let dir = fixture();
        let root = dir.path();
        let rules = root.join(side).join("m/.rules");
        write(&rules, "- extra\n. .named\n");
        fs::create_dir(root.join(side).join("m/.named")).expect("mkdir");
        let options = ["--delete", "--filter=: .rules"];
        let output = copy(&oc_rsync_bin(), root, Route::Local, &options);

        let cell = format!("{side}: {output:?}");
        assert_eq!(output.status.code(), Some(11), "{cell}");
        assert_eq!(left(root), ENTRIES, "{cell}");
        let printed = String::from_utf8_lossy(&output.stderr);
        let start = "failed to read filter file <rule from a file named at ";
        let end = format!("/{side}/m/.rules line 2>");
        assert!(
            printed
                .lines()
                .any(|line| line.starts_with(start) && line.ends_with(&end)),
            "{cell}"
        );
    }
}

/// Not only a directory: a disk error must not pass for the end of the file
/// either. Reading `/proc/self/mem` at its start gives EIO.
#[cfg(target_os = "linux")]
#[test]
fn an_io_error_in_a_filter_file_stops_the_run() {
    for route in [Route::Local, Route::Pull] {
        let dir = fixture();
        let root = dir.path();
        symlink("/proc/self/mem", root.join("dst/m/.rules")).expect("symlink");
        let options = ["--delete", "--filter=: .rules"];
        let output = copy(&oc_rsync_bin(), root, route, &options);

        let cell = format!("{route:?}: {output:?}");
        assert_eq!(output.status.code(), Some(11), "{cell}");
        assert_eq!(left(root), ENTRIES, "{cell}");
        let printed = String::from_utf8_lossy(&output.stderr);
        let line = "[generator] failed to read filter file ";
        assert!(printed.contains(line), "{cell}");
        assert!(printed.contains("/m/.rules: "), "{cell}");
    }
}

/// A filter file named by an option is read before anything else happens. When
/// that fails, nothing is copied and nothing is deleted: the rules that the user
/// asked for are missing.
///
/// upstream: options.c parse_arguments() calls parse_filter_file().
#[test]
fn an_option_file_that_cannot_be_read_stops_before_anything_changes() {
    for route in [Route::Local, Route::Push, Route::Pull, Route::DaemonPush] {
        for option in ["--exclude-from=", "--include-from=", "--filter=. ", "rule"] {
            let dir = fixture();
            let root = dir.path();
            let named = root.join("named");
            fs::create_dir(&named).expect("mkdir");
            let (argument, line) = if option == "rule" {
                let outer = root.join("outer");
                write(&outer, &format!(". {}\n", named.display()));
                let outer = outer.display();
                let place = format!("a file named at {outer} line 1");
                let line = format!("failed to read filter file <rule from {place}>");
                (format!("--filter=. {outer}"), line)
            } else {
                let named = named.display();
                let line = format!("[client] failed to read filter file {named}: ");
                (format!("{option}{named}"), line)
            };
            let output = copy(&oc_rsync_bin(), root, route, &[&argument, "--delete"]);

            let cell = format!("{route:?}, {option}: {output:?}");
            assert_eq!(output.status.code(), Some(11), "{cell}");
            assert_eq!(left(root), ENTRIES, "{cell}");
            assert!(!root.join("dst/m/keep").exists(), "{cell}");
            let printed = String::from_utf8_lossy(&output.stderr);
            assert!(printed.contains(&line), "{cell}");
        }
    }
}

/// The server reads the files of its own options itself. The client learns only
/// that the server has gone.
#[test]
fn a_servers_option_file_that_cannot_be_read_stops_the_run() {
    for route in [Route::Push, Route::Pull] {
        let dir = fixture();
        let root = dir.path();
        let named = root.join("named");
        fs::create_dir(&named).expect("mkdir");
        let argument = format!("-M--exclude-from={}", named.display());
        let output = copy(&oc_rsync_bin(), root, route, &[&argument, "--delete"]);

        let cell = format!("{route:?}: {output:?}");
        assert_eq!(output.status.code(), Some(12), "{cell}");
        assert_eq!(left(root), ENTRIES, "{cell}");
        let printed = String::from_utf8_lossy(&output.stderr);
        let line = format!("[server] failed to read filter file {}: ", named.display());
        assert!(printed.contains(&line), "{cell}");
    }
}

/// Standard input and `$HOME/.cvsignore` are filter files like the others.
#[test]
fn standard_input_and_the_home_cvsignore_that_cannot_be_read_stop_the_run() {
    for option in ["--exclude-from=-", "-C"] {
        let dir = fixture();
        let root = dir.path();
        fs::create_dir(root.join(".cvsignore")).expect("mkdir");
        let output = Command::new(oc_rsync_bin())
            .args(["-r", "--delete", option])
            .arg(format!("{}/src/", root.display()))
            .arg(format!("{}/dst/", root.display()))
            .env("HOME", root)
            .stdin(fs::File::open(root).expect("open directory"))
            .output()
            .expect("run oc-rsync");

        let cell = format!("{option}: {output:?}");
        assert_eq!(output.status.code(), Some(11), "{cell}");
        assert_eq!(left(root), ENTRIES, "{cell}");
        let printed = String::from_utf8_lossy(&output.stderr);
        assert!(printed.contains("failed to read filter file "), "{cell}");
    }
}

/// With `-C` a sending server reads the `$HOME/.cvsignore` of its own user. When
/// that fails it must not send what the file leaves out.
///
/// upstream: exclude.c recv_filter_list() parses `-C` on a sending server, and
/// get_cvs_excludes() reads the file with parse_filter_file().
#[test]
fn a_servers_home_cvsignore_that_cannot_be_read_stops_a_pull() {
    let dir = fixture();
    let root = dir.path();
    let at = root.display();
    fs::create_dir_all(root.join("home/.cvsignore")).expect("mkdir");
    fs::create_dir(root.join("client")).expect("mkdir");
    let rsh = root.join("lsh");
    write(
        &rsh,
        &format!("#!/bin/sh\nshift\nHOME={at}/home exec \"$@\"\n"),
    );
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod");

    let output = Command::new(oc_rsync_bin())
        .args(["-rC", "--delete", "-e"])
        .arg(&rsh)
        .arg(format!("--rsync-path={}", oc_rsync_bin().display()))
        .arg(format!("localhost:{at}/src/"))
        .arg(format!("{at}/dst/"))
        .env("HOME", root.join("client"))
        .output()
        .expect("run oc-rsync");

    let code = stop_code(Route::Pull, "src");
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(left(root), ENTRIES, "{output:?}");
    let printed = String::from_utf8_lossy(&output.stderr);
    let line = format!("[sender] failed to read filter file {at}/home/.cvsignore: ");
    assert!(printed.contains(&line), "{output:?}");
}

/// `--read-batch` deletes by the filter files at the destination too.
///
/// upstream: main.c do_recv() runs the same generator for a batch.
#[test]
fn a_batch_replay_stops_at_a_filter_file_that_cannot_be_read() {
    let dir = fixture();
    let root = dir.path();
    let at = root.display();
    let run = |arguments: &[String]| {
        Command::new(oc_rsync_bin())
            .args(["-r", "--delete", "--filter=: .rules"])
            .args(arguments)
            .output()
            .expect("run oc-rsync")
    };
    let recorded = run(&[
        format!("--write-batch={at}/batch"),
        format!("{at}/src/"),
        format!("{at}/other/"),
    ]);
    assert_eq!(recorded.status.code(), Some(0), "{recorded:?}");

    fs::create_dir(root.join("dst/m/.rules")).expect("mkdir");
    let batch = format!("--read-batch={at}/batch");
    let output = run(&[batch, format!("{at}/dst/")]);
    assert_eq!(output.status.code(), Some(11), "{output:?}");
    assert_eq!(left(root), ENTRIES, "{output:?}");
    let printed = String::from_utf8_lossy(&output.stderr);
    let line = "[generator] failed to read filter file ";
    assert!(printed.contains(line), "{output:?}");
    assert!(printed.contains("/dst/m/.rules: "), "{output:?}");
}

/// The rules of `.more` still count next to a `.rules` that has none.
///
/// upstream: exclude.c:1721-1740 - a failed open without `XFLG_FATAL_ERRORS`
/// returns.
#[test]
fn what_has_no_rules_is_passed_over() {
    for program in programs() {
        for route in [Route::Local, Route::Push, Route::Pull] {
            'kinds: for kind in [
                "socket",
                "link to /dev/null",
                "link to itself",
                "unreadable file",
            ] {
                let unopenable = matches!(kind, "unreadable file" | "link to itself");
                if unopenable && route == Route::Local && program == oc_rsync_bin() {
                    // See `a_local_copy_deletes_nothing_without_a_file_it_may_not_open`.
                    continue;
                }
                let dir = fixture();
                let root = dir.path();
                for side in ["src", "dst"] {
                    let rules = root.join(side).join("m/.rules");
                    match kind {
                        // The socket stays after its listener is closed.
                        "socket" => drop(UnixListener::bind(&rules).expect("bind")),
                        "link to /dev/null" => symlink("/dev/null", &rules).expect("symlink"),
                        "link to itself" => symlink(".rules", &rules).expect("symlink"),
                        _ => {
                            fs::write(&rules, "- *\n").expect("write");
                            fs::set_permissions(&rules, fs::Permissions::from_mode(0o000))
                                .expect("chmod");
                            if fs::read(&rules).is_ok() {
                                // Root reads the file whatever its mode is.
                                continue 'kinds;
                            }
                        }
                    }
                }
                // The first rule keeps `.rules` itself out of the copy.
                let options = [
                    "--filter=- .rules",
                    "--filter=: .rules",
                    "--filter=: .more",
                    "--delete",
                ];
                let output = copy(&program, root, route, &options);
                let cell = format!("{route:?} {kind} {}", program.display());
                assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
                assert_eq!(left(root), ["secret", "sub/secret"], "{cell}");
            }
        }
    }
}

/// Nobody can tell what the rules in a file that may not be opened protect. A
/// local copy then copies every file and deletes nothing more. Without a delete
/// option such a file has no rules, as in rsync.
///
/// upstream: exclude.c:1721-1740 goes on without the rules in both cases.
#[test]
fn a_local_copy_deletes_nothing_without_a_file_it_may_not_open() {
    for (side, role) in [("src", "sender"), ("dst", "generator")] {
        for mode in [
            "--delete-before",
            "--delete-during",
            "--delete-delay",
            "--delete-after",
            "-r",
        ] {
            for (kind, action) in [("mode 000", "read"), ("link to itself", "inspect")] {
                let dir = fixture();
                let root = dir.path();
                let rules = root.join(side).join("m/.rules");
                if kind == "mode 000" {
                    fs::write(&rules, "- extra\n").expect("write");
                    fs::set_permissions(&rules, fs::Permissions::from_mode(0o000)).expect("chmod");
                    if fs::read(&rules).is_ok() {
                        // Root reads the file whatever its mode is.
                        continue;
                    }
                } else {
                    symlink(".rules", &rules).expect("symlink");
                }
                // The first rule keeps `.rules` itself out of the copy.
                let options = ["--filter=- .rules", "--filter=: .rules", mode];
                let output = copy(&oc_rsync_bin(), root, Route::Local, &options);

                let cell = format!("{side} {kind} {mode}: {output:?}");
                let printed = String::from_utf8_lossy(&output.stderr);
                let named = format!("rsync: [{role}] failed to {action} filter file ");
                if mode == "-r" {
                    assert_eq!(output.status.code(), Some(0), "{cell}");
                    assert!(printed.is_empty(), "{cell}");
                } else {
                    assert_eq!(output.status.code(), Some(23), "{cell}");
                    assert_eq!(printed.matches(&named).count(), 1, "{cell}");
                }
                assert_eq!(left(root), ENTRIES, "{cell}");
                for name in ["keep", "sub/keep"] {
                    let copied = fs::read_to_string(root.join("dst/m").join(name));
                    assert_eq!(copied.ok().as_deref(), Some("new\n"), "{name}: {cell}");
                }
            }
        }
    }
}
