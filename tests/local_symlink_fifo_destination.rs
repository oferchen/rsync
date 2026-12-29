//! A regular file copied locally onto a symlink, FIFO or socket replaces the
//! entry. It never writes through it.
//!
//! upstream: `generator.c:2595-2623` clears every destination entry that is not
//! a regular file (or a device under `--write-devices`) and then treats the
//! file as new. A write strategy that opens the final name instead overwrites
//! the file a symlink points at, outside the destination, and blocks on a FIFO.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{FileTypeExt, symlink};
use std::path::PathBuf;
use std::process::Command;

const PAYLOAD: &str = "payload from the source\n";
const VICTIM: &str = "victim\n";

/// The options that make the receiver write to the final name.
const IN_PLACE: [&str; 4] = [
    "--inplace",
    "--append",
    "--append-verify",
    "--write-devices",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Obstacle {
    Symlink,
    Dangling,
    DirectoryLink,
    Fifo,
    Socket,
}

const OBSTACLES: [Obstacle; 5] = [
    Obstacle::Symlink,
    Obstacle::Dangling,
    Obstacle::DirectoryLink,
    Obstacle::Fifo,
    Obstacle::Socket,
];

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// Builds `src/entry`, `outside/victim` and the obstacle at `dst/entry`.
    fn new(obstacle: Obstacle) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        for dir in ["src", "dst", "outside"] {
            fs::create_dir(root.join(dir)).expect("create directory");
        }
        fs::write(root.join("src/entry"), PAYLOAD).expect("write source");
        fs::write(root.join("outside/victim"), VICTIM).expect("write victim");
        let entry = root.join("dst/entry");
        match obstacle {
            Obstacle::Symlink => symlink("../outside/victim", &entry).expect("symlink"),
            Obstacle::Dangling => symlink("../outside/absent", &entry).expect("symlink"),
            Obstacle::DirectoryLink => symlink("../outside", &entry).expect("symlink"),
            Obstacle::Fifo => {
                let status = Command::new("mkfifo").arg(&entry).status().expect("mkfifo");
                assert!(status.success(), "mkfifo failed");
            }
            Obstacle::Socket => {
                drop(std::os::unix::net::UnixListener::bind(&entry).expect("bind socket"));
            }
        }
        Self { _temp: temp, root }
    }

    fn copy(&self, options: &[&str]) -> (Option<i32>, String, String) {
        let out = test_support::OcRsyncCliRunner::new()
            .args(["-a", "-i"])
            .args(options)
            .arg(format!("{}/src/", self.root.display()))
            .arg(format!("{}/dst/", self.root.display()))
            .run()
            .expect("the copy did not finish");
        (
            out.status,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Whether `name` below the root is still the planted obstacle.
    fn is_obstacle(&self, name: &str, obstacle: Obstacle) -> bool {
        fs::symlink_metadata(self.root.join(name)).is_ok_and(|meta| match obstacle {
            Obstacle::Fifo => meta.file_type().is_fifo(),
            Obstacle::Socket => meta.file_type().is_socket(),
            _ => meta.file_type().is_symlink(),
        })
    }

    fn assert_replaced(&self, label: &str) {
        let entry = self.root.join("dst/entry");
        let meta = fs::symlink_metadata(&entry).expect("lstat entry");
        assert!(meta.file_type().is_file(), "{label}: not a regular file");
        assert_eq!(
            fs::read_to_string(entry).expect("read entry"),
            PAYLOAD,
            "{label}"
        );
        self.assert_outside_untouched(label);
    }

    fn assert_outside_untouched(&self, label: &str) {
        assert_eq!(
            fs::read_to_string(self.root.join("outside/victim")).expect("read victim"),
            VICTIM,
            "{label}: the file outside the destination was changed"
        );
        assert_eq!(
            fs::read_dir(self.root.join("outside"))
                .expect("list")
                .count(),
            1,
            "{label}: something was created outside the destination"
        );
    }
}

/// An in-place copy replaces the entry, keeps what is behind it, and reports a
/// created file.
#[test]
fn an_in_place_copy_replaces_the_entry() {
    for obstacle in OBSTACLES {
        for option in IN_PLACE {
            let label = format!("{obstacle:?} {option}");
            let fixture = Fixture::new(obstacle);
            let (status, stdout, stderr) = fixture.copy(&[option]);
            assert_eq!(status, Some(0), "{label}: {stdout}{stderr}");
            assert!(stdout.contains(">f+++++++++ entry"), "{label}: {stdout}");
            fixture.assert_replaced(&label);
        }
    }
}

/// Without an in-place option the files were always right, but the row said
/// `>f.stp.....`: an update of an entry that is not a file.
#[test]
fn a_plain_copy_reports_a_created_file() {
    for obstacle in OBSTACLES {
        let label = format!("{obstacle:?}");
        let fixture = Fixture::new(obstacle);
        let (status, stdout, stderr) = fixture.copy(&["--stats"]);
        assert_eq!(status, Some(0), "{label}: {stdout}{stderr}");
        assert!(stdout.contains(">f+++++++++ entry"), "{label}: {stdout}");
        assert!(
            stdout.contains("Number of created files: 1 (reg: 1)"),
            "{label}: {stdout}"
        );
        fixture.assert_replaced(&label);
    }
}

/// `--backup` saves the entry itself, not what a symlink points at.
///
/// upstream: `delete.c:322-347` - `make_backup(fbuf, True)`.
#[test]
fn backup_keeps_the_entry() {
    for obstacle in OBSTACLES {
        let label = format!("{obstacle:?}");
        let fixture = Fixture::new(obstacle);
        let (status, stdout, stderr) = fixture.copy(&["--inplace", "--backup"]);
        assert_eq!(status, Some(0), "{label}: {stdout}{stderr}");
        assert!(fixture.is_obstacle("dst/entry~", obstacle), "{label}");
        fixture.assert_replaced(&label);
    }
}

/// The removal comes after every test that skips the file, and a dry run
/// removes nothing.
///
/// upstream: `generator.c:2198`, `:2562-2577`, `syscall.c:1260`.
#[test]
fn a_skipped_file_leaves_the_entry() {
    for obstacle in OBSTACLES {
        for option in ["--ignore-existing", "--max-size=1", "--min-size=1k", "-n"] {
            let label = format!("{obstacle:?} {option}");
            let fixture = Fixture::new(obstacle);
            let (status, stdout, stderr) = fixture.copy(&["--inplace", option]);
            assert_eq!(status, Some(0), "{label}: {stdout}{stderr}");
            assert!(fixture.is_obstacle("dst/entry", obstacle), "{label}");
            fixture.assert_outside_untouched(&label);
        }
    }
}

/// `--update` compares times only between entries of the same type, so a newer
/// symlink does not protect itself.
///
/// upstream: `generator.c:2579` - `stype == ftype`.
#[test]
fn update_does_not_keep_the_entry() {
    let fixture = Fixture::new(Obstacle::Symlink);
    test_support::file_times::set_file_mtime(
        fixture.root.join("src/entry"),
        filetime::FileTime::from_unix_time(1_577_836_800, 0),
    )
    .expect("backdate source");
    let (status, stdout, stderr) = fixture.copy(&["--inplace", "--update"]);
    assert_eq!(status, Some(0), "{stdout}{stderr}");
    fixture.assert_replaced("--update");
}

/// `--existing` skips names that are absent. A symlink, FIFO or socket at the
/// name is an existing entry, so it is replaced.
///
/// upstream: `generator.c:2165` - the skip needs `statret == -1`.
#[test]
fn existing_still_replaces_the_entry() {
    for obstacle in OBSTACLES {
        let label = format!("{obstacle:?}");
        let fixture = Fixture::new(obstacle);
        let (status, stdout, stderr) = fixture.copy(&["--inplace", "--existing"]);
        assert_eq!(status, Some(0), "{label}: {stdout}{stderr}");
        fixture.assert_replaced(&label);
    }
}

/// Under `-K` the parent may be a directory symlink that stays inside the
/// destination: the confined unlink must follow it, not refuse it.
#[test]
fn keep_dirlinks_replaces_the_entry_below_an_in_tree_link() {
    for option in ["--inplace", "--backup"] {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        for dir in ["src/sub", "dst/real", "outside"] {
            fs::create_dir_all(root.join(dir)).expect("create directory");
        }
        fs::write(root.join("src/sub/entry"), PAYLOAD).expect("write source");
        fs::write(root.join("outside/victim"), VICTIM).expect("write victim");
        symlink("real", root.join("dst/sub")).expect("link directory");
        symlink("../../outside/victim", root.join("dst/real/entry")).expect("plant symlink");

        let out = test_support::OcRsyncCliRunner::new()
            .args(["-a", "-K", option])
            .arg(format!("{}/src/", root.display()))
            .arg(format!("{}/dst/", root.display()))
            .run()
            .expect("the copy did not finish");

        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status, Some(0), "{option}: {stderr}");
        let entry = root.join("dst/real/entry");
        let meta = fs::symlink_metadata(&entry).expect("lstat entry");
        assert!(meta.file_type().is_file(), "{option}: not a regular file");
        assert_eq!(fs::read_to_string(entry).expect("read entry"), PAYLOAD);
        assert!(root.join("dst/sub").is_symlink(), "{option}: -K keeps it");
        assert_eq!(
            fs::read_to_string(root.join("outside/victim")).expect("read victim"),
            VICTIM,
            "{option}"
        );
    }
}
