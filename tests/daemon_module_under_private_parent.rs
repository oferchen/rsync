//! A root daemon serves a module whose PARENT the drop identity cannot search.
//!
//! Upstream enters the module before it drops privileges: `change_dir()` into
//! the module (clientserver.c:1099) and `module_dirfd = open(".")` (:1105) both
//! run above the `setgid()`/`setuid()` at clientserver.c:1138/1163, and the
//! receiver then works with names relative to that working directory. A module
//! owned by the drop identity (`nobody` for a root daemon with no `uid =`) is
//! therefore served even when it sits under a 0700 directory `nobody` cannot
//! traverse, e.g. `path = /home/backup/data`.
//!
//! A receiver that re-resolves the module's absolute path after the drop fails
//! that ancestor search with `EACCES`. The push then either aborts or, worse,
//! finishes while silently skipping the root's attributes, so the test checks
//! the exit code AND that the root and the transferred entries really landed.
//!
//! Needs root: it runs directly as root, or through `sudo -n`, and skips with a
//! printed reason otherwise.
#![cfg(target_os = "linux")]
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn oc_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn running_as_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

/// The command prefix that runs a program as root, or `None` when neither
/// running as root nor holding passwordless `sudo`.
fn as_root() -> Option<Vec<&'static str>> {
    if running_as_root() {
        return Some(Vec::new());
    }
    let sudo_ok = Command::new("sudo")
        .args(["-n", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    sudo_ok.then(|| vec!["sudo", "-n"])
}

fn root_cmd(prefix: &[&str], program: &str) -> Command {
    match prefix.split_first() {
        Some((first, rest)) => {
            let mut cmd = Command::new(first);
            cmd.args(rest).arg(program);
            cmd
        }
        None => Command::new(program),
    }
}

fn run_as_root(prefix: &[&str], program: &str, args: &[&str]) {
    let status = root_cmd(prefix, program)
        .args(args)
        .status()
        .expect("spawn privileged command");
    assert!(status.success(), "{program} {args:?} failed: {status}");
}

fn backdate(path: &Path) {
    let status = Command::new("touch")
        .args(["-t", "202001010000"])
        .arg(path)
        .status()
        .expect("spawn touch");
    assert!(status.success(), "touch failed: {status}");
}

/// Hands the module back so the temp dir can go.
struct Cleanup {
    prefix: Vec<&'static str>,
    module: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let owner = format!("{}:{}", nix_like_id("-u"), nix_like_id("-g"));
        let _ = root_cmd(&self.prefix, "chown")
            .args(["-R", &owner])
            .arg(&self.module)
            .status();
    }
}

fn nix_like_id(flag: &str) -> String {
    let out = Command::new("id").arg(flag).output().expect("spawn id");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Which push a cell makes into the module.
#[derive(Clone, Copy, Debug)]
enum Cell {
    /// A plain `-a` push into an empty module.
    Plain,
    /// `-a --delete --backup --backup-dir --temp-dir` into a populated module,
    /// so the delete, backup and temp-file lookups all run after the drop.
    DeleteBackupTempDir,
    /// A plain push naming a missing ABSOLUTE `--link-dest`, whose warning
    /// shows the root the daemon re-rooted it at.
    AbsoluteLinkDest,
}

fn run_cell(cell: Cell) {
    let Some(prefix) = as_root() else {
        eprintln!("skip: needs root or passwordless sudo to run a root daemon");
        return;
    };
    // tempfile creates the directory 0700, owned by the test user: exactly the
    // parent the daemon's `nobody` identity cannot search.
    let temp = tempfile::tempdir().expect("tempdir");
    let root = fs::canonicalize(temp.path()).expect("canonicalize tempdir");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod parent");
    let src = root.join("src");
    fs::create_dir_all(src.join("sub")).expect("create src");
    fs::write(src.join("f"), b"payload\n").expect("write src file");
    backdate(&src.join("f"));
    backdate(&src.join("sub"));
    backdate(&src);
    // The client reads `src/` as the test user; only the module is `nobody`'s.
    let module = root.join("mod");
    fs::create_dir(&module).expect("create module");
    fs::set_permissions(&module, fs::Permissions::from_mode(0o755)).expect("chmod module");
    if matches!(cell, Cell::DeleteBackupTempDir) {
        fs::write(module.join("f"), b"old\n").expect("seed module file");
        fs::write(module.join("stale"), b"gone\n").expect("seed stale file");
        fs::create_dir(module.join("bak")).expect("create backup dir");
        fs::create_dir(module.join("tmpd")).expect("create temp dir");
    }
    run_as_root(
        &prefix,
        "chown",
        &["-R", "nobody:", module.to_str().expect("utf-8 path")],
    );
    // The configured spelling. The link-dest cell reaches the module through
    // the operator's own (root-owned) symlink, which upstream follows
    // (`open_no_attacker_symlinks`, util1.c:1473-1482) but never resolves in
    // `module_dir`, so the real `module_dir` differs from the resolved
    // working directory the transfer is served from.
    let module_path = if matches!(cell, Cell::AbsoluteLinkDest) {
        let link = root.join("modlink");
        run_as_root(
            &prefix,
            "ln",
            &["-s", "mod", link.to_str().expect("utf-8 path")],
        );
        link
    } else {
        module.clone()
    };

    let port = test_support::inetd_server::reserve_port().expect("reserve port");
    let conf = std::env::temp_dir().join(format!("oc-private-parent-{port}.conf"));
    fs::write(
        &conf,
        format!(
            "use chroot = no\n[m]\n\tpath = {}\n\tread only = no\n",
            module_path.display()
        ),
    )
    .expect("write config");
    let _cleanup = Cleanup {
        prefix: prefix.clone(),
        module: module.clone(),
    };
    let binary = oc_binary();
    // Each session starts as root through the same prefix, as an inetd
    // daemon would; the listener is reserved, so nothing waits for a listen.
    let command = test_support::inetd_server::InetdCommand::discarding_stderr(&binary)
        .expect("open /dev/null")
        .wrapped_by(prefix.iter().copied())
        .arg(format!("--config={}", conf.display()));
    let daemon = test_support::inetd_server::InetdServer::start_reserved(port, command)
        .expect("start root daemon");

    let mut push = Command::new(&binary);
    push.arg("-a").arg("--timeout=20");
    if matches!(cell, Cell::DeleteBackupTempDir) {
        push.args([
            "--delete",
            "--backup",
            "--backup-dir=bak",
            "--temp-dir=tmpd",
            "--exclude=/bak",
            "--exclude=/tmpd",
        ]);
    }
    if matches!(cell, Cell::AbsoluteLinkDest) {
        push.arg("--link-dest=/missing");
    }
    let out = push
        .arg(format!("{}/", src.display()))
        .arg(format!("rsync://127.0.0.1:{port}/m/"))
        .output()
        .expect("run push");
    daemon.finish().expect("daemon sessions end");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{cell:?}: upstream enters the module before the privilege drop, so a \
         0700 parent must not stop the push\nstderr:\n{stderr}"
    );
    if matches!(cell, Cell::AbsoluteLinkDest) {
        // upstream: util1.c:1364-1371 re-roots the value at `module_dir`, the
        // configured path that entering the module leaves unchanged, and
        // main.c:971 warns with it. Neither the served `.` nor the working
        // directory it resolves to is the root an operator path is sanitized
        // against.
        let want = format!(
            "--link-dest arg does not exist: {}/missing",
            module_path.display()
        );
        assert!(
            stderr.contains(&want),
            "the absolute --link-dest must be re-rooted at the real module dir\n\
             want: {want}\nstderr:\n{stderr}"
        );
    }
    // Reading back needs root too: the module lies under the test user's
    // 0700 dir, which is fine, but assert on stat only.
    let want = fs::metadata(&src).expect("stat src").mtime();
    assert_eq!(
        fs::metadata(&module).expect("stat module").mtime(),
        want,
        "the module root's mtime must be applied, not silently skipped"
    );
    assert_eq!(
        fs::metadata(module.join("sub")).expect("stat sub").mtime(),
        fs::metadata(src.join("sub")).expect("stat src sub").mtime(),
        "a nested directory's mtime must be applied"
    );
    assert_eq!(
        fs::read(module.join("f")).expect("read transferred file"),
        b"payload\n"
    );
    assert_eq!(
        fs::metadata(module.join("f")).expect("stat f").mtime(),
        fs::metadata(src.join("f")).expect("stat src f").mtime(),
        "{cell:?}: the file's mtime must be applied"
    );
    if matches!(cell, Cell::DeleteBackupTempDir) {
        assert!(
            !module.join("stale").exists(),
            "--delete must remove the stale file"
        );
        assert_eq!(
            fs::read(module.join("bak").join("f")).expect("read backup"),
            b"old\n",
            "--backup-dir must keep the replaced file"
        );
        assert_eq!(
            fs::read(module.join("bak").join("stale")).expect("read deleted backup"),
            b"gone\n",
            "--backup-dir must keep the deleted file"
        );
    }
    let _ = fs::remove_file(&conf);
}

#[test]
fn root_daemon_serves_a_module_under_a_parent_nobody_cannot_search() {
    run_cell(Cell::Plain);
}

#[test]
fn delete_backup_and_temp_dir_work_under_a_parent_nobody_cannot_search() {
    run_cell(Cell::DeleteBackupTempDir);
}

#[test]
fn an_absolute_link_dest_is_re_rooted_at_the_real_module_dir() {
    run_cell(Cell::AbsoluteLinkDest);
}

/// A module's `filter = : /.rules` is read above the requested directory by the
/// path the module is served under. The module's full path leads through a
/// directory `nobody` cannot search: opened that way the file would be passed
/// over as unreadable, the files it hides sent, and those it protects deleted.
///
/// upstream: exclude.c:785-847 setup_merge_file(), clientserver.c:1095
#[test]
fn rules_above_the_request_are_read_under_a_parent_nobody_cannot_search() {
    let Some(prefix) = as_root() else {
        eprintln!("skip: needs root or passwordless sudo to run a root daemon");
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let root = fs::canonicalize(temp.path()).expect("canonicalize tempdir");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("chmod parent");
    let (module, out, src) = (root.join("mod"), root.join("out"), root.join("src"));
    fs::create_dir_all(module.join("d/e")).expect("create module");
    fs::create_dir(&src).expect("create src");
    fs::write(module.join(".rules"), "- /d/secret\n- hidden\n").expect("write rules");
    for name in ["secret", "hidden", "open", "e/hidden", "e/open"] {
        fs::write(module.join("d").join(name), "old\n").expect("write module file");
    }
    let _cleanup = Cleanup {
        prefix: prefix.clone(),
        module: module.clone(),
    };
    run_as_root(
        &prefix,
        "chown",
        &["-R", "nobody:", module.to_str().expect("utf-8 path")],
    );
    let port = test_support::inetd_server::reserve_port().expect("reserve port");
    let conf = std::env::temp_dir().join(format!("oc-rules-above-{port}.conf"));
    fs::write(
        &conf,
        format!(
            "use chroot = no\nuid = nobody\n[m]\n\tpath = {}\n\tread only = no\n\tfilter = : /.rules\n",
            module.display()
        ),
    )
    .expect("write config");
    let binary = oc_binary();
    let command = test_support::inetd_server::InetdCommand::discarding_stderr(&binary)
        .expect("open /dev/null")
        .wrapped_by(prefix.iter().copied())
        .arg(format!("--config={}", conf.display()));
    let daemon = test_support::inetd_server::InetdServer::start_reserved(port, command)
        .expect("start root daemon");
    let url = format!("rsync://127.0.0.1:{port}/m/d/");
    let copy = |options: &[&str], from: &str, to: &str| {
        Command::new(&binary)
            .arg("--timeout=20")
            .args(options)
            .args([from, to])
            .output()
            .expect("run client")
    };
    let pull = copy(&["-r"], &url, &format!("{}/", out.display()));
    let push = copy(&["-r", "--delete"], &format!("{}/", src.display()), &url);
    daemon.finish().expect("daemon sessions end");
    let present = |dir: &Path| {
        ["secret", "hidden", "open", "e/hidden", "e/open"]
            .into_iter()
            .filter(|name| dir.join(name).exists())
            .collect::<Vec<_>>()
    };
    assert_eq!(pull.status.code(), Some(0), "{pull:?}");
    assert_eq!(present(&out), ["open", "e/open"], "{pull:?}");
    assert_eq!(push.status.code(), Some(0), "{push:?}");
    let kept = ["secret", "hidden", "e/hidden"];
    assert_eq!(present(&module.join("d")), kept, "{push:?}");
}

/// The other half of upstream's module entry: a symlink in the module path
/// owned by neither root nor the daemon is refused, and the module is not
/// served at all (`@ERROR: chdir failed`). Falling back to the absolute path
/// instead reached the module through the very link the walk refused.
///
/// upstream: util1.c:1473-1482 (`open_no_attacker_symlinks_dirfd`),
/// clientserver.c:1099-1100 `path_failure()`
#[test]
fn a_module_path_through_another_uids_symlink_is_refused() {
    let Some(prefix) = as_root() else {
        eprintln!("skip: needs root or passwordless sudo to run a root daemon");
        return;
    };
    if running_as_root() {
        eprintln!("skip: the symlink must belong to a uid other than root");
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let root = fs::canonicalize(temp.path()).expect("canonicalize tempdir");
    let src = root.join("src");
    fs::create_dir(&src).expect("create src");
    fs::write(src.join("f"), b"payload\n").expect("write src file");
    let module = root.join("mod");
    fs::create_dir(&module).expect("create module");
    fs::set_permissions(&module, fs::Permissions::from_mode(0o777)).expect("chmod module");
    // Owned by the test user: an "attacker" uid as far as the daemon goes.
    let link = root.join("modlink");
    std::os::unix::fs::symlink("mod", &link).expect("link module");

    let port = test_support::inetd_server::reserve_port().expect("reserve port");
    let conf = std::env::temp_dir().join(format!("oc-attacker-link-{port}.conf"));
    fs::write(
        &conf,
        format!(
            "use chroot = no\n[m]\n\tpath = {}\n\tread only = no\n",
            link.display()
        ),
    )
    .expect("write config");
    let _cleanup = Cleanup {
        prefix: prefix.clone(),
        module: module.clone(),
    };
    let binary = oc_binary();
    // Each session starts as root through the same prefix, as an inetd
    // daemon would; the listener is reserved, so nothing waits for a listen.
    let command = test_support::inetd_server::InetdCommand::discarding_stderr(&binary)
        .expect("open /dev/null")
        .wrapped_by(prefix.iter().copied())
        .arg(format!("--config={}", conf.display()));
    let daemon = test_support::inetd_server::InetdServer::start_reserved(port, command)
        .expect("start root daemon");

    let out = Command::new(&binary)
        .args(["-a", "--timeout=20"])
        .arg(format!("{}/", src.display()))
        .arg(format!("rsync://127.0.0.1:{port}/m/"))
        .output()
        .expect("run push");
    daemon.finish().expect("daemon sessions end");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("@ERROR: chdir failed"),
        "a module reached through another uid's symlink must be refused\nstderr:\n{stderr}"
    );
    assert!(
        !module.join("f").exists(),
        "nothing may land through the refused link"
    );
    let _ = fs::remove_file(&conf);
}
