//! `--delete` on a push or pull to Windows, with a volume mounted at a folder
//! inside a directory that is deleted.
//!
//! Removing the directory with everything in it takes the mount away without a
//! word: the next copy lands on the volume that holds the folder. On Unix such a
//! folder is busy, `rmdir(2)` fails with `EBUSY`, and the run exits 23.
//!
//! The mount leads to a directory of the test. `--delete` never runs here on
//! anything else, because a fault would delete what is behind the mount.
#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use test_support::transcript::{TRANSCRIPT_C2S_ENV, TRANSCRIPT_S2C_ENV};
use test_support::{Deadlined, oc_rsync_bin, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);

/// `path` with the separators that a remote command line needs.
fn slashed(path: &Path) -> String {
    path.to_str().expect("UTF-8 path").replace('\\', "/")
}

/// Runs a Windows tool and returns what it prints.
fn output(command: &mut Command) -> String {
    let output = command.output().expect("run a Windows tool");
    assert!(output.status.success(), "{command:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Mounts the directory `target` at the new `folder` by the name of its volume,
/// as any user can do it. A mount of a whole volume starts with the same name,
/// and that name is all that the program looks at.
fn mount(folder: &Path, target: &Path) {
    let target = std::path::absolute(target).expect("full path");
    let mut names = target.components();
    let drive = names.next().expect("drive").as_os_str().to_string_lossy();
    names.next();
    let volume = output(Command::new("mountvol").arg(format!(r"{drive}\")).arg("/L"));
    let by_volume = format!("{volume}{}", names.as_path().display());
    // mklink takes a name after `/` for a switch.
    let link: PathBuf = folder.components().collect();
    output(
        Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(link)
            .arg(by_volume),
    );
    assert!(is_mounted(folder), "{folder:?} is a mounted folder");
    assert!(
        folder.join("old").exists(),
        "it leads to the test directory"
    );
}

/// Whether `folder` still holds the name of a volume. The name of an ordinary
/// junction starts with a drive.
fn is_mounted(folder: &Path) -> bool {
    fs::read_link(folder).is_ok_and(|target| target.to_string_lossy().starts_with(r"\\?\Volume{"))
}

/// `src` with one file, and `dest` with extra entries: a mounted folder two
/// levels down and one at the top.
fn fixture() -> (tempfile::TempDir, [PathBuf; 2]) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    for directory in ["src", "outside", "dest/gone/sub", "dest/gone/empty"] {
        fs::create_dir_all(root.join(directory)).expect("create directory");
    }
    for file in ["src/kept", "outside/old", "dest/gone/f", "dest/gone/sub/f"] {
        fs::write(root.join(file), "data").expect("write file");
    }
    let mounts = ["gone/sub/m", "top"].map(|name| root.join("dest").join(name));
    for folder in &mounts {
        mount(folder, &root.join("outside"));
    }
    (temp, mounts)
}

fn copy(root: &Path, pull: bool, options: &[&str]) -> Deadlined {
    let [src, dest] = ["src", "dest"].map(|name| format!("{}/", slashed(&root.join(name))));
    let operands = if std::env::var_os("LOCAL_COPY").is_some() {
        [src, dest]
    } else if pull {
        [format!("host:{src}"), dest]
    } else {
        [src, format!("host:{dest}")]
    };
    let mut command = Command::new(oc_rsync_bin());
    command
        .arg("-r")
        .args(options)
        .arg("-e")
        .arg(slashed(Path::new(env!("CARGO_BIN_EXE_capture-rsh"))))
        .arg(format!("--rsync-path={}", slashed(&oc_rsync_bin())))
        .args(operands)
        .env(TRANSCRIPT_C2S_ENV, root.join("c2s"))
        .env(TRANSCRIPT_S2C_ENV, root.join("s2c"));
    run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
}

#[test]
fn a_folder_mounted_by_hand_in_a_deleted_directory_stays_mounted() {
    let mut wrong = Vec::new();
    for pull in [false, true] {
        for options in [
            &["--delete"][..],
            &["--delete-before"],
            &["--delete-delay"],
            &["--delete-after"],
            &["--delete", "--max-delete=100"],
            &["--delete", "--backup"],
            &["--delete-delay", "--backup"],
        ] {
            let (temp, mounts) = fixture();
            let root = temp.path();
            let row = format!("pull {pull}, {options:?}");

            let finished = copy(root, pull, options);

            let Deadlined::Finished { status, stderr, .. } = finished else {
                panic!("{row}: the transfer stalled");
            };
            let gone = root.join("dest").join("gone");
            let mounted = mounts.iter().all(|folder| is_mounted(folder));
            let stderr = String::from_utf8_lossy(&stderr);
            let reported = ["gone/sub/m", "top"].iter().all(|name| {
                stderr.contains(&format!("({name}) failed: Device or resource busy (16)"))
            });
            let left = ["f", "sub/f", "empty"].map(|name| gone.join(name).exists());
            for (what, right) in [
                ("exit 23", status.code() == Some(23)),
                ("both are still mounted", mounted),
                ("both are reported as busy", reported),
                ("outside is untouched", root.join("outside/old").exists()),
                ("the file is copied", root.join("dest/kept").exists()),
                ("the other entries are deleted", left == [false; 3]),
            ] {
                if !right {
                    wrong.push(format!("{row}: not so: {what}; {status:?}\n{stderr}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
