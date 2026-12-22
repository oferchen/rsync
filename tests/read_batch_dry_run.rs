//! A `--read-batch` replay under `--dry-run` or `--list-only` reports what
//! the batch holds and leaves the destination exactly as it was.
//!
//! Under `--dry-run` rsync 3.5.2 clears `do_xfers` (options.c:2572-2573), so
//! its receiver logs each recorded row that its generator asks for and drains
//! the row's data off the batch instead of applying it (receiver.c:997-1002).
//! `--list-only` leaves `do_xfers` set: the generator lists each entry and
//! asks for none (generator.c:1675-1681), so the receiver discards every
//! recorded row (receiver.c:980-993).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use filetime::FileTime;
use test_support::file_times::set_file_mtime;

const SRC_MTIME: i64 = 1_600_000_000;
const OLD_MTIME: i64 = 1_500_000_000;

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

fn write(path: &Path, content: &[u8], mtime: i64) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
    fs::write(path, content).expect("write");
    stamp(path, mtime);
}

/// 60 KB whose middle differs between source and destination, so a delta
/// recording carries both literals and block references.
fn payload(middle: &[u8]) -> Vec<u8> {
    let mut data = b"aaaa\n".repeat(6000);
    data.extend_from_slice(middle);
    data.extend_from_slice(&b"bbbb\n".repeat(6000));
    data
}

/// What the destination holds before the replay.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Dest {
    /// Older copies the batch updates, one unrelated entry, one up-to-date file.
    Old,
    /// Everything the batch would transfer is already there.
    UpToDate,
}

/// One line per entry: name, type and mode, inode, link count, size, times and
/// content, so a rewrite that restores the same bytes still shows.
fn tree(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("entry").path();
            let meta = fs::symlink_metadata(&path).expect("lstat");
            let content = if meta.is_file() {
                fs::read(&path).expect("read")
            } else if meta.is_symlink() {
                fs::read_link(&path)
                    .expect("readlink")
                    .into_os_string()
                    .into_encoded_bytes()
            } else {
                Vec::new()
            };
            out.push(format!(
                "{} {:o} ino={} nlink={} mtime={}.{} {:?}",
                path.strip_prefix(root).expect("below root").display(),
                meta.mode(),
                meta.ino(),
                meta.nlink(),
                meta.mtime(),
                meta.mtime_nsec(),
                content,
            ));
            if meta.is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut out = vec![format!(". {}", fs::metadata(root).expect("stat").mtime())];
    walk(root, root, &mut out);
    out.sort();
    out
}

struct Fixture {
    root: tempfile::TempDir,
    batch: PathBuf,
}

/// The result of one replay.
struct Replay {
    code: Option<i32>,
    stdout: Vec<String>,
    stderr: String,
    before: Vec<String>,
    after: Vec<String>,
}

impl Fixture {
    /// Records an update of a [`Dest::Old`] destination with `recorder`.
    fn recorded_by(recorder: &Path, flags: &[&str]) -> Self {
        let root = tempfile::TempDir::new().expect("temp dir");
        let fixture = Self {
            batch: root.path().join("batch"),
            root,
        };
        let src = fixture.root.path().join("src");
        Self::populate(&src);
        let dest = fixture.dest("recorded", Dest::Old);
        let out = Command::new(recorder)
            .args(["-rlptH", "--no-whole-file"])
            .args(flags)
            .arg(format!("--only-write-batch={}", fixture.batch.display()))
            .arg(format!("{}/", src.display()))
            .arg(format!("{}/", dest.display()))
            .output()
            .expect("spawn recorder");
        assert!(
            out.status.success(),
            "record failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        fixture
    }

    fn populate(src: &Path) {
        write(&src.join("f"), &payload(b"new"), SRC_MTIME);
        write(&src.join("same"), b"same\n", SRC_MTIME);
        write(&src.join("newdir/n"), b"n\n", SRC_MTIME);
        write(&src.join("k1"), b"linked\n", SRC_MTIME);
        fs::hard_link(src.join("k1"), src.join("k2")).expect("hard link");
        symlink("f", src.join("l")).expect("symlink");
        stamp(&src.join("newdir"), SRC_MTIME);
        stamp(src, SRC_MTIME);
    }

    fn dest(&self, name: &str, kind: Dest) -> PathBuf {
        let dest = self.root.path().join(name);
        match kind {
            Dest::UpToDate => Self::populate(&dest),
            Dest::Old => {
                write(&dest.join("f"), &payload(b"old!"), OLD_MTIME);
                fs::set_permissions(dest.join("f"), fs::Permissions::from_mode(0o600))
                    .expect("chmod");
                write(&dest.join("same"), b"same\n", SRC_MTIME);
                write(&dest.join("extra"), b"x\n", OLD_MTIME);
                stamp(&dest, OLD_MTIME);
            }
        }
        dest
    }

    fn replay(&self, replayer: &Path, name: &str, kind: Dest, flags: &[&str]) -> Replay {
        let dest = self.dest(name, kind);
        let before = tree(&dest);
        let out = Command::new(replayer)
            .current_dir(self.root.path())
            .env("TZ", "UTC")
            .arg("-rlptH")
            .args(flags)
            .arg(format!("--read-batch={}", self.batch.display()))
            .arg(format!("{name}/"))
            .output()
            .expect("spawn replayer");
        Replay {
            code: out.status.code(),
            stdout: rows(&out.stdout),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            before,
            after: tree(&dest),
        }
    }
}

/// The report lines: those of rsync's generator (listing and deletion rows),
/// then those of its receiver. Each process prints in a fixed order, but the two
/// interleave freely on one stdout. The byte and time totals of `--stats` depend
/// on the run and are left out.
fn rows(stdout: &[u8]) -> Vec<String> {
    let (mut generator, receiver): (Vec<String>, Vec<String>) = String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| {
            !["sent ", "total size ", "File list ", "Total bytes "]
                .iter()
                .any(|total| line.starts_with(total))
        })
        .map(str::to_owned)
        .partition(|line| {
            line.starts_with("*deleting") || line.get(1..10).is_some_and(is_mode_text)
        });
    generator.extend(receiver);
    generator
}

/// Whether a listing row's permission column stands here.
fn is_mode_text(text: &str) -> bool {
    text.bytes().all(|b| b"rwxsStT-".contains(&b))
}

/// Option sets whose real replay writes in a different way: a renamed temp
/// file, the destination itself, a backup, a partial directory.
const WRITE_PATHS: &[(&[&str], &[&str])] = &[
    (&[], &[]),
    (&["--no-inc-recursive"], &["--no-inc-recursive"]),
    (&["--protocol=29"], &[]),
    (&["-z"], &["-z"]),
    (&["--inplace"], &["--inplace"]),
    (&["--inplace"], &["--inplace", "--backup"]),
    (&[], &["--backup"]),
    (&[], &["--backup", "--backup-dir=old"]),
    (&[], &["--partial-dir=.p"]),
    (&["--append"], &["--append"]),
    (&["--delete"], &["--delete"]),
];

/// Every way a replay writes is off under `-n` and `--list-only`, whatever is
/// already at the destination, and the run succeeds: the drained data leaves
/// the batch in step for the rows after it.
#[test]
fn a_replay_that_transfers_nothing_leaves_the_destination_alone() {
    for (index, (record, replay)) in WRITE_PATHS.iter().enumerate() {
        let fixture = Fixture::recorded_by(&oc_rsync(), record);
        for kind in [Dest::Old, Dest::UpToDate] {
            for mode in ["-n", "--list-only"] {
                let flags = [&[mode, "-i"], *replay].concat();
                let name = format!("dest{index}{kind:?}{mode}");
                let run = fixture.replay(&oc_rsync(), &name, kind, &flags);
                let what = format!("record {record:?}, replay {flags:?}, {kind:?}");
                assert_eq!(run.before, run.after, "{what}: destination changed");
                assert_eq!(run.code, Some(0), "{what}: {}", run.stderr);
                assert_eq!(run.stderr, "", "{what}");
            }
        }
        // The same replay without -n does write, so the cells above are not
        // satisfied by a batch that has nothing to apply.
        let real = fixture.replay(&oc_rsync(), &format!("real{index}"), Dest::Old, replay);
        assert_ne!(real.before, real.after, "{replay:?}: control replay");
    }
}

/// The listing is what `--list-only` is for, so an output format asked for on
/// top of it does not take its place.
#[test]
fn an_output_format_keeps_the_listing_of_a_list_only_replay() {
    let fixture = Fixture::recorded_by(&oc_rsync(), &[]);
    let list = |name: &str, flags: &[&str]| {
        let run = fixture.replay(&oc_rsync(), name, Dest::Old, flags);
        assert_eq!(run.code, Some(0), "{flags:?}: {}", run.stderr);
        run.stdout
    };
    let listing: Vec<String> = list("plain", &["--list-only"])
        .into_iter()
        .filter(|row| !row.contains("batched update"))
        .collect();
    assert!(
        listing.iter().any(|row| row.ends_with(" newdir/n")),
        "{listing:?}"
    );
    let formatted = list("formatted", &["--list-only", "--out-format=%i %n"]);
    for row in &listing {
        assert!(formatted.contains(row), "{row}: {formatted:?}");
    }
}

/// `-n` names the updates the destination needs and skips the ones it already
/// has, as the real replay does.
#[test]
fn a_dry_run_replay_reports_the_updates_the_destination_asks_for() {
    let fixture = Fixture::recorded_by(&oc_rsync(), &[]);
    let old = fixture.replay(&oc_rsync(), "old", Dest::Old, &["-n", "-i"]);
    for row in [
        ">f.stp..... f",
        ">f+++++++++ newdir/n",
        "cL+++++++++ l -> f",
    ] {
        assert!(
            old.stdout.iter().any(|r| r == row),
            "{row}: {:?}",
            old.stdout
        );
    }
    assert!(
        !old.stdout.iter().any(|r| r.contains("batched update")),
        "{:?}",
        old.stdout
    );

    let current = fixture.replay(&oc_rsync(), "current", Dest::UpToDate, &["-n", "-i"]);
    for name in ["f", "newdir/n"] {
        let row = format!("(Skipping batched update for \"{name}\")");
        assert!(current.stdout.contains(&row), "{row}: {:?}", current.stdout);
    }
    assert!(
        !current.stdout.iter().any(|r| r.starts_with(">f")),
        "{:?}",
        current.stdout
    );
}

/// An absent file that a reference directory already holds is not asked for,
/// so the update recorded for it is skipped and nothing is missing.
#[test]
fn a_dry_run_replay_takes_a_reference_directory_into_account() {
    let fixture = Fixture::recorded_by(&oc_rsync(), &[]);
    let src = fixture.root.path().join("src");
    for option in ["--compare-dest", "--copy-dest", "--link-dest"] {
        let flag = format!("{option}={}", src.display());
        let name = format!("alt{option}");
        fs::create_dir(fixture.root.path().join(&name)).expect("empty dest");
        let out = Command::new(oc_rsync())
            .current_dir(fixture.root.path())
            .args(["-rlptH", "-n", "-i", &flag])
            .arg(format!("--read-batch={}", fixture.batch.display()))
            .arg(format!("{name}/"))
            .output()
            .expect("spawn replayer");
        let stdout = rows(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{option}: {stdout:?} {stderr}");
        assert!(
            stdout
                .iter()
                .any(|r| r == "(Skipping batched update for \"f\")"),
            "{option}: {stdout:?}"
        );
        assert!(
            tree(&fixture.root.path().join(&name)).len() == 1,
            "{option}"
        );
    }
}

/// The rows that hold xattr values make a real replay set attributes too, so
/// the cells that compare exit codes with nothing written have something to miss.
#[test]
fn a_real_replay_sets_the_attributes_a_dry_run_leaves_alone() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let populate = |name: &str, mode, value: &[u8]| {
        let path = root.path().join(name).join("f");
        write(&path, b"same\n", SRC_MTIME);
        // Above 32 bytes a value travels behind the row, not in the file list.
        xattr::set(&path, "user.large", &value.repeat(100)).expect("set xattr");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod");
        stamp(path.parent().expect("parent"), SRC_MTIME);
        path
    };
    let run = |args: &[&str]| {
        let out = Command::new(oc_rsync())
            .current_dir(root.path())
            .args(args)
            .output()
            .expect("spawn");
        assert!(out.status.success(), "{args:?}: {out:?}");
    };
    populate("src", 0o600, b"new");
    let dest = populate("dst", 0o644, b"old");
    write(&root.path().join("rsh"), b"shift\nexec \"$@\"\n", SRC_MTIME);
    let rsync_path = format!("--rsync-path={}", oc_rsync().display());
    let remote = format!("h:{}/dst/", root.path().display());
    run(&[
        "-rlptX",
        "-e",
        "sh rsh",
        &rsync_path,
        "--only-write-batch=batch",
        "src/",
        &remote,
    ]);
    run(&["-rlpt", "--read-batch=batch", "dst/"]);
    assert_eq!(
        xattr::get(&dest, "user.large").expect("get xattr"),
        Some(b"new".repeat(100))
    );
    assert_eq!(fs::metadata(&dest).expect("stat").mode() & 0o777, 0o600);
}

/// Exit code, rows and untouched destination equal rsync 3.5.2's for batches
/// 3.5.2 recorded.
#[test]
fn a_replay_that_transfers_nothing_matches_upstream() {
    let Some(upstream) = upstream_rsync() else {
        return;
    };
    let mut differences = Vec::new();
    for (index, (record, replay)) in WRITE_PATHS.iter().enumerate() {
        // rsync 3.5.2 aborts such a replay with `inflate returned -3`: its
        // discard leaves matched data out of the inflate history.
        if record.contains(&"-z") {
            continue;
        }
        let fixture = Fixture::recorded_by(&upstream, record);
        for kind in [Dest::Old, Dest::UpToDate] {
            for mode in [
                &["-n", "-i"][..],
                &["-n", "--out-format=%i %n%L"],
                &["-n", "--stats"],
                &["--list-only"],
                &["--list-only", "--stats"],
            ] {
                let flags = [mode, *replay].concat();
                let name = format!("{index}{kind:?}{}", mode.concat().replace(['%', ' '], ""));
                let mut theirs = fixture.replay(&upstream, &format!("up{name}"), kind, &flags);
                let mut ours = fixture.replay(&oc_rsync(), &format!("oc{name}"), kind, &flags);
                // With a format of the user's own, oc-rsync prints the rows of
                // every replay ahead of the skip notices. Each keeps its order,
                // so only how the two mix is left out.
                if mode.iter().any(|flag| flag.starts_with("--out-format")) {
                    for run in [&mut theirs, &mut ours] {
                        run.stdout
                            .sort_by_key(|line| line.starts_with("(Skipping batched update"));
                    }
                }
                let what = format!("record {record:?}, replay {flags:?}, {kind:?}");
                assert_eq!(theirs.before, theirs.after, "{what}: rsync 3.5.2 wrote");
                assert_eq!(ours.before, ours.after, "{what}: oc-rsync wrote");
                // Every cell here succeeds, so there is no text to leave out.
                if (ours.code, &ours.stdout, &ours.stderr)
                    != (theirs.code, &theirs.stdout, &theirs.stderr)
                {
                    differences.push(format!(
                        "{what}\n  3.5.2 {:?} {:#?} {}\n  oc    {:?} {:#?} {}",
                        theirs.code,
                        theirs.stdout,
                        theirs.stderr,
                        ours.code,
                        ours.stdout,
                        ours.stderr
                    ));
                }
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
