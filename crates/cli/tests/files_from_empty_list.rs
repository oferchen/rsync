//! A `--files-from` list that names no entry transfers nothing.
//!
//! The source argument is only the directory the names are relative to. Taking
//! it as a source when the list is empty copies the whole directory, and with
//! `--remove-source-files` deletes files nobody listed.
//!
//! Every cell asserts the rsync 3.5.2 result. When the 3.5.2 oracle resolves
//! (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), each cell also runs 3.5.2 at both ends and at
//! one end each, against the same expectation.
//!
//! upstream: flist.c:2798-2821 `send_file_list()` enters `argv[0]`, then takes
//! every name from the list; main.c:1248 and :1443 decide whether an empty file
//! list still reaches the destination checks.
#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    Local,
    Push,
    Pull,
    DaemonPush,
    DaemonPull,
}

const MODES: [Mode; 5] = [
    Mode::Local,
    Mode::Push,
    Mode::Pull,
    Mode::DaemonPush,
    Mode::DaemonPull,
];

/// How the list reaches the client.
#[derive(Clone, Copy, Debug)]
enum List {
    File(&'static [u8]),
    From0(&'static [u8]),
    Stdin(&'static [u8]),
}

const EMPTY_LISTS: [List; 5] = [
    List::File(b""),
    List::File(b"\n\n"),
    List::File(b"# note\n;note\n"),
    List::From0(b""),
    List::Stdin(b""),
];

/// What a run leaves behind.
#[derive(Debug, Eq, PartialEq)]
struct Outcome {
    code: Option<i32>,
    stdout: String,
    source: Vec<String>,
    destination: Vec<String>,
}

const SOURCE: [&str; 4] = ["a=a", "d/", "d/f=f", "z=z"];
const DESTINATION: [&str; 2] = ["d/", "d/extra=extra"];
/// `DESTINATION` after the file `a` was copied into it.
const ONE_COPIED: [&str; 3] = ["a=a", "d/", "d/extra=extra"];

fn expected(destination: &[&str]) -> Outcome {
    let owned = |names: &[&str]| names.iter().map(ToString::to_string).collect();
    Outcome {
        code: Some(0),
        stdout: String::new(),
        source: owned(&SOURCE),
        destination: owned(destination),
    }
}

/// Every entry below `root`: `dir/` for a directory, `file=content` for a file.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            let name = path.strip_prefix(root).expect("below root").display();
            if path.is_dir() {
                out.push(format!("{name}/"));
                walk(root, &path, out);
            } else {
                let content = fs::read_to_string(&path).expect("read file");
                out.push(format!("{name}={content}"));
            }
        }
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, root, &mut out);
    }
    out.sort();
    out
}

fn script(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

struct Fixture {
    _guard: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let guard = create_tempdir();
        let root = guard.path().canonicalize().expect("canonical tempdir");
        fs::create_dir_all(root.join("src/d")).expect("mkdir src");
        fs::create_dir_all(root.join("dst/d")).expect("mkdir dst");
        for name in ["a", "z", "d/f"] {
            let content = name.rsplit('/').next().expect("name");
            fs::write(root.join("src").join(name), content).expect("write source");
        }
        fs::write(root.join("dst/d/extra"), "extra").expect("write extra");
        Self {
            _guard: guard,
            root,
        }
    }

    /// The command for `mode`, up to but without the list and the operands.
    fn command(&self, client: &Path, server: &Path, mode: Mode) -> Command {
        let mut command = Command::new(client);
        command.current_dir(&self.root);
        let shell = self.root.join("rsh");
        match mode {
            Mode::Local => return command,
            Mode::Push | Mode::Pull => {
                script(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n");
                command.arg(format!("--rsync-path={}", server.display()));
            }
            Mode::DaemonPush | Mode::DaemonPull => {
                let conf = self.root.join("rsyncd.conf");
                fs::write(
                    &conf,
                    format!(
                        "use chroot = no\n[m]\npath = {}\nread only = no\n",
                        self.root.display()
                    ),
                )
                .expect("write config");
                script(
                    &shell,
                    &format!(
                        "#!/bin/sh\nexec \"{}\" --config={} --server --daemon .\n",
                        server.display(),
                        conf.display()
                    ),
                );
            }
        }
        command.arg("-e").arg(&shell);
        command
    }

    /// The operands `source` and `destination`, spelled for `mode`.
    fn operands(&self, mode: Mode, source: &str, destination: &str) -> [String; 2] {
        let remote = format!("h:{}/", self.root.display());
        let (from, to) = match mode {
            Mode::Local => ("", ""),
            Mode::Push => ("", remote.as_str()),
            Mode::Pull => (remote.as_str(), ""),
            Mode::DaemonPush => ("", "h::m/"),
            Mode::DaemonPull => ("h::m/", ""),
        };
        [format!("{from}{source}"), format!("{to}{destination}")]
    }

    fn add_list(&self, command: &mut Command, list: List) {
        let path = self.root.join("list");
        let (List::File(bytes) | List::From0(bytes) | List::Stdin(bytes)) = list;
        fs::write(&path, bytes).expect("write list");
        match list {
            List::File(_) => command.arg("--files-from=list"),
            List::From0(_) => command.args(["--from0", "--files-from=list"]),
            List::Stdin(_) => command
                .arg("--files-from=-")
                .stdin(File::open(&path).expect("open list")),
        };
    }

    fn run(mut command: Command) -> (Option<i32>, String, String) {
        let output = command.output().expect("spawn client");
        (
            output.status.code(),
            String::from_utf8(output.stdout).expect("stdout is utf-8"),
            String::from_utf8(output.stderr).expect("stderr is utf-8"),
        )
    }

    fn outcome(&self, command: Command) -> Outcome {
        let (code, stdout, stderr) = Self::run(command);
        eprintln!("exit {code:?}, stderr: {stderr}");
        Outcome {
            code,
            stdout,
            source: tree(&self.root.join("src")),
            destination: tree(&self.root.join("dst")),
        }
    }
}

/// oc at both ends, and with the oracle every other client-server pairing.
fn pairings() -> Vec<(PathBuf, PathBuf)> {
    let oc = oc_rsync_bin();
    let mut pairs = vec![(oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let upstream = upstream.binary().to_path_buf();
        pairs.push((upstream.clone(), upstream.clone()));
        pairs.push((oc.clone(), upstream.clone()));
        pairs.push((upstream, oc));
    }
    pairs
}

fn check(options: &[&str], list: List, destination: &[&str]) {
    for (client, server) in pairings() {
        for mode in MODES {
            let fixture = Fixture::new();
            let mut command = fixture.command(&client, &server, mode);
            command.args(options);
            fixture.add_list(&mut command, list);
            command.args(fixture.operands(mode, "src/", "dst/"));
            assert_eq!(
                fixture.outcome(command),
                expected(destination),
                "{mode:?} {options:?} {list:?}: {} to {}",
                client.display(),
                server.display()
            );
        }
    }
}

/// `-r` is what makes the fallback visible: with `-a` alone the list turns
/// recursion off, and the wrongly taken source directory is skipped.
#[test]
fn an_empty_list_copies_nothing() {
    for list in EMPTY_LISTS {
        check(&["-r"], list, &DESTINATION);
    }
}

/// Without recursion the wrongly taken source directory printed `skipping
/// directory`; there is no directory to skip.
#[test]
fn an_empty_list_prints_nothing_without_recursion() {
    check(&["-a", "--no-R"], List::File(b""), &DESTINATION);
    check(&["-a"], List::File(b""), &DESTINATION);
}

/// Neither with `-r` nor with `-a` alone, which lists the source directory's
/// own files once it is wrongly taken as a slash-ending operand.
#[test]
fn an_empty_list_removes_no_source_file() {
    for recursion in ["-r", "-a"] {
        for list in EMPTY_LISTS {
            check(&[recursion, "--remove-source-files"], list, &DESTINATION);
        }
    }
}

/// No directory was sent, so `--delete` has none to clean.
#[test]
fn an_empty_list_deletes_nothing() {
    check(&["-r", "--delete"], List::File(b""), &DESTINATION);
    check(&["-r", "--delete", "--no-R"], List::File(b""), &DESTINATION);
}

#[test]
fn an_empty_list_lists_nothing() {
    check(&["-r", "--list-only"], List::File(b""), &DESTINATION);
    check(&["-r", "-n", "-i"], List::File(b""), &DESTINATION);
}

/// The control: the same runs with one name copy that file and nothing else.
#[test]
fn a_one_line_list_copies_that_file() {
    check(&["-r"], List::File(b"a\n"), &ONE_COPIED);
    check(&["-r"], List::From0(b"a\0"), &ONE_COPIED);
}

/// A pushing client reads a list on stdin from its own standard input. Reading
/// it from the connection waited forever.
///
/// upstream: options.c:2678-2679 - `--files-from=-` is descriptor 0.
#[test]
fn a_list_on_standard_input_is_read_by_the_client() {
    check(&["-r"], List::Stdin(b"# note\na\n"), &ONE_COPIED);
}

/// The server sends or receives; the client names a list on the other host.
///
/// On a push the receiving server forwards the list in the raw stream, so one
/// byte too many after an empty one breaks the next message. Below protocol 31
/// that ends the run whoever the client is.
///
/// upstream: io.c:464 `forward_filesfrom_data()`.
#[test]
fn an_empty_remote_list_copies_nothing() {
    for (client, server) in pairings() {
        for mode in [Mode::Push, Mode::Pull] {
            for protocol in ["--protocol=28", "--protocol=30", "--protocol=33"] {
                for bytes in [&b""[..], b"\n\n"] {
                    let fixture = Fixture::new();
                    let list = fixture.root.join("list");
                    fs::write(&list, bytes).expect("write list");
                    let mut command = fixture.command(&client, &server, mode);
                    command
                        .args(["-r", protocol])
                        .arg(format!("--files-from=:{}", list.display()))
                        .args(fixture.operands(mode, "src/", "dst/"));
                    assert_eq!(
                        fixture.outcome(command),
                        expected(&DESTINATION),
                        "{mode:?} {protocol} {bytes:?}: {} to {}",
                        client.display(),
                        server.display()
                    );
                }
            }
        }
    }
}

/// A local copy has no other host. Upstream refuses the list; reading it as
/// absent copied the whole source.
///
/// upstream: main.c:1529-1533 `start_client()`.
#[test]
fn a_remote_list_is_refused_for_a_local_copy() {
    for (client, _) in pairings().into_iter().take(2) {
        for spec in [":list", "localhost:list"] {
            let fixture = Fixture::new();
            fs::write(fixture.root.join("list"), b"a\n").expect("write list");
            let mut command = Command::new(&client);
            command.current_dir(&fixture.root).args([
                "-r",
                &format!("--files-from={spec}"),
                "src/",
                "dst/",
            ]);
            let (code, stdout, stderr) = Fixture::run(command);
            assert_eq!(code, Some(1), "{spec}: {stderr}");
            assert_eq!(stdout, "");
            let mut lines = stderr.lines();
            assert_eq!(
                lines.next(),
                Some("--files-from cannot be remote when the transfer is local")
            );
            let trailer = lines.next().expect("exit line");
            assert!(
                trailer.contains("error: syntax or usage error (code 1) at ")
                    && trailer.contains("[sender="),
                "{trailer}"
            );
            assert_eq!(tree(&fixture.root.join("dst")), DESTINATION);
        }
    }
}

/// The source argument is still entered before the list is read, so a missing
/// one ends the run with exit 3 and the destination is not created.
///
/// upstream: flist.c:2799-2803.
#[test]
fn an_empty_list_still_needs_an_enterable_source() {
    for (client, server) in pairings() {
        for mode in MODES {
            for (source, cause) in [
                ("gone", "No such file or directory (2)"),
                ("src/a", "Not a directory (20)"),
            ] {
                let fixture = Fixture::new();
                let mut command = fixture.command(&client, &server, mode);
                command.arg("-r");
                fixture.add_list(&mut command, List::File(b""));
                command.args(fixture.operands(mode, source, "new/"));
                let (code, _, stderr) = Fixture::run(command);
                let cell = format!("{mode:?} {source}: {stderr}");
                // On a pull the sender is the other process, and its client
                // only sees the connection close.
                let expected = match mode {
                    Mode::Local | Mode::Push | Mode::DaemonPush => 3,
                    Mode::Pull | Mode::DaemonPull => 12,
                };
                assert_eq!(code, Some(expected), "{cell}");
                assert!(
                    stderr.contains("[sender] change_dir \"")
                        && stderr.contains(&format!("\" failed: {cause}"))
                        || mode == Mode::DaemonPull
                            && stderr.contains(&format!("(in m) failed: {cause}")),
                    "{cell}"
                );
                assert!(!fixture.root.join("new").exists(), "{cell}");
                assert_eq!(tree(&fixture.root.join("src")), SOURCE, "{cell}");
            }
        }
    }
}

/// A daemon resolves the source argument below its module. A symlink that leads
/// out is refused with the same error whether its target exists or not, for an
/// empty list as for any other; one that stays inside is followed.
///
/// upstream: util1.c `change_dir()` - the module-relative arm.
#[test]
fn a_daemon_source_that_leaves_the_module_is_refused() {
    for (client, server) in pairings() {
        for (source, refused) in [
            ("out", true),
            ("out/there", true),
            ("out/missing", true),
            ("in", false),
        ] {
            let fixture = Fixture::new();
            let outside = create_tempdir();
            fs::create_dir(outside.path().join("there")).expect("mkdir outside");
            symlink(outside.path(), fixture.root.join("out")).expect("symlink out");
            symlink("src", fixture.root.join("in")).expect("symlink in");
            let mut command = fixture.command(&client, &server, Mode::DaemonPull);
            command.arg("-r");
            fixture.add_list(&mut command, List::File(b""));
            command.args(fixture.operands(Mode::DaemonPull, source, "dst/"));
            let (code, _, stderr) = Fixture::run(command);
            let cell = format!("{source}: {stderr}");
            assert_eq!(code, Some(if refused { 12 } else { 0 }), "{cell}");
            assert_eq!(
                stderr.contains(&format!(
                    "[sender] change_dir \"{source}\" (in m) failed: Too many levels of symbolic links ("
                )),
                refused,
                "{cell}"
            );
            assert_eq!(tree(&fixture.root.join("dst")), DESTINATION, "{cell}");
        }
    }
}

/// Without a trailing slash and without a file to write, a destination that is
/// not a directory is neither created nor entered; only its parent is. An
/// existing file keeps its content, and `--delete` finds no directory to clean
/// in the parent.
///
/// upstream: main.c:845-872 `get_local_name()` with `file_total` 0.
#[test]
fn nothing_to_send_leaves_a_lone_destination_name_alone() {
    let option_sets: [&[&str]; 5] = [
        &["-r"],
        &["-r", "-n"],
        &["-r", "--mkpath"],
        &["-r", "-n", "--mkpath"],
        &["-r", "--delete"],
    ];
    for (client, server) in pairings() {
        for mode in [Mode::Local, Mode::Push, Mode::DaemonPush] {
            for options in option_sets {
                for destination in ["new", "file"] {
                    for (source, listed) in [("src/", true), ("src/missing", false)] {
                        let fixture = Fixture::new();
                        fs::write(fixture.root.join("file"), "old").expect("write file");
                        let mut command = fixture.command(&client, &server, mode);
                        command.args(options);
                        if listed {
                            fixture.add_list(&mut command, List::File(b""));
                        }
                        command.args(fixture.operands(mode, source, destination));
                        let before = tree(&fixture.root);
                        let (code, stdout, stderr) = Fixture::run(command);
                        let cell = format!(
                            "{mode:?} {options:?} {source} {destination}, {} to {}: {stderr}",
                            client.display(),
                            server.display()
                        );
                        assert_eq!(code, Some(if listed { 0 } else { 23 }), "{cell}");
                        assert_eq!(stdout, "", "{cell}");
                        assert_eq!(stderr.is_empty(), listed, "{cell}");
                        assert_eq!(tree(&fixture.root), before, "{cell}");
                    }
                }
            }
        }
    }
}

/// A local copy and a push still look at the destination: `new/` is created,
/// `new` is not, and a missing parent is exit 3. A pull client skips all of it
/// when the list is empty (main.c:1443).
#[test]
fn an_empty_list_still_checks_the_destination() {
    for (client, server) in pairings() {
        for mode in [Mode::Local, Mode::Push, Mode::Pull] {
            for (destination, code, created) in
                [("new", 0, false), ("new/", 0, true), ("no/new", 3, false)]
            {
                let fixture = Fixture::new();
                let mut command = fixture.command(&client, &server, mode);
                command.arg("-r");
                fixture.add_list(&mut command, List::File(b""));
                command.args(fixture.operands(mode, "src/", destination));
                let (got, _, stderr) = Fixture::run(command);
                let (code, created) = match mode {
                    Mode::Pull => (0, false),
                    _ => (code, created),
                };
                let cell = format!("{mode:?} {destination}: {stderr}");
                assert_eq!(got, Some(code), "{cell}");
                assert_eq!(fixture.root.join("new").is_dir(), created, "{cell}");
                assert!(!fixture.root.join("no").exists(), "{cell}");
            }
        }
    }
}
