//! A destination stat that fails for a reason other than ENOENT is reported
//! only after the `--*-dest` directories had their turn.
//!
//! upstream: generator.c:2196-2265 - `try_dests_reg()` runs whenever
//! `statret != 0`, whatever the errno. It has three outcomes:
//!
//! - `-2`: the file was linked or copied, nothing more is said about it;
//! - `>= 0`: a basis that fails the quick check, `statret = 0`, and the file
//!   is transferred against it;
//! - `-1`: nothing usable (or the copy failed), so the stat failure is
//!   reported with `recv_generator: failed to stat`.
//!
//! The fixture makes the stat fail with ELOOP: `dest/a` is a symlink leading
//! out of the destination and the entry is `a/b/f` under `-R
//! --no-implied-dirs`, so `a` is never replaced. The expected lines are the
//! ones rsync 3.5.2 printed for each cell on Linux, pull, push and daemon push
//! alike.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use rustix::io::Errno;
use test_support::oc_daemon::OcDaemon;
use test_support::{
    CliOutput, LSH_STUB_BIN, LshRunnerStub, OcRsyncCliRunner, create_tempdir, require_binaries,
};

#[derive(Clone, Copy, Debug)]
enum Leg {
    Pull,
    Push,
    Daemon,
}

const LEGS: [Leg; 3] = [Leg::Pull, Leg::Push, Leg::Daemon];

/// What the alternate directory holds for `a/b/f`.
#[derive(Clone, Copy, Debug)]
enum Alt {
    /// An identical file: `try_dests_reg()` links or copies it (`-2`), or
    /// the copy fails (`-1`).
    Same,
    /// A file that fails the quick check: a delta basis (`>= 0`).
    Differs,
    /// No file: nothing found (`-1`).
    Missing,
}

/// `": strerror(errno) (errno)"` as `rsyserr()` prints it on this platform.
///
/// upstream: log.c:584-585 `rsyserr()` - `": %s (%d)"`.
fn errno_text(errno: Errno) -> String {
    let error = std::io::Error::from_raw_os_error(errno.raw_os_error());
    format!(": {}", logging::upstream_errno_text(&error))
}

/// Builds `src/a/b/f`, `alt/a/b/f` per `alt`, and `dest/a -> outside`.
fn fixture(root: &Path, alt: Alt) {
    fs::create_dir_all(root.join("src/a/b")).expect("mkdir src");
    fs::create_dir_all(root.join("alt/a/b")).expect("mkdir alt");
    fs::create_dir_all(root.join("outside/b")).expect("mkdir outside");
    fs::create_dir_all(root.join("dest")).expect("mkdir dest");
    fs::write(root.join("src/a/b/f"), b"payload\n").expect("write src");
    match alt {
        Alt::Same => fs::write(root.join("alt/a/b/f"), b"payload\n").expect("write alt"),
        Alt::Differs => fs::write(root.join("alt/a/b/f"), b"longer basis\n").expect("write alt"),
        Alt::Missing => {}
    }
    let past = filetime::FileTime::from_unix_time(1_577_836_800, 0);
    for file in ["src/a/b/f", "alt/a/b/f"] {
        if root.join(file).exists() {
            test_support::file_times::set_file_mtime(root.join(file), past).expect("date file");
        }
    }
    std::os::unix::fs::symlink(root.join("outside"), root.join("dest/a")).expect("plant symlink");
}

/// Runs one `-rtpi -R --no-implied-dirs --<kind>-dest` transfer of `a/b/f`.
fn transfer(root: &Path, leg: Leg, kind: &str) -> CliOutput {
    let runner =
        OcRsyncCliRunner::new()
            .cwd(root.join("src"))
            .args(["-rtpi", "-R", "--no-implied-dirs"]);
    let rsh = |runner: OcRsyncCliRunner| {
        let stub = LshRunnerStub::locate().expect("lsh-stub located");
        runner
            .arg(format!("--rsh={}", stub.path().display()))
            .arg(format!(
                "--rsync-path={}",
                test_support::oc_rsync_bin().display()
            ))
    };
    let alt = format!("--{kind}-dest={}", root.join("alt").display());
    let dest = root.join("dest");
    match leg {
        Leg::Pull => rsh(runner)
            .arg(alt)
            .arg(format!("localhost:{}/./a/b/f", root.join("src").display()))
            .arg(format!("{}/", dest.display())),
        Leg::Push => rsh(runner)
            .arg(alt)
            .arg("a/b/f")
            .arg(format!("localhost:{}/", dest.display())),
        Leg::Daemon => return run_daemon(root, kind),
    }
    .run()
    .expect("transfer run")
}

/// The daemon leg: the module is `dest`, and a daemon resolves `--*-dest`
/// beneath the module, so the alternate tree is copied in as `.alt`.
fn run_daemon(root: &Path, kind: &str) -> CliOutput {
    let module = root.join("dest");
    copy_tree(&root.join("alt"), &module.join(".alt"));
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!(
            "pid file = {}\nuse chroot = false\n\n[m]\npath = {}\nread only = false\n",
            root.join("rsyncd.pid").display(),
            module.display()
        ),
    )
    .expect("write config");
    let daemon = OcDaemon::builder(&config).spawn().expect("spawn daemon");
    OcRsyncCliRunner::new()
        .cwd(root.join("src"))
        .args(["-rtpi", "-R", "--no-implied-dirs"])
        .arg(format!("--{kind}-dest=.alt"))
        .arg("a/b/f")
        .arg(format!("rsync://127.0.0.1:{}/m/", daemon.port()))
        .run()
        .expect("daemon transfer run")
}

/// Gives `link` to `nobody` with `sudo -n chown -h`; false when the host
/// grants no such privilege.
fn chown_to_nobody(link: &Path) -> bool {
    std::process::Command::new("sudo")
        .args(["-n", "chown", "-h", "nobody"])
        .arg(link)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir copy");
    for entry in fs::read_dir(from).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).expect("copy file");
            let mtime = filetime::FileTime::from_system_time(
                entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .expect("mtime"),
            );
            test_support::file_times::set_file_mtime(&target, mtime).expect("date copy");
        }
    }
}

/// Index of the only stderr line holding every needle, or `None` if absent.
fn line_of(out: &CliOutput, needles: &[&str]) -> Option<usize> {
    let hits: Vec<usize> = out
        .stderr_str()
        .lines()
        .enumerate()
        .filter(|(_, line)| needles.iter().all(|n| line.contains(n)))
        .map(|(i, _)| i)
        .collect();
    assert!(
        hits.len() <= 1,
        "{needles:?} printed {} times, stderr:\n{}",
        hits.len(),
        out.stderr_str()
    );
    hits.first().copied()
}

const STAT_LINE: &str = "recv_generator: failed to stat \"";
const MKSTEMP_LINE: &str = "mkstemp \"";

/// A failed `--copy-dest` copy is `-1`: the copy's mkstemp line comes first,
/// then the stat failure. The daemon leg's link is module-anchored, so its
/// `--link-dest` falls back to the same failing copy.
#[test]
fn a_failed_alt_dest_copy_reports_mkstemp_then_the_stat_failure() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let eloop = errno_text(Errno::LOOP);
    let cells = LEGS
        .iter()
        .map(|&leg| (leg, "copy"))
        .chain([(Leg::Daemon, "link")]);
    for (leg, kind) in cells {
        let tmp = create_tempdir();
        fixture(tmp.path(), Alt::Same);
        let out = transfer(tmp.path(), leg, kind);
        out.assert_exit(23);
        let mkstemp = line_of(&out, &[MKSTEMP_LINE, "/.f.", &eloop])
            .unwrap_or_else(|| panic!("{leg:?} {kind}: no mkstemp line:\n{}", out.stderr_str()));
        let stat = line_of(&out, &[STAT_LINE, &eloop])
            .unwrap_or_else(|| panic!("{leg:?} {kind}: no stat line:\n{}", out.stderr_str()));
        assert!(
            mkstemp < stat,
            "{leg:?} {kind}: the stat failure follows the copy attempt:\n{}",
            out.stderr_str()
        );
        assert!(
            !tmp.path().join("outside/b/f").exists(),
            "{leg:?} {kind}: nothing written through the symlink"
        );
    }
}

/// A `--link-dest` link is `-2`: a non-daemon receiver follows the
/// self-owned symlink on both ends (syscall.c:1145-1200), the link lands,
/// and no stat failure is reported. Pull only: the `--server` receiver of a
/// push runs under oc's Landlock allowlist, which denies the link outside
/// the destination.
#[test]
fn a_linked_alt_dest_file_reports_no_stat_failure() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let tmp = create_tempdir();
    fixture(tmp.path(), Alt::Same);
    let out = transfer(tmp.path(), Leg::Pull, "link");
    out.assert_exit(23);
    assert_eq!(
        line_of(&out, &[STAT_LINE]),
        None,
        "a linked file is settled, stderr:\n{}",
        out.stderr_str()
    );
    let linked = fs::metadata(tmp.path().join("outside/b/f"))
        .unwrap_or_else(|e| panic!("link missing ({e}), stderr:\n{}", out.stderr_str()));
    assert_eq!(linked.nlink(), 2, "hard link to the alt file");
}

/// A basis that fails the quick check is `>= 0`: the file is transferred
/// against it, so the receiver's own mkstemp fails and no stat failure is
/// reported.
#[test]
fn a_delta_basis_in_the_alt_dest_is_transferred_without_a_stat_failure() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let eloop = errno_text(Errno::LOOP);
    for leg in LEGS {
        for kind in ["copy", "link"] {
            let tmp = create_tempdir();
            fixture(tmp.path(), Alt::Differs);
            let out = transfer(tmp.path(), leg, kind);
            out.assert_exit(23);
            assert_eq!(
                line_of(&out, &[STAT_LINE]),
                None,
                "{leg:?} {kind}: a basis was found, stderr:\n{}",
                out.stderr_str()
            );
            assert!(
                line_of(&out, &[MKSTEMP_LINE, "/.f.", &eloop]).is_some(),
                "{leg:?} {kind}: the file was transferred, stderr:\n{}",
                out.stderr_str()
            );
        }
    }
}

/// Nothing in the alternate directory is `-1`: the stat failure is still
/// reported, and nothing is attempted.
#[test]
fn an_empty_alt_dest_still_reports_the_stat_failure() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let eloop = errno_text(Errno::LOOP);
    for leg in LEGS {
        for kind in ["copy", "link"] {
            let tmp = create_tempdir();
            fixture(tmp.path(), Alt::Missing);
            let out = transfer(tmp.path(), leg, kind);
            out.assert_exit(23);
            assert!(
                line_of(&out, &[STAT_LINE, &eloop]).is_some(),
                "{leg:?} {kind}: stderr:\n{}",
                out.stderr_str()
            );
            assert_eq!(
                line_of(&out, &[MKSTEMP_LINE]),
                None,
                "{leg:?} {kind}: stderr:\n{}",
                out.stderr_str()
            );
        }
    }
}
/// A `--link-dest` push below a destination symlink owned by another user.
/// The server refuses to follow it and prints rsync 3.5.2's four lines in the
/// order they are produced: the mkdir failure, the ownership refusal (sent
/// through the session outbox), the failed copy's mkstemp, then the stat
/// failure.
///
/// upstream: log.c rwrite() writes each line when it is produced.
#[test]
fn a_foreign_destination_symlink_reports_its_lines_in_production_order() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    let eloop = errno_text(Errno::LOOP);
    let tmp = create_tempdir();
    fixture(tmp.path(), Alt::Same);
    if !chown_to_nobody(&tmp.path().join("dest/a")) {
        eprintln!("SKIP a_foreign_destination_symlink: sudo -n chown is not available");
        return;
    }
    let out = transfer(tmp.path(), Leg::Push, "link");
    out.assert_exit(23);
    let expected: [&[&str]; 4] = [
        &["recv_generator: mkdir \"", "/dest/a/b\"", &eloop],
        &[fast_io::owner_walk::UNTRUSTED_SYMLINK_REFUSAL],
        &[MKSTEMP_LINE, "/.f.", &eloop],
        &[STAT_LINE, &eloop],
    ];
    let lines: Vec<usize> = expected
        .iter()
        .map(|needles| {
            line_of(&out, needles).unwrap_or_else(|| {
                panic!("no line with {needles:?}, stderr:\n{}", out.stderr_str())
            })
        })
        .collect();
    assert!(
        lines.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "lines out of 3.5.2's order {lines:?}, stderr:\n{}",
        out.stderr_str()
    );
    assert!(
        !tmp.path().join("outside/b/f").exists(),
        "nothing written through the symlink"
    );
}
