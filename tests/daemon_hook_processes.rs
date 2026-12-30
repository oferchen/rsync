//! Where a daemon module's hooks run, and what they see of the session.
//!
//! `pre-xfer exec`, `post-xfer exec` and `name converter` get their processes
//! before the session enters the module's chroot and changes its user, so they
//! run as the daemon and never look for a shell inside the module.
//!
//! upstream: clientserver.c:1004-1071

#![cfg(target_os = "linux")]

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use test_support::inetd_server::{InetdCommand, InetdServer};
use test_support::{
    UpstreamVersion, bind_test_listener, capability_missing, oc_rsync_bin, require_tool,
    require_upstream_rsync,
};

/// oc-rsync, and rsync 3.5.2 where it is installed.
fn programs() -> Vec<PathBuf> {
    let upstream = require_upstream_rsync(UpstreamVersion::V3_5_2);
    let upstream = upstream.map(|rsync| rsync.binary().to_owned());
    std::iter::once(oc_rsync_bin()).chain(upstream).collect()
}

fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "{what} never came"
        );
        sleep(Duration::from_millis(5));
    }
}

fn child_of(pid: u32) -> Option<u32> {
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
    children.split_whitespace().next()?.parse().ok()
}

/// A source file, a module directory and the reports of the module's hooks.
struct Lab {
    dir: TempDir,
}

impl Lab {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // A daemon started as root serves the module as another user.
        fs::set_permissions(dir.path(), Permissions::from_mode(0o755)).expect("chmod");
        let lab = Self { dir };
        fs::create_dir(lab.path("src")).expect("mkdir");
        fs::write(lab.path("src/f"), "data").expect("source");
        fs::create_dir(lab.path("mod")).expect("mkdir");
        fs::set_permissions(lab.path("mod"), Permissions::from_mode(0o777)).expect("chmod");
        lab
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Shell text that runs `commands` and leaves their output in the report
    /// `name`, which appears only when it is complete.
    fn reporting(&self, name: &str, commands: &str) -> String {
        let report = self.path(name);
        let report = report.display();
        format!("{{ {commands}; }} > {report}.new; mv {report}.new {report}")
    }

    fn report(&self, name: &str) -> Option<String> {
        let text = fs::read_to_string(self.path(name)).ok()?;
        Some(text.trim().to_owned())
    }

    /// Creates a FIFO for a hook that must wait until the test lets it go on.
    fn gate(&self) -> Gate {
        let path = self.path("gate");
        let made = Command::new("mkfifo").arg(&path).status();
        assert!(made.expect("mkfifo").success());
        // Open for both, so that neither open(2) nor write(2) blocks.
        let fifo = File::options().read(true).write(true).open(&path);
        Gate {
            wait: format!("read go < {}", path.display()),
            fifo: fifo.expect("fifo"),
            path,
        }
    }

    fn config(&self, lines: &str) -> PathBuf {
        let config = self.path("conf");
        let module = self.path("mod");
        let text = format!("[m]\npath = {}\nread only = no\n{lines}", module.display());
        fs::write(&config, text).expect("config");
        config
    }

    /// Serves the module, one `--daemon` process per connection.
    fn serve(&self, program: &Path, lines: &str, wrapper: &[&str], stderr: File) -> InetdServer {
        let command = InetdCommand::new(program, stderr)
            .wrapped_by(wrapper.iter().copied())
            .arg(format!("--config={}", self.config(lines).display()));
        let listener = bind_test_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        InetdServer::start(listener.expect("bind"), command).expect("serve")
    }

    /// Makes `user` the owner of the module directory.
    ///
    /// Only its owner may set the time of a directory. A daemon that serves the
    /// module as another user succeeds with `-t` only while the source directory
    /// happens to have the same time, to the second.
    fn give_module_to(&self, user: &str, root: &[&str]) {
        let words = [root, &["chown", user][..]].concat();
        let status = Command::new(words[0])
            .args(&words[1..])
            .arg(self.path("mod"))
            .status();
        assert!(status.expect("chown").success());
    }

    /// Pushes `src/` to the module of a normal-user daemon without a chroot,
    /// which must succeed, and waits for the session to end.
    fn push_ok(&self, program: &Path, lines: &str) {
        let lines = format!("use chroot = no\n{lines}");
        let server = self.serve(program, &lines, &[], devnull());
        self.expect_push(program, &server);
        server.finish().expect("session");
    }

    fn expect_push(&self, program: &Path, server: &InetdServer) {
        let output = self.push(program, server).wait_with_output();
        expect_success(program, &output.expect("client"));
        let copied = fs::read_to_string(self.path("mod/f"));
        assert_eq!(
            copied.expect("copied file"),
            "data",
            "{}",
            program.display()
        );
    }

    fn push(&self, program: &Path, server: &InetdServer) -> Child {
        self.client(program)
            .args(["-rt", "--bwlimit=8000", "src/"])
            .arg(format!("rsync://127.0.0.1:{}/m/", server.port()))
            .spawn()
            .expect("client")
    }

    fn client(&self, program: &Path) -> Command {
        let mut client = Command::new(program);
        client
            .arg("--timeout=60")
            .current_dir(self.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        client
    }
}

/// A FIFO that a hook reads before it goes on.
struct Gate {
    /// The shell command that waits.
    wait: String,
    fifo: File,
    path: PathBuf,
}

impl Gate {
    fn open(&mut self) {
        self.fifo.write_all(b"go\n").expect("open the gate");
    }
}

/// No hook outlives a failed test. One that waits reads the end of the FIFO,
/// and one that comes later does not find it.
impl Drop for Gate {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn devnull() -> File {
    let null = File::options().write(true).open("/dev/null");
    null.expect("/dev/null")
}

fn expect_success(program: &Path, output: &Output) {
    assert!(
        output.status.success(),
        "{}: {}: {}",
        program.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// What the descriptors of this process refer to. A socket or a pipe has its
/// inode number in the text, so it cannot be mistaken for a later one.
fn open_descriptors() -> Vec<String> {
    let entries = fs::read_dir("/proc/self/fd").expect("/proc/self/fd");
    entries
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .collect()
}

/// Shell text for a converter that answers 0 to every query until the session
/// closes its pipe.
const ANSWER_ALL: &str = "while read kind name; do echo 0; done";

/// The words that start a program as root: none if the test runs as root.
/// Fails where the oracles are required and root is not available.
fn as_root() -> Option<&'static [&'static str]> {
    let id = Command::new("id").arg("-u").output().expect("id");
    if id.stdout == b"0\n" {
        return Some(&[]);
    }
    let sudo = Command::new("sudo")
        .args(["-n", "true"])
        .stderr(Stdio::null())
        .status();
    if sudo.is_ok_and(|status| status.success()) {
        return Some(&["sudo", "-n"]);
    }
    capability_missing("a daemon started as root needs root or `sudo -n`");
    None
}

// A program inside the module never runs as a hook.
#[test]
fn a_hook_runs_as_the_daemon_and_never_from_inside_the_module() {
    let Some(root) = as_root() else { return };
    let Some(compiler) = require_tool("gcc") else {
        return;
    };
    let tools = tempfile::tempdir().expect("tempdir");
    let (source, shell) = (tools.path().join("sh.c"), tools.path().join("sh"));
    // Static, because a chroot has no loader.
    let text = "#include <stdio.h>\nint main(void) { return !fopen(\"/ran\", \"w\"); }\n";
    fs::write(&source, text).expect("source");
    let built = Command::new(compiler)
        .args(["-static", "-o"])
        .args([&shell, &source])
        .status();
    assert!(built.expect("gcc").success());

    for program in programs() {
        for chroot in ["yes", "no"] {
            for hook in ["pre-xfer exec", "post-xfer exec", "name converter"] {
                let cell = format!("{} {hook}, use chroot = {chroot}", program.display());
                let lab = Lab::new();
                fs::create_dir(lab.path("mod/bin")).expect("mkdir");
                fs::create_dir(lab.path("mod/dev")).expect("mkdir");
                fs::copy(&shell, lab.path("mod/bin/sh")).expect("copy");
                fs::write(lab.path("mod/dev/null"), "").expect("dev/null");
                fs::set_permissions(lab.path("mod/dev/null"), Permissions::from_mode(0o666))
                    .expect("chmod");
                lab.give_module_to("nobody", root);
                let mut text = lab.reporting("uid", "id -u");
                if hook == "name converter" {
                    text = format!("{text}; {ANSWER_ALL}");
                }
                let lines = format!("use chroot = {chroot}\nuid = nobody\n{hook} = {text}\n");
                let server = lab.serve(&program, &lines, root, devnull());
                lab.expect_push(&program, &server);
                server.finish().expect("session");
                let uid = wait_for(&cell, || lab.report("uid"));
                assert_eq!(uid, "0", "{cell}");
                assert!(!lab.path("mod/ran").exists(), "{cell}");
            }
        }
    }
}

#[test]
fn every_hook_sees_the_same_session() {
    for program in programs() {
        let lab = Lab::new();
        let session = "echo $RSYNC_PID $RSYNC_MODULE_NAME $RSYNC_REQUEST $RSYNC_ARG1";
        let lines = format!(
            "pre-xfer exec = {}\nname converter = {}; {ANSWER_ALL}\npost-xfer exec = {}\n",
            lab.reporting("pre", session),
            lab.reporting("converter", session),
            lab.reporting("post", "echo $RSYNC_PID $RSYNC_MODULE_NAME"),
        );
        lab.push_ok(&program, &lines);
        let pre = lab.report("pre").expect("pre-xfer exec");
        let converter = wait_for("the converter", || lab.report("converter"));
        let post = lab.report("post").expect("post-xfer exec");
        let cell = program.display();
        assert_eq!(pre, converter, "{cell}");
        assert_eq!(pre.split(' ').count(), 4, "{cell}: {pre}");
        assert!(
            pre.starts_with(&format!("{post} m")),
            "{cell}: {pre}, {post}"
        );
    }
}

// WHY: a hook that refuses some paths let every client in, because it saw only
// the module's name.
#[test]
fn a_pre_xfer_hook_can_refuse_a_path() {
    for program in programs() {
        let lab = Lab::new();
        fs::create_dir(lab.path("out")).expect("mkdir");
        for file in ["mod/open", "mod/private"] {
            fs::write(lab.path(file), "data").expect("file");
        }
        let seen = lab.reporting("seen", "echo $RSYNC_REQUEST $RSYNC_ARG0 $RSYNC_ARG1");
        let lines = format!(
            "use chroot = no\npre-xfer exec = {seen}; case $RSYNC_REQUEST in m/private*) exit 1;; esac\n"
        );
        let server = lab.serve(&program, &lines, &[], devnull());
        for (name, allowed) in [("open", true), ("private", false)] {
            let status = lab
                .client(&program)
                .arg(format!("rsync://127.0.0.1:{}/m/{name}", server.port()))
                .arg("out/")
                .status()
                .expect("client");
            let cell = format!("{} {name}", program.display());
            assert_eq!(status.success(), allowed, "{cell}");
            assert_eq!(lab.path("out").join(name).exists(), allowed, "{cell}");
            let seen = lab.report("seen").expect("report");
            assert_eq!(seen, format!("m/{name} rsyncd --server"), "{cell}");
        }
        server.finish().expect("session");
    }
}

/// Names the module as a client and sends `options` with no path after them.
fn request_without_a_path(server: &InetdServer, options: &str) {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("connect");
    let limit = Some(Duration::from_secs(120));
    stream.set_read_timeout(limit).expect("timeout");
    let text = format!("@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\nm\n{options}\0.\0\0");
    stream.write_all(text.as_bytes()).expect("request");
    stream.shutdown(Shutdown::Write).expect("shutdown");
    // How the session ends does not matter here, only that it does.
    let _ = stream.read_to_end(&mut Vec::new());
}

// WHY: administrators write hooks for the values that rsync gives them.
#[test]
fn the_hooks_learn_the_same_request_from_both_programs() {
    // The text ends with the name that takes it past 1024 bytes.
    let long: Vec<String> = (0..40).map(|n| format!("m/{n:040}")).collect();
    let long: Vec<&str> = long.iter().map(String::as_str).collect();
    let all = "echo \"$RSYNC_REQUEST\"; env | grep ^RSYNC_ARG | sort -V";
    for (option, paths, push) in [
        ("-r", &["m/d/x"][..], false),
        ("-r", &["m/d/x", "m/one"], false),
        ("-r", &["m/"], false),
        ("-r", &["m/o*"], false),
        ("-r", &["m/d/../one"], false),
        ("-rs", &["m/d/x", "m/o*"], false),
        ("-r", &long, false),
        ("-r", &["m/d/"], true),
        ("-r", &[], false),
    ] {
        let mut seen = Vec::new();
        for program in programs() {
            let lab = Lab::new();
            for dir in ["mod/d", "out"] {
                fs::create_dir(lab.path(dir)).expect("mkdir");
                fs::set_permissions(lab.path(dir), Permissions::from_mode(0o777)).expect("chmod");
            }
            for file in ["mod/d/x", "mod/one"] {
                fs::write(lab.path(file), "data").expect("file");
            }
            let lines = format!(
                "use chroot = no\npre-xfer exec = {}\nname converter = {}; {ANSWER_ALL}\n",
                lab.reporting("pre", all),
                lab.reporting("converter", all),
            );
            let server = lab.serve(&program, &lines, &[], devnull());
            if paths.is_empty() {
                request_without_a_path(&server, "--server\0--sender\0-r");
            } else {
                let mut client = lab.client(&oc_rsync_bin());
                client.arg(option);
                if push {
                    client.arg("src/");
                }
                for path in paths {
                    client.arg(format!("rsync://127.0.0.1:{}/{path}", server.port()));
                }
                if !push {
                    client.arg("out/");
                }
                // Some of the names do not exist.
                client.status().expect("client");
            }
            server.finish().expect("session");
            let pre = lab.report("pre").expect("pre-xfer exec");
            let converter = wait_for("the converter", || lab.report("converter"));
            assert_eq!(pre, converter, "{} {paths:?}", program.display());
            seen.push(pre);
        }
        let request = seen[0].lines().next().expect("request");
        if paths.is_empty() {
            assert_eq!(request, "(NONE)");
        } else {
            assert!(paths.join(" ").starts_with(request), "{request}");
        }
        assert!(
            seen.windows(2).all(|pair| pair[0] == pair[1]),
            "{option} {paths:?}: {seen:#?}"
        );
    }
}

/// Pulls `request` and returns the hook's report, the client's exit code, the
/// files it received and the files that are left in the module.
fn old_protocol_pull(
    client: &Path,
    daemon: &Path,
    options: &[&str],
    request: &str,
) -> (String, Option<i32>, Vec<PathBuf>, Vec<PathBuf>) {
    let lab = Lab::new();
    for dir in ["mod/d", "mod/other", "out"] {
        fs::create_dir(lab.path(dir)).expect("mkdir");
        fs::set_permissions(lab.path(dir), Permissions::from_mode(0o777)).expect("chmod");
    }
    for file in ["mod/d/f", "mod/other/g"] {
        fs::write(lab.path(file), "data").expect("file");
    }
    let all = "echo \"$RSYNC_REQUEST\"; env | grep ^RSYNC_ARG | sort -V";
    let lines = format!(
        "use chroot = no\npre-xfer exec = {}\n",
        lab.reporting("pre", all)
    );
    let server = lab.serve(daemon, &lines, &[], devnull());
    let output = lab
        .client(client)
        .arg("-r")
        .args(options)
        .arg(format!("rsync://127.0.0.1:{}/{request}", server.port()))
        .arg("out/")
        .output()
        .expect("client");
    server.finish().expect("session");
    (
        lab.report("pre").expect("pre-xfer exec"),
        output.status.code(),
        files_below(&lab.path("out")),
        files_below(&lab.path("mod")),
    )
}

/// The files below `dir`, as sorted paths relative to it.
fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut open = vec![dir.to_owned()];
    while let Some(next) = open.pop() {
        for entry in fs::read_dir(next).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                open.push(path);
            } else {
                files.push(path.strip_prefix(dir).expect("below").to_owned());
            }
        }
    }
    files.sort();
    files
}

// WHY: below protocol 30 a client with -s names its paths twice. The daemon took
// the second `.` for the module: a client got every file, exit 0, and
// --remove-source-files deleted files that nobody named.
#[test]
fn a_client_with_secluded_arguments_gets_only_what_it_names() {
    let old = [
        UpstreamVersion::V3_0_9,
        UpstreamVersion::V3_1_3,
        UpstreamVersion::V3_5_2,
    ];
    let old = old.into_iter().filter_map(require_upstream_rsync);
    let old: Vec<PathBuf> = old.map(|rsync| rsync.binary().to_owned()).collect();
    let ours = oc_rsync_bin();
    let pulls = old.iter().chain([&ours]).map(|client| (client, false));
    // Our own client cannot remove sources below protocol 30 yet (#9270).
    let moves = old.iter().map(|client| (client, true));
    for (client, remove) in pulls.chain(moves) {
        for protocol in ["--protocol=28", "--protocol=29", "--protocol=30"] {
            for secluded in [None, Some("-s")] {
                let mut options = vec![protocol];
                options.extend(secluded);
                options.extend(remove.then_some("--remove-source-files"));
                let left: &[&str] = if remove {
                    &["other/g"]
                } else {
                    &["d/f", "other/g"]
                };
                let left: Vec<PathBuf> = left.iter().map(PathBuf::from).collect();
                let mut hooks = Vec::new();
                for daemon in programs() {
                    let cell = format!(
                        "{} from {}: {options:?}",
                        client.display(),
                        daemon.display()
                    );
                    let (hook, code, copied, kept) =
                        old_protocol_pull(client, &daemon, &options, "m/d/f");
                    assert_eq!(code, Some(0), "{cell}");
                    assert_eq!(copied, [PathBuf::from("f")], "{cell}");
                    assert_eq!(kept, left, "{cell}");
                    assert_eq!(hook.lines().next(), Some("m/d/f"), "{cell}");
                    hooks.push(hook);
                }
                assert!(
                    hooks.windows(2).all(|pair| pair[0] == pair[1]),
                    "{} {options:?}: {hooks:#?}",
                    client.display()
                );
            }
        }
    }
}

// WHY: the hooks see the words of both lists of a client with -s, and a daemon
// expands the wildcards of each. The transfer takes the second list only.
#[test]
fn a_wildcard_of_a_client_with_secluded_arguments_is_expanded_in_both_lists() {
    // Our own client does not repeat the paths.
    let Some(client) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let options = ["--protocol=29", "-s"];
    let pull = |program: &Path| old_protocol_pull(client.binary(), program, &options, "m/d*/f");
    let seen = with_each(pull);
    for (hook, code, copied, _) in &seen {
        assert_eq!(*code, Some(0), "{hook}");
        assert_eq!(copied, &[PathBuf::from("f")], "{hook}");
        let paths = hook.lines().filter(|line| line.ends_with("=d/f")).count();
        assert_eq!(paths, 2, "{hook}");
    }
    assert!(seen.windows(2).all(|pair| pair[0] == pair[1]), "{seen:#?}");
}

/// Runs `pull` with every program.
fn with_each<T>(pull: impl Fn(&Path) -> T) -> Vec<T> {
    programs().iter().map(|program| pull(program)).collect()
}

/// The values of the `RSYNC_ARG` variables in the output of `env -0`, by number.
///
/// WHY: the shell tools that could do this read their options differently from
/// one system to the next, and then the test judges the tool.
fn arguments(environment: &[u8]) -> Vec<Vec<u8>> {
    let mut found: Vec<(usize, Vec<u8>)> = environment
        .split(|byte| *byte == 0)
        .filter_map(|variable| {
            let variable = variable.strip_prefix(b"RSYNC_ARG")?;
            let equals = variable.iter().position(|byte| *byte == b'=')?;
            let number = std::str::from_utf8(&variable[..equals]).ok()?;
            Some((number.parse().ok()?, variable[equals + 1..].to_vec()))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, value)| value).collect()
}

/// Pulls `request` from a module with the line `rules` and returns what the
/// hook saw, sorted and one to a line, the client's exit code, the files it
/// received and the daemon's messages.
fn wildcard_pull(
    program: &Path,
    rules: &str,
    option: &str,
    request: &str,
) -> (Vec<u8>, Option<i32>, Vec<PathBuf>, Vec<String>) {
    let lab = Lab::new();
    fs::create_dir(lab.path("out")).expect("mkdir");
    for name in ["mod/a", "mod/b"] {
        fs::create_dir_all(lab.path(name).join("d")).expect("mkdir");
        fs::write(lab.path(name).join("d/y"), "data").expect("file");
        fs::write(lab.path(name).join("x"), "data").expect("file");
    }
    for name in [&b"plain"[..], b"a/p\\q", b"a/\xe9"] {
        let path = lab.path("mod").join(OsStr::from_bytes(name));
        fs::write(path, "data").expect("file");
    }
    let hook = lab.reporting("pre", "env -0");
    let lines = format!("use chroot = no\n{rules}pre-xfer exec = {hook}\n");
    let server = lab.serve(program, &lines, &[], devnull());
    let output = lab
        .client(&oc_rsync_bin())
        .arg(option)
        .arg(format!("rsync://127.0.0.1:{}/{request}", server.port()))
        .arg("out/")
        .output()
        .expect("client");
    server.finish().expect("session");
    let mut seen = arguments(&fs::read(lab.path("pre")).expect("pre-xfer exec"));
    seen.sort();
    let mut seen = seen.join(&b'\n');
    seen.push(b'\n');
    let messages = String::from_utf8_lossy(&output.stderr);
    let messages = messages.lines().filter(|line| line.contains("[sender]"));
    let messages = messages.map(str::to_owned).collect();
    let files = files_below(&lab.path("out"));
    (seen, output.status.code(), files, messages)
}

// WHY: a hook decides by the paths it sees. They must be the paths of rsync
// 3.5.2, and the daemon must send neither more nor less than that.
#[test]
fn a_wildcard_gives_the_hook_and_the_client_the_same_paths() {
    for option in ["-r", "-rR"] {
        for request in [
            "m/*",
            "m/*/",
            "m/*/.",
            "m/*/d/",
            "m/*/x",
            "m/./*/x",
            "m/a/*",
            "m/a/./*",
            "m/a/./d/*",
        ] {
            let pulls = with_each(|program| wildcard_pull(program, "", option, request));
            for (hook, code, files, _) in &pulls {
                assert_eq!(*code, Some(0), "{option} {request}: {pulls:?}");
                assert!(!files.is_empty(), "{option} {request}: {pulls:?}");
                if request == "m/a/*" {
                    let name = b"\na/\xe9\n";
                    let found = hook.windows(name.len()).any(|part| part == name);
                    assert!(found, "{pulls:?}");
                }
            }
            assert!(
                pulls.windows(2).all(|pair| pair[0] == pair[1]),
                "{option} {request}: {pulls:?}"
            );
        }
    }
}

// WHY: a wildcard must not find what the module hides: neither its name nor
// what is below it may reach the client, in any spelling of the request.
#[test]
fn a_wildcard_does_not_match_a_hidden_name() {
    let rules = "exclude = /plain /b /a/x\n";
    // `x` is a file, so only the rule for the directory `d` applies.
    let directories = "exclude = x/ d/\n";
    for (rules, request, code, files) in [
        (rules, "m/*", 0, &[&b"a/d/y"[..], b"a/p\\q", b"a/\xe9"][..]),
        (rules, "m/*/*", 0, &[b"d/y", b"p\\q", b"\xe9"]),
        (rules, "m/a/./*", 0, &[b"d/y", b"p\\q", b"\xe9"]),
        (directories, "m/a/*", 0, &[b"p\\q", b"x", b"\xe9"]),
        // Only hidden names match, so the pattern itself is the source.
        (rules, "m/pl*", 23, &[]),
        (rules, "m/b/*", 23, &[]),
        (rules, "m/./b/*", 23, &[]),
        (rules, "m/a/./x*", 23, &[]),
        (directories, "m/a/d*", 23, &[]),
    ] {
        let files: Vec<_> = files.iter().map(|name| OsStr::from_bytes(name)).collect();
        let pulls = with_each(|program| wildcard_pull(program, rules, "-r", request));
        for (hook, seen_code, seen_files, messages) in &pulls {
            assert_eq!(*seen_code, Some(code), "{request}: {pulls:?}");
            assert_eq!(*seen_files, files, "{request}: {pulls:?}");
            assert_eq!(messages.is_empty(), code == 0, "{request}: {pulls:?}");
            if code != 0 {
                let pattern = format!("\n{}\n", &request[2..]);
                let pattern = pattern.as_bytes();
                let kept = hook.windows(pattern.len()).any(|part| part == pattern);
                assert!(kept, "{request}: {pulls:?}");
            }
        }
        assert!(
            pulls
                .windows(2)
                .all(|pair| (&pair[0].0, &pair[0].3) == (&pair[1].0, &pair[1].3)),
            "{request}: {pulls:?}"
        );
    }
}

/// What a push of the files `f` and `g` did.
#[derive(Debug, PartialEq)]
struct Pushed {
    /// The paths that the pre-xfer hook saw, in their order.
    hook: Vec<String>,
    code: Option<i32>,
    /// The files in the module afterwards.
    files: Vec<PathBuf>,
    messages: String,
}

/// Pushes to `request` in a module with the directories `d1`, `e1` and `e2`,
/// the file `f1` and the symlink `l1` to a directory outside. The hook runs
/// `action` in the module after it has seen its arguments.
fn wildcard_push(program: &Path, rules: &str, action: &str, request: &str) -> Pushed {
    let lab = Lab::new();
    fs::write(lab.path("src/g"), "data").expect("source");
    for name in ["mod/d1", "mod/e1", "mod/e2", "outside/sub"] {
        fs::create_dir_all(lab.path(name)).expect("mkdir");
    }
    fs::write(lab.path("mod/f1"), "old").expect("file");
    symlink(lab.path("outside"), lab.path("mod/l1")).expect("symlink");
    let module = lab.path("mod");
    let hook = lab.reporting("pre", &format!("env -0; cd {}; {action}", module.display()));
    let lines = format!("use chroot = no\n{rules}pre-xfer exec = {hook}\n");
    let server = lab.serve(program, &lines, &[], devnull());
    let output = lab
        .client(&oc_rsync_bin())
        .args(["-r", "src/"])
        .arg(format!("rsync://127.0.0.1:{}/{request}", server.port()))
        .output()
        .expect("client");
    server.finish().expect("session");
    let seen = arguments(&fs::read(lab.path("pre")).expect("pre-xfer exec"));
    let outside = files_below(&lab.path("outside"));
    assert!(outside.is_empty(), "{}: {outside:?}", program.display());
    let kept = fs::read_to_string(lab.path("mod/f1")).expect("f1");
    assert_eq!(kept, "old", "{}: {request}", program.display());
    Pushed {
        hook: seen
            .into_iter()
            .skip_while(|argument| argument != b".")
            .skip(1)
            .map(|path| String::from_utf8(path).expect("the paths of a push are UTF-8"))
            .collect(),
        code: output.status.code(),
        files: files_below(&module),
        messages: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The files of the module of [`wildcard_push`], with `f` and `g` in `dir`.
fn module_with(dir: Option<&str>) -> Vec<PathBuf> {
    let mut files = vec![PathBuf::from("f1")];
    files.extend(
        dir.iter()
            .flat_map(|dir| ["f", "g"].map(|name| Path::new(dir).join(name))),
    );
    files.sort();
    files
}

// WHY: the pattern was taken for a name: the files landed in a new directory
// `d*`, with exit code 0, while the hook saw `d1`.
#[test]
fn a_push_writes_to_the_directory_that_a_wildcard_finds() {
    let hidden = "exclude = /d1\n";
    for (rules, request, hook, dir) in [
        ("", "m/d*", "d1", "d1"),
        ("", "m/d*/", "d1/", "d1"),
        ("", "m/./d*", "./d1", "d1"),
        ("", "m/no*", "no*", "no*"),
        (hidden, "m/d*", "d*", "d*"),
    ] {
        for pushed in with_each(|program| wildcard_push(program, rules, "true", request)) {
            assert_eq!(pushed.code, Some(0), "{request}: {pushed:?}");
            assert_eq!(pushed.hook, [hook], "{request}");
            assert_eq!(pushed.files, module_with(Some(dir)), "{request}");
        }
    }
    // Two matches: the first one that the hook sees is the destination.
    for pushed in with_each(|program| wildcard_push(program, "", "true", "m/e*")) {
        assert_eq!(pushed.code, Some(0), "{pushed:?}");
        assert_eq!(pushed.hook.len(), 2, "{pushed:?}");
        assert_eq!(
            pushed.files,
            module_with(Some(&pushed.hook[0])),
            "{pushed:?}"
        );
    }
}

// WHY: a wildcard must not be a way around the checks of the destination.
#[test]
fn a_wildcard_is_refused_like_the_name_it_finds() {
    for (request, name) in [("m/l*", "m/l1"), ("m/l*/sub", "m/l1/sub"), ("m/f*", "m/f1")] {
        for [found, named] in with_each(|program| {
            [request, name].map(|path| wildcard_push(program, "", "true", path))
        }) {
            assert_ne!(found.code, Some(0), "{request}: {found:?}");
            assert_eq!(found.files, module_with(None), "{request}: {found:?}");
            assert_eq!(found, named, "{request}");
        }
    }
    for pushed in with_each(|program| wildcard_push(program, "", "true", "m/l*")) {
        assert_eq!(pushed.code, Some(3), "{pushed:?}");
    }
}

// WHY: a wildcard finds names behind a symlink that leaves the module, and the
// client never spelled that symlink. Whatever is found there must not be sent,
// also beside a path that may be.
#[test]
fn a_wildcard_sends_no_file_from_outside_the_module() {
    for (option, requests, files) in [
        ("-rL", &["l*"][..], &["l0/in"][..]),
        ("-r", &["l*/"], &["in"]),
        ("-r", &["l*/*"], &["in"]),
        ("-r", &["l1/sub/*"], &[]),
        ("-rL", &["s*"], &[]),
        ("-r", &["l0/i*", "l*/secret"], &["in"]),
    ] {
        let files: Vec<_> = files.iter().map(PathBuf::from).collect();
        let hooks = with_each(|program| {
            let lab = Lab::new();
            for name in ["mod/l0", "outside/sub", "out"] {
                fs::create_dir_all(lab.path(name)).expect("mkdir");
            }
            for name in ["mod/l0/in", "outside/secret", "outside/sub/deep"] {
                fs::write(lab.path(name), "data").expect("file");
            }
            symlink(lab.path("outside"), lab.path("mod/l1")).expect("symlink");
            symlink(lab.path("outside/secret"), lab.path("mod/s1")).expect("symlink");
            let list = "env | grep ^RSYNC_ARG | cut -d= -f2- | LC_ALL=C sort";
            let hook = lab.reporting("pre", list);
            let lines = format!("use chroot = no\npre-xfer exec = {hook}\n");
            let server = lab.serve(program, &lines, &[], devnull());
            let port = server.port();
            let output = lab
                .client(&oc_rsync_bin())
                .arg(option)
                .args(
                    requests
                        .iter()
                        .map(|path| format!("rsync://127.0.0.1:{port}/m/{path}")),
                )
                .arg("out/")
                .output()
                .expect("client");
            server.finish().expect("session");
            let label = format!("{} {option} {requests:?}: {output:?}", program.display());
            assert_eq!(output.status.code(), Some(23), "{label}");
            assert_eq!(files_below(&lab.path("out")), files, "{label}");
            lab.report("pre").expect("pre-xfer exec")
        });
        assert!(
            hooks.windows(2).all(|pair| pair[0] == pair[1]),
            "{option} {requests:?}: {hooks:?}"
        );
    }
}

// WHY: a hook allows the paths that it sees. A match that appears after that,
// here through the hook itself, must not be sent or written to.
#[test]
fn a_session_keeps_the_paths_that_the_hook_saw() {
    for pushed in with_each(|program| wildcard_push(program, "", "mkdir q1", "m/q*")) {
        assert_eq!(pushed.hook, ["q*"], "{pushed:?}");
        assert_eq!(pushed.files, module_with(Some("q*")), "{pushed:?}");
    }
    for (code, files) in with_each(|program| {
        let lab = Lab::new();
        fs::create_dir(lab.path("out")).expect("mkdir");
        let hook = format!("echo data > {}", lab.path("mod/q1").display());
        let lines = format!("use chroot = no\npre-xfer exec = {hook}\n");
        let server = lab.serve(program, &lines, &[], devnull());
        let output = lab
            .client(&oc_rsync_bin())
            .arg("-r")
            .arg(format!("rsync://127.0.0.1:{}/m/q*", server.port()))
            .arg("out/")
            .output()
            .expect("client");
        server.finish().expect("session");
        assert!(lab.path("mod/q1").exists(), "{}", program.display());
        (output.status.code(), files_below(&lab.path("out")))
    }) {
        assert_eq!((code, files), (Some(23), Vec::new()));
    }
}

// WHY: the daemon cut spaces off the ends of a path, so a push to `x ` wrote
// into its neighbour `x`, with exit code 0.
#[test]
fn a_name_with_a_space_at_its_end_is_not_its_neighbour() {
    for (request, dir) in [
        ("m/x", "x"),
        ("m/x ", "x "),
        ("m/x?", "x "),
        ("m/ x", " x"),
        ("m/?x", " x"),
    ] {
        for [pull, push] in with_each(|program| {
            [false, true].map(|push| {
                let lab = Lab::new();
                for name in ["x", "x ", " x"] {
                    let path = lab.path("mod").join(name);
                    fs::create_dir(&path).expect("mkdir");
                    fs::write(path.join("old"), "data").expect("file");
                }
                fs::create_dir(lab.path("out")).expect("mkdir");
                let server = lab.serve(program, "use chroot = no\n", &[], devnull());
                let url = format!("rsync://127.0.0.1:{}/{request}", server.port());
                let mut client = lab.client(&oc_rsync_bin());
                client.arg("-r");
                if push {
                    client.args(["src/", &url]);
                } else {
                    client.args([&url, "out/"]);
                }
                expect_success(program, &client.output().expect("client"));
                server.finish().expect("session");
                files_below(&lab.path(if push { "mod" } else { "out" }))
            })
        }) {
            assert_eq!(pull, [Path::new(dir).join("old")], "{request}");
            let mut files: Vec<_> = ["x", "x ", " x"]
                .map(|name| Path::new(name).join("old"))
                .into();
            files.push(Path::new(dir).join("f"));
            files.sort();
            assert_eq!(push, files, "{request}");
        }
    }
}

// WHY: a hook's shell must not get the client's connection or a pipe of another
// hook. What the daemon got from its caller is not meant: like rsync 3.5.2, it
// passes that on. The test sees the shell only, not the process that waits for
// it.
#[test]
fn a_hook_inherits_only_its_own_descriptors() {
    let list = "for fd in /proc/$$/fd/*; do readlink $fd; done";
    let all = &["pre", "converter", "post"][..];
    for program in programs() {
        // The hooks of rsync 3.5.2 that read input are looked at one by one.
        let sessions = if program == oc_rsync_bin() {
            vec![all]
        } else {
            vec![&["pre", "post"][..], &["converter", "post"]]
        };
        for hooks in sessions {
            let lab = Lab::new();
            // The caller hands the daemon this file. Whatever else the test
            // itself was started with, such as the pipes of a CI runner, is in
            // `inherited`.
            fs::write(lab.path("known"), "").expect("file");
            let known = fs::canonicalize(lab.path("known")).expect("known");
            let known = known.to_str().expect("utf-8");
            let inherited = open_descriptors();
            let mut lines = "use chroot = no\n".to_owned();
            for hook in hooks {
                let report = lab.reporting(hook, list);
                match *hook {
                    "pre" => writeln!(lines, "pre-xfer exec = {report}"),
                    "converter" => writeln!(lines, "name converter = {report}; {ANSWER_ALL}"),
                    _ => writeln!(lines, "post-xfer exec = {report}"),
                }
                .expect("a string takes every line");
            }
            let caller = ["sh", "-c", "exec \"$@\" 7<\"$0\"", known];
            let server = lab.serve(&program, &lines, &caller, devnull());
            lab.expect_push(&program, &server);
            server.finish().expect("session");
            for hook in hooks {
                let open = wait_for(hook, || lab.report(hook));
                let (passed_on, own): (Vec<_>, Vec<_>) = open
                    .lines()
                    .filter(|target| !inherited.iter().any(|other| other == target))
                    .partition(|target| *target == known);
                let program = program.display();
                assert_eq!(passed_on, [known], "{program} {hook}: {open}");
                let count = |kind| own.iter().filter(|target| target.starts_with(kind)).count();
                assert_eq!(count("socket:"), 0, "{program} {hook}: {own:?}");
                // Input and answer; post-xfer exec has neither.
                let pipes = if *hook == "post" { 0 } else { 2 };
                assert_eq!(count("pipe:"), pipes, "{program} {hook}: {own:?}");
            }
        }
    }
}

// WHY: if the converter's process kept the pipes of the pre-xfer hook open, the
// hook would wait for the end of its input, or block while it prints, and the
// session would wait for the hook.
#[test]
fn a_pre_xfer_hook_sees_its_pipes_close_next_to_a_name_converter() {
    let lab = Lab::new();
    let pre = lab.reporting("pre", "echo done");
    let lines = format!(
        "pre-xfer exec = cat; head -c 1000000 /dev/zero; {pre}\nname converter = {ANSWER_ALL}\n"
    );
    lab.push_ok(&oc_rsync_bin(), &lines);
    assert_eq!(lab.report("pre").as_deref(), Some("done"));
}

/// Connects as a client that names the module and sends `arguments`, and
/// returns what the daemon says until it closes the connection.
fn raw_session(server: &InetdServer, arguments: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port())).expect("connect");
    let limit = Some(Duration::from_secs(120));
    stream.set_read_timeout(limit).expect("timeout");
    let hello = format!("@RSYNCD: 32.0 sha512 sha256 sha1 md5 md4\nm\n{arguments}");
    stream.write_all(hello.as_bytes()).expect("greeting");
    let mut said = Vec::new();
    stream.read_to_end(&mut said).expect("until the end");
    String::from_utf8_lossy(&said).into_owned()
}

#[test]
fn no_early_hook_runs_when_the_session_ends_before_the_request() {
    for program in programs() {
        let lab = Lab::new();
        fs::remove_dir(lab.path("mod")).expect("rmdir");
        let lines = format!(
            "use chroot = no\npre-xfer exec = {}\nname converter = {}; {ANSWER_ALL}\n\
             post-xfer exec = {}\n",
            lab.reporting("pre", "echo ran"),
            lab.reporting("converter", "echo ran"),
            lab.reporting("post", "echo $RSYNC_RAW_STATUS $RSYNC_EXIT_STATUS"),
        );
        // Every process of the session keeps this pipe as its standard error,
        // so its end tells that all of them are gone.
        let (mut errors, stderr) = io::pipe().expect("pipe");
        let stderr = File::from(OwnedFd::from(stderr));
        let server = lab.serve(&program, &lines, &[], stderr);
        let said = raw_session(&server, "");
        let cell = program.display();
        assert!(said.ends_with("@ERROR: chdir failed\n"), "{cell}: {said}");
        server.finish().expect("session");
        errors.read_to_end(&mut Vec::new()).expect("stderr");
        assert_eq!(lab.report("pre"), None, "{cell}");
        assert_eq!(lab.report("converter"), None, "{cell}");
        assert_eq!(lab.report("post").as_deref(), Some("65280 255"), "{cell}");
    }
}

// WHY: a hook may be an access check, so a session must not go on without it.
#[test]
fn a_session_ends_if_a_hook_cannot_be_started() {
    let id = Command::new("id").arg("-u").output().expect("id");
    if id.stdout == b"0\n" {
        return capability_missing("root has no limit on its processes");
    }
    if require_tool("prlimit").is_none() {
        return;
    }
    for program in programs() {
        for (hook, error) in [
            ("early exec", "early exec preparation failed"),
            ("pre-xfer exec", "pre-xfer exec preparation failed"),
            ("name converter", "name-converter exec preparation failed"),
            ("post-xfer exec", "fork failed"),
        ] {
            let lab = Lab::new();
            let lines = format!(
                "use chroot = no\n{hook} = {}\n",
                lab.reporting("hook", "echo ran")
            );
            let limit = ["prlimit", "--nproc=1"];
            let server = lab.serve(&program, &lines, &limit, devnull());
            let output = lab.push(&program, &server).wait_with_output();
            server.finish().expect("session");
            let output = output.expect("client");
            let said = String::from_utf8_lossy(&output.stderr);
            let cell = format!("{} {hook}: {said}", program.display());
            assert_eq!(output.status.code(), Some(5), "{cell}");
            assert!(said.contains(&format!("@ERROR: {error}\n")), "{cell}");
            assert!(!lab.path("mod/f").exists(), "{cell}");
            assert_eq!(lab.report("hook"), None, "{cell}");
        }
    }
}

// WHY: the arguments are written to a pipe. A client that sends more than the
// pipe holds must not block the session.
#[test]
fn a_hook_gets_more_arguments_than_a_pipe_holds() {
    for program in programs() {
        let lab = Lab::new();
        let names: Vec<String> = (0..900).map(|i| format!("{i:0100}")).collect();
        for name in &names {
            fs::write(lab.path("mod").join(name), "").expect("source");
        }
        let lines = format!(
            "use chroot = no\npre-xfer exec = {}\n",
            lab.reporting("pre", "test -n \"$RSYNC_ARG800\" && echo all")
        );
        let server = lab.serve(&program, &lines, &[], devnull());
        let sources = names
            .iter()
            .map(|name| format!("rsync://127.0.0.1:{}/m/{name}", server.port()));
        let output = lab.client(&program).args(sources).arg("dst/").output();
        expect_success(&program, &output.expect("client"));
        server.finish().expect("session");
        let cell = program.display();
        assert_eq!(lab.report("pre").as_deref(), Some("all"), "{cell}");
        let copied = fs::read_dir(lab.path("dst")).expect("dst").count();
        assert_eq!(copied, names.len(), "{cell}");
    }
}

// WHY: a converter that counts or logs sessions must also see the refused ones.
#[test]
fn a_name_converter_starts_for_a_refused_client() {
    for program in programs() {
        let lab = Lab::new();
        let converter = lab.reporting("converter", "echo $RSYNC_MODULE_NAME");
        let lines = format!(
            "use chroot = no\npre-xfer exec = exit 1\nname converter = {converter}; {ANSWER_ALL}\n"
        );
        let server = lab.serve(&program, &lines, &[], devnull());
        let output = lab.push(&program, &server).wait_with_output();
        let status = output.expect("client").status;
        server.finish().expect("session");
        let cell = program.display();
        assert!(!status.success(), "{cell}");
        assert!(!lab.path("mod/f").exists(), "{cell}");
        let report = wait_for("the converter", || lab.report("converter"));
        assert_eq!(report, "m", "{cell}");
    }
}

// WHY: a converter may have work left, such as writing a cache. The end of its
// input tells it that the session is over; nothing kills it.
#[test]
fn a_name_converter_finishes_after_the_session() {
    for program in programs() {
        let lab = Lab::new();
        let mut gate = lab.gate();
        let last = lab.reporting("converter", "echo done");
        let lines = format!("name converter = {ANSWER_ALL}; {}; {last}\n", gate.wait);
        lab.push_ok(&program, &lines);
        assert_eq!(lab.report("converter"), None, "{}", program.display());
        gate.open();
        let report = wait_for("the converter", || lab.report("converter"));
        assert_eq!(report, "done", "{}", program.display());
    }
}

// WHY: the waiting process must not hold the connection, or a slow hook would
// keep the client waiting.
#[test]
fn the_client_sees_the_end_before_post_xfer_exec_runs() {
    for program in programs() {
        let lab = Lab::new();
        fs::remove_dir(lab.path("mod")).expect("rmdir");
        let mut gate = lab.gate();
        let hook = lab.reporting("post", "echo done");
        let lines = format!("use chroot = no\npost-xfer exec = {}; {hook}\n", gate.wait);
        let server = lab.serve(&program, &lines, &[], devnull());
        raw_session(&server, "");
        assert_eq!(lab.report("post"), None, "{}", program.display());
        gate.open();
        server.finish().expect("session");
        let report = lab.report("post");
        assert_eq!(report.as_deref(), Some("done"), "{}", program.display());
    }
}

// WHY: the process that waits for a name converter lives as long as the
// converter. If it kept the connection, the client would wait for both.
#[test]
fn the_client_sees_the_end_while_a_name_converter_still_runs() {
    let lab = Lab::new();
    let mut gate = lab.gate();
    let last = lab.reporting("converter", "echo done");
    let lines = format!(
        "use chroot = no\npre-xfer exec = exit 1\nname converter = {ANSWER_ALL}; {}; {last}\n",
        gate.wait
    );
    let server = lab.serve(&oc_rsync_bin(), &lines, &[], devnull());
    let said = raw_session(&server, "--server\0--sender\0-r\0.\0m/\0\0");
    assert!(said.contains("pre-xfer exec returned failure"), "{said}");
    assert_eq!(lab.report("converter"), None);
    gate.open();
    let report = wait_for("the converter", || lab.report("converter"));
    assert_eq!(report, "done");
    server.finish().expect("session");
}

// WHY: the hook may release what a pre-xfer hook took, so it must also run
// when the transfer process could not do anything any more.
#[test]
fn post_xfer_exec_runs_after_a_killed_transfer() {
    for program in programs() {
        let lab = Lab::new();
        fs::write(lab.path("src/big"), vec![b'x'; 16 << 20]).expect("source");
        let status = "echo $RSYNC_PID $RSYNC_RAW_STATUS $RSYNC_EXIT_STATUS";
        let lines = format!(
            "use chroot = no\npost-xfer exec = {}\n",
            lab.reporting("post", status)
        );
        let server = lab.serve(&program, &lines, &[], devnull());
        let client = lab.push(&program, &server);
        wait_for("file data", || {
            fs::read_dir(lab.path("mod"))
                .expect("read_dir")
                .filter_map(|entry| entry.ok()?.metadata().ok())
                .find(|meta| meta.len() > 4)
        });
        let [waiting] = server.session_pids()[..] else {
            panic!("{}: not one session", program.display())
        };
        let transfer = child_of(waiting).expect("the transfer process");
        let sent = Command::new("kill")
            .args(["-KILL", &transfer.to_string()])
            .status();
        assert!(sent.expect("kill").success());
        let output = client.wait_with_output().expect("client");
        assert!(!output.status.success(), "{}", program.display());
        server.finish().expect("session");
        let report = lab.report("post").expect("post-xfer exec");
        assert_eq!(report, format!("{waiting} 9 -1"), "{}", program.display());
    }
}

/// Pushes to a daemon behind a remote shell. Returns the daemon's exit status
/// and what the user sees.
fn remote_shell_push(lab: &Lab, program: &Path, lines: &str) -> (String, String) {
    let config = lab.config(&format!("use chroot = no\n{lines}"));
    let (shell, status) = (lab.path("rsh"), lab.path("status"));
    let text = format!(
        "#!/bin/sh\nshift\n$*\nstatus=$?\necho $status > {}\nexit $status\n",
        status.display()
    );
    fs::write(&shell, text).expect("shell");
    fs::set_permissions(&shell, Permissions::from_mode(0o755)).expect("chmod");
    let output = lab
        .client(program)
        .args(["-rt", "src/", "h::m/"])
        .arg(format!("--rsh={}", shell.display()))
        .arg(format!(
            "--rsync-path={} --config={}",
            program.display(),
            config.display()
        ))
        .env("RSYNC_BAD", "$(id)")
        .output();
    let seen = output.expect("client").stderr;
    let status = wait_for("the server's status", || {
        fs::read_to_string(&status)
            .ok()
            .filter(|text| !text.is_empty())
    });
    let seen = String::from_utf8_lossy(&seen).into_owned();
    (status.trim().to_owned(), seen)
}

#[test]
fn a_remote_shell_shows_what_a_hook_writes_to_its_standard_error() {
    for program in programs() {
        for hook in [
            "early exec",
            "pre-xfer exec",
            "post-xfer exec",
            "name converter",
        ] {
            let lab = Lab::new();
            let lines = format!("{hook} = echo from the hook >&2; {ANSWER_ALL}\n");
            let (status, seen) = remote_shell_push(&lab, &program, &lines);
            let cell = format!("{} {hook}: {seen}", program.display());
            assert_eq!(status, "0", "{cell}");
            assert!(seen.contains("from the hook\n"), "{cell}");
        }
    }
}

// WHY: under inetd or a remote shell the caller sees the exit status of the
// waiting process. It must tell how the transfer ended, not the hook. The hook
// text of the last two rows is refused, before and after the fork.
#[test]
fn the_server_exits_with_the_status_of_the_transfer() {
    let bad = "pre-xfer exec = echo %RSYNC_BAD%\n";
    let early = format!("early exec = true\n{bad}");
    let rows = [
        ("", "", false, "0", Some("0 0")),
        ("", "; exit 3", false, "0", Some("0 0")),
        ("", "", true, "23", Some("5888 23")),
        (bad, "", false, "4", None),
        (&early, "", false, "4", Some("1024 4")),
    ];
    for program in programs() {
        for (before, after, blocked, status, report) in rows {
            let lab = Lab::new();
            if blocked {
                // A directory with an entry in the way of the file.
                fs::create_dir(lab.path("mod/f")).expect("mkdir");
                fs::write(lab.path("mod/f/x"), "").expect("entry");
            }
            let hook = lab.reporting("post", "echo $RSYNC_RAW_STATUS $RSYNC_EXIT_STATUS");
            let lines = format!("{before}post-xfer exec = {hook}{after}\n");
            let cell = format!("{} {lines}", program.display());
            let (server, _) = remote_shell_push(&lab, &program, &lines);
            assert_eq!(server, status, "{cell}");
            assert_eq!(lab.report("post").as_deref(), report, "{cell}");
        }
    }
}
