//! Under `--relative` a network sender sends an absolute operand's names with
//! their leading slash, and prints them that way.
//!
//! Without a `/./` pivot the whole cleaned operand is the name sent
//! (`flist.c:2887-2888`, `fn = fbuf`), so `-R /a/src/` sends `/a`, `/a/src`
//! and `/a/src/f`. The sender sorts without stripping the root
//! (`flist.c:3070`), and the receiver sorts the names as they arrived and
//! strips the slash afterwards (`flist.c:3316-3319`, `flist.c:3662-3674`). On a
//! push the client is the sender, so its `-i` rows and `--out-format` `%n`
//! read `/a/src/f`; on a pull the client is the receiver and prints `a/src/f`.
//! Either way the files land at `dst/a/src/f`.
//!
//! The expectations were captured from rsync 3.5.2 at both ends, over its
//! `support/lsh.sh` remote shell, with `/tmp/fanc-rel-XXXXXX` standing in for
//! `<root>`:
//!
//! | invocation                                    | line                            |
//! |-----------------------------------------------|---------------------------------|
//! | `-aiR <root>/src/ h:dst/`                     | `cd+++++++++ /tmp/`             |
//! | `-aiR <root>/src/ h:dst/`                     | `<f+++++++++ <root>/src/sub/f`  |
//! | `-aR --out-format='%n\|%f' <root>/src/ h:dst/` | `/tmp/\|tmp`                     |
//! | `-aiR h:<root>/src/ dst/`                     | `cd+++++++++ tmp/`              |
//! | `-aiR <root>/./src/ h:dst/`                   | `cd+++++++++ src/`              |
//! | `-aiR <root>/src/ abc/b h:dst/`               | rooted rows, then `abc/`        |
//!
//! Each cell runs oc-rsync at both ends. When the 3.5.2 oracle resolves
//! (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under `OC_RSYNC_UPSTREAM_COMPAT=1`)
//! it also runs 3.5.2 at both ends and at either end, and every pairing must
//! print the same lines.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// A source tree, an empty destination and a remote shell that drops the host
/// argument and runs the server command.
struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    shell: PathBuf,
}

/// Creates `<root>/src/{t,sub/f}`, `<root>/cwd/abc/b` and an empty
/// `<root>/dst`. The root is canonical, so the operand names no symlink, and
/// the destination exists up front so no `created directory` line joins the
/// rows.
fn fixture() -> Fixture {
    let (tmp, root) = test_support::create_canonical_tempdir();
    fs::create_dir_all(root.join("src/sub")).expect("source tree");
    fs::write(root.join("src/t"), b"top\n").expect("top file");
    fs::write(root.join("src/sub/f"), b"hi\n").expect("leaf file");
    fs::create_dir_all(root.join("cwd/abc")).expect("relative operand");
    fs::write(root.join("cwd/abc/b"), b"b\n").expect("relative file");
    fs::create_dir(root.join("dst")).expect("destination root");
    let shell = root.join("rsh");
    fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod shell");
    Fixture {
        _tmp: tmp,
        root,
        shell,
    }
}

/// The client and server of every pairing to check.
fn pairings() -> Vec<(&'static str, PathBuf, PathBuf)> {
    let oc = oc_rsync_bin();
    let mut pairs = vec![("oc to oc", oc.clone(), oc.clone())];
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let up = upstream.binary().to_path_buf();
        pairs.push(("3.5.2 to 3.5.2", up.clone(), up.clone()));
        pairs.push(("oc to 3.5.2", oc.clone(), up.clone()));
        pairs.push(("3.5.2 to oc", up, oc));
    }
    pairs
}

/// Runs `<client> <args> <operands>` from `<root>/cwd` over the remote shell
/// with `<server>` at the far end, and returns its stdout lines.
fn run(
    fx: &Fixture,
    client: &Path,
    server: &Path,
    args: &[&str],
    operands: &[String],
) -> Vec<String> {
    let output = Command::new(client)
        .current_dir(fx.root.join("cwd"))
        .env("SSH_CONNECTION", "127.0.0.1 40000 127.0.0.1 22")
        .arg("-e")
        .arg(&fx.shell)
        .arg(format!("--rsync-path={}", server.display()))
        .args(args)
        .args(operands)
        .output()
        .expect("spawn the client");
    assert!(
        output.status.success(),
        "{args:?} {operands:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout is utf-8");
    stdout.lines().map(str::to_owned).collect()
}

/// `<root>` without its leading slash: the receiver's form of the name, and
/// the path the tree lands at below `dst/`.
fn stripped(root: &Path) -> String {
    root.display()
        .to_string()
        .trim_start_matches('/')
        .to_owned()
}

/// `<root>` and each of its ancestors below `/`, top down, each prefixed with
/// `lead`: the implied directories of the operand `<root>/src/`.
fn ancestors(root: &Path, lead: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut name = lead.to_owned();
    for component in stripped(root).split('/') {
        if name != lead {
            name.push('/');
        }
        name.push_str(component);
        names.push(name.clone());
    }
    names
}

/// The `-i` rows of the tree below `<prefix>/src`, sent (`<`) or received
/// (`>`), after one `cd` row per implied directory.
fn itemized(root: &Path, lead: &str, direction: char) -> Vec<String> {
    let prefix = format!("{lead}{}", stripped(root));
    let mut rows: Vec<String> = ancestors(root, lead)
        .into_iter()
        .map(|name| format!("cd+++++++++ {name}/"))
        .collect();
    rows.push(format!("cd+++++++++ {prefix}/src/"));
    rows.push(format!("{direction}f+++++++++ {prefix}/src/t"));
    rows.push(format!("cd+++++++++ {prefix}/src/sub/"));
    rows.push(format!("{direction}f+++++++++ {prefix}/src/sub/f"));
    rows
}

/// Asserts the tree landed below `dst/` at the stripped path, never at the
/// absolute one.
fn assert_landed(fx: &Fixture, pairing: &str) {
    let dst = fx.root.join("dst");
    let landed = dst.join(stripped(&fx.root)).join("src/sub/f");
    assert_eq!(
        fs::read(&landed).ok().as_deref(),
        Some(b"hi\n".as_slice()),
        "{pairing}: the leaf must land at {}",
        landed.display()
    );
}

/// On a push every `-i` row carries the leading slash: one `cd` row per
/// implied parent from `/` down, then the operand and its contents.
#[test]
fn push_rows_keep_the_leading_slash() {
    for (pairing, client, server) in pairings() {
        let fx = fixture();
        let operands = [
            format!("{}/src/", fx.root.display()),
            format!("h:{}/dst/", fx.root.display()),
        ];

        let rows = run(&fx, &client, &server, &["-aiR"], &operands);

        assert_eq!(rows, itemized(&fx.root, "/", '<'), "{pairing}");
        assert_landed(&fx, pairing);
    }
}

/// `%n` is the sender's name; `%f` drops one leading slash (`log.c:747-748`).
#[test]
fn push_out_format_name_keeps_the_slash_and_full_path_drops_it() {
    for (pairing, client, server) in pairings() {
        let fx = fixture();
        let operands = [
            format!("{}/src/", fx.root.display()),
            format!("h:{}/dst/", fx.root.display()),
        ];

        let args = ["-aR", "--out-format=%n|%f"];

        let rows = run(&fx, &client, &server, &args, &operands);

        let bare = stripped(&fx.root);
        let mut expected: Vec<String> = ancestors(&fx.root, "/")
            .into_iter()
            .zip(ancestors(&fx.root, ""))
            .map(|(rooted, unrooted)| format!("{rooted}/|{unrooted}"))
            .collect();
        expected.push(format!("/{bare}/src/|{bare}/src"));
        expected.push(format!("/{bare}/src/t|{bare}/src/t"));
        expected.push(format!("/{bare}/src/sub/|{bare}/src/sub"));
        expected.push(format!("/{bare}/src/sub/f|{bare}/src/sub/f"));
        assert_eq!(rows, expected, "{pairing}");
    }
}

/// On a pull the client is the receiver, which has stripped the slash, so the
/// rows show none and the tree still lands at the stripped path.
#[test]
fn pull_rows_show_the_stripped_names() {
    for (pairing, client, server) in pairings() {
        let fx = fixture();
        let operands = [
            format!("h:{}/src/", fx.root.display()),
            format!("{}/dst/", fx.root.display()),
        ];

        let rows = run(&fx, &client, &server, &["-aiR"], &operands);

        assert_eq!(rows, itemized(&fx.root, "", '>'), "{pairing}");
        assert_landed(&fx, pairing);
    }
}

/// NON-VACUITY: a `/./` pivot moves the name past the marker
/// (`flist.c:2874-2884`), so the same absolute operand sends unrooted names.
/// Without this cell the push cells would also pass if every `-R` name gained
/// a slash.
#[test]
fn a_pivoted_absolute_operand_sends_unrooted_names() {
    for (pairing, client, server) in pairings() {
        let fx = fixture();
        let operands = [
            format!("{}/./src/", fx.root.display()),
            format!("h:{}/dst/", fx.root.display()),
        ];

        let rows = run(&fx, &client, &server, &["-aiR"], &operands);

        assert_eq!(
            rows,
            [
                "cd+++++++++ src/",
                "<f+++++++++ src/t",
                "cd+++++++++ src/sub/",
                "<f+++++++++ src/sub/f",
            ],
            "{pairing}"
        );
    }
}

/// An absolute and a relative operand in one push: the two sides must sort the
/// list the same way or every index past the first difference names another
/// file. rsync 3.5.2 sorts with the slashes in place, which puts the rooted
/// names ahead of `abc` (`flist.c:3319`, `flist.c:3861-3864`); sorting the
/// stripped names would put `abc` first. Checked with and without incremental
/// recursion, which number the list differently.
#[test]
fn a_rooted_and_an_unrooted_operand_keep_the_two_sides_in_step() {
    let modes: [&[&str]; 2] = [&["-aiR"], &["-aiR", "--no-inc-recursive"]];
    for args in modes {
        for (pairing, client, server) in pairings() {
            let fx = fixture();
            let operands = [
                format!("{}/src/", fx.root.display()),
                "abc/b".to_owned(),
                format!("h:{}/dst/", fx.root.display()),
            ];

            let rows = run(&fx, &client, &server, args, &operands);

            let mut expected = itemized(&fx.root, "/", '<');
            expected.push("cd+++++++++ abc/".to_owned());
            expected.push("<f+++++++++ abc/b".to_owned());
            assert_eq!(rows, expected, "{pairing} {args:?}");
            assert_landed(&fx, pairing);
            assert_eq!(
                fs::read(fx.root.join("dst/abc/b")).ok().as_deref(),
                Some(b"b\n".as_slice()),
                "{pairing} {args:?}: the relative operand's file"
            );
        }
    }
}
