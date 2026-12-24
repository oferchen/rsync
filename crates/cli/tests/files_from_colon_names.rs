//! A `--files-from` line is always a file name, never a remote host.
//!
//! rsync 3.5.2 looks for a host in the arguments and in the value of
//! `--files-from`, but not in the lines of the list (flist.c:2820-2822). If a
//! line such as `h:x` could name a host, whoever writes the list, or names a
//! file in it, would choose where the client connects.
//!
//! The remote shell of every cell is a script that records the host it is
//! called for. When the 3.5.2 oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`,
//! required under `OC_RSYNC_UPSTREAM_COMPAT=1`) the same assertions run
//! against it.
#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;
use test_support::{UpstreamVersion, create_tempdir, oc_rsync_bin, require_upstream_rsync};

/// Files of the source directory; each one holds its own name.
const SOURCE_FILES: [&str; 6] = ["n", "h:x", "h::m", "u@h:x", "rsync:", "-oX=y:x"];

/// `src/` with [`SOURCE_FILES`], and `rsh`, which appends the host to
/// `rsh.log` and runs the command here.
fn fixture() -> TempDir {
    let tmp = create_tempdir();
    fs::create_dir(tmp.path().join("src")).expect("src");
    for name in SOURCE_FILES {
        fs::write(tmp.path().join("src").join(name), name).expect("source file");
    }
    let rsh = tmp.path().join("rsh");
    let log = tmp.path().join("rsh.log");
    fs::write(
        &rsh,
        format!(
            "#!/bin/sh\necho \"$1\" >> '{}'\nshift\neval \"$*\"\n",
            log.display()
        ),
    )
    .expect("rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("rsh mode");
    tmp
}

/// Copies the listed names from `source` to `out/`.
fn copy(program: &OsStr, dir: &Path, source: &str, list: &str, options: &[&str]) -> Output {
    fs::write(dir.join("list"), list).expect("list");
    Command::new(program)
        .current_dir(dir)
        .args(["-r", "-e"])
        .arg(dir.join("rsh"))
        .arg("--files-from=list")
        .args(options)
        .args([source, "out/"])
        .output()
        .expect("spawn")
}

/// The files in `out/`, sorted; every one must hold its own name.
fn copied(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir.join("out")) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| {
            let entry = entry.expect("entry");
            let name = entry.file_name().into_string().expect("utf-8 name");
            let content = fs::read_to_string(entry.path()).expect("content");
            assert_eq!(content, name, "content of {name}");
            name
        })
        .collect();
    names.sort();
    names
}

/// The hosts the remote shell was called for, one per line.
fn contacted(dir: &Path) -> String {
    fs::read_to_string(dir.join("rsh.log")).unwrap_or_default()
}

/// Runs `cell` for rsync 3.5.2, when it resolves, and for oc-rsync.
fn for_both(cell: impl Fn(&OsStr)) {
    if let Some(oracle) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        cell(oracle.binary().as_os_str());
    }
    cell(oc_rsync_bin().as_ref());
}

/// Checks a local copy: exactly `expected` arrives and no host is contacted.
fn check_local(source: &str, list: &str, options: &[&str], expected: &[&str]) {
    for_both(|program| {
        let tmp = fixture();
        let cell = format!("{program:?} {source} {list:?} {options:?}");
        let output = copy(program, tmp.path(), source, list, options);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(contacted(tmp.path()), "", "{cell}: contacted a host");
        assert_eq!(output.status.code(), Some(0), "{cell}: {stderr}");
        assert_eq!(copied(tmp.path()), expected, "{cell}: {stderr}");
    });
}

#[test]
fn a_listed_name_with_a_colon_is_copied() {
    for name in &SOURCE_FILES[1..] {
        check_local("src/", &format!("{name}\n"), &[], &[name]);
    }
}

/// One such name must not stop the copy of the others, wherever it stands.
#[test]
fn a_listed_name_with_a_colon_does_not_stop_the_other_names() {
    for list in ["h:x\nn\n", "n\nh:x\n", "n\nh:x\nrsync:\n"] {
        let mut expected: Vec<&str> = list.lines().collect();
        expected.sort_unstable();
        check_local("src/", list, &[], &expected);
    }
}

#[test]
fn a_listed_name_with_a_colon_is_local_with_other_options() {
    check_local("src/", "h:x\0", &["--from0"], &["h:x"]);
    check_local("src/", "h:x\n", &["--delete"], &["h:x"]);
    check_local("src/", "h:x\n", &["--no-relative"], &["h:x"]);
}

/// The source directory keeps its `./`, without which it would name a host.
#[test]
fn a_source_directory_with_a_colon_stays_local() {
    for_both(|program| {
        for source in ["./host:dir", "./host:dir/"] {
            let tmp = fixture();
            fs::rename(tmp.path().join("src"), tmp.path().join("host:dir")).expect("rename");
            let output = copy(program, tmp.path(), source, "h:x\n", &[]);
            let cell = format!("{program:?} {source}");
            assert_eq!(contacted(tmp.path()), "", "{cell}: contacted a host");
            assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
        }
    });
}

/// A URL in the list is a missing file below the source directory.
#[test]
fn a_listed_url_is_a_missing_file() {
    for_both(|program| {
        let tmp = fixture();
        // The first component must be missing too, not a regular file.
        fs::remove_file(tmp.path().join("src/rsync:")).expect("remove rsync:");
        let output = copy(program, tmp.path(), "src/", "rsync://localhost:1/m\n", &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(contacted(tmp.path()), "", "{program:?}: contacted a host");
        assert_eq!(output.status.code(), Some(23), "{program:?}: {stderr}");
        assert!(
            stderr.contains("link_stat \"")
                && stderr
                    .contains("/src/rsync:/localhost:1/m\" failed: No such file or directory (2)"),
            "{program:?}: {stderr}"
        );
    });
}

/// A pull contacts the host of the source argument and no other.
#[test]
fn a_pull_contacts_only_the_host_of_the_source_argument() {
    for_both(|program| {
        let tmp = fixture();
        let source = format!("host:{}/src/", tmp.path().display());
        let rsync_path = format!("--rsync-path={}", Path::new(program).display());
        let output = copy(
            program,
            tmp.path(),
            &source,
            "h:x\nn\nh::m\n",
            &[&rsync_path],
        );
        assert_eq!(contacted(tmp.path()), "host\n", "{program:?}");
        assert_eq!(output.status.code(), Some(0), "{program:?}: {output:?}");
        assert_eq!(copied(tmp.path()), ["h::m", "h:x", "n"], "{program:?}");
    });
}
