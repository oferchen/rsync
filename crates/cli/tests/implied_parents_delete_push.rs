//! `--delete` leaves the implied parents of a `-R` or `--files-from` name alone
//! on a push, at every protocol.
//!
//! `src/./a/b/c` names only `a/b/c`; `a` and `a/b` are sent because the path
//! needs them. Below protocol 30 `XMIT_TOP_DIR` alone tells the receiver to
//! delete in a directory (flist.c:1486-1497), so a sender that puts it on an
//! implied parent destroys every other file there, with exit code 0.
//!
//! upstream: `send_file_entry()` sends the bit for an implied parent only from
//! protocol 30 on, together with `XMIT_NO_CONTENT_DIR` (flist.c:735-743).
//!
//! Every cell asserts the rsync 3.5.2 result. When the 3.5.2 oracle resolves
//! (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), each cell also runs 3.5.2 at both ends and
//! with one end each, and all results must be equal.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// The files the destination holds before the run.
const OLD: [&str; 4] = ["kept", "a/kept", "a/b/kept", "a/b/c/extra"];

struct Cell {
    options: &'static [&'static str],
    /// Operands below `src/`, or the lines of a `--files-from` list.
    names: &'static [&'static str],
    files_from: bool,
    /// Every file the destination holds after the run, sorted.
    left: &'static [&'static str],
}

const PARENTS_KEPT: Cell = Cell {
    options: &["-aR", "--delete"],
    names: &["./a/b/c"],
    files_from: false,
    left: &["a/b/c/f", "a/b/kept", "a/kept", "kept"],
};

const CELLS: [Cell; 8] = [
    PARENTS_KEPT,
    Cell {
        names: &["./a/b/c/"],
        ..PARENTS_KEPT
    },
    Cell {
        options: &["-aR", "--delete-before"],
        ..PARENTS_KEPT
    },
    Cell {
        options: &["-aR", "--delete-after"],
        ..PARENTS_KEPT
    },
    Cell {
        options: &["-ar", "--delete"],
        names: &["a/b/c"],
        files_from: true,
        ..PARENTS_KEPT
    },
    // The transfer root is implied too.
    Cell {
        names: &["././a/b/c"],
        ..PARENTS_KEPT
    },
    // A named directory is swept, also when an earlier operand implies it.
    Cell {
        names: &["./a"],
        left: &["a/b/c/f", "kept"],
        ..PARENTS_KEPT
    },
    Cell {
        names: &["./a/b/c", "./a"],
        left: &["a/b/c/f", "kept"],
        ..PARENTS_KEPT
    },
];

/// Every file below `dir`, relative to it and sorted.
fn files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                let name = path.strip_prefix(root).expect("below root");
                found.push(name.to_str().expect("UTF-8 name").to_owned());
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

fn write(path: &Path) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, b"x\n").expect("write file");
}

/// Pushes `cell` and returns the exit code, the files left and the output.
fn push(
    client: &Path,
    server: &Path,
    cell: &Cell,
    protocol: u8,
) -> (Option<i32>, Vec<String>, String) {
    let tmp = TempDir::new().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical tempdir");
    let (src, out) = (base.join("src"), base.join("out"));
    write(&src.join("a/b/c/f"));
    for name in OLD {
        write(&out.join(name));
    }
    let shell = base.join("rsh");
    fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod shell");

    let mut command = Command::new(client);
    command
        .args(cell.options)
        .arg(format!("--protocol={protocol}"))
        .arg("-e")
        .arg(&shell)
        .arg(format!("--rsync-path={}", server.display()));
    if cell.files_from {
        let list = base.join("list");
        fs::write(&list, cell.names.join("\n") + "\n").expect("write list");
        command
            .arg(format!("--files-from={}", list.display()))
            .arg(&src);
    } else {
        let operand = |name: &&str| format!("{}/{name}", src.display());
        command.args(cell.names.iter().map(operand));
    }
    let output = command
        .arg(format!("h:{}/", out.display()))
        .output()
        .expect("run rsync");
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.code(),
        files(&out),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[test]
fn a_push_with_delete_keeps_the_files_of_implied_parents() {
    let oc = oc_rsync_bin();
    let mut pairs: Vec<(PathBuf, PathBuf)> = vec![(oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let upstream = upstream.binary().to_path_buf();
        pairs.push((upstream.clone(), upstream.clone()));
        pairs.push((oc.clone(), upstream.clone()));
        pairs.push((upstream, oc));
    }
    for (client, server) in &pairs {
        for cell in &CELLS {
            for protocol in [28, 29, 30, 32] {
                let (exit, left, output) = push(client, server, cell, protocol);
                let about = format!(
                    "{:?} {:?} protocol {protocol} client {} server {}\n{output}",
                    cell.options,
                    cell.names,
                    client.display(),
                    server.display()
                );
                assert_eq!(left, cell.left, "files left: {about}");
                assert_eq!(exit, Some(0), "exit code: {about}");
            }
        }
    }
}
