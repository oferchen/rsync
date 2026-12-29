//! A per-directory filter rule named with a path, such as `: /.rules`, also
//! reads that file in the directories above the requested one.
//!
//! A module's `filter = : /.rules` hides files that way. Without the file at the
//! module's root, a request for a subdirectory gets them, and a push with
//! `--delete` into that subdirectory removes them.
//!
//! The expected results were measured with rsync 3.5.2. When the oracle
//! resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), the cells run with 3.5.2 as well.
//!
//! upstream: exclude.c:785-847 setup_merge_file()

#![cfg(all(unix, feature = "daemon"))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;
use test_support::oc_daemon::OcDaemon;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, content).expect("write fixture");
}

/// The module `m` hides `secret` by the file at its root. `.rules` above the
/// module would hide `a`.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(filter: &str) -> Self {
        Self::at("m", filter)
    }

    /// As [`Self::new`], with the module's path spelled `path` below the root.
    fn at(path: &str, filter: &str) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        for name in [
            "a",
            "secret",
            "d/a",
            "d/secret",
            "d/e/f",
            "d/e/secret",
            "g/a",
            "g/secret",
        ] {
            write(&root.join("m").join(name), "old\n");
        }
        write(&root.join("m/.rules"), "- secret\n");
        write(&root.join(".rules"), "- a\n");
        fs::create_dir(root.join("out")).expect("mkdir");
        fs::create_dir(root.join("src")).expect("mkdir");
        let at = root.display();
        write(
            &root.join("conf"),
            &format!(
                "use chroot = no\nlog file = {at}/log\n[m]\npath = {at}/{path}\nread only = no\n{filter}\n"
            ),
        );
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Runs `pair.0` against `pair.1` as the daemon, over a remote shell.
    /// `m/...` in `operands` is a path in the module.
    fn run(&self, pair: &(PathBuf, PathBuf), options: &[&str], operands: &[&str]) -> Output {
        let rsh = self.path("rsh");
        write(
            &rsh,
            &format!(
                "#!/bin/sh\nexec {} --server --daemon --config={} .\n",
                pair.1.display(),
                self.path("conf").display()
            ),
        );
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod");
        Command::new(&pair.0)
            .current_dir(self.dir.path())
            .arg("-r")
            .args(options)
            .arg("-e")
            .arg(&rsh)
            .args(operands.iter().map(|operand| {
                if operand.starts_with("m/") {
                    format!("localhost::{operand}")
                } else {
                    (*operand).to_owned()
                }
            }))
            .output()
            .expect("run rsync")
    }
}

/// The files below `dir`, sorted, without the rule files.
fn files(dir: &Path) -> Vec<String> {
    fn collect(dir: &Path, prefix: &str, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let name = format!("{prefix}{}", entry.file_name().to_str().expect("utf-8"));
            if entry.file_type().expect("type").is_dir() {
                collect(&entry.path(), &format!("{name}/"), found);
            } else if !name.rsplit('/').next().unwrap_or_default().starts_with('.') {
                found.push(name);
            }
        }
    }
    let mut found = Vec::new();
    collect(dir, "", &mut found);
    found.sort();
    found
}

fn oc() -> (PathBuf, PathBuf) {
    (oc_rsync_bin(), oc_rsync_bin())
}

fn upstream() -> Option<PathBuf> {
    require_upstream_rsync(UpstreamVersion::V3_5_2).map(|found| found.binary().to_path_buf())
}

/// Client and daemon of each run.
fn pairs() -> Vec<(PathBuf, PathBuf)> {
    let mut pairs = vec![oc()];
    if let Some(upstream) = upstream() {
        pairs.push((upstream.clone(), oc_rsync_bin()));
        pairs.push((oc_rsync_bin(), upstream.clone()));
        pairs.push((upstream.clone(), upstream));
    }
    pairs
}

const ALL: &[&str] = &["a", "e/f", "e/secret", "secret"];
const HIDDEN: &[&str] = &["a", "e/f"];

/// What a pull of `m/d/` delivers.
#[test]
fn a_pull_of_a_subdirectory_applies_the_rules_above_it() {
    type Setup = fn(&Path);
    let keep: Setup = |_| {};
    let cells: &[(&str, &str, Setup, &str, &[&str])] = &[
        ("root", ": /.rules", keep, "m/d/", HIDDEN),
        ("root, two levels up", ": /.rules", keep, "m/d/e/", &["f"]),
        ("not inherited", ":n /.rules", keep, "m/d/", ALL),
        (
            "named directory",
            ": /d/.rules",
            |m| write(&m.join("d/.rules"), "- f\n"),
            "m/d/e/",
            &["secret"],
        ),
        (
            "named directory beside the request",
            ": /d/.rules",
            |m| write(&m.join("d/.rules"), "- a\n"),
            "m/g/",
            &["a", "secret"],
        ),
        (
            "above the module",
            ": ../../../../.rules",
            keep,
            "m/d/e/",
            &["f"],
        ),
        (
            "the module's full path",
            ": @ROOT@/m/.rules",
            keep,
            "m/d/",
            ALL,
        ),
        (
            "anchored rule",
            ": /.rules",
            |m| write(&m.join(".rules"), "- /d/secret\n"),
            "m/d/",
            &["a", "e/f", "e/secret"],
        ),
        (
            "absolute-path rule",
            ": /.rules",
            |m| write(&m.join(".rules"), "-/ /d/secret\n"),
            "m/d/",
            &["a", "e/f", "e/secret"],
        ),
        (
            "rule for the receiving side",
            ": /.rules",
            |m| write(&m.join(".rules"), "-r secret\n"),
            "m/d/",
            ALL,
        ),
        (
            "cleared below",
            ": /.rules",
            |m| write(&m.join("d/.rules"), "!\n"),
            "m/d/",
            ALL,
        ),
        (
            "names another file",
            ": /.rules",
            |m| {
                write(&m.join(".rules"), ": .more\n");
                write(&m.join("d/.more"), "- e\n");
            },
            "m/d/",
            &["a", "secret"],
        ),
        (
            "names another file, not inherited",
            ": /.rules",
            |m| {
                write(&m.join(".rules"), ":n .more\n");
                write(&m.join("d/e/.more"), "- f\n");
            },
            "m/d/",
            &["a", "e/secret", "secret"],
        ),
        ("hidden rule file", "- /.rules : /.rules", keep, "m/d/", ALL),
        (
            "link that leaves the module",
            ": /.rules",
            |m| {
                fs::rename(m.join(".rules"), m.join("../outside")).expect("rename");
                symlink("../outside", m.join(".rules")).expect("symlink");
            },
            "m/d/",
            ALL,
        ),
        (
            "link inside the module",
            ": /.rules",
            |m| {
                fs::rename(m.join(".rules"), m.join("inside")).expect("rename");
                symlink("inside", m.join(".rules")).expect("symlink");
            },
            "m/d/",
            HIDDEN,
        ),
    ];
    for pair in pairs() {
        for (what, rule, setup, request, want) in cells {
            let fixture = Fixture::new("");
            let root = fixture.path("").display().to_string();
            let rule = rule.replace("@ROOT@", root.trim_end_matches('/'));
            let conf = fs::read_to_string(fixture.path("conf")).expect("conf");
            write(&fixture.path("conf"), &format!("{conf}filter = {rule}\n"));
            setup(&fixture.path("m"));
            let output = fixture.run(&pair, &[], &[request, "out/"]);
            let cell = format!("{what}, {pair:?}: {output:?}");
            assert_eq!(output.status.code(), Some(0), "{cell}");
            assert_eq!(files(&fixture.path("out")), *want, "{cell}");
        }
    }
}

/// A directory in place of the file opens and cannot be read, so nobody knows
/// what it hides. The daemon stops before it sends the first file.
///
/// upstream: exclude.c parse_filter_file() of rsync 3.5.3 exits RERR_FILEIO;
/// 3.5.2 takes the directory for an empty file and sends everything.
#[test]
fn a_directory_in_place_of_a_file_above_the_request_ends_the_run() {
    for pair in pairs() {
        if pair.1 != oc_rsync_bin() {
            continue;
        }
        let fixture = Fixture::new("filter = : /.rules");
        let rules = fixture.path("m/.rules");
        fs::remove_file(&rules).expect("remove");
        fs::create_dir(&rules).expect("mkdir");
        let output = fixture.run(&pair, &[], &["m/d/", "out/"]);
        assert_eq!(output.status.code(), Some(11), "{pair:?}: {output:?}");
        assert!(files(&fixture.path("out")).is_empty(), "{pair:?}");
    }
}

/// A file the daemon may not read has no rules, as in the requested directory.
#[test]
fn an_unreadable_file_above_the_request_is_passed_over() {
    for pair in pairs() {
        let fixture = Fixture::new("filter = : /.rules");
        let rules = fixture.path("m/.rules");
        fs::set_permissions(&rules, fs::Permissions::from_mode(0o000)).expect("chmod");
        // Root reads the file whatever its mode is, and so does the daemon.
        let want = if fs::read(&rules).is_ok() {
            HIDDEN
        } else {
            ALL
        };
        let output = fixture.run(&pair, &[], &["m/d/", "out/"]);
        assert_eq!(output.status.code(), Some(0), "{pair:?}: {output:?}");
        assert_eq!(files(&fixture.path("out")), want, "{pair:?}");
    }
}

/// A `/./` in the module's path does not move the module's root.
#[test]
fn a_module_path_with_an_inner_root_ends_at_the_module() {
    for pair in pairs() {
        let fixture = Fixture::at("./m", "filter = : /.rules");
        let output = fixture.run(&pair, &[], &["m/d/", "out/"]);
        assert_eq!(output.status.code(), Some(0), "{pair:?}: {output:?}");
        assert_eq!(files(&fixture.path("out")), HIDDEN, "{pair:?}");
    }
}

/// What a module hides does not depend on how many sources a client names, nor
/// on their order.
#[test]
fn every_source_is_judged_by_the_rules_above_it() {
    let options: [&[&str]; 4] = [&[], &["-R"], &["--no-inc-recursive"], &["--protocol=29"]];
    let cells: [([&str; 2], &[&str]); 3] = [
        (["m/d", "m/g"], &["d/a", "d/e/f", "g/a"]),
        (["m/g", "m/d"], &["d/a", "d/e/f", "g/a"]),
        (["m/d/e", "m/g"], &["d/e/f", "g/a"]),
    ];
    for options in options {
        for (sources, want) in cells {
            let fixture = Fixture::new("filter = : /.rules");
            let output = fixture.run(&oc(), options, &[sources[0], sources[1], "out/"]);
            let cell = format!("{options:?} {sources:?}: {output:?}");
            assert_eq!(output.status.code(), Some(0), "{cell}");
            let mut found = files(&fixture.path("out"));
            if !options.contains(&"-R") {
                for name in &mut found {
                    *name = name.replacen("e/", "d/e/", usize::from(name.starts_with("e/")));
                }
            }
            assert_eq!(found, want, "{cell}");
        }
    }
    let fixture = Fixture::new("filter = : /.rules");
    write(&fixture.path("list"), "d\ng\n");
    let output = fixture.run(&oc(), &["--files-from=list"], &["m/", "out/"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(files(&fixture.path("out")), ["d/a", "d/e/f", "g/a"]);
}

/// A rule that ends the run in the requested directory ends it above, too.
///
/// upstream: exclude.c:133-137 filter_rule_err() exits with `RERR_SYNTAX`. Over
/// a remote shell the client of a pull sees only the closed connection.
#[test]
fn a_bad_rule_above_the_request_ends_the_run() {
    for pair in pairs() {
        let fixture = Fixture::new("filter = : /.rules");
        write(&fixture.path("m/.rules"), "zz bad\n");
        let output = fixture.run(&pair, &[], &["m/d/", "out/"]);
        assert!(
            matches!(output.status.code(), Some(1 | 12)),
            "{pair:?}: {output:?}"
        );
        assert!(files(&fixture.path("out")).is_empty(), "{pair:?}");
        for mode in ["--delete", "--delete-before", "--delete-after"] {
            let output = fixture.run(&pair, &[mode], &["src/", "m/d/"]);
            let cell = format!("{mode} {pair:?}: {output:?}");
            assert_eq!(output.status.code(), Some(1), "{cell}");
            assert_eq!(files(&fixture.path("m/d")), ALL, "{cell}");
        }
    }
}

/// What a push into `m/d/` with `--delete` leaves there. The source is empty.
#[test]
fn a_delete_in_a_subdirectory_keeps_what_the_rules_above_it_protect() {
    let protected = &["e/secret", "secret"][..];
    let cells: [(&str, &str, &[&str]); 4] = [
        (": /.rules", "- secret\n", protected),
        (": /.rules", "- /d/secret\n", &["secret"]),
        (":n /.rules", "- secret\n", &[]),
        ("- /.rules : /.rules", "- secret\n", &[]),
    ];
    let options: [&[&str]; 5] = [
        &["--delete"],
        &["--delete-before"],
        &["--delete-after"],
        &["--delete", "--max-delete=100"],
        &["--delete", "--no-inc-recursive"],
    ];
    for (rule, content, want) in cells {
        for options in options {
            for pair in pairs() {
                let fixture = Fixture::new(&format!("filter = {rule}"));
                write(&fixture.path("m/.rules"), content);
                let output = fixture.run(&pair, options, &["src/", "m/d/"]);
                let cell = format!("{rule} {content:?} {options:?} {pair:?}: {output:?}");
                assert_eq!(output.status.code(), Some(0), "{cell}");
                assert_eq!(files(&fixture.path("m/d")), want, "{cell}");
            }
        }
    }
    // Decided after the transfer, still by the same rules.
    let fixture = Fixture::new("filter = : /.rules");
    let output = fixture.run(&oc(), &["--delete-delay"], &["src/", "m/d/"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(files(&fixture.path("m/d")), protected, "{output:?}");
}

/// A directory in a file's way is emptied by the same rules, and by the
/// module's plain ones. `--force` does so without a filter list from the client.
#[test]
fn making_way_for_a_file_keeps_what_the_module_protects() {
    for rule in [": /.rules", "- secret"] {
        for option in ["--force", "--delete"] {
            for pair in pairs() {
                let fixture = Fixture::new(&format!("filter = {rule}"));
                write(&fixture.path("src/e"), "new\n");
                let output = fixture.run(&pair, &[option], &["src/", "m/d/"]);
                let cell = format!("{rule} {option} {pair:?}: {output:?}");
                assert_eq!(output.status.code(), Some(23), "{cell}");
                assert!(fixture.path("m/d/e/secret").exists(), "{cell}");
            }
        }
    }
}

/// With `--delete` the module's per-directory rules also judge what comes in.
#[test]
fn a_name_the_rules_above_hide_is_refused() {
    for pair in pairs() {
        let fixture = Fixture::new("filter = : /.rules");
        for name in ["secret", "ok"] {
            write(&fixture.path("src").join(name), "new\n");
        }
        let output = fixture.run(&pair, &["--delete"], &["src/", "m/d/"]);
        let cell = format!("{pair:?}: {output:?}");
        assert_eq!(output.status.code(), Some(23), "{cell}");
        let refused = "ERROR: daemon refused to receive file \"secret\"";
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(refused),
            "{cell}"
        );
        let kept = fs::read_to_string(fixture.path("m/d/secret")).expect("secret");
        assert_eq!(kept, "old\n", "{cell}");
        assert!(fixture.path("m/d/ok").exists(), "{cell}");
    }
}

/// A FIFO above the request ends the run like one inside it.
#[test]
fn a_fifo_above_the_request_ends_the_run() {
    let fixture = Fixture::new("filter = : /.rules");
    let rules = fixture.path("m/.rules");
    fs::remove_file(&rules).expect("remove");
    fast_io::mkfifo(&rules, 0o600_u32).expect("mkfifo");
    // A client whose daemon blocks ends with exit 30.
    let output = fixture.run(&oc(), &["--timeout=60"], &["m/d/", "out/"]);
    assert!(matches!(output.status.code(), Some(11 | 12)), "{output:?}");
    assert!(files(&fixture.path("out")).is_empty());
    let output = fixture.run(&oc(), &["--delete", "--timeout=60"], &["src/", "m/d/"]);
    assert_eq!(output.status.code(), Some(11), "{output:?}");
    assert_eq!(files(&fixture.path("m/d")), ALL);
}

/// The same over TCP, where the daemon has put itself into its sandbox.
#[test]
fn a_listening_daemon_applies_the_rules_above_the_request() {
    let fixture = Fixture::new("filter = : /.rules");
    let daemon = OcDaemon::builder(fixture.path("conf"))
        .spawn()
        .expect("spawn daemon");
    let module = format!("rsync://127.0.0.1:{}/m/d/", daemon.port());
    let copy = |options: &[&str], from: &str, to: &str| {
        Command::new(oc_rsync_bin())
            .current_dir(fixture.dir.path())
            .args(options)
            .args([from, to])
            .output()
            .expect("run client")
    };
    let output = copy(&["-r"], &module, "out/");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(files(&fixture.path("out")), HIDDEN);
    let output = copy(&["-r", "--delete"], "src/", &module);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(files(&fixture.path("m/d")), ["e/secret", "secret"]);
}

/// Runs `client` against `oc-rsync --server`.
fn over_remote_shell(fixture: &Fixture, client: &Path, args: &[&str]) -> Output {
    let rsh = fixture.path("rsh");
    write(&rsh, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod");
    Command::new(client)
        .current_dir(fixture.dir.path())
        .arg("-r")
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path={}", oc_rsync_bin().display()))
        .args(args)
        .output()
        .expect("run client")
}

/// A server that shut itself out of the directories above its destination must
/// not go on as if there were no rules: it would delete what they protect.
#[test]
fn a_rule_file_the_servers_own_sandbox_denies_ends_the_run() {
    let fixture = Fixture::new("");
    let root = fixture.path("").display().to_string();
    let rule = format!("-M--filter=: {root}m/.rules");
    let target = format!("localhost:{root}m/d/");
    let output = over_remote_shell(
        &fixture,
        &oc_rsync_bin(),
        &["--delete", &rule, "src/", &target],
    );
    let left = files(&fixture.path("m/d"));
    match output.status.code() {
        Some(11) => assert_eq!(left, ALL, "{output:?}"),
        // Without a sandbox the server reads the file.
        code => {
            assert_eq!(code, Some(0), "{output:?}");
            assert_eq!(left, ["e/secret", "secret"], "{output:?}");
        }
    }
}

/// A rule of the user that rsync 3.5.2 sends with its path.
///
/// upstream: exclude.c:904-966 - the rules read above the first source go when
/// the walk leaves it.
#[test]
fn a_users_rule_reads_the_files_above_the_first_source() {
    let Some(upstream) = upstream() else {
        return;
    };
    let cells: [(&[&str], &[&str]); 2] = [
        (&["m/d/"], HIDDEN),
        (&["m/d", "m/g"], &["d/a", "d/e/f", "g/a", "g/secret"]),
    ];
    for server in [oc_rsync_bin(), upstream.clone()] {
        let pair = (upstream.clone(), server);
        for (sources, want) in cells {
            let fixture = Fixture::new("");
            let mut operands = sources.to_vec();
            operands.push("out/");
            let output = fixture.run(&pair, &["--filter=: /.rules"], &operands);
            let cell = format!("{pair:?} {sources:?}: {output:?}");
            assert_eq!(output.status.code(), Some(0), "{cell}");
            assert_eq!(files(&fixture.path("out")), want, "{cell}");
        }
    }
    let fixture = Fixture::new("");
    let root = fixture.path("").display().to_string();
    let rule = format!("--filter=: {root}m/.rules");
    let source = format!("localhost:{root}m/d/");
    let output = over_remote_shell(&fixture, &upstream, &[&rule, &source, "out/"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(files(&fixture.path("out")), HIDDEN, "{output:?}");
}
