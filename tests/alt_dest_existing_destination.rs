//! A symlink standing where the source has a regular file is seen as a
//! symlink by the receiver's candidate pass, so the alternate dests never
//! write through it.
//!
//! upstream: the generator stats the destination with `gen_entry_stat()`
//! (generator.c:2153), which reaches `link_stat()` (flist.c:533-545). That
//! follows a symlink only under `copy_links`, and `do_recv()` zeroes
//! `copy_links` on the receiver (main.c:1082). A non-regular entry in the way
//! is removed with `delete_item(DEL_FOR_FILE)` (generator.c:2595-2623) before
//! `try_dests_reg()` runs (generator.c:2629).
//!
//! Every cell pulls through a `--rsh` shim, so the receiver is the oc client
//! itself, the leg the Landlock layer does not cover.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use filetime::FileTime;

const SRC: &[u8] = b"alt-dest payload, identical in source and alt dir\n";
const MTIME: i64 = 1_577_836_800;

/// `CARGO_BIN_EXE_oc-rsync` is a compile-time variable; reading it at run
/// time would fall through to whatever stale binary is on disk.
fn oc_rsync_binary() -> PathBuf {
    let built = PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"));
    assert!(
        built.is_file(),
        "oc-rsync binary missing at {}; refusing to fall back to a stale build",
        built.display()
    );
    built
}

fn write_file(path: &Path, body: &[u8], mode: u32, mtime: i64) {
    fs::write(path, body).expect("write file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    test_support::file_times::set_file_mtime(path, FileTime::from_unix_time(mtime, 0))
        .expect("set mtime");
}

/// Gives `src/` and `dst/` the same mtime. Left to the clock, the two can fall
/// in different seconds and add a `.d..t...... ./` row, which rsync 3.5.2
/// prints too.
fn pin_directory_times(root: &Path) {
    for dir in ["src", "dst"] {
        test_support::file_times::set_file_mtime(
            root.join(dir),
            FileTime::from_unix_time(MTIME, 0),
        )
        .expect("set directory mtime");
    }
}

/// Option sets for the destination-symlink cells. A local `--insecure-links`
/// opts the receiver out of the destination confinement (syscall.c:157-162
/// `symlink_optout_allowed()`), so the candidate pass stats by path instead of
/// through the sandbox; the outcome must not change.
const OPTION_SETS: [&[&str]; 4] = [
    &[],
    &["-L"],
    &["--insecure-links"],
    &["--insecure-links", "-L"],
];

/// Pulls `src/` into `dst/` through the rsh shim with `extra` options and
/// returns the exit code and the itemized rows.
fn pull(root: &Path, extra: &[String]) -> (Option<i32>, Vec<String>) {
    let binary = oc_rsync_binary();
    let shim = root.join("rsh.sh");
    fs::write(&shim, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh shim");
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    let output = Command::new(&binary)
        .arg("-rtpi")
        .args(extra)
        .arg("-e")
        .arg(&shim)
        .arg(format!("--rsync-path={}", binary.display()))
        .arg(format!("localhost:{}/", root.join("src").display()))
        .arg(format!("{}/", root.join("dst").display()))
        .output()
        .expect("spawn oc-rsync");
    let rows = String::from_utf8_lossy(&output.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&output.stderr).lines())
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect();
    (output.status.code(), rows)
}

/// WHY: the pull receiver used to stat through a dangling `dst/f` symlink,
/// read it as missing, and hand the link's name to the alt-dest copy or
/// link, which created the file at the link's target - outside the
/// destination. rsync 3.5.2 lstats, removes the symlink and places a regular
/// file in the destination (generator.c:2153, :2595-2623). `-L` changes
/// nothing: the receiver zeroes `copy_links` (main.c:1082).
///
/// Measured with 3.5.2 on this fixture, with and without `-L` and
/// `--insecure-links`: exit 0, nothing outside, a regular `dst/f` holding the
/// source bytes. 3.5.2 also takes that file from the alt basis without a row;
/// the oc receiver still transfers it (`>f+++++++++ f`), so the rows and the
/// inode are not asserted here.
#[test]
fn pull_never_writes_through_a_dangling_destination_symlink() {
    for flags in OPTION_SETS {
        for option in ["--copy-dest", "--link-dest"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path();
            for dir in ["src", "dst", "alt", "outside"] {
                fs::create_dir_all(root.join(dir)).expect("mkdir");
            }
            write_file(&root.join("src/f"), SRC, 0o644, MTIME);
            write_file(&root.join("alt/f"), SRC, 0o644, MTIME);
            std::os::unix::fs::symlink(root.join("outside/f"), root.join("dst/f"))
                .expect("plant dangling symlink");
            pin_directory_times(root);
            let mut extra = vec![format!("{option}={}", root.join("alt").display())];
            extra.extend(flags.iter().map(|flag| (*flag).to_owned()));
            let cell = format!("{option} {flags:?}");
            let (code, rows) = pull(root, &extra);
            assert!(
                fs::symlink_metadata(root.join("outside/f")).is_err(),
                "{cell}: the file must not be created through the symlink; rows {rows:?}"
            );
            assert_eq!(code, Some(0), "{cell}: rows {rows:?}");
            let meta = fs::symlink_metadata(root.join("dst/f")).expect("stat dst");
            assert!(
                meta.file_type().is_file(),
                "{cell}: dst/f must be a regular file"
            );
            assert_eq!(
                fs::read(root.join("dst/f")).expect("read dst"),
                SRC,
                "{cell}"
            );
        }
    }
}

/// WHY: a hard-link follower whose earlier group members were all skipped
/// stands in for its group and is decided like any other file (hlink.c:313-324),
/// so its destination is stat'd by the same lstat as every candidate. Here
/// `--existing` skips the leader `f` (no `dst/f`) and the follower `g` finds a
/// dangling `dst/g` symlink. A following stat read it as missing and handed
/// the link's name to the alt-dest copy or link, which created `outside/g`.
///
/// Measured with 3.5.2 on this fixture, `-H --existing` with `--copy-dest` and
/// with `--link-dest`: exit 0, nothing outside, a regular `dst/g` holding the
/// source bytes. 3.5.2 prints no row; the oc receiver prints `>f+++++++++ g`,
/// so rows are not asserted.
#[test]
fn hard_link_follower_never_writes_through_a_dangling_destination_symlink() {
    for flags in OPTION_SETS {
        for option in ["--copy-dest", "--link-dest"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path();
            for dir in ["src", "dst", "alt", "outside"] {
                fs::create_dir_all(root.join(dir)).expect("mkdir");
            }
            write_file(&root.join("src/f"), SRC, 0o644, MTIME);
            fs::hard_link(root.join("src/f"), root.join("src/g")).expect("link src/g");
            write_file(&root.join("alt/g"), SRC, 0o644, MTIME);
            std::os::unix::fs::symlink(root.join("outside/g"), root.join("dst/g"))
                .expect("plant dangling symlink");
            pin_directory_times(root);
            let mut extra = vec![
                "-H".to_owned(),
                "--existing".to_owned(),
                format!("{option}={}", root.join("alt").display()),
            ];
            extra.extend(flags.iter().map(|flag| (*flag).to_owned()));
            let cell = format!("-H --existing {option} {flags:?}");
            let (code, rows) = pull(root, &extra);
            assert!(
                fs::symlink_metadata(root.join("outside/g")).is_err(),
                "{cell}: the file must not be created through the symlink; rows {rows:?}"
            );
            assert_eq!(code, Some(0), "{cell}: rows {rows:?}");
            let meta = fs::symlink_metadata(root.join("dst/g")).expect("stat dst");
            assert!(
                meta.file_type().is_file(),
                "{cell}: dst/g must be a regular file"
            );
            assert_eq!(
                fs::read(root.join("dst/g")).expect("read dst"),
                SRC,
                "{cell}"
            );
        }
    }
}

/// WHY: the receiver lstats the destination (main.c:1082 zeroes
/// `copy_links` with the comment "an existing symlink that points to an
/// identical file won't be replaced by the referent" otherwise), so a symlink
/// to a file that already matches the source fails the quick check and is
/// replaced by a regular file; the link's target is left as it was. A
/// following stat sees the target, passes the quick check and keeps the
/// symlink. Measured with 3.5.2 on a pull, with and without `-L` and
/// `--insecure-links`: exit 0, row `>f+++++++++ f`, a regular `dst/f`, the
/// target unchanged.
#[test]
fn pull_replaces_a_symlink_to_an_identical_file() {
    for flags in OPTION_SETS {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        for dir in ["src", "dst", "outside"] {
            fs::create_dir_all(root.join(dir)).expect("mkdir");
        }
        write_file(&root.join("src/f"), SRC, 0o644, MTIME);
        write_file(&root.join("outside/f"), SRC, 0o644, MTIME);
        std::os::unix::fs::symlink(root.join("outside/f"), root.join("dst/f"))
            .expect("plant symlink to an identical file");
        pin_directory_times(root);
        let target_ino = fs::metadata(root.join("outside/f"))
            .expect("stat target")
            .ino();
        let extra: Vec<String> = flags.iter().map(|flag| (*flag).to_owned()).collect();
        let cell = format!("{flags:?}");
        let (code, rows) = pull(root, &extra);
        assert_eq!(
            (code, rows),
            (Some(0), vec![">f+++++++++ f".to_owned()]),
            "{cell}"
        );
        let meta = fs::symlink_metadata(root.join("dst/f")).expect("stat dst");
        assert!(
            meta.file_type().is_file(),
            "{cell}: dst/f must be a regular file"
        );
        assert_ne!(
            meta.ino(),
            target_ino,
            "{cell}: dst/f must not be the target"
        );
        let target = fs::metadata(root.join("outside/f")).expect("target kept");
        assert_eq!((target.ino(), target.nlink()), (target_ino, 1), "{cell}");
        assert_eq!(
            fs::read(root.join("outside/f")).expect("read target"),
            SRC,
            "{cell}"
        );
    }
}

/// A non-root receiver cannot chown, so `--super --usermap=*:0` makes every
/// `set_file_attrs()` chown fail; the euid check keeps the cell from passing
/// vacuously as root, where the chown succeeds.
fn running_as_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

/// Runs one `--copy-dest` copy whose chown fails and returns the exit code,
/// the output lines and the landed `dst/sub/f`. `leg` is `pull`, `push` or
/// `daemon` (a daemon over the remote shell, module `mod` at `root/m`).
fn copy_dest_with_failing_chown(root: &Path, leg: &str) -> (Option<i32>, Vec<String>, Vec<u8>) {
    let binary = oc_rsync_binary();
    for dir in ["src/sub", "m/dst", "m/alt/sub"] {
        fs::create_dir_all(root.join(dir)).expect("mkdir");
    }
    write_file(&root.join("src/sub/f"), SRC, 0o644, MTIME);
    write_file(&root.join("m/alt/sub/f"), SRC, 0o644, MTIME);
    let shim = root.join("rsh.sh");
    fs::write(&shim, "#!/bin/sh\nshift\nexec sh -c \"$*\"\n").expect("write rsh shim");
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).expect("chmod shim");
    let conf = root.join("d.conf");
    fs::write(
        &conf,
        format!(
            "use chroot = no\n[mod]\npath = {}\nread only = no\n",
            root.join("m").display()
        ),
    )
    .expect("write daemon conf");
    let (src, dst) = (root.join("src"), root.join("m/dst"));
    let alt = format!("--copy-dest={}", root.join("m/alt").display());
    let rsync_path = format!("--rsync-path={}", binary.display());
    let args: Vec<String> = match leg {
        "pull" => vec![
            alt,
            rsync_path,
            format!("localhost:{}/", src.display()),
            format!("{}/", dst.display()),
        ],
        "push" => vec![
            alt,
            rsync_path,
            format!("{}/", src.display()),
            format!("localhost:{}/", dst.display()),
        ],
        _ => vec![
            "--copy-dest=../alt".to_owned(),
            format!("{rsync_path} --config={}", conf.display()),
            format!("{}/", src.display()),
            "localhost::mod/dst/".to_owned(),
        ],
    };
    let output = Command::new(&binary)
        .args(["-rt", "-o", "--super", "--usermap=*:0", "-e"])
        .arg(&shim)
        .args(&args)
        .output()
        .expect("spawn oc-rsync");
    let lines = String::from_utf8_lossy(&output.stdout)
        .lines()
        .chain(String::from_utf8_lossy(&output.stderr).lines())
        .map(str::to_owned)
        .collect();
    let landed = fs::read(root.join("m/dst/sub/f")).unwrap_or_default();
    (output.status.code(), lines, landed)
}

/// WHY: the `--copy-dest` copy runs `finish_transfer()`, whose
/// `set_file_attrs()` prints a failed chown as `FERROR_XFER` on the temp's
/// name and makes the run exit 23 (generator.c:1054-1057, rsync.c:697-699,
/// :965-975). oc recorded the failure without printing it, so the run exited
/// 23 with no line naming the file.
///
/// Measured with 3.5.2 on this fixture (non-root, all three legs): exit 23,
/// the chown lines for `dst/.` and `dst/sub`, then
/// `rsync: [generator] chown "<dst>/sub/.f.XXXXXX" failed: Operation not
/// permitted (1)` (daemon: `"/dst/sub/.f.XXXXXX" (in mod)`), and the copy lands.
#[test]
fn copy_dest_attrs_failure_prints_the_set_file_attrs_line() {
    if running_as_root() {
        eprintln!("skipping: root can chown, so no set_file_attrs line is printed");
        return;
    }
    for leg in ["pull", "push", "daemon"] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(tmp.path()).expect("canonicalize tempdir");
        let (code, lines, landed) = copy_dest_with_failing_chown(&root, leg);
        let prefix = if leg == "daemon" {
            "rsync: [generator] chown \"/dst/sub/.f.".to_owned()
        } else {
            format!(
                "rsync: [generator] chown \"{}/sub/.f.",
                root.join("m/dst").display()
            )
        };
        let suffix = if leg == "daemon" {
            "\" (in mod) failed: Operation not permitted (1)"
        } else {
            "\" failed: Operation not permitted (1)"
        };
        let temp_lines = lines
            .iter()
            .filter(|line| line.starts_with(&prefix) && line.ends_with(suffix))
            .count();
        assert_eq!((code, temp_lines), (Some(23), 1), "{leg}: {lines:#?}");
        assert_eq!(landed, SRC, "{leg}: the copy must land");
    }
}
