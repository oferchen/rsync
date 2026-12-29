//! The attributes of a new entry in the backup area, when somebody swaps it for a
//! symlink before they are set.
//!
//! upstream: rsync.c set_file_attrs() - `op_pin`; testsuite
//! `backup-dir-symlink-race`

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use fast_io::test_seams::judge_symlink_owner;
use filetime::FileTime;
use metadata::{MetadataOptions, apply_backup_metadata};
use test_support::file_times::{set_file_mtime, set_symlink_file_times};

const OLD: i64 = 1_000_000_000;

/// Makes `path`, a directory or a file, with `mode` and the time [`OLD`].
fn make(path: &Path, is_dir: bool, mode: u32) {
    if is_dir {
        fs::create_dir(path).expect("mkdir");
    } else {
        fs::write(path, "x").expect("write");
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
    set_file_mtime(path, FileTime::from_unix_time(OLD, 0)).expect("set time");
}

fn mode_and_time(path: &Path) -> (u32, i64) {
    let found = fs::symlink_metadata(path).expect("lstat");
    (found.mode() & 0o7777, found.mtime())
}

fn options() -> MetadataOptions {
    MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
}

/// WHY: a symlink that is given our owner is trusted by every later walk, so the
/// next backups would be written where it leads. One that is ours already, moved
/// onto the name, would pass the attributes on to its target. An ordinary user
/// cannot see an owner change here, but the time and the mode are set by the same
/// step.
#[test]
fn an_entry_that_was_swapped_for_a_symlink_is_left_alone() {
    let foreign = fs::metadata("/").expect("stat").uid() + 4_242;
    for (is_dir, foreign) in [
        (true, Some(foreign)),
        (false, Some(foreign)),
        (true, None),
        (false, None),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let (original, outside, swapped) = (
            temp.path().join("original"),
            temp.path().join("outside"),
            temp.path().join("swapped"),
        );
        make(&original, is_dir, 0o700);
        make(&outside, is_dir, 0o755);
        set_file_mtime(&original, FileTime::from_unix_time(OLD + 500, 0)).expect("set time");
        symlink(&outside, &swapped).expect("symlink");
        let old = FileTime::from_unix_time(OLD, 0);
        set_symlink_file_times(&swapped, old, old).expect("set time");
        let before = (mode_and_time(&swapped), mode_and_time(&outside));

        let _owner = foreign.map(|uid| judge_symlink_owner("swapped", uid));
        let meta = fs::symlink_metadata(&original).expect("lstat");
        apply_backup_metadata(&swapped, &meta, &options()).expect_err("the name is a symlink");

        let after = (mode_and_time(&swapped), mode_and_time(&outside));
        assert_eq!(after, before, "directory: {is_dir}, foreign: {foreign:?}");
    }
}

/// WHY: the backup of a private directory or file must be private too, and keep
/// its time.
#[test]
fn an_entry_of_the_backup_area_gets_mode_and_time() {
    for is_dir in [true, false] {
        let temp = tempfile::tempdir().expect("tempdir");
        let (original, backup) = (temp.path().join("original"), temp.path().join("backup"));
        make(&original, is_dir, 0o700);
        make(&backup, is_dir, 0o755);
        set_file_mtime(&original, FileTime::from_unix_time(OLD + 500, 0)).expect("set time");

        let meta = fs::symlink_metadata(&original).expect("lstat");
        apply_backup_metadata(&backup, &meta, &options()).expect("apply");

        assert_eq!(
            mode_and_time(&backup),
            (0o700, OLD + 500),
            "directory: {is_dir}"
        );
    }
}
