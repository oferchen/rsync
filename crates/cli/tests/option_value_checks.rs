//! Option values that rsync 3.5.2 took and rsync 3.5.3 refuses, and
//! `--files-from` with a source alone.
//!
//! Every expectation is measured with rsync 3.5.3.
//!
//! upstream: rsync 3.5.3 options.c `parse_size_arg()`, `parse_time()` and
//! `parse_arguments()`, socket.c `set_socket_options()`, lib/compat.c
//! `do_big_num()`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::{create_tempdir, oc_rsync_bin};

struct Fixture {
    root: TempDir,
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The last column of each listed entry.
    fn listed_names(&self) -> Vec<&str> {
        self.stdout
            .lines()
            .filter_map(|line| line.split_whitespace().last())
            .collect()
    }
}

impl Fixture {
    fn new() -> Self {
        let root = create_tempdir();
        fs::create_dir_all(root.path().join("src/sub")).expect("mkdir src");
        fs::write(root.path().join("src/keep"), "keep\n").expect("write keep");
        fs::write(root.path().join("src/other"), "other\n").expect("write other");
        fs::write(root.path().join("src/sub/f"), "f\n").expect("write sub/f");
        Self { root }
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn destination(&self) -> PathBuf {
        self.path().join("dst")
    }

    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(oc_rsync_bin())
            .current_dir(self.path())
            .args(args)
            .output()
            .expect("spawn oc-rsync");
        Run {
            code: output.status.code(),
            stdout: String::from_utf8(output.stdout).expect("stdout is utf-8"),
            stderr: String::from_utf8(output.stderr).expect("stderr is utf-8"),
        }
    }

    /// Copies `src/` with `option` and expects a refusal that reads `cause`,
    /// before anything is copied.
    fn assert_refused(&self, option: &str, cause: &str) {
        let run = self.run(&["-r", option, "src/", "dst/"]);
        assert_eq!(run.code, Some(1), "{option}: {}", run.stderr);
        let first = run.stderr.lines().next().unwrap_or_default();
        assert!(
            first.ends_with(&format!(": {cause}")),
            "{option}: {}",
            run.stderr
        );
        assert!(!self.destination().exists(), "{option} copied files");
    }
}

/// An empty value is what a script passes when its variable is not set. Taken
/// as 0 it lifted a bandwidth limit, and `--max-size=` left every file out,
/// both with exit 0.
#[test]
fn a_size_without_a_digit_is_refused() {
    let fixture = Fixture::new();
    for option in [
        "--block-size",
        "--min-size",
        "--max-size",
        "--bwlimit",
        "--max-alloc",
    ] {
        for value in ["", "K", ".", "-1"] {
            let argument = format!("{option}={value}");
            fixture.assert_refused(&argument, &format!("{argument} is invalid"));
        }
        let run = fixture.run(&["-r", &format!("{option}=0"), "src/", "dst/"]);
        assert_eq!(run.code, Some(0), "{option}=0: {}", run.stderr);
        fs::remove_dir_all(fixture.destination()).expect("remove dst");
    }
}

/// The year wrapped to a negative number that was then moved into this
/// century, so the run stopped at a time nobody asked for.
#[test]
fn a_stop_at_field_above_int_max_is_refused() {
    Fixture::new().assert_refused(
        "--stop-at=2147483649/1/1",
        "invalid --stop-at format: 2147483649/1/1",
    );
}

/// The refusal names the maximum, so the user can pick a value that works.
#[cfg(target_pointer_width = "64")]
#[test]
fn a_bwlimit_above_the_maximum_names_it() {
    Fixture::new().assert_refused(
        "--bwlimit=9999999999999999999G",
        "--bwlimit=9999999999999999999G is too large (max: 2.00Ti)",
    );
}

/// The size column holds three digits and a unit; `10.00K` has four.
#[test]
fn a_listed_size_has_three_digits_after_rounding() {
    let fixture = Fixture::new();
    fs::write(fixture.path().join("src/other"), vec![0; 9_999]).expect("write other");
    let run = fixture.run(&["-rh", "--list-only", "src/other"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.split_whitespace().any(|word| word == "10.0K"),
        "{}",
        run.stdout
    );
}

/// `--files-from` with a source alone lists the named entries, as a source
/// alone does without the list. A file of the same name in the working
/// directory is no destination.
#[test]
fn files_from_with_a_source_alone_lists_the_entries() {
    let fixture = Fixture::new();
    fs::write(fixture.path().join("keep"), "mine\n").expect("write bystander");
    let cells: [(&str, &[&str]); 3] = [
        ("", &[]),
        ("keep\n", &["keep"]),
        ("keep\nsub/f\n", &["keep", "sub", "sub/f"]),
    ];
    for (list, expected) in cells {
        fs::write(fixture.path().join("list"), list).expect("write list");
        let run = fixture.run(&["--files-from=list", "src/"]);
        assert_eq!(run.code, Some(0), "{list:?}: {}", run.stderr);
        assert_eq!(run.listed_names(), expected, "{list:?}");
    }
    let bystander = fs::read_to_string(fixture.path().join("keep")).expect("read bystander");
    assert_eq!(bystander, "mine\n");
    assert!(!fixture.path().join("sub").exists());
}

#[cfg(unix)]
mod daemon {
    use super::{Fixture, Run, fs, oc_rsync_bin};
    use test_support::inetd_server::{InetdCommand, InetdServer, reserve_port};

    /// Runs the client with `args` and the URL of a daemon that serves `src`.
    fn list_module(fixture: &Fixture, args: &[&str]) -> Run {
        let conf = fixture.path().join("rsyncd.conf");
        let module = fixture.path().join("src");
        fs::write(
            &conf,
            format!("use chroot = no\n[m]\npath = {}\n", module.display()),
        )
        .expect("write config");
        let port = reserve_port().expect("reserve a port");
        let daemon = InetdCommand::discarding_stderr(oc_rsync_bin())
            .expect("daemon command")
            .arg(format!("--config={}", conf.display()));
        let _daemon = InetdServer::start_reserved(port, daemon).expect("start daemon");
        let url = format!("rsync://127.0.0.1:{port}/m/");
        let mut args = args.to_vec();
        args.push(&url);
        fixture.run(&args)
    }

    /// A mistyped socket option value is reported and left out; the transfer
    /// goes on.
    #[test]
    fn a_bad_socket_option_value_is_reported() {
        let fixture = Fixture::new();
        for (options, line) in [
            (
                "SO_SNDBUF=12x",
                "Invalid integer value for socket option SO_SNDBUF",
            ),
            (
                "IPTOS_LOWDELAY=5",
                "Socket option IPTOS_LOWDELAY does not take a value",
            ),
        ] {
            let run = list_module(&fixture, &[&format!("--sockopts={options}")]);
            assert_eq!(run.code, Some(0), "{options}: {}", run.stderr);
            assert_eq!(run.stderr.lines().collect::<Vec<_>>(), [line]);
            assert!(run.listed_names().contains(&"keep"), "{}", run.stdout);
        }
    }

    /// The list applies to a remote source alone as well.
    #[test]
    fn files_from_with_a_remote_source_alone_lists_the_entries() {
        let fixture = Fixture::new();
        fs::write(fixture.path().join("list"), "keep\n").expect("write list");
        let run = list_module(&fixture, &["--files-from=list"]);
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        assert_eq!(run.listed_names(), ["keep"]);
        assert!(!fixture.path().join("keep").exists());
    }
}
