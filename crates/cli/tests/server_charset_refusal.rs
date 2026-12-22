//! A `--server` refuses an `--iconv` charset it cannot open.
//!
//! The client numbers its files in unsorted order as soon as it sends
//! `--iconv` (upstream options.c:2232-2236). A server that carried on without
//! a converter would sort its own list, and every file would receive another
//! file's contents, with exit 0.
//!
//! upstream: rsync.c:131-135 `setup_iconv()` prints `iconv_open(...) failed`
//! and calls `exit_cleanup(RERR_UNSUPPORTED)` before any protocol byte.

use std::process::{Command, Output, Stdio};

use test_support::oc_rsync_bin;

fn server(sender: bool, charset: &str) -> Output {
    let work = test_support::create_tempdir();
    let mut command = Command::new(oc_rsync_bin());
    command.arg("--server");
    if sender {
        command.arg("--sender");
    }
    command
        .arg("-re.iLsfxCIvu")
        .arg(format!("--iconv={charset}"))
        .args([".", "."])
        .current_dir(work.path())
        .stdin(Stdio::null())
        .output()
        .expect("spawn oc-rsync --server")
}

#[test]
fn a_server_refuses_a_charset_it_cannot_open() {
    // `-` turns conversion off only on the client (upstream options.c:2233).
    for charset in ["bogus", "utf-16le", "-"] {
        for (sender, role) in [(false, "[Receiver="), (true, "[sender=")] {
            let output = server(sender, charset);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut lines = stderr.lines();

            assert_eq!(output.status.code(), Some(4), "{charset}: {stderr}");
            assert!(output.stdout.is_empty(), "{charset}: no protocol bytes");
            assert_eq!(
                lines.next(),
                Some(format!(r#"iconv_open("UTF-8", "{charset}") failed"#).as_str())
            );
            let trailer = lines.next().unwrap_or_default();
            assert!(
                trailer.contains("requested action not supported (code 4)")
                    && trailer.contains(role),
                "{charset}: {trailer}"
            );
            assert_eq!(lines.next(), None);
        }
    }
}

/// The control: the same argv with a charset it can open gets past the check
/// and fails later, on the missing client.
#[test]
fn a_server_accepts_a_charset_it_can_open() {
    let output = server(false, "iso-8859-1");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(4), "{stderr}");
    assert!(!stderr.contains("iconv_open"), "{stderr}");
}
