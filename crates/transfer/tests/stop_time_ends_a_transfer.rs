//! `--stop-at` / `--stop-after` ends a push or pull inside a file.
//!
//! With a low `--bwlimit` a single file can take hours. Checked only between
//! two files, the stop time let such a transfer run on until the file was
//! complete.
//!
//! # Upstream Reference
//!
//! - `io.c` `perform_io()` - `stop_at_utime` is checked in every pass, then
//!   `exit_cleanup(RERR_TIMEOUT)`.
//! - `cleanup.c` `_exit_cleanup()` - the receiver of a pull keeps what it has
//!   under `--partial` and removes its temp file otherwise.

#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader};
use std::num::NonZeroU64;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime};

use bandwidth::BandwidthLimitComponents;
use protocol::ProtocolVersion;
use transfer::shared::is_stop_time_reached;
use transfer::{
    ServerConfig, ServerRole, ServerStats, perform_handshake_with_max, run_server_with_handshake,
};

/// Eight seconds' worth of data at [`RATE`], stopped after two seconds.
const SIZE: usize = 1024 * 1024;
const RATE: NonZeroU64 = NonZeroU64::new(128 * 1024).unwrap();

/// Runs one side of the transfer; its socket closes when it ends.
fn run_side(config: ServerConfig, stream: UnixStream) -> io::Result<ServerStats> {
    let mut reader = BufReader::with_capacity(32 * 1024, stream.try_clone()?);
    let mut writer = stream;
    let handshake = perform_handshake_with_max(&mut reader, &mut writer, ProtocolVersion::V32)?;
    run_server_with_handshake(config, handshake, &mut reader, writer, None, None, None)
}

fn config(role: ServerRole, opts: &str, path: &Path) -> ServerConfig {
    let mut arg = path.to_path_buf().into_os_string();
    arg.push("/");
    ServerConfig::from_flag_string_and_args(role, format!("-{opts}e.LsfxCIvu"), vec![arg])
        .expect("config")
}

/// Copies one slow file from `src` to `dst` with a stop time on the client,
/// the side of role `client`, and returns how that side ended.
fn stopped_transfer(client: ServerRole, opts: &str, src: &Path, dst: &Path) -> io::Error {
    let mut sender = config(ServerRole::Generator, opts, src);
    sender.connection.bwlimit = Some(BandwidthLimitComponents::new(Some(RATE)));
    let mut receiver = config(ServerRole::Receiver, opts, dst);
    let stopping = match client {
        ServerRole::Generator => &mut sender,
        ServerRole::Receiver => &mut receiver,
    };
    stopping.connection.client_mode = true;
    stopping.stop_at = Some(SystemTime::now() + Duration::from_secs(2));

    let (sender_sock, receiver_sock) = UnixStream::pair().expect("socket pair");
    let sending = thread::spawn(move || run_side(sender, sender_sock));
    let receiving = thread::spawn(move || run_side(receiver, receiver_sock));
    let sent = sending.join().expect("sender thread");
    let received = receiving.join().expect("receiver thread");
    let ended = match client {
        ServerRole::Generator => sent,
        ServerRole::Receiver => received,
    };
    ended.expect_err("the transfer was stopped")
}

/// The one-file source tree and an empty destination below `root`.
fn trees(root: &Path) -> (PathBuf, PathBuf, Vec<u8>) {
    let (src, dst) = (root.join("src"), root.join("dst"));
    fs::create_dir(&src).expect("create src");
    fs::create_dir(&dst).expect("create dst");
    let content: Vec<u8> = (0..SIZE as u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    fs::write(src.join("f"), &content).expect("write source");
    (src, dst, content)
}

fn names(dir: &Path) -> Vec<OsString> {
    fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect()
}

#[test]
fn a_pull_stops_inside_a_file_and_keeps_it_only_with_partial() {
    for (opts, partial) in [("rt", false), ("rtP", true)] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src, dst, content) = trees(tmp.path());

        let error = stopped_transfer(ServerRole::Receiver, opts, &src, &dst);

        assert!(is_stop_time_reached(&error), "{opts}: {error:?}");
        assert_eq!(transfer::error::rerr_for_io_error(&error), 30, "{opts}");
        if partial {
            let kept = fs::read(dst.join("f")).expect("the partial file");
            assert!(!kept.is_empty() && kept.len() < SIZE, "{}", kept.len());
            assert!(content.starts_with(&kept), "{opts}: wrong bytes kept");
            assert_eq!(names(&dst), ["f"], "{opts}");
        } else {
            assert!(names(&dst).is_empty(), "{opts}: {:?}", names(&dst));
        }
    }
}

#[test]
fn a_push_stops_inside_a_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (src, dst, _) = trees(tmp.path());

    let error = stopped_transfer(ServerRole::Generator, "rt", &src, &dst);

    assert!(is_stop_time_reached(&error), "{error:?}");
    assert_eq!(transfer::error::rerr_for_io_error(&error), 30);
    assert!(names(&dst).is_empty(), "{:?}", names(&dst));
}
