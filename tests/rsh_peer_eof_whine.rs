//! A remote shell whose command exits before the protocol handshake ends the
//! stream with no bytes. Upstream reports that on two lines: the end-of-stream
//! whine, then the exit trailer naming the winning code.
//!
//! upstream: io.c:304-309 whine_about_eof() - `rprintf(FERROR, RSYNC_NAME ":
//! connection unexpectedly closed (%s bytes received so far) [%s]\n", ...)`
//! then `exit_cleanup(RERR_STREAMIO)`, whose log_exit() line (log.c:1220-1246)
//! names the worse of RERR_STREAMIO and the remote shell's exit status
//! (cleanup.c:169-170).
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A remote shell that drops the host and runs the joined remote command
/// through `sh -c`, as ssh does.
fn write_rsh_shim(dir: &Path) -> PathBuf {
    let script = dir.join("rsh.sh");
    fs::write(&script, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    script
}

/// Runs a transfer against a remote command that reads the client greeting,
/// runs `then` and exits without speaking the protocol. Reading the greeting
/// first means the client always meets EOF on a read, never a failed write.
/// Returns (exit code, stderr lines).
fn run_against_silent_peer(then: &str, push: bool) -> (Option<i32>, Vec<String>) {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir_all(&src).expect("create src");
    fs::write(src.join("f"), b"x").expect("write file");
    let rsh = write_rsh_shim(temp.path());
    let local = format!("{}/", src.display());
    let remote = format!("peer:{}/", temp.path().join("dst").display());
    let [from, to] = if push {
        [local.as_str(), remote.as_str()]
    } else {
        [remote.as_str(), local.as_str()]
    };
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .arg("-a")
        .arg("-e")
        .arg(&rsh)
        .arg(format!("--rsync-path=head -c 4 >/dev/null; {then}"))
        .args([from, to])
        .output()
        .expect("run oc-rsync");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stderr
        .lines()
        .filter(|line| !line.starts_with("sh: "))
        .map(str::to_owned)
        .collect();
    (output.status.code(), lines)
}

/// The whine is its own line and the trailer carries only the exit code's
/// name; merging them hides the whine from tools that grep for it.
#[test]
fn push_to_a_peer_that_exits_prints_the_whine_then_the_trailer() {
    let (code, lines) = run_against_silent_peer("true", true);
    assert_eq!(code, Some(12), "{lines:#?}");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(
        lines[0], "oc-rsync: connection unexpectedly closed (0 bytes received so far) [sender]",
        "{lines:#?}"
    );
    assert!(
        lines[1].starts_with("oc-rsync error: error in rsync protocol data stream (code 12) at ")
            && lines[1].contains(" [sender="),
        "{lines:#?}"
    );
}

#[test]
fn pull_from_a_peer_that_exits_prints_the_whine_then_the_trailer() {
    let (code, lines) = run_against_silent_peer("true", false);
    assert_eq!(code, Some(12), "{lines:#?}");
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(
        lines[0]
            .starts_with("oc-rsync: connection unexpectedly closed (0 bytes received so far) ["),
        "{lines:#?}"
    );
    assert!(
        lines[1].starts_with("oc-rsync error: error in rsync protocol data stream (code 12) at "),
        "{lines:#?}"
    );
}

/// A remote shell status worse than RERR_STREAMIO wins the exit code when the
/// shell is already reapable, but the whine is printed first either way:
/// upstream whines before exit_cleanup() picks the code.
///
/// The shell's exit closes the stream before it becomes reapable, and the
/// client polls it with WNOHANG (cleanup.c:165-171) right after the EOF, so a
/// loaded host can see RERR_STREAMIO stand. 3.5.1 (tarball build) exited 127
/// in 20 of 20 unloaded runs; either code must name itself in the trailer.
#[test]
fn a_worse_remote_shell_status_keeps_the_whine_and_names_its_own_code() {
    let (code, lines) = run_against_silent_peer("oc-rsync-no-such-command", true);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(
        lines[0], "oc-rsync: connection unexpectedly closed (0 bytes received so far) [sender]",
        "{lines:#?}"
    );
    let trailer = match code {
        Some(127) => "oc-rsync error: remote command not found (code 127) at ",
        Some(12) => "oc-rsync error: error in rsync protocol data stream (code 12) at ",
        other => panic!("exit {other:?}: {lines:#?}"),
    };
    assert!(
        lines[1].starts_with(trailer) && lines[1].contains(" [sender="),
        "{lines:#?}"
    );
}

/// A remote shell that runs the remote command but forwards only the first
/// `cut` bytes of its output, then ends the stream: the peer dies mid-transfer.
/// `dd bs=1` passes each byte straight through, so the cut lands exactly.
/// stdin is handed over through fd 3: POSIX points a background job's fd 0
/// at /dev/null before its redirections run, so dash would give `<&0` an
/// empty stream and the server would exit before speaking.
/// `dd` cannot retry `EAGAIN`, so callers pass `--blocking-io`: without it the
/// client leaves the remote shell's stdout non-blocking (upstream pipe.c:80-82)
/// and a slow reader makes `dd` die long before the cut.
fn write_truncating_rsh_shim(dir: &Path, cut: usize) -> PathBuf {
    let script = dir.join(format!("rsh-cut-{cut}.sh"));
    let fifo = dir.join(format!("out-{cut}.fifo"));
    let body = format!(
        "#!/bin/sh\nshift\nmkfifo '{fifo}'\nexec 3<&0\nsh -c \"$*\" <&3 > '{fifo}' &\nexec dd bs=1 count={cut} 3<&- < '{fifo}' 2>/dev/null\n",
        fifo = fifo.display(),
    );
    fs::write(&script, body).expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    script
}

/// Pulls a tree whose server output is cut after `cut` bytes.
/// Returns (exit code, client lines, server lines).
fn pull_cut_after(cut: usize) -> (Option<i32>, Vec<String>, Vec<String>) {
    pull_files_cut_after(cut, &[("big", 300_000)], &[])
}

/// Pulls `files` (name, size), with `extra` options, from a server whose
/// output is cut after `cut` bytes. Returns (exit code, client lines, server
/// lines).
fn pull_files_cut_after(
    cut: usize,
    files: &[(&str, u32)],
    extra: &[&str],
) -> (Option<i32>, Vec<String>, Vec<String>) {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir_all(&src).expect("create src");
    for &(name, size) in files {
        let data: Vec<u8> = (0..size)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        fs::write(src.join(name), &data).expect("write file");
    }
    let rsh = write_truncating_rsh_shim(temp.path(), cut);
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .arg("-a")
        .args(extra)
        .arg("-e")
        .arg(&rsh)
        .arg("--blocking-io")
        .arg(format!("--rsync-path={}", env!("CARGO_BIN_EXE_oc-rsync")))
        .arg(format!("peer:{}/", src.display()))
        .arg(format!("{}/", temp.path().join("dst").display()))
        .output()
        .expect("run oc-rsync");
    // The cut server's own stderr reaches the terminal too, interleaved with
    // the client's; its lines carry its role, the sender, either trailing
    // (whines, trailers) or leading (io.c:1035 rsyserr() prefixes "[sender] ").
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (server, client): (Vec<String>, Vec<String>) =
        stderr.lines().map(str::to_owned).partition(|line| {
            line.contains("[server=")
                || line.contains("[sender=")
                || line.ends_with("[server]")
                || line.ends_with("[sender]")
                || line.starts_with("oc-rsync: [sender] ")
        });
    (output.status.code(), client, server)
}

/// Parses N out of the whine's "(N bytes received so far) [role]".
fn whine_count(line: &str, role: &str) -> u64 {
    let prefix = "oc-rsync: connection unexpectedly closed (";
    let rest = line
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("not a whine: {line}"));
    let end = rest
        .find(&format!(" bytes received so far) [{role}]"))
        .expect("whine suffix");
    rest[..end].parse().expect("byte count")
}

/// A peer that dies mid-transfer gets the same two lines as one that never
/// spoke, and N counts every byte read after setup (io.c:1002 stats.total_read).
/// Cutting the stream 40000 bytes later must report exactly 40000 more bytes;
/// a constant or a frame-local count cannot pass that.
///
/// The cut lands after upstream's fork (main.c:1141 do_recv()), so the
/// generator follows the receiver with its own whine and trailer, naming the
/// little it read before the fork.
///
/// The server still has most of the file to send when the shim stops reading,
/// so its next write fails: like rsync 3.5.2's sender it prints `[sender] write
/// error: ...` with errno 32 and exits RERR_SOCKETIO (io.c:1031-1037). Those are
/// the server's lines, not the client's.
#[test]
fn pull_cut_mid_transfer_whines_with_the_bytes_read_since_setup() {
    let mut counts = Vec::new();
    for cut in [10_000usize, 50_000] {
        let (code, lines, server) = pull_cut_after(cut);
        assert_eq!(server.len(), 2, "{server:#?}");
        assert!(
            server[0].starts_with("oc-rsync: [sender] write error: ")
                && server[0].ends_with(" (32)"),
            "{server:#?}"
        );
        assert!(
            server[1].starts_with("oc-rsync error: error in socket IO (code 10) at ")
                && server[1].contains(" [sender="),
            "{server:#?}"
        );
        assert_eq!(code, Some(12), "{lines:#?}");
        assert_eq!(lines.len(), 4, "{lines:#?}");
        for (trailer, role) in [(&lines[1], "receiver"), (&lines[3], "generator")] {
            assert!(
                trailer.starts_with(
                    "oc-rsync error: error in rsync protocol data stream (code 12) at "
                ) && trailer.contains(&format!(" [{role}=")),
                "{lines:#?}"
            );
        }
        let count = whine_count(&lines[0], "receiver");
        assert!(
            count > 0 && count < cut as u64,
            "{count} vs cut {cut}: {lines:#?}"
        );
        let generator = whine_count(&lines[2], "generator");
        assert!(generator < count, "{generator} vs {count}: {lines:#?}");
        counts.push(count);
    }
    assert_eq!(counts[1] - counts[0], 40_000, "{counts:?}");
}

/// Pushes a small tree to a server whose output is cut after `cut` bytes.
/// Returns (exit code, client stderr lines, server bytes actually forwarded).
///
/// A failing client signals its remote shell and does not wait for it
/// (cleanup.c:165-171, :221-222), so `dd` ignores SIGUSR1 and keeps a copy of
/// the client's stderr: the captured output then ends only once `dd` has
/// exited and written its tally.
fn push_cut_after(cut: usize) -> (Option<i32>, Vec<String>, u64) {
    let temp = tempfile::tempdir().expect("tempdir");
    let src = temp.path().join("src");
    fs::create_dir_all(&src).expect("create src");
    for i in 0..3 {
        fs::write(src.join(format!("f{i}")), vec![b'x'; 1000 + i]).expect("write file");
    }
    let script = temp.path().join("rsh-count.sh");
    let fifo = temp.path().join("out.fifo");
    let tally = temp.path().join("dd.tally");
    let body = format!(
        "#!/bin/sh\nshift\nmkfifo '{fifo}'\nexec 3<&0\nsh -c \"$*\" <&3 > '{fifo}' &\ntrap '' USR1\nexec dd bs=1 count={cut} 3<&- 4>&2 < '{fifo}' 2>'{tally}'\n",
        fifo = fifo.display(),
        tally = tally.display(),
    );
    fs::write(&script, body).expect("write rsh shim");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .arg("-a")
        .arg("-e")
        .arg(&script)
        .arg("--blocking-io")
        .arg(format!("--rsync-path={}", env!("CARGO_BIN_EXE_oc-rsync")))
        .arg(format!("{}/", src.display()))
        .arg(format!("peer:{}/", temp.path().join("dst").display()))
        .output()
        .expect("run oc-rsync");
    // dd reports "<N> bytes ... copied" on stderr once it stops.
    let tally = fs::read_to_string(&tally).expect("read dd tally");
    let forwarded = tally
        .lines()
        .find_map(|line| line.split_once(" bytes").map(|(n, _)| n.trim().to_owned()))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no byte count in dd tally: {tally}"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stderr
        .lines()
        // The server's own report reaches the same stderr when the client
        // exits first (cleanup.c:165-171): an end-of-input or write-error line
        // and its trailer, all tagged with a server role. 3.5.1 at both ends
        // prints them too, in 22 of 72 runs under load. The client's lines
        // carry `[sender]` and stay under test.
        .filter(|line| {
            !line.contains("[server=")
                && !line.contains("[receiver=")
                && !line.contains("[generator=")
                && !line.ends_with("[server]")
                && !line.contains("[receiver]")
                && !line.contains("[generator]")
        })
        .map(str::to_owned)
        .collect();
    (output.status.code(), lines, forwarded)
}

/// A push whose server dies inside the goodbye exchange is not a clean run:
/// upstream's sender reads the closing NDX_DONEs through read_ndx_and_attrs()
/// and whines on EOF (main.c:978-1005 read_final_goodbye, io.c:288-310), so
/// every cut short of the full server stream exits 12 with the whine, and the
/// count tracks the cut byte for byte.
#[test]
fn push_cut_inside_the_goodbye_whines_instead_of_exiting_clean() {
    let (code, lines, total) = push_cut_after(1 << 30);
    assert_eq!(code, Some(0), "uncut push must succeed: {lines:#?}");
    let mut counts = Vec::new();
    for cut in (total as usize).saturating_sub(16)..total as usize {
        let (code, lines, forwarded) = push_cut_after(cut);
        assert_eq!(
            forwarded, cut as u64,
            "shim forwarded {forwarded}, wanted {cut}"
        );
        assert_eq!(code, Some(12), "cut {cut} of {total}: {lines:#?}");
        assert_eq!(lines.len(), 2, "cut {cut} of {total}: {lines:#?}");
        assert!(
            lines[1]
                .starts_with("oc-rsync error: error in rsync protocol data stream (code 12) at ")
                && lines[1].contains(" [sender="),
            "cut {cut} of {total}: {lines:#?}"
        );
        counts.push((cut as u64, whine_count(&lines[0], "sender")));
    }
    let (first_cut, first_count) = counts[0];
    for (cut, count) in &counts {
        assert_eq!(count - first_count, cut - first_cut, "{counts:?}");
    }
}
