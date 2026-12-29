//! A symlink behind a destination symlink that leaves the destination costs
//! that symlink only.
//!
//! rsync 3.5.2 prints one line for it and goes on (`generator.c:2532-2577`
//! `atomic_create()`): later files arrive, extra files are deleted, exit 23.
//!
//! After any other error the run still stops. The old entry was removed for the
//! failed symlink, and going on would remove the next one as well.
#![cfg(unix)]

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
    /// `src/l` receives the symlinks. `src/m` comes after it: `f` is new and
    /// `dst/m/extra` must be deleted.
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(temp.path()).expect("canonicalize");
        for dir in ["src/l", "src/m", "dst/m", "out"] {
            fs::create_dir_all(root.join(dir)).expect("directory");
        }
        fs::write(root.join("src/m/f"), "new").expect("later file");
        fs::write(root.join("dst/m/extra"), "extra").expect("extra file");
        fs::write(root.join("rsh.sh"), "#!/bin/sh\nshift\nexec \"$@\"\n").expect("rsh");
        fs::set_permissions(root.join("rsh.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
        Self { _temp: temp, root }
    }

    /// Runs the transfer and returns the exit code and the error output.
    fn run(&self, way: Way, options: &[&str]) -> (Option<i32>, String) {
        let root = self.root.display();
        let (source, destination) = match way {
            Way::Push => ("src/".to_owned(), format!("h:{root}/dst/")),
            Way::Pull => (format!("h:{root}/src/"), "dst/".to_owned()),
        };
        let out = test_support::OcRsyncCliRunner::new()
            .binary(PathBuf::from(BINARY))
            .cwd(&self.root)
            .arg("--rsh")
            .arg(self.root.join("rsh.sh"))
            .arg("--rsync-path")
            .arg(BINARY)
            .args(["-rl", "--delete-during"])
            .args(options)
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

/// With `-H` and two names of one symlink, neither name was created, so each is
/// tried and reported (`generator.c:2043-2064`: no `finish_hard_link()`).
#[test]
fn a_symlink_refused_behind_a_leaving_symlink_does_not_stop_the_run() {
    for (way, options) in [
        (Way::Push, "-K"),
        (Way::Pull, "-K"),
        (Way::Push, "-KH"),
        (Way::Pull, "-KH"),
    ] {
        let fixture = Fixture::new();
        let [a, b] = ["src/l/a", "src/l/b"].map(|name| fixture.root.join(name));
        symlink("t", &a).expect("source symlink");
        if options == "-KH" {
            fs::hard_link(&a, &b).expect("second name");
        } else {
            symlink("t", &b).expect("source symlink");
        }
        symlink("../out", fixture.root.join("dst/l")).expect("leaving symlink");
        fs::write(fixture.root.join("out/a"), "outside").expect("outside file");

        let (status, stderr) = fixture.run(way, &[options]);

        let cell = format!("{way:?} {options}\n{stderr}");
        for name in ["a", "b"] {
            let line = format!(
                "rsync: [generator] symlink \"{}/dst/l/{name}\" -> \"t\" failed: ",
                fixture.root.display()
            );
            let reports = stderr.lines().filter(|l| l.starts_with(&line)).count();
            assert_eq!(reports, 1, "{cell}");
        }
        assert_eq!(status, Some(23), "{cell}");
        assert_eq!(fixture.read("dst/m/f").as_deref(), Some("new"), "{cell}");
        assert_eq!(fixture.read("dst/m/extra"), None, "{cell}");
        assert_eq!(fixture.read("out/a").as_deref(), Some("outside"), "{cell}");
        let outside = fs::read_dir(fixture.root.join("out")).expect("out").count();
        assert_eq!(outside, 1, "nothing may be created outside: {cell}");
    }
}

/// `--munge-links` puts a prefix in front of the target and makes it too long
/// for `symlink(2)`.
#[test]
fn a_target_that_is_too_long_stops_the_run_before_the_next_old_file_is_removed() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join("dst/l")).expect("directory");
    for name in ["a", "b"] {
        let link = fixture.root.join("src/l").join(name);
        // The limit differs by system and filesystem.
        [4090, 1020]
            .into_iter()
            .find(|&length| symlink("t".repeat(length), &link).is_ok())
            .expect("a long symlink target");
        fs::write(fixture.root.join("dst/l").join(name), "old").expect("old file");
    }

    let (status, stderr) = fixture.run(Way::Push, &["-M--munge-links"]);

    assert_eq!(status, Some(11), "{stderr}");
    assert_eq!(
        fixture.read("dst/l/b").as_deref(),
        Some("old"),
        "going on would remove it: {stderr}"
    );
}
