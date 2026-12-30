//! A push or pull goes on to the next directory while files of earlier ones are
//! still on their way.
//!
//! Each step that depends on an earlier file must then wait for it: the second
//! request of a file that failed its check, the hard links to a file, and the
//! `--delete` scan of a directory that temp files are in. The sender is rsync
//! 3.5.2, whose lookahead holds back later directories until earlier ones are
//! finished (sender.c send_files(), io.c perform_io()).
//!
//! upstream: generator.c `check_for_finished_files()`, and `generate_files()`
//! for the wait for the next file list.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use filetime::FileTime;
use test_support::oc_daemon::OcDaemon;
use test_support::{Deadlined, UpstreamVersion, require_upstream_rsync, run_deadlined};

/// Ends a run that hangs; a good run takes a second or two.
const BUDGET: Duration = Duration::from_secs(120);
const MTIME: i64 = 1_577_934_245;
const DATA: &str = "the whole content of one file\n";

/// Content, modification time and the first name of the same inode, by name; for
/// a directory its mode.
type Tree = BTreeMap<String, (Vec<u8>, i64, String)>;

fn write_file(path: &Path, data: &[u8], seconds: i64) {
    fs::create_dir_all(path.parent().expect("a parent")).expect("create dir");
    fs::write(path, data).expect("write file");
    let time = FileTime::from_unix_time(seconds, 0);
    test_support::file_times::set_file_times(path, time, time).expect("set mtime");
}

fn tree(root: &Path) -> Tree {
    let mut found = Tree::new();
    let mut first_names = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                let name = path.strip_prefix(root).unwrap().display().to_string();
                let mode = fs::metadata(&path).expect("stat").mode();
                found.insert(name + "/", (mode.to_le_bytes().to_vec(), 0, String::new()));
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    for path in files {
        let name = path.strip_prefix(root).unwrap().display().to_string();
        let meta = fs::metadata(&path).expect("stat");
        let first = first_names
            .entry(meta.ino())
            .or_insert(name.clone())
            .clone();
        // A FIFO, and the one file no program here may open, are compared by
        // their size.
        let data = meta
            .is_file()
            .then_some(&path)
            .and_then(|path| fs::read(path).ok())
            .unwrap_or_else(|| meta.len().to_le_bytes().to_vec());
        found.insert(name, (data, meta.mtime(), first));
    }
    found
}

/// One transfer from `src` to a destination that `prepare` fills.
struct Cell {
    options: &'static [&'static str],
    prepare: fn(src: &Path, dst: &Path),
    exit_code: i32,
}

#[derive(Clone, Copy, Debug)]
enum Way {
    Push,
    Pull,
    PushToDaemon,
}

struct Lab {
    _temp: tempfile::TempDir,
    root: PathBuf,
    upstream: PathBuf,
}

/// Makes every directory writable again, so that the lab can be removed.
impl Drop for Lab {
    fn drop(&mut self) {
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    dirs.push(entry.path());
                }
            }
        }
    }
}

impl Lab {
    fn new() -> Option<Self> {
        let upstream = require_upstream_rsync(UpstreamVersion::V3_5_2)?;
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().canonicalize().expect("canonical tempdir");
        let rsh = root.join("rsh");
        fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        Some(Self {
            root,
            upstream: upstream.binary().to_path_buf(),
            _temp: temp,
        })
    }

    /// Runs `cell` with rsync 3.5.2 as the sender and `receiver` on the other
    /// side, and returns the source and destination trees.
    fn run(&self, cell: &Cell, way: Way, receiver: &Path, tag: &str) -> (Tree, Tree) {
        let src = self.root.join(format!("src-{tag}"));
        let dst = self.root.join(format!("dst-{tag}"));
        fs::create_dir_all(&src).expect("create source");
        fs::create_dir_all(&dst).expect("create destination");
        (cell.prepare)(&src, &dst);

        let (src_arg, dst_arg) = (format!("{}/", src.display()), format!("{}/", dst.display()));
        let mut daemon = None;
        let mut command = match way {
            Way::Pull => Command::new(receiver),
            Way::Push | Way::PushToDaemon => Command::new(&self.upstream),
        };
        command.current_dir(&self.root).args(cell.options);
        match way {
            Way::PushToDaemon => {
                let config = self.root.join(format!("{tag}.conf"));
                fs::write(
                    &config,
                    format!(
                        "use chroot = no\n[m]\npath = {}\nread only = no\n",
                        dst.display()
                    ),
                )
                .expect("write config");
                let started = OcDaemon::builder(&config)
                    .env("OC_RSYNC_DAEMON_SECCOMP", "0")
                    .spawn()
                    .expect("start daemon");
                command.arg(src_arg);
                command.arg(format!("rsync://127.0.0.1:{}/m/", started.port()));
                daemon = Some(started);
            }
            Way::Push | Way::Pull => {
                command.arg("-e").arg(self.root.join("rsh"));
                let (server, from, to) = match way {
                    Way::Pull => (&*self.upstream, format!("localhost:{src_arg}"), dst_arg),
                    _ => (receiver, src_arg, format!("localhost:{dst_arg}")),
                };
                command
                    .arg(format!("--rsync-path={}", server.display()))
                    .args([from, to]);
            }
        }
        match run_deadlined(&mut command, BUDGET).expect("spawn rsync") {
            Deadlined::Finished { status, stderr, .. } => assert_eq!(
                status.code(),
                Some(cell.exit_code),
                "{tag}: {}",
                String::from_utf8_lossy(&stderr)
            ),
            Deadlined::Expired { stderr, .. } => {
                panic!("{tag} did not finish: {}", String::from_utf8_lossy(&stderr))
            }
        }
        drop(daemon);
        (tree(&src), tree(&dst))
    }
}

fn oc() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

/// Runs `cell` with both receivers and compares the trees they leave.
fn compare_with_upstream(cell: &Cell) {
    let Some(lab) = Lab::new() else {
        return;
    };
    for way in [Way::Push, Way::Pull] {
        let (_, reference) = lab.run(cell, way, &lab.upstream, &format!("up-{way:?}"));
        let (_, ours) = lab.run(cell, way, &oc(), &format!("oc-{way:?}"));
        assert_eq!(ours, reference, "{way:?}");
    }
    let (_, reference) = lab.run(cell, Way::Push, &lab.upstream, "up-again");
    let (_, ours) = lab.run(cell, Way::PushToDaemon, &oc(), "oc-daemon");
    assert_eq!(ours, reference, "push to a daemon");
}

/// `count` files in directories of 100, the same on both sides.
fn unchanged_files(src: &Path, dst: &Path, count: usize) {
    for n in 0..count {
        let name = format!("later{:03}/f{n}", n / 100);
        write_file(&src.join(&name), b"", MTIME);
        write_file(&dst.join(&name), b"", MTIME);
    }
}

/// Makes the first copy of `name` fail its check: `--append-verify` keeps the
/// wrong start of the old file and appends to it.
fn fails_its_check(src: &Path, dst: &Path, name: &str) {
    let data: Vec<u8> = (0..40_000u32).flat_map(u32::to_le_bytes).collect();
    write_file(&src.join(name), &data, MTIME);
    write_file(&dst.join(name), &vec![b'x'; 50_000], MTIME - 1000);
}

/// WHY: 3.5.2 lists about 1,000 entries ahead and then waits for the first
/// directory to be finished. A receiver that waits for the next list before it
/// asks for the damaged file again never gets either.
#[test]
fn a_damaged_file_does_not_stop_the_lists_behind_it() {
    compare_with_upstream(&Cell {
        options: &["-rt", "--append-verify"],
        prepare: |src, dst| {
            fails_its_check(src, dst, "a/f");
            unchanged_files(src, dst, 1_200);
        },
        exit_code: 0,
    });
    compare_with_upstream(&Cell {
        options: &["-rt", "--append-verify"],
        prepare: |src, dst| {
            fails_its_check(src, dst, "a/f");
            unchanged_files(src, dst, 2_000);
        },
        exit_code: 0,
    });
}

/// WHY: directories are released in order, so each of several damaged files must
/// be asked for again, not only the one that holds back the oldest directory.
#[test]
fn damaged_files_in_several_directories_are_all_repaired() {
    compare_with_upstream(&Cell {
        options: &["-rt", "--append-verify"],
        prepare: |src, dst| {
            for dir in ["a", "b", "later003", "later011", "z"] {
                fails_its_check(src, dst, &format!("{dir}/damaged"));
            }
            unchanged_files(src, dst, 2_000);
        },
        exit_code: 0,
    });
}

/// WHY: a file the sender cannot open has no reply but a message. When it is the
/// last answer of the oldest directory, that message finishes the directory.
#[test]
fn a_declined_file_finishes_its_directory() {
    compare_with_upstream(&Cell {
        options: &["-rt"],
        prepare: |src, dst| {
            write_file(&src.join("a/f"), DATA.as_bytes(), MTIME);
            write_file(&src.join("a/locked"), DATA.as_bytes(), MTIME);
            fs::set_permissions(src.join("a/locked"), fs::Permissions::from_mode(0o000))
                .expect("lock the file");
            unchanged_files(src, dst, 2_000);
        },
        exit_code: 23,
    });
}

/// WHY: rsync 3.5.2 frees the list of a directory when the receiver releases it,
/// and exits 2 when a file of that list is reported as received afterwards
/// (sender.c successful_send()). Several changed files in each directory make some arrive
/// while the release of an earlier directory waits to be written.
#[test]
fn every_source_is_removed_before_its_directory_is_released() {
    let Some(lab) = Lab::new() else {
        return;
    };
    for options in [
        &["-rt", "--remove-source-files", "--protocol=30"][..],
        &["-rt", "--remove-source-files", "--protocol=31"],
        &["-rt", "--remove-source-files", "--protocol=32"],
        &["-rt", "--remove-source-files", "--protocol=33"],
    ] {
        let cell = Cell {
            options,
            prepare: |src, dst| {
                for n in 0..2_400 {
                    let name = format!("d{:03}/f{n}", n / 8);
                    let size = 700 * (1 + n % 3);
                    write_file(&src.join(&name), &vec![n as u8; size], MTIME);
                    write_file(&dst.join(&name), &vec![!n as u8; size], MTIME - 1000);
                }
            },
            exit_code: 0,
        };
        for way in [Way::Push, Way::Pull, Way::PushToDaemon] {
            let protocol = options[2].trim_start_matches("--protocol=");
            let (source, ours) = lab.run(&cell, way, &oc(), &format!("oc-{protocol}-{way:?}"));
            let left: Vec<&String> = source.keys().filter(|name| !name.ends_with('/')).collect();
            assert!(left.is_empty(), "{options:?} {way:?}: {left:?}");
            for n in 0..2_400 {
                let (data, ..) = &ours[&format!("d{:03}/f{n}", n / 8)];
                assert!(data.iter().all(|&byte| byte == n as u8), "{way:?}: f{n}");
            }
        }
    }
}

/// WHY: a hard link can be made only to a file that is in place. Its first name
/// may still be on its way when a later directory holds the second.
#[test]
fn hard_links_across_directories_are_made() {
    compare_with_upstream(&Cell {
        options: &["-rtH"],
        prepare: |src, dst| {
            for n in 0..150 {
                let first = src.join(format!("d{n:03}/first"));
                write_file(&first, format!("{DATA}{n}").as_bytes(), MTIME);
                let next = src.join(format!("d{:03}", n + 1));
                fs::create_dir_all(&next).expect("create dir");
                fs::hard_link(&first, next.join("second")).expect("link");
            }
            unchanged_files(src, dst, 1_200);
        },
        exit_code: 0,
    });
}

/// WHY: the temp files of this run lie in a directory that `--delete` scans, and
/// no source file has their names. rsync 3.5.2 can delete them there and then
/// fails, so the destination is compared with the source.
#[test]
fn delete_leaves_the_temp_files_of_the_run_alone() {
    let Some(lab) = Lab::new() else {
        return;
    };
    for options in [
        &["-rt", "--delete", "--temp-dir=work"][..],
        &["-rt", "--delete-delay", "--temp-dir=work"],
    ] {
        let cell = Cell {
            options,
            prepare: |src, dst| {
                for n in 0..300 {
                    let name = format!("d{n:03}/f");
                    write_file(&src.join(&name), DATA.repeat(2_000).as_bytes(), MTIME);
                }
                write_file(&src.join("work/kept"), DATA.as_bytes(), MTIME);
                write_file(&dst.join("work/extra"), DATA.as_bytes(), MTIME);
            },
            exit_code: 0,
        };
        for way in [Way::Push, Way::Pull] {
            let mode = options[1].trim_start_matches('-');
            let (source, ours) = lab.run(&cell, way, &oc(), &format!("oc-{mode}-{way:?}"));
            assert_eq!(ours, source, "{options:?} {way:?}");
        }
    }
}

/// WHY: a file can be put in place only while its directory is writable, and
/// that may now happen long after the directory was listed. Its mode must be set
/// after the last file, and be right in the end.
#[test]
fn read_only_directories_get_their_files_and_their_mode() {
    let prepare = |src: &Path, _: &Path| {
        for n in 0..500 {
            let dir = src.join(format!("d{n:03}"));
            for name in ["f", "g"] {
                write_file(&dir.join(name), DATA.repeat(200).as_bytes(), MTIME);
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("chmod");
        }
    };
    for options in [&["-rtp"][..], &["-rtp", "--delay-updates"]] {
        compare_with_upstream(&Cell {
            options,
            prepare,
            exit_code: 0,
        });
    }
}

/// WHY: with `-K` two source directories can go to one destination directory. The
/// `--delete` scan of the second must not meet a temp file of the first. rsync
/// 3.5.2 can delete it there, so only the outcome of a scan after the last file
/// is right: what the second directory holds.
#[test]
fn delete_with_two_names_for_one_directory_leaves_temp_files_alone() {
    let Some(lab) = Lab::new() else {
        return;
    };
    let cell = Cell {
        options: &["-rtK", "--delete"],
        prepare: |src, dst| {
            for n in 0..20 {
                let name = format!("a/big{n}");
                write_file(&src.join(name), &vec![n as u8; 1 << 20], MTIME);
            }
            write_file(&src.join("b/f"), DATA.as_bytes(), MTIME);
            fs::create_dir(dst.join("a")).expect("create dir");
            std::os::unix::fs::symlink("a", dst.join("b")).expect("symlink");
        },
        exit_code: 0,
    };
    for way in [Way::Push, Way::Pull] {
        let (_, ours) = lab.run(&cell, way, &oc(), &format!("oc-{way:?}"));
        let left: Vec<&str> = ours
            .keys()
            .map(String::as_str)
            .filter(|name| name.starts_with("a/") && *name != "a/")
            .collect();
        assert_eq!(left, ["a/f"], "{way:?}");
    }
}

/// WHY: a filter file that ends the run is met while files of earlier
/// directories are on their way. If the receiver stopped at once, the close of a
/// daemon would reset the connection, and the client would exit 10 without the
/// reason. Those files are finished first. rsync 3.5.2 waits at the FIFO, so
/// only oc-rsync receives here.
#[test]
fn files_on_their_way_are_finished_before_a_filter_file_ends_the_run() {
    let Some(lab) = Lab::new() else {
        return;
    };
    let cell = Cell {
        options: &["-rt", "--delete", "--filter=: .rules"],
        prepare: |src, dst| {
            for n in 0..40 {
                let name = format!("a/f{n}");
                write_file(&src.join(name), DATA.repeat(2_000).as_bytes(), MTIME);
            }
            write_file(&src.join("z/f"), DATA.as_bytes(), MTIME);
            fs::create_dir(dst.join("z")).expect("create dir");
            let made = Command::new("mkfifo").arg(dst.join("z/.rules")).status();
            assert!(made.expect("spawn mkfifo").success());
        },
        exit_code: 11,
    };
    for way in [Way::Push, Way::Pull, Way::PushToDaemon] {
        let (source, ours) = lab.run(&cell, way, &oc(), &format!("oc-{way:?}"));
        for n in 0..40 {
            let name = format!("a/f{n}");
            let copied = ours.get(&name).map(|(data, ..)| data);
            assert_eq!(copied, Some(&source[&name].0), "{way:?}: {name}");
        }
    }
}
