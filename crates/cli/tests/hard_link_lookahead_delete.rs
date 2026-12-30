//! Oracle: with `-H --delete` a receiver keeps extra files when a source
//! directory a little further on cannot be read, as rsync does.
//!
//! upstream: generator.c `generate_files()` - with -H the generator reads file
//! lists until 500 entries are listed before it deletes in a directory, so the
//! sender's read error is known in time (`delete_in_dir()` then skips the
//! deletion). Past that window, and without -H, the error arrives too late and
//! the extra files go. 3.5.3 has the same code as 3.5.2.
//!
//! The sender is always rsync 3.5.2: it reports the error with the sub-list of
//! the directory that failed, which is what makes the timing visible. With `-t`
//! the destination directories need new times, so the receiver waits for the
//! sender's echo of those rows and takes in later lists with it. rsync's
//! generator does not learn of an error found that way and deletes; oc-rsync
//! knows of it and keeps the files.
//!
//! An error always stops the deletion in the directory that could not be read
//! and in every later one. At protocol 30 it comes in a message of its own, not
//! with a list (flist.c `write_end_of_flist()`), and counts as soon as it is
//! read.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use filetime::FileTime;
use test_support::file_times::set_file_mtime;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// The extra files in `dst`, in the order in which their directories are
/// walked. `zz` cannot be read in `src`, and `zzz` comes after it.
const EXTRA: [&str; 4] = ["stale/s", "a/x", "zz/y", "zzz/z"];

/// Builds `src/{a,zz,zzz}` with `files` files in `a` and an unreadable `zz`,
/// and `dst` with the files of [`EXTRA`]. Returns false when the running user
/// can read `zz` anyway.
fn fixture(root: &Path, files: usize) -> bool {
    for dir in ["a", "zz", "zzz"] {
        fs::create_dir_all(root.join("src").join(dir)).unwrap();
    }
    for i in 0..files {
        fs::write(root.join(format!("src/a/f{i}")), b"").unwrap();
    }
    for name in EXTRA {
        let path = root.join("dst").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"mine").unwrap();
    }
    for dir in ["dst/a", "dst"] {
        set_file_mtime(root.join(dir), FileTime::from_unix_time(1_000_000_000, 0)).unwrap();
    }
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(root.join("src/zz"), fs::Permissions::from_mode(0o000)).unwrap();
    fs::read_dir(root.join("src/zz")).is_err()
}

/// Exit code, which files of [`EXTRA`] are left, and whether a deletion is
/// listed (all that a dry run shows), or `None` when the fixture cannot raise
/// the error.
fn run(
    upstream: &Path,
    receiver: &Path,
    push: bool,
    options: &[&str],
    files: usize,
) -> Option<(Option<i32>, [bool; 4], bool)> {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let raises_error = fixture(root, files);
    let (src, dst) = (
        format!("{}/src/", root.display()),
        format!("{}/dst/", root.display()),
    );
    let (client, server, from, to) = if push {
        (upstream, receiver, src, format!("lh:{dst}"))
    } else {
        (receiver, upstream, format!("lh:{src}"), dst)
    };
    let out = raises_error.then(|| {
        Command::new(client)
            .args(options)
            .arg("-e")
            .arg(root.join("rsh"))
            .arg(format!("--rsync-path={}", server.display()))
            .args([&from, &to])
            .output()
            .unwrap()
    });
    // Readable again, so the temporary directory can be removed.
    fs::set_permissions(root.join("src/zz"), fs::Permissions::from_mode(0o700)).unwrap();
    out.map(|out| {
        (
            out.status.code(),
            EXTRA.map(|name| root.join("dst").join(name).exists()),
            String::from_utf8_lossy(&out.stdout).contains("*deleting"),
        )
    })
}

#[test]
fn hard_links_delay_deletion_until_the_lookahead_has_seen_a_read_error() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let mut wrong = Vec::new();
    for push in [false, true] {
        for (options, files, kept) in [
            (&["-rHi", "--delete"][..], 1, true),
            (&["-rHi", "--delete"], 600, false),
            (&["-ri", "--delete"], 1, false),
            (&["-rHi", "--delete-delay"], 1, true),
            (&["-rHi", "--delete-delay"], 600, false),
            (&["-rHin", "--delete"], 1, true),
            (&["-rHin", "--delete"], 600, false),
            (&["-rtHi", "--delete"], 495, true),
            (&["-rtHi", "--delete"], 496, false),
            (&["-rtHi", "--delete"], 600, false),
            (&["-rHi", "--delete", "--protocol=30"], 600, true),
            (&["-rHi", "--delete-delay", "--protocol=30"], 600, true),
        ] {
            let cell = |receiver: &Path| run(upstream.binary(), receiver, push, options, files);
            let Some(expected) = cell(upstream.binary()) else {
                eprintln!("skipping: a mode-000 directory is readable by this user");
                return;
            };
            let left = kept || options[0].contains('n');
            let name = format!("push={push} {} files={files}", options.join(" "));
            assert_eq!(
                expected,
                (Some(23), [left, left, true, true], !kept),
                "rsync 3.5.2, {name}"
            );
            let got = cell(&oc_rsync_bin());
            // Past the window an error may be known early with `-t`: more files
            // may stay than with rsync, but none that rsync keeps may go.
            let keeps_more = options[0].contains('t')
                && got.is_some_and(|(code, ours, _)| {
                    code == expected.0
                        && ours
                            .iter()
                            .zip(expected.1)
                            .all(|(kept, needed)| *kept || !needed)
                });
            if got != Some(expected) && !keeps_more {
                wrong.push(format!(
                    "{name}: oc-rsync {got:?}, rsync 3.5.2 {expected:?}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "(exit code, {EXTRA:?} left, deletion listed):\n{}",
        wrong.join("\n")
    );
}
