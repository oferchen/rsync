//! `RSYNC_RSH` never routes a daemon operand through a remote shell.
//!
//! upstream: options.c:840 - only `-e`/`--rsh` sets `shell_cmd`. main.c:1505
//! and main.c:1539 choose `daemon_connection = shell_cmd ? 1 : -1`, and
//! main.c:540-542 reads `RSYNC_RSH` only inside `do_cmd()`, as the default
//! command for a remote shell that is being spawned anyway.
//!
//! Measured against rsync 3.5.2 with `RSYNC_RSH` set to a script and no `-e`:
//! `host::mod/`, `rsync://host/mod/` and `host::` all dial the daemon port and
//! never run the script. With `-e <script>` the script runs as
//! `<script> host rsync --server --daemon .`.
#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use tempfile::TempDir;
use test_support::oc_rsync_bin;

struct Fixture {
    dir: TempDir,
    port: u16,
    dialled: Receiver<()>,
}

impl Fixture {
    /// A remote shell that records that it ran, and a listener that reports
    /// the first connection and closes it without a greeting.
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let rsh = dir.path().join("rsh.sh");
        let marker = dir.path().join("shell-ran");
        fs::write(
            &rsh,
            format!("#!/bin/sh\necho \"$@\" > {}\nexit 7\n", marker.display()),
        )
        .expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (tx, dialled) = channel();
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                // Report before closing: the client cannot exit on the missing
                // greeting until the stream is dropped.
                let _ = tx.send(());
                drop(stream);
            }
        });
        Self { dir, port, dialled }
    }

    fn rsh(&self) -> PathBuf {
        self.dir.path().join("rsh.sh")
    }

    fn shell_command(&self) -> Option<String> {
        fs::read_to_string(self.dir.path().join("shell-ran")).ok()
    }

    fn command(&self, operand: &str) -> Command {
        let mut command = Command::new(oc_rsync_bin());
        command
            .env_remove("RSYNC_RSH")
            .env_remove("RSYNC_CONNECT_PROG")
            .arg(format!("--port={}", self.port))
            .arg(operand);
        if !operand.ends_with("::") {
            command.arg(self.dir.path().join("dest"));
        }
        command
    }

    fn run(&self, mut command: Command) -> Output {
        command.output().expect("run oc-rsync")
    }
}

const DAEMON_OPERANDS: [&str; 3] = ["127.0.0.1::mod/", "rsync://127.0.0.1/mod/", "127.0.0.1::"];

/// `RSYNC_RSH` alone leaves a daemon operand on the TCP socket: the port is
/// dialled and the shell never runs.
#[test]
fn rsync_rsh_env_alone_dials_the_daemon_port() {
    for operand in DAEMON_OPERANDS {
        let fx = Fixture::new();
        let mut command = fx.command(operand);
        command.env("RSYNC_RSH", fx.rsh());
        let out = fx.run(command);

        assert!(
            !out.status.success(),
            "{operand}: the listener sends no greeting"
        );
        assert_eq!(
            fx.shell_command(),
            None,
            "{operand}: RSYNC_RSH must not carry a daemon connection"
        );
        assert!(
            fx.dialled.try_recv().is_ok(),
            "{operand}: the daemon port must be dialled; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// An explicit `-e` reaches the daemon through the remote shell, with the
/// command line upstream builds (main.c:620-628), and dials nothing.
#[test]
fn explicit_rsh_carries_the_daemon_connection() {
    for operand in DAEMON_OPERANDS {
        let fx = Fixture::new();
        let mut command = fx.command(operand);
        command.arg("-e").arg(fx.rsh());
        let out = fx.run(command);

        assert!(!out.status.success(), "{operand}: the shell exits 7");
        assert_eq!(
            fx.shell_command().as_deref(),
            Some("127.0.0.1 rsync --server --daemon .\n"),
            "{operand}: stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            fx.dialled.try_recv().is_err(),
            "{operand}: -e must not open a socket"
        );
    }
}
