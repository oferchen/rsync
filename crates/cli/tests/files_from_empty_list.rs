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
use test_support::inetd_server::{InetdCommand, InetdServer, reserve_port};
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

impl List {
    /// The comment lines the sender takes for names. A server that sends reads
    /// the list from the connection, where a comment is a name like any other.
    ///
    /// upstream: flist.c `send_file_list()` - `RL_DUMP_COMMENTS` only when
    /// `!reading_remotely`.
    fn comments_taken_as_names(self, mode: Mode) -> Vec<String> {
        let (Self::File(bytes) | Self::Stdin(bytes)) = self else {
            return Vec::new();
        };
        if !matches!(mode, Mode::Pull | Mode::DaemonPull) {
            return Vec::new();
        }
        let text = std::str::from_utf8(bytes).expect("list is utf-8");
        text.lines()
            .filter(|line| line.starts_with(['#', ';']))
            .map(|line| format!("/src/{line}"))
            .collect()
    }
}

/// A comment line names nothing where the client sends. On a pull it is the
/// name of a missing file.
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
    /// The names of the `link_stat` failures, below the fixture's root.
    missing: Vec<String>,
    source: Vec<String>,
    destination: Vec<String>,
}

/// The errno of a refused symlink. Its text differs between C libraries.
const ELOOP: i32 = if cfg!(target_os = "linux") { 40 } else { 62 };

const SOURCE: [&str; 4] = ["a=a", "d/", "d/f=f", "z=z"];
const DESTINATION: [&str; 2] = ["d/", "d/extra=extra"];
/// `DESTINATION` after the file `a` was copied into it.
const ONE_COPIED: [&str; 3] = ["a=a", "d/", "d/extra=extra"];

fn expected(destination: &[&str]) -> Outcome {
    let owned = |names: &[&str]| names.iter().map(ToString::to_string).collect();
    Outcome {
        code: Some(0),
        stdout: String::new(),
        missing: Vec::new(),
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

impl Drop for Fixture {
    /// The directory of [`Fixture::lock`] could not be removed as it is.
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.root.join("locked"), fs::Permissions::from_mode(0o755));
    }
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

    /// Adds the directory `locked`, of mode 000.
    fn lock(&self) -> PathBuf {
        let dir = self.root.join("locked");
        fs::create_dir(&dir).expect("mkdir locked");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        dir
    }

    /// The config of a daemon whose module `m` is the whole fixture.
    fn daemon_config(&self) -> PathBuf {
        let conf = self.root.join("rsyncd.conf");
        fs::write(
            &conf,
            format!(
                "use chroot = no\n[m]\npath = {}\nread only = no\n",
                self.root.display()
            ),
        )
        .expect("write config");
        conf
    }

    /// Pulls `source` from a daemon on a TCP socket. `list` names an empty file
    /// beside the module's `src`, as `list` on the client or `:/list`.
    ///
    /// The transport decides the exit code of a refusal: over TCP the client
    /// gets the sender's own code, over a remote shell rsync 3.5.2 may only see
    /// the connection close (cleanup.c, io.c `noop_io_until_death()`).
    fn pull_nothing_over_tcp(
        &self,
        client: &Path,
        server: &Path,
        list: &str,
        source: &str,
        destination: &str,
    ) -> (Option<i32>, String, String) {
        let port = reserve_port().expect("reserve a port");
        let daemon = InetdCommand::discarding_stderr(server)
            .expect("daemon command")
            .arg(format!("--config={}", self.daemon_config().display()));
        let _daemon = InetdServer::start_reserved(port, daemon).expect("start daemon");
        let mut command = Command::new(client);
        fs::write(self.root.join("list"), b"").expect("write list");
        command
            .current_dir(&self.root)
            .arg("-r")
            .arg(format!("--files-from={list}"))
            .arg(format!("rsync://127.0.0.1:{port}/m/{source}"))
            .arg(destination);
        Self::run(command)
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
                let conf = self.daemon_config();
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
        let missing = stderr
            .lines()
            .filter_map(|line| line.split_once("link_stat \"")?.1.split_once('"'))
            .filter(|(_, cause)| cause.ends_with(" failed: No such file or directory (2)"))
            .map(|(name, _)| {
                let root = self.root.to_str().expect("utf-8 root");
                name.strip_prefix(root).unwrap_or(name).to_owned()
            })
            .collect();
        Outcome {
            code,
            stdout,
            missing,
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
            let mut expected = expected(destination);
            expected.missing = list.comments_taken_as_names(mode);
            if !expected.missing.is_empty() {
                expected.code = Some(23);
            }
            assert_eq!(
                fixture.outcome(command),
                expected,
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

/// WHY: a source argument may be a symlink to a directory, such as
/// `current -> v1`. The sender enters it, so the line `./` lists what it leads
/// to; it was refused with exit 23 and nothing was copied.
///
/// upstream: flist.c:2799-2803 `change_dir(argv[0])`, then `:2948` stats `.`.
#[test]
fn a_symlinked_source_argument_lists_its_directory() {
    for (client, server) in pairings() {
        for mode in MODES {
            for source in ["link", "link/"] {
                let fixture = Fixture::new();
                symlink("src", fixture.root.join("link")).expect("symlink");
                let mut command = fixture.command(&client, &server, mode);
                command.arg("-r");
                fixture.add_list(&mut command, List::File(b"./\n"));
                command.args(fixture.operands(mode, source, "dst/"));
                assert_eq!(
                    fixture.outcome(command),
                    expected(&["a=a", "d/", "d/extra=extra", "d/f=f", "z=z"]),
                    "{mode:?} {source}: {} to {}",
                    client.display(),
                    server.display()
                );
            }
        }
    }
}

/// WHY: `--delete-missing-args` turns a listed name the source does not have
/// into a deletion. When its directory is missing too, rsync 3.5.2 deletes the
/// name without incremental recursion and leaves it with it. Both runs report
/// the directory, exit 24 and copy the other line.
///
/// upstream: generator.c:1746-1751; flist.c:2536-2537
#[test]
fn a_name_to_delete_below_a_missing_directory() {
    for (client, server) in pairings() {
        for mode in [Mode::Push, Mode::Pull] {
            for (option, left) in [
                ("--inc-recursive", &["gone/k=k", "gone/x=x", "gone/y=y"][..]),
                ("--no-inc-recursive", &["gone/k=k"]),
            ] {
                let fixture = Fixture::new();
                let gone = fixture.root.join("dst/gone");
                fs::create_dir(&gone).expect("mkdir gone");
                for name in ["k", "x", "y"] {
                    fs::write(gone.join(name), name).expect("write");
                }
                let mut command = fixture.command(&client, &server, mode);
                command.args(["-r", "--delete-missing-args", option]);
                fixture.add_list(&mut command, List::File(b"gone/x\ngone/y\na\n"));
                command.args(fixture.operands(mode, "src/", "dst/"));
                let mut names = [&ONE_COPIED[..], &["gone/"], left].concat();
                names.sort_unstable();
                let mut expected = expected(&names);
                expected.code = Some(24);
                assert_eq!(
                    fixture.outcome(command),
                    expected,
                    "{mode:?} {option}: {} to {}",
                    client.display(),
                    server.display()
                );
            }
        }
    }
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

/// Runs an empty list, on the client and on the other host, against a source
/// that cannot be entered. The daemon is asked over TCP; see
/// [`Fixture::pull_nothing_over_tcp`].
///
/// One pairing is left out: a daemon of oc-rsync does not read the list that a
/// 3.5.2 client names on it (#9275).
fn check_unenterable(source: &str, cause: &str) {
    let oc = oc_rsync_bin();
    for (client, server) in pairings() {
        for mode in MODES {
            for list_on_server in [false, true] {
                let unread = mode == Mode::DaemonPull && client != oc && server == oc;
                if list_on_server && (mode == Mode::Local || unread) {
                    continue;
                }
                let fixture = Fixture::new();
                fixture.lock();
                fs::write(fixture.root.join("list"), b"").expect("write list");
                let list = match mode {
                    _ if !list_on_server => "list".to_owned(),
                    Mode::DaemonPush | Mode::DaemonPull => ":/list".to_owned(),
                    _ => format!(":{}/list", fixture.root.display()),
                };
                let (code, _, stderr) = if mode == Mode::DaemonPull {
                    fixture.pull_nothing_over_tcp(&client, &server, &list, source, "new/")
                } else {
                    let mut command = fixture.command(&client, &server, mode);
                    command
                        .arg("-r")
                        .arg(format!("--files-from={list}"))
                        .args(fixture.operands(mode, source, "new/"));
                    Fixture::run(command)
                };
                let cell = format!(
                    "{mode:?} {source} {list}: {} to {}: {stderr}",
                    client.display(),
                    server.display()
                );
                // On a pull over a remote shell the sender is the other
                // process, and its client only sees the connection close.
                let expected = if mode == Mode::Pull { 12 } else { 3 };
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
                assert_eq!(tree(&fixture.root.join("dst")), DESTINATION, "{cell}");
            }
        }
    }
}

/// The source argument is still entered before the list is read, so a missing
/// one ends the run with exit 3 and nothing is created, copied or deleted.
///
/// upstream: flist.c:2799-2803.
#[test]
fn an_empty_list_still_needs_an_enterable_source() {
    check_unenterable("gone", "No such file or directory (2)");
    check_unenterable("src/a", "Not a directory (20)");
}

/// The same for a directory of mode 000. root enters every directory, so this
/// needs a normal user.
#[test]
fn an_empty_list_needs_permission_to_enter_the_source() {
    if fs::read_dir(Fixture::new().lock()).is_ok() {
        eprintln!(
            "SKIPPED an_empty_list_needs_permission_to_enter_the_source: \
             this user can enter a directory of mode 000 (root?)"
        );
        return;
    }
    check_unenterable("locked", "Permission denied (13)");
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
            let (code, _, stderr) =
                fixture.pull_nothing_over_tcp(&client, &server, "list", source, "dst/");
            let cell = format!("{source}: {stderr}");
            assert_eq!(code, Some(if refused { 3 } else { 0 }), "{cell}");
            let prefix = format!("[sender] change_dir \"{source}\" (in m) failed: ");
            assert_eq!(
                stderr
                    .lines()
                    .any(|line| line.contains(&prefix) && line.ends_with(&format!(" ({ELOOP})"))),
                refused,
                "{cell}"
            );
            assert_eq!(tree(&fixture.root.join("src")), SOURCE, "{cell}");
            assert_eq!(tree(&fixture.root.join("dst")), DESTINATION, "{cell}");
        }
    }
}

/// A server under `--confine-root` whose source is a symlink out of the root
/// enters it like any `chdir()` and then refuses each listed name; a daemon
/// refuses the source itself. An empty list has nothing to refuse. The source
/// is given as an absolute path and relative to the root;
/// `files_from_confined_attributes.rs` covers the lines that enter a directory.
///
/// upstream: util1.c `change_dir()` - a sender that is no daemon takes the plain
/// `chdir()`; syscall.c `ona_open()` judges the names under `confine_root`.
#[test]
fn a_confined_server_refuses_the_names_behind_a_leaving_source() {
    for (client, server) in pairings() {
        for (list, expected, relative) in [
            (&b"a\n"[..], 23, false),
            (b"a\n", 23, true),
            (b"", 0, false),
            (b"", 0, true),
        ] {
            let fixture = Fixture::new();
            let outside = create_tempdir();
            fs::write(outside.path().join("a"), "outside").expect("write outside");
            let confine = fixture.root.join("confine");
            fs::create_dir(&confine).expect("mkdir confine");
            let source = confine.join("source");
            symlink(outside.path(), &source).expect("symlink source");
            let wrapper = fixture.root.join("confined-server");
            script(
                &wrapper,
                &format!(
                    "#!/bin/sh\nshift\ncd {1} || exit 9\nexec \"{0}\" --server --confine-root={1} \"$@\"\n",
                    server.display(),
                    confine.display()
                ),
            );
            let shell = fixture.root.join("rsh");
            script(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n");
            fs::write(fixture.root.join("list"), list).expect("write list");
            let mut command = Command::new(&client);
            command
                .current_dir(&fixture.root)
                .args(["-r", "--files-from=list", "-e"])
                .arg(&shell)
                .arg(format!("--rsync-path={}", wrapper.display()))
                .arg(if relative {
                    "h:source/".to_owned()
                } else {
                    format!("h:{}/", source.display())
                })
                .arg("dst/");
            let (code, _, stderr) = Fixture::run(command);
            let cell = format!(
                "{list:?} relative {relative}: {} to {}: {stderr}",
                client.display(),
                server.display()
            );
            assert_eq!(code, Some(expected), "{cell}");
            let refusal = format!("link_stat \"{}/a\" failed: ", source.display());
            assert_eq!(
                stderr
                    .lines()
                    .any(|line| line.contains(&refusal) && line.ends_with(&format!(" ({ELOOP})"))),
                !list.is_empty(),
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

/// With nothing to send, the parent of `gone/new` must still exist, in a dry
/// run too. `--mkpath` creates that parent and nothing below it; its dry run
/// goes on without creating anything.
///
/// upstream: main.c:757-773 and :845-872 `get_local_name()`.
#[test]
fn nothing_to_send_needs_the_parent_of_the_destination() {
    for (client, server) in pairings() {
        for mode in [Mode::Local, Mode::Push, Mode::DaemonPush] {
            for (options, enters, creates) in [
                (&["-r"][..], false, false),
                (&["-r", "-n"], false, false),
                (&["-r", "--mkpath"], true, true),
                (&["-r", "-n", "--mkpath"], true, false),
            ] {
                for (source, listed) in [("src/", true), ("src/missing", false)] {
                    let fixture = Fixture::new();
                    let mut command = fixture.command(&client, &server, mode);
                    command.args(options);
                    if listed {
                        fixture.add_list(&mut command, List::File(b""));
                    }
                    command.args(fixture.operands(mode, source, "gone/new"));
                    let mut after = tree(&fixture.root);
                    if creates {
                        after.push("gone/".to_owned());
                        after.sort();
                    }
                    let (got, stdout, stderr) = Fixture::run(command);
                    let cell = format!(
                        "{mode:?} {options:?} {source}, {} to {}: {stderr}",
                        client.display(),
                        server.display()
                    );
                    let code = match (enters, listed) {
                        (false, _) => 3,
                        (true, true) => 0,
                        (true, false) => 23,
                    };
                    assert_eq!(got, Some(code), "{cell}");
                    assert_eq!(stdout, "", "{cell}");
                    assert_eq!(stderr.contains("change_dir#3"), !enters, "{cell}");
                    assert_eq!(tree(&fixture.root), after, "{cell}");
                }
            }
        }
    }
}

/// A listing never looks at the destination: a missing parent, a file and a
/// name below a file are all fine, with or without an entry to list.
///
/// upstream: main.c:725-726 `get_local_name()` returns first for `list_only`.
#[test]
fn a_listing_does_not_look_at_the_destination() {
    for (client, server) in pairings() {
        for (mode, destinations) in [
            (Mode::Local, &["new", "no/new", "file", "file/x"][..]),
            (Mode::Push, &["new", "no/new", "file", "file/x"][..]),
            (Mode::Pull, &["new", "no/new", "file", "file/x"][..]),
            (Mode::DaemonPull, &["new", "no/new", "file", "file/x"][..]),
            (Mode::DaemonPush, &["new", "no/new"][..]),
        ] {
            for destination in destinations {
                for (source, listed, code, rows) in [
                    ("src/", true, 0, 0),
                    ("src/missing", false, 23, 0),
                    ("src/a", false, 0, 1),
                ] {
                    let fixture = Fixture::new();
                    fs::write(fixture.root.join("file"), "old").expect("write file");
                    let mut command = fixture.command(&client, &server, mode);
                    command.args(["-r", "--list-only"]);
                    if listed {
                        fixture.add_list(&mut command, List::File(b""));
                    }
                    command.args(fixture.operands(mode, source, destination));
                    let before = tree(&fixture.root);
                    let (got, stdout, stderr) = Fixture::run(command);
                    let cell = format!(
                        "{mode:?} {source} {destination}, {} to {}: {stderr}",
                        client.display(),
                        server.display()
                    );
                    assert_eq!(got, Some(code), "{cell}");
                    assert_eq!(stdout.lines().count(), rows, "{cell}");
                    assert_eq!(stderr.is_empty(), code == 0, "{cell}");
                    assert_eq!(tree(&fixture.root), before, "{cell}");
                }
            }
        }
    }
}

/// A daemon refuses a destination its module excludes, but not for a listing:
/// `get_local_name()` returns before it asks the module's rules. The push
/// without `--list-only` shows that the rule does match. Only the exit code of
/// the refusal is compared; an oc daemon does not send its text here.
///
/// upstream: main.c:725-726 and 731-750 `get_local_name()`.
#[test]
fn a_listing_does_not_ask_the_daemon_rules_of_the_destination() {
    for (client, server) in pairings() {
        for (source, listed, rows) in [("src/", true, 0), ("src/a", false, 1)] {
            for (list_only, code) in [(true, 0), (false, 3)] {
                let fixture = Fixture::new();
                fs::create_dir(fixture.root.join("hid")).expect("mkdir hid");
                let mut command = fixture.command(&client, &server, Mode::DaemonPush);
                let conf = fixture.root.join("rsyncd.conf");
                let module = fs::read_to_string(&conf).expect("read config");
                fs::write(&conf, format!("{module}exclude = /hid\n")).expect("write config");
                command.arg("-r");
                if list_only {
                    command.arg("--list-only");
                }
                if listed {
                    fixture.add_list(&mut command, List::File(b""));
                }
                command.args(fixture.operands(Mode::DaemonPush, source, "hid"));
                let before = tree(&fixture.root);
                let (got, stdout, stderr) = Fixture::run(command);
                let cell = format!(
                    "{source} list_only {list_only}, {} to {}: {stderr}",
                    client.display(),
                    server.display()
                );
                assert_eq!(got, Some(code), "{cell}");
                if list_only {
                    assert_eq!(stdout.lines().count(), rows, "{cell}");
                    assert!(stderr.is_empty(), "{cell}");
                }
                assert_eq!(tree(&fixture.root), before, "{cell}");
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
