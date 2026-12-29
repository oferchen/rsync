//! A socket from the file list is created beneath the destination, never
//! behind a destination symlink that leaves it.
//!
//! rsync 3.5.2 opens the parent confined and calls `mknodat(2)` there for every
//! kind of node (`syscall.c:1525-1572` `do_mknod_at()`). With `-K` and
//! `dst/sub -> ../out` it prints `mknod "dst/sub/e" failed: Too many levels of
//! symbolic links (40)`, exits 23 and leaves `out` alone. A create by path
//! follows the link, and its `unlink(2)` and `bind(2)` retry then replaces
//! whatever has that name in `out`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `mknodat(2)` makes no socket on Apple systems, so a nested one is skipped
/// there with a notice and exit 0, as rsync 3.5.2 does.
const NESTED_SOCKET_IS_SKIPPED: bool = cfg!(target_vendor = "apple");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Push,
    Pull,
    /// A push to a daemon with `use chroot = no` over the remote shell.
    Daemon,
    Local,
}

/// The ways through the push and pull receiver.
const REMOTE: [Way; 3] = [Way::Push, Way::Pull, Way::Daemon];

/// What has the name of the socket before the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Old {
    Nothing,
    File,
    Symlink,
    Fifo,
    Socket,
    Directory,
}

const OLD: [Old; 6] = [
    Old::Nothing,
    Old::File,
    Old::Symlink,
    Old::Fifo,
    Old::Socket,
    Old::Directory,
];

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

fn bind_socket(path: &Path) {
    drop(UnixListener::bind(path).expect("bind socket"));
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize");
        for dir in ["src/sub", "dst", "out"] {
            fs::create_dir_all(root.join(dir)).expect("directory");
        }
        let shim = root.join("rsh.sh");
        fs::write(&shim, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").expect("rsh");
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::write(
            root.join("d.conf"),
            format!(
                "use chroot = no\n[mod]\npath = {}\nread only = no\n",
                root.display()
            ),
        )
        .expect("daemon config");
        Self { _temp: temp, root }
    }

    fn place(&self, old: Old, name: &str) {
        let path = self.root.join(name);
        match old {
            Old::Nothing => {}
            Old::File => fs::write(path, "old data").expect("file"),
            Old::Symlink => symlink("target", path).expect("symlink"),
            Old::Fifo => {
                let status = Command::new("mkfifo").arg(path).status();
                assert!(status.expect("run mkfifo").success(), "mkfifo");
            }
            Old::Socket => bind_socket(&path),
            Old::Directory => fs::create_dir(path).expect("directory"),
        }
    }

    fn run(&self, way: Way, options: &[&str]) -> (Option<i32>, String) {
        let binary = test_support::oc_rsync_bin();
        let binary = binary.to_str().expect("UTF-8 path");
        let root = self.root.display();
        let (source, destination) = match way {
            Way::Push => ("src/".to_owned(), format!("h:{root}/dst/")),
            Way::Pull => (format!("h:{root}/src/"), "dst/".to_owned()),
            Way::Daemon => ("src/".to_owned(), "h::mod/dst/".to_owned()),
            Way::Local => ("src/".to_owned(), "dst/".to_owned()),
        };
        let rsync_path = match way {
            Way::Daemon => format!("{binary} --config={root}/d.conf"),
            _ => binary.to_owned(),
        };
        let mut runner = test_support::OcRsyncCliRunner::new()
            .binary(PathBuf::from(binary))
            .cwd(&self.root);
        if way != Way::Local {
            runner = runner
                .arg("--rsh")
                .arg(self.root.join("rsh.sh"))
                .arg(format!("--rsync-path={rsync_path}"));
        }
        let out = runner
            .args(options)
            .arg(source)
            .arg(destination)
            .run()
            .expect("transfer did not finish");
        (
            out.status,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// Everything about the entry at `path` that a replacement, a truncation or an
/// attribute change would alter.
fn snapshot(path: &Path) -> Option<(u64, u32, u64, i64, i64)> {
    let stat = fs::symlink_metadata(path).ok()?;
    Some((
        stat.ino(),
        stat.mode(),
        stat.size(),
        stat.ctime(),
        stat.ctime_nsec(),
    ))
}

/// Runs every old entry with the entry behind a leaving link.
/// `skipped` tells whether the socket is skipped before the link matters.
fn assert_nothing_changes_outside(way: Way, options: &[&str], skipped: bool) {
    for old in OLD {
        let fixture = Fixture::new();
        bind_socket(&fixture.root.join("src/sub/e"));
        symlink("../out", fixture.root.join("dst/sub")).expect("leaving link");
        fixture.place(old, "out/e");
        let outside = fixture.root.join("out/e");
        let before = snapshot(&outside);

        let (status, stderr) = fixture.run(way, options);
        let cell = format!("{way:?} {old:?} {options:?}\n{stderr}");
        assert_eq!(snapshot(&outside), before, "{cell}");
        if skipped {
            assert!(
                stderr.contains("skipping socket (creation unsupported here): \""),
                "{cell}"
            );
        } else {
            let reports = stderr
                .lines()
                .filter(|line| {
                    line.starts_with("rsync: [generator] mknod \"")
                        && line.contains("sub/e\"")
                        && line.contains(" failed: ")
                })
                .count();
            assert_eq!(reports, 1, "{cell}");
            assert_eq!(status, Some(23), "{cell}");
        }
    }
}

#[test]
fn a_leaving_link_does_not_lead_a_socket_outside() {
    for way in REMOTE {
        for options in ["-rDK", "-aK"] {
            assert_nothing_changes_outside(way, &[options], NESTED_SOCKET_IS_SKIPPED);
        }
    }
}

/// The placeholder is a regular file: a create by path emptied the outside
/// file, and waited without end for a reader of an outside FIFO. A daemon
/// takes `fake super` from its module only, so it has no such case here.
#[test]
fn a_leaving_link_does_not_lead_a_placeholder_outside() {
    for (way, option) in [(Way::Push, "-M--fake-super"), (Way::Pull, "--fake-super")] {
        assert_nothing_changes_outside(way, &["-rDK", option], false);
    }
}

/// Inside the destination every old entry still makes way for the socket.
#[test]
fn a_socket_replaces_any_entry_inside_the_destination() {
    for way in REMOTE.into_iter().chain([Way::Local]) {
        for old in OLD {
            for name in ["e", "sub/e"] {
                if name.contains('/') && NESTED_SOCKET_IS_SKIPPED {
                    continue;
                }
                let fixture = Fixture::new();
                bind_socket(&fixture.root.join("src").join(name));
                fs::create_dir_all(fixture.root.join("dst/sub")).expect("directory");
                let place = format!("dst/{name}");
                fixture.place(old, &place);

                let (status, stderr) = fixture.run(way, &["-rD"]);
                let cell = format!("{way:?} {old:?} {name}\n{stderr}");
                assert_eq!(status, Some(0), "{cell}");
                let stat = fs::symlink_metadata(fixture.root.join(&place)).expect("entry");
                assert!(stat.file_type().is_socket(), "{cell}");
            }
        }
    }
}
