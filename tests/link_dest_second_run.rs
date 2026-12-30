//! A second local copy with `--link-dest`, when nothing has changed.
//!
//! Each file of the destination is a hard link to its file in the basis
//! directory already. Linking it again needs the name removed first, so the file
//! is missing for a moment, and a run of many files spends its time on that.
//! rsync leaves such a file alone. Only a separate file gives way to a link.
//!
//! upstream: generator.c try_dests_reg() - with an existing destination and
//! `--link-dest`, the same device and inode as the exact match return -1

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use filetime::FileTime;
use tempfile::TempDir;
use test_support::file_times::set_file_mtime;
use test_support::{Deadlined, run_deadlined};

const BUDGET: Duration = Duration::from_secs(120);

/// The time of every source file, long past, so that no time matches by chance.
const SOURCE_TIME: i64 = 1_100_000_000;

/// Runs oc-rsync in `root` and returns what it prints, with `/` in every name.
fn copy(root: &Path, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_oc-rsync"));
    command.current_dir(root).args(args);
    let Deadlined::Finished {
        status,
        stdout,
        stderr,
        ..
    } = run_deadlined(&mut command, BUDGET).expect("spawn oc-rsync")
    else {
        panic!("the copy stalled: {command:?}");
    };
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(status.success(), "{command:?}: {status:?}\n{stderr}");
    String::from_utf8_lossy(&stdout).replace('\\', "/")
}

fn write(root: &Path, name: &str, contents: &str, time: i64) {
    let path = root.join(name);
    fs::write(&path, contents).expect("write file");
    set_file_mtime(&path, FileTime::from_unix_time(time, 0)).expect("set time");
}

/// A source directory with `files`, all with the same contents and time.
fn source(files: &[&str]) -> TempDir {
    let temp = tempfile::tempdir().expect("tempdir");
    fs::create_dir(temp.path().join("src")).expect("create source");
    for file in files {
        write(temp.path(), &format!("src/{file}"), "data", SOURCE_TIME);
    }
    temp
}

/// Volume and file number: equal for two names of one file.
fn identity(path: &Path) -> (u64, u64) {
    let found = fast_io::same_fs::file_identity(path).expect("file identity");
    (found.volume_id, found.file_index)
}

/// The row of `name`, without what follows the name.
fn row_of(rows: &str, name: &str) -> String {
    rows.lines()
        .find(|line| line.split(' ').next_back() == Some(name))
        .unwrap_or_else(|| panic!("no row for {name}:\n{rows}"))
        .to_owned()
}

#[test]
fn a_file_that_is_linked_to_the_basis_is_left_alone() {
    let temp = source(&["linked", "own", "old", "data"]);
    let root = temp.path();
    copy(root, &["-rt", "src/", "basis/"]);
    let link_dest = "--link-dest=../basis";
    copy(root, &["-rt", link_dest, "src/", "dest/"]);
    let [basis, dest] = ["basis", "dest"].map(|name| root.join(name));
    assert_eq!(
        identity(&dest.join("linked")),
        identity(&basis.join("linked"))
    );
    for (name, contents, time) in [
        ("own", "data", SOURCE_TIME),
        ("old", "data", SOURCE_TIME + 1000),
        ("data", "other data", SOURCE_TIME),
    ] {
        fs::remove_file(dest.join(name)).expect("remove the link");
        write(&dest, name, contents, time);
    }
    #[cfg(unix)]
    let changed = change_time(&dest.join("linked"));

    let rows = copy(root, &["-rtii", link_dest, "src/", "dest/"]);

    // A new link to the same file would change its status time.
    #[cfg(unix)]
    assert_eq!(change_time(&dest.join("linked")), changed);
    assert_eq!(row_of(&rows, "linked"), ".f          linked");
    for name in ["own", "old", "data"] {
        assert_eq!(row_of(&rows, name), format!("hf          {name}"));
    }
    for name in ["linked", "own", "old", "data"] {
        let [basis, dest] = [&basis, &dest].map(|directory| directory.join(name));
        assert_eq!(identity(&dest), identity(&basis), "{name}");
        assert_eq!(fs::read(&dest).expect("read"), b"data", "{name}");
    }
}

#[cfg(unix)]
fn change_time(path: &Path) -> (i64, i64) {
    use std::os::unix::fs::MetadataExt;
    let found = fs::symlink_metadata(path).expect("stat");
    (found.ctime(), found.ctime_nsec())
}

/// The notice names the file only, and no link.
#[test]
fn a_file_that_is_linked_to_the_basis_is_up_to_date() {
    let temp = source(&["f"]);
    let root = temp.path();
    copy(root, &["-rt", "src/", "basis/"]);
    let args = ["-rtvv", "--link-dest=../basis", "src/", "dest/"];
    copy(root, &args);

    let printed = copy(root, &args);

    let up_to_date = printed.lines().any(|line| line == "f is uptodate");
    assert!(up_to_date, "{printed}");
    assert!(!printed.contains("=>"), "{printed}");
}

/// With `-H` the first name of a group is the file of the basis, and the second
/// is reported as a link of the first.
#[test]
fn a_group_that_is_linked_to_the_basis_is_left_alone() {
    let temp = source(&["a"]);
    let root = temp.path();
    fs::hard_link(root.join("src/a"), root.join("src/b")).expect("hard link");
    copy(root, &["-rtH", "src/", "basis/"]);
    let args = ["-rtHii", "--link-dest=../basis", "src/", "dest/"];
    copy(root, &args);

    let rows = copy(root, &args);

    assert_eq!(row_of(&rows, "a"), ".f          a");
    assert_eq!(row_of(&rows, "b"), "hf          b");
    let first = identity(&root.join("dest/a"));
    assert_eq!(first, identity(&root.join("dest/b")));
    assert_eq!(first, identity(&root.join("basis/a")));
}

/// upstream: generator.c recv_generator() - a symlink or FIFO that stands and
/// matches never reaches try_dests_non()
#[cfg(unix)]
#[test]
fn a_symlink_or_fifo_that_stands_is_left_alone() {
    let temp = source(&[]);
    let root = temp.path();
    std::os::unix::fs::symlink("target", root.join("src/link")).expect("symlink");
    let mode = nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR;
    nix::unistd::mkfifo(&root.join("src/fifo"), mode).expect("mkfifo");
    copy(root, &["-rlt", "--specials", "src/", "basis/"]);
    let args = [
        "-rltii",
        "--specials",
        "--link-dest=../basis",
        "src/",
        "dest/",
    ];
    copy(root, &args);
    let entries = ["link", "fifo"].map(|name| root.join("dest").join(name));
    let before = entries.each_ref().map(|entry| identity(entry));

    let rows = copy(root, &args);

    assert_eq!(entries.each_ref().map(|entry| identity(entry)), before);
    assert!(rows.contains(".L          link -> target\n"), "{rows}");
    assert!(rows.contains(".S          fifo\n"), "{rows}");
}
