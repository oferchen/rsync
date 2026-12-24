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
//! at a fixed point of the transfer, and forwards nothing while it does. That
//! point is once 1 MiB of the 8 MiB file `a` has passed, and the sender handles
//! `b` only after all of `a`; or it is after the file list has passed and before
//! the first request reaches the sender. Every cell was measured with rsync
//! 3.5.2 on both ends; where this binary differs on purpose the test says so.

#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use tempfile::TempDir;
use test_support::oc_rsync_bin;

/// Relays the server's stdio. argv: the sender's direction (`up` is client to
/// server), the point of the change, the shell command that changes the
/// source, then the server command. The point is `data`, after 1 MiB from the
/// sender, or `listed`, before the first bytes to the sender that follow the
/// name `marker` in its file list. The client may leave the relay's stdio
/// non-blocking.
const RELAY: &str = r"import os, subprocess, sys, threading
sender, point, change = sys.argv[1:4]
os.set_blocking(0, True)
os.set_blocking(1, True)
p = subprocess.Popen(sys.argv[4:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
listed = threading.Event()
def pump(src, dst, name):
    seen, tail, done = 0, b'', False
    try:
        while True:
            b = os.read(src, 65536)
            if not b:
                break
            seen += len(b)
            if name == sender:
                tail = tail[-8:] + b
                if b'marker' in tail:
                    listed.set()
                due = point == 'data' and seen >= 1 << 20
            else:
                due = point == 'listed' and listed.is_set()
            if due and not done:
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
    /// Another file of the same size and time takes the name `b`.
    RenamedOver,
}

impl Shape {
    /// The change, run in the directory holding the operand `op`.
    const fn change(self) -> &'static str {
        match self {
            Self::Replaced => "mv op listed; ln -s other op",
            Self::Repointed => "ln -s other new; mv -T new op",
            Self::Below => "mv op/sub op/sub.moved; ln -s ../other/sub op/sub",
            Self::RenamedOver => "mv other/b op/b",
        }
    }
}

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    /// `op` and `other` hold `b` and `sub/f` with the same sizes and times, so
    /// the re-check before a removal (sender.c:451-459) cannot tell them apart.
    fn new(shape: Shape, before_sending: bool) -> Self {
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
        if before_sending {
            fs::remove_dir_all(source.join("sub")).expect("keep one listing per operand");
            fs::write(source.join("marker"), b"marker").expect("write marker");
            fs::create_dir(root.join("first")).expect("create the first operand");
            fs::write(root.join("first/a"), b"first").expect("write a");
        } else {
            fs::write(source.join("a"), vec![0u8; 8 << 20]).expect("write a");
        }
        fs::create_dir(root.join("dst")).expect("create dst");
        fs::write(root.join("relay.py"), RELAY).expect("write relay");
        Self { temp }
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    /// Runs `-a --remove-source-files` over the relay for the contents of each
    /// of `operands` and returns the exit code and stderr.
    fn run(&self, shape: Shape, push: bool, extra: &[&str], operands: &[&str]) -> (i32, String) {
        let sources: Vec<String> = operands
            .iter()
            .map(|name| format!("{}/{name}/", self.root().display()))
            .collect();
        self.run_sources(shape, push, extra, &sources)
    }

    /// As [`Self::run`] with the sources spelled in full or relative to the
    /// fixture's root.
    fn run_sources(
        &self,
        shape: Shape,
        push: bool,
        extra: &[&str],
        sources: &[String],
    ) -> (i32, String) {
        let root = self.root();
        let rsh = root.join("rsh.sh");
        let direction = if push { "up" } else { "down" };
        let point = if root.join("op/marker").exists() {
            "listed"
        } else {
            "data"
        };
        fs::write(
            &rsh,
            format!(
                "#!/bin/sh\nshift\nexec python3 -I '{0}/relay.py' {direction} {point} 'cd \"{0}\"; {1}; : >changed' \"$@\"\n",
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
            .args(sources.iter().map(|source| format!("{from}{source}")))
            .current_dir(root)
            .arg(format!("{to}{}/dst/", root.display()))
            .output()
            .expect("run oc-rsync");
        self.finished(&output)
    }

    /// Copies `operand`, spelled relative to the root, to or from a module of
    /// an unchrooted daemon over the relay.
    fn over_daemon(
        &self,
        shape: Shape,
        push: bool,
        extra: &[&str],
        operand: &str,
    ) -> (i32, String) {
        let root = self.root();
        let binary = oc_rsync_bin();
        let config = root.join("rsyncd.conf");
        fs::write(
            &config,
            format!(
                "use chroot = no\nreverse lookup = no\nread only = no\n[root]\npath = {}\n[dst]\npath = {0}/dst\n",
                root.display()
            ),
        )
        .expect("write rsyncd.conf");
        let rsh = root.join("rsh.sh");
        let direction = if push { "up" } else { "down" };
        let (from, to) = if push {
            (format!("{}/", root.display()), "localhost::dst/".to_owned())
        } else {
            (
                "localhost::root/".to_owned(),
                format!("{}/dst/", root.display()),
            )
        };
        fs::write(
            &rsh,
            format!(
                "#!/bin/sh\nexec python3 -I '{0}/relay.py' {direction} data 'cd \"{0}\"; {1}; : >changed' '{2}' --server --daemon '--config={3}' .\n",
                root.display(),
                shape.change(),
                binary.display(),
                config.display()
            ),
        )
        .expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        let output = Command::new(&binary)
            .args(["-a", "--timeout=60", "--remove-source-files"])
            .args(extra)
            .arg("-e")
            .arg(&rsh)
            .arg(format!("{from}{operand}"))
            .arg(to)
            .output()
            .expect("run oc-rsync");
        self.finished(&output)
    }

    fn finished(&self, output: &Output) -> (i32, String) {
        assert!(
            self.root().join("changed").exists(),
            "the source never changed"
        );
        (
            output.status.code().expect("an exit code"),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn assert_only_the_copied_files_are_gone(&self, cell: &str) {
        self.assert_other_untouched(cell);
        for name in ["b", "sub/f"] {
            assert_eq!(
                fs::read(self.root().join("dst").join(name)).expect("the copy"),
                b"listed",
                "{cell}: {name}"
            );
            assert!(
                !self.root().join("listed").join(name).exists(),
                "{cell}: listed/{name} was copied and must be removed"
            );
        }
    }

    /// Every source that is gone has its content below `copy`.
    fn assert_no_file_is_lost(&self, cell: &str, copy: &str) {
        for (tree, data) in [("listed", &b"listed"[..]), ("other", b"unsent")] {
            for name in ["b", "sub/f"] {
                if !self.root().join(tree).join(name).exists() {
                    assert_eq!(
                        fs::read(self.root().join("dst").join(copy).join(name))
                            .ok()
                            .as_deref(),
                        Some(data),
                        "{cell}: {tree}/{name} was removed and is nowhere"
                    );
                }
            }
        }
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
/// differently, so a push runs them as well. A pull does not: below protocol 30
/// an oc-rsync receiver fails with this option before any file is sent.
fn operand_change_removes_the_copied_files(shape: Shape) {
    for push in [true, false] {
        let extras = [&[][..], &["--protocol=29"], &["--protocol=28"]];
        for &extra in &extras[..if push { 3 } else { 1 }] {
            let cell = format!("{shape:?} push={push} {extra:?}");
            let fixture = Fixture::new(shape, false);
            let (code, stderr) = fixture.run(shape, push, extra, &["op"]);
            assert_eq!((code, stderr.as_str()), (0, ""), "{cell}");
            fixture.assert_only_the_copied_files_are_gone(&cell);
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

/// A client that pushes to a daemon is not the daemon (`am_daemon`,
/// flist.c:2978, syscall.c:149-154): it reads from the directory it listed, so
/// the file it removes there is the file it copied.
#[test]
fn a_push_to_a_daemon_copies_and_removes_in_the_same_directory() {
    for shape in [Shape::Replaced, Shape::Repointed] {
        for from_list in [false, true] {
            let cell = format!("{shape:?} daemon push, --files-from={from_list}");
            let fixture = Fixture::new(shape, false);
            let list = fixture.root().join("list");
            fs::write(&list, "a\nb\nsub/f\n").expect("write the list");
            let option = format!("--files-from={}", list.display());
            let extra = [option.as_str()];
            let (code, stderr) =
                fixture.over_daemon(shape, true, if from_list { &extra } else { &[] }, "op/");
            assert_eq!((code, stderr.as_str()), (0, ""), "{cell}");
            fixture.assert_only_the_copied_files_are_gone(&cell);
        }
    }
}

/// A guard, not a proof: a directory below the operand is resolved again for
/// each file, beneath the operand, and one that leaves it is refused
/// (sender.c:83-204). A removal by path was confined in the same way.
#[test]
fn guard_a_directory_replaced_below_the_operand_is_not_followed() {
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

/// The second of two operands is replaced while its own first file is sent.
/// `first` is empty: with an entry in it the sender would leave `op` for that
/// entry and enter `op` again by its path, as rsync 3.5.2 does.
#[test]
fn the_second_operand_replaced_while_it_is_sent_loses_only_the_copied_files() {
    for push in [true, false] {
        let cell = format!("second operand push={push}");
        let fixture = Fixture::new(Shape::Replaced, false);
        fs::create_dir(fixture.root().join("first")).expect("create the first operand");
        let (code, stderr) = fixture.run(Shape::Replaced, push, &[], &["first", "op"]);
        fixture.assert_other_untouched(&cell);
        assert_eq!((code, stderr.as_str()), (0, ""), "{cell}");
        for name in ["b", "sub/f"] {
            assert!(
                !fixture.root().join("listed").join(name).exists(),
                "{cell}: listed/{name} was copied and must be removed"
            );
        }
    }
}

/// A guard, not a proof: the second of two operands is replaced after it was
/// listed and before its first file is sent, and the pinned source root refuses
/// the replacement, with or without a held operand directory. Entering `op` for
/// the removal must not weaken that.
#[test]
fn guard_a_second_operand_replaced_before_it_is_sent_is_refused() {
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
        assert_eq!(
            fs::read(fixture.root().join("dst/a")).expect("the first operand's file"),
            b"first",
            "{cell}"
        );
        assert!(!fixture.root().join("first/a").exists(), "{cell}: copied");
    }
}

/// Asserts that a replaced source lost nothing and that the run says so.
///
/// 3.5.2 enters these sources again by name for the removal (sender.c:421), or
/// resolves them below the module, and compares only size and time
/// (sender.c:451-460): it removes `other/b` and `other/sub/f`, which it never
/// copied, and exits 0. This is a deliberate difference.
fn assert_replacement_kept(fixture: &Fixture, cell: &str, copy: &str, code: i32, stderr: &str) {
    fixture.assert_no_file_is_lost(cell, copy);
    fixture.assert_other_untouched(cell);
    assert_kept_and_reported(cell, code, stderr);
}

fn assert_kept_and_reported(cell: &str, code: i32, stderr: &str) {
    assert_eq!(code, 23, "{cell}: {stderr}");
    assert!(
        stderr.contains("ERROR: Skipping sender remove for changed file: "),
        "{cell}: {stderr}"
    );
}

#[test]
fn a_source_without_a_trailing_slash_keeps_the_files_of_its_replacement() {
    for push in [true, false] {
        let cell = format!("op, push={push}");
        let fixture = Fixture::new(Shape::Replaced, false);
        let (code, stderr) = fixture.run_sources(
            Shape::Replaced,
            push,
            &[],
            &[format!("{}/op", fixture.root().display())],
        );
        assert_replacement_kept(&fixture, &cell, "op", code, &stderr);
    }
}

#[test]
fn a_push_to_a_daemon_without_a_trailing_slash_keeps_the_files_of_the_replacement() {
    let fixture = Fixture::new(Shape::Replaced, false);
    let (code, stderr) = fixture.over_daemon(Shape::Replaced, true, &[], "op");
    assert_replacement_kept(&fixture, "op, daemon push", "op", code, &stderr);
}

#[test]
fn a_relative_source_keeps_the_files_of_its_replacement() {
    let fixture = Fixture::new(Shape::Replaced, false);
    let (code, stderr) = fixture.run_sources(Shape::Replaced, true, &["-R"], &["./op/".to_owned()]);
    assert_replacement_kept(&fixture, "-R ./op/", "op", code, &stderr);
}

/// The daemon opens every file by its path below the module. It still holds `op`
/// when it opens `b`, but it opens `sub` afresh, so it copies `sub/f` from the
/// replacement and removes that same file. `other/b` was not copied and stays.
#[test]
fn an_unchrooted_daemon_removes_only_the_files_it_copied() {
    for (operand, copy) in [("op/", ""), ("op", "op")] {
        let cell = format!("{operand}, daemon pull");
        let fixture = Fixture::new(Shape::Replaced, false);
        let (code, stderr) = fixture.over_daemon(Shape::Replaced, false, &[], operand);
        fixture.assert_no_file_is_lost(&cell, copy);
        assert!(
            fixture.root().join("other/b").exists(),
            "{cell}: other/b was never copied and must not be removed"
        );
        assert_kept_and_reported(&cell, code, &stderr);
    }
}

/// `first` holds only an empty directory, so the sender leaves `op` for that
/// entry and enters `op` again by its name.
#[test]
fn a_second_source_entered_again_keeps_the_files_of_its_replacement() {
    for push in [true, false] {
        let cell = format!("first/ op/, push={push}");
        let fixture = Fixture::new(Shape::Replaced, false);
        fs::create_dir_all(fixture.root().join("first/empty")).expect("create first/empty");
        let (code, stderr) = fixture.run(Shape::Replaced, push, &[], &["first", "op"]);
        assert_replacement_kept(&fixture, &cell, "", code, &stderr);
    }
}

/// A file that took a name before the name was opened is the file copied, so
/// it is the file removed, as in 3.5.2: the record follows the open and not
/// only the listing. `old` is what the destination holds as `b`: it decides
/// which of the sender's three opens serves the file. With `read_ahead` a small
/// file follows `b`, and the sender reads both in one batch where it has
/// io_uring.
fn renamed_over_file_is_copied_and_removed(old: Option<&[u8]>, read_ahead: bool, extra: &[&str]) {
    for push in [true, false] {
        let cell = format!("renamed over, push={push} {extra:?}");
        let fixture = Fixture::new(Shape::RenamedOver, false);
        if read_ahead {
            fs::write(fixture.root().join("op/c"), b"beside").expect("write c");
        }
        if let Some(old) = old {
            fs::write(fixture.root().join("dst/b"), old).expect("write the old copy");
        }
        let (code, stderr) = fixture.run(Shape::RenamedOver, push, extra, &["op"]);
        assert_eq!((code, stderr.as_str()), (0, ""), "{cell}");
        assert_eq!(
            fs::read(fixture.root().join("dst/b")).expect("the copy"),
            b"unsent",
            "{cell}"
        );
        for name in ["b", "sub/f"] {
            assert!(
                !fixture.root().join("op").join(name).exists(),
                "{cell}: op/{name} was copied and must be removed"
            );
        }
    }
}

#[test]
fn a_file_renamed_over_before_it_is_sent_whole_is_copied_and_removed() {
    renamed_over_file_is_copied_and_removed(None, false, &[]);
}

#[test]
fn a_file_renamed_over_before_it_is_read_ahead_is_copied_and_removed() {
    renamed_over_file_is_copied_and_removed(None, true, &[]);
}

#[test]
fn a_file_renamed_over_before_it_is_sent_as_a_delta_is_copied_and_removed() {
    renamed_over_file_is_copied_and_removed(Some(b"stale!"), false, &["--no-whole-file"]);
}

#[test]
fn a_file_renamed_over_before_its_tail_is_appended_is_copied_and_removed() {
    renamed_over_file_is_copied_and_removed(Some(b"uns"), false, &["--append"]);
}
