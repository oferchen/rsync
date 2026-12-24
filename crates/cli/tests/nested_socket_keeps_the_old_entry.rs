//! A socket in a subdirectory, and an old entry of its name in the
//! destination, with the real program on a local copy, a push and a pull.
//!
//! `mknodat(2)` makes no socket on Apple systems, so a nested one is skipped
//! there with a notice and exit 0. A file that stood at the name was removed
//! first and was then lost. rsync 3.5.2 tries the node under a temporary name
//! before it replaces a file (generator.c:2512-2571), so the file stays.
//! On Linux the socket takes its place.
//!
//! A directory is removed before the node is tried, and one that is not empty
//! is refused with exit 23 on every system (delete.c:272-285).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;

use tempfile::TempDir;
use test_support::oc_rsync_bin;

const NOTICE: &str = "skipping socket (creation unsupported here): \"";
const ROUTES: [&str; 3] = ["local", "push", "pull"];

struct Fixture {
    _temp: TempDir,
    base: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let base = temp.path().canonicalize().expect("canonical tempdir");
        fs::create_dir_all(base.join("src/sub")).expect("source");
        fs::create_dir_all(base.join("dst/sub")).expect("destination");
        drop(UnixListener::bind(base.join("src/sub/e")).expect("bind socket"));
        let shell = base.join("rsh");
        fs::write(&shell, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shell");
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).expect("chmod shell");
        Self { _temp: temp, base }
    }

    fn old(&self) -> PathBuf {
        self.base.join("dst/sub/e")
    }

    fn run(&self, route: &str) -> (Option<i32>, String) {
        let program = oc_rsync_bin();
        let operand = |name: &str, remote: &str| {
            let host = if route == remote { "h:" } else { "" };
            format!("{host}{}/{name}/", self.base.display())
        };
        let mut command = Command::new(&program);
        command.arg("-rD");
        if route != "local" {
            command
                .arg("-e")
                .arg(self.base.join("rsh"))
                .arg(format!("--rsync-path={}", program.display()));
        }
        let out = command
            .arg(operand("src", "pull"))
            .arg(operand("dst", "push"))
            .output()
            .expect("run oc-rsync");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.code(), text)
    }
}

#[test]
fn a_nested_socket_never_removes_a_file_without_taking_its_place() {
    for route in ROUTES {
        let fixture = Fixture::new();
        fs::write(fixture.old(), "old").expect("old file");
        let (status, text) = fixture.run(route);
        assert_eq!(status, Some(0), "{route}: {text}");
        let stat = fs::symlink_metadata(fixture.old());
        let stat = stat.unwrap_or_else(|error| panic!("{route}: {error}: {text}"));
        if cfg!(target_vendor = "apple") {
            assert!(stat.is_file(), "{route}: {text}");
            assert_eq!(fs::read(fixture.old()).expect("old file"), b"old");
            assert_eq!(text.matches(NOTICE).count(), 1, "{route}: {text}");
        } else {
            assert!(stat.file_type().is_socket(), "{route}: {text}");
            assert!(!text.contains(NOTICE), "{route}: {text}");
        }
    }
}

#[test]
fn a_full_directory_at_the_name_of_a_nested_socket_is_refused() {
    for route in ROUTES {
        let fixture = Fixture::new();
        fs::create_dir(fixture.old()).expect("old directory");
        fs::write(fixture.old().join("k"), "old").expect("old content");
        let (status, text) = fixture.run(route);
        assert_eq!(status, Some(23), "{route}: {text}");
        assert_eq!(fs::read(fixture.old().join("k")).expect(&text), b"old");
        let refused = "could not make way for new special file: sub/e";
        assert!(text.contains(refused), "{route}: {text}");
        assert!(!text.contains(NOTICE), "{route}: {text}");
    }
}
