//! `-X` on Windows keeps the alternate data streams of a file, on every route.
//!
//! A stream is an extended attribute there. rsync sends a value of up to 32
//! bytes with the file list and a longer one on request, so both kinds are
//! copied. A browser marks a downloaded file with such a stream.
//!
//! upstream: rsync 3.5.3 xattrs.c `MAX_FULL_DATUM`, send_xattr_request();
//! generator.c unchanged_attrs()
#![cfg(windows)]

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use filetime::FileTime;
use tempfile::TempDir;
use test_support::file_times::set_file_mtime;
use test_support::transcript::{TRANSCRIPT_C2S_ENV, TRANSCRIPT_S2C_ENV};
use test_support::{Deadlined, oc_rsync_bin, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);
const TIME: i64 = 1_200_000_000;

/// The files of the source, with the names of the streams to compare.
const FILES: &[(&str, &[&str])] = &[
    ("plain", &["mark"]),
    ("short", &["mark"]),
    ("long", &["mark"]),
    ("big", &["mark"]),
    ("several", &["one", "two"]),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Local,
    Push,
    Pull,
}

struct Tree {
    temp: TempDir,
}

struct Outcome {
    code: Option<i32>,
    stdout: String,
    /// Everything that was printed, for the message of a failed check.
    text: String,
}

fn slashed(text: &str) -> String {
    text.replace('\\', "/")
}

/// The path that opens the stream `name` of `path`.
fn stream(path: &Path, name: &str) -> PathBuf {
    let mut text = path.as_os_str().to_owned();
    text.push(":");
    text.push(name);
    PathBuf::from(text)
}

/// The value, or `None` when the file has no such stream.
fn read_stream(path: &Path, name: &str) -> Option<Vec<u8>> {
    match fs::read(stream(path, name)) {
        Ok(value) => Some(value),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => panic!("{}:{name}: {error}", path.display()),
    }
}

impl Tree {
    /// `src` with one file per length of a stream, and one without a stream.
    fn new() -> Self {
        let tree = Self {
            temp: TempDir::new().expect("tempdir"),
        };
        fs::create_dir(tree.path("src")).expect("create src");
        tree.write("src/plain", &[]);
        tree.write("src/short", &[("mark", value(10, b'a'))]);
        tree.write("src/long", &[("mark", value(100, b'a'))]);
        tree.write("src/big", &[("mark", value(70_000, b'a'))]);
        tree.write(
            "src/several",
            &[("one", value(10, b'1')), ("two", value(100, b'2'))],
        );
        tree
    }

    fn path(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    /// Writes a file and its streams. The time is the same every time, because
    /// writing a stream changes the time of the file.
    fn write(&self, name: &str, streams: &[(&str, Vec<u8>)]) {
        let path = self.path(name);
        fs::write(&path, "contents").expect("write file");
        for (stream_name, value) in streams {
            self.set_stream(name, stream_name, value);
        }
        self.reset_time(name);
    }

    fn set_stream(&self, name: &str, stream_name: &str, value: &[u8]) {
        fs::write(stream(&self.path(name), stream_name), value).expect("write stream");
        self.reset_time(name);
    }

    fn reset_time(&self, name: &str) {
        set_file_mtime(self.path(name), FileTime::from_unix_time(TIME, 0)).expect("set time");
    }

    /// Runs `oc-rsync -aX OPTIONS src/ DEST/`.
    fn copy(&self, route: Route, options: &[&str], dest: &str) -> Outcome {
        let mut command = Command::new(oc_rsync_bin());
        command
            .current_dir(self.temp.path())
            .arg("-aX")
            .args(options);
        if route != Route::Local {
            let server = oc_rsync_bin();
            command
                .arg("-e")
                .arg(slashed(env!("CARGO_BIN_EXE_capture-rsh")))
                .arg(format!(
                    "--rsync-path={}",
                    slashed(server.to_str().expect("UTF-8 binary path"))
                ))
                .env(TRANSCRIPT_C2S_ENV, self.path("c2s"))
                .env(TRANSCRIPT_S2C_ENV, self.path("s2c"));
        }
        let dest = format!("{dest}/");
        match route {
            Route::Local => command.args(["src/", &dest]),
            Route::Push => command.args(["src/", &format!("host:{dest}")]),
            Route::Pull => command.args(["host:src/", &dest]),
        };
        let Deadlined::Finished {
            status,
            stdout,
            stderr,
        } = run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
        else {
            panic!("{route:?}: the transfer stalled: {command:?}");
        };
        let stdout = String::from_utf8_lossy(&stdout).into_owned();
        let text = format!(
            "{route:?} {options:?}: exit {:?}\n--- stdout\n{stdout}\n--- stderr\n{}",
            status.code(),
            String::from_utf8_lossy(&stderr)
        );
        Outcome {
            code: status.code(),
            stdout,
            text,
        }
    }

    /// Lists every stream that differs between `src` and `dest`, by length.
    fn differences(&self, dest: &str) -> Vec<String> {
        let mut found = Vec::new();
        for (file, streams) in FILES {
            let copy = self.path(dest).join(file);
            if !fs::read(&copy).is_ok_and(|contents| contents == b"contents") {
                found.push(format!("{file}: missing or wrong contents"));
                continue;
            }
            for name in *streams {
                let wanted = read_stream(&self.path("src").join(file), name);
                let copied = read_stream(&copy, name);
                if wanted != copied {
                    let length = |value: Option<Vec<u8>>| value.map(|value| value.len());
                    found.push(format!(
                        "{file}:{name}: {:?} bytes in the source, {:?} in the copy",
                        length(wanted),
                        length(copied)
                    ));
                }
            }
        }
        found
    }
}

fn value(length: usize, byte: u8) -> Vec<u8> {
    vec![byte; length]
}

fn assert_copied(tree: &Tree, dest: &str, outcome: &Outcome) {
    let differences = tree.differences(dest);
    assert!(
        outcome.code == Some(0) && differences.is_empty(),
        "{differences:#?}\n{}",
        outcome.text
    );
}

fn copies_the_streams_of_new_files(route: Route) {
    let tree = Tree::new();
    let outcome = tree.copy(route, &[], "dest");
    assert_copied(&tree, "dest", &outcome);
}

/// Only streams change, so size and time say that the files are the same.
/// `-i` shows `x` for each of them (generator.c itemize()).
fn copies_changed_streams_alone(route: Route) {
    let tree = Tree::new();
    let first = tree.copy(route, &[], "dest");
    assert_copied(&tree, "dest", &first);

    tree.set_stream("src/short", "mark", &value(10, b'b'));
    tree.set_stream("src/long", "mark", &value(100, b'b'));
    fs::remove_file(stream(&tree.path("src/several"), "one")).expect("remove stream");
    tree.reset_time("src/several");
    let second = tree.copy(route, &["-i"], "dest");
    assert_copied(&tree, "dest", &second);
    for file in ["short", "long", "several"] {
        let row = format!(".f........x {file}");
        assert!(
            second.stdout.lines().any(|line| line == row),
            "no row `{row}`\n{}",
            second.text
        );
    }
    for file in ["plain", "big"] {
        assert!(
            !second.stdout.lines().any(|line| line.ends_with(file)),
            "a row for {file}, which has not changed\n{}",
            second.text
        );
    }
}

/// A backup must not take the old file when a stream has changed, and the older
/// backup must keep its own value.
fn link_dest_sees_changed_streams(route: Route) {
    let tree = Tree::new();
    let first = tree.copy(route, &[], "old");
    assert_copied(&tree, "old", &first);

    tree.set_stream("src/short", "mark", &value(10, b'b'));
    tree.set_stream("src/long", "mark", &value(100, b'b'));
    let second = tree.copy(route, &["--link-dest=../old"], "new");
    assert_copied(&tree, "new", &second);
    for (file, length) in [("short", 10), ("long", 100)] {
        assert_eq!(
            read_stream(&tree.path("old").join(file), "mark"),
            Some(value(length, b'a')),
            "the older backup of {file} changed\n{}",
            second.text
        );
    }
    let identity = |name: &str| {
        let id = fast_io::same_fs::file_identity(&tree.path(name)).expect("file identity");
        (id.volume_id, id.file_index)
    };
    for file in ["plain", "big", "several"] {
        assert_eq!(
            identity(&format!("old/{file}")),
            identity(&format!("new/{file}")),
            "{file} has not changed and must be a hard link\n{}",
            second.text
        );
    }
}

#[test]
fn a_local_copy_keeps_the_streams_of_new_files() {
    copies_the_streams_of_new_files(Route::Local);
}

#[test]
fn a_push_keeps_the_streams_of_new_files() {
    copies_the_streams_of_new_files(Route::Push);
}

#[test]
fn a_pull_keeps_the_streams_of_new_files() {
    copies_the_streams_of_new_files(Route::Pull);
}

#[test]
fn a_local_copy_updates_streams_alone() {
    copies_changed_streams_alone(Route::Local);
}

#[test]
fn a_push_updates_streams_alone() {
    copies_changed_streams_alone(Route::Push);
}

#[test]
fn a_pull_updates_streams_alone() {
    copies_changed_streams_alone(Route::Pull);
}

#[test]
fn a_local_link_dest_sees_changed_streams() {
    link_dest_sees_changed_streams(Route::Local);
}

#[test]
fn a_push_with_link_dest_sees_changed_streams() {
    link_dest_sees_changed_streams(Route::Push);
}

#[test]
fn a_pull_with_link_dest_sees_changed_streams() {
    link_dest_sees_changed_streams(Route::Pull);
}
