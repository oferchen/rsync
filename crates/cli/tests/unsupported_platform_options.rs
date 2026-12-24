//! Oracle cells: an option the platform cannot honour is refused by every role.
//!
//! upstream: options.c:1108-1125 marks such options refused for a client, a
//! server and a daemon alike, and options.c:1433-1448 `create_refuse_error()`
//! words the refusal by role. Without `SUPPORT_CRTIMES` (rsync.h:644-646) that
//! is `--crtimes`.
//!
//! Every cell asserts the rsync 3.5.2 result. When a 3.5.2 build resolves, it
//! runs the same cells and must meet the same assertions.
#![cfg(all(unix, not(target_os = "macos")))]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::TempDir;
use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

const CLIENT: &str = "rsync: This rsync does not support --crtimes (-N)";
const SERVER: &str = "rsync: The server does not support --crtimes (-N)";
const DAEMON: &str = "rsync: The server is configured to refuse --crtimes (-N)";

/// `src/a`, a module directory holding `m`, and two remote shells: one runs
/// its command, the other starts `daemon` on its standard input.
fn fixture(daemon: &Path) -> TempDir {
    let dir = create_tempdir();
    let root = dir.path();
    for name in ["src", "module"] {
        fs::create_dir(root.join(name)).expect("mkdir");
    }
    fs::write(root.join("src/a"), "a").expect("write a");
    fs::write(root.join("module/m"), "m").expect("write m");
    let config = root.join("rsyncd.conf");
    let text = format!(
        "use chroot = no\n[mod]\npath = {}\nread only = no\n",
        root.join("module").display()
    );
    fs::write(&config, text).expect("write config");
    let scripts = [
        ("rsh", "shift\nexec \"$@\"\n".to_owned()),
        (
            "daemon-rsh",
            format!(
                "exec \"{}\" --server --daemon --config=\"{}\" .\n",
                daemon.display(),
                config.display()
            ),
        ),
    ];
    for (name, body) in scripts {
        let path = root.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    }
    dir
}

/// Runs `program` in `dir` and returns its exit code and its stderr lines,
/// with oc-rsync's own program name read as rsync's.
fn run<S: AsRef<OsStr>>(dir: &TempDir, program: &Path, args: &[S]) -> (Option<i32>, Vec<String>) {
    let output = Command::new(program)
        .current_dir(dir.path())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn rsync");
    let lines = String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(|line| line.strip_prefix("oc-").unwrap_or(line).to_owned())
        .collect();
    (output.status.code(), lines)
}

/// oc-rsync, and rsync 3.5.2 where it resolves.
fn programs() -> Vec<PathBuf> {
    let mut programs = vec![oc_rsync_bin()];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        programs.push(upstream.binary().to_path_buf());
    }
    programs
}

/// Client and server pairs: every combination of the programs.
fn pairs() -> Vec<(PathBuf, PathBuf)> {
    let programs = programs();
    programs
        .iter()
        .flat_map(|client| {
            programs
                .iter()
                .map(move |server| (client.clone(), server.clone()))
        })
        .collect()
}

/// WHY: a client that takes `-N` and exits 0 tells the user that creation
/// times were kept.
#[test]
fn a_client_refuses_every_spelling() {
    for program in programs() {
        for options in [
            &["-N"][..],
            &["-aN"],
            &["-aNn"],
            &["--crtimes"],
            &["--crtimes", "--list-only"],
            &["-N", "--no-N"],
            &["--no-crtimes", "-N"],
            // The first refusal in the order of the command line counts.
            &["-N", "--version"],
            &["-N", "--bogus"],
            &["--crtimes", "--version"],
            &["--crtimes", "--bogus"],
            // A value that looks like an option does not hide what follows it.
            &["--suffix", "-x", "-N"],
            &["-M", "-x", "-N"],
        ] {
            let dir = fixture(&program);
            let args = [&["-r"], options, &["src/", "dst/"]].concat();
            let (code, stderr) = run(&dir, &program, &args);
            let cell = format!("{} {options:?}: {stderr:?}", program.display());
            assert_eq!(code, Some(1), "{cell}");
            assert_eq!(stderr.len(), 2, "{cell}");
            assert_eq!(stderr[0], CLIENT, "{cell}");
            assert!(
                stderr[1].starts_with("rsync error: syntax or usage error (code 1) at "),
                "{cell}"
            );
            assert!(!dir.path().join("dst").exists(), "copied: {cell}");
        }
    }
}

/// What 3.5.2 does not refuse as unsupported: the negations, an option behind
/// `--help`, and refusals that come first.
#[test]
fn a_client_keeps_what_upstream_keeps() {
    for program in programs() {
        for option in ["--no-crtimes", "--no-N"] {
            let dir = fixture(&program);
            let (code, stderr) = run(&dir, &program, &["-r", option, "src/", "dst/"]);
            assert_eq!((code, stderr), (Some(0), Vec::new()), "{option}");
            assert!(dir.path().join("dst/a").exists(), "{option}");
        }
        let dir = fixture(&program);
        let (code, stderr) = run(&dir, &program, &["--help", "-N"]);
        assert_eq!((code, stderr), (Some(0), Vec::new()), "--help");
        for (options, first) in [
            (["--bogus", "-N"], "rsync: --bogus: unknown option"),
            (
                ["-r", "--crtimes=1"],
                "rsync: --crtimes=1: option does not take an argument",
            ),
        ] {
            let args = [&options[..], &["src/", "dst/"]].concat();
            let (code, stderr) = run(&dir, &program, &args);
            assert_eq!(code, Some(1), "{options:?}: {stderr:?}");
            assert_eq!(stderr[0], first, "{options:?}");
        }
    }
}

/// WHY: a server on Linux that takes `-N` from a macOS client sends 0 for each
/// creation time, and the client would set 1970. The argv is the one such a
/// client sends.
#[test]
fn a_server_refuses_the_argv_of_a_client_that_supports_it() {
    for program in programs() {
        for args in [
            &["--server", "-logDtNpre.iLsfxCIvu", ".", "dst/"][..],
            &["--server", "--sender", "-tNre.iLsfxCIvu", ".", "src/"],
            &["--server", "-tre.iLsfxCIvu", "--crtimes", ".", "dst/"],
        ] {
            let dir = fixture(&program);
            let (code, stderr) = run(&dir, &program, args);
            let cell = format!("{} {args:?}: {stderr:?}", program.display());
            assert_eq!(code, Some(1), "{cell}");
            assert_eq!(stderr.len(), 2, "{cell}");
            assert_eq!(stderr[0], SERVER, "{cell}");
            assert!(stderr[1].contains("[server="), "{cell}");
            assert!(!dir.path().join("dst").exists(), "{cell}");
        }
    }
}

/// A value joined to the option is popt's own error, as on the client.
#[test]
fn a_server_names_a_joined_value_first() {
    for program in programs() {
        let dir = fixture(&program);
        let args = ["--server", "-tre.iLsfxCIvu", "--crtimes=1", ".", "dst/"];
        let (code, stderr) = run(&dir, &program, &args);
        assert_eq!(code, Some(1), "{}: {stderr:?}", program.display());
        assert_eq!(
            stderr[0],
            "rsync: on remote machine: --crtimes=1: option does not take an argument",
            "{}",
            program.display()
        );
    }
}

/// `-M` hands the option to the far side only: the server of a remote shell,
/// or the forked half of a local copy.
#[test]
fn a_forwarded_option_is_refused_by_the_far_side() {
    for (client, server) in pairs() {
        for options in [
            &["-M-N"][..],
            &["-M--crtimes"],
            &["-M-N", "-M--bogus"],
            &["-M--crtimes", "-M--bogus"],
            &["-M--suffix", "-M-x", "-M-N"],
        ] {
            for (from, to) in [("src/", "lh:dst/"), ("lh:src/", "dst/"), ("src/", "dst/")] {
                if server != client && !from.contains(':') && !to.contains(':') {
                    continue;
                }
                let dir = fixture(&server);
                let shell = dir.path().join("rsh").display().to_string();
                let path = format!("--rsync-path={}", server.display());
                let args = [options, &["-r", "-e", &shell, &path, from, to]].concat();
                let (code, stderr) = run(&dir, &client, &args);
                let cell = format!(
                    "{} to {}, {options:?} {from} {to}: {stderr:?}",
                    client.display(),
                    server.display()
                );
                assert_eq!(code, Some(12), "{cell}");
                assert_eq!(stderr[0], SERVER, "{cell}");
                assert!(!dir.path().join("dst").exists(), "{cell}");
            }
        }
    }
}

/// The forked half of a local copy names the first bad option, not always this
/// one.
#[test]
fn a_local_copy_names_an_unknown_forwarded_option_first() {
    for program in programs() {
        for option in ["-M--crtimes", "-M-N"] {
            let dir = fixture(&program);
            let args = ["-r", "-M--bogus", option, "src/", "dst/"];
            let (code, stderr) = run(&dir, &program, &args);
            let cell = format!("{} {option}: {stderr:?}", program.display());
            assert_eq!(code, Some(12), "{cell}");
            assert_eq!(
                stderr[0], "rsync: on remote machine: --bogus: unknown option",
                "{cell}"
            );
            assert!(!dir.path().join("dst").exists(), "{cell}");
        }
    }
}

/// WHY: 3.5.2 refuses it after it has read the module's own list
/// (options.c:1079, then :1123-1125), so `!crtimes` does not allow it.
#[test]
fn a_daemon_refuses_it_and_takes_the_negation() {
    for (client, daemon) in pairs() {
        for rule in ["", "refuse options = !crtimes\n"] {
            for option in ["-M-N", "-M--crtimes", "-M--no-N"] {
                for (from, to, copied, refusal) in [
                    ("src/", "lh::mod/", "module/a", 4),
                    ("lh::mod/", "dst/", "dst/m", 12),
                ] {
                    let dir = fixture(&daemon);
                    let config = dir.path().join("rsyncd.conf");
                    let text = fs::read_to_string(&config).expect("read config");
                    fs::write(&config, text + rule).expect("add the rule");
                    let shell = dir.path().join("daemon-rsh").display().to_string();
                    let args = ["-r", option, "-e", &shell, from, to];
                    let (code, stderr) = run(&dir, &client, &args);
                    let cell = format!(
                        "{} to {}, {rule:?} {option} {from} {to}: {stderr:?}",
                        client.display(),
                        daemon.display()
                    );
                    let refused = option != "-M--no-N";
                    assert_eq!(code, Some(if refused { refusal } else { 0 }), "{cell}");
                    assert_eq!(dir.path().join(copied).exists(), !refused, "{cell}");
                    if refused {
                        assert!(stderr.iter().any(|line| line == DAEMON), "{cell}");
                    }
                }
            }
        }
    }
}

/// The capability list and the parser must not contradict each other.
#[test]
fn version_lists_it_as_missing() {
    for program in programs() {
        let output = Command::new(&program)
            .arg("--version")
            .output()
            .expect("spawn rsync");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("no crtimes"), "{}", program.display());
    }
}
