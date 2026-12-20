//! A `--fake-super` receiver given `-A` and `-X` keeps the ACL it stashed.
//!
//! Under `--fake-super` the receiver stores a received ACL in the
//! `user.rsync.%aacl` xattr (upstream acls.c:1228 set_rsync_acl()). That name is
//! never in the sender's xattr list, and applying the list removes every name
//! missing from it except `%stat` (xattrs.c:1087). Upstream therefore applies the
//! list first (rsync.c:716 set_xattr()) and the ACL after it (rsync.c:801
//! set_acl_fdat()); in the other order the stash, and so the file's ACL, is lost.
//! The cells cover a new file (the commit after the data transfer) and an
//! up-to-date one (the quick-check match), on a push and on a pull.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const STASH: &str = "user.rsync.%aacl";

fn oc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// Runs one `-aAX` transfer with the receiving side under `--fake-super`.
fn transfer(rsh: &Path, src: &Path, dest: &Path, push: bool) {
    let mut cmd = Command::new(oc());
    cmd.arg("-aAX").arg("-e").arg(rsh);
    cmd.arg(format!("--rsync-path={}", oc().display()));
    if push {
        cmd.arg("-M--fake-super")
            .arg(format!("{}/", src.display()))
            .arg(format!("localhost:{}/", dest.display()));
    } else {
        cmd.arg("--fake-super")
            .arg(format!("localhost:{}/", src.display()))
            .arg(format!("{}/", dest.display()));
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "transfer failed: {out:?}");
}

#[test]
fn fake_super_acl_stash_survives_the_xattr_list() {
    let Some(setfacl) = test_support::require_tool("setfacl") else {
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    let file = src.join("f");
    fs::write(&file, "payload\n").unwrap();
    if xattr::set(&file, "user.foo", b"bar").is_err()
        || !Command::new(setfacl)
            .args(["-m", "u:nobody:r"])
            .arg(&file)
            .status()
            .unwrap()
            .success()
    {
        test_support::capability_missing("the filesystem refuses user xattrs or POSIX ACLs");
        return;
    }
    // A remote shell that runs the server locally, like support/lsh.sh.
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).unwrap();

    for push in [true, false] {
        let leg = if push { "push" } else { "pull" };
        let dest = root.join(format!("dst_{leg}"));
        fs::create_dir(&dest).unwrap();
        for state in ["new", "up to date"] {
            transfer(&rsh, &src, &dest, push);
            let got = dest.join("f");
            assert_eq!(
                xattr::get(&got, "user.foo").unwrap().as_deref(),
                Some(&b"bar"[..]),
                "{leg}, {state} file: the sender's xattr must land"
            );
            assert!(
                xattr::get(&got, STASH).unwrap().is_some(),
                "{leg}, {state} file: the --fake-super ACL stash was removed, losing the ACL"
            );
        }
    }
}
