//! An up-to-date file's xattrs are not rewritten on a resync.
//!
//! For a quick-check match upstream calls set_file_attrs() with a NULL
//! fnamecmp (generator.c:2288), so set_xattr() is skipped (rsync.c:715). Xattrs
//! that differ are reported with ITEM_REPORT_XATTR and applied when the sender
//! echoes the item (receiver.c:918-920). Rewriting every up-to-date file's
//! xattrs costs one setxattr per file and moves its ctime, which backup tools
//! read as a change.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

fn oc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn ctime(path: &Path) -> (i64, i64) {
    let meta = fs::symlink_metadata(path).unwrap();
    (meta.ctime(), meta.ctime_nsec())
}

/// Runs one `-aX` transfer through the local remote-shell shim.
fn transfer(rsh: &Path, src: &Path, dest: &Path, push: bool) {
    let mut cmd = Command::new(oc());
    cmd.arg("-aX").arg("-e").arg(rsh);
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

#[test]
fn up_to_date_file_xattrs_are_not_rewritten() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    let file = src.join("f");
    fs::write(&file, "payload\n").unwrap();
    if xattr::set(&file, "user.foo", b"bar").is_err() {
        test_support::capability_missing("the filesystem refuses user xattrs");
        return;
    }
    // A remote shell that runs the server locally, like support/lsh.sh.
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).unwrap();
    let probe = root.join("probe");

    for push in [true, false] {
        let leg = if push { "push" } else { "pull" };
        let dest = root.join(format!("dst_{leg}"));
        fs::create_dir(&dest).unwrap();
        transfer(&rsh, &src, &dest, push);
        let got = dest.join("f");
        let before = ctime(&got);
        let_ctime_clock_pass(&probe, before);

        transfer(&rsh, &src, &dest, push);
        assert_eq!(
            xattr::get(&got, "user.foo").unwrap().as_deref(),
            Some(&b"bar"[..]),
            "{leg}: the up-to-date file must keep the sender's xattr"
        );
        assert_eq!(
            ctime(&got),
            before,
            "{leg}: the resync rewrote an up-to-date file's xattrs"
        );
    }
}
