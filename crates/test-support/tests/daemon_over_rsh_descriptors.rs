//! A daemon started over a remote shell works with the descriptors it is given,
//! blocking or not.
//!
//! upstream: main.c main() sets both descriptors non-blocking before
//! start_daemon(). From then on io.c safe_read() and safe_write() poll for each
//! line of the greeting, and perform_io() reads the client while it waits to
//! write. A daemon that blocks in a write instead stops for ever on a push of
//! many block sums, because the client waits for it to read. One that takes the
//! mode as it finds it ends with `Resource temporarily unavailable`.

#![cfg(unix)]

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;
use test_support::{
    Deadlined, UpstreamVersion, oc_rsync_bin, require_upstream_rsync, run_deadlined,
};

/// Only a run that has stopped takes this long.
const BUDGET: Duration = Duration::from_secs(120);

/// With `-B200` the block sums of these files are several times what the pipes
/// and the client's input buffer hold, and so are their data.
const FILES: usize = 12;
const FILE_LEN: usize = 1024 * 1024;

/// Bytes without a repeated block; `seed` selects the sequence.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        // SplitMix64.
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut word = state;
        word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bytes.extend_from_slice(&(word ^ (word >> 31)).to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

struct Fixture {
    dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical tempdir");
        let fixture = Self { dir, root };
        fixture.script("blocking-rsh", "shift\nexec \"$@\"\n");
        let conf = fixture.path("rsyncd.conf");
        let text = format!(
            "use chroot = no\n[mod]\npath = {}\nread only = no\n",
            fixture.root.display()
        );
        fs::write(&conf, text).expect("write config");
        let daemon = format!(
            "exec '{}' '--config={}' \"$@\"\n",
            oc_rsync_bin().display(),
            conf.display()
        );
        fixture.script("daemon", &daemon);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.path(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    }

    /// The remote shells, by the kind of descriptors the daemon gets from a
    /// client that hands over blocking ones.
    fn shells(&self) -> [(&'static str, PathBuf); 2] {
        let nonblocking = PathBuf::from(env!("CARGO_BIN_EXE_nonblocking-rsh"));
        [
            ("blocking", self.path("blocking-rsh")),
            ("non-blocking", nonblocking),
        ]
    }

    /// Updates every file of `dst` from `src`, one of them behind the daemon.
    fn update(&self, client: &Path, shell: &Path, pull: bool) -> Deadlined {
        let dst = self.path("dst");
        let _ = fs::remove_dir_all(&dst);
        fs::create_dir(&dst).expect("create dst");
        for index in 0..FILES {
            // One byte more, so that the size alone asks for an update.
            let old = noise(1000 + index as u64, FILE_LEN + 1);
            fs::write(dst.join(index.to_string()), old).expect("write old file");
        }
        let (from, to) = if pull {
            ("localhost::mod/src/", "dst/")
        } else {
            ("src/", "localhost::mod/dst/")
        };
        let mut command = Command::new(client);
        command
            .current_dir(self.dir.path())
            // Without this rsync's client hands over a non-blocking output.
            .args(["-r", "--no-whole-file", "-B200", "--blocking-io", "-e"])
            .arg(shell)
            .arg(format!("--rsync-path={}", self.path("daemon").display()))
            .args([from, to]);
        run_deadlined(&mut command, BUDGET).expect("spawn the client")
    }
}

/// Every route over both kinds of descriptors ends, and the files are right.
#[test]
fn updates_end_over_both_kinds_of_descriptors() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.path("src")).expect("create src");
    for index in 0..FILES {
        let new = noise(index as u64, FILE_LEN);
        fs::write(fixture.path("src").join(index.to_string()), new).expect("write new file");
    }
    let mut clients = vec![("this client", oc_rsync_bin())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        clients.push(("rsync 3.5.2", upstream.binary().to_path_buf()));
    }
    for (who, client) in &clients {
        for (kind, shell) in fixture.shells() {
            for pull in [false, true] {
                let route = if pull { "pull" } else { "push" };
                let cell = format!("{route}, {who}, {kind} descriptors");
                match fixture.update(client, &shell, pull) {
                    Deadlined::Finished { status, stderr, .. } => assert!(
                        status.success(),
                        "{cell}: {status}: {}",
                        String::from_utf8_lossy(&stderr)
                    ),
                    Deadlined::Expired { .. } => panic!("{cell}: the transfer stopped"),
                }
                for index in 0..FILES {
                    let copied = fs::read(fixture.path("dst").join(index.to_string()))
                        .expect("read the updated file");
                    assert!(
                        copied == noise(index as u64, FILE_LEN),
                        "{cell}: file {index} differs"
                    );
                }
            }
        }
    }
}

/// The daemon waits for each byte of the greeting, and leaves both descriptors
/// in non-blocking mode as rsync does. The test keeps a handle on them, as a
/// user's shell may.
#[test]
fn the_greeting_waits_for_the_client_and_the_mode_stays() {
    let fixture = Fixture::new();
    for (kind, shell) in fixture.shells() {
        let (daemon_in, mut to_daemon) = io::pipe().expect("pipe to the daemon");
        let (mut from_daemon, daemon_out) = io::pipe().expect("pipe from the daemon");
        let mut daemon = Command::new(shell)
            .arg("localhost")
            .arg(fixture.path("daemon"))
            .args(["--server", "--daemon", "."])
            .stdin(daemon_in.try_clone().expect("the daemon's input"))
            .stdout(daemon_out.try_clone().expect("the daemon's output"))
            .spawn()
            .expect("start the daemon");
        let mut greeting = [0u8; 8];
        from_daemon.read_exact(&mut greeting).expect("greeting");
        assert_eq!(&greeting, b"@RSYNCD:", "{kind}");
        for byte in b"@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\n#list\n" {
            to_daemon.write_all(&[*byte]).expect("send one byte");
        }
        daemon.wait().expect("wait for the daemon");
        #[cfg(target_os = "linux")]
        assert!(
            is_nonblocking(&daemon_in) && is_nonblocking(&daemon_out),
            "{kind}: the mode after the session"
        );
        drop((daemon_in, daemon_out));
        let mut rest = String::new();
        from_daemon.read_to_string(&mut rest).expect("module list");
        assert!(rest.contains("\nmod"), "{kind}: {rest}");
        assert!(rest.ends_with("@RSYNCD: EXIT\n"), "{kind}: {rest}");
    }
}

/// Whether the open file behind `fd` is in non-blocking mode.
#[cfg(target_os = "linux")]
fn is_nonblocking(fd: &impl std::os::fd::AsRawFd) -> bool {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
        .expect("read the descriptor's flags");
    let flags = info
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .expect("a flags line");
    // The flags are octal; O_NONBLOCK is 04000.
    u32::from_str_radix(flags.trim(), 8).expect("octal flags") & 0o4000 != 0
}
