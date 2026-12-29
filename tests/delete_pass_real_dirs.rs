//! The whole-list delete pass sweeps only what is a directory in the
//! destination: a symlink, a regular file or a FIFO at the name of a source
//! directory is passed over without a message.
//!
//! upstream: generator.c:425-427 `do_delete_pass()` - `link_stat()` follows a
//! symlink only under `--keep-dirlinks`, and a name that is not a directory is
//! skipped.
//!
//! Every expectation was measured with rsync 3.5.2 on the same fixture, except
//! where a test names a deliberate difference.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

/// What stands at `dst/sub`, where the source has a directory.
#[derive(Clone, Copy, Debug)]
enum Sub {
    /// A symlink to `dst/in`.
    LinkInside,
    /// A symlink to `outside`, beside the destination.
    LinkLeaving,
    File,
    Fifo,
}

#[derive(Clone, Copy, Debug)]
enum Route {
    Push,
    Pull,
    ReadBatch,
}

const NETWORK: [Route; 2] = [Route::Push, Route::Pull];

struct Fixture {
    _keep: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new(sub: Sub) -> Self {
        let (keep, root) = test_support::create_canonical_tempdir();
        for (name, body) in [
            ("src/sub/g", "new"),
            ("src/in/b", "newer"),
            ("src/zz/z", "new"),
            ("dst/in/keep", "mine"),
            ("dst/in/b", "old"),
            ("dst/zz/extra", "extra"),
            ("outside/file", "mine"),
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, body).expect("write");
        }
        let at = root.join("dst/sub");
        match sub {
            Sub::LinkInside => symlink("in", at).expect("symlink"),
            Sub::LinkLeaving => symlink("../outside", at).expect("symlink"),
            Sub::File => fs::write(at, "mine").expect("write"),
            Sub::Fifo => {
                let status = Command::new("mkfifo").arg(at).status().expect("mkfifo");
                assert!(status.success(), "mkfifo: {status}");
            }
        }
        Self { _keep: keep, root }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
        command.args(["-a", "--exclude=/in/keep"]);
        command
    }

    fn dir(&self, name: &str) -> String {
        format!("{}/", self.root.join(name).display())
    }

    fn run(&self, route: Route, options: &[&str]) -> Output {
        let mut command = self.command();
        command.args(options);
        match route {
            Route::Push | Route::Pull => {
                let shim = self.root.join("rsh.sh");
                fs::write(&shim, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shim");
                fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod shim");
                command
                    .arg("-e")
                    .arg(&shim)
                    .arg(concat!("--rsync-path=", env!("CARGO_BIN_EXE_oc-rsync")));
                let (src, dst) = (self.dir("src"), self.dir("dst"));
                if matches!(route, Route::Push) {
                    command.arg(src).arg(format!("host:{dst}"));
                } else {
                    command.arg(format!("host:{src}")).arg(dst);
                }
            }
            Route::ReadBatch => {
                let batch = self.root.join("batch");
                // An incremental batch refuses the whole-list delete modes.
                let recorded = self
                    .command()
                    .arg("--no-inc-recursive")
                    .arg(format!("--only-write-batch={}", batch.display()))
                    .args([self.dir("src"), self.dir("empty")])
                    .output()
                    .expect("record batch");
                assert!(recorded.status.success(), "record batch: {recorded:?}");
                command
                    .arg(format!("--read-batch={}", batch.display()))
                    .arg(self.dir("dst"));
            }
        }
        command.output().expect("spawn oc-rsync")
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.root.join(name)).ok()
    }

    fn exists(&self, name: &str) -> bool {
        fs::symlink_metadata(self.root.join(name)).is_ok()
    }
}

fn assert_silent_success(cell: &str, output: &Output) {
    assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
    assert!(output.stderr.is_empty(), "{cell}: {output:?}");
}

/// WHY: the pass swept `in/` a second time under the name `sub/`, where the
/// rule that protects `in/keep` does not match.
#[test]
fn a_link_inside_the_destination_is_not_swept() {
    for route in NETWORK {
        for options in [
            &["--delete-before"][..],
            &["--delete-before", "--max-delete=50"],
            &["--delete-before", "-x"],
            &["--delete-before", "--insecure-links"],
            &["--delete-before", "--ignore-existing"],
            &["--delete-after", "--ignore-existing"],
        ] {
            let cell = format!("{route:?} {options:?}");
            let fixture = Fixture::new(Sub::LinkInside);
            let output = fixture.run(route, options);
            assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
            assert_eq!(
                fixture.read("dst/in/keep").as_deref(),
                Some("mine"),
                "{cell}"
            );
            let b = if options.contains(&"--ignore-existing") {
                "old"
            } else {
                "newer"
            };
            assert_eq!(fixture.read("dst/in/b").as_deref(), Some(b), "{cell}");
            assert!(!fixture.exists("dst/zz/extra"), "{cell}: still sweeps zz");
        }
    }
}

/// WHY: with `--insecure-links` no confinement stands behind the listing, so
/// a followed link emptied a directory outside the destination, exit 0.
#[test]
fn a_link_that_leaves_the_destination_is_not_swept() {
    for route in NETWORK {
        for options in [
            &["--delete-before"][..],
            &["--delete-before", "--insecure-links"],
            &["--delete-before", "--insecure-links", "--max-delete=50"],
            &["--delete-before", "--insecure-links", "-x"],
        ] {
            let cell = format!("{route:?} {options:?}");
            let fixture = Fixture::new(Sub::LinkLeaving);
            let output = fixture.run(route, options);
            assert_silent_success(&cell, &output);
            assert_eq!(
                fixture.read("outside/file").as_deref(),
                Some("mine"),
                "{cell}"
            );
            assert!(!fixture.exists("dst/zz/extra"), "{cell}: still sweeps zz");
        }
    }
}

/// `--ignore-existing` leaves the link in place, so it is still there when a
/// late pass or a replayed batch sweeps.
#[test]
fn a_link_kept_by_ignore_existing_is_not_swept_afterwards() {
    for route in [Route::Push, Route::Pull, Route::ReadBatch] {
        let options = ["--delete-after", "--ignore-existing", "--insecure-links"];
        let fixture = Fixture::new(Sub::LinkLeaving);
        let output = fixture.run(route, &options);
        assert_eq!(
            fixture.read("outside/file").as_deref(),
            Some("mine"),
            "{route:?}: {output:?}"
        );

        let fixture = Fixture::new(Sub::LinkInside);
        let output = fixture.run(route, &options[..2]);
        assert_eq!(output.status.code(), Some(0), "{route:?}: {output:?}");
        assert_eq!(
            fixture.read("dst/in/keep").as_deref(),
            Some("mine"),
            "{route:?}"
        );
        assert_eq!(
            fixture.read("dst/in/b").as_deref(),
            Some("old"),
            "{route:?}"
        );
    }
}

/// WHY: trying to list the file raised a transfer error, which stopped the
/// deletion in every later directory and ended the run with exit 23.
#[test]
fn a_file_or_fifo_is_passed_over_and_later_directories_are_swept() {
    for sub in [Sub::File, Sub::Fifo] {
        for route in NETWORK {
            for options in [
                &["--delete-before"][..],
                &["--delete-before", "-K"],
                &["--delete-before", "--max-delete=50"],
            ] {
                let cell = format!("{sub:?} {route:?} {options:?}");
                let fixture = Fixture::new(sub);
                let output = fixture.run(route, options);
                assert_silent_success(&cell, &output);
                assert_eq!(fixture.read("dst/sub/g").as_deref(), Some("new"), "{cell}");
                assert!(!fixture.exists("dst/zz/extra"), "{cell}: still sweeps zz");
            }
        }
    }
}

/// `-K` takes the link for the directory, so it is swept as rsync 3.5.2 does:
/// inside the destination the files go, below a leaving link each removal is
/// refused.
#[test]
fn keep_dirlinks_still_sweeps_through_the_link() {
    for route in NETWORK {
        let fixture = Fixture::new(Sub::LinkInside);
        let output = fixture.run(route, &["--delete-before", "-K"]);
        assert_eq!(output.status.code(), Some(0), "{route:?}: {output:?}");
        assert!(!fixture.exists("dst/in/keep"), "{route:?}");
        assert_eq!(
            fixture.read("dst/sub/g").as_deref(),
            Some("new"),
            "{route:?}"
        );

        let fixture = Fixture::new(Sub::LinkLeaving);
        let output = fixture.run(route, &["--delete-before", "-K"]);
        assert_eq!(output.status.code(), Some(23), "{route:?}: {output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("delete_file: unlink(sub/file) failed"),
            "{route:?}: {stderr}"
        );
        assert_eq!(
            fixture.read("outside/file").as_deref(),
            Some("mine"),
            "{route:?}"
        );
    }
}

/// WHY: the serial pass (`--max-delete`, `-x`) loaded the rules of a name before
/// it knew whether to sweep it, so a filter file behind the link took part.
#[test]
fn the_rules_behind_a_passed_over_link_are_not_read() {
    for options in [
        &["--delete-before"][..],
        &["--delete-before", "--max-delete=50"],
        &["--delete-before", "-x"],
    ] {
        let cell = format!("{options:?}");
        let fixture = Fixture::new(Sub::LinkLeaving);
        fs::write(fixture.root.join("outside/.rules"), "no such rule\n").expect("write rules");
        let mut arguments = vec!["--filter=: .rules"];
        arguments.extend(options);
        let output = fixture.run(Route::Pull, &arguments);
        assert_silent_success(&cell, &output);
        assert!(!fixture.exists("dst/zz/extra"), "{cell}: still sweeps zz");
    }
}

/// WHY: `dst/sub/x` is a real directory, but behind the link it is `dst/in/x`,
/// where `/in/x/keep` protects a file that `sub/x/keep` does not match. This is
/// a deliberate difference from rsync 3.5.2
/// (docs/differences-from-rsync-3.5.2.md).
#[test]
fn a_directory_below_a_passed_over_link_is_not_swept() {
    for route in NETWORK {
        for (sub, behind) in [(Sub::LinkInside, "dst/in"), (Sub::LinkLeaving, "outside")] {
            for options in [
                &["--delete-before", "--insecure-links"][..],
                &["--delete-before", "--insecure-links", "--max-delete=50"],
            ] {
                let cell = format!("{sub:?} {route:?} {options:?}");
                let fixture = Fixture::new(sub);
                for name in ["src/sub/x", "src/in/x", &format!("{behind}/x")] {
                    fs::create_dir_all(fixture.root.join(name)).expect("mkdir");
                }
                fs::write(fixture.root.join(behind).join("x/keep"), "mine").expect("write");
                let mut arguments = vec!["--exclude=/in/x/keep"];
                arguments.extend(options);
                let output = fixture.run(route, &arguments);
                assert_silent_success(&cell, &output);
                assert_eq!(
                    fixture.read(&format!("{behind}/x/keep")).as_deref(),
                    Some("mine"),
                    "{cell}"
                );
                assert!(!fixture.exists("dst/zz/extra"), "{cell}: still sweeps zz");
            }
        }
    }
}

/// WHY: a replay sweeps before it makes a directory, so the read error the
/// batch recorded must be known by then; otherwise what the recording could not
/// read is deleted.
///
/// upstream: generator.c:339-346 `delete_in_dir()`.
#[test]
fn a_recorded_read_error_stops_the_early_pass_of_a_replay() {
    let fixture = Fixture::new(Sub::LinkInside);
    let locked = fixture.root.join("src/locked");
    fs::create_dir(&locked).expect("mkdir");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
    if fs::read_dir(&locked).is_ok() {
        eprintln!("skip: this user reads a 0000 directory");
        return;
    }
    let batch = format!("batch={}", fixture.root.join("batch").display());
    let recorded = fixture
        .command()
        .args(["--no-inc-recursive", &format!("--only-write-{batch}")])
        .args([fixture.dir("src"), fixture.dir("empty")])
        .output()
        .expect("record batch");
    assert_eq!(recorded.status.code(), Some(23), "{recorded:?}");

    let output = fixture
        .command()
        .args(["--delete-before", &format!("--read-{batch}")])
        .arg(fixture.dir("dst"))
        .output()
        .expect("replay");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("IO error encountered -- skipping file deletion"),
        "{output:?}"
    );
    assert!(fixture.exists("dst/zz/extra"), "{output:?}");
    assert_eq!(fixture.read("dst/zz/z").as_deref(), Some("new"));
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).expect("chmod back");
}
