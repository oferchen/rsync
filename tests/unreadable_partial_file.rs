//! A partial file that exists under `--partial-dir` but cannot be read is
//! never dropped in silence. The generator finds it with `link_stat()`, so a
//! failed open is reported and the request still names the partial file. A
//! client or `--server` receiver then takes the file with no basis and leaves
//! the partial alone; a daemon refuses the transfer. oc used to print nothing
//! and delete the partial file.
//!
//! Measured with rsync 3.5.2 on the same fixture, as an unprivileged user.
//!
//! A privileged reader opens the file whatever its mode. It is then an
//! ordinary basis, used and removed, and the cells assert that instead.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/generator.c:2213-2219`, `:2355-2368` - the lookup and the
//!   `failed to open %s, continuing` line.
//! - `rsync-3.5.2/receiver.c:1110-1123` - the daemon's refusal and the
//!   no-basis fallback; `:1307-1316` - only a used partial is removed.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use test_support::oc_daemon::OcDaemon;

const OC: &str = env!("CARGO_BIN_EXE_oc-rsync");

/// `src/f`, its unreadable first part at `m/dst/pd/f`, and whether this
/// process can read that part all the same.
struct Fixture {
    dir: tempfile::TempDir,
    data: Vec<u8>,
    privileged: bool,
}

impl Fixture {
    fn new() -> Self {
        let dir = test_support::create_tempdir();
        let data: Vec<u8> = (0..20_000u32).flat_map(u32::to_le_bytes).collect();
        for sub in ["src", "m/dst/pd"] {
            fs::create_dir_all(dir.path().join(sub)).expect("create fixture dir");
        }
        fs::write(dir.path().join("src/f"), &data).expect("write source");
        let partial = dir.path().join("m/dst/pd/f");
        fs::write(&partial, &data[..50_000]).expect("write partial");
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o000)).expect("chmod partial");
        let privileged = fs::File::open(&partial).is_ok();
        Self {
            dir,
            data,
            privileged,
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The copied file, when the run delivered it.
    fn delivered(&self) -> Option<Vec<u8>> {
        fs::read(self.root().join("m/dst/f")).ok()
    }

    /// The size of the partial file, when it is still there.
    fn partial_len(&self) -> Option<u64> {
        let meta = fs::symlink_metadata(self.root().join("m/dst/pd/f")).ok()?;
        Some(meta.len())
    }
}

fn client() -> Command {
    let mut command = Command::new(OC);
    command.args(["-a", "--no-whole-file", "--partial-dir=pd"]);
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// An SSH-shaped remote-shell shim: drop the options and the host
/// placeholder, then exec the server command locally.
fn write_rsh_shim(dir: &Path) -> PathBuf {
    let script = dir.join("fake_rsh.sh");
    fs::write(
        &script,
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do case \"$1\" in -*) shift ;; *) break ;; esac; done\n\
         shift || true\n\
         exec \"$@\"\n",
    )
    .expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    script
}

fn check_remote_shell(pull: bool) {
    let fixture = Fixture::new();
    let src = format!("{}/src/", fixture.root().display());
    let dst = format!("{}/m/dst/", fixture.root().display());
    let operands = if pull {
        [format!("localhost:{src}"), dst.clone()]
    } else {
        [src, format!("localhost:{dst}")]
    };
    let output = client()
        .arg("--rsh")
        .arg(write_rsh_shim(fixture.root()))
        .arg("--rsync-path")
        .arg(OC)
        .args(&operands)
        .output()
        .expect("run oc-rsync");
    let err = stderr(&output);

    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(fixture.delivered().as_ref(), Some(&fixture.data), "{err}");
    let line = format!("failed to open \"{dst}pd/f\", continuing: Permission denied (13)");
    assert_eq!(err.contains(&line), !fixture.privileged, "{err}");
    let kept = (!fixture.privileged).then_some(50_000);
    assert_eq!(fixture.partial_len(), kept, "{err}");
}

/// WHY: the partial is the user's data. A pull that cannot use it must say so
/// and must not delete it.
#[test]
fn pull_reports_and_keeps_an_unreadable_partial_file() {
    check_remote_shell(true);
}

/// WHY: the same rule on the server side of a push.
#[test]
fn push_reports_and_keeps_an_unreadable_partial_file() {
    check_remote_shell(false);
}

/// WHY: a daemon that may update partial files in place refuses one it cannot
/// open, rather than replacing or removing it.
#[test]
fn daemon_refuses_an_unreadable_partial_file() {
    let fixture = Fixture::new();
    let root = fixture.root();
    // A root daemon would switch to `nobody`; keep the reader's own identity.
    let identity = if fixture.privileged {
        "uid = 0\ngid = 0\n"
    } else {
        ""
    };
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "pid file = {root}/d.pid\nlog file = {root}/d.log\nuse chroot = false\n{identity}\
             [m]\npath = {root}/m\nread only = false\n",
            root = root.display(),
        ),
    )
    .expect("write daemon config");
    let daemon = OcDaemon::builder(&config)
        .spawn()
        .expect("start the daemon");
    let output = client()
        .arg(root.join("src/f"))
        .arg(format!("rsync://127.0.0.1:{}/m/dst/", daemon.port()))
        .output()
        .expect("run oc-rsync");
    drop(daemon);
    let err = stderr(&output);

    if fixture.privileged {
        assert_eq!(output.status.code(), Some(0), "{err}");
        assert_eq!(fixture.delivered().as_ref(), Some(&fixture.data), "{err}");
        assert_eq!(fixture.partial_len(), None, "{err}");
        return;
    }
    assert_eq!(output.status.code(), Some(2), "{err}");
    let line = "failed to open \"/dst/pd/f\" (in m), continuing: Permission denied (13)";
    assert!(err.contains(line), "{err}");
    assert!(
        err.contains("rsync: refusing unconfined partial basis for f"),
        "{err}"
    );
    assert_eq!(fixture.delivered(), None, "{err}");
    assert_eq!(fixture.partial_len(), Some(50_000), "{err}");
}
