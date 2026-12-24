//! A client may not name a directory that the module hides as its basis.
//!
//! `--copy-dest` and `--link-dest` put a file of the basis directory under the
//! pushed name when it has the size and time of the client's file. If the
//! daemon accepted a hidden directory, the client could then pull what the
//! module does not show.
//!
//! upstream: main.c:1261-1288 do_server_recv(). The rows say what oc-rsync
//! does. `docs/differences-from-rsync-3.5.2.md` lists where that differs.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use test_support::oc_daemon::OcDaemon;
use test_support::oc_rsync_bin;

const REFUSED: &str = "Your options have been rejected by the server.";
const OPTIONS: [&str; 3] = ["--copy-dest", "--link-dest", "--compare-dest"];

/// A client's file `f`, and a module that holds other contents of the same
/// size and time in every other directory.
struct Cell {
    temp: tempfile::TempDir,
}

impl Cell {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        for (name, contents) in [
            ("src/f", "client"),
            ("mod/secret/f", "hidden"),
            ("mod/sub/secret/f", "subhid"),
            ("mod/secret/deep/f", "deepfl"),
            ("mod/secret/ok/f", "okfile"),
            ("mod/open/f", "opened"),
            ("mod/sub/open/f", "subopn"),
        ] {
            let path = temp.path().join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
            fs::write(&path, contents).expect("write file");
            let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            let file = fs::File::options().write(true).open(&path).expect("open");
            file.set_modified(time).expect("set the time");
        }
        for (target, link) in [("secret", "link"), ("sub/secret", "up")] {
            let link = temp.path().join("mod").join(link);
            std::os::unix::fs::symlink(target, link).expect("symlink");
        }
        Self { temp }
    }

    fn path(&self, name: &str) -> String {
        self.temp.path().join(name).display().to_string()
    }

    /// Writes a config whose module serves `path` and holds the line `rule`.
    fn config(&self, path: &str, rule: &str) -> String {
        let config = self.path("rsyncd.conf");
        let log = self.path("log");
        let text = format!(
            "log file = {log}\nuse chroot = no\n[m]\npath = {path}\nread only = no\n{rule}\n"
        );
        fs::write(&config, text).expect("write config");
        config
    }

    /// Pushes `src/f` to `dest` below the module.
    fn push(&self, config: &str, options: &[&str], dest: &str) -> Output {
        let daemon = OcDaemon::builder(Path::new(config))
            .spawn()
            .expect("spawn daemon");
        Command::new(oc_rsync_bin())
            .arg("-t")
            .args(options)
            .arg(self.path("src/f"))
            .arg(format!("rsync://127.0.0.1:{}/m/{dest}", daemon.port()))
            .output()
            .expect("run client")
    }

    fn assert_refused(&self, label: &str, out: &Output, dest: &str) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !self.temp.path().join(dest).exists(),
            "{label}: {dest} came"
        );
        assert_eq!(out.status.code(), Some(1), "{label}: {stderr}");
        assert!(stderr.contains(REFUSED), "{label}: {stderr}");
    }
}

#[test]
fn a_hidden_basis_directory_is_refused_in_every_spelling() {
    for option in OPTIONS {
        for (rule, name, dest) in [
            ("exclude = /secret", "/secret", ""),
            ("exclude = /secret", "/x/../secret", ""),
            ("exclude = /secret", "secret", ""),
            ("exclude = /secret", "x/../secret", ""),
            ("exclude = /secret", "/secret", "sub/"),
            ("exclude = /sub/secret", "/sub/secret", ""),
            ("exclude = /sub/secret", "secret", "sub/"),
            ("exclude = /sub/secret", "x/../secret", "sub/"),
            ("exclude = secret", "/secret", ""),
            // A hidden directory hides everything below it.
            ("exclude = /sub", "/sub/secret", ""),
            ("exclude = /secret", "/secret/deep", ""),
            // Also what is included below it.
            ("filter = + /secret/ok - /secret", "/secret/ok", ""),
            ("filter = + /secret/ok/*** - /secret/***", "/secret/ok", ""),
            (
                "filter = + /secret/ok/*** - /secret/***",
                "/secret/deep",
                "",
            ),
            (
                "filter = + /secret + /secret/ok/*** - /secret/***",
                "/secret/deep",
                "",
            ),
            ("exclude = /secret/", "/secret/deep", ""),
            ("exclude = /secret/***", "/secret", ""),
            ("exclude = /secret/***", "/secret/deep", ""),
            ("filter = + /f + /open/*** - *", "/secret", ""),
            // `..` is judged by the directory it leads to.
            ("exclude = /secret", "../secret", "sub/"),
            ("exclude = /open", "../open", "sub/"),
            ("exclude = secret", "secret", "sub/"),
            ("filter = - /secret", "/secret", ""),
        ] {
            let cell = Cell::new();
            let config = cell.config(&cell.path("mod"), rule);
            let basis = format!("{option}={name}");
            let out = cell.push(&config, &[&basis], dest);
            let label = format!("{rule}, {basis}, m/{dest}");
            cell.assert_refused(&label, &out, &format!("mod/{dest}f"));
        }
    }
}

/// A rule of a module with `path = /` begins at the root of the filesystem.
#[test]
fn a_hidden_basis_directory_is_refused_below_the_root_module() {
    for option in OPTIONS {
        for relative in [true, false] {
            let cell = Cell::new();
            let hidden = cell.path("mod/secret");
            let config = cell.config("/", &format!("exclude = {hidden}"));
            let name = if relative { "secret" } else { &hidden };
            let basis = format!("{option}={name}");
            let dest = cell.path("mod/");
            let out = cell.push(&config, &[&basis], dest.trim_start_matches('/'));
            cell.assert_refused(&basis, &out, "mod/f");
        }
    }
}

/// Without these, a daemon that refuses every basis directory would pass.
#[test]
fn a_visible_basis_directory_is_used() {
    for (rule, name, dest, contents) in [
        ("exclude = /secret", "/open", "", "opened"),
        ("exclude = /secret", "open", "", "opened"),
        ("exclude = /secret", "../open", "sub/", "opened"),
        ("exclude = /secret", "/sub/secret", "", "subhid"),
        ("exclude = /sub/secret", "/secret", "", "hidden"),
        // Below `sub/` these name `sub/secret`, which no rule hides.
        ("exclude = /secret", "secret", "sub/", "subhid"),
        ("exclude = /secret", "x/../secret", "sub/", "subhid"),
        // `..` is judged by the directory it leads to.
        ("exclude = /sub/secret", "../secret", "sub/", "hidden"),
        ("exclude = /sub/open", "../open", "sub/", "opened"),
        // An include counts when no parent is hidden.
        (
            "filter = + /secret + /secret/ok/*** - /secret/***",
            "/secret/ok",
            "",
            "okfile",
        ),
        ("filter = + /f + /open/*** - *", "/open", "", "opened"),
        ("filter = + /f + /open/*** - *", "open", "", "opened"),
        // A link is judged by its own name, for a direct pull too.
        ("exclude = /secret", "/link", "", "hidden"),
        // `..` drops the name before it, also when that is a link. The rules
        // judge the shortened name, and the same name is opened.
        ("exclude = /secret", "/up/../open", "", "opened"),
        // Holds no `f`, so the client's file is sent.
        ("exclude = /secret", "/", "", "client"),
    ] {
        let cell = Cell::new();
        let config = cell.config(&cell.path("mod"), rule);
        let basis = format!("--copy-dest={name}");
        let out = cell.push(&config, &[&basis], dest);
        let label = format!("{rule}, {basis}, m/{dest}");
        assert!(
            out.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let found = fs::read_to_string(cell.path(&format!("mod/{dest}f"))).expect("read f");
        assert_eq!(found, contents, "{label}");
    }
}

/// upstream: main.c:1276-1284 refuses an absolute `--partial-dir` alike.
#[test]
fn a_hidden_absolute_partial_dir_is_refused_with_the_reason() {
    let cell = Cell::new();
    let config = cell.config(&cell.path("mod"), "exclude = /secret");
    let out = cell.push(&config, &["--partial-dir=/secret"], "");
    cell.assert_refused("--partial-dir=/secret", &out, "mod/f");
}

/// A daemon that a remote shell starts reports the refusal on another way.
#[test]
fn a_daemon_over_a_remote_shell_refuses_a_hidden_basis_directory() {
    use std::os::unix::fs::PermissionsExt;

    let cell = Cell::new();
    let config = cell.config(&cell.path("mod"), "exclude = /secret");
    let shell = cell.path("shell");
    let daemon = oc_rsync_bin();
    let script = format!(
        "#!/bin/sh\nexec '{}' --server --daemon '--config={config}' .\n",
        daemon.display()
    );
    fs::write(&shell, script).expect("write shell");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = Command::new(oc_rsync_bin())
        .args(["-t", "--copy-dest=/secret", "-e", &shell])
        .args([cell.path("src/f"), "h::m/".to_owned()])
        .output()
        .expect("run client");
    cell.assert_refused("remote shell", &out, "mod/f");
}
