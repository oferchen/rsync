//! Process-level exit code of the abbreviated-xattr request on a pull.
//!
//! Exit 2: a request naming an xattr the sender's list does not hold.
//! upstream: xattrs.c:762-767 `recv_xattr_request()` prints
//! `[sender] could not find xattr #%d for %s` and exits RERR_PROTOCOL. A relay
//! rewrites the generator's request for `b` from num 1 to num 5 in place (same
//! length, so the multiplex frame is unchanged). Measured against rsync 3.5.2
//! as the sender: the same line, the sender exits 2 and the client 12.

#![cfg(all(target_os = "linux", feature = "xattr"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use test_support::oc_rsync_bin;

const NAME: &str = "user.oc_reread";

/// Relays the server's stdio, rewriting the generator's record for `b` -
/// NDX 2, iflags TRANSFER|IS_NEW|REPORT_XATTR, request num 1, end of list -
/// to request num 5. The record travels in one MSG_DATA frame written in one
/// call, so it is never split across reads. The server's exit code goes to
/// argv[1]; 99 there means the record never passed.
const REWRITE: &str = r"import os, subprocess, sys, threading
OLD, NEW = bytes.fromhex('0200a10100'), bytes.fromhex('0200a10500')
os.set_blocking(0, True)
os.set_blocking(1, True)
p = subprocess.Popen(sys.argv[2:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
hits = []
def up():
    try:
        while True:
            b = os.read(0, 65536)
            if not b:
                break
            if not hits and OLD in b:
                b = b.replace(OLD, NEW, 1)
                hits.append(1)
            p.stdin.write(b)
            p.stdin.flush()
        p.stdin.close()
    except BrokenPipeError:
        pass
threading.Thread(target=up, daemon=True).start()
out = p.stdout.fileno()
while True:
    b = os.read(out, 65536)
    if not b:
        break
    view = memoryview(b)
    while view:
        view = view[os.write(1, view):]
rc = p.wait()
open(sys.argv[1], 'w').write(str(rc if hits else 99))
sys.exit(rc)
";

fn require_python() {
    let python = Command::new("python3")
        .arg("--version")
        .output()
        .expect("python3 must be installed: the relay runs under it");
    assert!(python.status.success(), "python3 --version failed");
}

/// A `src/` holding `b` with one 40-byte user xattr, which is abbreviated on
/// the wire and therefore requested by the generator.
fn source_with_long_xattr(root: &Path) -> PathBuf {
    let src = root.join("src");
    fs::create_dir(&src).expect("create src");
    let b = src.join("b");
    fs::write(&b, b"data").expect("write b");
    xattr::set(&b, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
    src
}

fn pull(root: &Path, rsh: &Path, src: &Path) -> (Option<i32>, String) {
    let binary = oc_rsync_bin();
    let output = Command::new(&binary)
        .current_dir(root)
        .arg("-rX")
        .arg("-e")
        .arg(rsh)
        .arg(format!("--rsync-path={}", binary.display()))
        .arg(format!("localhost:{}/", src.display()))
        .arg(format!("{}/", root.join("dst").display()))
        .output()
        .expect("run oc-rsync");
    let stderr = String::from_utf8(output.stderr).expect("utf-8 stderr");
    (output.status.code(), stderr)
}

/// The part of an exit trailer before ` at file(line) [role=version]`, which
/// names oc's own source.
fn trailer_head(line: &str) -> Option<&str> {
    line.split_once(" at ").map(|(head, _)| head)
}

fn write_executable(path: &Path, text: &str) {
    fs::write(path, text).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

#[test]
fn a_request_for_an_unknown_xattr_exits_2_on_the_sender() {
    require_python();
    let temp = TempDir::new().expect("tempdir");
    let root = temp.path();
    let src = source_with_long_xattr(root);

    let relay = root.join("rewrite.py");
    fs::write(&relay, REWRITE).expect("write relay");
    let server_code = root.join("server-code");
    let rsh = root.join("rsh.sh");
    write_executable(
        &rsh,
        &format!(
            "#!/bin/sh\nshift\nexec python3 -I '{}' '{}' \"$@\"\n",
            relay.display(),
            server_code.display()
        ),
    );

    let (code, stderr) = pull(root, &rsh, &src);
    let server = fs::read_to_string(&server_code).expect("the relay records the server's exit");
    assert_eq!(
        server, "2",
        "sender exit (99: request never rewritten); stderr:\n{stderr}"
    );
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(code, Some(12), "stderr:\n{stderr}");
    assert_eq!(lines.len(), 6, "stderr:\n{stderr}");
    assert_eq!(lines[0], "[sender] could not find xattr #5 for b");
    assert_eq!(
        trailer_head(lines[1]),
        Some("oc-rsync error: protocol incompatibility (code 2)")
    );
}
