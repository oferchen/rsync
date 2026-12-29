//! `--ignore-existing` leaves an entry that has the name of a source directory
//! alone and skips that one name. The entries below it are tried on their own:
//! they reach a directory through a symlink that stays inside the destination,
//! and are reported, exit 23, below anything else.
//!
//! upstream: generator.c:1821-1841 `recv_generator()` - `--ignore-existing`
//! goes to `cleanup` without the `skip_dir` that `--existing` sets.
//!
//! Every expectation was measured with rsync 3.5.2 on the same fixture, except
//! where a test states its own.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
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

const BLOCKING: [Sub; 3] = [Sub::File, Sub::Fifo, Sub::LinkLeaving];

#[derive(Clone, Copy, Debug)]
enum Route {
    Push,
    Pull,
    ReadBatch,
}

const ROUTES: [Route; 3] = [Route::Push, Route::Pull, Route::ReadBatch];

/// The directory loop runs per sub-list, or once over the whole list.
const RECURSION: [&str; 2] = ["--inc-recursive", "--no-inc-recursive"];

struct Fixture {
    _keep: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// `files` are source names; names with the same body are hard links.
    fn new(sub: Sub, files: &[(&str, &str)]) -> Self {
        let (keep, root) = test_support::create_canonical_tempdir();
        for dir in ["src/sub", "dst/in", "outside"] {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        fs::write(root.join("outside/file"), "mine").expect("write");
        let mut linked: Vec<(&str, PathBuf)> = Vec::new();
        for &(name, body) in files {
            let path = root.join("src").join(name);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            match linked.iter().find(|(first, _)| *first == body) {
                Some((_, first)) => fs::hard_link(first, &path).expect("link"),
                None => fs::write(&path, body).expect("write"),
            }
            linked.push((body, path));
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

    fn dir(&self, name: &str) -> String {
        format!("{}/", self.root.join(name).display())
    }

    fn command(options: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
        command.arg("-a").args(options);
        command
    }

    /// Copies `src/` to `dst/` with `--ignore-existing` and `options`.
    fn run(&self, route: Route, options: &[&str]) -> Output {
        let mut command = Self::command(options);
        command.arg("--ignore-existing");
        let (src, dst) = (self.dir("src"), self.dir("dst"));
        match route {
            Route::Push | Route::Pull => {
                let shim = self.root.join("rsh.sh");
                fs::write(&shim, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write shim");
                fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod shim");
                command
                    .arg("-e")
                    .arg(&shim)
                    .arg(concat!("--rsync-path=", env!("CARGO_BIN_EXE_oc-rsync")));
                if matches!(route, Route::Push) {
                    command.arg(src).arg(format!("host:{dst}"));
                } else {
                    command.arg(format!("host:{src}")).arg(dst);
                }
            }
            Route::ReadBatch => {
                let batch = self.root.join("batch");
                let recorded = Self::command(options)
                    .arg(format!("--only-write-batch={}", batch.display()))
                    .args([src, self.dir("empty")])
                    .output()
                    .expect("record batch");
                assert!(recorded.status.success(), "record batch: {recorded:?}");
                command
                    .arg(format!("--read-batch={}", batch.display()))
                    .arg(dst);
            }
        }
        command.output().expect("spawn oc-rsync")
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.root.join(name)).ok()
    }

    fn stamp(&self, name: &str) -> (u32, i64, i64) {
        let meta = fs::symlink_metadata(self.root.join(name)).expect("lstat");
        (meta.mode(), meta.mtime(), meta.mtime_nsec())
    }

    fn assert_nothing_outside(&self, cell: &str) {
        let names: Vec<_> = fs::read_dir(self.root.join("outside"))
            .expect("read outside")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["file"], "{cell}");
        assert_eq!(self.read("outside/file").as_deref(), Some("mine"), "{cell}");
    }
}

/// How often the receiver names a file whose destination it cannot stat.
fn stat_failures(output: &Output, name: &str) -> usize {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.contains("recv_generator: failed to stat") && line.contains(name))
        .count()
}

/// WHY: with incremental recursion the whole directory was left out without a
/// word, exit 0, so a script took a partial copy for a complete one.
#[test]
fn an_entry_below_a_blocked_name_is_reported() {
    for sub in BLOCKING {
        for route in ROUTES {
            for recursion in RECURSION {
                let cell = format!("{sub:?} {route:?} {recursion}");
                let fixture = Fixture::new(sub, &[("sub/g", "new"), ("zz/z", "newer")]);
                let output = fixture.run(route, &[recursion]);
                assert_eq!(output.status.code(), Some(23), "{cell}: {output:?}");
                assert_eq!(stat_failures(&output, "sub/g"), 1, "{cell}: {output:?}");
                assert_eq!(
                    fixture.read("dst/zz/z").as_deref(),
                    Some("newer"),
                    "{cell}: later directories are copied"
                );
                fixture.assert_nothing_outside(&cell);
            }
        }
    }
}

#[test]
fn a_directory_below_a_blocked_name_is_reported() {
    for sub in BLOCKING {
        for route in ROUTES {
            let cell = format!("{sub:?} {route:?}");
            let fixture = Fixture::new(sub, &[("sub/d/f", "new"), ("zz/z", "newer")]);
            let output = fixture.run(route, &[]);
            assert_eq!(output.status.code(), Some(23), "{cell}: {output:?}");
            assert!(!output.stderr.is_empty(), "{cell}: {output:?}");
            assert_eq!(fixture.read("dst/zz/z").as_deref(), Some("newer"), "{cell}");
            fixture.assert_nothing_outside(&cell);
        }
    }
}

/// WHY: the symlink stays, and the directory it names takes the new files, as
/// it did with `--no-inc-recursive`.
#[test]
fn entries_below_a_link_inside_the_destination_are_copied() {
    for route in ROUTES {
        for recursion in RECURSION {
            let cell = format!("{route:?} {recursion}");
            let fixture = Fixture::new(Sub::LinkInside, &[("sub/g", "new"), ("sub/d/f", "newer")]);
            let output = fixture.run(route, &[recursion]);
            assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
            assert!(output.stderr.is_empty(), "{cell}: {output:?}");
            assert_eq!(fixture.read("dst/in/g").as_deref(), Some("new"), "{cell}");
            assert_eq!(
                fixture.read("dst/in/d/f").as_deref(),
                Some("newer"),
                "{cell}"
            );
            assert_eq!(
                fs::read_link(fixture.root.join("dst/sub")).expect("link kept"),
                PathBuf::from("in"),
                "{cell}"
            );
        }
    }
}

/// oc-rsync's own: an entry that keeps its name keeps its time and mode.
#[test]
fn the_entry_that_keeps_its_name_keeps_its_attributes() {
    for sub in [Sub::File, Sub::Fifo, Sub::LinkInside, Sub::LinkLeaving] {
        for route in ROUTES {
            let cell = format!("{sub:?} {route:?}");
            let fixture = Fixture::new(sub, &[("sub/g", "new")]);
            let source = fs::File::open(fixture.root.join("src/sub")).expect("open src/sub");
            source
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
                .expect("backdate src/sub");
            fs::set_permissions(
                fixture.root.join("src/sub"),
                fs::Permissions::from_mode(0o700),
            )
            .expect("chmod src/sub");
            let before = fixture.stamp("dst/sub");
            let _ = fixture.run(route, &[]);
            assert_eq!(fixture.stamp("dst/sub"), before, "{cell}");
        }
    }
}

/// upstream: generator.c:2159-2173 - the size bounds are tested before the
/// failed stat is reported.
#[test]
fn a_file_outside_the_size_bounds_is_not_reported() {
    for route in ROUTES {
        for recursion in RECURSION {
            for bound in ["--max-size=1", "--min-size=1K"] {
                let cell = format!("{route:?} {recursion} {bound}");
                let fixture = Fixture::new(Sub::File, &[("sub/g", "new")]);
                let output = fixture.run(route, &[recursion, bound]);
                assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
                assert_eq!(stat_failures(&output, "sub/g"), 0, "{cell}: {output:?}");
            }
        }
    }
}

/// WHY: a replay made the directories first and then swept with
/// `--delete-before`, which removed the ones it had just made behind the link.
///
/// upstream: generator.c:2322-2323 - the pass ends before the first mkdir.
#[test]
fn a_new_directory_behind_a_link_survives_delete_before() {
    for route in ROUTES {
        let fixture = Fixture::new(Sub::LinkInside, &[("sub/d/h", "one"), ("in/b", "two")]);
        fs::write(fixture.root.join("dst/in/old"), "old").expect("write");
        let output = fixture.run(route, &["--delete-before", "--no-inc-recursive"]);
        assert_eq!(output.status.code(), Some(0), "{route:?}: {output:?}");
        assert_eq!(
            fixture.read("dst/in/d/h").as_deref(),
            Some("one"),
            "{route:?}"
        );
        assert_eq!(fixture.read("dst/in/old"), None, "{route:?}");
    }
}

/// WHY: a name that cannot be written must not take the other names of the
/// file with it. The expected result is oc-rsync's own.
///
/// upstream: generator.c:2255-2259 - a member that is not the last of its
/// group waits for a later one before the errno is looked at.
#[test]
fn the_other_names_of_a_hard_linked_file_are_copied() {
    for files in [
        &[("sub/h1", "one"), ("zz/h2", "one")][..],
        &[("aa/h2", "one"), ("sub/h1", "one")],
        &[("sub/h1", "one"), ("sub/h2", "one"), ("zz/h3", "one")],
    ] {
        for route in ROUTES {
            for recursion in RECURSION {
                let cell = format!("{files:?} {route:?} {recursion}");
                let fixture = Fixture::new(Sub::File, files);
                let output = fixture.run(route, &["-H", recursion]);
                assert_eq!(output.status.code(), Some(23), "{cell}: {output:?}");
                // The whole list is known here, so the blocked name waits for the
                // later one and only the refused link is reported.
                if recursion == "--no-inc-recursive" && files[0].0 == "sub/h1" {
                    assert_eq!(stat_failures(&output, "sub/h"), 0, "{cell}: {output:?}");
                }
                // A batch holds the data under the last name only (#9376).
                let no_data = matches!(route, Route::ReadBatch)
                    && files
                        .last()
                        .is_some_and(|(last, _)| last.starts_with("sub/"));
                for (name, body) in files {
                    let blocked = name.starts_with("sub/");
                    assert_eq!(
                        fixture.read(&format!("dst/{name}")).as_deref(),
                        (!blocked && !no_data).then_some(*body),
                        "{cell}: {name}: {output:?}"
                    );
                    if blocked && !no_data {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        assert!(stderr.contains(name), "{cell}: {name}: {output:?}");
                    }
                }
            }
        }
    }
}

/// WHY: the member that waits is still reported when no later one can stand in
/// for it: the later name exists, or is blocked as well.
#[test]
fn a_hard_link_is_reported_when_no_later_name_is_copied() {
    for route in ROUTES {
        for recursion in RECURSION {
            let cell = format!("{route:?} {recursion}");
            let fixture = Fixture::new(Sub::File, &[("sub/h1", "one"), ("zz/h2", "one")]);
            fs::create_dir(fixture.root.join("dst/zz")).expect("mkdir");
            fs::write(fixture.root.join("dst/zz/h2"), "mine").expect("write");
            let output = fixture.run(route, &["-H", recursion]);
            assert_eq!(output.status.code(), Some(23), "{cell}: {output:?}");
            assert_eq!(stat_failures(&output, "sub/h1"), 1, "{cell}: {output:?}");
            assert_eq!(fixture.read("dst/zz/h2").as_deref(), Some("mine"), "{cell}");
        }
    }
}

/// `--existing` keeps skipping everything below a directory the destination
/// lacks, with `--ignore-existing` too.
#[test]
fn existing_still_skips_what_is_below_a_missing_directory() {
    for route in ROUTES {
        for recursion in RECURSION {
            let cell = format!("{route:?} {recursion}");
            let fixture = Fixture::new(Sub::File, &[("zz/d/f", "new")]);
            let output = fixture.run(route, &["--existing", recursion]);
            assert_eq!(output.status.code(), Some(0), "{cell}: {output:?}");
            assert!(output.stderr.is_empty(), "{cell}: {output:?}");
            assert!(!fixture.root.join("dst/zz").exists(), "{cell}");
        }
    }
}

/// WHY: a name that is not delivered must not go missing without a line of its
/// own, also when no name of the file can be delivered. The expected lines are
/// oc-rsync's own: one for each name.
#[test]
fn every_blocked_name_of_a_hard_linked_file_is_reported() {
    let names = ["sub/h1", "sub/h2", "sub/h3"];
    for count in [2, 3] {
        for route in ROUTES {
            for recursion in RECURSION {
                let cell = format!("{count} names {route:?} {recursion}");
                let mut files: Vec<_> = names[..count].iter().map(|name| (*name, "one")).collect();
                files.push(("zz/z", "other"));
                let fixture = Fixture::new(Sub::File, &files);
                let output = fixture.run(route, &["-H", recursion]);
                assert_eq!(output.status.code(), Some(23), "{cell}: {output:?}");
                for name in &names[..count] {
                    assert_eq!(stat_failures(&output, name), 1, "{cell}: {output:?}");
                }
                assert_eq!(fixture.read("dst/zz/z").as_deref(), Some("other"), "{cell}");
            }
        }
    }
}
