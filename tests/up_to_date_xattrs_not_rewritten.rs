//! Up-to-date files and directories keep their xattrs untouched on a resync.
//!
//! For a quick-check match upstream calls set_file_attrs() with a NULL
//! fnamecmp (generator.c:2288), and for an existing directory it does the same
//! (generator.c:1932), so set_xattr() is skipped (rsync.c:715). Xattrs that
//! differ are reported with ITEM_REPORT_XATTR and applied when the sender
//! echoes the item (receiver.c:918-923). Rewriting every up-to-date entry's
//! xattrs costs one setxattr per entry and moves its ctime, which backup tools
//! read as a change. The cells cover a push and a pull, with and without
//! incremental recursion, since directories take a different receiver path in
//! each.
//!
//! This end-to-end check is a supplement. The claim rests on the receiver's
//! apply counter test, `create_directories_applies_xattrs_only_to_a_reported_directory`
//! in the transfer crate, which runs on any filesystem with user xattrs.
//!
//! On ext4 this test would be vacuous: ext4 leaves the ctime alone when a
//! setxattr writes the value already stored, so a rewrite does not show. The
//! tree therefore lives on `/dev/shm`, and tmpfs accepts user xattrs only from
//! Linux 6.6. The test first checks that its filesystem takes user xattrs and
//! moves the ctime on an identical write, and prints a SKIP line when it does
//! not.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const CTIME_FILESYSTEM: &str = "/dev/shm";

fn oc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn ctime(path: &Path) -> (i64, i64) {
    let meta = fs::symlink_metadata(path).unwrap();
    (meta.ctime(), meta.ctime_nsec())
}

/// Runs one `-aX` transfer through the local remote-shell shim.
fn transfer(rsh: &Path, src: &Path, dest: &Path, push: bool, inc_recursive: bool) {
    let mut cmd = Command::new(oc());
    cmd.arg("-aX").arg("-e").arg(rsh);
    if !inc_recursive {
        cmd.arg("--no-inc-recursive");
    }
    cmd.arg(format!("--rsync-path={}", oc().display()));
    if push {
        cmd.arg(format!("{}/", src.display()))
            .arg(format!("localhost:{}/", dest.display()));
    } else {
        cmd.arg(format!("localhost:{}/", src.display()))
            .arg(format!("{}/", dest.display()));
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "transfer failed: {out:?}");
}

/// Waits until the filesystem's ctime clock has moved past `after`, so a
/// rewrite of the destination would show as a new ctime.
fn let_ctime_clock_pass(probe: &Path, after: (i64, i64)) {
    loop {
        fs::write(probe, b"tick").unwrap();
        if ctime(probe) > after {
            return;
        }
        std::thread::yield_now();
    }
}

/// Whether writing an xattr's current value again moves the entry's ctime.
fn identical_xattr_write_moves_ctime(entry: &Path, clock: &Path) -> bool {
    xattr::set(entry, "user.probe", b"same").unwrap();
    let before = ctime(entry);
    let_ctime_clock_pass(clock, before);
    xattr::set(entry, "user.probe", b"same").unwrap();
    let moved = ctime(entry) != before;
    xattr::remove(entry, "user.probe").unwrap();
    moved
}

#[test]
fn up_to_date_entries_keep_their_xattrs_and_ctime() {
    let Ok(temp) = tempfile::Builder::new()
        .prefix("oc-uptodate-xattr")
        .tempdir_in(CTIME_FILESYSTEM)
    else {
        test_support::capability_missing("/dev/shm is not writable");
        return;
    };
    let root = temp.path().canonicalize().unwrap();
    let src = root.join("src");
    let dir = src.join("d");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("f");
    fs::write(&file, "payload\n").unwrap();
    if xattr::set(&file, "user.foo", b"bar").is_err()
        || xattr::set(&dir, "user.foo", b"dir").is_err()
    {
        test_support::capability_missing("/dev/shm refuses user xattrs");
        return;
    }
    let probe = root.join("probe");
    if !identical_xattr_write_moves_ctime(&file, &probe) {
        test_support::capability_missing(
            "/dev/shm keeps the ctime when a setxattr rewrites the same value",
        );
        return;
    }
    // A remote shell that runs the server locally, like support/lsh.sh.
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).unwrap();

    for push in [true, false] {
        for inc_recursive in [true, false] {
            let leg = format!(
                "{}, {}",
                if push { "push" } else { "pull" },
                if inc_recursive { "inc" } else { "no-inc" }
            );
            let dest = root.join(format!("dst_{push}_{inc_recursive}"));
            fs::create_dir(&dest).unwrap();
            transfer(&rsh, &src, &dest, push, inc_recursive);
            let cells = [
                ("file", dest.join("d/f"), &b"bar"[..]),
                ("directory", dest.join("d"), &b"dir"[..]),
            ];
            let before: Vec<_> = cells.iter().map(|(_, path, _)| ctime(path)).collect();
            let_ctime_clock_pass(&probe, *before.iter().max().unwrap());

            transfer(&rsh, &src, &dest, push, inc_recursive);
            for ((kind, path, value), before) in cells.iter().zip(before) {
                assert_eq!(
                    xattr::get(path, "user.foo").unwrap().as_deref(),
                    Some(*value),
                    "{leg}: the up-to-date {kind} must keep the sender's xattr"
                );
                assert_eq!(
                    ctime(path),
                    before,
                    "{leg}: the resync rewrote an up-to-date {kind}'s xattrs"
                );
            }
        }
    }
}
