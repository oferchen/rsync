//! A destination file that exists but cannot be opened is sent whole.
//!
//! upstream: generator.c:2355-2368 - when the open of the delta basis fails,
//! `recv_generator()` prints `failed to open %s, continuing` with the errno
//! and pretends the file is missing, so an empty sum head goes to the sender
//! (generator.c:2443-2444). The line is `FERROR`, not `FERROR_XFER`, so the
//! exit code is untouched (log.c:417-418). The `--link-dest` and `--fuzzy`
//! lookups ran earlier and only for a missing destination
//! (generator.c:2196,2222), so neither supplies another basis. Measured on
//! 3.5.2 for a local copy, a pull and a push, alone and with `--link-dest`,
//! `--compare-dest` and `--fuzzy`: one line, exit 0, `Matched data: 0 bytes`.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rustix::io::Errno;
use test_support::{
    CliOutput, LSH_STUB_BIN, LshRunnerStub, OcRsyncCliRunner, create_tempdir, require_binaries,
};

#[derive(Clone, Copy, Debug)]
enum Mode {
    Local,
    Pull,
    Push,
}

const MODES: [Mode; 3] = [Mode::Local, Mode::Pull, Mode::Push];

#[derive(Clone, Copy, Debug)]
enum Basis {
    None,
    LinkDest,
    Fuzzy,
}

const BASES: [Basis; 3] = [Basis::None, Basis::LinkDest, Basis::Fuzzy];

/// `src/data.bin` is the old content plus a tail. The destination holds the
/// old content at mode 000; `alt/data.bin` and `dest/data.bin.old` hold it
/// readable, so a delta against either would match almost every block.
fn fixture(root: &Path) -> Vec<u8> {
    let old: Vec<u8> = (0..65_536).map(|i| (i % 251) as u8).collect();
    let mut new = old.clone();
    new.extend_from_slice(b"appended tail");
    for dir in ["src", "dest", "alt"] {
        fs::create_dir_all(root.join(dir)).expect("mkdir");
    }
    fs::write(root.join("src/data.bin"), &new).expect("write source");
    for basis in ["dest/data.bin", "dest/data.bin.old", "alt/data.bin"] {
        fs::write(root.join(basis), &old).expect("write basis");
    }
    let unreadable = root.join("dest/data.bin");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).expect("chmod");
    assert!(
        fs::File::open(&unreadable).is_err(),
        "precondition: a mode-000 file must not open; run this test as a non-root user"
    );
    new
}

fn run(root: &Path, mode: Mode, basis: Basis) -> CliOutput {
    let src = root.join("src");
    let dest = root.join("dest");
    let runner = OcRsyncCliRunner::new()
        .arg("-a")
        .arg("--no-whole-file")
        .arg("--stats");
    let runner = match basis {
        Basis::None => runner,
        Basis::LinkDest => runner.arg(format!("--link-dest={}", root.join("alt").display())),
        Basis::Fuzzy => runner.arg("--fuzzy"),
    };
    let rsh = |runner: OcRsyncCliRunner| {
        let stub = LshRunnerStub::locate().expect("lsh-stub located");
        runner
            .arg(format!("--rsh={}", stub.path().display()))
            .arg(format!(
                "--rsync-path={}",
                test_support::oc_rsync_bin().display()
            ))
    };
    let runner = match mode {
        Mode::Local => runner
            .arg(format!("{}/", src.display()))
            .arg(format!("{}/", dest.display())),
        Mode::Pull => rsh(runner)
            .arg(format!("localhost:{}/", src.display()))
            .arg(format!("{}/", dest.display())),
        Mode::Push => rsh(runner)
            .arg(format!("{}/", src.display()))
            .arg(format!("localhost:{}/", dest.display())),
    };
    runner.run().expect("transfer run")
}

#[test]
fn an_unopenable_destination_is_reported_and_sent_whole() {
    require_binaries!("oc-rsync", LSH_STUB_BIN);
    // upstream: log.c:584-585 rsyserr() - the libc's strerror and errno.
    let eacces = std::io::Error::from_raw_os_error(Errno::ACCESS.raw_os_error());
    let tail = format!(
        "/dest/data.bin\", continuing: {}",
        logging::upstream_errno_text(&eacces)
    );
    for mode in MODES {
        for basis in BASES {
            let tmp = create_tempdir();
            let new = fixture(tmp.path());

            let out = run(tmp.path(), mode, basis);
            let cell = format!("{mode:?} {basis:?}");
            out.assert_exit(0);
            let stderr = out.stderr_str();
            let reported: Vec<&str> = stderr
                .lines()
                .filter(|line| line.contains("failed to open"))
                .collect();
            assert_eq!(reported.len(), 1, "{cell}: stderr:\n{stderr}");
            assert!(
                reported[0].contains("rsync: [generator] failed to open \"")
                    && reported[0].ends_with(&tail),
                "{cell}: {}",
                reported[0]
            );
            assert!(
                out.stdout_contains("Matched data: 0 bytes"),
                "{cell}: the file must go whole, stdout:\n{}",
                out.stdout_str()
            );
            assert_eq!(
                fs::read(tmp.path().join("dest/data.bin")).expect("read dest"),
                new,
                "{cell}"
            );
        }
    }
}
