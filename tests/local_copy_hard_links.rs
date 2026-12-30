//! `-H` on a local copy: names that are one file in the source are one file in
//! the copy, whichever way the first name is written.
//!
//! Each way records the first name by itself. One that does not leaves separate
//! files behind, with exit 0. Windows needs the path for it, because the file
//! number is not part of the metadata there.

use std::fs;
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
            let file = root.join(name);
            fs::write(&file, data).expect("write old file");
            let year_2001 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            fs::File::options()
                .write(true)
                .open(&file)
                .and_then(|file| file.set_modified(year_2001))
                .expect("backdate old file");
        }
        if matches!(self, Self::OneFile) {
            for name in &NAMES[1..] {
                fs::hard_link(root.join(NAMES[0]), root.join(name)).expect("link old file");
            }
        }
    }
}

/// Volume and file number: equal for two names of one file.
fn identity(path: &Path) -> (u64, u64) {
    let found = fast_io::same_fs::file_identity(path).expect("file identity");
    (found.volume_id, found.file_index)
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
            let names = NAMES.map(|name| root.join("dest").join(name));
            let stale: Vec<_> = names
                .iter()
                .filter(|name| fs::read(name).expect("read copy") != NEW)
                .filter_map(|name| name.file_name())
                .collect();
            let first = identity(&names[0]);
            let one = names.iter().all(|name| identity(name) == first);
            if !(status.success() && one && stale.is_empty()) {
                let stderr = String::from_utf8_lossy(&stderr);
                wrong.push(format!(
                    "{old:?}, {option}: one file {one}, old data in {stale:?}, {status}\n{stderr}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
