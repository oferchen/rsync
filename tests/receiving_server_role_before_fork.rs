//! A `--server` that fails before its transfer starts names the process
//! upstream would in its exit trailer.
//!
//! upstream: rsync.c:1074-1082 who_am_i() - once parse_arguments() has cleared
//! `am_starting_up` (options.c:3223) a sending server is `sender` and a
//! receiving one is the capitalised `Receiver`, the single process it stays
//! until do_recv() forks (main.c:1141) into `generator` (main.c:1236) and
//! `receiver` (main.c:1157). setup_protocol() runs long before that
//! (main.c:1422), so its refusals are never the generator's.
//!
//! The refusal used is compat.c:706-713: `--fuzzy` needs protocol 29, and the
//! peer here offers 28. Measured with rsync 3.5.2, the server run alone on
//! the same four input bytes:
//!
//! ```text
//! --fuzzy requires protocol 29 or higher (negotiated 28).
//! rsync error: protocol incompatibility (code 2) at compat.c(697) [Receiver=3.5.2]
//! ```
//!
//! and `[sender=3.5.2]` with `--sender`. oc tagged the receiving server
//! `[generator=...]`.

#![cfg(unix)]

use std::io::Write;
use std::process::{Command, Stdio};

const REFUSAL: &str = "--fuzzy requires protocol 29 or higher (negotiated 28).";

/// Runs a `--server` whose peer offers protocol 28 and then hangs up, and
/// returns its exit code and stderr lines.
fn refused_server(sender: bool) -> (Option<i32>, Vec<String>) {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join("tree");
    std::fs::create_dir(&dir).expect("create tree");
    let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
    command.arg("--server");
    if sender {
        command.arg("--sender");
    }
    let mut child = command
        .args(["-re.LsfxCIvu", "--fuzzy", "."])
        .arg(format!("{}/", dir.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the server");
    // upstream: compat.c:613 - `remote_protocol = read_int(f_in)`, 4 bytes LE.
    child
        .stdin
        .take()
        .expect("server stdin")
        .write_all(&28i32.to_le_bytes())
        .expect("offer protocol 28");
    let output = child.wait_with_output().expect("server exits");
    let lines = String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(str::to_owned)
        .collect();
    (output.status.code(), lines)
}

fn assert_refusal_names(sender: bool, role: &str) {
    let (code, lines) = refused_server(sender);
    assert_eq!(code, Some(2), "{lines:#?}");
    assert_eq!(lines.len(), 2, "the cause and one trailer: {lines:#?}");
    assert_eq!(lines[0], REFUSAL, "{lines:#?}");
    assert!(
        lines[1].starts_with("oc-rsync error: protocol incompatibility (code 2) at ")
            && lines[1].ends_with(&format!(" [{role}={}]", env!("CARGO_PKG_VERSION"))),
        "expected the trailer of the {role}: {lines:#?}"
    );
}

/// WHY: the server of a push has not forked when setup_protocol() refuses,
/// so the trailer is the lone `Receiver`'s. `[generator=` here names a
/// process that does not exist yet in upstream.
#[test]
fn a_receiving_server_refused_in_setup_protocol_is_the_unforked_receiver() {
    assert_refusal_names(false, "Receiver");
}

/// The same refusal on the server of a pull is the sender's (rsync.c:1078):
/// the tag follows the side, so the cell above cannot pass on a constant.
#[test]
fn a_sending_server_refused_in_setup_protocol_is_the_sender() {
    assert_refusal_names(true, "sender");
}
