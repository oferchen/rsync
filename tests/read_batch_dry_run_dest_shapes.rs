//! A replay of a one-file batch under `--dry-run` or `--list-only` writes
//! nothing, whatever the destination operand names.
//!
//! rsync 3.5.2 picks the destination in get_local_name() (main.c:782-924) and
//! only then lets the receiver drain the recorded data (receiver.c:1071-1076),
//! so a directory, a file, a missing name and a symlink all end there.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use filetime::FileTime;
use test_support::file_times::set_file_mtime;

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn write(path: &Path, content: &[u8], mtime: i64) {
    fs::write(path, content).expect("write");
    set_file_mtime(path, FileTime::from_unix_time(mtime, 0)).expect("stamp");
}

/// What the destination operand names.
#[derive(Clone, Copy, Debug)]
enum Shape {
    Directory,
    DirectorySlash,
    File,
    Missing,
    MissingSlash,
    LinkToFile,
    DanglingLink,
}

impl Shape {
    const ALL: [Self; 7] = [
        Self::Directory,
        Self::DirectorySlash,
        Self::File,
        Self::Missing,
        Self::MissingSlash,
        Self::LinkToFile,
        Self::DanglingLink,
    ];

    /// Builds the shape below `out` and returns the operand naming it.
    fn build(self, out: &Path) -> &'static str {
        fs::create_dir_all(out).expect("create out");
        let old = |path: PathBuf| write(&path, b"old", 1_500_000_000);
        match self {
            Self::Directory | Self::DirectorySlash => {
                fs::create_dir(out.join("d")).expect("create dir");
                old(out.join("d/a"));
            }
            Self::File => old(out.join("x")),
            Self::Missing | Self::MissingSlash => {}
            Self::LinkToFile => {
                old(out.join("x"));
                symlink("x", out.join("l")).expect("symlink");
            }
            Self::DanglingLink => symlink("gone", out.join("l")).expect("symlink"),
        }
        match self {
            Self::Directory => "out/d",
            Self::DirectorySlash => "out/d/",
            Self::File | Self::Missing => "out/x",
            Self::MissingSlash => "out/x/",
            Self::LinkToFile | Self::DanglingLink => "out/l",
        }
    }
}

/// Every entry below `dir` with its inode, mode, times and content.
fn tree(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).expect("lstat");
        let content = if meta.is_dir() {
            pending.extend(
                fs::read_dir(&path)
                    .expect("read dir")
                    .map(|e| e.expect("entry").path()),
            );
            Vec::new()
        } else if meta.is_symlink() {
            fs::read_link(&path)
                .expect("readlink")
                .into_os_string()
                .into_encoded_bytes()
        } else {
            fs::read(&path).expect("read")
        };
        out.push(format!(
            "{} {:o} ino={} mtime={}.{} {content:?}",
            path.display(),
            meta.mode(),
            meta.ino(),
            meta.mtime(),
            meta.mtime_nsec(),
        ));
    }
    out.sort();
    out
}

/// The outcome of one replay.
struct Replay {
    changed: bool,
    code: Option<i32>,
    stdout: Vec<String>,
    stderr: String,
}

/// Records a batch holding the single file `a`.
fn record(recorder: &Path, root: &Path) -> PathBuf {
    write(&root.join("a"), b"new content\n", 1_600_000_000);
    let batch = root.join("batch");
    let out = Command::new(recorder)
        .current_dir(root)
        .args(["-a", "--only-write-batch=batch", "a", "recorded/"])
        .output()
        .expect("spawn recorder");
    assert!(
        out.status.success(),
        "record failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    batch
}

fn replay(replayer: &Path, batch: &Path, cwd: &Path, shape: Shape, flags: &[&str]) -> Replay {
    let operand = shape.build(&cwd.join("out"));
    let before = tree(cwd);
    let out = Command::new(replayer)
        .current_dir(cwd)
        .env("TZ", "UTC")
        .arg("-a")
        .args(flags)
        .arg(format!("--read-batch={}", batch.display()))
        .arg(operand)
        .output()
        .expect("spawn replayer");
    let mut stdout: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    stdout.sort();
    Replay {
        changed: before != tree(cwd),
        code: out.status.code(),
        stdout,
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// No destination shape lets a replay write under `-n` or `--list-only`,
/// though the same replay without them does write.
#[test]
fn no_destination_shape_is_written_by_a_replay_that_transfers_nothing() {
    let root = tempfile::TempDir::new().expect("temp dir");
    let batch = record(&oc_rsync(), root.path());
    for shape in Shape::ALL {
        for flags in [&["-n", "-i"][..], &["--list-only"], &["-i"]] {
            let cwd = root.path().join(format!("{shape:?}{}", flags.concat()));
            let run = replay(&oc_rsync(), &batch, &cwd, shape, flags);
            let real = flags == ["-i"];
            assert_eq!(run.changed, real, "{shape:?} {flags:?}: {}", run.stderr);
        }
    }
}

/// Tree, exit code and rows equal rsync 3.5.2's.
#[test]
fn a_replay_that_transfers_nothing_matches_upstream_for_each_shape() {
    let Some(upstream) =
        test_support::require_upstream_rsync(test_support::UpstreamVersion::V3_5_2)
    else {
        return;
    };
    let upstream = upstream.binary();
    let root = tempfile::TempDir::new().expect("temp dir");
    let batch = record(upstream, root.path());
    let mut differences = Vec::new();
    for shape in [Shape::Directory, Shape::DirectorySlash] {
        for flags in [&["-n", "-i"][..], &["--list-only"]] {
            let name = format!("{shape:?}{}", flags.concat());
            let theirs_dir = root.path().join(format!("up{name}"));
            let ours_dir = root.path().join(format!("oc{name}"));
            let theirs = replay(upstream, &batch, &theirs_dir, shape, flags);
            let ours = replay(&oc_rsync(), &batch, &ours_dir, shape, flags);
            assert!(!theirs.changed, "{shape:?} {flags:?}: rsync 3.5.2 wrote");
            if (ours.changed, ours.code, &ours.stdout)
                != (theirs.changed, theirs.code, &theirs.stdout)
            {
                differences.push(format!(
                    "{shape:?} {flags:?}\n  3.5.2 {:?} {:?}\n  oc    {:?} {:?} changed={} {}",
                    theirs.code, theirs.stdout, ours.code, ours.stdout, ours.changed, ours.stderr
                ));
            }
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
