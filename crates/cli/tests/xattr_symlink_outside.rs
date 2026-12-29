//! With `--xattrs`, a push or pull of a symlink leaves the file it points at
//! alone.
//!
//! The receiver asks the sender for the xattr values it does not have. When
//! they arrive, it sets all attributes of the entry again. For a symlink that
//! step followed the link: the file outside the destination got the time of
//! the link, and `--perms` ended in exit code 23.
//!
//! upstream: receiver.c:recv_files(), rsync.c:set_file_attrs()
//!
//! Linux refuses `user.*` xattrs on a symlink, so an ordinary user gets there
//! with a `--fake-super` source, where a symlink is a regular file. Root can
//! put a `trusted.*` xattr on the symlink itself.
//!
//! Every cell asserts the rsync result. When the 3.5.2 oracle resolves
//! (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), each cell also runs 3.5.2 at both ends and
//! with one end each, and all results must be equal.
#![cfg(all(target_os = "linux", feature = "xattr"))]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::Command;

use filetime::FileTime;
use tempfile::TempDir;
use test_support::file_times::{set_file_mtime, set_symlink_file_times};
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// The time of the source symlink.
const LINK_TIME: i64 = 1_000_000_000;
/// The time of the file outside the destination.
const OUTSIDE_TIME: i64 = 900_000_000;

#[derive(Clone, Copy, Debug)]
enum Route {
    Push,
    Pull,
}

/// A client and the program at the other end.
struct Pair {
    client: PathBuf,
    server: PathBuf,
}

/// `src/l`, a symlink to `outside/file`, and an empty `out`.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let base = dir.path();
        for sub in ["src", "outside", "out"] {
            fs::create_dir(base.join(sub)).expect("mkdir");
        }
        let outside = base.join("outside/file");
        fs::write(&outside, b"data\n").expect("write outside");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o640)).expect("chmod outside");
        set_file_mtime(&outside, FileTime::from_unix_time(OUTSIDE_TIME, 0)).expect("outside time");
        let link = base.join("src/l");
        symlink(&outside, &link).expect("create symlink");
        let time = FileTime::from_unix_time(LINK_TIME, 0);
        set_symlink_file_times(&link, time, time).expect("link time");
        let shell = base.join("rsh");
        fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod shell");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn dir_arg(&self, name: &str) -> String {
        format!("{}/", self.path(name).display())
    }

    /// Copies `from/` to `out/` with the words of `program` in front, and
    /// checks the exit code, the messages, the symlink and the file outside.
    fn check(&self, program: &[&OsStr], pair: &Pair, run: &Run) {
        let mut command = Command::new(program[0]);
        command.args(&program[1..]).args(run.options);
        command.arg("-e").arg(self.path("rsh"));
        command.arg(format!("--rsync-path={}", pair.server.display()));
        let (from, out) = (self.dir_arg(run.from), self.dir_arg("out"));
        match run.route {
            Route::Push => command.args([from, format!("h:{out}")]),
            Route::Pull => command.args([format!("h:{from}"), out]),
        };
        let output = command.output().expect("run rsync");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(run.code),
            "{command:?}\n{stderr}"
        );
        assert!(!stderr.contains("failed to set"), "{command:?}\n{stderr}");

        let link = self.path("out/l");
        let target = fs::read_link(&link).expect("the symlink is copied");
        assert_eq!(target, self.path("outside/file"), "{command:?}");
        let link_time = fs::symlink_metadata(&link).expect("lstat").mtime();
        let kept = !run.options.contains(&"-J");
        assert_eq!(link_time == LINK_TIME, kept, "{command:?}: {link_time}");
        let outside = fs::metadata(self.path("outside/file")).expect("stat outside");
        assert_eq!(outside.mtime(), OUTSIDE_TIME, "{command:?}");
        assert_eq!(outside.mode() & 0o7777, 0o640, "{command:?}");
    }
}

/// One run: the source directory, the options and the exit code of rsync.
struct Run<'a> {
    route: Route,
    from: &'a str,
    options: &'a [&'a str],
    code: i32,
}

/// Runs `check` for oc-rsync at both ends, and for each pair with rsync 3.5.2.
fn for_each_pair(check: impl Fn(&Pair)) {
    let oc = oc_rsync_bin();
    let mut programs = vec![oc];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        programs.push(upstream.binary().to_path_buf());
    }
    for client in &programs {
        for server in &programs {
            check(&Pair {
                client: client.clone(),
                server: server.clone(),
            });
        }
    }
}

/// Without root: the sender reads a `--fake-super` tree. Exit code 23 is
/// right, because the kernel refuses the `user.*` xattr on the new symlink.
///
/// The tree is made with `--perms`, so it records the mode 777 that every
/// symlink has. Without, it records 777 less the umask, which Linux cannot set
/// on a symlink: rsync 3.5.2 as the receiver with `--perms` then reports `failed
/// to set permissions` on the new symlink, whatever the sender is. rsync 3.5.3
/// does not.
#[test]
fn an_ordinary_user_does_not_change_the_target_of_a_copied_symlink() {
    for_each_pair(|pair| {
        for route in [Route::Push, Route::Pull] {
            let sender = match route {
                Route::Push => "--fake-super",
                Route::Pull => "-M--fake-super",
            };
            for options in [
                &["-rltX", sender][..],
                &["-rltpX", sender],
                &["-rltX", "-J", sender],
            ] {
                let fixture = Fixture::new();
                let made = Command::new(&pair.client)
                    .args(["-rlpt", "--fake-super"])
                    .args([fixture.dir_arg("src"), fixture.dir_arg("tree")])
                    .status()
                    .expect("make the --fake-super tree");
                assert!(made.success(), "{made}");
                xattr::set(fixture.path("tree/l"), "user.note", b"1")
                    .expect("this cell needs user xattrs in the temp dir");
                let run = Run {
                    route,
                    from: "tree",
                    options,
                    code: 23,
                };
                fixture.check(&[pair.client.as_os_str()], pair, &run);
            }
        }
    });
}

/// A root receiver can change the target whoever owns it. The cells need
/// passwordless `sudo -n` and `python3`, and fail rather than skip without.
#[test]
fn root_does_not_change_the_target_of_a_copied_symlink() {
    for_each_pair(|pair| {
        for route in [Route::Push, Route::Pull] {
            for options in [&["-rltX"][..], &["-rltpX"], &["-rltX", "-J"]] {
                let fixture = Fixture::new();
                let set = "import os, sys\n\
                           os.setxattr(sys.argv[1], 'trusted.note', b'1', follow_symlinks=False)";
                let status = Command::new("sudo")
                    .args(["-n", "python3", "-c", set])
                    .arg(fixture.path("src/l"))
                    .status()
                    .expect("run sudo");
                assert!(
                    status.success(),
                    "this cell needs `sudo -n python3` and trusted xattrs: {status}"
                );
                let run = Run {
                    route,
                    from: "src",
                    options,
                    code: 0,
                };
                let program = [
                    OsStr::new("sudo"),
                    OsStr::new("-n"),
                    pair.client.as_os_str(),
                ];
                fixture.check(&program, pair, &run);
            }
        }
    });
}
