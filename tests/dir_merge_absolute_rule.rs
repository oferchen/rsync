//! A rule with the `/` modifier in a subdirectory's filter file names an
//! absolute path, wherever the file lies.
//!
//! upstream: exclude.c:297-306 add_rule() puts the filter file's directory in
//! front of a pattern that begins with `/` only when the rule has neither
//! `FILTRULE_ABS_PATH` (the `/` modifier) nor `FILTRULE_MERGE_FILE`. So
//! `-/ /src/d/x` in `/src/d/.f` names `/src/d/x`, while `- /x` in the same file
//! names that file too. With the prefix on both, the first rule names nothing:
//! a sender copies the file it excludes, and a receiver with `--delete` removes
//! the file it protects, both with exit 0.
//!
//! Every row runs as a push and a pull over a remote shell, for each pair of
//! oc-rsync and rsync 3.5.2. The expected names are what rsync 3.5.2 leaves in
//! the destination, and its own pair checks them. Without the oracle oc-rsync
//! runs on both ends.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use test_support::{Deadlined, UpstreamVersion, require_upstream_rsync, run_deadlined};

const BUDGET: Duration = Duration::from_secs(30);
const NAMES: [&str; 5] = ["d/e/x", "d/e/y", "d/keep", "d/x", "d/y"];

struct Row {
    /// The `--filter` argument.
    container: &'static str,
    /// Filter files and their text. `{tree}` is the absolute path of the tree
    /// they lie in.
    files: &'static [(&'static str, &'static str)],
    /// The names a sender with these files copies into an empty destination.
    copied: &'static [&'static str],
    /// The names a receiver with these files keeps under `--delete` when the
    /// source has no file but `d/keep`.
    kept: &'static [&'static str],
}

const ROWS: [Row; 16] = [
    Row {
        container: ": .f",
        files: &[("d/.f", "-/ {tree}/d/x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    Row {
        container: ": .f",
        files: &[("d/.f", "+/ {tree}/d/x\n- x\n")],
        copied: &["d/e/y", "d/keep", "d/x", "d/y"],
        kept: &["d/e/x", "d/keep"],
    },
    Row {
        container: ": .f",
        files: &[("d/.f", "P/ {tree}/d/x\n")],
        copied: &NAMES,
        kept: &["d/keep", "d/x"],
    },
    Row {
        container: ": .f",
        files: &[("d/.f", "-/! {tree}/d/x\n")],
        copied: &["d/x"],
        kept: &["d/e/x", "d/e/y", "d/keep", "d/y"],
    },
    // A filter file that another one names, one level further down.
    Row {
        container: ": .f",
        files: &[("d/.f", ": .g\n"), ("d/e/.g", "-/ {tree}/d/e/x\n")],
        copied: &["d/e/y", "d/keep", "d/x", "d/y"],
        kept: &["d/e/x", "d/keep"],
    },
    // Without the modifier the directory is still put in front.
    Row {
        container: ": .f",
        files: &[("d/.f", "- /x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // `-F` is `: /.rsync-filter` (options.c:1989). This `/` belongs to the
    // file's name; only the `/` modifier makes the rules absolute
    // (exclude.c:1392-1393).
    Row {
        container: ": /.f",
        files: &[("d/.f", "- /x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // The same in a file that another one of that directory names, ...
    Row {
        container: ": .f",
        files: &[("d/.f", ": .g\n"), ("d/.g", "- /x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // ... also when it is named with a `/`: this directory is searched for the
    // last part of the name (exclude.c setup_merge_file()), ...
    Row {
        container: ": .f",
        files: &[("d/.f", ": /.g\n"), ("d/.g", "- /x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // ... where the files of that name above it count as well, ...
    Row {
        container: ": .f",
        files: &[("d/.f", ": /.g\n"), (".g", "- x\n")],
        copied: &["d/e/y", "d/keep", "d/y"],
        kept: &["d/e/x", "d/keep", "d/x"],
    },
    Row {
        container: ": .f",
        files: &[("d/e/.f", ": ../../.g\n"), (".g", "- /d/e/x\n")],
        copied: &["d/e/y", "d/keep", "d/x", "d/y"],
        kept: &["d/e/x", "d/keep"],
    },
    // ... in the top directory, ...
    Row {
        container: ": .f",
        files: &[(".f", ": .g\n"), (".g", "- /d/x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // ... and in a file that a nested file names.
    Row {
        container: ": .f",
        files: &[("d/.f", ": .g\n"), ("d/.g", ": .h\n"), ("d/.h", "- /x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // The rule that names the nested file has the modifier.
    Row {
        container: ": .f",
        files: &[("d/.f", ":/ .g\n"), ("d/.g", "- {tree}/d/x\n")],
        copied: &["d/e/x", "d/e/y", "d/keep", "d/y"],
        kept: &["d/keep", "d/x"],
    },
    // A nested rule without inheritance is still read in every directory below.
    Row {
        container: ": .f",
        files: &[("d/.f", ":C\n"), ("d/e/.cvsignore", "x\n")],
        copied: &["d/e/y", "d/keep", "d/x", "d/y"],
        kept: &["d/e/x", "d/keep"],
    },
    // A `!` drops the file named before it, not the one named after it
    // (exclude.c:1542-1551).
    Row {
        container: ": .f",
        files: &[
            ("d/.f", ": .g\n!\n: .h\n"),
            ("d/.g", "- x\n"),
            ("d/.h", "- y\n"),
        ],
        copied: &["d/e/x", "d/keep", "d/x"],
        kept: &["d/e/y", "d/keep", "d/y"],
    },
];

fn seed(tree: &Path, names: &[&str]) {
    for name in names {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, name).unwrap();
    }
}

fn seed_rules(tree: &Path, files: &[(&str, &str)], named: &Path) {
    for (name, text) in files {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text.replace("{tree}", &named.display().to_string())).unwrap();
    }
}

/// Every (client, server) pair of oc-rsync and, when present, rsync 3.5.2.
fn pairs() -> Vec<(PathBuf, PathBuf)> {
    let mut ends = vec![PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        ends.push(upstream.binary().to_path_buf());
    }
    ends.iter()
        .flat_map(|client| ends.iter().map(|server| (client.clone(), server.clone())))
        .collect()
}

/// Copies `root/src/` to `root/dst/` as a push and as a pull with every pair,
/// each time in a tree made by `prepare`, and compares the names in `dst` with
/// `expected`.
fn each_transfer(row: &Row, args: &[&str], expected: &[&str], prepare: impl Fn(&Path)) {
    for (client, server) in pairs() {
        for pull in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            prepare(&root);
            let shell = root.join("rsh");
            fs::write(&shell, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").unwrap();
            fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
            let (src, dst) = (root.join("src"), root.join("dst"));
            let (from, to) = if pull { ("host:", "") } else { ("", "host:") };
            let mut command = Command::new(&client);
            command
                .arg("-r")
                .args(args)
                .arg(format!("--filter={}", row.container))
                .arg(format!("--rsh={}", shell.display()))
                .arg(format!("--rsync-path={}", server.display()))
                .arg(format!("{from}{}/", src.display()))
                .arg(format!("{to}{}/", dst.display()));
            let cell = format!(
                "{} {} with `{}` and {:?}",
                client.display(),
                if pull { "pulls" } else { "pushes" },
                row.container,
                row.files,
            );
            match run_deadlined(&mut command, BUDGET).unwrap() {
                Deadlined::Finished { status, stderr, .. } => assert_eq!(
                    status.code(),
                    Some(0),
                    "{cell}: {}",
                    String::from_utf8_lossy(&stderr)
                ),
                Deadlined::Expired { .. } => panic!("TIMEOUT: {cell}"),
            }
            let found: Vec<&str> = NAMES
                .into_iter()
                .filter(|name| dst.join(name).exists())
                .collect();
            assert_eq!(found, expected, "{cell}, server {}", server.display());
        }
    }
}

/// The sender leaves out what the rule excludes, and nothing else.
#[test]
fn a_sender_matches_an_absolute_rule_by_its_full_path() {
    for row in &ROWS {
        each_transfer(row, &[], row.copied, |root| {
            let src = root.join("src");
            seed(&src, &NAMES);
            seed_rules(&src, row.files, &src);
            fs::create_dir(root.join("dst")).unwrap();
        });
    }
}

/// The receiver's delete pass keeps what the rule protects, and nothing else.
#[test]
fn a_receiver_matches_an_absolute_rule_by_its_full_path() {
    for row in &ROWS {
        each_transfer(row, &["--delete"], row.kept, |root| {
            let (src, dst) = (root.join("src"), root.join("dst"));
            seed(&src, &["d/keep"]);
            seed(&dst, &NAMES);
            seed_rules(&src, row.files, &dst);
            seed_rules(&dst, row.files, &dst);
        });
    }
}

/// `:/ .f` gives every rule of the file the modifier (exclude.c:1229-1231), and
/// so does a rule in it that names another file. Both ends match a plain
/// `- /path` by its full path.
const ABSOLUTE_CONTAINER: [&[(&str, &str)]; 2] = [
    &[("d/.f", "- {tree}/d/x\n")],
    &[("d/.f", ": .g\n"), ("d/.g", "- {tree}/d/x\n")],
];
const COPIED: [&str; 4] = ["d/e/x", "d/e/y", "d/keep", "d/y"];
const KEPT: [&str; 2] = ["d/keep", "d/x"];

#[test]
fn a_sender_matches_the_rules_of_an_absolute_container_by_their_full_path() {
    for files in ABSOLUTE_CONTAINER {
        let row = Row {
            container: ":/ .f",
            files,
            copied: &COPIED,
            kept: &KEPT,
        };
        each_transfer(&row, &[], row.copied, |root| {
            let src = root.join("src");
            seed(&src, &NAMES);
            seed_rules(&src, row.files, &src);
            fs::create_dir(root.join("dst")).unwrap();
        });
    }
}

#[test]
fn a_receiver_matches_the_rules_of_an_absolute_container_by_their_full_path() {
    for files in ABSOLUTE_CONTAINER {
        let row = Row {
            container: ":/ .f",
            files,
            copied: &COPIED,
            kept: &KEPT,
        };
        each_transfer(&row, &["--delete"], row.kept, |root| {
            let (src, dst) = (root.join("src"), root.join("dst"));
            seed(&src, &["d/keep"]);
            seed(&dst, &NAMES);
            seed_rules(&src, row.files, &dst);
            seed_rules(&dst, row.files, &dst);
        });
    }
}

/// A daemon module's own `filter = :/ .f` follows the same rule in both
/// directions. The daemon matches paths below the module's directory
/// (exclude.c:1022-1027), so `- /d/x` names `d/x` of the module.
#[test]
fn a_module_matches_the_rules_of_its_absolute_container_from_its_root() {
    for (client, server) in pairs() {
        for pull in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let (src, dst) = (root.join("src"), root.join("dst"));
            seed(&src, if pull { &NAMES } else { &["d/keep"] });
            fs::create_dir(&dst).unwrap();
            if !pull {
                seed(&dst, &NAMES);
            }
            for tree in [&src, &dst] {
                seed_rules(tree, &[("d/.f", "- /d/x\n")], Path::new(""));
            }
            let (module, expected): (_, &[&str]) =
                if pull { (&src, &COPIED) } else { (&dst, &KEPT) };
            let config = root.join("rsyncd.conf");
            fs::write(
                &config,
                format!(
                    "use chroot = no\n[m]\npath = {}\nread only = no\nfilter = :/ .f\n",
                    module.display()
                ),
            )
            .unwrap();
            let mut command = Command::new(&client);
            command.arg("-r").env(
                "RSYNC_CONNECT_PROG",
                format!(
                    "{} --config={} --daemon",
                    server.display(),
                    config.display()
                ),
            );
            if pull {
                command
                    .arg("rsync://host/m/")
                    .arg(format!("{}/", dst.display()));
            } else {
                command
                    .arg("--delete")
                    .arg(format!("{}/", src.display()))
                    .arg("rsync://host/m/");
            }
            let cell = format!(
                "{} {} a module of {}",
                client.display(),
                if pull { "pulls from" } else { "pushes to" },
                server.display(),
            );
            match run_deadlined(&mut command, BUDGET).unwrap() {
                Deadlined::Finished { status, stderr, .. } => assert_eq!(
                    status.code(),
                    Some(0),
                    "{cell}: {}",
                    String::from_utf8_lossy(&stderr)
                ),
                Deadlined::Expired { .. } => panic!("TIMEOUT: {cell}"),
            }
            let found: Vec<&str> = NAMES
                .into_iter()
                .filter(|name| dst.join(name).exists())
                .collect();
            assert_eq!(found, expected, "{cell}");
        }
    }
}
