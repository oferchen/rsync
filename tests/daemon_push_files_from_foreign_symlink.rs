//! A push to a daemon refuses a `--files-from` name that goes through a
//! symlink of another user.
//!
//! upstream: 3.5.2 `filesfrom_owner_walk_active()` (syscall.c:149-154) tests
//! `!am_daemon`, and a client that pushes to a daemon is not the daemon. Its
//! `link_stat()` of the name therefore refuses the link, prints `Too many
//! levels of symbolic links` and exits 23 after sending the other names. The
//! expected results were measured with rsync 3.5.2.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use test_support::oc_rsync_bin;

/// Pushes the names `plain` and `link/f` to a daemon module and returns the
/// exit code and stderr.
fn push_the_list(root: &Path, extra: &[&str]) -> (i32, String) {
    let binary = oc_rsync_bin();
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "use chroot = no\nreverse lookup = no\n[dst]\npath = {}/dst\nread only = no\n",
            root.display()
        ),
    )
    .expect("write rsyncd.conf");
    let rsh = root.join("rsh.sh");
    fs::write(
        &rsh,
        format!(
            "#!/bin/sh\nexec '{}' --server --daemon '--config={}' .\n",
            binary.display(),
            config.display()
        ),
    )
    .expect("write rsh");
    fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
    fs::write(root.join("list"), "plain\nlink/f\n").expect("write the list");
    let output = Command::new(&binary)
        .args(["-a", "--timeout=60"])
        .args(extra)
        .arg(format!("--files-from={}/list", root.display()))
        .arg("-e")
        .arg(&rsh)
        .arg(format!("{}/src/", root.display()))
        .arg("localhost::dst/")
        .output()
        .expect("run oc-rsync");
    (
        output.status.code().expect("an exit code"),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// `src/link` leads to `src/real`, which holds `f`.
fn fixture() -> TempDir {
    let temp = TempDir::new().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir_all(src.join("real")).expect("create src/real");
    fs::write(src.join("plain"), "plain").expect("write plain");
    fs::write(src.join("real/f"), "behind").expect("write f");
    symlink("real", src.join("link")).expect("link src/link");
    fs::create_dir(temp.path().join("dst")).expect("create dst");
    temp
}

/// Gives `link` to another user. This needs passwordless `sudo -n`; a host
/// without it fails the test instead of skipping it.
fn give_away(link: &Path) {
    let status = Command::new("sudo")
        .args(["-n", "chown", "-h", "nobody"])
        .arg(link)
        .status()
        .expect("run sudo");
    assert!(
        status.success(),
        "this test needs passwordless `sudo -n chown -h nobody`: {status}"
    );
    let owner = fs::symlink_metadata(link).expect("lstat the link").uid();
    let parent = link.parent().expect("a parent directory");
    let own = fs::metadata(parent).expect("stat src").uid();
    assert!(
        owner != 0 && owner != own,
        "the link must belong to another user, not to {owner}"
    );
}

#[test]
fn a_listed_name_through_a_symlink_of_another_user_is_refused() {
    for extra in [&[][..], &["--remove-source-files"]] {
        let temp = fixture();
        let root = temp.path();
        give_away(&root.join("src/link"));
        let (code, stderr) = push_the_list(root, extra);
        assert_eq!(code, 23, "{extra:?}: {stderr}");
        // The text between the two parts is strerror(ELOOP), which differs
        // between glibc and musl.
        let refusal = format!("link_stat \"{}/src/link/f\" failed: ", root.display());
        assert!(
            stderr
                .lines()
                .any(|line| line.contains(&refusal) && line.ends_with(" (40)")),
            "{extra:?}: {stderr}"
        );
        let sent: Vec<_> = fs::read_dir(root.join("dst"))
            .expect("read dst")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        assert_eq!(sent, ["plain"], "{extra:?}: only `plain` is sent");
        assert_eq!(
            fs::read(root.join("src/real/f")).expect("the file behind the link"),
            b"behind",
            "{extra:?}"
        );
    }
}

/// Control: the same name through the user's own symlink is sent.
#[test]
fn a_listed_name_through_the_users_own_symlink_is_sent() {
    let temp = fixture();
    let (code, stderr) = push_the_list(temp.path(), &[]);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(
        fs::read(temp.path().join("dst/link/f")).expect("the copy"),
        b"behind"
    );
}
