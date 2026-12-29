//! An anchored module exclude guards its path in both directions.
//!
//! upstream: clientserver.c:973-992 parses a module's `exclude` and `filter`
//! directives with `XFLG_ABS_IF_SLASH`, so `/a1` and `/d/a1` become
//! absolute-path rules. rule_matches() tests such a rule against
//! `curr_dir + module_dirlen + 1` joined to the name (exclude.c:1022-1027),
//! which anchors it at the module root.
//!
//! - Push: the receiving daemon refuses the name with
//!   `ERROR: daemon refused to receive file "<name>"` as FERROR_XFER
//!   (generator.c:2040-2053), keeps the module's copy, and the run exits 23.
//! - Pull: an operand the module hides fails the sender's `is_excluded()`
//!   check with `errno = ENOENT` (flist.c:3030-3039, exclude.c:1111-1115), so
//!   the client sees `link_stat "<name>" (in <module>) failed` and exits 23.
//!   An operand below a hidden directory fails at that directory: without
//!   `--relative` the sender cannot enter it (`change_dir "<dir>" (in
//!   <module>) failed`, flist.c:678-683, :703-706), and under `--relative` a
//!   hidden parent hides the name (`path_is_daemon_excluded(fbuf, 1)`,
//!   flist.c:3032). Nothing below a hidden directory reaches the client.
//!
//! Every cell runs the same transfer against a rsync 3.5.2 daemon and an oc
//! daemon, over TCP and over a remote shell, and compares the exit code, the
//! client's stderr and the final tree. The unanchored `exclude = a1` is the
//! control. Without the oracle the cells drive oc's own client and check the
//! expected outcome alone.

#![cfg(unix)]

use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use test_support::inetd_server::{InetdCommand, InetdServer};
use test_support::{
    Deadlined, UpstreamVersion, bind_test_listener, require_upstream_rsync, run_deadlined,
};

const BUDGET: Duration = Duration::from_secs(30);
const MODULE: &str = "m";
const NAMES: [&str; 3] = ["a1", "d/a1", "keep"];

/// A module rule and the names it hides, relative to the module root.
struct Rule {
    directive: &'static str,
    hides: &'static [&'static str],
}

const RULES: [Rule; 4] = [
    Rule {
        directive: "exclude = /a1",
        hides: &["a1"],
    },
    Rule {
        directive: "filter = - /a1",
        hides: &["a1"],
    },
    Rule {
        directive: "exclude = /d/a1",
        hides: &["d/a1"],
    },
    Rule {
        directive: "exclude = a1",
        hides: &["a1", "d/a1"],
    },
];

#[derive(Clone, Copy, Debug)]
enum Transport {
    Tcp,
    RemoteShell,
}

const TRANSPORTS: [Transport; 2] = [Transport::Tcp, Transport::RemoteShell];

#[derive(Clone, Copy, Debug)]
enum Op {
    Push,
    /// Push into `mod/blink/`, an in-module symlink to `d/`.
    PushThroughAlias,
    /// Push into `mod/out/`, an in-module symlink to a directory outside
    /// the module.
    PushThroughEscape,
    PullAll,
    PullOperand(&'static str),
    /// Pull `operand` with extra client arguments. With `--list-only` no
    /// destination is given.
    PullWith(&'static [&'static str], &'static str),
    /// As [`Op::PullWith`], into a destination that holds every name. `d` has
    /// mode 0750 in the module and 0755 in the destination.
    PullOverOld(&'static [&'static str], &'static str),
    /// Pull the module root with extra client arguments and a client-side
    /// `--files-from` list holding these lines.
    PullFilesFrom(&'static [&'static str], &'static [&'static str]),
    /// As [`Op::PullFilesFrom`], into a destination that holds every name.
    PullFilesFromOverOld(&'static [&'static str], &'static [&'static str]),
    /// As [`Op::PullFilesFromOverOld`], from `mod/alias/` (`alias -> .`) in a
    /// module that has no `d/a1`.
    PullGoneThroughAlias(&'static [&'static str], &'static [&'static str]),
    /// Pull this directory of the module with extra client arguments and a
    /// client-side `--files-from` list holding these lines.
    PullFilesFromBase(
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
    ),
    /// Pull `mod/ok` and then `operand` with extra client arguments, into a
    /// destination that already holds `ok/old`.
    PullAfterVisibleDir(&'static [&'static str], &'static str),
    /// Pull `operand` from a module where `d` is a regular file.
    PullBelowFile(&'static str),
    /// Pull `operand` from a module with the symlink `alias -> d`.
    PullThroughAlias(&'static str),
    /// Pull `operand` with extra client arguments from a module whose `path`
    /// is `/`. `{tree}` stands for the module of the other cells, without its
    /// leading slash, in the operand and in the directive.
    PullFromRootModule(&'static [&'static str], &'static str),
}

impl Op {
    fn is_pull(self) -> bool {
        matches!(
            self,
            Self::PullAll
                | Self::PullOperand(_)
                | Self::PullWith(..)
                | Self::PullOverOld(..)
                | Self::PullFilesFrom(..)
                | Self::PullFilesFromOverOld(..)
                | Self::PullGoneThroughAlias(..)
                | Self::PullFilesFromBase(..)
                | Self::PullAfterVisibleDir(..)
                | Self::PullBelowFile(_)
                | Self::PullThroughAlias(_)
                | Self::PullFromRootModule(..)
        )
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::PullWith(args, _)
            | Self::PullOverOld(args, _)
            | Self::PullAfterVisibleDir(args, _)
            | Self::PullFilesFrom(args, _)
            | Self::PullFilesFromOverOld(args, _)
            | Self::PullGoneThroughAlias(args, _)
            | Self::PullFilesFromBase(_, args, _)
            | Self::PullFromRootModule(args, _) => args,
            _ => &[],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: Option<i32>,
    stderr: Vec<String>,
    /// `name=content` for each of [`NAMES`] in the module (push) or in the
    /// destination (pull), `-` when absent, then whether directory `d` exists.
    /// [`Op::PullAfterVisibleDir`] adds the names below `ok`, and
    /// [`Op::PullOverOld`] the mode of `d`.
    tree: Vec<String>,
    /// The names a `--list-only` run printed, in order.
    listed: Vec<String>,
}

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn seed(dir: &Path, content: &str) {
    for name in NAMES {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("{content}\n")).unwrap();
    }
}

fn tree(dir: &Path) -> Vec<String> {
    NAMES
        .iter()
        .map(|name| {
            let content = fs::read_to_string(dir.join(name)).unwrap_or_else(|_| "-".into());
            format!("{name}={}", content.trim_end())
        })
        .chain([format!("d/={}", dir.join("d").is_dir())])
        .collect()
}

/// The last field of each `--list-only` line: the listed name.
fn listed(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().last())
        .map(str::to_owned)
        .collect()
}

/// The client's stderr with the run's tree replaced and the socket teardown
/// line dropped. After the code-23 trailer a 3.5.2 client may report
/// `[Receiver] read error` or `write error` depending on whether the daemon
/// has already closed, which varies between runs.
fn normalise(stderr: &[u8], root: &Path) -> Vec<String> {
    let root = root.display().to_string();
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| {
            !line.starts_with("rsync: [Receiver] read error:")
                && !line.starts_with("rsync: [Receiver] write error:")
        })
        .map(|line| line.replace(&root, "<tree>"))
        .filter(|line| !line.is_empty())
        .collect()
}

/// Runs `op` with `client` against `daemon` serving a module with `directive`.
fn transfer(
    client: &Path,
    daemon: &Path,
    directive: &str,
    transport: Transport,
    op: Op,
) -> Outcome {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let module = root.join("mod");
    let src = root.join("src");
    let dst = root.join("dst");
    seed(&module, "OLD");
    match op {
        Op::Push => seed(&src, "NEWER"),
        Op::PushThroughAlias => {
            seed(&src, "NEWER");
            std::os::unix::fs::symlink("d/", module.join("blink")).unwrap();
        }
        Op::PushThroughEscape => {
            seed(&src, "NEWER");
            seed(&root.join("outside"), "OLD");
            std::os::unix::fs::symlink(root.join("outside"), module.join("out")).unwrap();
        }
        Op::PullAll | Op::PullOperand(_) | Op::PullWith(..) | Op::PullFromRootModule(..) => {
            fs::create_dir_all(&dst).unwrap();
        }
        Op::PullOverOld(..) => {
            seed(&dst, "KEPT");
            for (dir, mode) in [(&module, 0o750), (&dst, 0o755)] {
                fs::set_permissions(dir.join("d"), fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        Op::PullAfterVisibleDir(..) => {
            for (dir, name) in [(&module, "new"), (&dst, "old")] {
                fs::create_dir_all(dir.join("ok")).unwrap();
                fs::write(dir.join("ok").join(name), "OLD\n").unwrap();
            }
        }
        Op::PullBelowFile(_) => {
            fs::remove_dir_all(module.join("d")).unwrap();
            fs::write(module.join("d"), "OLD\n").unwrap();
            fs::create_dir_all(&dst).unwrap();
        }
        Op::PullThroughAlias(_) => {
            std::os::unix::fs::symlink("d", module.join("alias")).unwrap();
            fs::create_dir_all(&dst).unwrap();
        }
        Op::PullFilesFrom(_, lines)
        | Op::PullFilesFromOverOld(_, lines)
        | Op::PullGoneThroughAlias(_, lines)
        | Op::PullFilesFromBase(_, _, lines) => {
            fs::create_dir_all(&dst).unwrap();
            if let Op::PullFilesFromOverOld(..) | Op::PullGoneThroughAlias(..) = op {
                seed(&dst, "KEPT");
            }
            if matches!(op, Op::PullGoneThroughAlias(..)) {
                fs::remove_file(module.join("d/a1")).unwrap();
                std::os::unix::fs::symlink(".", module.join("alias")).unwrap();
            }
            fs::write(root.join("list"), lines.join("\n") + "\n").unwrap();
        }
    }
    let below_root = module.display().to_string();
    let below_root = below_root.trim_start_matches('/');
    let served = match op {
        Op::PullFromRootModule(..) => Path::new("/"),
        _ => module.as_path(),
    };
    let directive = directive.replace("{tree}", below_root);
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "use chroot = false\npid file = {pid}\nlock file = {lock}\n[{MODULE}]\n    \
             path = {module}\n    read only = false\n    {directive}\n",
            pid = root.join("rsyncd.pid").display(),
            lock = root.join("rsyncd.lock").display(),
            module = served.display(),
        ),
    )
    .unwrap();

    let path = match op {
        Op::Push | Op::PullAll | Op::PullFilesFrom(..) | Op::PullFilesFromOverOld(..) => {
            String::new()
        }
        Op::PushThroughAlias => "blink/".to_owned(),
        Op::PushThroughEscape => "out/".to_owned(),
        Op::PullGoneThroughAlias(..) => "alias/".to_owned(),
        Op::PullFilesFromBase(base, ..) => base.to_owned(),
        Op::PullOperand(name)
        | Op::PullWith(_, name)
        | Op::PullOverOld(_, name)
        | Op::PullAfterVisibleDir(_, name)
        | Op::PullBelowFile(name)
        | Op::PullThroughAlias(name) => name.to_owned(),
        Op::PullFromRootModule(_, name) => name.replace("{tree}", below_root),
    };
    let mut command = Command::new(client);
    command.arg("-r").args(op.args());
    if let Op::PullFilesFrom(..)
    | Op::PullFilesFromOverOld(..)
    | Op::PullGoneThroughAlias(..)
    | Op::PullFilesFromBase(..) = op
    {
        command.arg(format!("--files-from={}", root.join("list").display()));
    }
    let mut server = None;
    let remote = match transport {
        Transport::Tcp => {
            let listener = bind_test_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .expect("bind daemon");
            let inetd = InetdCommand::discarding_stderr(daemon)
                .expect("open /dev/null")
                .arg("--config")
                .arg(&config);
            let process = InetdServer::start(listener, inetd).expect("spawn daemon");
            let url = format!("rsync://127.0.0.1:{}/{MODULE}/", process.port());
            server = Some(process);
            url
        }
        Transport::RemoteShell => {
            let stub = root.join("rsh");
            fs::write(&stub, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").unwrap();
            // The shell reads the script. Executing it could fail with "text file
            // busy": another cell may be forking while it is open for writing.
            command
                .arg(format!("--rsh=sh {}", stub.display()))
                .arg(format!(
                    "--rsync-path={} --config={}",
                    daemon.display(),
                    config.display()
                ));
            format!("host::{MODULE}/")
        }
    };
    if matches!(op, Op::PullAfterVisibleDir(..)) {
        command.arg(format!("{remote}ok"));
    }
    let remote = remote + &path;
    if !op.is_pull() {
        command.arg(format!("{}/", src.display())).arg(remote);
    } else if op.args().contains(&"--list-only") {
        command.arg(remote);
    } else {
        command.arg(remote).arg(format!("{}/", dst.display()));
    }
    let (status, stdout, stderr) = match run_deadlined(&mut command, BUDGET).unwrap() {
        Deadlined::Finished {
            status,
            stdout,
            stderr,
        } => (status.code(), stdout, stderr),
        Deadlined::Expired { budget, stderr, .. } => panic!(
            "TIMEOUT: {op:?} {directive} over {transport:?} against {} after {budget:?}: {}",
            daemon.display(),
            String::from_utf8_lossy(&stderr)
        ),
    };
    if let Some(process) = server {
        process.finish().expect("finish daemon");
    }
    let outside = root.join("outside");
    let mut tree = tree(match op {
        Op::PushThroughEscape => &outside,
        Op::Push | Op::PushThroughAlias => &module,
        _ => &dst,
    });
    if matches!(op, Op::PullAfterVisibleDir(..)) {
        tree.extend(["new", "old"].map(|name| {
            let exists = dst.join("ok").join(name).exists();
            format!("ok/{name}={exists}")
        }));
    }
    if matches!(op, Op::PullOverOld(..)) {
        let mode = fs::metadata(dst.join("d")).unwrap().permissions().mode() & 0o777;
        tree.push(format!("d mode={mode:o}"));
    }
    Outcome {
        status,
        stderr: normalise(&stderr, &root),
        tree,
        listed: listed(&stdout),
    }
}

/// `strerror(ENOENT)` as this platform's C library spells it.
fn enoent_text() -> String {
    let text = io::Error::from_raw_os_error(2).to_string();
    text.split(" (os error").next().unwrap_or(&text).to_owned()
}

/// Runs `op` against an oc daemon serving `directive` over every transport,
/// compares each outcome with a rsync 3.5.2 daemon's when the oracle is
/// present, and checks it with `expect`.
fn each_transport(directive: &str, op: Op, expect: impl Fn(&Outcome)) {
    let oracle = require_upstream_rsync(UpstreamVersion::V3_5_2).map(|u| u.binary().to_path_buf());
    let client = oracle.clone().unwrap_or_else(oc_rsync);
    for transport in TRANSPORTS {
        let actual = transfer(&client, &oc_rsync(), directive, transport, op);
        if let Some(upstream) = &oracle {
            let expected = transfer(&client, upstream, directive, transport, op);
            assert_eq!(
                actual, expected,
                "oc daemon vs rsync 3.5.2 daemon: {op:?} with `{directive}` over {transport:?}"
            );
        }
        expect(&actual);
    }
}

/// Runs `check` for every cell, a few of them at the same time: a run over TCP
/// that ends early spends seconds waiting for the daemon to close.
fn at_once<T>(cells: impl Iterator<Item = T> + Send, check: impl Fn(T) + Sync) {
    const WORKERS: usize = 8;
    let cells = Mutex::new(cells);
    let next = || cells.lock().unwrap().next();
    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                while let Some(cell) = next() {
                    check(cell);
                }
            });
        }
    });
}

/// Runs `op` for every rule and transport, against the oracle when present,
/// and checks the outcome with `expect`.
fn each_cell(op: Op, expect: impl Fn(&Rule, &Outcome)) {
    for rule in &RULES {
        each_transport(rule.directive, op, |outcome| expect(rule, outcome));
    }
}

/// A push may not overwrite what the module hides: each hidden name is
/// refused out loud, keeps the module's copy, and the run exits 23.
#[test]
fn push_of_a_hidden_name_is_refused() {
    each_cell(Op::Push, |rule, outcome| {
        let context = format!("push with `{}`: {outcome:#?}", rule.directive);
        assert_eq!(outcome.status, Some(23), "{context}");
        for name in NAMES {
            let refusal = format!(r#"ERROR: daemon refused to receive file "{name}""#);
            let hidden = rule.hides.contains(&name);
            assert_eq!(outcome.stderr.contains(&refusal), hidden, "{context}");
            let kept = if hidden { "OLD" } else { "NEWER" };
            assert!(
                outcome.tree.contains(&format!("{name}={kept}")),
                "{context}"
            );
        }
    });
}

/// Naming a hidden file as a pull operand fails like a missing one; naming a
/// visible one transfers it.
#[test]
fn pull_of_a_hidden_operand_fails_like_a_missing_file() {
    for operand in ["a1", "d/a1"] {
        each_cell(Op::PullOperand(operand), |rule, outcome| {
            let context = format!("pull of {operand} with `{}`: {outcome:#?}", rule.directive);
            // upstream: flist.c:3038 reports full_fname(), which renders the
            // operand's directory from the module root (util1.c:1504).
            let shown = if operand.contains('/') {
                format!("/{operand}")
            } else {
                operand.to_owned()
            };
            let link_stat = format!(
                r#"rsync: [sender] link_stat "{shown}" (in {MODULE}) failed: {} (2)"#,
                enoent_text()
            );
            let hidden = rule.hides.contains(&operand);
            assert_eq!(outcome.stderr.contains(&link_stat), hidden, "{context}");
            assert_eq!(
                outcome.status,
                Some(if hidden { 23 } else { 0 }),
                "{context}"
            );
            let basename = operand.rsplit('/').next().unwrap();
            let pulled = format!("{basename}={}", if hidden { "-" } else { "OLD" });
            assert!(outcome.tree.contains(&pulled), "{context}");
        });
    }
}

/// A whole-module pull leaves the hidden names out and is a clean exit 0.
#[test]
fn pull_of_the_module_omits_hidden_names_silently() {
    each_cell(Op::PullAll, |rule, outcome| {
        let context = format!("module pull with `{}`: {outcome:#?}", rule.directive);
        assert_eq!(outcome.status, Some(0), "{context}");
        assert!(outcome.stderr.is_empty(), "{context}");
        for name in NAMES {
            let content = if rule.hides.contains(&name) {
                "-"
            } else {
                "OLD"
            };
            assert!(
                outcome.tree.contains(&format!("{name}={content}")),
                "{context}"
            );
        }
    });
}

/// A push into an in-module symlink is judged by the alias path, not the
/// target. upstream: util1.c change_dir() appends the spelled destination to
/// `curr_dir`, so pushing to `mod/blink/` (`blink -> d/`) names `blink/a1`,
/// which `/d/a1` does not match, and rsync 3.5.2 writes `d/a1` through the
/// link. The unanchored control `a1` still refuses it by basename.
#[test]
fn push_through_an_in_module_symlink_is_judged_by_the_alias_name() {
    each_cell(Op::PushThroughAlias, |rule, outcome| {
        let context = format!("alias push with `{}`: {outcome:#?}", rule.directive);
        let unanchored = !rule.directive.contains('/');
        assert_eq!(
            outcome.status,
            Some(if unanchored { 23 } else { 0 }),
            "{context}"
        );
        let landed = if unanchored { "OLD" } else { "NEWER" };
        assert!(
            outcome.tree.contains(&format!("d/a1={landed}")),
            "{context}"
        );
        assert!(outcome.tree.contains(&"a1=OLD".to_owned()), "{context}");
        assert!(outcome.tree.contains(&"keep=OLD".to_owned()), "{context}");
    });
}

/// An in-module symlink that leaves the module is never written through,
/// whatever the module's rules say. This pins the confinement the daemon had
/// before the alias change: the push fails and the outside tree keeps its
/// content. rsync 3.5.2 also refuses (change_dir#1 ... Too many levels of
/// symbolic links, exit 3); oc's exit code and text for this refusal differ
/// and are tracked separately, so only the outcome is compared here.
#[test]
fn push_through_a_symlink_leaving_the_module_is_refused() {
    let client = require_upstream_rsync(UpstreamVersion::V3_5_2)
        .map_or_else(oc_rsync, |u| u.binary().to_path_buf());
    for rule in &RULES {
        for transport in TRANSPORTS {
            let outcome = transfer(
                &client,
                &oc_rsync(),
                rule.directive,
                transport,
                Op::PushThroughEscape,
            );
            let context = format!(
                "escape push with `{}` over {transport:?}: {outcome:#?}",
                rule.directive
            );
            assert_ne!(outcome.status, Some(0), "{context}");
            for name in NAMES {
                assert!(outcome.tree.contains(&format!("{name}=OLD")), "{context}");
            }
        }
    }
}

/// The directives for the directory cells: an anchored rule, its unanchored
/// control, and an include for a name below. All hide `d`, so all must hide
/// everything below it: a hidden parent decides before the include is asked.
const DIR_RULES: [&str; 3] = [
    "exclude = /d",
    "exclude = d",
    "include = /d/a1\n    exclude = /d",
];

fn sender_line(call: &str, name: &str) -> String {
    format!(
        r#"rsync: [sender] {call} "{name}" (in {MODULE}) failed: {} (2)"#,
        enoent_text()
    )
}

/// Checks that a pull refused at `line` sent nothing below the hidden `d`:
/// no file content, no `d` directory and no listed name. Hidden content must
/// never reach the client, whichever way the operand reaches it.
fn assert_refused_without_content(outcome: &Outcome, line: &str, context: &str) {
    assert_eq!(outcome.status, Some(23), "{context}");
    assert!(
        outcome.stderr.iter().any(|l| l == line),
        "missing `{line}`: {context}"
    );
    for entry in &outcome.tree {
        assert!(
            entry.ends_with("=-") || entry == "d/=false" || entry == "keep=OLD",
            "hidden content reached the client ({entry}): {context}"
        );
    }
    assert!(
        outcome.listed.iter().all(|name| name == "keep"),
        "a hidden name was listed: {context}"
    );
}

/// An operand at or below a hidden directory is refused at that directory.
/// Without `--relative` the sender names the directory it cannot enter
/// (`change_dir`); a dot-dir operand (`d/`, `d/.`) is its own directory, so
/// the rule judges it as one. Under `--relative` the directory before a `/./`
/// is entered the same way, and the rest - parents included - is judged as
/// the name (`link_stat`), so `-R mod/d/` and `-R mod/d/.` fail on `d`.
///
/// upstream: flist.c:3004-3015 change_pathname() -> path_is_daemon_excluded(
/// dir, 0) (flist.c:678-683, :703-706); flist.c:3030-3040 link_stat with
/// path_is_daemon_excluded(fbuf, 1) under --relative.
#[test]
fn pull_at_or_below_a_hidden_directory_fails_at_the_directory() {
    const CELLS: [(&[&str], &str, &str, &str); 13] = [
        (&[], "d/a1", "change_dir", "d"),
        (&[], "d//a1", "change_dir", "d"),
        (&[], "d/", "change_dir", "d"),
        (&[], "d/.", "change_dir", "d"),
        (&[], "d/./a1", "change_dir", "d"),
        (&["-R"], "d/a1", "link_stat", "d/a1"),
        (&["-R"], "d/", "link_stat", "d"),
        (&["-R"], "d/.", "link_stat", "d"),
        (&["-R"], "d/./", "change_dir", "d"),
        (&["-R"], "d/./a1", "change_dir", "d"),
        (&["--list-only"], "d/", "change_dir", "d"),
        (&["--list-only"], "d/a1", "change_dir", "d"),
        (&["--list-only", "-R"], "d/a1", "link_stat", "d/a1"),
    ];
    let cells = DIR_RULES
        .into_iter()
        .flat_map(|directive| CELLS.map(|cell| (directive, cell)));
    at_once(cells, |(directive, (args, operand, call, name))| {
        let op = Op::PullWith(args, operand);
        each_transport(directive, op, |outcome| {
            let context = format!("{op:?} with `{directive}`: {outcome:#?}");
            assert_refused_without_content(outcome, &sender_line(call, name), &context);
        });
    });
}

/// A `--files-from` line below a hidden directory is refused like the same
/// operand on the command line, the visible line still transfers, and under
/// `--relative` the refused line implies no parent directory either.
///
/// upstream: flist.c:3004-3040 run before send_implied_dirs()
/// (flist.c:3069-3084), so a refused name contributes nothing to the file list.
#[test]
fn files_from_line_below_a_hidden_directory_is_refused() {
    type Cell = (
        &'static [&'static str],
        &'static [&'static str],
        &'static str,
        &'static str,
    );
    const CELLS: [Cell; 3] = [
        (&[], &["d/a1", "keep"], "link_stat", "d/a1"),
        (&[], &["d/none", "keep"], "link_stat", "d/none"),
        (&["--no-relative"], &["d/a1", "keep"], "change_dir", "d"),
    ];
    for directive in DIR_RULES {
        for (args, lines, call, name) in CELLS {
            let op = Op::PullFilesFrom(args, lines);
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_refused_without_content(outcome, &sender_line(call, name), &context);
                assert!(
                    outcome.tree.contains(&"keep=OLD".to_owned()),
                    "the visible line must still transfer: {context}"
                );
            });
        }
    }
}

/// A hidden `d` that is not a directory at all still fails as a missing
/// directory: the module rule is consulted before the sender enters `d`, so
/// the real `Not a directory` never reaches the client.
///
/// upstream: flist.c:678-683 change_pathname() refuses a daemon-excluded
/// directory with ENOENT before its chdir(), so a hidden `d` that is a file
/// never reports its real `Not a directory`. `d/` and `d/.` are split to
/// `d` + `.` (flist.c:2938-2949) and reach the same refusal; rsync 3.5.2
/// prints the ENOENT line for all three spellings under both rules.
#[test]
fn hidden_directory_that_is_a_file_fails_as_missing() {
    for directive in DIR_RULES {
        for operand in ["d/a1", "d/", "d/."] {
            let op = Op::PullBelowFile(operand);
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_refused_without_content(outcome, &sender_line("change_dir", "d"), &context);
            });
        }
    }
}

/// A hidden directory named as the base of a `--files-from` list gets the
/// answer of a missing one: the run ends before any line is looked at, so the
/// client cannot tell the two apart. The list must not be a way around the
/// rule, so these cells check oc's result alone.
///
/// upstream: flist.c:2876-2880 - `change_dir(argv[0])`, `RERR_FILESELECT`
#[test]
fn files_from_a_hidden_base_answers_like_a_missing_one() {
    const CELLS: [(&[&str], &[&str]); 7] = [
        (&[], &["a1"]),
        (&["--no-relative"], &["a1"]),
        (&["--ignore-missing-args"], &["a1"]),
        (&["--delete-missing-args"], &["a1"]),
        (&[], &["."]),
        (&["--no-relative"], &["."]),
        (&["--no-relative"], &["s/a1"]),
    ];
    let client = require_upstream_rsync(UpstreamVersion::V3_5_2)
        .map_or_else(oc_rsync, |u| u.binary().to_path_buf());
    let cells = [
        "exclude = /d",
        "exclude = d",
        "exclude = /d/",
        "exclude = /d/***",
    ]
    .into_iter()
    .flat_map(|directive| CELLS.map(|cell| (directive, cell)));
    at_once(cells, |(directive, (args, lines))| {
        for transport in TRANSPORTS {
            let run = |base| {
                let op = Op::PullFilesFromBase(base, args, lines);
                transfer(&client, &oc_rsync(), directive, transport, op)
            };
            let hidden = run("d");
            let mut missing = run("n");
            for line in &mut missing.stderr {
                *line = line.replace(r#""n""#, r#""d""#);
            }
            let context = format!("{args:?} {lines:?} with `{directive}` over {transport:?}");
            assert_eq!(hidden, missing, "{context}");
            assert_eq!(hidden.status, Some(3), "{context}: {hidden:#?}");
            // The error that ends a daemon's run has the program's own name in
            // front. rsync's is `rsync`.
            let refusal = format!("oc-{}", sender_line("change_dir", "d"));
            assert!(hidden.stderr.contains(&refusal), "{context}: {hidden:#?}");
        }
    });
}

/// The message for a refused line names its directory below the directory of the
/// list, as rsync does, or a user looks for it in the wrong place.
///
/// upstream: flist.c send_file_list() enters the list's directory before it
/// takes `orig_dir`, and full_fname() puts that in front of the line.
#[test]
fn files_from_line_is_reported_below_the_directory_of_the_list() {
    let op = Op::PullFilesFromBase("d", &["--no-relative"], &["s/a1"]);
    each_transport("exclude = /d/s", op, |outcome| {
        let context = format!("{op:?}: {outcome:#?}");
        assert_refused_without_content(outcome, &sender_line("change_dir", "/d/s"), &context);
    });
}

/// The line `d/.` is read as `d/`, so a hidden `d` is a missing name that
/// `--ignore-missing-args` and `--delete-missing-args` accept.
///
/// upstream: flist.c:2970-2984 drops the trailing dot and keeps
/// `SLASH_ENDING_NAME`, which is not exempt at :3031.
#[test]
fn files_from_line_with_a_trailing_dot_is_a_missing_name_when_hidden() {
    for directive in DIR_RULES {
        for op in [
            Op::PullFilesFrom(&["--ignore-missing-args"], &["d/.", "keep"]),
            Op::PullFilesFrom(&["--ignore-missing-args"], &["d/", "keep"]),
            Op::PullFilesFrom(&["--delete-missing-args"], &["d/.", "keep"]),
            Op::PullFilesFrom(&["--delete-missing-args"], &["d/", "keep"]),
        ] {
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_eq!(outcome.status, Some(0), "{context}");
                assert_eq!(outcome.tree, ["a1=-", "d/a1=-", "keep=OLD", "d/=false"]);
            });
        }
    }
}

/// Under `--delete-missing-args` a hidden line below a directory does not
/// abort the transfer. Sent without its hidden parent, it would (exit 4).
///
/// upstream: flist.c:3069-3080 (a missing name goes out with its parents).
#[test]
fn delete_missing_args_line_that_is_hidden_does_not_abort() {
    for directive in ["exclude = /d/a1", "exclude = /d", "exclude = /d/"] {
        let op = Op::PullFilesFrom(&["--delete-missing-args"], &["d/a1", "keep"]);
        each_transport(directive, op, |outcome| {
            let context = format!("{op:?} with `{directive}`: {outcome:#?}");
            assert_eq!(outcome.status, Some(0), "{context}");
            assert!(outcome.tree.contains(&"d/a1=-".to_owned()), "{context}");
            assert!(outcome.tree.contains(&"keep=OLD".to_owned()), "{context}");
        });
    }
}

const HIDDEN_NAME: &[&str] = &["-pR", "--delete-missing-args"];

/// `-R mod/d/a1 --delete-missing-args` with a hidden `d/a1` creates the visible
/// parent `d` in an empty destination and sends nothing else.
///
/// upstream: flist.c:3079-3089 sends the implied parents of a missing argument.
#[test]
fn delete_missing_args_operand_that_is_hidden_creates_its_visible_parent() {
    for directive in ["exclude = /d/a1", "exclude = a1"] {
        for operand in ["d/a1", "./d/a1"] {
            let op = Op::PullWith(HIDDEN_NAME, operand);
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_eq!(outcome.status, Some(0), "{context}");
                for name in ["d/a1=-", "d/=true"] {
                    assert!(outcome.tree.contains(&name.to_owned()), "{context}");
                }
            });
        }
    }
}

/// The same pull into a destination that holds the names gives `d` the module's
/// mode and keeps the client's copy of the hidden name.
///
/// upstream: flist.c:3079-3089, and :2695-2705 with :1794 for the name.
#[test]
fn delete_missing_args_operand_that_is_hidden_updates_its_visible_parent() {
    for directive in ["exclude = /d/a1", "exclude = a1"] {
        for operand in ["d/a1", "./d/a1"] {
            let op = Op::PullOverOld(HIDDEN_NAME, operand);
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_eq!(outcome.status, Some(0), "{context}");
                for name in ["d/a1=KEPT", "d mode=750"] {
                    assert!(outcome.tree.contains(&name.to_owned()), "{context}");
                }
            });
        }
    }
}

/// A parent the module hides is not created and does not show its mode.
///
/// upstream: flist.c:2584-2593 sends each parent with `ALL_FILTERS`, so
/// :1794 make_file() returns no entry for a hidden one.
#[test]
fn delete_missing_args_operand_never_sends_a_hidden_parent() {
    for directive in ["exclude = /d", "exclude = d"] {
        for (op, expected) in [
            (Op::PullWith(HIDDEN_NAME, "d/a1"), ["d/a1=-", "d/=false"]),
            (
                Op::PullOverOld(HIDDEN_NAME, "d/a1"),
                ["d/a1=KEPT", "d mode=755"],
            ),
        ] {
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_eq!(outcome.status, Some(0), "{context}");
                for name in expected {
                    assert!(outcome.tree.contains(&name.to_owned()), "{context}");
                }
            });
        }
    }
}

/// Under `--delete-missing-args` a line `d/` for a hidden directory sends only
/// its missing entry. The names below `d` reached the client before: rsync
/// 3.5.2 aborted and printed one, and an oc client received the files.
///
/// upstream: flist.c:3030-3048 clears the `stat` of a hidden argument, so
/// `S_ISDIR()` is false at :3090 and its contents are never listed.
#[test]
fn delete_missing_args_line_for_a_hidden_directory_lists_nothing_below_it() {
    const DELETE: &[&str] = &["--delete-missing-args"];
    const NO_INC: &[&str] = &["--delete-missing-args", "--no-inc-recursive"];
    const FLAT: &[&str] = &["--delete-missing-args", "--no-relative"];
    for directive in ["exclude = /d", "exclude = d", "exclude = /d/"] {
        for args in [DELETE, NO_INC, FLAT] {
            let op = Op::PullFilesFrom(args, &["d/", "keep"]);
            let check = |outcome: &Outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                for name in ["a1=-", "d/a1=-"] {
                    assert!(outcome.tree.contains(&name.to_owned()), "{context}");
                }
                assert!(!outcome.stderr.concat().contains("a1"), "{context}");
            };
            each_transport(directive, op, check);
            for transport in TRANSPORTS {
                check(&transfer(
                    &oc_rsync(),
                    &oc_rsync(),
                    directive,
                    transport,
                    op,
                ));
            }
        }
    }
}

/// `--delete-missing-args` keeps the client's copy of a name the module hides
/// below a directory: the rule that hides the name also drops its missing
/// entry. The client's own rule does the same for a name that is really gone,
/// where an entry would make a 3.5.2 client abort (exit 4).
///
/// upstream: flist.c:2695-2705 send1extra() sends the missing name with
/// `ALL_FILTERS`, and :1794 make_file() returns no entry for it.
#[test]
fn delete_missing_args_keeps_the_copy_of_an_excluded_name() {
    const HIDDEN: Op = Op::PullFilesFromOverOld(&["--delete-missing-args"], &["d/a1", "keep"]);
    const GONE: Op = Op::PullFilesFromOverOld(
        &["--delete-missing-args", "--exclude=gone"],
        &["d/gone", "keep"],
    );
    for (directive, op) in [
        ("exclude = /d/a1", HIDDEN),
        ("exclude = a1", HIDDEN),
        ("exclude = /d", HIDDEN),
        ("exclude = /other", GONE),
    ] {
        each_transport(directive, op, |outcome| {
            let context = format!("{op:?} with `{directive}`: {outcome:#?}");
            assert_eq!(outcome.status, Some(0), "{context}");
            for name in ["d/a1=KEPT", "keep=OLD"] {
                assert!(outcome.tree.contains(&name.to_owned()), "{context}");
            }
        });
    }
}

/// A name that is gone is judged below the symlink's name too: a rule for
/// `/d/a1` does not hide `alias/d/a1`, so `--delete-missing-args` removes the
/// client's copy, and a rule for `/alias/d/a1` keeps it.
///
/// upstream: util1.c:1520-1530, exclude.c:1022-1027.
#[test]
fn delete_missing_args_judges_a_gone_name_below_the_symlinks_name() {
    let op = Op::PullGoneThroughAlias(&["--delete-missing-args"], &["d/a1", "keep"]);
    for (directive, content) in [("exclude = /d/a1", "-"), ("exclude = /alias/d/a1", "KEPT")] {
        each_transport(directive, op, |outcome| {
            let context = format!("{op:?} with `{directive}`: {outcome:#?}");
            assert_eq!(outcome.status, Some(0), "{context}");
            for name in [format!("d/a1={content}"), "keep=OLD".to_owned()] {
                assert!(outcome.tree.contains(&name), "{context}");
            }
        });
    }
}

/// `-R mod/d/.` walks `d`, so an anchored rule for a name inside it applies.
/// The `/.` is no part of the names below `d` (flist.c:2970).
#[test]
fn relative_dot_operand_applies_the_rules_below_it() {
    for operand in ["d", "d/", "d/."] {
        let op = Op::PullWith(&["-R"], operand);
        each_transport("exclude = /d/a1", op, |outcome| {
            let context = format!("{op:?}: {outcome:#?}");
            assert_eq!(outcome.status, Some(0), "{context}");
            assert!(outcome.tree.contains(&"d/a1=-".to_owned()), "{context}");
            assert!(outcome.tree.contains(&"d/=true".to_owned()), "{context}");
        });
    }
}

/// A hidden directory before a `/./` cannot be entered, also when the source
/// starts with `./`. That is an error and no missing source, so nothing is
/// deleted in the visible directory. Judged by the module root instead, the
/// name is only missing, and `--delete-missing-args` lets the deletion run.
///
/// upstream: flist.c:2951-2958 splits `./d/./a1` at the second `/./`;
/// :3004-3015 change_pathname() fails before `missing_args` is looked at.
#[test]
fn hidden_directory_before_a_pivot_stops_the_deletion() {
    const ARGS: &[&str] = &["-rR", "--delete", "--delete-missing-args"];
    for directive in ["exclude = /d", "exclude = d", "exclude = /d/"] {
        for operand in ["d/./a1", "./d/./a1", ".//d/./a1"] {
            let op = Op::PullAfterVisibleDir(ARGS, operand);
            each_transport(directive, op, |outcome| {
                let context = format!("{op:?} with `{directive}`: {outcome:#?}");
                assert_eq!(outcome.status, Some(23), "{context}");
                assert!(
                    outcome.stderr.contains(&sender_line("change_dir", "d")),
                    "{context}"
                );
                for kept in ["ok/new=true", "ok/old=true", "d/a1=-", "d/=false"] {
                    assert!(outcome.tree.contains(&kept.to_owned()), "{context}");
                }
            });
        }
    }
}

/// The rules judge names, not places: a visible symlink to a hidden directory
/// is served. The names below it are judged below the symlink's name, so only a
/// rule that spells that name hides one (util1.c:1520-1530,
/// exclude.c:1022-1027).
#[test]
fn visible_symlink_to_a_hidden_directory_is_served() {
    for (directive, content) in [
        ("exclude = /d", "OLD"),
        ("exclude = d", "OLD"),
        ("exclude = /d/a1", "OLD"),
        ("filter = - /d/***", "OLD"),
        ("exclude = /alias/a1", "-"),
    ] {
        let op = Op::PullThroughAlias("alias/");
        each_transport(directive, op, |outcome| {
            let context = format!("{op:?} with `{directive}`: {outcome:#?}");
            assert_eq!(outcome.status, Some(0), "{context}");
            assert!(outcome.tree.contains(&format!("a1={content}")), "{context}");
        });
    }
}

/// A module whose `path` is `/` refuses every operand below a hidden directory.
/// These cells check oc's result alone.
#[test]
fn hidden_file_is_refused_for_every_spelling_in_a_module_rooted_at_the_file_system() {
    let client = oc_rsync();
    for args in [&[][..], &["-R", "--trust-sender"][..]] {
        for operand in [
            "{tree}/d/a1",
            "./{tree}/d/a1",
            "./{tree}/d/./a1",
            "./{tree}/d/",
        ] {
            let op = Op::PullFromRootModule(args, operand);
            for transport in TRANSPORTS {
                let outcome = transfer(&client, &client, "exclude = /{tree}/d", transport, op);
                let context = format!("{op:?} over {transport:?}: {outcome:#?}");
                assert_eq!(outcome.status, Some(23), "{context}");
                for absent in ["a1=-", "d/a1=-", "d/=false"] {
                    assert!(outcome.tree.contains(&absent.to_owned()), "{context}");
                }
            }
        }
    }
}

/// In that module `./x/./d/a1` is split at its leading `./`: the whole path is
/// sent, not `d/a1` (flist.c:2951-2958).
#[test]
fn operand_of_a_module_rooted_at_the_file_system_is_split_at_its_leading_marker() {
    let op = Op::PullFromRootModule(&["-R", "--trust-sender"], "./{tree}/./d/a1");
    each_transport("", op, |outcome| {
        let context = format!("{op:?}: {outcome:#?}");
        assert_eq!(outcome.status, Some(0), "{context}");
        assert!(outcome.tree.contains(&"d/a1=-".to_owned()), "{context}");
    });
}
