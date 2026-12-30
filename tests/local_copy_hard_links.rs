//! `-H` on a local copy: names that are one file in the source are one file in
//! the copy, whichever way the first name is written.
//!
//! Each way records the first name by itself. One that does not leaves separate
//! files behind, with exit 0. Windows needs the path for it, because the file
//! number is not part of the metadata there.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use test_support::{Deadlined, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);

const NEW: &[u8] = b"new contents";
const NAMES: [&str; 3] = ["a", "b", "c"];

/// What the destination holds under the three names before the copy.
#[derive(Clone, Copy, Debug)]
enum Old {
    Nothing,
    /// Files of their own, shorter than the source.
    Shorter,
    /// Files of their own with the size of the source, so only the time tells.
    SameSize,
    /// One file under all three names.
    OneFile,
}

impl Old {
    fn write(self, root: &Path) {
        let files: &[&str] = match self {
            Self::Nothing => &[],
            Self::Shorter | Self::SameSize => &NAMES,
            Self::OneFile => &NAMES[..1],
        };
        for name in files {
            let mut data = format!("old {name}").into_bytes();
            if matches!(self, Self::SameSize) {
                data.resize(NEW.len(), b'.');
            }
            write_dated(&root.join(name), &data, 1_000_000_000);
        }
        if matches!(self, Self::OneFile) {
            for name in &NAMES[1..] {
                fs::hard_link(root.join(NAMES[0]), root.join(name)).expect("link old file");
            }
        }
    }
}

/// Writes a file with a time given in seconds since 1970.
fn write_dated(path: &Path, data: &[u8], seconds: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    let mut file = fs::File::create(path).expect("create file");
    file.write_all(data).expect("write file");
    file.set_modified(time).expect("set the time");
}

/// Whether all `names` in `directory` exist and are one file.
fn are_one_file(directory: &Path, names: &[&str]) -> bool {
    let identities: Option<Vec<_>> = names
        .iter()
        .map(|name| fast_io::same_fs::file_identity(&directory.join(name)))
        .map(|found| found.map(|found| (found.volume_id, found.file_index)))
        .collect();
    identities.is_some_and(|found| found.windows(2).all(|pair| pair[0] == pair[1]))
}

/// The `names` in `directory` that do not hold the new data, each with what is
/// there instead. A missing file is one of the results, so every row is run.
fn not_copied(directory: &Path, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .filter_map(|name| match fs::read(directory.join(name)) {
            Ok(data) if data == NEW => None,
            Ok(data) => Some(format!("{name}: {}", String::from_utf8_lossy(&data))),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(format!("{name}: missing")),
            Err(error) => Some(format!("{name}: {error}")),
        })
        .collect()
}

/// The contents are checked for each name: a name that is linked to the replaced
/// file keeps old data, and nothing reports it.
#[test]
fn the_names_of_one_file_stay_together() {
    let mut wrong = Vec::new();
    for old in [Old::Nothing, Old::Shorter, Old::SameSize, Old::OneFile] {
        for option in [
            "--times",
            "--inplace",
            "--delay-updates",
            "--no-whole-file",
            "--sparse",
            "--checksum",
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            for directory in ["src", "dest"] {
                fs::create_dir(root.join(directory)).expect("create directory");
            }
            fs::write(root.join("src/a"), NEW).expect("write source");
            for name in &NAMES[1..] {
                fs::hard_link(root.join("src/a"), root.join("src").join(name)).expect("hard link");
            }
            old.write(&root.join("dest"));
            let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
            command.current_dir(root);
            command.args(["-rtH", option, "src/", "dest/"]);

            let finished = run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync");

            let Deadlined::Finished { status, stderr, .. } = finished else {
                panic!("the copy stalled: {command:?}");
            };
            let one = are_one_file(&root.join("dest"), &NAMES);
            let not_copied = not_copied(&root.join("dest"), &NAMES);
            println!("row | {old:?} | {option} | one file {one} | not copied {not_copied:?} | {status}");
            if !(status.success() && one && not_copied.is_empty()) {
                let stderr = String::from_utf8_lossy(&stderr);
                wrong.push(format!(
                    "{old:?}, {option}: one file {one}, not copied {not_copied:?}, \
                     {status}\n{stderr}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A name whose own data is kept is taken out of its group: it stays as it is,
/// and the other names are one file with the new data. Linked to the kept file
/// they would hold its old data, with exit 0.
///
/// Not on Unix yet, where a local copy still links them to the kept file (#9286).
///
/// upstream: generator.c recv_generator() calls handle_skipped_hlink() for
/// `--ignore-existing` and `--update`
#[cfg(windows)]
#[test]
fn a_kept_name_leaves_its_group() {
    let mut wrong = Vec::new();
    for option in ["--ignore-existing", "--update"] {
        for kept in NAMES {
            let temp = tempfile::tempdir().expect("tempdir");
            let root = temp.path();
            for directory in ["src", "dest"] {
                fs::create_dir(root.join(directory)).expect("create directory");
            }
            // Older than the kept file, for `--update`.
            write_dated(&root.join("src/a"), NEW, 1_000_000_000);
            for name in &NAMES[1..] {
                fs::hard_link(root.join("src/a"), root.join("src").join(name)).expect("hard link");
            }
            write_dated(&root.join("dest").join(kept), b"mine", 1_100_000_000);
            let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
            command.current_dir(root);
            command.args(["-rtH", option, "src/", "dest/"]);

            let finished = run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync");

            let Deadlined::Finished { status, stderr, .. } = finished else {
                panic!("the copy stalled: {command:?}");
            };
            let dest = root.join("dest");
            let others: Vec<_> = NAMES.into_iter().filter(|name| *name != kept).collect();
            let is_kept = fs::read(dest.join(kept)).is_ok_and(|data| data == b"mine");
            let one = are_one_file(&dest, &others);
            let not_copied = not_copied(&dest, &others);
            println!(
                "row | {kept} exists | {option} | kept {is_kept} | others one file {one} | not copied {not_copied:?} | {status}"
            );
            if !(status.success() && is_kept && one && not_copied.is_empty()) {
                let stderr = String::from_utf8_lossy(&stderr);
                wrong.push(format!(
                    "{option}, {kept} exists: kept {is_kept}, others one file {one}, \
                     not copied {not_copied:?}, {status}\n{stderr}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
