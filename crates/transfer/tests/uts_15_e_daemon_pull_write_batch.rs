//! UTS-15.e: regression coverage for `--write-batch` on the receiver side
//! of a daemon pull.
//!
//! # Background
//!
//! Upstream `options.c:server_options()` never forwards `--write-batch` or
//! `--read-batch`, and sends `--only-write-batch=X` only when the client is
//! the sender (`options.c:3586-3587`), so on a pull no batch flag reaches
//! the daemon: the batch file is a client-local concern. On a pull
//! (`oc-rsync rsync://host/mod/ DEST`), the client is the receiver and the
//! receiver is the side that materialises the batch file. The daemon
//! merely streams the source flist and token stream over the wire.
//!
//! The matching call sites are:
//!
//! - `crates/core/src/client/remote/daemon_transfer/orchestration/arguments.rs::strip_client_only_batch_flags` -
//!   defensively strips the batch flags from the daemon-bound argv.
//! - `crates/cli/src/frontend/execution/drive/workflow/run.rs` - the
//!   client-side receiver wires the batch writer into the local-copy /
//!   remote-receive paths and emits the trailing batch script.
//!
//! Earlier tests pinned the local-copy executor side of
//! `--only-write-batch` and batch mode generally, but none of them exercised
//! the daemon-pull + receiver-side `--write-batch` shape end-to-end. A
//! future refactor that drops the receiver-side batch hook on the
//! remote-receive path (or that lets `strip_client_only_batch_flags`
//! eat the client-side flag too) would silently leave the batch file
//! empty while the destination still came out correct. This test pins
//! that observation.
//!
//! # What this test pins
//!
//! 1. `oc-rsync --write-batch=FILE rsync://127.0.0.1:PORT/mod/ DEST`
//!    exits with status 0.
//! 2. `DEST` matches the daemon-side source byte-for-byte (including a
//!    nested subdirectory and a multi-KiB file).
//! 3. The batch file is created and non-empty, and its header decodes to
//!    the negotiated protocol version. The batch format has NO ASCII magic:
//!    upstream `batch.c:113` writes the stream-flags i32 first, then
//!    `io.c:2889` writes the protocol-version i32. So bytes 4..8 of the file
//!    must equal the negotiated protocol (33). Emitted by
//!    `crates/batch/src/writer.rs::write_header`.
//! 4. A subsequent `oc-rsync --read-batch=FILE DEST_REPLAY/` (no remote
//!    URL) reconstructs the same source tree from the batch file alone,
//!    so the recorded batch is functional, not just non-empty.
//! 5. Genuine upstream `rsync --read-batch=FILE` reconstructs the same
//!    tree. Assertions 1-4 all passed while the recorded trailer was
//!    unreadable by upstream, because oc's own `--read-batch` stops as
//!    soon as it has the file data. Only upstream's
//!    `read_final_goodbye()` (`main.c:978-1009`) validates the tail.
//!    Skipped with a printed reason when no genuine 3.5.2 is installed.
//!
//! # Platform gate
//!
//! `#![cfg(unix)]` - matches the sibling daemon-spawning UTS test
//! (`uts_nextest_daemon_delete_stats.rs`). The daemon's
//! `use chroot = false` toggle requires Unix process semantics; the
//! Windows daemon mode has separate coverage.
//!
//! # Skip semantics
//!
//! The tempdir and the daemon are prerequisites: when either cannot be set
//! up the cell fails under `OC_RSYNC_UPSTREAM_COMPAT=1`, naming the cause,
//! and otherwise prints the resolver's skip line and returns.
//!
//! Hard failures (non-zero exit, missing destination files, empty batch
//! file, failed replay) are real regressions. A missing workspace
//! `oc-rsync` binary is also a hard failure, naming the path that was
//! expected, so the test can never pass without spawning the binary.
//!
//! # Upstream References
//!
//! - `options.c:server_options()` - source of truth that the batch
//!   flags are client-local. Mirrored by `strip_client_only_batch_flags`
//!   in `daemon_transfer/orchestration/arguments.rs`.
//! - `main.c:2156-2162` - `--write-batch` / `--only-write-batch`
//!   open the batch fd before the transfer drives the receiver.
//! - `batch.c:113` `write_int(fd, flags)` then `io.c:2889`
//!   `write_int(batch_fd, protocol_version)` - the header format this test
//!   asserts against: stream-flags i32 + protocol-version i32, no ASCII magic.

#![cfg(unix)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tempfile::{TempDir, tempdir};
use test_support::oc_daemon::OcDaemon;

/// Write an `rsyncd.conf` exposing one read-only module rooted at
/// `module_root`. Read-only matches the pull-only shape this test
/// exercises; `use chroot = false` keeps the unprivileged test process
/// from needing `CAP_SYS_CHROOT`.
fn write_daemon_config(
    config_path: &Path,
    pid_path: &Path,
    log_path: &Path,
    module_name: &str,
    module_root: &Path,
) -> io::Result<()> {
    let body = format!(
        "pid file = {pid}\n\
         lock file = {lock}\n\
         log file = {log}\n\
         use chroot = false\n\
         max connections = 4\n\
         \n\
         [{module}]\n\
         path = {root}\n\
         comment = UTS-15.e daemon-pull write-batch\n\
         read only = true\n\
         list = true\n",
        pid = pid_path.display(),
        lock = config_path.with_file_name("rsyncd.lock").display(),
        log = log_path.display(),
        module = module_name,
        root = module_root.display(),
    );
    fs::write(config_path, body)
}

/// Starts the oc-rsync daemon on `config_path`, returning it with the loopback
/// port it serves. `test_support::oc_daemon` binds the listener before the
/// daemon starts, so the port is connectable as soon as this returns.
fn spawn_oc_daemon(config_path: &Path) -> io::Result<(OcDaemon, u16)> {
    let daemon = OcDaemon::builder(config_path).spawn()?;
    let port = daemon.port();
    Ok((daemon, port))
}

/// Build the daemon-side source tree: two top-level regular files, a
/// nested subdirectory, and one multi-KiB binary so the batch file has
/// to encode a delta token stream rather than degenerate to a single
/// header.
fn seed_source(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir.join("subdir"))?;
    fs::write(dir.join("alpha.txt"), b"alpha contents\n")?;
    fs::write(dir.join("beta.txt"), b"beta contents\n")?;
    fs::write(dir.join("subdir/nested.txt"), b"nested contents\n")?;
    let big: Vec<u8> = (0..16 * 1024).map(|i| (i % 251) as u8).collect();
    fs::write(dir.join("payload.bin"), &big)?;
    Ok(())
}

/// Drive one `oc-rsync` invocation with the provided args and return
/// `(status, stdout, stderr)`.
fn run_oc_rsync_capture(
    bin: &Path,
    args: &[&std::ffi::OsStr],
) -> io::Result<(std::process::ExitStatus, String, String)> {
    let output = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    Ok((
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

/// Recursively collect `(relative_path, bytes)` pairs for every regular
/// file under `root`. Symlinks and directories are skipped at the leaf
/// level; the directory walk descends into subdirectories. Used to
/// compare source and destination byte-for-byte without depending on
/// an external crate.
fn collect_file_bytes(root: &Path) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                walk(base, &path, out)?;
            } else if ft.is_file() {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                let bytes = fs::read(&path)?;
                out.push((rel, bytes));
            }
        }
        Ok(())
    }
    walk(root, root, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Assert two file trees are byte-for-byte identical. `lhs_label` /
/// `rhs_label` are the role descriptions used in the failure message.
fn assert_trees_match(lhs: &Path, lhs_label: &str, rhs: &Path, rhs_label: &str) {
    let lhs_files = collect_file_bytes(lhs).expect("walk lhs");
    let rhs_files = collect_file_bytes(rhs).expect("walk rhs");
    assert_eq!(
        lhs_files.len(),
        rhs_files.len(),
        "{lhs_label} has {} files but {rhs_label} has {} files\n{lhs_label}: {:?}\n{rhs_label}: {:?}",
        lhs_files.len(),
        rhs_files.len(),
        lhs_files.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        rhs_files.iter().map(|(p, _)| p).collect::<Vec<_>>(),
    );
    for ((lp, lb), (rp, rb)) in lhs_files.iter().zip(rhs_files.iter()) {
        assert_eq!(
            lp, rp,
            "{lhs_label} / {rhs_label} entry mismatch: {lp:?} vs {rp:?}",
        );
        assert_eq!(
            lb,
            rb,
            "{lhs_label} ({}) and {rhs_label} ({}) differ on {lp:?}",
            lhs.display(),
            rhs.display(),
        );
    }
}

/// Common per-test scratch state: tempdir, daemon log/pid/config paths,
/// and an allocated loopback port.
struct DaemonScratch {
    _tmp: TempDir,
    root: PathBuf,
    config: PathBuf,
    log: PathBuf,
    pid: PathBuf,
}

impl DaemonScratch {
    fn new() -> io::Result<Self> {
        let tmp = tempdir()?;
        let root = tmp.path().to_path_buf();
        let config = root.join("rsyncd.conf");
        let log = root.join("rsyncd.log");
        let pid = root.join("rsyncd.pid");
        Ok(Self {
            _tmp: tmp,
            root,
            config,
            log,
            pid,
        })
    }
}

fn prepared(scratch: io::Result<DaemonScratch>) -> Option<DaemonScratch> {
    test_support::require_setup("tempdir setup failed", scratch)
}

fn started(daemon: io::Result<(OcDaemon, u16)>) -> Option<(OcDaemon, u16)> {
    test_support::require_setup("could not start oc-rsync --daemon", daemon)
}

/// The cells the prover re-runs: inert in a normal run.
#[test]
fn child_cell_whose_tempdir_fails() {
    if !test_support::in_prerequisite_gate_child() {
        return;
    }
    assert!(prepared(Err(io::Error::other("injected"))).is_none());
}

#[test]
fn child_cell_whose_daemon_fails_to_start() {
    if !test_support::in_prerequisite_gate_child() {
        return;
    }
    assert!(started(Err(io::Error::other("injected"))).is_none());
}

#[test]
fn a_tempdir_failure_fails_under_compat_and_skips_without() {
    test_support::assert_prerequisite_gate(
        "child_cell_whose_tempdir_fails",
        "tempdir setup failed: injected",
    );
}

#[test]
fn a_daemon_start_failure_fails_under_compat_and_skips_without() {
    test_support::assert_prerequisite_gate(
        "child_cell_whose_daemon_fails_to_start",
        "could not start oc-rsync --daemon: injected",
    );
}

/// `oc-rsync --write-batch=FILE rsync://daemon/mod/ DEST` must:
///
/// 1. Exit 0.
/// 2. Materialise the source tree at `DEST` byte-for-byte.
/// 3. Create a non-empty batch file with the canonical batch magic
///    header (`RSYNC` + flags byte).
/// 4. Be replayable: `oc-rsync --read-batch=FILE DEST_REPLAY/` (no
///    remote endpoint) must reconstruct the same tree.
///
/// This pins the receiver-side batch hook on the daemon-pull path
/// against a future regression that would either drop the batch flag
/// from the receiver's effective options or strip it from the
/// client-side argv along with the daemon-bound argv strip.
#[test]
fn daemon_pull_write_batch_records_and_replays() {
    let oc_bin = test_support::oc_rsync_bin();
    let Some(scratch) = prepared(DaemonScratch::new()) else {
        return;
    };

    let module_root = scratch.root.join("source");
    let dest_dir = scratch.root.join("dest");
    let replay_dir = scratch.root.join("replay");
    let batch_path = scratch.root.join("uts15e.batch");

    seed_source(&module_root).expect("seed daemon-side source");
    fs::create_dir_all(&dest_dir).expect("create local destination dir");
    fs::create_dir_all(&replay_dir).expect("create replay destination dir");

    write_daemon_config(
        &scratch.config,
        &scratch.pid,
        &scratch.log,
        "pullmod",
        &module_root,
    )
    .expect("write daemon config");

    let Some((_daemon, port)) = started(spawn_oc_daemon(&scratch.config)) else {
        return;
    };

    let src_url = std::ffi::OsString::from(format!("rsync://127.0.0.1:{port}/pullmod/"));
    let mut dest_arg = dest_dir.clone().into_os_string();
    dest_arg.push("/");
    let write_batch_arg = {
        let mut s = std::ffi::OsString::from("--write-batch=");
        s.push(batch_path.as_os_str());
        s
    };

    let args: &[&std::ffi::OsStr] = &[
        std::ffi::OsStr::new("--recursive"),
        std::ffi::OsStr::new("--times"),
        &write_batch_arg,
        &src_url,
        &dest_arg,
    ];

    let (status, stdout, stderr) =
        run_oc_rsync_capture(&oc_bin, args).expect("spawn oc-rsync client (pull + write-batch)");

    assert!(
        status.success(),
        "client pull --write-batch exited non-zero: {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
    );

    // The destination must come out matching the daemon-side source
    // byte-for-byte. A regression that lets the batch hook short-circuit
    // the receiver's write path would show up here (a `--write-batch`
    // pull must still populate the destination - that is the contract
    // distinguishing it from `--only-write-batch`).
    assert_trees_match(
        &module_root,
        "daemon source",
        &dest_dir,
        "client destination",
    );

    // Batch file must exist, be non-empty, and start with the upstream
    // rsync batch header. `crates/batch/src/writer.rs`
    // `BatchWriter::write_header` is the single emission site - if it is
    // bypassed on the daemon-pull path the receiver writes nothing here and
    // the header assertion below trips.
    //
    // upstream: batch.c:113 `write_int(fd, flags)` followed by
    // io.c:2889 `write_int(batch_fd, protocol_version)`. The batch format has
    // NO ASCII magic - the first field is the stream-flags i32, the second is
    // the negotiated protocol version. So the header is validated by decoding
    // the protocol-version field (bytes 4..8) rather than a magic string.
    let batch_meta = fs::metadata(&batch_path).expect("stat batch file");
    assert!(
        batch_meta.len() > 0,
        "--write-batch must produce a non-empty batch file at {}",
        batch_path.display(),
    );
    let batch_bytes = fs::read(&batch_path).expect("read batch file");
    // stream-flags i32 + protocol i32 = 8 bytes minimum before any body.
    assert!(
        batch_bytes.len() >= 8,
        "batch file too short to contain the stream-flags + protocol header: {} bytes",
        batch_bytes.len(),
    );
    let protocol_version =
        i32::from_le_bytes(batch_bytes[4..8].try_into().expect("4-byte protocol field"));
    assert_eq!(
        protocol_version,
        33,
        "batch header protocol-version field (bytes 4..8) must be the negotiated \
         protocol 33; first 16 bytes = {:?}",
        &batch_bytes[..batch_bytes.len().min(16)],
    );

    // Replay leg: `--read-batch=FILE DEST_REPLAY/` must reconstruct the
    // source tree purely from the recorded batch. No daemon endpoint
    // involved on the replay path - this proves the batch the daemon
    // pull recorded is functionally complete, not just non-empty.
    //
    // `crates/core/src/client/run/batch.rs::replay_batch` reads the
    // destination root from `transfer_args().last()`, so the canonical
    // single-positional form `oc-rsync --read-batch=FILE DEST/` is the
    // safest invocation: it matches what
    // `generate_script_with_filters` emits into the trailing batch.sh and
    // what upstream's `rsync(1)` documents for `--read-batch`.
    let read_batch_arg = {
        let mut s = std::ffi::OsString::from("--read-batch=");
        s.push(batch_path.as_os_str());
        s
    };
    let mut replay_dest_arg = replay_dir.clone().into_os_string();
    replay_dest_arg.push("/");
    let replay_args: &[&std::ffi::OsStr] = &[
        std::ffi::OsStr::new("--recursive"),
        std::ffi::OsStr::new("--times"),
        &read_batch_arg,
        &replay_dest_arg,
    ];

    let (replay_status, replay_stdout, replay_stderr) =
        run_oc_rsync_capture(&oc_bin, replay_args).expect("spawn oc-rsync client (--read-batch)");

    assert!(
        replay_status.success(),
        "--read-batch replay exited non-zero: {replay_status:?}\nstdout:\n{replay_stdout}\nstderr:\n{replay_stderr}",
    );

    assert_trees_match(
        &module_root,
        "daemon source",
        &replay_dir,
        "replay destination",
    );

    replay_with_upstream(
        &module_root,
        &batch_path,
        &scratch.root.join("replay-upstream"),
    );
}

/// Replays `batch_path` with genuine upstream rsync and asserts it reconstructs
/// `source`.
///
/// oc-rsync replaying its own batch is not an oracle for wire compatibility:
/// its `--read-batch` stops as soon as it has what it needs, so a trailer with
/// a duplicated stats block or an extra `NDX_DONE` replays clean. Upstream's
/// `read_final_goodbye()` (`main.c:978-1009`) does not - it reads one more index
/// after the goodbye and aborts with `RERR_PROTOCOL` on anything but EOF. Only
/// upstream can tell the two apart, which is why a batch recorded over a daemon
/// pull was unreadable by `rsync --read-batch` while every oc-side assertion
/// above passed.
///
/// Skips with a printed reason when no genuine 3.5.2 is installed - the
/// interop cell (`tools/ci/run_interop.sh`) is the one that guarantees it.
fn replay_with_upstream(source: &Path, batch_path: &Path, dest: &Path) {
    let Some(upstream) =
        test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
    else {
        return;
    };

    fs::create_dir_all(dest).expect("create upstream replay destination");
    let mut read_batch_arg = std::ffi::OsString::from("--read-batch=");
    read_batch_arg.push(batch_path.as_os_str());
    let mut dest_arg = dest.to_path_buf().into_os_string();
    dest_arg.push("/");

    let output = upstream
        .command()
        .arg("--recursive")
        .arg("--times")
        .arg(&read_batch_arg)
        .arg(&dest_arg)
        .stdin(Stdio::null())
        .output()
        .expect("spawn upstream rsync (--read-batch)");

    assert!(
        output.status.success(),
        "upstream rsync {} rejected the batch recorded over a daemon pull: {:?}\nstderr:\n{}",
        upstream.version().directory(),
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
    );

    assert_trees_match(source, "daemon source", dest, "upstream replay destination");
}
