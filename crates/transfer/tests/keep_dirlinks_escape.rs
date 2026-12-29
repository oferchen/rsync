//! `-K` through a destination dirlink whose relative target climbs out of the
//! tree: every name below it is refused with `ELOOP`, as rsync 3.5.2 does.
//!
//! `-K` only decides that the dirlink is a directory. The names below it - the
//! delete pass's unlink, a file's stat and a subdirectory's mkdir - resolve
//! their parent through the secure walk on a receiver, which refuses the `..`
//! above the destination. Measured against rsync 3.5.2 (`-rK --delete`): the
//! three lines below, exit 23, and nothing outside the destination changed.
//!
//! upstream: `syscall.c:136-150` `secure_relpath_active()`,
//! `syscall.c:1250-1289` `do_unlink_at()`, `syscall.c:2743` `do_xstat_at()`,
//! `generator.c:2697-2703` (`failed to stat`), `generator.c:2309-2323`
//! (`mkdir ... failed`).
#![cfg(unix)]
use std::fs;
use std::path::Path;

use rustix::io::Errno;
use test_support::{CliOutput, OcRsyncCliRunner, create_tempdir, require_binaries};

fn eloop() -> String {
    let error = std::io::Error::from_raw_os_error(Errno::LOOP.raw_os_error());
    logging::upstream_errno_text(&error)
}

fn run(root: &Path, extra: &[&str]) -> CliOutput {
    OcRsyncCliRunner::new()
        .arg("-rK")
        .args(extra)
        .arg(format!("{}/", root.join("src").display()))
        .arg(format!("{}/", root.join("dst").display()))
        .run()
        .expect("transfer run")
}

fn assert_lines(out: &CliOutput, expected: &[String]) {
    let stderr = out.stderr_str();
    for line in expected {
        assert_eq!(
            stderr.lines().filter(|l| l.contains(line.as_str())).count(),
            1,
            "{line}, stderr:\n{stderr}"
        );
    }
}

#[test]
fn delete_stat_and_mkdir_below_an_escaping_dirlink_are_refused() {
    require_binaries!("oc-rsync");
    let tmp = create_tempdir();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/a/b")).expect("mkdir src");
    fs::write(root.join("src/a/b/keep"), b"keep").expect("write keep");
    fs::write(root.join("src/a/top"), b"top").expect("write top");
    fs::create_dir_all(root.join("outside/b")).expect("mkdir outside");
    fs::write(root.join("outside/extra"), b"x").expect("write extra");
    fs::write(root.join("outside/b/doomed"), b"x").expect("write doomed");
    fs::create_dir(root.join("dst")).expect("mkdir dst");
    std::os::unix::fs::symlink("../outside", root.join("dst/a")).expect("dirlink");

    let out = run(root, &["--delete"]);

    out.assert_exit(23);
    let dst = root.join("dst");
    let e = eloop();
    assert_lines(
        &out,
        &[
            format!("delete_file: unlink(a/extra) failed: {e}"),
            format!(
                "recv_generator: failed to stat \"{}/a/top\": {e}",
                dst.display()
            ),
            format!(
                "recv_generator: mkdir \"{}/a/b\" failed: {e}",
                dst.display()
            ),
            "*** Skipping any contents from this failed directory ***".to_owned(),
        ],
    );
    for kept in ["extra", "b/doomed"] {
        assert!(
            root.join("outside").join(kept).exists(),
            "{kept} was deleted"
        );
    }
    for absent in ["top", "b/keep"] {
        assert!(
            !root.join("outside").join(absent).exists(),
            "{absent} escaped"
        );
    }
}

/// A directory below the escaping dirlink that already exists outside the
/// tree: its stat is refused, so the generator tries to create it and reports
/// the mkdir, not a stat of its contents.
#[test]
fn a_directory_below_an_escaping_dirlink_reports_its_mkdir() {
    require_binaries!("oc-rsync");
    let tmp = create_tempdir();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/x/a")).expect("mkdir src");
    fs::write(root.join("src/x/a/f"), b"f").expect("write f");
    fs::create_dir_all(root.join("outside/a")).expect("mkdir outside/a");
    fs::create_dir(root.join("dst")).expect("mkdir dst");
    std::os::unix::fs::symlink("../outside", root.join("dst/x")).expect("dirlink");

    let out = run(root, &[]);

    out.assert_exit(23);
    let e = eloop();
    assert_lines(
        &out,
        &[format!(
            "recv_generator: mkdir \"{}/x/a\" failed: {e}",
            root.join("dst").display()
        )],
    );
    assert!(
        !out.stderr_str().contains("failed to stat"),
        "{}",
        out.stderr_str()
    );
    assert!(!root.join("outside/a/f").exists(), "f escaped");
}
