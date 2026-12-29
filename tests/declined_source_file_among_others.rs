//! A receiver skips the files its sender cannot open and takes in all others,
//! wherever the unreadable ones sit and however large their neighbours are.
//!
//! The sender reports a file it cannot open as a message (`MSG_NO_SEND`,
//! sender.c:816), and messages leave ahead of file data that is still buffered
//! (io.c:667-675). Behind a file of 64 KiB or more, the message therefore
//! arrives in the middle of that file's data. rsync 3.5.2 handles it and reads
//! on (io.c:1959-1975); an oc receiver took it for the end of the read, exited
//! with code 11 and left the destination without that file and all after it.
//!
//! Protocols 28 and 29 are not covered: below protocol 30 the sender skips such
//! a file without a message (sender.c:815), which is another defect (#9274).
//!
//! Every cell puts oc on the receiving side, with an oc sender and, when a
//! 3.5.2 binary is available, with that as the sender. MEASURED with rsync
//! 3.5.2 on both ends: each cell exits 23 and copies every readable file. A
//! file that vanishes after it was listed is declined in the same way and makes
//! the exit code 24.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use test_support::deadline::{Deadlined, run_deadlined};
use test_support::{UpstreamVersion, require_upstream_rsync};

/// Generous for a debug build; only a hang can reach it.
const BUDGET: Duration = Duration::from_secs(120);

/// upstream: errcode.h `RERR_PARTIAL`.
const RERR_PARTIAL: i32 = 23;

/// upstream: errcode.h `RERR_VANISHED`.
#[cfg(target_os = "linux")]
const RERR_VANISHED: i32 = 24;

/// Larger than any buffer between the sender's file read and the socket, so
/// that part of the file is still on its way when the next open fails.
const LARGE: usize = 200_000;
const SMALL: usize = 5;

/// The last line of a run that exits with `RERR_VANISHED`: a warning, not an
/// error.
///
/// upstream: log.c log_exit()
#[cfg(target_os = "linux")]
const VANISHED_LINE: &str =
    "rsync warning: some files vanished before they could be transferred (code 24) at ";

/// Name, size, and whether the sender can open it.
type Source = (&'static str, usize, bool);

const MIDDLE: &[Source] = &[("a", LARGE, true), ("b", SMALL, false), ("c", SMALL, true)];

/// Where the unreadable files sit.
const LAYOUTS: &[&[Source]] = &[
    &[("a", SMALL, false), ("b", LARGE, true), ("c", SMALL, true)],
    MIDDLE,
    &[("a", LARGE, true), ("b", LARGE, true), ("c", SMALL, false)],
    &[
        ("a", LARGE, true),
        ("b", SMALL, false),
        ("c", SMALL, false),
        ("d", SMALL, false),
        ("e", SMALL, true),
    ],
    &[
        ("a", SMALL, true),
        ("b", SMALL, false),
        ("c", SMALL, true),
        ("d", SMALL, false),
    ],
    &[
        ("a", LARGE, true),
        ("b", SMALL, false),
        ("c", LARGE, true),
        ("d", SMALL, false),
        ("e", LARGE, true),
        ("f", SMALL, false),
    ],
];

/// Options that change how replies are read. `-vv` adds rows that are answered
/// without file data, `-z` reads the data through a decompressor.
const OPTIONS: &[&[&str]] = &[
    &["-z"],
    &["-vv"],
    &["--no-inc-recursive"],
    &["--protocol=31"],
    &["--protocol=30"],
    &["--remove-source-files"],
];

#[derive(Clone, Copy, Debug)]
enum Leg {
    ShellPush,
    ShellPull,
    DaemonPush,
    DaemonPull,
}

fn oc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn content(name: &str, size: usize) -> Vec<u8> {
    name.bytes().cycle().take(size).collect()
}

/// The regular files of `dir`, by name.
fn files(dir: &Path) -> BTreeMap<String, usize> {
    fs::read_dir(dir)
        .expect("read directory")
        .map(|entry| {
            let entry = entry.expect("directory entry");
            let size = entry.metadata().expect("stat").len() as usize;
            (entry.file_name().into_string().expect("UTF-8 name"), size)
        })
        .collect()
}

/// Writes `sources` below `root/src` and creates `root/dst`.
///
/// Returns `None` when this user can read a mode-000 file (root, or
/// `CAP_DAC_OVERRIDE`): the sender would then send every file.
fn fixture(sources: &[Source]) -> Option<TempDir> {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir(&src).expect("create src");
    fs::create_dir(temp.path().join("dst")).expect("create dst");
    for &(name, size, readable) in sources {
        let path = src.join(name);
        fs::write(&path, content(name, size)).expect("write source");
        if !readable {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
            if fs::File::open(&path).is_ok() {
                eprintln!("skipping: this user can read a mode-000 file");
                return None;
            }
        }
    }
    Some(temp)
}

/// Writes the remote shell `root/rsh`, which runs the server under `wrapper`.
fn write_rsh(root: &Path, wrapper: &str) {
    let rsh = root.join("rsh");
    fs::write(&rsh, format!("#!/bin/sh\nshift\nexec {wrapper} \"$@\"\n")).expect("write rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
}

/// Runs one transfer from `src/` to `dst/` with oc receiving, and returns the
/// exit code and the client's stderr.
fn transfer(root: &Path, sender: &Path, leg: Leg, options: &[&str]) -> (i32, String) {
    let receiver = oc();
    let (client, server) = match leg {
        Leg::ShellPush | Leg::DaemonPush => (sender, receiver.as_path()),
        Leg::ShellPull | Leg::DaemonPull => (receiver.as_path(), sender),
    };
    let wrapped = root.join("server");
    let server = if wrapped.exists() {
        wrapped.as_path()
    } else {
        server
    };
    let mut command = Command::new(client);
    command.arg("-a").args(options).current_dir(root);
    let remote = match leg {
        Leg::ShellPush | Leg::ShellPull => {
            let rsh = root.join("rsh");
            if !rsh.exists() {
                write_rsh(root, "");
            }
            command
                .arg("-e")
                .arg(&rsh)
                .arg(format!("--rsync-path={}", server.display()));
            format!("localhost:{}", root.display())
        }
        Leg::DaemonPush | Leg::DaemonPull => {
            let conf = root.join("rsyncd.conf");
            fs::write(
                &conf,
                format!(
                    "use chroot = no\n[m]\npath = {}\nread only = no\n",
                    root.display()
                ),
            )
            .expect("write config");
            command.env(
                "RSYNC_CONNECT_PROG",
                format!("{} --daemon --config={}", server.display(), conf.display()),
            );
            "rsync://localhost/m".to_owned()
        }
    };
    match leg {
        Leg::ShellPush | Leg::DaemonPush => {
            command.arg("src/").arg(format!("{remote}/dst/"));
        }
        Leg::ShellPull | Leg::DaemonPull => {
            command.arg(format!("{remote}/src/")).arg("dst/");
        }
    }
    finish(&mut command, &format!("{leg:?} {options:?}"))
}

/// Runs `command` to its end and returns the exit code and stderr.
fn finish(command: &mut Command, label: &str) -> (i32, String) {
    match run_deadlined(command, BUDGET).expect("spawn client") {
        Deadlined::Finished { status, stderr, .. } => (
            status.code().expect("exit code"),
            String::from_utf8_lossy(&stderr).into_owned(),
        ),
        Deadlined::Expired { budget, stderr, .. } => panic!(
            "{label} did not finish within {budget:?}: {}",
            String::from_utf8_lossy(&stderr)
        ),
    }
}

/// Runs one cell on every leg: exit 23, every readable file complete, no
/// unreadable one created, and no source removed that was not copied.
fn check(sender: &Path, sources: &[Source], options: &[&str]) {
    for leg in [
        Leg::ShellPush,
        Leg::ShellPull,
        Leg::DaemonPush,
        Leg::DaemonPull,
    ] {
        let Some(temp) = fixture(sources) else {
            return;
        };
        let root = temp.path();
        let (code, stderr) = transfer(root, sender, leg, options);
        let label = format!("{leg:?} {options:?} {sources:?} from {}", sender.display());
        assert_eq!(code, RERR_PARTIAL, "{label}: {stderr}");

        let sized = |keep: fn(bool) -> bool| -> BTreeMap<String, usize> {
            sources
                .iter()
                .filter(|&&(_, _, readable)| keep(readable))
                .map(|&(name, size, _)| (name.to_owned(), size))
                .collect()
        };
        let dst = root.join("dst");
        assert_eq!(files(&dst), sized(|readable| readable), "{label}: {stderr}");
        for (name, size) in files(&dst) {
            assert!(
                fs::read(dst.join(&name)).expect("read copy") == content(&name, size),
                "{label}: {name} differs"
            );
        }
        let left = if options.contains(&"--remove-source-files") {
            sized(|readable| !readable)
        } else {
            sized(|_| true)
        };
        assert_eq!(files(&root.join("src")), left, "{label}: {stderr}");
    }
}

#[test]
fn an_oc_receiver_skips_only_the_files_an_oc_sender_declines() {
    for layout in LAYOUTS {
        check(&oc(), layout, &[]);
    }
}

#[test]
fn an_oc_receiver_skips_only_the_files_a_3_5_2_sender_declines() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    for layout in LAYOUTS {
        check(upstream.binary(), layout, &[]);
    }
}

#[test]
fn options_do_not_change_what_an_oc_receiver_skips() {
    for options in OPTIONS {
        check(&oc(), MIDDLE, options);
    }
}

#[test]
fn options_do_not_change_what_is_skipped_from_a_3_5_2_sender() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    for options in OPTIONS {
        check(upstream.binary(), MIDDLE, options);
    }
}

/// A receiver has at most 64 requests outstanding. A report answers one of them,
/// so a run of skipped files that fills them all does not stop the transfer. The
/// last layout has one skipped file ahead of such a run.
#[test]
fn a_run_of_declined_files_as_long_as_the_request_window_is_skipped() {
    let run = |count: usize| {
        (100..100 + count).map(|n| -> Source { (&*format!("n{n}").leak(), SMALL, false) })
    };
    let mut layouts: Vec<Vec<Source>> = Vec::new();
    for count in [63, 64] {
        let mut layout: Vec<Source> = vec![("a", SMALL, true)];
        layout.extend(run(count));
        layout.push(("z", SMALL, true));
        layouts.push(layout);
    }
    let mut mixed: Vec<Source> = vec![("a", SMALL, true), ("b", SMALL, false), ("m", SMALL, true)];
    mixed.extend(run(64));
    mixed.push(("z", SMALL, true));
    layouts.push(mixed);

    let mut senders = vec![oc()];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        senders.push(upstream.binary().to_path_buf());
    }
    for sender in &senders {
        for layout in &layouts {
            for protocol in ["--protocol=33", "--protocol=30"] {
                check(sender, layout, &[protocol]);
            }
        }
    }
}

/// The batch of such a pull holds every file that was sent, and nothing for the
/// declined one. MEASURED with rsync 3.5.2 for the pull and the replay: both
/// exit 23, and the replay names the file it has no data for.
#[test]
fn a_batch_recorded_around_a_declined_file_replays_the_others() {
    let mut replayers = vec![oc()];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        replayers.push(upstream.binary().to_path_buf());
    }
    for protocol in ["--protocol=33", "--protocol=30"] {
        let Some(temp) = fixture(MIDDLE) else {
            return;
        };
        let root = temp.path();
        let options = [protocol, "--write-batch=batch"];
        let (code, stderr) = transfer(root, &oc(), Leg::ShellPull, &options);
        assert_eq!(code, RERR_PARTIAL, "{protocol} pull: {stderr}");

        for (index, replayer) in replayers.iter().enumerate() {
            let label = format!("{protocol} replayed by {}", replayer.display());
            let replayed = root.join(format!("replayed{index}"));
            fs::create_dir(&replayed).expect("create the replay destination");
            let mut command = Command::new(replayer);
            command
                .args(["-a", protocol, "--read-batch=batch"])
                .arg(&replayed)
                .current_dir(root);
            let (code, stderr) = finish(&mut command, &label);
            assert_eq!(code, RERR_PARTIAL, "{label}: {stderr}");
            assert!(
                stderr.contains("(No batched update for \"b\")"),
                "{label}: {stderr}"
            );
            assert_eq!(files(&replayed), files(&root.join("dst")), "{label}");
            for (name, size) in [("a", LARGE), ("c", SMALL)] {
                assert!(
                    fs::read(replayed.join(name)).expect("read replay") == content(name, size),
                    "{label}: {name} differs"
                );
            }
        }
    }
}

/// Relays the server's stdio and removes a file once it is listed. argv: the
/// sender's direction (`up` is client to server), the file, then the server
/// command. The file goes before the first bytes to the sender that follow its
/// name, `vanishing`, in the file list, so no timing is involved. The client may
/// leave the relay's stdio non-blocking.
#[cfg(target_os = "linux")]
const RELAY: &str = r"import os, subprocess, sys, threading
sender, gone = sys.argv[1:3]
os.set_blocking(0, True)
os.set_blocking(1, True)
p = subprocess.Popen(sys.argv[3:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
listed = threading.Event()
def pump(src, dst, name):
    tail, done = b'', False
    try:
        while True:
            b = os.read(src, 65536)
            if not b:
                break
            if name == sender:
                tail = tail[-16:] + b
                if b'vanishing' in tail:
                    listed.set()
            elif listed.is_set() and not done:
                os.unlink(gone)
                done = True
            view = memoryview(b)
            while view:
                view = view[os.write(dst, view):]
    except BrokenPipeError:
        pass
def up():
    pump(0, p.stdin.fileno(), 'up')
    p.stdin.close()
threading.Thread(target=up, daemon=True).start()
pump(p.stdout.fileno(), 1, 'down')
sys.exit(p.wait())
";

/// upstream: sender.c:803-807 - a file that is gone is reported as vanished and
/// declined, so the transfer goes on and exits 24. MEASURED with rsync 3.5.2 on
/// both ends at protocols 30 and 33, push and pull.
#[cfg(target_os = "linux")]
#[test]
fn a_file_that_vanishes_behind_a_large_one_costs_only_itself() {
    let mut senders = vec![oc()];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        senders.push(upstream.binary().to_path_buf());
    }
    let sources: &[Source] = &[
        ("a", LARGE, true),
        ("b-vanishing", SMALL, true),
        ("c", SMALL, true),
    ];
    for sender in &senders {
        for (leg, direction) in [(Leg::ShellPush, "up"), (Leg::ShellPull, "down")] {
            for protocol in ["--protocol=33", "--protocol=31", "--protocol=30"] {
                let label = format!("{leg:?} {protocol} from {}", sender.display());
                let temp = fixture(sources).expect("every file is readable");
                let root = temp.path();
                fs::write(root.join("relay.py"), RELAY).expect("write relay");
                let gone = root.join("src/b-vanishing");
                write_rsh(
                    root,
                    &format!(
                        "python3 -I '{}/relay.py' {direction} '{}'",
                        root.display(),
                        gone.display()
                    ),
                );
                let (code, stderr) = transfer(root, sender, leg, &[protocol]);
                assert!(!gone.exists(), "{label}: the file never vanished: {stderr}");
                assert_eq!(code, RERR_VANISHED, "{label}: {stderr}");
                assert!(stderr.contains("file has vanished: "), "{label}: {stderr}");
                assert!(stderr.contains(VANISHED_LINE), "{label}: {stderr}");
                let dst = root.join("dst");
                let copied = BTreeMap::from([("a".to_owned(), LARGE), ("c".to_owned(), SMALL)]);
                assert_eq!(files(&dst), copied, "{label}: {stderr}");
                for (name, size) in copied {
                    assert!(
                        fs::read(dst.join(&name)).expect("read copy") == content(&name, size),
                        "{label}: {name} differs"
                    );
                }
            }
        }
    }
}

/// Exit code 24 stands for vanished files only, so a script may accept it. When
/// another file could not be written in the same run, the client exits 23 on
/// every route, whichever side saw which of the two.
///
/// The server runs behind the relay, so the file goes at a fixed point of the
/// protocol. A directory that is not empty stands in the way of `c`.
///
/// One leg ends with 24 also when `c` was not written, as with rsync 3.5.3: a
/// daemon that runs as `--server` prints that error itself, and
/// `RSYNC_CONNECT_PROG` hides its exit code, so the client learns nothing of it.
/// A daemon on a socket, which the relay cannot offer, sends the error.
///
/// upstream: cleanup.c merge_exit_status(), check_vanished_status()
#[cfg(target_os = "linux")]
#[test]
fn a_vanished_file_does_not_hide_one_that_was_not_written() {
    let sources: &[Source] = &[
        ("a", SMALL, true),
        ("b-vanishing", SMALL, true),
        ("c", SMALL, true),
    ];
    for (leg, direction) in [
        (Leg::ShellPush, "up"),
        (Leg::ShellPull, "down"),
        (Leg::DaemonPush, "up"),
        (Leg::DaemonPull, "down"),
    ] {
        for blocked in [false, true] {
            let label = format!("{leg:?}, blocked: {blocked}");
            let temp = fixture(sources).expect("every file is readable");
            let root = temp.path();
            let gone = root.join("src/b-vanishing");
            let blocker = root.join("dst/c");
            if blocked {
                fs::create_dir(&blocker).expect("create the blocker");
                fs::write(blocker.join("keep"), "k").expect("fill the blocker");
            }
            // The relay's pipes are no socket, so the daemon has to be started
            // the way a remote shell starts it.
            let arguments = match leg {
                Leg::ShellPush | Leg::ShellPull => "\"$@\"",
                Leg::DaemonPush | Leg::DaemonPull => "--server \"$@\" .",
            };
            fs::write(root.join("relay.py"), RELAY).expect("write relay");
            let server = root.join("server");
            fs::write(
                &server,
                format!(
                    "#!/bin/sh\nexec python3 -I '{}/relay.py' {direction} '{}' '{}' {arguments}\n",
                    root.display(),
                    gone.display(),
                    oc().display()
                ),
            )
            .expect("write server");
            fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).expect("chmod server");

            let (code, stderr) = transfer(root, &oc(), leg, &[]);
            assert!(!gone.exists(), "{label}: the file never vanished: {stderr}");
            assert!(stderr.contains("file has vanished: "), "{label}: {stderr}");
            if blocked {
                assert!(
                    stderr.contains("could not make way for new regular file: c"),
                    "{label}: {stderr}"
                );
                assert!(blocker.join("keep").exists(), "{label}: {stderr}");
            }
            let client_knows = !matches!(leg, Leg::DaemonPush);
            if blocked && client_knows {
                assert_eq!(code, RERR_PARTIAL, "{label}: {stderr}");
                assert!(!stderr.contains(VANISHED_LINE), "{label}: {stderr}");
            } else {
                assert_eq!(code, RERR_VANISHED, "{label}: {stderr}");
                assert!(stderr.contains(VANISHED_LINE), "{label}: {stderr}");
                assert!(!stderr.contains("rsync error:"), "{label}: {stderr}");
            }
        }
    }
}
