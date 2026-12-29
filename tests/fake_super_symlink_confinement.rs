//! `--fake-super` stores a symlink as a regular file on Linux. That file must
//! not be written through a destination symlink that leaves the destination.
//!
//! rsync 3.5.2 opens the parent directory with `secure_relative_dirfd()` before
//! it creates the file (`syscall.c:1408-1454` `do_symlink_at()`). It reports the
//! refusal, goes on and exits 23.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

const BINARY: &str = env!("CARGO_BIN_EXE_oc-rsync");

#[derive(Clone, Copy, Debug)]
enum Way {
    Push,
    Pull,
}

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    /// The source holds the symlink `<directory>/e` and the file `z`. The
    /// destination has a symlink to `target` in place of `directory`.
    fn new(directory: &str, target: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize");
        let link = root.join("dst").join(directory);
        for path in [
            root.join("src").join(directory),
            link.parent().expect("parent").to_path_buf(),
            root.join("dst/real"),
            root.join("out"),
        ] {
            fs::create_dir_all(path).expect("directory");
        }
        symlink("t", root.join("src").join(directory).join("e")).expect("source symlink");
        fs::write(root.join("src/z"), "later").expect("later file");
        symlink(target, link).expect("destination symlink");
        fs::write(root.join("rsh.sh"), "#!/bin/sh\nshift\nexec \"$@\"\n").expect("rsh");
        fs::set_permissions(root.join("rsh.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
        Self { _temp: temp, root }
    }

    /// Runs `-rlK --fake-super` and returns the exit code and the error output.
    fn run(&self, way: Way, insecure_links: bool) -> (Option<i32>, String) {
        let root = self.root.display();
        let (fake_super, source, destination) = match way {
            Way::Push => (
                "-M--fake-super",
                "src/".to_owned(),
                format!("h:{root}/dst/"),
            ),
            Way::Pull => ("--fake-super", format!("h:{root}/src/"), "dst/".to_owned()),
        };
        let mut runner = test_support::OcRsyncCliRunner::new()
            .binary(PathBuf::from(BINARY))
            .cwd(&self.root)
            .arg("--rsh")
            .arg(self.root.join("rsh.sh"))
            .arg("--rsync-path")
            .arg(BINARY)
            .args(["-rlK", fake_super]);
        if insecure_links {
            runner = runner.args(["--insecure-links", "-M--insecure-links"]);
        }
        let out = runner
            .arg(source)
            .arg(destination)
            .run()
            .expect("transfer did not finish");
        (
            out.status,
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn read(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.root.join(name)).ok()
    }
}

#[test]
fn a_stand_in_file_is_not_written_behind_a_leaving_symlink() {
    for way in [Way::Push, Way::Pull] {
        for (directory, target) in [("l", "../out"), ("x/y/l", "../../../out")] {
            for old in [None, Some("outside")] {
                let fixture = Fixture::new(directory, target);
                if let Some(old) = old {
                    fs::write(fixture.root.join("out/e"), old).expect("outside file");
                }

                let (status, stderr) = fixture.run(way, false);

                let cell = format!("{way:?} {directory} {old:?}\n{stderr}");
                assert_eq!(fixture.read("out/e").as_deref(), old, "{cell}");
                let line = format!(
                    "rsync: [generator] symlink \"{}/dst/{directory}/e\" -> \"t\" failed: ",
                    fixture.root.display()
                );
                let reports = stderr.lines().filter(|l| l.starts_with(&line)).count();
                assert_eq!(reports, 1, "{cell}");
                assert_eq!(status, Some(23), "{cell}");
                assert_eq!(fixture.read("dst/z").as_deref(), Some("later"), "{cell}");
            }
        }
    }
}

/// Only a symlink that leaves the destination is refused, and
/// `--insecure-links` still allows that one too. The attributes of the entry
/// take the same way, so nothing is left to report.
#[test]
fn a_stand_in_file_is_written_where_the_symlink_may_lead() {
    for way in [Way::Push, Way::Pull] {
        for (target, insecure_links, written) in
            [("real", false, "dst/real/e"), ("../out", true, "out/e")]
        {
            let fixture = Fixture::new("l", target);
            let (status, stderr) = fixture.run(way, insecure_links);
            let cell = format!("{way:?} {target}\n{stderr}");
            assert_eq!(status, Some(0), "{cell}");
            assert_eq!(fixture.read(written).as_deref(), Some("t"), "{cell}");
        }
    }
}
