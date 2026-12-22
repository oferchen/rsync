//! A file-list entry the receiver cannot name never touches the destination.
//!
//! When `--iconv` cannot convert a received name, upstream empties it
//! (flist.c:1069-1078) and every later pass skips the entry through
//! `F_IS_ACTIVE()` (generator.c:2892). oc kept the entry's type, joined its
//! empty name to the destination root, found a directory "in the way" of a
//! regular file and, under `--delete` or `--force`, removed the whole
//! destination.
//!
//! The same slots appear when two operands send one name: the duplicate is
//! cleared (flist.c:3634) but keeps its index.
//!
//! Every cell asserts the exit code and the exact tree measured with a 3.5.2
//! receiver. When the 3.5.2 oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`,
//! required under `OC_RSYNC_UPSTREAM_COMPAT=1`), a 3.5.2 sender also drives both
//! receivers and their diagnostics must match.

#![cfg(unix)]

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;
use test_support::inetd_server::{InetdCommand, InetdServer};
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// Valid UTF-8 with no ISO-8859-1 spelling.
const UNCONVERTIBLE: &str = "日本";
/// The destination before every run.
const KEPT: &[&str] = &["a", "a/old", "keep", "keepdir", "keepdir/x"];
/// The destination once `a/f` has arrived and nothing was deleted.
const KEPT_AND_COPIED: &[&str] = &["a", "a/f", "a/old", "keep", "keepdir", "keepdir/x"];

#[derive(Clone, Copy, Debug)]
enum Kind {
    File,
    EmptyFile,
    Directory,
    Symlink,
    Fifo,
}

impl Kind {
    fn create(self, path: &Path, content: &str) {
        match self {
            Self::File => fs::write(path, content),
            Self::EmptyFile => fs::write(path, ""),
            Self::Directory => fs::create_dir(path),
            Self::Symlink => symlink(content, path),
            Self::Fifo => {
                let status = Command::new("mkfifo")
                    .arg(path)
                    .status()
                    .expect("run mkfifo");
                assert!(status.success(), "mkfifo {}", path.display());
                Ok(())
            }
        }
        .expect("create source entry");
    }
}

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        for sub in ["src/a", "dst/a", "dst/keepdir"] {
            fs::create_dir_all(dir.path().join(sub)).expect("mkdir");
        }
        for (file, content) in [
            ("src/a/f", "new\n"),
            ("dst/a/old", "old\n"),
            ("dst/keep", "keep\n"),
            ("dst/keepdir/x", "keep\n"),
        ] {
            fs::write(dir.path().join(file), content).expect("write fixture");
        }
        let fixture = Self { dir };
        // The client runs `<rsh> <host> <command...>`; drop the host.
        fixture.script("lsh", "shift\nexec \"$@\"");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn script(&self, name: &str, body: &str) {
        let path = self.path(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    }

    /// `client` over the remote-shell stub, with `server` at the far end.
    fn over_rsh(&self, client: &Path, server: &Path) -> Command {
        let mut command = Command::new(client);
        command
            .current_dir(self.path("src"))
            .arg("-e")
            .arg(self.path("lsh"))
            .arg(format!("--rsync-path={}", server.display()));
        command
    }

    fn dst_operand(&self) -> String {
        format!("localhost:{}/", self.path("dst").display())
    }

    /// Every name below `dst`, relative and sorted. A destination that is gone
    /// is an empty tree.
    fn tree(&self) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.expect("dir entry").path();
                let name = path.strip_prefix(root).expect("below root");
                out.push(name.to_str().expect("UTF-8 name").to_owned());
                if path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                    walk(root, &path, out);
                }
            }
        }
        let root = self.path("dst");
        let mut out = Vec::new();
        walk(&root, &root, &mut out);
        out.sort();
        out
    }
}

/// The lines both implementations must agree on: everything but the exit
/// trailers, whose source location names the implementation.
fn diagnostics(output: &Output) -> Vec<String> {
    let text = [output.stdout.as_slice(), &output.stderr].concat();
    let mut lines: Vec<String> = String::from_utf8_lossy(&text)
        .lines()
        .filter(|line| !line.contains("rsync error: "))
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

/// Runs one cell with an oc receiver, and with both receivers behind a 3.5.2
/// peer when the oracle resolves. `run(fixture, peer, receiver)` performs the
/// transfer.
fn check(cell: &str, code: i32, tree: &[&str], run: impl Fn(&Fixture, &Path, &Path) -> Output) {
    if let Some((output, reference)) = check_outcome(cell, code, tree, run) {
        assert_eq!(
            output, reference,
            "{cell}: oc receiver differs from rsync 3.5.2"
        );
    }
}

/// [`check`] without the last step: returns the lines behind the 3.5.2 peer,
/// from the oc receiver and from the 3.5.2 receiver.
fn check_outcome(
    cell: &str,
    code: i32,
    tree: &[&str],
    run: impl Fn(&Fixture, &Path, &Path) -> Output,
) -> Option<(Vec<String>, Vec<String>)> {
    let oc = oc_rsync_bin();
    let transfer = |label: &str, peer: &Path, receiver: &Path| {
        let fixture = Fixture::new();
        let output = run(&fixture, peer, receiver);
        assert_eq!(fixture.tree(), tree, "{cell}, {label}: {output:?}");
        assert_eq!(
            output.status.code(),
            Some(code),
            "{cell}, {label}: {output:?}"
        );
        let root = canonical(&fixture, "");
        let lines = diagnostics(&output).into_iter();
        lines
            .map(|line| line.replace(root.trim_end_matches('/'), "$ROOT"))
            .collect::<Vec<_>>()
    };
    transfer("oc to oc", &oc, &oc);
    let upstream = require_upstream_rsync(UpstreamVersion::V3_5_2)?;
    let upstream = upstream.binary();
    let reference = transfer("3.5.2 to 3.5.2", upstream, upstream);
    Some((transfer("3.5.2 to oc", upstream, &oc), reference))
}

/// Pushes an unconvertible entry of `kind` beside the directory `a`.
fn push(kind: Kind, options: &[&str]) -> impl Fn(&Fixture, &Path, &Path) -> Output {
    move |fixture, sender, receiver| {
        kind.create(&fixture.path("src").join(UNCONVERTIBLE), "a/f");
        fixture
            .over_rsh(sender, receiver)
            .args(options)
            .arg("--iconv=UTF-8,ISO-8859-1")
            .args([UNCONVERTIBLE, "a"])
            .arg(fixture.dst_operand())
            .output()
            .expect("run push")
    }
}

#[test]
fn push_with_delete_keeps_the_destination() {
    // File-list handling changes at protocol 30.
    for protocol in [None, Some("--protocol=29"), Some("--protocol=30")] {
        for kind in [Kind::File, Kind::EmptyFile, Kind::Symlink] {
            let options: Vec<&str> = ["-rl", "--delete"].into_iter().chain(protocol).collect();
            let cell = format!("{kind:?} {options:?}");
            check(&cell, 23, KEPT_AND_COPIED, push(kind, &options));
        }
    }
}

#[test]
fn push_with_force_keeps_the_destination() {
    for kind in [Kind::File, Kind::EmptyFile, Kind::Symlink] {
        let cell = format!("{kind:?} -rl --force");
        check(&cell, 23, KEPT_AND_COPIED, push(kind, &["-rl", "--force"]));
    }
}

/// `--ignore-errors` lets the sweep run although the conversion failed, so the
/// extraneous `a/old` goes - and nothing outside `a` does, although the unnamed
/// directory was sent with contents.
#[test]
fn push_with_ignore_errors_sweeps_only_named_directories() {
    for kind in [Kind::File, Kind::Directory, Kind::Symlink] {
        for last in ["--no-inc-recursive", "-m"] {
            let options = ["-rl", "--delete", "--ignore-errors", last];
            let cell = format!("{kind:?} {options:?}");
            let tree = ["a", "a/f", "keep", "keepdir", "keepdir/x"];
            check(&cell, 23, &tree, push(kind, &options));
        }
    }
}

#[test]
fn dry_run_push_reports_nothing_for_the_unnamed_entry() {
    for kind in [Kind::File, Kind::Symlink] {
        let options = ["-rln", "--delete", "-i"];
        let cell = format!("{kind:?} {options:?}");
        check(&cell, 23, KEPT, push(kind, &options));
    }
}

/// A cleared entry has mode 0, which is also how `--delete-missing-args` marks
/// an operand to delete (generator.c:1786). Only the named operand `gone` goes.
#[test]
fn delete_missing_args_does_not_delete_the_unnamed_entry() {
    let tree = ["a", "a/f", "a/old", "keep", "keepdir", "keepdir/x"];
    for source in [Some(Kind::File), Some(Kind::Directory), None] {
        for files_from in [false, true] {
            let cell = format!("missing args {source:?}, files-from {files_from}");
            check(&cell, 23, &tree, |fixture, sender, receiver| {
                if let Some(kind) = source {
                    kind.create(&fixture.path("src").join(UNCONVERTIBLE), "bad");
                }
                fs::write(fixture.path("dst/gone"), "gone\n").expect("write gone");
                let operands = [UNCONVERTIBLE, "gone", "a"];
                let mut command = fixture.over_rsh(sender, receiver);
                command
                    .args(["-r", "--delete-missing-args", "--force"])
                    .args(["--no-inc-recursive", "--iconv=UTF-8,ISO-8859-1"]);
                if files_from {
                    let list = fixture.path("list");
                    fs::write(&list, operands.join("\n")).expect("write list");
                    command
                        .arg(format!("--files-from={}", list.display()))
                        .arg(".");
                } else {
                    command.args(operands);
                }
                command
                    .arg(fixture.dst_operand())
                    .output()
                    .expect("run push")
            });
        }
    }
}

/// A lone unnamed file must not be given the operand's name either.
#[test]
fn a_lone_unnamed_file_is_not_written_to_the_operand() {
    for operand in ["dst/new", "dst/keep"] {
        check(operand, 23, KEPT, |fixture, sender, receiver| {
            Kind::File.create(&fixture.path("src").join(UNCONVERTIBLE), "bad");
            let output = fixture
                .over_rsh(sender, receiver)
                .args(["-r", "--force", "--iconv=UTF-8,ISO-8859-1", UNCONVERTIBLE])
                .arg(format!("localhost:{}", fixture.path(operand).display()))
                .output()
                .expect("run push");
            let keep = fs::read_to_string(fixture.path("dst/keep")).expect("read keep");
            assert_eq!(keep, "keep\n", "{operand}: {output:?}");
            output
        });
    }
}

/// The unnamed member of a hard-link group is not created, and the other
/// members are still linked to each other.
#[test]
fn hard_links_of_an_unnamed_member_are_still_linked() {
    let oc = oc_rsync_bin();
    for options in [
        &["-aH"][..],
        &["-aH", "--no-inc-recursive"],
        &["-aH", "--protocol=29"],
    ] {
        let fixture = Fixture::new();
        let source = fixture.path("src").join(UNCONVERTIBLE);
        fs::write(&source, "linked\n").expect("write source");
        for name in ["src/a/h1", "src/a/h2"] {
            fs::hard_link(&source, fixture.path(name)).expect("link source");
        }
        let output = push_operands(&fixture, &oc, options);
        assert_eq!(output.status.code(), Some(23), "{options:?}: {output:?}");
        let inode = |name: &str| {
            let path = fixture.path(name);
            assert_eq!(
                fs::read_to_string(&path).ok().as_deref(),
                Some("linked\n"),
                "{options:?} {name}: {output:?}"
            );
            fs::metadata(path).expect("stat member").ino()
        };
        assert_eq!(inode("dst/a/h1"), inode("dst/a/h2"), "{options:?}");
        assert!(fixture.path("dst/keep").exists(), "{options:?}: {output:?}");
    }
}

/// Takes out the line rsync 3.5.2 prints when it links the unnamed member of a
/// group to `name`, which always fails. oc does not print it yet (#9238).
fn remove_failed_link(reference: &mut Vec<String>, name: &str) {
    let before = reference.len();
    let link = format!("link \"$ROOT/dst/\" => {name} failed: ");
    reference.retain(|line| !line.contains(&link));
    assert_eq!(reference.len() + 1, before, "{reference:?}");
}

/// Neither `--delete` nor `--force` was needed for the loss: the partner `t` of
/// an unnamed entry was removed or left out under `-H`, and a pull into an
/// empty destination removed the destination or put the entry in its place.
#[test]
fn the_partner_of_an_unnamed_entry_arrives_without_delete_or_force() {
    for kind in [Kind::File, Kind::Fifo, Kind::Symlink] {
        for existing in [false, true] {
            for (leg, option) in [("push", "-aH"), ("pull", "-aH"), ("pull", "-a")] {
                let cell = format!("{leg} {option} {kind:?}, t exists: {existing}");
                let lines = check_outcome(&cell, 23, &["t"], |fixture, sender, receiver| {
                    let [src, dst] = ["src", "dst"].map(|dir| {
                        let dir = fixture.path(dir);
                        fs::remove_dir_all(&dir).expect("clear fixture");
                        fs::create_dir(&dir).expect("mkdir");
                        dir
                    });
                    kind.create(&src.join("t"), "linked");
                    fs::hard_link(src.join("t"), src.join(UNCONVERTIBLE)).expect("link source");
                    if existing {
                        kind.create(&dst.join("t"), "older copy");
                    }
                    let output = if leg == "push" {
                        fixture
                            .over_rsh(sender, receiver)
                            .args([option, "--iconv=UTF-8,ISO-8859-1", "./"])
                            .arg(fixture.dst_operand())
                            .output()
                    } else {
                        trusting_pull(fixture, receiver, sender, "dst")
                            .arg(option)
                            .output()
                    }
                    .expect("run transfer");
                    let entry = |path: PathBuf| {
                        let kind = path.symlink_metadata().ok().map(|meta| meta.file_type());
                        let content = match kind {
                            Some(kind) if kind.is_file() => fs::read(&path).ok(),
                            _ => None,
                        };
                        (kind, content, fs::read_link(&path).ok())
                    };
                    assert!(
                        dst.symlink_metadata().is_ok_and(|meta| meta.is_dir()),
                        "{cell}: the destination is no longer a directory: {output:?}"
                    );
                    assert_eq!(
                        entry(dst.join("t")),
                        entry(src.join("t")),
                        "{cell}: {output:?}"
                    );
                    output
                });
                if let Some((output, mut reference)) = lines {
                    if option == "-aH" {
                        remove_failed_link(&mut reference, "t");
                    }
                    assert_eq!(output, reference, "{cell}");
                }
            }
        }
    }
}

/// One active member is left when its only partner is unnamed or lies outside
/// the transfer. Below protocol 30 oc kept it flagged as hard-linked, waited
/// for a leader that does not exist and never requested it, silently.
/// upstream: hlink.c:176-182 clears the flags of a group of one.
#[test]
fn a_hard_link_without_a_partner_is_transferred() {
    let mut tree = [KEPT_AND_COPIED, &["a/solo"]].concat();
    tree.sort_unstable();
    for protocol in [28, 29, 30, 31] {
        for (partner, code) in [(format!("src/{UNCONVERTIBLE}"), 23), ("outside".into(), 0)] {
            for older in [false, true] {
                let cell = format!("protocol {protocol}, partner {partner}, older copy {older}");
                let lines = check_outcome(&cell, code, &tree, |fixture, sender, receiver| {
                    let source = fixture.path("src/a/solo");
                    fs::write(&source, "linked\n").expect("write source");
                    fs::hard_link(&source, fixture.path(&partner)).expect("link source");
                    if older {
                        fs::write(fixture.path("dst/a/solo"), "older copy\n").expect("write old");
                    }
                    let mut command = fixture.over_rsh(sender, receiver);
                    command
                        .args(["-aH", "--iconv=UTF-8,ISO-8859-1", "a"])
                        .arg(format!("--protocol={protocol}"));
                    if code != 0 {
                        command.arg(UNCONVERTIBLE);
                    }
                    let output = command
                        .arg(fixture.dst_operand())
                        .output()
                        .expect("run push");
                    let copied = fs::read_to_string(fixture.path("dst/a/solo")).ok();
                    assert_eq!(copied.as_deref(), Some("linked\n"), "{cell}: {output:?}");
                    output
                });
                if let Some((output, mut reference)) = lines {
                    if protocol < 30 && code != 0 {
                        remove_failed_link(&mut reference, "a/solo");
                    }
                    assert_eq!(output, reference, "{cell}");
                }
            }
        }
    }
}

fn push_operands(fixture: &Fixture, oc: &Path, options: &[&str]) -> Output {
    fixture
        .over_rsh(oc, oc)
        .args(options)
        .arg("--iconv=UTF-8,ISO-8859-1")
        .args([UNCONVERTIBLE, "a"])
        .arg(fixture.dst_operand())
        .output()
        .expect("run push")
}

/// Pushes an unnamed entry and `a` to a daemon that is not chrooted to its
/// module.
fn daemon_push(kind: Kind, options: &[&str]) -> impl Fn(&Fixture, &Path, &Path) -> Output {
    move |fixture, client, daemon| {
        kind.create(&fixture.path("src").join(UNCONVERTIBLE), "a/f");
        push_to_module(fixture, client, daemon, options, &[UNCONVERTIBLE, "a"], "")
    }
}

/// Pushes `operands` to `subdir` of a module on `dst`, not chrooted to it and
/// munging symlinks, which is the default for such a module.
fn push_to_module(
    fixture: &Fixture,
    client: &Path,
    daemon: &Path,
    options: &[&str],
    operands: &[&str],
    subdir: &str,
) -> Output {
    let config = fixture.path("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "use chroot = no\nmunge symlinks = yes\ncharset = ISO-8859-1\n[m]\npath = {}\nread only = no\n",
            fixture.path("dst").display()
        ),
    )
    .expect("write rsyncd.conf");
    let command = InetdCommand::discarding_stderr(daemon)
        .expect("open /dev/null")
        .arg(format!("--config={}", config.display()));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind listener");
    let server = InetdServer::start(listener, command).expect("start daemon");
    let output = Command::new(client)
        .current_dir(fixture.path("src"))
        .args(options)
        .arg("--iconv=UTF-8")
        .args(operands)
        .arg(format!("rsync://127.0.0.1:{}/m/{subdir}", server.port()))
        .output()
        .expect("run daemon push");
    server.finish().expect("daemon sessions end");
    output
}

/// The receiver's lines about symlink targets it cannot convert. 3.5.2 decodes
/// a sub-list a second time in its generator and repeats the line from there;
/// oc decodes it once.
fn symlink_target_lines(output: &Output) -> Vec<String> {
    let text = [output.stdout.as_slice(), &output.stderr].concat();
    let mut lines: Vec<String> = String::from_utf8_lossy(&text)
        .lines()
        .filter(|line| line.contains("cannot convert symlink data for: "))
        .filter(|line| !line.starts_with("[generator]"))
        .map(|line| {
            let (line, _errno) = line.rsplit_once(" (").expect("errno text");
            line.to_owned()
        })
        .collect();
    lines.sort();
    lines
}

/// Checks a transfer of `t` and `a/u`, two symlinks whose target cannot be
/// converted, with an oc receiver, and with a 3.5.2 one when the oracle
/// resolves: the lines about them, the tree and exit code 23. `dst/t` exists and
/// must stay as it is.
fn check_symlink_targets(
    cell: &str,
    copied: &[&str],
    expected: impl Fn(&Fixture) -> [String; 2],
    run: impl Fn(&Fixture, &Path, &Path) -> Output,
) {
    let mut tree = [KEPT, &["t"], copied].concat();
    tree.sort_unstable();
    let oc = oc_rsync_bin();
    let mut pairs = vec![(oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let upstream = upstream.binary().to_path_buf();
        pairs.push((upstream.clone(), oc));
        pairs.push((upstream.clone(), upstream));
    }
    for (sender, receiver) in pairs {
        let fixture = Fixture::new();
        symlink(UNCONVERTIBLE, fixture.path("src/t")).expect("top-level symlink");
        symlink(UNCONVERTIBLE, fixture.path("src/a/u")).expect("nested symlink");
        fs::write(fixture.path("dst/t"), "precious\n").expect("write dst/t");
        let output = run(&fixture, &sender, &receiver);
        let cell = format!("{cell}, {sender:?} to {receiver:?}: {output:?}");
        let mut expected = expected(&fixture);
        expected.sort();
        assert_eq!(symlink_target_lines(&output), expected, "{cell}");
        assert_eq!(fixture.tree(), tree, "{cell}");
        assert_eq!(output.status.code(), Some(23), "{cell}");
        let kept = fs::read_to_string(fixture.path("dst/t")).expect("read dst/t");
        assert_eq!(kept, "precious\n", "{cell}");
    }
}

/// The line about `name` as `role` prints it, without the errno text.
fn symlink_target_line(role: &str, name: &str) -> String {
    format!("[{role}] cannot convert symlink data for: {name}")
}

fn canonical(fixture: &Fixture, name: &str) -> String {
    let path = fixture.path(name).canonicalize().expect("canonical path");
    path.display().to_string()
}

/// `t` is in the first list, read as `[Receiver]` in the server's starting
/// directory; `a/u` is in a sub-list, read as `[receiver]` in the destination.
/// `--stderr=client` makes the server send both lines to the client.
#[test]
fn an_unconvertible_symlink_target_is_named_like_upstream() {
    check_symlink_targets(
        "push",
        &["a/f"],
        |fixture| {
            let (src, dst) = (canonical(fixture, "src"), canonical(fixture, "dst"));
            [
                symlink_target_line("Receiver", &format!("\"{src}/t\"")),
                symlink_target_line("receiver", &format!("\"{dst}/a/u\"")),
            ]
        },
        |fixture, sender, receiver| {
            fixture
                .over_rsh(sender, receiver)
                .args(["-rl", "--stderr=client", "--iconv=UTF-8,ISO-8859-1"])
                .args(["t", "a", "localhost:../dst/"])
                .output()
                .expect("run push")
        },
    );
    let below_root = ["keepdir/a", "keepdir/a/f"];
    for (subdir, copied, name) in [
        ("", &["a/f"][..], "\"a/u\" (in m)"),
        ("keepdir/", &below_root[..], "\"/keepdir/a/u\" (in m)"),
    ] {
        check_symlink_targets(
            &format!("daemon, module path {subdir:?}"),
            copied,
            |_| {
                [
                    symlink_target_line("Receiver", "\"t\" (in m)"),
                    symlink_target_line("receiver", name),
                ]
            },
            |fixture, sender, receiver| {
                push_to_module(fixture, sender, receiver, &["-rl"], &["t", "a"], subdir)
            },
        );
    }
}

/// An unconvertible target empties the entry's name as well (flist.c:1550), so
/// what the destination holds under that name stays, whatever the option that
/// would let a symlink replace it. oc removed it, could not create a symlink
/// with an empty target and stopped the transfer. #9223
#[test]
fn an_unconvertible_symlink_target_keeps_the_existing_entry() {
    for existing in [
        None,
        Some(Kind::File),
        Some(Kind::Symlink),
        Some(Kind::Directory),
    ] {
        let names: &[&str] = match existing {
            None => &[],
            Some(Kind::Directory) => &["t", "t/x"],
            Some(_) => &["t"],
        };
        let mut tree = [KEPT_AND_COPIED, names].concat();
        tree.sort_unstable();
        let prepare = |fixture: &Fixture| {
            symlink(UNCONVERTIBLE, fixture.path("src/t")).expect("symlink");
            if let Some(kind) = existing {
                kind.create(&fixture.path("dst/t"), "precious");
                if matches!(kind, Kind::Directory) {
                    fs::write(fixture.path("dst/t/x"), "precious").expect("write dst/t/x");
                }
            }
        };
        for options in [
            &["-rl", "--force"][..],
            &["-rl", "--delete"],
            &["-aH", "-m"],
        ] {
            let cell = format!("{existing:?} {options:?}");
            check(
                &format!("push {cell}"),
                23,
                &tree,
                |fixture, sender, receiver| {
                    prepare(fixture);
                    fixture
                        .over_rsh(sender, receiver)
                        .args(options)
                        .args(["--iconv=UTF-8,ISO-8859-1", "t", "a"])
                        .arg(fixture.dst_operand())
                        .output()
                        .expect("run push")
                },
            );
            check(
                &format!("pull {cell}"),
                23,
                &tree,
                |fixture, sender, receiver| {
                    prepare(fixture);
                    let source = |name: &str| fixture.path("src").join(name).display().to_string();
                    fixture
                        .over_rsh(receiver, sender)
                        .args(options)
                        .arg("--iconv=ISO-8859-1,UTF-8")
                        .arg(format!("localhost:{}", source("t")))
                        .arg(format!("localhost:{}", source("a")))
                        .arg(fixture.path("dst"))
                        .output()
                        .expect("run pull")
                },
            );
            check(
                &format!("daemon {cell}"),
                23,
                &tree,
                |fixture, client, daemon| {
                    prepare(fixture);
                    push_to_module(fixture, client, daemon, options, &["t", "a"], "")
                },
            );
        }
    }
}

/// The conversion error stops `--delete`. `--ignore-errors` lifts that stop
/// (generator.c:339), and the sweep then finds no list entry for `t`, whose name
/// was emptied (generator.c:381), so `t` goes with the other extra entries.
///
/// The transfer still ends with exit 23: the name is emptied only after the
/// transfer-root check (flist.c:1359), so not even a daemon that turns an empty
/// name into `.` refuses the entry with exit 2.
#[test]
fn ignore_errors_sweeps_the_entry_an_unconvertible_symlink_target_unnamed() {
    let mut kept = [KEPT_AND_COPIED, &["t"]].concat();
    kept.sort_unstable();
    let prepare = |fixture: &Fixture| {
        symlink(UNCONVERTIBLE, fixture.path("src/t")).expect("symlink");
        fs::write(fixture.path("dst/t"), "precious").expect("write dst/t");
    };
    for (options, tree) in [
        (&["-rl", "--delete"][..], kept.as_slice()),
        (&["-rl", "--delete", "--ignore-errors"], &["a", "a/f"]),
    ] {
        check(
            &format!("push {options:?}"),
            23,
            tree,
            |fixture, sender, receiver| {
                prepare(fixture);
                fixture
                    .over_rsh(sender, receiver)
                    .args(options)
                    .args(["--iconv=UTF-8,ISO-8859-1", "./"])
                    .arg(fixture.dst_operand())
                    .output()
                    .expect("run push")
            },
        );
        check(
            &format!("pull {options:?}"),
            23,
            tree,
            |fixture, sender, receiver| {
                prepare(fixture);
                fixture
                    .over_rsh(receiver, sender)
                    .args(options)
                    .arg("--iconv=ISO-8859-1,UTF-8")
                    .arg(format!("localhost:{}/", fixture.path("src").display()))
                    .arg(fixture.path("dst"))
                    .output()
                    .expect("run pull")
            },
        );
        check(
            &format!("daemon {options:?}"),
            23,
            tree,
            |fixture, client, daemon| {
                prepare(fixture);
                push_to_module(fixture, client, daemon, options, &["./"], "")
            },
        );
    }
}

/// Only the member whose own target failed loses its name. The others copy its
/// data, the empty target included, and keep theirs (flist.c:1521-1523): their
/// symlinks cannot be created, what the destination has under those names stays,
/// and `--delete --ignore-errors` still finds them in the list. Which member
/// comes first follows the order the sender reads the directory in.
#[test]
fn hard_links_of_an_unconvertible_symlink_target_keep_the_existing_entries() {
    const MEMBERS: [&str; 3] = ["t", "u", "v"];
    let oc = oc_rsync_bin();
    let mut pairs = vec![(oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let upstream = upstream.binary().to_path_buf();
        pairs.push((upstream.clone(), oc));
        pairs.push((upstream.clone(), upstream));
    }
    for (sender, receiver) in &pairs {
        for (options, kept) in [
            (&["-aH", "--delete"][..], 3),
            (&["-aH", "--delete", "--ignore-errors"], 2),
        ] {
            let fixture = Fixture::new();
            symlink(UNCONVERTIBLE, fixture.path("src/t")).expect("symlink");
            for name in ["src/u", "src/v"] {
                fs::hard_link(fixture.path("src/t"), fixture.path(name)).expect("hard link");
            }
            for name in MEMBERS {
                fs::write(fixture.path("dst").join(name), name).expect("write dst member");
            }
            let output = fixture
                .over_rsh(sender, receiver)
                .args(options)
                .args(["--iconv=UTF-8,ISO-8859-1", "./"])
                .arg(fixture.dst_operand())
                .output()
                .expect("run push");
            let cell = format!("{options:?}, {sender:?} to {receiver:?}: {output:?}");
            let intact = MEMBERS.iter().filter(|name| {
                let path = fixture.path("dst").join(name);
                fs::read_to_string(path).is_ok_and(|content| content == **name)
            });
            assert_eq!(intact.count(), kept, "{cell}");
            assert_eq!(output.status.code(), Some(23), "{cell}");
            assert!(fixture.path("dst/a/f").is_file(), "{cell}");
        }
    }
}

/// Below protocol 30 symlink targets are not converted, so there is nothing to
/// fail: the symlink replaces the file as sent.
#[test]
fn symlink_targets_are_not_converted_below_protocol_30() {
    let mut tree = [KEPT_AND_COPIED, &["t", "u"]].concat();
    tree.sort_unstable();
    for protocol in [28, 29] {
        check(
            &format!("protocol {protocol}"),
            0,
            &tree,
            |fixture, sender, receiver| {
                symlink(UNCONVERTIBLE, fixture.path("src/t")).expect("symlink");
                fs::hard_link(fixture.path("src/t"), fixture.path("src/u")).expect("hard link");
                fs::write(fixture.path("dst/t"), "old").expect("write dst/t");
                let output = fixture
                    .over_rsh(sender, receiver)
                    .args(["-aH", "--iconv=UTF-8,ISO-8859-1", "t", "u", "a"])
                    .arg(format!("--protocol={protocol}"))
                    .arg(fixture.dst_operand())
                    .output()
                    .expect("run push");
                for name in ["dst/t", "dst/u"] {
                    let target = fs::read_link(fixture.path(name)).expect("a symlink");
                    assert_eq!(target, Path::new(UNCONVERTIBLE), "{name}: {output:?}");
                }
                output
            },
        );
    }
}

/// A batch recorded without a conversion error carries a row for every entry.
/// Replayed into a charset that cannot hold a name or a symlink target, that row
/// names a cleared entry and ends the run with exit 2, before anything changed.
/// upstream: receiver.c:887-897.
#[test]
fn batch_replay_refuses_the_row_of_a_cleared_entry() {
    let mut with_t = [KEPT, &["t"]].concat();
    with_t.sort_unstable();
    for (name, kind, target, tree) in [
        ("t", Kind::Symlink, UNCONVERTIBLE, with_t.as_slice()),
        (UNCONVERTIBLE, Kind::Symlink, "a/f", KEPT),
        (UNCONVERTIBLE, Kind::File, "bad", KEPT),
    ] {
        let cell = format!("replay {kind:?} {name}");
        // The exit trailer carries the reason in oc and is a line of its own in
        // 3.5.2, so the reason is checked here and not line by line.
        check_outcome(&cell, 2, tree, |fixture, recorder, client| {
            kind.create(&fixture.path("src").join(name), target);
            if name == "t" {
                fs::write(fixture.path("dst/t"), "precious").expect("write dst/t");
            }
            fs::create_dir(fixture.path("scratch")).expect("mkdir scratch");
            let batch = fixture.path("batch");
            let recorded = fixture
                .over_rsh(recorder, recorder)
                .args(["-rl", "--iconv=UTF-8", name, "a"])
                .arg(format!("--write-batch={}", batch.display()))
                .arg(format!("localhost:{}/", fixture.path("scratch").display()))
                .output()
                .expect("record batch");
            assert!(recorded.status.success(), "{cell}, record: {recorded:?}");
            let output = Command::new(client)
                .args(["-rl", "--iconv=ISO-8859-1,UTF-8"])
                .arg(format!("--read-batch={}", batch.display()))
                .arg(format!("{}/", fixture.path("dst").display()))
                .output()
                .expect("replay batch");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = "refusing transfer of cleared file index 1";
            assert!(stderr.contains(reason), "{cell}: {output:?}");
            output
        });
    }
}

/// Below protocol 31 a server announces no exit code, but it still flushes the
/// lines it queued for the client before it goes (cleanup.c:257-258). The
/// destination is a file, which ends the session right after the file list.
#[test]
fn queued_lines_reach_the_client_when_the_server_refuses_below_protocol_31() {
    let oc = oc_rsync_bin();
    let mut pairs = vec![(oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let upstream = upstream.binary().to_path_buf();
        pairs.push((upstream.clone(), oc));
        pairs.push((upstream.clone(), upstream));
    }
    for (sender, receiver) in &pairs {
        for protocol in [28, 29, 30] {
            let fixture = Fixture::new();
            Kind::File.create(&fixture.path("src").join(UNCONVERTIBLE), "bad");
            let output = fixture
                .over_rsh(sender, receiver)
                .args(["-r", "--iconv=UTF-8,ISO-8859-1", UNCONVERTIBLE, "a"])
                .arg(format!("--protocol={protocol}"))
                .arg(format!("localhost:{}", fixture.path("dst/keep").display()))
                .output()
                .expect("run push");
            let cell = format!("protocol {protocol}, {sender:?} to {receiver:?}: {output:?}");
            assert!(!output.status.success(), "{cell}");
            let lines = diagnostics(&output).join("\n");
            assert!(
                lines.contains("[Receiver] cannot convert filename: "),
                "{cell}"
            );
            assert_eq!(fixture.tree(), KEPT, "{cell}");
        }
    }
}

/// A daemon that is not chrooted to its module sanitizes names, which turns the
/// empty one into `.`: it refuses a non-directory with exit 2 (flist.c:1086,
/// :1359) before the module changes.
#[test]
fn daemon_push_refuses_the_unnamed_entry_and_keeps_the_module() {
    for options in [["-rl", "--delete"], ["-rl", "--force"]] {
        for kind in [Kind::File, Kind::Symlink] {
            let cell = format!("daemon {kind:?} {options:?}");
            check(&cell, 2, KEPT, daemon_push(kind, &options));
        }
    }
}

/// On the same daemon an unnamed directory is `.`, the module root itself. The
/// conversion error stops `--delete`. With `--ignore-errors` the module's own
/// files go, as with rsync 3.5.2: the name became the transfer root, and the
/// directory it was sent for is empty.
///
/// The client exits 0: a daemon does not report the conversion error in its
/// status.
#[test]
fn daemon_push_takes_an_unnamed_directory_for_the_module_root() {
    let keeping: &[&str] = &["-rl", "--delete", "--no-inc-recursive"];
    check(
        "daemon directory",
        0,
        KEPT_AND_COPIED,
        daemon_push(Kind::Directory, keeping),
    );
    let sweeping: &[&str] = &["-rl", "--delete", "--ignore-errors", "--no-inc-recursive"];
    check(
        "daemon directory sweep",
        0,
        &["a", "a/f"],
        daemon_push(Kind::Directory, sweeping),
    );
}

/// The same directory with incremental recursion. Only a 3.5.2 client drives
/// these cells: an oc sender numbers directories differently under `--iconv`
/// when the operands are not in sorted order, and the run ends with exit 4.
///
/// The sweep of the module root also takes `a`, so the whole module goes in
/// both. The exit codes differ, so this test accepts oc's exit 0: 3.5.2's
/// generator sweeps while its receiver process still writes `a/f`, which then
/// fails, and the run exits 23. oc finishes `a` before it sweeps the next list,
/// so it deletes the copied `a/f` and reports success. #9200 tracks this;
/// compare the exit codes here once it is fixed.
#[test]
fn daemon_push_takes_an_unnamed_directory_for_the_module_root_incrementally() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let upstream = upstream.binary();
    let oc = oc_rsync_bin();
    let transfer = |options: &[&str], daemon: &Path| {
        let fixture = Fixture::new();
        let output = daemon_push(Kind::Directory, options)(&fixture, upstream, daemon);
        (fixture.tree(), output)
    };

    let keeping = ["-rl", "--delete"];
    let (tree, reference) = transfer(&keeping, upstream);
    assert_eq!(tree, KEPT_AND_COPIED, "3.5.2: {reference:?}");
    let (tree, output) = transfer(&keeping, &oc);
    assert_eq!(tree, KEPT_AND_COPIED, "oc: {output:?}");
    assert_eq!(output.status.code(), reference.status.code(), "{output:?}");
    assert_eq!(diagnostics(&output), diagnostics(&reference));

    for daemon in [upstream, &oc] {
        let (tree, output) = transfer(&["-rl", "--delete", "--ignore-errors"], daemon);
        assert!(tree.is_empty(), "{daemon:?} left {tree:?}: {output:?}");
    }
}

/// A pull that trusts its sender skips the requested-name check that would
/// otherwise refuse the empty name (flist.c:1368).
fn trusting_pull(fixture: &Fixture, client: &Path, server: &Path, dest: &str) -> Command {
    let mut command = fixture.over_rsh(client, server);
    command
        .args(["-rl", "--trust-sender", "--iconv=ISO-8859-1,UTF-8"])
        .arg(format!("localhost:{}/", fixture.path("src").display()))
        .arg(format!("{}/", fixture.path(dest).display()));
    command
}

#[test]
fn trusting_pull_keeps_the_destination() {
    for option in ["--delete", "--force"] {
        for kind in [Kind::File, Kind::Symlink] {
            let cell = format!("pull {kind:?} {option}");
            check(&cell, 23, KEPT_AND_COPIED, |fixture, server, client| {
                kind.create(&fixture.path("src").join(UNCONVERTIBLE), "a/f");
                trusting_pull(fixture, client, server, "dst")
                    .arg(option)
                    .output()
                    .expect("run pull")
            });
        }
    }
}

#[test]
fn batch_replay_keeps_the_destination() {
    for option in ["--delete", "--force"] {
        for kind in [Kind::File, Kind::Symlink] {
            let cell = format!("replay {kind:?} {option}");
            check(&cell, 23, KEPT_AND_COPIED, |fixture, recorder, client| {
                kind.create(&fixture.path("src").join(UNCONVERTIBLE), "a/f");
                fs::create_dir(fixture.path("scratch")).expect("mkdir scratch");
                let batch = fixture.path("batch");
                let recorded = trusting_pull(fixture, recorder, recorder, "scratch")
                    .arg(option)
                    .arg(format!("--write-batch={}", batch.display()))
                    .output()
                    .expect("record batch");
                assert_eq!(recorded.status.code(), Some(23), "record: {recorded:?}");
                Command::new(client)
                    .args(["-rl", option, "--iconv=ISO-8859-1,UTF-8"])
                    .arg(format!("--read-batch={}", batch.display()))
                    .arg(format!("{}/", fixture.path("dst").display()))
                    .output()
                    .expect("replay batch")
            });
        }
    }
}

/// A name below a directory cannot be emptied inside a sub-list: both receivers
/// stop with exit 4. An unconvertible symlink target can, because it leaves the
/// directory part of the name (flist.c:1549-1550), so a sub-list needs the same
/// protection as the first list.
#[test]
fn an_unnamed_symlink_in_a_sub_list_keeps_the_existing_entry() {
    for existing in [Kind::File, Kind::Symlink, Kind::Directory] {
        let mut tree = [KEPT_AND_COPIED, &["a/l"]].concat();
        if matches!(existing, Kind::Directory) {
            tree.push("a/l/x");
        }
        tree.sort_unstable();
        for options in [&["-rl"][..], &["-rl", "--force"], &["-rl", "--delete"]] {
            let cell = format!("sub-list {existing:?} {options:?}");
            // The directory in the message depends on when the sub-list is read.
            check_outcome(&cell, 23, &tree, |fixture, sender, receiver| {
                symlink(UNCONVERTIBLE, fixture.path("src/a/l")).expect("symlink");
                let entry = fixture.path("dst/a/l");
                existing.create(&entry, "precious");
                if matches!(existing, Kind::Directory) {
                    fs::write(entry.join("x"), "precious").expect("write dst/a/l/x");
                }
                let output = fixture
                    .over_rsh(sender, receiver)
                    .args(options)
                    .args(["--iconv=UTF-8,ISO-8859-1", "a"])
                    .arg(fixture.dst_operand())
                    .output()
                    .expect("run push");
                let kept = match existing {
                    Kind::Symlink => {
                        fs::read_link(&entry).map(|target| target == Path::new("precious"))
                    }
                    Kind::Directory => fs::read(entry.join("x")).map(|data| data == b"precious"),
                    _ => fs::read(&entry).map(|data| data == b"precious"),
                };
                assert!(kept.is_ok_and(|kept| kept), "{cell}: {output:?}");
                output
            });
        }
    }
}

/// An unnamed entry is no reason to keep the empty directory in front of it:
/// upstream's walk starts at `flist->low`, above it (flist.c:3587-3594).
#[test]
fn an_unnamed_entry_does_not_keep_an_empty_directory() {
    for kind in [Kind::File, Kind::Symlink] {
        for parent in ["src", "src/empty"] {
            let cell = format!("-m, {kind:?} in {parent}");
            check(&cell, 23, KEPT_AND_COPIED, |fixture, sender, receiver| {
                fs::create_dir(fixture.path("src/empty")).expect("mkdir");
                kind.create(&fixture.path(parent).join(UNCONVERTIBLE), "a/f");
                let mut command = fixture.over_rsh(sender, receiver);
                command.args(["-rlm", "--iconv=UTF-8,ISO-8859-1", "a", "empty"]);
                if parent == "src" {
                    command.arg(UNCONVERTIBLE);
                }
                command
                    .arg(fixture.dst_operand())
                    .output()
                    .expect("run push")
            });
        }
    }
}

/// A listing has no row for an entry without a name.
#[test]
fn a_listing_leaves_out_the_unnamed_entry() {
    for kind in [Kind::File, Kind::EmptyFile, Kind::Symlink, Kind::Fifo] {
        let cell = format!("--list-only {kind:?}");
        check(&cell, 23, KEPT, |fixture, sender, receiver| {
            kind.create(&fixture.path("src").join(UNCONVERTIBLE), "a/f");
            set_listed_times(fixture, &["a/f", "a", "."]);
            let output = trusting_pull(fixture, receiver, sender, "dst")
                .arg("--list-only")
                .output()
                .expect("run listing");
            assert_eq!(listed_names(&output), [".", "a", "a/f"], "{cell}");
            output
        });
    }
}

/// Gives source entries one ordinary time: a listing shows it, and each run
/// builds its own fixture.
fn set_listed_times(fixture: &Fixture, names: &[&str]) {
    let listed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    for name in names {
        fs::File::open(fixture.path("src").join(name))
            .and_then(|file| file.set_modified(listed))
            .expect("set mtime");
    }
}

/// The names of a listing, in the order they were printed.
fn listed_names(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|row| row.rsplit(' ').next())
        .map(str::to_owned)
        .collect()
}

/// Lists `operands` of `src` with an oc receiver on the client side (a pull)
/// and on the server side (a push), and asserts the order of the rows.
fn check_listing(
    code: i32,
    options: &[&str],
    [pull_iconv, push_iconv]: [&[&str]; 2],
    operands: &[&str],
    expected: &[&str],
    prepare: impl Fn(&Fixture),
) {
    for pull in [true, false] {
        let direction = if pull { "pull" } else { "push" };
        let cell = format!("{direction} --list-only {options:?} {operands:?}");
        check(&cell, code, KEPT, |fixture, sender, receiver| {
            prepare(fixture);
            let mut command = if pull {
                let mut command = fixture.over_rsh(receiver, sender);
                command.args(pull_iconv).args(operands.iter().map(|name| {
                    // `/./` marks where the names of a relative transfer start.
                    format!("localhost:{}/./{name}", fixture.path("src").display())
                }));
                command.arg(format!("{}/", fixture.path("dst").display()));
                command
            } else {
                let mut command = fixture.over_rsh(sender, receiver);
                command.args(push_iconv).args(operands);
                command.arg(fixture.dst_operand());
                command
            };
            let output = command
                .args(options)
                .arg("--list-only")
                .output()
                .expect("run listing");
            assert_eq!(listed_names(&output), expected, "{cell}: {output:?}");
            output
        });
    }
}

/// The entry left out comes first, so every later entry follows a gap. The
/// operands fix the order; a directory read could put the gap last.
#[test]
fn a_listing_keeps_its_order_after_an_unnamed_entry() {
    check_listing(
        23,
        &["-r"],
        [
            &["--trust-sender", "--iconv=ISO-8859-1,UTF-8"],
            &["--iconv=UTF-8,ISO-8859-1"],
        ],
        &[UNCONVERTIBLE, "a", "z"],
        &["a", "a/f", "z", "z/f"],
        |fixture| {
            Kind::File.create(&fixture.path("src").join(UNCONVERTIBLE), "bad");
            fs::create_dir(fixture.path("src/z")).expect("mkdir z");
            fs::write(fixture.path("src/z/f"), "new\n").expect("write z/f");
            set_listed_times(fixture, &["a/f", "a", "z/f", "z"]);
        },
    );
}

/// `--no-implied-dirs` leaves the parent `p` out of the listing
/// (generator.c:1677), which must not move the rows after it.
#[test]
fn a_listing_keeps_its_order_after_a_skipped_implied_parent() {
    check_listing(
        0,
        &["-rR", "--no-implied-dirs"],
        [&[], &[]],
        &["p/d", "p/e"],
        &["p/d", "p/d/f", "p/e", "p/e/f"],
        |fixture| {
            for dir in ["p/d", "p/e"] {
                let dir = fixture.path("src").join(dir);
                fs::create_dir_all(&dir).expect("mkdir operand");
                fs::write(dir.join("f"), "new\n").expect("write f");
            }
            set_listed_times(fixture, &["p/d/f", "p/d", "p/e/f", "p/e"]);
        },
    );
}

/// Pushes `one/x` and `two/x`, two entries of one name, beside `a`.
fn push_duplicates(kind: Kind, options: &[&str]) -> impl Fn(&Fixture, &Path, &Path) -> Output {
    move |fixture, sender, receiver| {
        for operand in ["src/one", "src/two"] {
            fs::create_dir(fixture.path(operand)).expect("mkdir operand");
            kind.create(&fixture.path(operand).join("x"), "a/f");
        }
        fixture
            .over_rsh(sender, receiver)
            .args(options)
            .args(["one/x", "two/x", "a"])
            .arg(fixture.dst_operand())
            .output()
            .expect("run push")
    }
}

/// A cleared duplicate shares the empty name, and is as harmless.
#[test]
fn a_cleared_duplicate_keeps_the_destination() {
    let tree = ["a", "a/f", "a/old", "keep", "keepdir", "keepdir/x", "x"];
    for kind in [Kind::File, Kind::Directory, Kind::Symlink] {
        let cell = format!("duplicate {kind:?} --force");
        check(&cell, 0, &tree, push_duplicates(kind, &["-rl", "--force"]));
    }
}

/// oc requested the cleared slot in a dry run, and the sender ended the run
/// with exit 2.
#[test]
fn a_dry_run_does_not_request_a_cleared_duplicate() {
    for kind in [Kind::File, Kind::Directory, Kind::Symlink] {
        let cell = format!("duplicate {kind:?} -n");
        check(&cell, 0, KEPT, push_duplicates(kind, &["-rln", "-i"]));
    }
}
