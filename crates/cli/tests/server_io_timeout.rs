//! `--timeout` on an rsh `--server` whose client goes silent.
//!
//! upstream: io.c:235-274 check_timeout() - the server polls its stdio with
//! a bound of ceil(timeout/2) seconds, and once nothing has moved for the
//! whole timeout prints `[<role>] io timeout after N seconds -- exiting` and
//! exits RERR_TIMEOUT (30). 3.5.1 run the same way prints
//! `[Receiver] io timeout after 2 seconds -- exiting` and exits 30.
//!
//! The client here sends its protocol version, or not even that, and then
//! nothing, holding its end open, so only the timeout can end the server. The
//! test waits for the exit; no duration is asserted (the exact cadence is
//! pinned by the core's clock-seam tests).
//!
//! On Windows the server reads from a thread, which is still blocked when the
//! server ends. It must not keep the process alive.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use test_support::oc_rsync_bin;

/// Protocol 31, as a client sends it.
const VERSION: [u8; 4] = 31u32.to_le_bytes();

/// What the client does once it has sent its bytes.
#[derive(Clone, Copy)]
enum Then {
    GoesSilent,
    Closes,
}

/// Runs `oc-rsync --server [extra] --timeout=1 . <dir>` against a client that
/// sends `bytes`, returning the exit code and stderr. The server's version must
/// reach the client however the server ends.
fn run_server(extra: &[&str], bytes: &[u8], then: Then) -> (Option<i32>, String) {
    let tmp = test_support::create_tempdir();
    let mut child = Command::new(oc_rsync_bin())
        .arg("--server")
        .args(extra)
        .arg("--timeout=1")
        .arg("-logDtpre.iLsfxCIvu")
        .arg(".")
        .arg(tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn oc-rsync --server");
    let mut client = child.stdin.take().expect("server stdin");
    client.write_all(bytes).expect("send the client's bytes");
    // Dropped here, which closes the pipe, if it is not to be held.
    let held = matches!(then, Then::GoesSilent).then_some(client);
    let status = child.wait().expect("wait for the server");
    drop(held);
    let mut stdout = Vec::new();
    let mut pipe = child.stdout.take().expect("server stdout");
    pipe.read_to_end(&mut stdout).expect("read stdout");
    let mut stderr = String::new();
    let mut pipe = child.stderr.take().expect("server stderr");
    pipe.read_to_string(&mut stderr).expect("read stderr");
    assert!(stdout.len() >= VERSION.len(), "{stdout:?}, {stderr}");
    (status.code(), stderr)
}

fn assert_io_timeout(extra: &[&str], bytes: &[u8], who: &str) {
    let (code, stderr) = run_server(extra, bytes, Then::GoesSilent);
    assert_eq!(code, Some(30), "RERR_TIMEOUT; stderr: {stderr}");
    let line = format!("[{who}] io timeout after ");
    let at = stderr
        .find(&line)
        .unwrap_or_else(|| panic!("no {line:?} in stderr: {stderr}"));
    let rest = &stderr[at + line.len()..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    assert!(digits > 0, "no idle seconds in stderr: {stderr}");
    assert!(
        rest[digits..].starts_with(" seconds -- exiting"),
        "upstream's wording; stderr: {stderr}"
    );
}

/// WHY: before the rsh server polled its stdio, `--timeout` never fired on
/// it - a silent client held the server forever.
#[test]
fn a_receiver_server_times_out_a_silent_client() {
    assert_io_timeout(&[], &VERSION, "Receiver");
}

#[test]
fn a_sender_server_times_out_a_silent_client() {
    assert_io_timeout(&["--sender"], &VERSION, "sender");
}

/// WHY: the version exchange has its own exit code for a failed read, and a
/// timeout was reported as one: 12, a broken stream, for a client that only
/// never spoke.
///
/// upstream: io.c safe_read() calls check_timeout() after each empty wait.
#[test]
fn a_client_that_never_sends_its_version_is_a_timeout() {
    assert_io_timeout(&[], &[], "Receiver");
    assert_io_timeout(&["--sender"], &[], "sender");
}

/// WHY: a client that hangs up in the middle of its version did not time out.
///
/// upstream: io.c whine_about_eof() exits RERR_STREAMIO.
#[test]
fn a_version_that_ends_early_is_a_stream_error() {
    for extra in [&[][..], &["--sender"]] {
        let (code, stderr) = run_server(extra, &VERSION[..2], Then::Closes);
        assert_eq!(code, Some(12), "RERR_STREAMIO, {extra:?}: {stderr}");
        assert!(!stderr.contains("io timeout"), "{extra:?}: {stderr}");
    }
}
