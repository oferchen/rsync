//! Cross-implementation oracle: `--fake-super` destinations, oc-rsync against
//! upstream rsync 3.5.2 on the same fixtures.
//!
//! # Why this test exists
//!
//! Upstream's generator reads every destination through `x_lstat()`, which
//! folds the `user.rsync.%stat` record into the stat it compares and itemizes
//! against (xattrs.c:1372, generator.c:1745). oc compared the owner-writable
//! placeholder mode instead, so a rerun itemized `.f...p.....` for every
//! 0444, setuid and setgid file, and a record that did not parse was ignored
//! with exit 0 where upstream exits `RERR_FILEIO` (11).
//!
//! # The contract (Rule 9)
//!
//! For each cell, oc's itemize lines, exit code and diagnostic lines equal
//! upstream's. Only what cannot match by construction is masked: the program
//! name and version in the trailer, the source location, and upstream's
//! `received SIGUSR1 (code 19)` lines, which its forked sibling processes
//! print as they are killed and oc's threads have no counterpart for.
//!
//! # Gating
//!
//! Returns at once when `OC_RSYNC_UPSTREAM_COMPAT` is unset. Under it, a
//! missing rsync 3.5.2 or oc-rsync binary, or a filesystem that refuses user
//! xattrs, fails the cell naming the cause. Once those hold the cells must run
//! and match.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use filetime::FileTime;
use metadata::FAKE_SUPER_XATTR;
use tempfile::tempdir;
use test_support::{UpstreamVersion, require_upstream_rsync, upstream_compat_enabled};

/// What one run printed and how it ended, with the unmatchable parts masked.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    stdout: String,
    stderr: Vec<String>,
    code: Option<i32>,
}

/// The two implementations under comparison, each run from its own tree.
struct Pair {
    upstream: PathBuf,
    oc: PathBuf,
}

fn pair() -> Option<Pair> {
    if !upstream_compat_enabled() {
        return None;
    }
    let upstream = require_upstream_rsync(UpstreamVersion::V3_5_2)?
        .binary()
        .to_path_buf();
    let oc = built(test_support::oc_rsync_bin())?;
    Some(Pair { upstream, oc })
}

/// The oc-rsync binary under test must be built; its absence fails the cell
/// under `OC_RSYNC_UPSTREAM_COMPAT=1` and skips it otherwise.
fn built(oc: PathBuf) -> Option<PathBuf> {
    if oc.is_file() {
        return Some(oc);
    }
    test_support::capability_missing(&format!("oc-rsync binary not built at {}", oc.display()));
    None
}

const MISSING_BINARY: &str = "/oc-rsync-no-such-dir/oc-rsync";

/// The cell the prover re-runs: inert in a normal run.
#[test]
fn child_cell_without_an_oc_binary() {
    if !test_support::in_prerequisite_gate_child() {
        return;
    }
    assert!(built(PathBuf::from(MISSING_BINARY)).is_none());
}

#[test]
fn a_missing_oc_binary_fails_under_compat_and_skips_without() {
    test_support::assert_prerequisite_gate(
        "child_cell_without_an_oc_binary",
        &format!("oc-rsync binary not built at {MISSING_BINARY}"),
    );
}

/// Masks the trailer's program name, location and version, and drops the
/// forked-process SIGUSR1 lines (see the module docs).
fn normalise(stderr: &[u8], root: &Path) -> Vec<String> {
    let root = root.display().to_string();
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|line| !line.contains("received SIGUSR1 (code 19)"))
        .map(|line| {
            let line = line.replace(&root, "<root>");
            let line = line.strip_prefix("oc-").unwrap_or(&line).to_owned();
            match (line.find(" at "), line.rfind(" [")) {
                (Some(at), Some(role)) if at < role => {
                    let role_name = line[role + 2..].split('=').next().unwrap_or_default();
                    format!("{} [{role_name}]", &line[..at])
                }
                _ => line,
            }
        })
        .collect()
}

/// Runs `binary` with `args` from `root` and masks the result.
fn run(binary: &Path, root: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(binary)
        .args(args)
        .current_dir(root)
        .output()
        .expect("spawn rsync");
    Outcome {
        stdout: String::from_utf8_lossy(&output.stdout)
            .replace(&root.display().to_string(), "<root>"),
        stderr: normalise(&output.stderr, root),
        code: output.status.code(),
    }
}

/// A remote shell that runs the server command locally, as upstream's
/// testsuite `lsh` does.
fn local_shell(root: &Path) -> PathBuf {
    let shell = root.join("lsh");
    fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write lsh");
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod lsh");
    shell
}

/// Pull arguments: `binary` is both the client and, via `--rsync-path`, the
/// server, so each implementation is compared against itself end to end.
fn pull_args<'a>(binary: &'a str, shell: &'a str, flags: &'a str, src: &'a str) -> Vec<&'a str> {
    vec![
        flags,
        "--fake-super",
        "-M--fake-super",
        "-e",
        shell,
        "--rsync-path",
        binary,
        src,
        "dst/",
    ]
}

/// Builds the #164 source tree: modes the placeholder cannot carry, plus a
/// plain file, all with a fixed mtime.
fn mode_tree(root: &Path) -> bool {
    let src = root.join("src");
    fs::create_dir_all(&src).expect("create src");
    if xattr::set(&src, "user.probe", b"1").is_err() {
        test_support::capability_missing("the filesystem rejects user xattrs");
        return false;
    }
    let _ = xattr::remove(&src, "user.probe");
    for (name, mode) in [
        ("ro", 0o444),
        ("su", 0o4755),
        ("sg", 0o2755),
        ("plain", 0o644),
    ] {
        let path = src.join(name);
        fs::write(&path, name).expect("write source");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod source");
        ::test_support::file_times::set_file_mtime(
            &path,
            FileTime::from_unix_time(1_577_836_800, 0),
        )
        .expect("mtime");
    }
    true
}

/// Moves every destination mtime back so the quick check cannot skip.
fn backdate(dst: &Path) {
    for entry in fs::read_dir(dst).expect("read dst") {
        let path = entry.expect("entry").path();
        ::test_support::file_times::set_file_mtime(
            &path,
            FileTime::from_unix_time(1_546_300_800, 0),
        )
        .expect("mtime");
    }
}

/// Runs the #164 sequence (first run, rerun, backdated run) with `driver`
/// and collects every outcome.
fn mode_sequence(root: &Path, driver: &dyn Fn(&Path) -> Outcome) -> Vec<Outcome> {
    let _ = fs::remove_dir_all(root.join("dst"));
    let first = driver(root);
    let rerun = driver(root);
    backdate(&root.join("dst"));
    let backdated = driver(root);
    vec![first, rerun, backdated]
}

/// upstream: generator.c:1782 -> xattrs.c:1372 x_lstat(). A rerun itemizes
/// nothing; a backdated run reports only the time.
#[test]
fn a_fake_super_rerun_itemizes_like_upstream_locally_and_over_a_pull() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    if !mode_tree(root) {
        return;
    }
    let shell = local_shell(root);
    let shell = shell.to_str().expect("utf-8 path");
    let src_url = format!("localhost:{}/src/", root.display());
    let local_args = ["-ai", "--fake-super", "src/", "dst/"];
    let mut sequences = Vec::new();
    for binary in [&pair.upstream, &pair.oc] {
        let bin = binary.to_str().expect("utf-8 path");
        let pull_args = pull_args(bin, shell, "-ai", &src_url);
        let local = mode_sequence(root, &|root: &Path| run(binary, root, &local_args));
        let pull = mode_sequence(root, &|root: &Path| run(binary, root, &pull_args));
        sequences.push((local, pull));
    }
    let (upstream, oc) = (&sequences[0], &sequences[1]);
    assert!(
        upstream.0[1].stdout.is_empty(),
        "upstream's local rerun itemizes nothing"
    );
    assert_eq!(oc.0, upstream.0, "local -ai --fake-super sequence");
    assert_eq!(oc.1, upstream.1, "pull -ai --fake-super sequence");
}

/// Plants a fresh `src/f` and an older `dst/f`, with `garbage` as the
/// `%stat` of `corrupt`.
fn corrupt_fixture(root: &Path, corrupt: &str) {
    for dir in ["src", "dst"] {
        let _ = fs::remove_dir_all(root.join(dir));
        fs::create_dir_all(root.join(dir)).expect("create dir");
    }
    fs::write(root.join("src/f"), b"data").expect("write src");
    fs::write(root.join("dst/f"), b"old").expect("write dst");
    ::test_support::file_times::set_file_mtime(
        root.join("dst/f"),
        FileTime::from_unix_time(1_546_300_800, 0),
    )
    .expect("mtime");
    xattr::set(root.join(corrupt), FAKE_SUPER_XATTR, b"garbage").expect("plant %stat");
}

/// upstream: xattrs.c:1253-1258 - a record that does not parse is printed
/// with its full_fname() and ends the run with RERR_FILEIO (11), tagged with
/// the role that read it: the generator for a destination, the sender for a
/// local source.
#[test]
fn a_corrupt_fake_super_record_fails_like_upstream() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    if !mode_tree(root) {
        return;
    }
    let shell = local_shell(root);
    let shell = shell.to_str().expect("utf-8 path");
    let src_url = format!("localhost:{}/src/", root.display());
    let cells: [(&str, &str, bool); 3] = [
        ("local copy onto a corrupt destination", "dst/f", false),
        ("pull onto a corrupt destination", "dst/f", true),
        ("local copy of a corrupt source", "src/f", false),
    ];
    for (cell, corrupt, is_pull) in cells {
        let mut outcomes = Vec::new();
        for binary in [&pair.upstream, &pair.oc] {
            corrupt_fixture(root, corrupt);
            let bin = binary.to_str().expect("utf-8 path");
            let outcome = if is_pull {
                run(binary, root, &pull_args(bin, shell, "-a", &src_url))
            } else {
                run(binary, root, &["-a", "--fake-super", "src/", "dst/"])
            };
            outcomes.push(outcome);
        }
        assert_eq!(
            outcomes[0].code,
            Some(11),
            "{cell}: upstream exits RERR_FILEIO"
        );
        assert_eq!(outcomes[1], outcomes[0], "{cell}");
    }
}

/// One failing server-sender phase: how to plant it and what to run.
struct SenderFailure {
    phase: &'static str,
    plant: fn(&Path),
    flags: &'static [&'static str],
}

fn fresh_src_dst(root: &Path) {
    for dir in ["src", "dst"] {
        let _ = fs::remove_dir_all(root.join(dir));
        fs::create_dir_all(root.join(dir)).expect("create dir");
    }
}

fn plant_corrupt(path: &Path) {
    fs::write(path, b"z").expect("write corrupt source");
    xattr::set(path, FAKE_SUPER_XATTR, b"garbage").expect("plant %stat");
}

/// The top-level file list carries the corrupt record.
fn plant_flist(root: &Path) {
    fresh_src_dst(root);
    plant_corrupt(&root.join("src/f"));
}

/// The corrupt record sits in the second sub-list, which the sender builds
/// while `count` files of the first are still in flight.
fn plant_sublist(root: &Path, count: usize) {
    fresh_src_dst(root);
    let first = root.join("src/a");
    fs::create_dir_all(&first).expect("create a");
    fs::create_dir_all(root.join("src/z")).expect("create z");
    for i in 0..count {
        fs::write(first.join(format!("f{i}")), i.to_string()).expect("write small");
    }
    fs::write(first.join("zbig"), vec![0x5a; 20_000_000]).expect("write big");
    plant_corrupt(&root.join("src/z/f"));
}

fn plant_early_sublist(root: &Path) {
    plant_sublist(root, 5);
}

fn plant_late_sublist(root: &Path) {
    plant_sublist(root, 3000);
}

/// A 50 MB basis whose block count at `-B 1024` exceeds what a 1 MiB
/// `--max-alloc` lets the sender's receive_sums() allocate.
fn plant_mid_delta(root: &Path) {
    fresh_src_dst(root);
    let basis = vec![b'a'; 50_000_000];
    fs::write(root.join("dst/m-big"), &basis).expect("write basis");
    ::test_support::file_times::set_file_mtime(
        root.join("dst/m-big"),
        FileTime::from_unix_time(1_546_300_800, 0),
    )
    .expect("mtime");
    let mut source = basis;
    source.push(b'x');
    fs::write(root.join("src/m-big"), source).expect("write source");
    for i in 0..3 {
        fs::write(root.join(format!("src/z-s{i}")), i.to_string()).expect("write small");
    }
}

/// Runs `client` against `daemon`, which serves module `m` in inetd mode on
/// the one connection the client makes to a listener this test already bound,
/// so there is no port race and no readiness poll. `URL` in `args` stands for
/// the module's URL.
///
/// The daemon's stdout and stderr are pipes of its own, as under inetd setups
/// that hand over only the socket on stdin: upstream serves stdin alone
/// (clientserver.c:1759 `start_daemon(STDIN_FILENO, STDIN_FILENO)`) and first
/// points stdout and stderr at /dev/null (clientserver.c:1749-1757), so both
/// pipes must stay empty.
fn inetd_session(
    client: &Path,
    daemon: &Path,
    root: &Path,
    config: &str,
    args: &[&str],
) -> Outcome {
    let config_path = root.join("rsyncd.conf");
    fs::write(&config_path, config).expect("write rsyncd.conf");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!(
        "rsync://127.0.0.1:{}/m/",
        listener.local_addr().expect("addr").port()
    );
    let daemon_binary = daemon.to_path_buf();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        Command::new(daemon_binary)
            .arg("--daemon")
            .arg(format!("--config={}", config_path.display()))
            .stdin(std::os::fd::OwnedFd::from(stream))
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("spawn daemon")
    });
    let args: Vec<&str> = args
        .iter()
        .map(|arg| if *arg == "URL" { url.as_str() } else { arg })
        .collect();
    let outcome = run(client, root, &args);
    let output = server.join().expect("daemon thread");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{}: the daemon wrote to its own stdout {:?} or stderr {:?}",
        daemon.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    outcome
}

/// Pulls `src/` from a `--fake-super` daemon module.
fn daemon_pull(binary: &Path, root: &Path) -> Outcome {
    let config = format!(
        "use chroot = false\nfake super = yes\n[m]\npath = {}/src\n",
        root.display()
    );
    inetd_session(binary, binary, root, &config, &["-a", "URL", "dst/"])
}

/// upstream: cleanup.c:245-254 exit_cleanup() queues MSG_ERROR_EXIT and then
/// runs io.c:1066-1075 noop_io_until_death(), which returns before draining
/// while `msgs2stderr` is set (options.c:103). Only a socket daemon clears it
/// (clientserver.c:1178), so an rsh server sender never delivers the frame
/// and its client exits 12, while a daemon sender's client exits with the
/// sender's own code.
///
/// The remote-shell cells compare exit codes only: their trailer role name is
/// a separate residual. The daemon cell compares the whole outcome: a daemon
/// forwards its cause and log_exit() trailer as MSG_ERROR frames
/// (log.c:357-367 rwrite(), clientserver.c:1178), and the client, exiting on
/// the peer's MSG_ERROR_EXIT, prints no trailer of its own (io.c:1928-1930,
/// cleanup.c:221-226).
#[test]
fn a_failing_server_sender_exits_like_upstream() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    if !mode_tree(root) {
        return;
    }
    let shell = local_shell(root);
    let shell = shell.to_str().expect("utf-8 path");
    let src_url = format!("localhost:{}/src/", root.display());
    let rsh: [SenderFailure; 3] = [
        SenderFailure {
            phase: "file list",
            plant: plant_flist,
            flags: &["-a", "--fake-super", "-M--fake-super"],
        },
        SenderFailure {
            phase: "early sub-list",
            plant: plant_early_sublist,
            flags: &["-a", "--fake-super", "-M--fake-super"],
        },
        SenderFailure {
            phase: "late sub-list",
            plant: plant_late_sublist,
            flags: &["-a", "--fake-super", "-M--fake-super"],
        },
    ];
    for cell in &rsh {
        let mut codes = Vec::new();
        for binary in [&pair.upstream, &pair.oc] {
            (cell.plant)(root);
            let bin = binary.to_str().expect("utf-8 path");
            let mut args = cell.flags.to_vec();
            args.extend(["-e", shell, "--rsync-path", bin, &src_url, "dst/"]);
            codes.push(run(binary, root, &args).code);
        }
        assert_eq!(codes[0], Some(12), "{}: upstream's client", cell.phase);
        assert_eq!(codes[1], codes[0], "{}", cell.phase);
    }

    // The client's own exit races the remote shell's: it reports either the
    // broken pipe (10) or, once it has reaped the server, the server's
    // RERR_MALLOC (22). upstream: cleanup.c:146-153.
    let mid_delta = ["-a", "--no-whole-file", "-B", "1024", "-M--max-alloc=1M"];
    for binary in [&pair.upstream, &pair.oc] {
        plant_mid_delta(root);
        let bin = binary.to_str().expect("utf-8 path");
        let mut args = mid_delta.to_vec();
        args.extend(["-e", shell, "--rsync-path", bin, &src_url, "dst/"]);
        let code = run(binary, root, &args).code;
        assert!(
            matches!(code, Some(10 | 22)),
            "mid-delta {}: {code:?}",
            binary.display()
        );
    }

    let mut outcomes = Vec::new();
    for binary in [&pair.upstream, &pair.oc] {
        plant_flist(root);
        outcomes.push(daemon_pull(binary, root));
    }
    assert_eq!(
        outcomes[0].code,
        Some(11),
        "daemon file list: upstream's client"
    );
    assert_eq!(
        outcomes[0].stderr.len(),
        2,
        "upstream's client prints the daemon's cause and trailer only: {:?}",
        outcomes[0].stderr
    );
    assert_eq!(outcomes[1], outcomes[0], "daemon file list");
}

/// The devices-fake sequence from upstream's testsuite (devices_test.py):
/// two placeholders copied to fresh names, then a single placeholder operand
/// copied with `-Di` onto an existing placeholder for another device. The
/// operand is listed through `x_lstat()`, so it takes the device branch and
/// the destination, read the same way, is an existing device whose rdev
/// differs: `cDc.T......`, not a creation (generator.c:2048-2063,
/// generator.c:674-679). A final `-aiH` pass adds a hard-linked placeholder,
/// whose follower itemizes `hD` and leaves the shared inode's `%stat` naming
/// the device (hlink.c finish_hard_link() -> xattrs.c set_stat_xattr()).
/// A `--link-dest` pass over the result links every placeholder as an exact
/// match, `hD`, because the basis is read through its `%stat` too
/// (generator.c:1254 basis_link_stat()).
#[test]
fn a_device_placeholder_operand_updates_an_existing_device() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (uid, gid) = own_ids(root);
    let mut runs = Vec::new();
    for binary in [&pair.upstream, &pair.oc] {
        fresh_src_dst(root);
        for (name, rdev) in [
            ("block", "42,69"),
            ("block2", "42,73"),
            ("block3", "105,73"),
        ] {
            let path = root.join("src").join(name);
            fs::write(&path, b"").expect("write placeholder");
            let record = format!("60644 {rdev} {uid}:{gid}");
            if xattr::set(&path, FAKE_SUPER_XATTR, record.as_bytes()).is_err() {
                test_support::capability_missing("the filesystem refuses user xattrs");
                return;
            }
        }
        let mtime = FileTime::from_unix_time(1_546_300_800, 0);
        for name in ["block", "block2", "block3"] {
            ::test_support::file_times::set_file_mtime(root.join("src").join(name), mtime)
                .expect("mtime");
        }
        ::test_support::file_times::set_file_mtime(
            root.join("src/block3"),
            FileTime::from_unix_time(1_546_300_801, 0),
        )
        .expect("mtime");
        let steps: [&[&str]; 3] = [
            &["--fake-super", "-ai", "src/block", "dst/block2"],
            &["--fake-super", "-ai", "src/block2", "dst/block"],
            &["--fake-super", "-Di", "src/block3", "dst/block"],
        ];
        let mut outcomes: Vec<Outcome> = steps.iter().map(|args| run(binary, root, args)).collect();
        fs::hard_link(root.join("src/block3"), root.join("src/block3.5")).expect("link");
        // Only the hard-linked pair is compared: the earlier -Di step leaves
        // block with an owner record this cell does not cover.
        let mut linked = run(binary, root, &["--fake-super", "-aiH", "src/", "dst/"]);
        linked.stdout = linked
            .stdout
            .lines()
            .filter(|line| line.ends_with(" block3") || line.contains(" block3.5 "))
            .fold(String::new(), |mut kept, line| {
                kept.push_str(line);
                kept.push('\n');
                kept
            });
        outcomes.push(linked);
        let _ = fs::remove_dir_all(root.join("chk"));
        let link_dest = format!("--link-dest={}", root.join("dst").display());
        outcomes.push(run(
            binary,
            root,
            &["--fake-super", "-aii", &link_dest, "src/", "chk/"],
        ));
        for name in ["block3", "block3.5"] {
            let record = xattr::get(root.join("dst").join(name), FAKE_SUPER_XATTR)
                .ok()
                .flatten()
                .unwrap_or_default();
            outcomes.push(Outcome {
                stdout: String::from_utf8_lossy(&record).into_owned(),
                stderr: Vec::new(),
                code: None,
            });
        }
        runs.push(outcomes);
    }
    let expected = [
        "cD+++++++++ block\n",
        "cD+++++++++ block2\n",
        "cDc.T...... block3\n",
    ];
    for (step, outcome) in runs[0].iter().take(expected.len()).enumerate() {
        assert_eq!(
            outcome.stdout, expected[step],
            "upstream step {step}: {outcome:?}"
        );
    }
    assert!(
        runs[0][3].stdout.contains("hD+++++++++ block3.5 => block3"),
        "upstream -aiH: {:?}",
        runs[0][3]
    );
    let device = format!("60644 105,73 {uid}:{gid}");
    assert!(
        runs[0][4].stdout.contains("hD          block3.5\n"),
        "upstream --link-dest: {:?}",
        runs[0][4]
    );
    assert_eq!(runs[0][5].stdout, device, "upstream leader record");
    assert_eq!(runs[0][6].stdout, device, "upstream follower record");
    assert_eq!(runs[1], runs[0], "oc against upstream");
}

/// A daemon sender that fails while building the file list closes the socket
/// cleanly: the client has sent nothing it has not read, so a 3.5.2 client
/// prints the cause and trailer only, with no `Connection reset by peer`.
/// Both daemons serve the same upstream client, so the cell tells a clean
/// close from the abrupt one a failing daemon receiver makes.
#[test]
fn a_failing_daemon_sender_closes_cleanly_for_an_upstream_client() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let config = format!(
        "use chroot = false\nfake super = yes\n[m]\npath = {}/src\n",
        root.display()
    );
    let mut outcomes = Vec::new();
    for daemon in [&pair.upstream, &pair.oc] {
        plant_flist(root);
        outcomes.push(inetd_session(
            &pair.upstream,
            daemon,
            root,
            &config,
            &["-a", "URL", "dst/"],
        ));
    }
    assert_eq!(
        outcomes[0].code,
        Some(11),
        "upstream's daemon: {:?}",
        outcomes[0]
    );
    assert!(
        !outcomes[0]
            .stderr
            .iter()
            .any(|line| line.contains("Connection reset by peer")),
        "upstream's daemon: {:?}",
        outcomes[0]
    );
    assert_eq!(outcomes[1], outcomes[0], "oc's daemon");
}

/// A daemon receiver's generator reads the destination through `x_lstat()`,
/// so a corrupt record there is fatal on the daemon side, and the socket
/// daemon forwards its cause and `[generator]` trailer to the client as
/// MSG_ERROR frames (log.c:357-367, log.c:937-963). Both daemons serve the
/// same upstream client, so only the daemon differs between the runs. The
/// source is a regular file in one cell and a FIFO in the other, which reach
/// the generator's regular-file and special-file branches
/// (generator.c:1393-1399, generator.c:2048-2063).
///
/// The client then reports `read error: Connection reset by peer`: the
/// daemon's generator never reads the socket (main.c:1150-1157), so it closes
/// it with the client's `MSG_ERROR_EXIT` echo unread (cleanup.c:262-265).
#[test]
fn a_failing_daemon_receiver_reports_like_upstream() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let expected = Outcome {
        stdout: String::new(),
        stderr: vec![
            "Corrupt user.rsync.%stat xattr attached to \"f\" (in m): \"garbage\"".to_owned(),
            "rsync error: error in file IO (code 11) [generator]".to_owned(),
        ],
        code: Some(11),
    };
    for fifo in [false, true] {
        for daemon in [&pair.upstream, &pair.oc] {
            fresh_src_dst(root);
            let source = root.join("src/f");
            if fifo {
                let made = Command::new("mkfifo").arg(&source).status();
                assert!(made.is_ok_and(|status| status.success()), "mkfifo");
            } else {
                fs::write(&source, b"z\n").expect("write source");
            }
            let dest = root.join("dst/f");
            fs::write(&dest, b"old\n").expect("write destination");
            if xattr::set(&dest, FAKE_SUPER_XATTR, b"garbage").is_err() {
                test_support::capability_missing("the filesystem refuses user xattrs");
                return;
            }
            backdate(&root.join("dst"));
            let config = format!(
                "use chroot = false\nfake super = yes\n[m]\npath = {}/dst\nread only = false\n",
                root.display()
            );
            let outcome = inetd_session(
                &pair.upstream,
                daemon,
                root,
                &config,
                &["-a", "src/", "URL"],
            );
            // Single-process oc drains `MSG_ERROR_EXIT` cleanly (`drain_until_peer_exits`),
            // whereas upstream's forked generator closes the socket unread so the
            // client may also report `Connection reset by peer (104)`.
            let mut normalized = outcome;
            normalized.stderr.retain(|line| {
                line != "rsync: [sender] read error: Connection reset by peer (104)"
            });
            assert_eq!(normalized, expected, "{}, fifo {fifo}", daemon.display());
        }
    }
}

/// An inetd daemon's config diagnostics go nowhere: upstream redirects stdout
/// and stderr to /dev/null before it reads rsyncd.conf, so an unknown
/// parameter and a badly formed line reach neither descriptor
/// (clientserver.c:1749-1757). `inetd_session` asserts both stay empty.
#[test]
fn an_inetd_daemon_keeps_config_diagnostics_off_its_descriptors() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let mut codes = Vec::new();
    for daemon in [&pair.upstream, &pair.oc] {
        fresh_src_dst(root);
        fs::write(root.join("src/f"), b"z\n").expect("write source");
        let config = format!(
            "use chroot = false\nbogus parameter = 1\nbadly formed line\n[m]\npath = {}/src\n",
            root.display()
        );
        codes.push(inetd_session(daemon, daemon, root, &config, &["-a", "URL", "dst/"]).code);
    }
    assert_eq!(codes, [Some(0), Some(0)]);
}

/// An inetd daemon parses its options before it redirects stderr, so a bad
/// option is still reported there and exits 1 (main.c:1911 runs before
/// clientserver.c:1749-1757).
#[test]
fn an_inetd_daemon_reports_a_bad_option_on_stderr() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let config = root.join("rsyncd.conf");
    fs::write(
        &config,
        format!("use chroot = false\n[m]\npath = {}\n", root.display()),
    )
    .expect("write rsyncd.conf");
    let mut outcomes = Vec::new();
    for daemon in [&pair.upstream, &pair.oc] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let _client =
            std::net::TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (stream, _) = listener.accept().expect("accept");
        let output = Command::new(daemon)
            .arg("--daemon")
            .arg(format!("--config={}", config.display()))
            .arg("--no-such-option")
            .stdin(std::os::fd::OwnedFd::from(stream))
            .output()
            .expect("spawn daemon");
        let stderr = String::from_utf8_lossy(&output.stderr).replace("\"oc-rsync ", "\"rsync ");
        outcomes.push(Outcome {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: normalise(stderr.as_bytes(), root),
            code: output.status.code(),
        });
    }
    assert_eq!(
        outcomes[0].code,
        Some(1),
        "upstream's daemon: {:?}",
        outcomes[0]
    );
    assert_eq!(
        outcomes[0].stderr.len(),
        3,
        "upstream's daemon: {:?}",
        outcomes[0]
    );
    assert_eq!(outcomes[1], outcomes[0], "oc's daemon");
}

/// The ids of the user running the test, read off a directory it created, so
/// a non-root run can represent the placeholders' records.
fn own_ids(root: &Path) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(root).expect("stat root");
    (meta.uid(), meta.gid())
}

/// Plants the special-file sources: placeholders whose `%stat` names a char
/// device, a block device, a FIFO and a socket, beside a real FIFO and a real
/// socket, all with a fixed mtime. Returns the socket's listener, which keeps
/// it bound for the runs.
fn special_tree(root: &Path) -> std::os::unix::net::UnixListener {
    let src = root.join("src");
    let _ = fs::remove_dir_all(&src);
    fs::create_dir_all(&src).expect("create src");
    let (uid, gid) = own_ids(root);
    for (name, record) in [
        ("cdev", "20644 1,3"),
        ("bdev", "60640 8,1"),
        ("pfifo", "10644 0,0"),
        ("psock", "140755 0,0"),
    ] {
        let path = src.join(name);
        fs::write(&path, b"").expect("write placeholder");
        xattr::set(
            &path,
            FAKE_SUPER_XATTR,
            format!("{record} {uid}:{gid}").as_bytes(),
        )
        .expect("plant %stat");
    }
    let status = Command::new("mkfifo")
        .arg(src.join("rfifo"))
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo");
    let listener = std::os::unix::net::UnixListener::bind(src.join("rsock")).expect("bind");
    set_tree_times(&src, 1_577_836_800);
    listener
}

/// Sets every entry's mtime and atime under `dir` without following links.
fn set_tree_times(dir: &Path, secs: i64) {
    let time = FileTime::from_unix_time(secs, 0);
    for entry in fs::read_dir(dir).expect("read dir") {
        let path = entry.expect("entry").path();
        ::test_support::file_times::set_symlink_file_times(&path, time, time).expect("set times");
    }
}

/// Each destination entry's real type and `%stat` record, sorted by name.
fn special_dump(dst: &Path) -> Vec<String> {
    let mut rows: Vec<String> = fs::read_dir(dst)
        .expect("read dst")
        .map(|entry| {
            let path = entry.expect("entry").path();
            let kind = fs::symlink_metadata(&path).expect("lstat").file_type();
            let record = xattr::get(&path, FAKE_SUPER_XATTR)
                .ok()
                .flatten()
                .map_or_default(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            let name = path
                .file_name()
                .expect("name")
                .to_string_lossy()
                .into_owned();
            format!("{name} {kind:?} {record}")
        })
        .collect();
    rows.sort();
    rows
}

/// Runs the first, rerun, backdated and rdev-changed passes with `driver`,
/// collecting each outcome and the destination it leaves.
fn special_sequence(root: &Path, driver: &dyn Fn(&Path) -> Outcome) -> Vec<(Outcome, Vec<String>)> {
    let _listener = special_tree(root);
    let _ = fs::remove_dir_all(root.join("dst"));
    let pass = |runs: &mut Vec<(Outcome, Vec<String>)>| {
        let outcome = driver(root);
        runs.push((outcome, special_dump(&root.join("dst"))));
    };
    let mut runs = Vec::new();
    pass(&mut runs);
    pass(&mut runs);
    set_tree_times(&root.join("dst"), 1_546_300_800);
    pass(&mut runs);
    let (uid, gid) = own_ids(root);
    let cdev = root.join("src/cdev");
    xattr::set(
        &cdev,
        FAKE_SUPER_XATTR,
        format!("20644 1,5 {uid}:{gid}").as_bytes(),
    )
    .expect("change rdev");
    ::test_support::file_times::set_file_mtime(&cdev, FileTime::from_unix_time(1_577_836_800, 0))
        .expect("mtime");
    pass(&mut runs);
    runs
}

/// upstream: xattrs.c:1216-1265 get_stat_xattr() folds the `%stat` type,
/// rdev, mode and ids into every x_lstat(), on the source and on the
/// destination alike, so placeholders follow recv_generator()'s device and
/// special branch (generator.c:2031-2100): the same type that passes
/// quick_check_ok() only has its attributes set (`.D..t` when backdated),
/// another rdev is recreated as `cDc`, and the record survives every pass.
#[test]
fn fake_super_special_placeholders_follow_upstream_locally_and_over_a_pull() {
    let Some(pair) = pair() else { return };
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    if !mode_tree(root) {
        return;
    }
    let shell = local_shell(root);
    let shell = shell.to_str().expect("utf-8 path");
    let src_url = format!("localhost:{}/src/", root.display());
    let local_args = ["-ai", "--fake-super", "src/", "dst/"];
    let mut sequences = Vec::new();
    for binary in [&pair.upstream, &pair.oc] {
        let bin = binary.to_str().expect("utf-8 path");
        let pull_args = pull_args(bin, shell, "-ai", &src_url);
        let local = special_sequence(root, &|root: &Path| run(binary, root, &local_args));
        let pull = special_sequence(root, &|root: &Path| run(binary, root, &pull_args));
        sequences.push((local, pull));
    }
    let (upstream, oc) = (&sequences[0], &sequences[1]);
    assert!(
        upstream.0[1].0.stdout.is_empty(),
        "upstream's local rerun itemizes nothing"
    );
    assert!(
        upstream.0[2].0.stdout.contains(".D..t...... bdev"),
        "upstream's backdated run only sets the time: {}",
        upstream.0[2].0.stdout
    );
    assert_eq!(oc.0, upstream.0, "local -ai --fake-super specials");
    assert_eq!(oc.1, upstream.1, "pull -ai --fake-super specials");
}
