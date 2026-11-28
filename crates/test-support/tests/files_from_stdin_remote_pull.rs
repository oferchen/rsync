//! A pull whose `--files-from=-` list arrives on the client's standard input
//! transfers the listed files.
//!
//! upstream: options.c:2678-2679 makes `--files-from=-` descriptor 0 and
//! main.c:1432-1435 hands it to `start_filesfrom_forwarding()`, so
//! io.c:455 `forward_filesfrom_data()` is its only reader. The client must not
//! read standard input anywhere else: a second reader finds it at end of file
//! and forwards an empty list, and the pull then exits 0 having copied
//! nothing.
//!
//! Every cell asserts the exit code and tree measured with rsync 3.5.2. When
//! the 3.5.2 oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`), it runs the same
//! pull and must match.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(feature = "daemon")]
use test_support::oc_daemon::OcDaemon;
use test_support::{
    Deadlined, UpstreamVersion, oc_rsync_bin, require_upstream_rsync, run_deadlined_with_stdin,
};

const BUDGET: Duration = Duration::from_secs(120);
/// The list piped to the client: two of the three source files.
const LIST: &[u8] = b"dir/one.txt\ndir/three.txt\n";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// `src/dir/{one,two,three}.txt` and a remote shell that drops the host.
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let dir = root.join("src").join("dir");
        fs::create_dir_all(&dir).expect("mkdir source dir");
        for name in ["one.txt", "two.txt", "three.txt"] {
            fs::write(dir.join(name), format!("{name}\n")).expect("write source file");
        }
        let rsh = root.join("lsh");
        fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        Self { _temp: temp, root }
    }

    /// A fresh, empty destination.
    fn dest(&self) -> PathBuf {
        let dest = self.root.join("dst");
        if dest.exists() {
            fs::remove_dir_all(&dest).expect("clear destination");
        }
        fs::create_dir(&dest).expect("mkdir destination");
        dest
    }

    /// `client --files-from=- <source> dst/` with [`LIST`] on standard input.
    fn pull(&self, client: &Path, source: &str, extra: &[String]) -> (Option<i32>, Vec<String>) {
        let dest = self.dest();
        let mut command = Command::new(client);
        command
            .arg("--files-from=-")
            .args(extra)
            .arg(source)
            .arg(format!("{}/", dest.display()));
        let Deadlined::Finished { status, stderr, .. } =
            run_deadlined_with_stdin(&mut command, BUDGET, Some(LIST)).expect("spawn client")
        else {
            panic!("the pull did not finish within {BUDGET:?}");
        };
        assert!(
            status.code() == Some(0),
            "pull failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        (status.code(), tree(&dest))
    }

    /// The remote-shell spelling of `src/`, with `client` on both ends.
    fn rsh_args(&self, client: &Path) -> (String, Vec<String>) {
        (
            format!("localhost:{}/", self.root.join("src").display()),
            vec![
                "-e".to_owned(),
                self.root.join("lsh").display().to_string(),
                format!("--rsync-path={}", client.display()),
            ],
        )
    }
}

/// Every path below `dir`, relative and sorted.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            out.push(
                path.strip_prefix(base)
                    .expect("below base")
                    .display()
                    .to_string(),
            );
            if path.is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// What rsync 3.5.2 does with this list: exit 0, the implied directory and the
/// two listed files, without the unlisted `dir/two.txt`.
fn expected() -> Vec<String> {
    vec![
        "dir".to_owned(),
        "dir/one.txt".to_owned(),
        "dir/three.txt".to_owned(),
    ]
}

/// Remote shell: the list read from standard input reaches the sender.
#[test]
fn a_pull_over_a_remote_shell_transfers_the_files_listed_on_stdin() {
    let fx = Fixture::new();
    let oc = oc_rsync_bin();
    let (source, extra) = fx.rsh_args(&oc);
    let (code, tree) = fx.pull(&oc, &source, &extra);
    assert_eq!((code, tree.clone()), (Some(0), expected()), "oc");
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let (source, extra) = fx.rsh_args(upstream.binary());
        let reference = fx.pull(upstream.binary(), &source, &extra);
        assert_eq!(reference, (code, tree), "oc differs from rsync 3.5.2");
    }
}

/// Daemon: the same list pulled from an oc daemon module.
#[cfg(feature = "daemon")]
#[test]
fn a_pull_from_a_daemon_transfers_the_files_listed_on_stdin() {
    let fx = Fixture::new();
    let config = fx.root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "use chroot = false\n\n[data]\npath = {}\nread only = true\n",
            fx.root.join("src").display()
        ),
    )
    .expect("write rsyncd.conf");
    let daemon = OcDaemon::builder(&config).spawn().expect("spawn daemon");
    let source = format!("rsync://127.0.0.1:{}/data/", daemon.port());
    let (code, tree) = fx.pull(&oc_rsync_bin(), &source, &[]);
    assert_eq!((code, tree.clone()), (Some(0), expected()), "oc client");
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let reference = fx.pull(upstream.binary(), &source, &[]);
        assert_eq!(reference, (code, tree), "a 3.5.2 client differs from oc");
    }
}
