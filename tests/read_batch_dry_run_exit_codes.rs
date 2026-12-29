//! A `--read-batch` replay that writes nothing ends with the exit code and the
//! messages of rsync 3.5.2, including the runs 3.5.2 fails.
//!
//! Under `--dry-run` 3.5.2 does not read the xattr values recorded behind a row
//! (receiver.c:987-989 tests `do_xfers`), so the bytes left over are taken for
//! the next row. Under `--list-only` it reads them and then tries to set the
//! entry's attributes in the working directory, where every write is refused
//! (receiver.c:995-997, syscall.c:1233). Which code follows depends on the bytes
//! and on what the working directory holds; no cell here names a code of its own.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use filetime::FileTime;
use test_support::file_times::set_file_mtime;

const SRC_MTIME: i64 = 1_600_000_000;
const OLD_MTIME: i64 = 1_500_000_000;

/// Protocols whose recorded rows carry item flags; `None` is the default.
const PROTOCOLS: [Option<u8>; 4] = [Some(29), Some(30), Some(31), None];

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn upstream_rsync() -> Option<PathBuf> {
    test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
        .map(|upstream| upstream.binary().to_path_buf())
}

fn stamp(path: &Path, secs: i64) {
    set_file_mtime(path, FileTime::from_unix_time(secs, 0)).expect("stamp");
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

fn protocol_flag(version: u8) -> String {
    format!("--protocol={version}")
}

/// What one run printed and how it ended.
#[derive(Debug, PartialEq)]
struct Outcome {
    code: Option<i32>,
    /// Lines of rsync's generator process, then those of its receiver: each
    /// process writes in a fixed order, but the two interleave freely.
    stdout: Vec<String>,
    stderr: Vec<String>,
}

impl Outcome {
    /// Equality, except for the order of the last two trailers when the
    /// generator of 3.5.2 kills its receiver: both processes write at once
    /// then, and either line comes first.
    fn equals(&self, other: &Self) -> bool {
        let settled = |lines: &[String]| {
            let mut lines = lines.to_vec();
            if lines.iter().any(|line| line.contains("SIGUSR1")) {
                let last_two = lines.len().saturating_sub(2);
                lines[last_two..].sort();
            }
            lines
        };
        self.code == other.code
            && self.stdout == other.stdout
            && settled(&self.stderr) == settled(&other.stderr)
    }
}

/// Runs `bin` in `cwd` and reduces its output to what both programs share.
///
/// Three things differ by design and are masked: the source location and the
/// version in a trailer, and the byte count of `connection unexpectedly
/// closed`, which in 3.5.2 depends on how the two processes were scheduled.
///
/// The lines of rsync's generator (listing and deletion rows) are put before
/// those of its receiver: each process prints in a fixed order, but the two
/// interleave freely on one stdout.
fn run(bin: &Path, cwd: &Path, args: &[&str]) -> Outcome {
    let out = Command::new(bin)
        .current_dir(cwd)
        .env("TZ", "UTC")
        .args(args)
        .output()
        .expect("spawn");
    let (generator, receiver): (Vec<String>, Vec<String>) = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .partition(|line| {
            line.starts_with("*deleting")
                || line.contains("cannot delete")
                || line.get(1..10).is_some_and(is_mode_text)
        });
    Outcome {
        code: out.status.code(),
        stdout: generator.into_iter().chain(receiver).collect(),
        stderr: String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|line| !line.is_empty())
            .map(mask)
            .collect(),
    }
}

/// Whether a listing row's permission column stands here.
fn is_mode_text(text: &str) -> bool {
    text.bytes().all(|b| b"rwxsStT-".contains(&b))
}

fn mask(line: &str) -> String {
    let line = line.replace("oc-rsync", "rsync");
    if let Some((before, rest)) = line.split_once("unexpectedly closed (") {
        let after = rest.split_once(" bytes").map_or(rest, |(_, after)| after);
        return format!("{before}unexpectedly closed (N bytes{after}");
    }
    match (line.rfind(" at "), line.rfind('['), line.rfind('=')) {
        (Some(at), Some(role), Some(version)) if at < role && role < version => {
            format!("{}{}]", &line[..at], &line[role - 1..version])
        }
        _ => line,
    }
}

/// Everything about a tree a write would change.
fn tree(root: &Path) -> Vec<String> {
    fn describe(path: &Path, out: &mut Vec<String>) {
        let meta = fs::symlink_metadata(path).expect("lstat");
        let mut attrs: Vec<_> = xattr::list(path)
            .expect("list xattrs")
            .map(|name| (name.clone(), xattr::get(path, &name).expect("get xattr")))
            .collect();
        attrs.sort();
        out.push(format!(
            "{} {:o} {}:{} ino={} ctime={}.{} mtime={} {:?} {attrs:?}",
            path.display(),
            meta.mode(),
            meta.uid(),
            meta.gid(),
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mtime(),
            meta.is_file().then(|| fs::read(path).expect("read")),
        ));
        if meta.is_dir() {
            for entry in fs::read_dir(path).expect("read dir") {
                describe(&entry.expect("entry").path(), out);
            }
        }
    }
    let mut out = Vec::new();
    describe(root, &mut out);
    out.sort();
    out
}

/// Runs both programs over the same destination and collects a difference.
///
/// At protocol 30 the receiver of 3.5.2 refuses leftover bytes at the end of the
/// batch while its generator is already telling it to stop: `kill(pid, SIGUSR2)`,
/// main.c:1288. 2 is the code of the receiver's own exit. When the signal wins,
/// 3.5.2 ends with 0 and prints nothing. oc-rsync has no such race, so only 2 is
/// accepted from it, and 2 or 0 from 3.5.2, at this protocol alone.
fn compare(
    what: &str,
    upstream: &Path,
    cwd: &Path,
    dest: &Path,
    args: &[&str],
    differences: &mut Vec<String>,
) -> Outcome {
    let before = tree(dest);
    let theirs = run(upstream, cwd, args);
    assert_eq!(before, tree(dest), "{what}: rsync 3.5.2 wrote");
    let ours = run(&oc_rsync(), cwd, args);
    assert_eq!(before, tree(dest), "{what}: oc-rsync wrote");
    let signal_won = args.contains(&"--protocol=30")
        && theirs.code == Some(0)
        && ours.code == Some(2)
        && theirs.stdout == ours.stdout;
    if !ours.equals(&theirs) && !signal_won {
        differences.push(format!("{what}\n  3.5.2 {theirs:#?}\n  oc    {ours:#?}"));
    }
    ours
}

/// Little-endian 32-bit fields, as a sum head and the tokens after it hold.
fn ints(values: &[i32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// An empty update of the next file: sum head, end of data, digest.
fn empty_update() -> Vec<u8> {
    [ints(&[0, 0, 0, 0, 0]), vec![0; 16]].concat()
}

/// A crafted xattr value: its name in the reports, its length, its first bytes.
type Crafted = (&'static str, usize, Vec<u8>);

/// The recorded length of the value is the first thing a dry run takes for a
/// row, so it picks the item flags that row seems to have.
const TRANSFER_ROW: usize = 0x180;
const ROW_WITH_XNAME: usize = 0x190;
const ROW_WITH_BASIS: usize = 0x188;

/// Values that lead the reader into each refusal of a damaged row, with the
/// largest numbers the fields hold among them: none may be used as a size
/// before it is checked.
fn crafted_values() -> Vec<Crafted> {
    let after_update = |tail: &[u8]| [empty_update(), tail.to_vec()].concat();
    vec![
        ("negative count", TRANSFER_ROW, ints(&[-5])),
        ("negative block length", TRANSFER_ROW, ints(&[1, -1])),
        ("large block length", TRANSFER_ROW, ints(&[1, i32::MAX])),
        ("block length above 128K", TRANSFER_ROW, ints(&[1, 131_073])),
        ("zero block length", TRANSFER_ROW, ints(&[1, 0])),
        ("wide checksum", TRANSFER_ROW, ints(&[1, 700, 18])),
        ("large remainder", TRANSFER_ROW, ints(&[1, 700, 2, 800])),
        ("negative remainder", TRANSFER_ROW, ints(&[1, 700, 2, -800])),
        (
            "block without a list",
            TRANSFER_ROW,
            ints(&[0, 0, 0, 0, -5]),
        ),
        (
            "smallest block index",
            TRANSFER_ROW,
            ints(&[3, 700, 2, 0, i32::MIN]),
        ),
        (
            "index above the list",
            TRANSFER_ROW,
            after_update(b"\xfe\x7f\xff\x00\x80"),
        ),
        // The index is refused before the name is looked at (rsync.c:399).
        (
            "index above the list, long name",
            TRANSFER_ROW,
            after_update(b"\xfe\x7f\xff\x00\x10\xff\xff"),
        ),
        (
            "largest index",
            TRANSFER_ROW,
            after_update(b"\xfe\xff\xff\xff\xff"),
        ),
        ("sub-list", TRANSFER_ROW, after_update(b"\xff\x64")),
        (
            "sub-list after the last",
            TRANSFER_ROW,
            after_update(b"\xff\x63"),
        ),
        ("long name", ROW_WITH_XNAME, b"\xff\xff".to_vec()),
        ("name of 4096 bytes", ROW_WITH_XNAME, b"\x90\x00".to_vec()),
        (
            "short name, bad count",
            ROW_WITH_XNAME,
            [b"\x03abc".to_vec(), ints(&[-6])].concat(),
        ),
        (
            "unknown basis, bad count",
            ROW_WITH_BASIS,
            [b"\x90".to_vec(), ints(&[-6])].concat(),
        ),
        ("early end", TRANSFER_ROW, empty_update()),
        // cleanup.c:263 keeps code 12 from the generator, which then finds the
        // pipe closed and says so.
        (
            COMPRESSED,
            TRANSFER_ROW,
            [ints(&[0; 4]), b"\x40\x20".to_vec(), vec![0xff; 32]].concat(),
        ),
    ]
}

/// The value that is read as compressed data, so its batch is recorded and
/// replayed with `-z`.
const COMPRESSED: &str = "damaged compressed data";

/// Four files and a directory. `f0` carries the crafted value; `f1` is the file
/// the damaged row lands on, up to date or not.
fn crafted_tree(root: &Path, first: &[u8], changed: bool) {
    fs::create_dir_all(root.join("zd")).expect("create tree");
    for index in 0..4 {
        let path = root.join(format!("f{index}"));
        let content: &[u8] = if changed && index == 1 {
            b"changed data\n"
        } else {
            b"same\n"
        };
        fs::write(&path, content).expect("write");
        chmod(&path, 0o644);
        let value = if index == 0 { first } else { &[b'k'; 40] };
        xattr::set(&path, "user.x", value).expect("set xattr");
        stamp(&path, SRC_MTIME);
    }
    stamp(&root.join("zd"), SRC_MTIME);
    stamp(root, SRC_MTIME);
}

/// Every refusal of a damaged row ends the dry run as in rsync 3.5.2: same
/// cause, same trailers of its two processes, same code.
///
/// Batches that end in the middle of a row are not compared. There 3.5.2 waits
/// for ever: `perform_io()` gives up the batch descriptor and never reports the
/// end of file. See [`a_dry_run_replay_ends_when_the_batch_ends_inside_a_row`].
#[test]
fn a_dry_run_replay_that_loses_its_place_fails_like_upstream() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };
    let root = tempfile::TempDir::new().expect("temp dir");
    let differences: Vec<String> = std::thread::scope(|scope| {
        // Every worker must be running before the first is waited for.
        #[allow(clippy::needless_collect)]
        let workers: Vec<_> = PROTOCOLS
            .into_iter()
            .map(|protocol| {
                let (upstream, root) = (&upstream, root.path());
                scope.spawn(move || {
                    let cwd = root.join(format!("{protocol:?}"));
                    fs::create_dir(&cwd).expect("create cell root");
                    let mut differences = Vec::new();
                    for (index, (name, length, start)) in crafted_values().iter().enumerate() {
                        for changed in [false, true] {
                            let mut value = start.clone();
                            value.resize(*length, 0);
                            let cell = format!("{index}{changed}");
                            let (src, dst) = (format!("s{cell}/"), format!("d{cell}/"));
                            crafted_tree(&cwd.join(&src), &value, changed);
                            crafted_tree(&cwd.join(&dst), &vec![b'o'; *length], false);
                            let protocol = protocol.map(protocol_flag);
                            let flags: Vec<&str> = std::iter::once("-rlptX")
                                .chain(protocol.as_deref())
                                .chain((*name == COMPRESSED).then_some("-z"))
                                .collect();
                            let record = format!("--only-write-batch=B{cell}");
                            let recorded = run(
                                upstream,
                                &cwd,
                                &[&flags[..], &[&record, &src, &dst]].concat(),
                            );
                            assert_eq!(recorded.code, Some(0), "{name}: {recorded:?}");
                            let batch = format!("--read-batch=B{cell}");
                            compare(
                                &format!("{name}, {protocol:?}, next file changed: {changed}"),
                                upstream,
                                &cwd,
                                &cwd.join(&dst),
                                &[&flags[..], &["-n", "-i", &batch, &dst]].concat(),
                                &mut differences,
                            );
                        }
                    }
                    differences
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker"))
            .collect()
    });
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// Records `src/` over `dst/` below `cwd` through a stand-in remote shell: a
/// batch oc-rsync writes in a local copy holds no attribute-only rows.
fn record_with_oc(cwd: &Path, flags: &[&str], batch: &str, src: &str, dst: &str) {
    fs::write(cwd.join("rsh"), b"shift\nexec \"$@\"\n").expect("write rsh");
    let rsync_path = format!("--rsync-path={}", oc_rsync().display());
    let record = format!("--only-write-batch={batch}");
    let remote = format!("h:{}/{dst}", cwd.display());
    let recorded = run(
        &oc_rsync(),
        cwd,
        &[flags, &["-e", "sh rsh", &rsync_path, &record, src, &remote]].concat(),
    );
    assert_eq!(recorded.code, Some(0), "record: {recorded:?}");
}

/// The refusals without rsync 3.5.2 at hand: a damaged size ends the run with
/// the cause and code 2, whatever its value, and nothing is written.
#[test]
fn a_dry_run_replay_refuses_damaged_sizes() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    for (index, (start, cause)) in [
        (ints(&[-5]), "Invalid checksum count -5 [receiver]"),
        (
            ints(&[1, i32::MAX]),
            "Invalid block length 2147483647 [receiver]",
        ),
        (
            ints(&[0, 0, 0, 0, i32::MIN]),
            "Invalid block index 2147483647 (count=0) [receiver]",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut value = start;
        value.resize(TRANSFER_ROW, 0);
        let (src, dst, batch) = (
            format!("s{index}/"),
            format!("d{index}/"),
            format!("B{index}"),
        );
        crafted_tree(&cwd.join(&src), &value, false);
        crafted_tree(&cwd.join(&dst), &[b'o'; TRANSFER_ROW], false);
        record_with_oc(cwd, &["-rlptX"], &batch, &src, &dst);
        let before = tree(&cwd.join(&dst));
        let batch = format!("--read-batch={batch}");
        let out = run(&oc_rsync(), cwd, &["-rlptX", "-n", "-i", &batch, &dst]);
        assert_eq!(before, tree(&cwd.join(&dst)), "{cause}");
        assert_eq!(out.code, Some(2), "{cause}: {out:?}");
        assert_eq!(
            out.stderr,
            [
                cause,
                "rsync error: protocol incompatibility (code 2) [receiver]"
            ],
        );
        // The rows before the damage were read in full and are reported.
        assert_eq!(out.stdout[0], ".f........x f0", "{cause}: {out:?}");
    }
}

/// A literal of 2 GiB announced by a damaged row runs into the end of the
/// batch. The run must end there with code 12, without waiting and without
/// setting the announced size aside: it gets 1 GiB of address space here.
#[test]
fn a_dry_run_replay_ends_when_the_batch_ends_inside_a_row() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    let mut value = ints(&[0, 0, 0, 0, i32::MAX]);
    value.resize(TRANSFER_ROW, 0);
    crafted_tree(&cwd.join("s"), &value, false);
    crafted_tree(&cwd.join("d"), &[b'o'; TRANSFER_ROW], false);
    record_with_oc(cwd, &["-rlptX"], "B", "s/", "d/");
    let before = tree(&cwd.join("d"));
    let oc = oc_rsync();
    let out = run(
        Path::new("sh"),
        cwd,
        &[
            "-c",
            "ulimit -v 1048576; exec \"$@\"",
            "sh",
            oc.to_str().expect("utf-8 path"),
            "-rlptX",
            "-n",
            "--read-batch=B",
            "d/",
        ],
    );
    assert_eq!(before, tree(&cwd.join("d")));
    assert_eq!(out.code, Some(12), "{out:?}");
    assert_eq!(
        out.stderr,
        [
            "rsync: connection unexpectedly closed (N bytes received so far) [receiver]",
            "rsync error: error in rsync protocol data stream (code 12) [receiver]",
        ],
    );
}

/// A batch cut in its header or file list ends every replay, written or not, as
/// in rsync 3.5.2: code 12 from the one process there is by then. The byte
/// count is part of the comparison: 3.5.2 never counts batch bytes.
///
/// Cut later, 3.5.2 waits for ever (see above), so there the run is held to its
/// own report: code 12, and the files before the cut written in full or not at
/// all.
#[test]
fn a_cut_batch_ends_a_replay_with_code_12() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    fs::create_dir(cwd.join("s")).expect("mkdir");
    for index in 0..4 {
        let path = cwd.join(format!("s/f{index}"));
        fs::write(&path, vec![b'a' + index; 50_000]).expect("write");
        stamp(&path, SRC_MTIME);
    }
    fs::create_dir(cwd.join("empty")).expect("mkdir");
    record_with_oc(cwd, &["-rlpt"], "B", "s/", "empty/");
    let batch = fs::read(cwd.join("B")).expect("read batch");
    let upstream = upstream_rsync();
    let replay = |bin: &Path, mode: &[&str], dest: &str| {
        fs::create_dir(cwd.join(dest)).expect("mkdir");
        let out = Command::new(bin)
            .current_dir(cwd)
            .args(["-rlpt", "--read-batch=C"])
            .args(mode)
            .arg(format!("{dest}/"))
            .output()
            .expect("spawn");
        let report = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), report)
    };
    let whole = |dest: &str| {
        let mut names: Vec<_> = fs::read_dir(cwd.join(dest))
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        for name in &names {
            assert_eq!(
                fs::read(cwd.join(dest).join(name)).expect("read copy"),
                fs::read(cwd.join("s").join(name)).expect("read source"),
                "{dest}/{name:?}"
            );
        }
        names.len()
    };
    for (cell, cut) in [0, 3, 4, 8, 13, 20, 60].into_iter().enumerate() {
        fs::write(cwd.join("C"), &batch[..cut]).expect("cut");
        for (index, mode) in [&[][..], &["-n"], &["--list-only"]].into_iter().enumerate() {
            let dest = format!("d{cell}-{index}");
            let (code, report) = replay(&oc_rsync(), mode, &dest);
            // Only the program's own name may differ.
            let first = report.lines().next().map(|line| {
                line.strip_prefix("oc-rsync: ")
                    .map_or_else(|| line.to_owned(), |rest| format!("rsync: {rest}"))
            });
            assert_eq!(
                (code, first.as_deref()),
                (
                    Some(12),
                    Some(
                        "rsync: connection unexpectedly closed (0 bytes received so far) [Receiver]"
                    )
                ),
                "cut at {cut}, {mode:?}: {report}"
            );
            assert_eq!(whole(&dest), 0, "cut at {cut}, {mode:?}");
            if let Some(upstream) = &upstream {
                let (theirs, their_report) = replay(upstream, mode, &format!("u{cell}-{index}"));
                assert_eq!(theirs, code, "cut at {cut}, {mode:?}: {their_report}");
                assert_eq!(
                    their_report.lines().next(),
                    first.as_deref(),
                    "cut at {cut}"
                );
                let trailer = |report: &str| report.lines().nth(1).map(mask);
                assert_eq!(trailer(&their_report), trailer(&report), "cut at {cut}");
            }
        }
    }
    let cut = batch.len() / 2;
    fs::write(cwd.join("C"), &batch[..cut]).expect("cut");
    for (index, mode) in [&[][..], &["-n"]].into_iter().enumerate() {
        let dest = format!("half{index}");
        let (code, report) = replay(&oc_rsync(), mode, &dest);
        assert_eq!(code, Some(12), "{mode:?}: {report}");
        assert_eq!(
            report.lines().map(mask).collect::<Vec<_>>(),
            [
                "rsync: connection unexpectedly closed (N bytes received so far) [receiver]",
                "rsync error: error in rsync protocol data stream (code 12) [receiver]",
            ],
            "{mode:?}"
        );
        assert_eq!(whole(&dest) > 0, mode.is_empty(), "{mode:?}");
    }
}

/// What differs between the recorded source and the destination.
#[derive(Clone, Copy, Debug)]
enum Difference {
    Xattr,
    Mode,
    DirTime,
    Group,
    Acl,
    Data,
    All,
}

impl Difference {
    const EACH: [Self; 7] = [
        Self::Xattr,
        Self::Mode,
        Self::DirTime,
        Self::Group,
        Self::Acl,
        Self::Data,
        Self::All,
    ];

    fn includes(self, other: Self) -> bool {
        matches!(self, Self::All) || std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

/// A second group this user may give a file to, when there is one.
fn other_group(dir: &Path) -> Option<u32> {
    let own = fs::metadata(dir).expect("stat").gid();
    let groups = Command::new("id").arg("-G").output().expect("spawn id");
    String::from_utf8_lossy(&groups.stdout)
        .split_whitespace()
        .filter_map(|gid| gid.parse().ok())
        .find(|gid| *gid != own)
}

/// Builds `d/`, `d/f` and `e` under `top`, with every xattr `size` bytes long.
/// `new` is the side whose attributes the batch records.
fn attr_tree(top: &Path, difference: Difference, size: usize, new: bool) {
    fs::create_dir_all(top.join("d")).expect("create tree");
    let content: &[u8] = if new && difference.includes(Difference::Data) {
        b"other data\n"
    } else {
        b"same\n"
    };
    fs::write(top.join("d/f"), content).expect("write");
    fs::write(top.join("e"), b"same\n").expect("write");
    for (name, old_mode, new_mode) in [
        ("d", 0o755, 0o700),
        ("d/f", 0o644, 0o600),
        ("e", 0o644, 0o600),
    ] {
        let path = top.join(name);
        // Every cell has rows that report xattrs: only those reach the step.
        let value = vec![if new { b'n' } else { b'o' }; size];
        xattr::set(&path, "user.note", &value).expect("set xattr");
        if new && difference.includes(Difference::Acl) {
            let set = Command::new("setfacl")
                .args(["-m", "u:12345:r"])
                .arg(&path)
                .status();
            // Without the tool or the support the cell compares equal ACLs.
            let _ = set;
        }
        let differs = new && difference.includes(Difference::Mode);
        chmod(&path, if differs { new_mode } else { old_mode });
        if new
            && difference.includes(Difference::Group)
            && let Some(gid) = other_group(top)
        {
            std::os::unix::fs::chown(&path, None, Some(gid)).expect("chgrp");
        }
    }
    for name in ["d/f", "e", "d", "."] {
        let differs = !new && name == "d" && difference.includes(Difference::DirTime);
        stamp(&top.join(name), if differs { OLD_MTIME } else { SRC_MTIME });
    }
}

/// Attribute differences under `-n` and `--list-only`, from the destination's
/// parent, where no entry has the recorded names, and from inside it.
///
/// Owners are in [`owner_and_access_time_rows_end_a_list_only_replay_like_upstream`].
#[test]
fn attribute_rows_end_a_replay_that_writes_nothing_like_upstream() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };
    let root = tempfile::TempDir::new().expect("temp dir");
    let differences: Vec<String> = std::thread::scope(|scope| {
        // Every worker must be running before the first is waited for.
        #[allow(clippy::needless_collect)]
        let workers: Vec<_> = [Some(28), Some(29), Some(30), Some(31), None]
            .into_iter()
            .map(|protocol| {
                let (upstream, root) = (&upstream, root.path());
                scope.spawn(move || {
                    let mut differences = Vec::new();
                    for difference in Difference::EACH {
                        // A value of up to 32 bytes travels in the file list,
                        // a longer one behind the row.
                        for size in [3, 300] {
                            let cwd = root.join(format!("{protocol:?}{difference:?}{size}"));
                            attr_tree(&cwd.join("src"), difference, size, true);
                            attr_tree(&cwd.join("dst"), difference, size, false);
                            attribute_cells(
                                upstream,
                                &cwd,
                                protocol,
                                &format!("{protocol:?}, {difference:?}, {size} bytes"),
                                &mut differences,
                            );
                        }
                    }
                    differences
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker"))
            .collect()
    });
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn attribute_cells(
    upstream: &Path,
    cwd: &Path,
    protocol: Option<u8>,
    what: &str,
    differences: &mut Vec<String>,
) {
    let protocol = protocol.map(protocol_flag);
    let protocol: Vec<&str> = protocol.as_deref().into_iter().collect();
    // Protocol 28 and 29 have no ACLs on the wire (compat.c:733-745).
    let kept = if protocol.first().is_some_and(|flag| *flag < "--protocol=30") {
        "-rlptgX"
    } else {
        "-rlptgAX"
    };
    let batch = cwd.join("B");
    let batch = batch.display();
    let recorded = run(
        upstream,
        cwd,
        &[
            &protocol[..],
            &[kept, &format!("--only-write-batch={batch}"), "src/", "dst/"],
        ]
        .concat(),
    );
    assert_eq!(recorded.code, Some(0), "{what}: {recorded:?}");
    let dest = cwd.join("dst");
    let read = format!("--read-batch={batch}");
    // The batch header restores `-X` from protocol 30 on (batch.c, flag_ptr[]).
    // Below it a replay without `-X` misreads the file list and runs into the
    // end of the batch there; with `-X` it gets to the rows.
    let keeps: &[&str] = if kept == "-rlptgX" {
        &["-rlpt", "-rlptX"]
    } else {
        &["-rlpt"]
    };
    for (dir, operand, keep) in [(cwd, "dst/"), (&dest, ".")]
        .into_iter()
        .flat_map(|(dir, operand)| keeps.iter().map(move |keep| (dir, operand, *keep)))
    {
        for mode in [
            &["-n", "-i"][..],
            &["--list-only"],
            &["--list-only", "--fake-super"],
            &["--list-only", "-n"],
        ] {
            let args = [&protocol[..], &[keep], mode, &[&read, operand]].concat();
            compare(
                &format!("{what}, {keep} {mode:?}, from {operand}"),
                upstream,
                dir,
                &dest,
                &args,
                differences,
            );
        }
    }
}

/// A listing that is cut short holds the directories 3.5.2 had got to: one whose
/// sub-list came with the damaged row is missing, one a transfer row followed is
/// there. A complete listing puts each directory ahead of its own files.
#[test]
fn a_listing_follows_the_sub_lists_like_upstream() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };
    let root = tempfile::TempDir::new().expect("temp dir");
    let mut differences = Vec::new();
    // Which file carries the value a dry run misreads.
    for damaged in ["e", "d1/f", "d2/g", "d2/d3/h", "none"] {
        for changed in [false, true] {
            let cwd = root
                .path()
                .join(format!("{damaged}{changed}").replace('/', "-"));
            for (side, new) in [("src", true), ("dst", false)] {
                let top = cwd.join(side);
                fs::create_dir_all(top.join("d1")).expect("create tree");
                fs::create_dir_all(top.join("d2/d3")).expect("create tree");
                for name in ["e", "d1/f", "d2/g", "d2/d3/h"] {
                    let path = top.join(name);
                    let content: &[u8] = if new && changed {
                        b"changed\n"
                    } else {
                        b"same\n"
                    };
                    fs::write(&path, content).expect("write");
                    if name == damaged {
                        let value = vec![if new { b'n' } else { b'o' }; 300];
                        xattr::set(&path, "user.note", &value).expect("set xattr");
                    }
                    stamp(&path, SRC_MTIME);
                }
                for name in ["d2/d3", "d2", "d1", "."] {
                    stamp(&top.join(name), SRC_MTIME);
                }
            }
            let recorded = run(
                &upstream,
                &cwd,
                &["-rlptX", "--only-write-batch=B", "src/", "dst/"],
            );
            assert_eq!(recorded.code, Some(0), "{damaged}: {recorded:?}");
            for mode in [
                &["--list-only"][..],
                &["--list-only", "-n"],
                &["-n", "-i"],
                &["-n", "--out-format=%i %n"],
            ] {
                compare(
                    &format!("{damaged}, changed: {changed}, {mode:?}"),
                    &upstream,
                    &cwd,
                    &cwd.join("dst"),
                    &[&["-rlptX"], mode, &["--read-batch=B", "dst/"]].concat(),
                    &mut differences,
                );
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// Owner, group and access time as `--list-only` compares them. `--super` and a
/// map to another id make an owner differ without the super-user: the write is
/// refused before the system could be asked for it (syscall.c:1233).
#[test]
fn owner_and_access_time_rows_end_a_list_only_replay_like_upstream() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    attr_tree(&cwd.join("src"), Difference::Xattr, 300, true);
    attr_tree(&cwd.join("dst"), Difference::Xattr, 300, false);
    // Later than every mtime and less than a day old, so that reading a file
    // to compare it does not move its access time on a `relatime` mount.
    let now = std::time::SystemTime::now();
    let earlier = now - std::time::Duration::from_secs(3600);
    for (side, atime) in [("src", earlier), ("dst", now)] {
        for name in ["d/f", "e"] {
            let times = std::fs::FileTimes::new().set_accessed(atime);
            std::fs::set_times(cwd.join(side).join(name), times).expect("set atime");
        }
    }
    let mut differences = Vec::new();
    for (record, replays) in [
        (
            "-rlptogX",
            &[
                &["--super"][..],
                &["--super", "--usermap=*:1234"],
                &["--super", "--groupmap=*:1234"],
                &["--super", "--usermap=*:1234", "--groupmap=*:1234"],
                &["--usermap=*:1234", "--groupmap=*:1234"],
                &["--fake-super", "--usermap=*:1234"],
            ][..],
        ),
        ("-rlptUX", &[&["-U"][..], &["-U", "--fake-super"]]),
    ] {
        let batch = cwd.join(format!("B{record}"));
        let write = format!("--only-write-batch={}", batch.display());
        let recorded = run(&upstream, cwd, &[record, &write, "src/", "dst/"]);
        assert_eq!(recorded.code, Some(0), "{record}: {recorded:?}");
        let read = format!("--read-batch={}", batch.display());
        let dest = cwd.join("dst");
        for flags in replays {
            for (dir, operand) in [(cwd, "dst/"), (dest.as_path(), ".")] {
                let args = [&["-rlpt", "--list-only"], *flags, &[&read, operand]].concat();
                compare(
                    &format!("{record}, {flags:?}, from {operand}"),
                    &upstream,
                    dir,
                    &dest,
                    &args,
                    &mut differences,
                );
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// The attribute step of `--list-only` without rsync 3.5.2 at hand: started
/// outside the destination it finds no entry of the recorded name, started
/// inside it reports the first write that is refused.
#[test]
fn a_list_only_replay_reports_the_attribute_step_it_cannot_take() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path().canonicalize().expect("canonicalize");
    attr_tree(&cwd.join("src"), Difference::Mode, 300, true);
    attr_tree(&cwd.join("dst"), Difference::Mode, 300, false);
    record_with_oc(&cwd, &["-rlptX"], "B", "src/", "dst/");
    let dest = cwd.join("dst");
    let read = format!("--read-batch={}", cwd.join("B").display());
    let before = tree(&dest);
    for (dir, operand, line) in [
        (
            &cwd,
            "dst/",
            format!(
                "rsync: [receiver] stat \"{}/e\" failed: No such file or directory (2)",
                cwd.display()
            ),
        ),
        (
            &dest,
            ".",
            format!(
                "rsync: [receiver] failed to set permissions on \"{}/e\": Read-only file system (30)",
                dest.display()
            ),
        ),
    ] {
        let out = run(&oc_rsync(), dir, &["-rlpt", "--list-only", &read, operand]);
        assert_eq!(before, tree(&dest), "{operand}");
        assert_eq!(out.code, Some(23), "{operand}: {out:?}");
        assert!(out.stderr.contains(&line), "{operand}: {out:?}");
        // A dry run leaves the step out (rsync.c:532).
        let dry = run(
            &oc_rsync(),
            dir,
            &["-rlpt", "--list-only", "-n", &read, operand],
        );
        assert!(!dry.stderr.contains(&line), "{operand}: {dry:?}");
    }
}

/// A `--temp-dir` that does not exist ends the run before anything is read,
/// also when nothing would be written (main.c:1123-1129).
///
/// Only the code is compared. oc-rsync names the directory with the destination
/// in front and folds the cause into the trailer, in every kind of run.
#[test]
fn a_missing_temp_dir_is_an_error_when_nothing_is_written() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    crafted_tree(&cwd.join("s"), b"new", true);
    crafted_tree(&cwd.join("d"), b"old", false);
    record_with_oc(cwd, &["-rlptX"], "B", "s/", "d/");
    let before = tree(&cwd.join("d"));
    let mut bins = vec![oc_rsync()];
    bins.extend(upstream_rsync());
    for bin in &bins {
        for mode in ["-n", "--list-only"] {
            for temp in ["--temp-dir=nope", "--temp-dir=/nope/nope"] {
                let out = run(bin, cwd, &["-rlpt", mode, temp, "--read-batch=B", "d/"]);
                let what = format!("{} {mode} {temp}: {out:?}", bin.display());
                assert_eq!(out.code, Some(1), "{what}");
                assert!(
                    out.stderr
                        .iter()
                        .any(|line| line.contains("The temp-dir does not exist: ")),
                    "{what}"
                );
                assert!(out.stdout.is_empty(), "{what}");
                assert_eq!(before, tree(&cwd.join("d")), "{what}");
            }
        }
    }
}

/// A directory where the batch has a file: a dry run says whether the real run
/// could clear it, and does not ask for the file when it could not
/// (generator.c:2595-2623).
#[test]
fn a_directory_in_the_way_of_a_file_is_reported_by_a_dry_run() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    fs::create_dir(cwd.join("s")).expect("create source");
    fs::write(cwd.join("s/f"), b"file\n").expect("write");
    stamp(&cwd.join("s/f"), SRC_MTIME);
    stamp(&cwd.join("s"), SRC_MTIME);
    fs::create_dir(cwd.join("empty")).expect("create dest");
    record_with_oc(cwd, &["-rlpt"], "B", "s/", "empty/");
    fs::create_dir_all(cwd.join("bare/f")).expect("create obstacle");
    fs::create_dir_all(cwd.join("full/f")).expect("create obstacle");
    fs::write(cwd.join("full/f/in"), b"in\n").expect("write");
    for dest in ["bare", "full"] {
        stamp(&cwd.join(dest), SRC_MTIME);
    }

    let upstream = upstream_rsync();
    let mut differences = Vec::new();
    for (dest, mode, code) in [
        ("full/", &["-n"][..], 23),
        ("full/", &["-n", "--force"], 0),
        ("full/", &["-n", "--delete"], 0),
        ("full/", &["--list-only"], 0),
        ("bare/", &["-n"], 0),
    ] {
        let args = [&["-rlpt", "-i"], mode, &["--read-batch=B", dest]].concat();
        let what = format!("{mode:?} {dest}");
        let ours = match &upstream {
            Some(bin) => compare(&what, bin, cwd, &cwd.join(dest), &args, &mut differences),
            None => run(&oc_rsync(), cwd, &args),
        };
        assert_eq!(ours.code, Some(code), "{what}: {ours:?}");
        if code == 23 {
            assert!(
                ours.stdout
                    .contains(&"cannot delete non-empty directory: f".to_owned()),
                "{ours:?}"
            );
            assert_eq!(ours.stderr[0], "could not make way for new regular file: f");
        }
        assert!(cwd.join(dest).join("f").is_dir(), "{what}");
    }
    assert!(cwd.join("full/f/in").exists());
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// Deletions that `--max-delete` refuses are reported once and end a replay
/// with 25, in a dry run and in a real one, whether a sweep or a directory in a
/// file's way asked for them (generator.c:3454-3459). The file that stays
/// blocked makes that run exit 23.
#[test]
fn a_replay_reports_the_deletions_max_delete_refused() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let cwd = root.path();
    fs::create_dir(cwd.join("s")).expect("create source");
    fs::write(cwd.join("s/f"), b"file\n").expect("write");
    stamp(&cwd.join("s/f"), SRC_MTIME);
    stamp(&cwd.join("s"), SRC_MTIME);
    fs::create_dir(cwd.join("empty")).expect("create dest");
    record_with_oc(cwd, &["-rlpt"], "inc", "s/", "empty/");
    record_with_oc(
        cwd,
        &["-rlpt", "--no-inc-recursive"],
        "whole",
        "s/",
        "empty/",
    );

    let mut bins = vec![("oc", oc_rsync())];
    bins.extend(upstream_rsync().map(|bin| ("up", bin)));
    let read = |batch: &str| format!("--read-batch={batch}");
    for (case, (blocked, batch, flags, code, skipped)) in [
        (
            false,
            "inc",
            &["--delete", "--max-delete=1"][..],
            25,
            Some(2),
        ),
        (
            false,
            "inc",
            &["--delete-delay", "--max-delete=0"],
            25,
            Some(3),
        ),
        (
            false,
            "whole",
            &["--delete-after", "--max-delete=1"],
            25,
            Some(2),
        ),
        (false, "inc", &["--delete-after", "--max-delete=1"], 1, None),
        (false, "inc", &["--delete", "--max-delete=3"], 0, None),
        (true, "inc", &["--force", "--max-delete=1"], 23, Some(2)),
        (true, "inc", &["--force", "--max-delete=3"], 0, None),
    ]
    .into_iter()
    .enumerate()
    {
        for dry in [true, false] {
            for (name, bin) in &bins {
                let dest = format!("d-{case}-{dry}-{name}/");
                let extras = cwd.join(&dest).join(if blocked { "f" } else { "" });
                fs::create_dir_all(&extras).expect("create dest");
                for extra in ["x1", "x2", "x3"] {
                    fs::write(extras.join(extra), b"extra\n").expect("write");
                }
                let before = tree(&cwd.join(&dest));
                let mode: &[&str] = if dry { &["-n"] } else { &[] };
                let recorded = read(batch);
                let args = [&["-rlpt"], mode, flags, &[&recorded, &dest]].concat();
                let out = run(bin, cwd, &args);
                let what = format!("{name} {args:?}: {out:?}");
                assert_eq!(out.code, Some(code), "{what}");
                let notices: Vec<&String> = out
                    .stderr
                    .iter()
                    .filter(|line| line.starts_with("Deletions stopped"))
                    .collect();
                let expected = skipped
                    .map(|n| format!("Deletions stopped due to --max-delete limit ({n} skipped)"));
                assert_eq!(notices, expected.iter().collect::<Vec<_>>(), "{what}");
                // --delete-after turns incremental recursion off, so a batch
                // recorded with it is refused (compat.c:179-182, :805-810).
                let refused = code == 1;
                assert_eq!(
                    refused,
                    out.stderr.iter().any(|line| line
                        .contains("Incompatible options specified for inc-recursive batch file.")),
                    "{what}"
                );
                if dry || refused {
                    assert_eq!(before, tree(&cwd.join(&dest)), "{what}");
                }
            }
        }
    }
}
