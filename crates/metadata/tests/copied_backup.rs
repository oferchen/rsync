//! The step that finishes the copy of an old entry in the backup area.
//!
//! upstream: rsync 3.5.3 backup.c `make_backup_inner()`, rsync.c `set_file_attrs()`

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::sync::Arc;

use filetime::FileTime;
use metadata::{ChmodModifiers, DestinationRoot, MetadataOptions, apply_backup_metadata};
use test_support::file_times::{set_file_mtime, set_symlink_file_times};

/// WHY: the copy is private until this step, so a step that is refused would keep
/// others from reading the backup. The backup was created by the ownership walk,
/// which follows a symlink of the user in `--backup-dir` and accepts `..`; its
/// attributes have to reach the same place. A file that its owner cannot read is
/// not opened and is changed by its name, and so is a symlink.
///
/// upstream: rsync 3.5.3 backup.c `make_backup()` - one `operator_path_resolve`
/// around the creation and `set_file_attrs()`
#[test]
fn a_copied_backup_gets_mode_and_time_wherever_it_lies() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = temp.path().canonicalize().expect("canonicalize");
    fs::create_dir_all(base.join("real/dst/bak")).expect("destination");
    fs::create_dir(base.join("real/out")).expect("outer backup area");
    symlink("real", base.join("link")).expect("symlink");
    let dst = base.join("link/dst");
    symlink("../out", dst.join("leads")).expect("symlinked backup area");
    symlink("target", dst.join("l")).expect("old symlink");
    let transfer = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(true)
        .with_destination_root(Some(Arc::new(DestinationRoot::new(dst.clone()))));
    let time = FileTime::from_unix_time(1_000_000_000, 0);
    set_symlink_file_times(dst.join("l"), time, time).expect("set time");

    for area in ["bak", "../out", "leads"] {
        for old_mode in [0o4751, 0o044] {
            let (old, backup) = (dst.join("f"), dst.join(area).join("f"));
            for (path, mode) in [(&old, old_mode), (&backup, old_mode & 0o700)] {
                fs::write(path, "old").expect("write");
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
            }
            set_file_mtime(&old, time).expect("set time");
            let meta = fs::symlink_metadata(&old).expect("lstat");

            apply_backup_metadata(&backup, &meta, &transfer.clone().for_backup())
                .unwrap_or_else(|error| panic!("{area}, mode {old_mode:o}: {error}"));

            let found = fs::symlink_metadata(&backup).expect("lstat");
            assert_eq!(found.mode() & 0o7777, old_mode, "{area}");
            assert_eq!(found.mtime(), time.unix_seconds(), "{area}");
            fs::remove_file(&old).expect("remove");
            fs::remove_file(&backup).expect("remove");
        }

        let backup = dst.join(area).join("l");
        symlink("target", &backup).expect("backup of the symlink");
        let meta = fs::symlink_metadata(dst.join("l")).expect("lstat");
        apply_backup_metadata(&backup, &meta, &transfer.clone().for_backup())
            .unwrap_or_else(|error| panic!("symlink in {area}: {error}"));
        let found = fs::symlink_metadata(&backup).expect("lstat");
        assert_eq!(found.mtime(), time.unix_seconds(), "symlink in {area}");
        fs::remove_file(&backup).expect("remove");
    }
}

/// WHY: `--chmod` is for the files that are sent. `--chmod=a+rw` must not open the
/// backup of a private file to everybody. What the administrator of a daemon sets
/// for the files below the module holds for a backup too.
#[test]
fn only_the_modules_chmod_changes_a_copied_backup() {
    let parse = |spec| Some(ChmodModifiers::parse(spec).expect("a valid mode"));
    for perms in [false, true] {
        for (incoming, expected) in [(None, 0o640), (parse("g-r"), 0o600)] {
            let temp = tempfile::tempdir().expect("tempdir");
            let backup = temp.path().join("f~");
            fs::write(&backup, "old").expect("write");
            fs::set_permissions(&backup, fs::Permissions::from_mode(0o640)).expect("chmod");
            let old = fs::metadata(&backup).expect("stat");
            let transfer = MetadataOptions::new()
                .preserve_permissions(perms)
                .with_chmod(parse("a+rw"))
                .with_incoming_chmod(incoming);

            apply_backup_metadata(&backup, &old, &transfer.for_backup()).expect("apply");

            let mode = fs::metadata(&backup).expect("stat").permissions().mode();
            assert_eq!(mode & 0o7777, expected, "perms: {perms}");
        }
    }
}
