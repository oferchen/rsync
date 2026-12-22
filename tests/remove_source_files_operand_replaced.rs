//! `--remove-source-files` when the source directory is replaced during the
//! run.
//!
//! upstream: 3.5.2 enters an operand's directory with `change_dir()`
//! (flist.c:2929-2937, sender.c:421) and removes relative to it
//! (sender.c:404-470), so the files it removes are the files it listed. A
//! sender that rebuilds the path instead removes files of the replacement
//! that were never copied.
//!
//! No timing is involved: a relay between client and server changes the source
//! once 1 MiB of the 8 MiB file `a` has passed, and forwards nothing while it
//! does. The sender handles `b` only after all of `a`. Every cell was measured
//! with rsync 3.5.2 on both ends.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;
use test_support::oc_rsync_bin;

/// Relays the server's stdio. argv: the direction whose bytes are counted
/// (`up` is client to server), the shell command that changes the source, then
/// the server command. The client may leave the relay's stdio non-blocking.
const RELAY: &str = r"import os, subprocess, sys, threading
counted, change = sys.argv[1], sys.argv[2]
os.set_blocking(0, True)
os.set_blocking(1, True)
p = subprocess.Popen(sys.argv[3:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
def pump(src, dst, name):
    seen, done = 0, False
    try:
        while True:
            b = os.read(src, 65536)
            if not b:
                break
            seen += len(b)
            if name == counted and not done and seen >= 1 << 20:
                subprocess.run(['sh', '-e', '-c', change], check=True, stdin=subprocess.DEVNULL, stdout=2)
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    /// The directory is renamed away and a symlink to `other` takes its name.
    Replaced,
    /// The operand is a symlink to `listed`, re-pointed to `other`.
    Repointed,
    /// The directory `sub` below the operand is replaced by a symlink.
    Below,
}

impl Shape {
    /// The change, run in the directory holding the operand `op`.
    const fn change(self) -> &'static str {
        match self {
            Self::Replaced => "mv op listed; ln -s other op",
            Self::Repointed => "ln -s other new; mv -T new op",
            Self::Below => "mv op/sub op/sub.moved; ln -s ../other/sub op/sub",
        }
    }
}

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    /// `op` and `other` hold `b` and `sub/f` with the same sizes and times, so
    /// the re-check before a removal (sender.c:451-459) cannot tell them apart.
    fn new(shape: Shape, first_operand: bool) -> Self {
        let python = Command::new("python3")
            .arg("--version")
            .output()
            .expect("python3 must be installed: the relay runs under it");
        assert!(python.status.success(), "python3 --version failed");

        let temp = TempDir::new().expect("tempdir");
        let root = temp.path();
        let source = if shape == Shape::Repointed {
            symlink("listed", root.join("op")).expect("link the operand");
            root.join("listed")
        } else {
            root.join("op")
        };
        write_pair(&source, b"listed");
        write_pair(&root.join("other"), b"unsent");
        let large = if first_operand {
            root.join("first")
        } else {
            source
        };
        fs::create_dir_all(&large).expect("create the first directory");
        fs::write(large.join("a"), vec![0u8; 8 << 20]).expect("write a");
        fs::create_dir(root.join("dst")).expect("create dst");
        fs::write(root.join("relay.py"), RELAY).expect("write relay");
        Self { temp }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Runs `-a --remove-source-files` over the relay and returns the exit
    /// code and stderr.
    fn run(&self, shape: Shape, push: bool, extra: &[&str], operands: &[&str]) -> (i32, String) {
        let root = self.root();
        let rsh = root.join("rsh.sh");
        let direction = if push { "up" } else { "down" };
        fs::write(
            &rsh,
            format!(
                "#!/bin/sh\nshift\nexec python3 -I '{0}/relay.py' {direction} 'cd \"{0}\"; {1}; : >changed' \"$@\"\n",
                root.display(),
                shape.change()
            ),
        )
        .expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");

        let binary = oc_rsync_bin();
        let (from, to) = if push {
            ("", "localhost:")
        } else {
            ("localhost:", "")
        };
        let output = Command::new(&binary)
            .args(["-a", "--timeout=60", "--remove-source-files"])
            .args(extra)
            .arg("-e")
            .arg(&rsh)
            .arg(format!("--rsync-path={}", binary.display()))
            .args(
                operands
                    .iter()
                    .map(|name| format!("{from}{}/{name}/", root.display())),
            )
            .arg(format!("{to}{}/dst/", root.display()))
            .output()
            .expect("run oc-rsync");
        assert!(root.join("changed").exists(), "the source never changed");
        (
            output.status.code().expect("an exit code"),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn assert_other_untouched(&self, cell: &str) {
        for name in ["b", "sub/f"] {
            assert_eq!(
                fs::read(self.root().join("other").join(name))
                    .ok()
                    .as_deref(),
                Some(&b"unsent"[..]),
                "{cell}: other/{name} was never copied and must not be removed"
            );
        }
    }
}

fn write_pair(dir: &Path, data: &[u8]) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    fs::create_dir_all(dir.join("sub")).expect("create sub");
    for name in ["b", "sub/f"] {
        let path: PathBuf = dir.join(name);
        fs::write(&path, data).expect("write a small file");
        File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(time))
            .expect("set the time");
    }
}

/// The files listed and copied are removed, wherever their directory went; the
/// replacement keeps its own. Protocols 28 and 29 number and end the transfer
/// differently, so they are run as well.
fn operand_change_removes_the_copied_files(shape: Shape) {
    for push in [true, false] {
        for extra in [&[][..], &["--protocol=29"], &["--protocol=28"]] {
            let cell = format!("{shape:?} push={push} {extra:?}");
            let fixture = Fixture::new(shape, false);
            let (code, stderr) = fixture.run(shape, push, extra, &["op"]);
            fixture.assert_other_untouched(&cell);
            assert_eq!((code, stderr.as_str()), (0, ""), "{cell}");
            for name in ["b", "sub/f"] {
                assert_eq!(
                    fs::read(fixture.root().join("dst").join(name)).expect("the copy"),
                    b"listed",
                    "{cell}: {name}"
                );
                assert!(
                    !fixture.root().join("listed").join(name).exists(),
                    "{cell}: listed/{name} was copied and must be removed"
                );
            }
        }
    }
}

#[test]
fn an_operand_replaced_by_a_symlink_loses_only_the_copied_files() {
    operand_change_removes_the_copied_files(Shape::Replaced);
}

#[test]
fn a_repointed_operand_symlink_loses_only_the_copied_files() {
    operand_change_removes_the_copied_files(Shape::Repointed);
}

/// A directory below the operand is resolved again for each file, beneath the
/// operand, and one that leaves it is refused (sender.c:83-204).
#[test]
fn a_directory_replaced_below_the_operand_removes_nothing_through_the_link() {
    for push in [true, false] {
        let cell = format!("below push={push}");
        let fixture = Fixture::new(Shape::Below, false);
        let (code, stderr) = fixture.run(Shape::Below, push, &[], &["op"]);
        fixture.assert_other_untouched(&cell);
        assert_eq!(code, 23, "{cell}: {stderr}");
        assert!(
            fixture.root().join("op/sub.moved/f").exists(),
            "{cell}: a file that was not copied is kept"
        );
    }
}

/// The second of two operands is replaced while the first is still being sent.
///
/// `a` must stay large: the relay changes the source while `a` passes, so the
/// sender declines `b` in the middle of `a`'s reply.
#[test]
fn a_replaced_second_operand_keeps_both_directories() {
    for push in [true, false] {
        let cell = format!("two operands push={push}");
        let fixture = Fixture::new(Shape::Replaced, true);
        let (code, stderr) = fixture.run(Shape::Replaced, push, &[], &["first", "op"]);
        fixture.assert_other_untouched(&cell);
        assert_eq!(code, 23, "{cell}: {stderr}");
        assert!(
            fixture.root().join("listed/b").exists(),
            "{cell}: a file that was not copied is kept"
        );
    }
}
