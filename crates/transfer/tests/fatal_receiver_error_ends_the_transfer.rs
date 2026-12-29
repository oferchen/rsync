//! A fatal error on the receiving side of a daemon transfer ends both sides,
//! at every protocol version.
//!
//! From protocol 31 on the failing side sends `MSG_ERROR_EXIT` and waits for
//! its peer to go (cleanup.c `_exit_cleanup()`). Below that the peer is told
//! nothing, so the connection has to close: upstream's generator, which owns it,
//! flushes its messages and exits. oc's receiving side is one process, and if it
//! waited like upstream's receiver process does, both sides would wait for each
//! other.
//!
//! The error is a write past `ulimit -f`, fatal in every program with
//! `RERR_FILEIO` (receiver.c `receive_data()`). Measured with 3.5.2 as the
//! receiver and 3.5.2 or 3.0.9 as the sender:
//!
//! | | protocol 29 and 30 | protocol 31 |
//! |---|---|---|
//! | push over TCP, the daemon receives | 12 | 11 |
//! | push over a remote shell, the daemon receives | 10 or 12 | 11 |
//! | pull, the client receives | 11 | 11 |
//!
//! Over a remote shell 3.5.2 closes while the client may still be writing, so
//! the client reports either its failed write or the end of the stream.
//!
//! A push over TCP is sent both as one file and as one file followed by many:
//! the many keep the client writing while the daemon ends, and a daemon that
//! closed with that data unread would reset the connection and turn 12 into 10.
//!
//! No cell depends on how fast the machine is. The module's `timeout` leaves the
//! client 450 seconds to finish, more than the test runner allows. A client that
//! pauses for 5 seconds between two files may find the end of the stream there,
//! and 3.5.2 then exits 12 without the cause, so the cause is not asked for in
//! that case. The unit tests of the drain cover when the stream ends, with their
//! own clock.
//!
//! A run that hangs is ended by the test runner's own limit.
#![cfg(unix)]
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use test_support::inetd_server::{InetdCommand, InetdServer};
use test_support::oc_daemon::OcDaemon;
use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

/// Ignores `SIGXFSZ`, so the write fails with `EFBIG` instead of ending the
/// process, and caps files at 100 blocks.
const LIMIT_FILE_SIZE: &str = "trap '' XFSZ; ulimit -f 100; exec \"$@\"";

/// Names the config [`serve_until_stdin_closes`] serves, in the copy of this
/// test binary that [`LimitedDaemon`] runs.
const SERVE_CONFIG: &str = "OC_RSYNC_TEST_SERVE_CONFIG";

/// The name of the cell that turns into the daemon.
const SERVE_CELL: &str = "serve_until_stdin_closes";

/// An oc daemon on a TCP listener whose files cannot grow past the limit.
///
/// The limit is inherited, so the daemon runs in a copy of this test binary
/// that a limited shell starts. It ends when its stdin closes.
struct LimitedDaemon {
    child: Child,
    port: u16,
}

impl LimitedDaemon {
    fn start(config: &Path) -> Self {
        let mut child = Command::new("sh")
            .args(["-c", LIMIT_FILE_SIZE, "sh"])
            .arg(std::env::current_exe().expect("test binary path"))
            .args([SERVE_CELL, "--exact", "--nocapture"])
            .env(SERVE_CONFIG, config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the daemon");
        let stdout = child.stdout.as_mut().expect("piped stdout");
        let port = BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.split_once("port=")?.1.parse().ok())
            .expect("the daemon names its port");
        Self { child, port }
    }
}

impl Drop for LimitedDaemon {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

/// The daemon side of [`LimitedDaemon`]; an ordinary run has nothing to serve.
#[test]
fn serve_until_stdin_closes() {
    let Some(config) = std::env::var_os(SERVE_CONFIG) else {
        return;
    };
    let daemon = OcDaemon::builder(config).spawn().expect("spawn daemon");
    println!("\nport={}", daemon.port());
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}

#[derive(Clone, Copy, Debug)]
enum Source {
    /// One file, too large for the limit.
    OneFile,
    /// That file and 3,000 small ones after it.
    ManyFiles,
}

#[derive(Clone, Copy, Debug)]
enum Route {
    /// The client connects to the daemon's socket.
    Tcp,
    /// The client starts the daemon through a remote shell.
    RemoteShell,
}

struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    fn new(source: Source) -> Self {
        let root = create_tempdir();
        let path = root.path();
        for dir in ["src", "dst"] {
            fs::create_dir(path.join(dir)).expect("mkdir");
        }
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(path.join("src/a"), data).expect("write source");
        if matches!(source, Source::ManyFiles) {
            for i in 0..3_000 {
                fs::write(path.join(format!("src/f{i}")), b"x").expect("write source");
            }
        }
        fs::write(
            path.join("rsyncd.conf"),
            format!(
                "use chroot = no\n[m]\npath = {}\nread only = no\ntimeout = 900\n",
                path.display()
            ),
        )
        .expect("write config");
        Self { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn config(&self) -> PathBuf {
        self.path().join("rsyncd.conf")
    }

    fn config_arg(&self) -> String {
        format!("--config={}", self.config().display())
    }

    /// A remote shell that starts `daemon`, with the file size limit when it
    /// receives.
    fn remote_shell(&self, daemon: &Path, limited: bool) -> PathBuf {
        let script = self.path().join("rsh");
        let limit = if limited {
            "trap '' XFSZ; ulimit -f 100\n"
        } else {
            ""
        };
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n{limit}exec '{}' '{}' --server --daemon .\n",
                daemon.display(),
                self.config_arg()
            ),
        )
        .expect("write remote shell");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        script
    }

    /// Serves `sender`, an oc or upstream binary, without a limit.
    fn serve(&self, sender: &Path) -> InetdServer {
        let command = InetdCommand::discarding_stderr(sender)
            .expect("open /dev/null")
            .arg(self.config_arg());
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        InetdServer::start(listener, command).expect("serve")
    }
}

/// A daemon that ends with the cell.
enum Served {
    Receiver { _daemon: LimitedDaemon },
    Sender { _server: InetdServer },
}

/// The client's exit code and stderr of one transfer of `src/` into `dst/`,
/// where oc receives and `sender` sends.
fn transfer(
    route: Route,
    push: bool,
    protocol: u8,
    sender: &Path,
    source: Source,
) -> (Option<i32>, String) {
    let oc = oc_rsync_bin();
    let fixture = Fixture::new(source);
    let (client, daemon) = if push {
        (sender, oc.as_path())
    } else {
        (oc.as_path(), sender)
    };
    let mut command = if push {
        Command::new(client)
    } else {
        let mut limited = Command::new("sh");
        limited.args(["-c", LIMIT_FILE_SIZE, "sh"]).arg(client);
        limited
    };
    command
        .current_dir(fixture.path())
        .arg("-r")
        .arg(format!("--protocol={protocol}"));
    let (module, _served) = match route {
        Route::Tcp => {
            let (port, served) = if push {
                let daemon = LimitedDaemon::start(&fixture.config());
                (daemon.port, Served::Receiver { _daemon: daemon })
            } else {
                let server = fixture.serve(daemon);
                (server.port(), Served::Sender { _server: server })
            };
            (format!("rsync://127.0.0.1:{port}/m"), Some(served))
        }
        Route::RemoteShell => {
            command.arg("-e").arg(fixture.remote_shell(daemon, push));
            ("host::m".to_owned(), None)
        }
    };
    if push {
        command.arg("src/").arg(format!("{module}/dst/"));
    } else {
        command.arg(format!("{module}/src/")).arg("dst/");
    }
    let output = command.output().expect("run client");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// oc, and each installed upstream that speaks `protocol`.
fn senders(protocol: u8) -> Vec<PathBuf> {
    let mut senders = vec![oc_rsync_bin()];
    let mut upstream = |version| {
        if let Some(found) = require_upstream_rsync(version) {
            senders.push(found.binary().to_path_buf());
        }
    };
    upstream(UpstreamVersion::V3_5_2);
    // 3.0.9 speaks protocol 30 at most: the peer this matters for.
    if protocol <= 30 {
        upstream(UpstreamVersion::V3_0_9);
    }
    senders
}

/// Runs every cell at the same time, since a client below protocol 31 waits
/// some seconds for the end of the stream, and checks the exit code and, where
/// it cannot be lost, that the cause of the failure reaches the user.
fn assert_ends(
    push: bool,
    protocols: &[u8],
    cells: &[(Route, Source)],
    expected: impl Fn(Route, u8) -> &'static [i32] + Sync,
) {
    let expected = &expected;
    std::thread::scope(|scope| {
        for &protocol in protocols {
            for sender in senders(protocol) {
                for &(route, source) in cells {
                    let sender = sender.clone();
                    scope.spawn(move || {
                        let cell = format!(
                            "{route:?}, {source:?}, protocol {protocol}, {}",
                            sender.display()
                        );
                        let (code, stderr) = transfer(route, push, protocol, &sender, source);
                        eprintln!("cell: {cell}: exit {code:?}");
                        assert!(
                            code.is_some_and(|code| expected(route, protocol).contains(&code)),
                            "{cell}: exit {code:?}\n{stderr}"
                        );
                        let may_end_between_files =
                            push && protocol < 31 && matches!(source, Source::ManyFiles);
                        assert!(
                            may_end_between_files || stderr.contains("[receiver] write failed on "),
                            "{cell}: the cause must reach the user\n{stderr}"
                        );
                    });
                }
            }
        }
    });
}

const CELLS: [(Route, Source); 3] = [
    (Route::Tcp, Source::OneFile),
    (Route::Tcp, Source::ManyFiles),
    (Route::RemoteShell, Source::OneFile),
];

#[test]
fn a_push_ends_when_the_daemon_cannot_write() {
    assert_ends(true, &[29, 30, 31], &CELLS, |route, protocol| {
        match (route, protocol) {
            (_, 31..) => &[11],
            (Route::Tcp, _) => &[12],
            (Route::RemoteShell, _) => &[10, 12],
        }
    });
}

#[test]
fn a_pull_ends_when_the_client_cannot_write() {
    assert_ends(false, &[29, 30, 31], &CELLS, |_, _| &[11]);
}
