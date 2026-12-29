//! A symlink in the destination path the operator typed is followed for every
//! entry, not only for regular files and directories.
//!
//! Upstream enters the destination once with a plain `change_dir()`
//! (main.c:805-833) and names every entry relative to it, so `/data/backup`
//! with `/data -> /disk1` is an ordinary destination. The receiver built the
//! options for symlinks, FIFOs and backup directories without the destination
//! root. The applier then confined the whole path and refused the operator's
//! own symlink: exit 23 with the times unset, or a private directory's backup
//! left open to others with exit 0.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use test_support::inetd_server::{InetdCommand, InetdServer, reserve_port};

/// 2020-01-01 or a day around it in any time zone: far from the run's own time.
const STAMP: &str = "202001010000";

fn oc_rsync_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn write_rsh_shim(dir: &Path) -> PathBuf {
    let script = dir.join("fake_rsh.sh");
    fs::write(&script, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    script
}

fn mkfifo(path: &Path, mode: u32) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod fifo");
}

fn backdate(path: &Path) {
    let status = Command::new("touch")
        .args(["-h", "-t", STAMP])
        .arg(path)
        .status()
        .expect("run touch");
    assert!(status.success(), "touch failed: {status}");
}

/// How the entries reach the receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    Local,
    Pull,
    Push,
    DaemonPush,
    Replay,
}

const TRANSPORTS: [Transport; 4] = [
    Transport::Pull,
    Transport::Push,
    Transport::DaemonPush,
    Transport::Replay,
];

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// `disk/backup` is the real destination, `link -> <root>/disk` puts a
    /// symlink above it and `last -> <root>/disk/backup` is one itself.
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize tempdir");
        fs::create_dir(root.join("src")).expect("create src");
        fs::create_dir_all(root.join("disk/backup")).expect("create destination");
        symlink(root.join("disk"), root.join("link")).expect("link the parent");
        symlink(root.join("disk/backup"), root.join("last")).expect("link the destination");
        Self { _temp: temp, root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn real(&self, name: &str) -> PathBuf {
        self.root.join("disk/backup").join(name)
    }

    /// Runs `src/` into `dest` and asserts exit 0.
    fn transfer(&self, transport: Transport, dest: &str, flags: &[&str]) {
        let binary = oc_rsync_binary();
        let from = format!("{}/", self.path("src").display());
        let to = format!("{}/", self.path(dest).display());
        let base = || {
            test_support::OcRsyncCliRunner::new()
                .binary(&binary)
                .cwd(&self.root)
                .args(flags)
        };
        let shim = write_rsh_shim(&self.root);
        let remote = || {
            base()
                .arg("--rsh")
                .arg(&shim)
                .arg("--rsync-path")
                .arg(&binary)
        };
        let mut daemon = None;
        let runner = match transport {
            Transport::Local => base().arg(&from).arg(&to),
            Transport::Pull => remote().arg(format!("h:{from}")).arg(&to),
            Transport::Push => remote().arg(&from).arg(format!("h:{to}")),
            Transport::DaemonPush => {
                let port = reserve_port().expect("reserve a loopback port");
                daemon = Some(self.serve(port, &self.path(dest)));
                base()
                    .arg(&from)
                    .arg(format!("rsync://127.0.0.1:{port}/m/"))
            }
            Transport::Replay => {
                let batch = self.path("batch");
                let out = base()
                    .arg(format!("--only-write-batch={}", batch.display()))
                    .arg(&from)
                    .arg(self.path("unused"))
                    .run()
                    .expect("record the batch");
                assert_eq!(out.status, Some(0), "recording the batch failed");
                base()
                    .arg(format!("--read-batch={}", batch.display()))
                    .arg(&to)
            }
        };
        let out = runner.run().expect("transfer did not finish");
        drop(daemon);
        assert_eq!(
            out.status,
            Some(0),
            "{transport:?} into {dest} {flags:?}: rsync 3.5.2 exits 0\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn serve(&self, port: u16, module: &Path) -> InetdServer {
        let conf = self.path("rsyncd.conf");
        // A root daemon would drop to `nobody`, who cannot enter the tempdir.
        let identity = if platform::privilege::effective_uid() == 0 {
            "uid = 0\ngid = 0\n"
        } else {
            ""
        };
        fs::write(
            &conf,
            format!(
                "port = {port}\nuse chroot = no\nreverse lookup = no\nlog file = {}\n{identity}\
                 [m]\npath = {}\nread only = no\n",
                self.path("daemon.log").display(),
                module.display(),
            ),
        )
        .expect("write config");
        let command = InetdCommand::discarding_stderr(oc_rsync_binary())
            .expect("open /dev/null")
            .arg(format!("--config={}", conf.display()));
        InetdServer::start_reserved(port, command).expect("start daemon")
    }
}

/// Every entry the generator creates itself keeps the source's time, at the
/// root and below it, whichever way the path reaches the destination.
fn assert_entries_are_stamped(dest: &str) {
    for transport in TRANSPORTS {
        let fx = Fixture::new();
        let src = fx.path("src");
        fs::create_dir(src.join("sub")).expect("create src/sub");
        symlink("f", src.join("l")).expect("create src/l");
        symlink("x", src.join("sub/l2")).expect("create src/sub/l2");
        mkfifo(&src.join("p"), 0o640);
        mkfifo(&src.join("sub/p2"), 0o600);
        let mut names = vec!["l", "p", "sub/l2", "sub/p2"];
        // Only Linux is known to give a symlink a second name on every
        // file system the tests run on.
        if cfg!(target_os = "linux") {
            fs::hard_link(src.join("l"), src.join("zl")).expect("hard-link the symlink");
            names.push("zl");
        }
        for name in &names {
            backdate(&src.join(name));
        }

        fx.transfer(transport, dest, &["-aH"]);

        for name in names {
            let want = fs::symlink_metadata(src.join(name)).expect("stat source");
            let got = fs::symlink_metadata(fx.real(name)).expect("stat destination");
            assert_eq!(
                got.file_type(),
                want.file_type(),
                "{transport:?} into {dest}: type of {name}"
            );
            assert_eq!(
                got.mtime(),
                want.mtime(),
                "{transport:?} into {dest}: {name} must carry the source's time"
            );
            if got.file_type().is_fifo() {
                assert_eq!(
                    got.mode() & 0o7777,
                    want.mode() & 0o7777,
                    "{transport:?} into {dest}: mode of {name}"
                );
            }
        }
        // A batch recorded by a local copy holds no hard-link groups, so only
        // the live transfers can prove that the pair is still one inode.
        if cfg!(target_os = "linux") && transport != Transport::Replay {
            assert_eq!(
                fs::symlink_metadata(fx.real("l")).expect("stat l").ino(),
                fs::symlink_metadata(fx.real("zl")).expect("stat zl").ino(),
                "{transport:?} into {dest}: the hard-linked symlink was split"
            );
        }
    }
}

#[test]
fn entries_are_stamped_below_a_symlinked_parent() {
    assert_entries_are_stamped("link/backup");
}

#[test]
fn entries_are_stamped_when_the_destination_is_a_symlink() {
    assert_entries_are_stamped("last");
}

/// A deleted private directory stays private in the backup. The refused chmod
/// printed nothing and the run exited 0, so only the mode shows the fault.
/// upstream: backup.c:426-460 copy_valid_path() -> set_file_attrs().
#[test]
fn a_private_directory_stays_private_in_the_backup() {
    for transport in [Transport::Pull, Transport::Push, Transport::DaemonPush] {
        let fx = Fixture::new();
        fs::write(fx.path("src/f"), b"x\n").expect("write src/f");
        fs::create_dir(fx.real("gone")).expect("create the doomed directory");
        fs::write(fx.real("gone/secret"), b"s\n").expect("write the doomed file");
        fs::set_permissions(fx.real("gone"), fs::Permissions::from_mode(0o700))
            .expect("chmod the doomed directory");

        fx.transfer(
            transport,
            "link/backup",
            &["-a", "-b", "--delete", "--backup-dir=bk"],
        );

        assert!(
            fx.real("bk/gone/secret").is_file(),
            "{transport:?}: the doomed file was not backed up"
        );
        assert_eq!(
            fs::metadata(fx.real("bk/gone"))
                .expect("stat backup")
                .mode()
                & 0o7777,
            0o700,
            "{transport:?}: the backup of a private directory must stay private"
        );
    }
}

/// `--backup-dir=../b` lies beside the destination, so its directories are not
/// below the destination root that the receiver's options name.
/// upstream: backup.c:988-992 runs the whole backup under
/// `operator_path_resolve`, which accepts `..`.
#[test]
fn a_private_directory_stays_private_in_a_backup_dir_beside_the_destination() {
    for transport in [Transport::Pull, Transport::Push] {
        let fx = Fixture::new();
        fs::write(fx.path("src/f"), b"x\n").expect("write src/f");
        fs::create_dir(fx.real("gone")).expect("create the doomed directory");
        fs::write(fx.real("gone/secret"), b"s\n").expect("write the doomed file");
        fs::set_permissions(fx.real("gone"), fs::Permissions::from_mode(0o700))
            .expect("chmod the doomed directory");

        fx.transfer(
            transport,
            "disk/backup",
            &["-a", "-b", "--delete", "--backup-dir=../b"],
        );

        assert!(
            fx.path("disk/b/gone/secret").is_file(),
            "{transport:?}: the doomed file was not backed up"
        );
        assert_eq!(
            fs::metadata(fx.path("disk/b/gone"))
                .expect("stat backup")
                .mode()
                & 0o7777,
            0o700,
            "{transport:?}: the backup of a private directory must stay private"
        );
    }
}

/// `--backup-dir=bak` may be a symlink of the user that leads out of the
/// destination. The backup was created there, but its attributes were refused: a
/// local copy exited 23, a push and a pull gave the backup the time of the run.
/// upstream: rsync 3.5.3 generator.c `recv_generator()` - `operator_path_resolve`
/// is up around `copy_file()` and `set_file_attrs()` of an in-place backup.
#[test]
fn a_copied_backup_keeps_mode_and_time_behind_a_symlinked_backup_dir() {
    for transport in [Transport::Local, Transport::Pull, Transport::Push] {
        for flags in [&["-rt"][..], &["-a"], &["-a", "--no-p"]] {
            let fx = Fixture::new();
            fs::create_dir(fx.path("disk/out")).expect("create the backup area");
            symlink("../out", fx.real("bak")).expect("link the backup area");
            fs::write(fx.path("src/f"), b"new data\n").expect("write src/f");
            fs::write(fx.real("f"), b"old\n").expect("write the old file");
            fs::set_permissions(fx.real("f"), fs::Permissions::from_mode(0o640))
                .expect("chmod the old file");
            backdate(&fx.real("f"));
            let old = fs::metadata(fx.real("f")).expect("stat the old file");

            let options = [flags, &["--inplace", "-b", "--backup-dir=bak"]].concat();
            fx.transfer(transport, "disk/backup", &options);

            let backup = fx.path("disk/out/f");
            let found = fs::metadata(&backup).expect("stat backup");
            assert_eq!(fs::read(&backup).expect("read backup"), b"old\n");
            assert_eq!(
                (found.mode() & 0o7777, found.mtime()),
                (0o640, old.mtime()),
                "{transport:?} {flags:?}: mode and time of the backup"
            );
        }
    }
}
