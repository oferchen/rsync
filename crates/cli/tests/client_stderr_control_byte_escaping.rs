//! Client stderr escapes control bytes as rsync 3.5.2 does.
//!
//! upstream: log.c:691 `rwrite()` sends every FERROR line through
//! `filtered_fwrite()` - for a client without `-8` after the `ic_chck` check of
//! log.c:653-688 - which writes C0 (tab excepted), DEL and the C1 controls as
//! `\#ooo` (log.c:418-430). A refused `--filter` rule echoes operator text, so
//! a VT in it prints as `\#013` both in the `'%c'` detail and in the echoed
//! rule (exclude.c:1376).
//!
//! # Gating
//!
//! Each cell runs oc-rsync and upstream 3.5.2 with the same arguments and
//! compares the cause line byte for byte, plus the exit code. It self-skips
//! unless `OC_RSYNC_UPSTREAM_COMPAT=1` and an upstream 3.5.2 binary resolves
//! (override with `OC_RSYNC_UPSTREAM_BIN_3_5_2`); with the variable set, a
//! missing oracle fails the cell.
#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// The exit code and the first stderr line of one run. The `log_exit()`
/// trailer that follows names the program and a source location, which
/// legitimately differ, so it is left out.
#[derive(Debug, PartialEq, Eq)]
struct Refusal {
    exit: Option<i32>,
    cause: Vec<u8>,
}

fn refusal(mut command: Command, cwd: &Path, filter: &[u8], extra: &[&str]) -> Refusal {
    let mut arg = b"--filter=".to_vec();
    arg.extend_from_slice(filter);
    let output = command
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .args(extra)
        .arg("-r")
        .arg(OsStr::from_bytes(&arg))
        .args(["src/", "dst/"])
        .output()
        .expect("spawn rsync");
    let cause = output
        .stderr
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default()
        .to_vec();
    Refusal {
        exit: output.status.code(),
        cause,
    }
}

fn assert_refusal_matches_upstream(filter: &[u8], extra: &[&str]) {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let tmp = test_support::create_tempdir();
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir src");
    fs::create_dir_all(tmp.path().join("dst")).expect("mkdir dst");
    let expected = refusal(upstream.command(), tmp.path(), filter, extra);
    let actual = refusal(Command::new(oc_rsync_bin()), tmp.path(), filter, extra);
    assert_eq!(
        String::from_utf8_lossy(&actual.cause),
        String::from_utf8_lossy(&expected.cause),
        "oc-rsync refusal of {filter:?} {extra:?} differs from rsync 3.5.2"
    );
    assert_eq!(actual, expected, "byte-level or exit-code difference");
}

/// rsync 3.5.2 prints `invalid modifier '\#013' at position 1 in filter rule:
/// +\#013foo` and exits 1.
#[test]
fn a_vt_in_a_refused_filter_rule_is_escaped_like_upstream() {
    assert_refusal_matches_upstream(b"+\x0bfoo", &[]);
}

/// `-8` closes `ic_chck` (rsync.c:101) but log.c:691 still passes the line to
/// `filtered_fwrite()`, which escapes C0 bytes whatever `use_isprint` says.
#[test]
fn a_vt_in_a_refused_filter_rule_is_escaped_under_eight_bit_output() {
    assert_refusal_matches_upstream(b"+\x0bfoo", &["-8"]);
}

/// `filter_rule_err()` (exclude.c:133-136) echoes the whole rule, so a control
/// byte in the middle of an unknown rule is escaped in place.
#[test]
fn a_control_byte_in_an_unknown_filter_rule_is_escaped_like_upstream() {
    assert_refusal_matches_upstream(b"foo\x01bar", &[]);
}

/// A missing source operand is named on the client's own stderr, so a control
/// byte in it must be escaped there. rsync 3.5.2 prints
/// `rsync: [sender] link_stat ".../no\#001pe" failed: ...` and exits 23. The
/// line around the name is not yet worded like upstream's, so this cell checks
/// the escaping and the exit code, not the whole line.
#[test]
fn a_control_byte_in_a_missing_operand_is_escaped_on_stderr() {
    let tmp = test_support::create_tempdir();
    fs::create_dir_all(tmp.path().join("dst")).expect("mkdir dst");
    let output = Command::new(oc_rsync_bin())
        .current_dir(tmp.path())
        .env("LC_ALL", "C")
        .arg("-r")
        .arg(OsStr::from_bytes(b"no\x01pe"))
        .arg("dst/")
        .output()
        .expect("spawn oc-rsync");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(23), "{stderr}");
    assert!(
        !output.stderr.contains(&0x01),
        "raw control byte: {stderr:?}"
    );
    assert!(stderr.contains("no\\#001pe"), "{stderr}");
}

/// The exit code and the first stderr line of a local copy of `src/` into
/// `dst`, run in `cwd`.
fn local_copy(mut command: Command, cwd: &Path, extra: &[&str], dst: &str) -> Refusal {
    let output = command
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .arg("-r")
        .args(extra)
        .args(["src/", dst])
        .output()
        .expect("spawn rsync");
    Refusal {
        exit: output.status.code(),
        cause: output
            .stderr
            .split(|&byte| byte == b'\n')
            .next()
            .unwrap_or_default()
            .to_vec(),
    }
}

/// Builds `src/` with `make`, then compares the first stderr line and the exit
/// code of a local copy by oc-rsync and by rsync 3.5.2. The oracle must print
/// the control byte escaped, or the fixture proves nothing.
fn assert_local_copy_matches_upstream(make: fn(&Path), extra: &[&str]) {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let tmp = test_support::create_tempdir();
    let root = tmp.path().canonicalize().expect("canonical tempdir");
    fs::create_dir(root.join("src")).expect("mkdir src");
    make(&root.join("src"));
    let expected = local_copy(upstream.command(), &root, extra, "dst-up/");
    let actual = local_copy(Command::new(oc_rsync_bin()), &root, extra, "dst-oc/");
    reset_modes(&root.join("src"));
    assert!(
        expected.cause.windows(5).any(|window| window == b"\\#001"),
        "the fixture must make rsync 3.5.2 report the name: {:?}",
        String::from_utf8_lossy(&expected.cause)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.cause),
        String::from_utf8_lossy(&expected.cause),
        "oc-rsync local copy {extra:?} differs from rsync 3.5.2"
    );
    assert_eq!(actual, expected, "byte-level or exit-code difference");
}

/// Gives every entry below `dir` its owner's permissions back, so the
/// tempdir can be removed after a mode-000 fixture.
fn reset_modes(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(dir).expect("read src").flatten() {
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.file_type().is_symlink()) {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
    }
}

fn dangling_symlink(src: &Path) {
    std::os::unix::fs::symlink("nowhere", src.join(OsStr::from_bytes(b"dang\x01ling")))
        .expect("symlink");
}

fn unreadable_directory(src: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let dir = src.join(OsStr::from_bytes(b"ro\x01d"));
    fs::create_dir(&dir).expect("mkdir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).expect("chmod 000");
}

fn unreadable_file(src: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let file = src.join(OsStr::from_bytes(b"rf\x01x"));
    fs::write(&file, b"x").expect("write");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).expect("chmod 000");
}

/// flist.c:1743 `rprintf(FERROR_XFER, "symlink has no referent: %s\n", ..)`
/// goes through log.c:666, so rsync 3.5.2 prints `.../dang\#001ling`.
#[test]
fn a_dangling_symlink_under_copy_links_is_escaped_like_upstream() {
    assert_local_copy_matches_upstream(dangling_symlink, &["-L"]);
}

/// flist.c:2462 `rsyserr(FERROR_XFER, errno, "opendir %s failed", ..)`.
#[test]
fn an_unreadable_directory_is_escaped_like_upstream() {
    assert_local_copy_matches_upstream(unreadable_directory, &[]);
}

/// sender.c:811 `rsyserr(FERROR_XFER, errno, "send_files failed to open %s", ..)`.
#[test]
fn an_unreadable_file_is_escaped_like_upstream() {
    assert_local_copy_matches_upstream(unreadable_file, &[]);
}

/// The engine names a dangling symlink on the client's stderr, so a control
/// byte in the name must be escaped there. Runs without the oracle.
#[test]
fn a_dangling_symlink_name_is_escaped_on_a_local_copy() {
    let tmp = test_support::create_tempdir();
    fs::create_dir(tmp.path().join("src")).expect("mkdir src");
    dangling_symlink(&tmp.path().join("src"));
    let output = Command::new(oc_rsync_bin())
        .current_dir(tmp.path())
        .env("LC_ALL", "C")
        .args(["-rL", "src/", "dst/"])
        .output()
        .expect("spawn oc-rsync");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(23), "{stderr}");
    assert!(
        !output.stderr.contains(&0x01),
        "raw control byte: {stderr:?}"
    );
    assert!(
        stderr.contains("symlink has no referent: \"") && stderr.contains("/dang\\#001ling\""),
        "{stderr}"
    );
}

/// A server refuses an unknown `-M` option before multiplexing, so it writes
/// the line to its own stderr, which the remote shell hands to the client.
/// log.c:691 escapes it: rsync 3.5.2 prints
/// `rsync: on remote machine: --bo\#001gus: unknown option`. The program name
/// ahead of the first `: ` is the brand and is left out of the comparison.
#[test]
fn a_server_option_refusal_is_escaped_like_upstream() {
    let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) else {
        return;
    };
    let tmp = test_support::create_tempdir();
    let root = tmp.path().canonicalize().expect("canonical tempdir");
    fs::create_dir(root.join("src")).expect("mkdir src");
    fs::write(root.join("src/a"), b"a").expect("write");
    let rsh = root.join("rsh");
    fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
    }
    let refusal = |server: &Path| -> Refusal {
        let mut rsync_path = OsStr::new("--rsync-path=").to_os_string();
        rsync_path.push(server);
        let output = upstream
            .command()
            .current_dir(&root)
            .env("LC_ALL", "C")
            .arg("-r")
            .arg("-e")
            .arg(&rsh)
            .arg(rsync_path)
            .arg(OsStr::from_bytes(b"-M--bo\x01gus"))
            .arg("src/")
            .arg(format!("localhost:{}/dst/", root.display()))
            .output()
            .expect("spawn rsync");
        let first = output
            .stderr
            .split(|&byte| byte == b'\n')
            .next()
            .unwrap_or_default();
        let after_program = first
            .windows(2)
            .position(|pair| pair == b": ")
            .map_or(first, |at| &first[at + 2..]);
        Refusal {
            exit: output.status.code(),
            cause: after_program.to_vec(),
        }
    };
    let expected = refusal(upstream.binary());
    let actual = refusal(&oc_rsync_bin());
    assert_eq!(
        String::from_utf8_lossy(&actual.cause),
        String::from_utf8_lossy(&expected.cause),
        "oc-rsync server refusal differs from rsync 3.5.2"
    );
    assert_eq!(actual, expected, "byte-level or exit-code difference");
}
