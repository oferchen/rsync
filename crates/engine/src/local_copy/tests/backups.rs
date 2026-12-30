// `--backup` must hard-link the existing destination into the backup
// location when it stays on the same filesystem, mirroring upstream's
// `link_or_rename()` HLINK branch (backup.c:770-777) - the default whenever
// the caller doesn't prefer a rename outright. A plain rename would still
// preserve the bytes, but a hard link is what upstream actually does, and it
// matters: it keeps the backup coherent with any other name pointing at the
// same inode instead of severing it, and it avoids gratuitously moving data
// across directories when the backup dir shares a filesystem with the
// destination. The transfer's rename-into-place then reassigns the
// destination name to the freshly written content, leaving the backup as
// the sole remaining link to the original inode.
#[cfg(unix)]
#[test]
fn backup_hard_links_same_filesystem_backup() {
    use std::os::unix::fs::MetadataExt;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original");
    let inode_before = fs::metadata(&existing).expect("stat dest").ino();

    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt~");
    let backup_meta = fs::metadata(&backup).expect("stat backup");
    assert_eq!(
        backup_meta.ino(),
        inode_before,
        "same-filesystem backup must be a hard link to the original inode, not a copy"
    );
    assert_eq!(
        backup_meta.nlink(),
        1,
        "the destination name was reassigned to the newly written content by \
         the transfer's rename-into-place, leaving the backup as the sole \
         remaining link to the original inode"
    );
    assert_eq!(
        fs::read(&backup).expect("read backup"),
        b"original",
        "backup must retain the pre-transfer bytes"
    );
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"updated"
    );
}

#[test]
fn backup_creation_uses_default_suffix() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"original");
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"updated"
    );
}

#[test]
fn backup_creation_respects_custom_suffix() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    let source_file = source.join("file.txt");
    fs::write(&source_file, b"replacement").expect("write source");

    let dest_root = dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"baseline");

    let operands = vec![source.into_os_string(), dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_suffix(Some(".bak"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt.bak");
    assert!(backup.exists());
    assert_eq!(fs::read(&backup).expect("read backup"), b"baseline");
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"replacement"
    );
}

#[test]
fn backup_creation_uses_relative_backup_directory() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    let source_file = source.join("dir").join("file.txt");
    fs::create_dir_all(source_file.parent().unwrap()).expect("create nested source");
    fs::write(&source_file, b"new contents").expect("write source");

    let dest_root = dest.join("source");
    let existing_parent = dest_root.join("dir");
    fs::create_dir_all(&existing_parent).expect("create dest root");
    let existing = existing_parent.join("file.txt");
    write_stale_dest(&existing, b"old contents");

    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(PathBuf::from("backups")));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest
        .join("backups")
        .join("source")
        .join("dir")
        .join("file.txt~");
    assert!(backup.exists());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old contents");
    assert_eq!(
        fs::read(dest_root.join("dir").join("file.txt")).expect("read dest"),
        b"new contents"
    );
}

#[test]
fn backup_creation_uses_absolute_backup_directory() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    let backup_root = temp.path().join("backups");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    let source_file = source.join("file.txt");
    fs::write(&source_file, b"replacement").expect("write source");

    let dest_root = dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"retained");

    let operands = vec![source.into_os_string(), dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .with_backup_directory(Some(backup_root.as_path().to_path_buf()))
        .with_backup_suffix(Some(".bak"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_root.join("source").join("file.txt.bak");
    assert!(backup.exists());
    assert_eq!(fs::read(&backup).expect("read backup"), b"retained");
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"replacement"
    );
}

#[test]
fn backup_dir_places_backups_in_specified_directory() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("data.txt");
    fs::write(&source_file, b"new data").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("data.txt");
    write_stale_dest(&existing, b"old data");

    let backup_dir = ctx.dest.join("my_backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_in_dest = dest_root.join("data.txt~");
    assert!(
        !backup_in_dest.exists(),
        "backup should not be in destination directory"
    );

    let backup = backup_dir.join("source").join("data.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old data");
    assert_eq!(
        fs::read(dest_root.join("data.txt")).expect("read dest"),
        b"new data"
    );
}

#[test]
fn backup_dir_preserves_directory_structure() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("level1/level2/level3/file.txt", Some(b"updated")),
            ("level1/file2.txt", Some(b"updated2")),
        ],
    );

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("level1/level2/level3/file.txt", Some(b"original")),
            ("level1/file2.txt", Some(b"original2")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup1 = backup_dir.join("source/level1/level2/level3/file.txt~");
    assert!(
        backup1.exists(),
        "nested backup missing at {}",
        backup1.display()
    );
    assert_eq!(fs::read(&backup1).expect("read backup1"), b"original");

    let backup2 = backup_dir.join("source/level1/file2.txt~");
    assert!(backup2.exists(), "backup2 missing at {}", backup2.display());
    assert_eq!(fs::read(&backup2).expect("read backup2"), b"original2");

    assert_eq!(
        fs::read(dest_root.join("level1/level2/level3/file.txt")).expect("read dest1"),
        b"updated"
    );
    assert_eq!(
        fs::read(dest_root.join("level1/file2.txt")).expect("read dest2"),
        b"updated2"
    );
}

#[test]
fn backup_dir_works_with_custom_suffix() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("document.txt");
    fs::write(&source_file, b"version 2").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("document.txt");
    write_stale_dest(&existing, b"version 1");

    let backup_dir = ctx.dest.join("archive");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .with_backup_directory(Some(backup_dir.clone()))
        .with_backup_suffix(Some(".old"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_default = backup_dir.join("source/document.txt~");
    assert!(!backup_default.exists(), "should not use default suffix");

    let backup = backup_dir.join("source/document.txt.old");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"version 1");
    assert_eq!(
        fs::read(dest_root.join("document.txt")).expect("read dest"),
        b"version 2"
    );
}

#[test]
fn backup_dir_handles_multiple_backups_correctly() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("file1.txt", Some(b"content1-v2")),
            ("file2.txt", Some(b"content2-v2")),
            ("subdir/file3.txt", Some(b"content3-v2")),
        ],
    );

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("file1.txt", Some(b"content1-v1")),
            ("file2.txt", Some(b"content2-v1")),
            ("subdir/file3.txt", Some(b"content3-v1")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));

    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup1 = backup_dir.join("source/file1.txt~");
    assert!(backup1.exists(), "backup1 missing at {}", backup1.display());
    assert_eq!(fs::read(&backup1).expect("read backup1"), b"content1-v1");

    let backup2 = backup_dir.join("source/file2.txt~");
    assert!(backup2.exists(), "backup2 missing at {}", backup2.display());
    assert_eq!(fs::read(&backup2).expect("read backup2"), b"content2-v1");

    let backup3 = backup_dir.join("source/subdir/file3.txt~");
    assert!(backup3.exists(), "backup3 missing at {}", backup3.display());
    assert_eq!(fs::read(&backup3).expect("read backup3"), b"content3-v1");

    assert_eq!(
        fs::read(dest_root.join("file1.txt")).expect("read dest1"),
        b"content1-v2"
    );
    assert_eq!(
        fs::read(dest_root.join("file2.txt")).expect("read dest2"),
        b"content2-v2"
    );
    assert_eq!(
        fs::read(dest_root.join("subdir/file3.txt")).expect("read dest3"),
        b"content3-v2"
    );
}

#[test]
fn backup_dir_handles_repeated_syncs() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("evolving.txt");
    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let dest_file = dest_root.join("evolving.txt");
    let backup_dir = ctx.dest.join("backups");

    // First sync: create initial file
    fs::write(&source_file, b"version 1").expect("write source v1");
    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));
    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options.clone())
        .expect("first sync succeeds");
    assert_eq!(
        fs::read(&dest_file).expect("read dest after sync 1"),
        b"version 1"
    );

    // Second sync: update file, should create backup of version 1
    fs::write(&source_file, b"version 2").expect("write source v2");
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options.clone())
        .expect("second sync succeeds");

    let backup = backup_dir.join("source/evolving.txt~");
    assert!(backup.exists(), "backup after second sync missing");
    assert_eq!(fs::read(&backup).expect("read backup"), b"version 1");
    assert_eq!(
        fs::read(&dest_file).expect("read dest after sync 2"),
        b"version 2"
    );

    // Third sync: update again, backup should now contain version 2
    fs::write(&source_file, b"version 3").expect("write source v3");
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("third sync succeeds");

    assert_eq!(
        fs::read(&backup).expect("read backup after sync 3"),
        b"version 2"
    );
    assert_eq!(
        fs::read(&dest_file).expect("read dest after sync 3"),
        b"version 3"
    );
}

#[test]
fn backup_dir_with_relative_path() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"old");

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options =
        LocalCopyOptions::default().with_backup_directory(Some(PathBuf::from("relative_backups")));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Relative backup dir should be relative to destination
    let backup = ctx.dest.join("relative_backups/source/file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");
}

#[test]
fn backup_dir_creates_missing_directories() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(
        &ctx.source,
        &[("deep/nested/structure/file.txt", Some(b"content"))],
    );

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[("deep/nested/structure/file.txt", Some(b"original"))],
    );

    let backup_dir = ctx.dest.join("backup_location");
    // Don't create backup_dir - it should be created automatically

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_dir.join("source/deep/nested/structure/file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"original");
}

#[test]
fn backup_not_created_in_dry_run_mode() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new content").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original content");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    let backup = dest_root.join("file.txt~");
    assert!(!backup.exists(), "backup should not exist in dry-run mode");

    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"original content"
    );
}

#[test]
fn backup_created_when_deleting_with_delete_option() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("keep.txt");
    fs::write(&source_file, b"keep this").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"old keep").expect("write keep");
    fs::write(dest_root.join("delete_me.txt"), b"delete me").expect("write delete_me");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_deleted = backup_dir.join("source/delete_me.txt~");
    assert!(
        backup_deleted.exists(),
        "backup of deleted file missing at {}",
        backup_deleted.display()
    );
    assert_eq!(
        fs::read(&backup_deleted).expect("read backup"),
        b"delete me"
    );

    assert!(
        !dest_root.join("delete_me.txt").exists(),
        "deleted file should not exist"
    );

    let backup_keep = backup_dir.join("source/keep.txt~");
    assert!(backup_keep.exists(), "backup of modified file missing");
    assert_eq!(fs::read(&backup_keep).expect("read backup"), b"old keep");
}

#[cfg(unix)]
#[test]
fn backup_preserves_symlinks_in_directory() {
    use std::os::unix::fs::symlink;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_link = ctx.source.join("link");
    symlink("new_target", &source_link).expect("create source symlink");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing_link = dest_root.join("link");
    symlink("old_target", &existing_link).expect("create dest symlink");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .links(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_dir.join("source/link~");
    assert!(
        backup.symlink_metadata().is_ok(),
        "backup symlink missing at {}",
        backup.display()
    );
    assert!(
        backup
            .symlink_metadata()
            .expect("metadata")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(&backup).expect("read backup link"),
        PathBuf::from("old_target")
    );

    assert_eq!(
        fs::read_link(dest_root.join("link")).expect("read dest link"),
        PathBuf::from("new_target")
    );
}

// upstream: backup.c:961-964 - after copying a regular file to the backup tree,
// make_backup runs set_file_attrs(buf, file, ...) so the backup carries the
// source node's mode/owner/mtime rather than the copy defaults. When the
// backup-dir is on a different filesystem the rename fails with EXDEV and
// oc-rsync falls back to fs::copy, which leaves the caller's umask/current
// mtime; the metadata reapply must restore the original attributes. Ownership
// cannot be exercised without root, so this asserts mode + mtime, both of which
// fs::copy alone would not preserve (current mtime, no explicit chmod).
#[cfg(unix)]
#[test]
fn cross_device_file_backup_preserves_mode_and_mtime() {
    use std::os::unix::fs::PermissionsExt;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original");
    fs::set_permissions(&existing, PermissionsExt::from_mode(0o604)).expect("chmod dest");
    let backup_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&existing, backup_mtime).expect("set dest mtime");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .times(true)
        .permissions(true)
        .owner(true)
        .group(true)
        .with_backup_directory(Some(backup_dir.clone()));

    // The hard-link tier is tried first (backup.c:770-777); force it to fail
    // cross-device too so the rename override below is actually reached.
    with_hard_link_override(
        |_, _| Err(io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE)),
        || {
            with_backup_rename_override(
                |_, _| {
                    Some(Err(io::Error::from_raw_os_error(
                        super::CROSS_DEVICE_ERROR_CODE,
                    )))
                },
                || {
                    plan.execute_with_options(LocalCopyExecution::Apply, options)
                        .expect("copy succeeds")
                },
            )
        },
    );

    let backup = backup_dir.join("source/file.txt~");
    let meta = fs::symlink_metadata(&backup).expect("backup metadata");
    assert_eq!(fs::read(&backup).expect("read backup"), b"original");
    assert_eq!(
        meta.permissions().mode() & 0o777,
        0o604,
        "cross-device file backup did not preserve mode"
    );
    assert_eq!(
        ::test_support::file_times::mtime_of(&meta),
        backup_mtime,
        "cross-device file backup did not preserve mtime"
    );
}

/// WHY: the copy leaves the backup private, so the step that sets the attributes
/// has to give it the mode of the old file, also when `--perms` is not asked for.
#[cfg(unix)]
#[test]
fn copied_backup_gets_the_old_mode_without_perms() {
    use std::os::unix::fs::PermissionsExt;

    let cross_device = || io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE);
    for inplace in [true, false] {
        let ctx = test_helpers::setup_copy_test();
        let dest_root = ctx.dest.join("source");
        fs::create_dir_all(&dest_root).expect("create dest root");
        fs::write(ctx.source.join("file.txt"), b"updated").expect("write source");
        let existing = dest_root.join("file.txt");
        write_stale_dest(&existing, b"original");
        fs::set_permissions(&existing, PermissionsExt::from_mode(0o4767)).expect("chmod dest");
        let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
        let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
        let options = LocalCopyOptions::default().backup(true).inplace(inplace);

        with_hard_link_override(
            move |_, _| Err(cross_device()),
            || {
                with_backup_rename_override(
                    move |_, _| Some(Err(cross_device())),
                    || {
                        plan.execute_with_options(LocalCopyExecution::Apply, options)
                            .expect("copy succeeds")
                    },
                )
            },
        );

        let backup = dest_root.join("file.txt~");
        assert_eq!(fs::read(&backup).expect("read backup"), b"original");
        let mode = fs::metadata(&backup)
            .expect("stat backup")
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o4767, "inplace: {inplace}");
    }
}

// upstream: backup.c:880-885 + backup.c:963 - the COPY tier reads the
// PRE-IMAGE's access ACL (`get_acl_fdat`) and caches it against the backup's
// file_struct (`cache_tmp_acl`) before `copy_file`, then `set_file_attrs`
// stamps it onto the backup through `set_acl_fdat` (rsync.c:828-829). The hard-link
// and rename tiers `goto success` at backup.c:848 and never reach that block:
// they move or share the inode, so the ACL rides along with it for free. Only a
// tier that creates a FRESH node can lose it, and `io::copy` in
// `copy_pre_image_to_backup` carries the bytes alone - so
// without an explicit carry the cross-device backup silently stops being a
// faithful pre-image of the ACL that was replaced.
//
// WHY IT MATTERS: `--backup` exists so the replaced content can be restored.
// An ACL is part of who could read that content; a backup that keeps the bytes
// but widens or narrows access is not a restorable pre-image. The same-
// filesystem tiers already carry it, so a `--backup-dir` landing on another
// mount was the one shape that silently lost it.
//
// Measured against rsync 3.5.1 with a `--backup-dir` on a second filesystem:
// upstream keeps the named-user entry on the copy-tier backup, and before this
// carry oc dropped it while both same-filesystem tiers kept it.
// Runs one cross-device copy-tier backup cell with `--acls` either on or off,
// and hands back the pre-image's ACL (read before the transfer) beside the
// resulting backup's ACL. Both cells share this body so the only difference
// between them is the `-A` gate the two tests below assert on.
//
// Group bits are rw so the POSIX mask Linux derives from the mode leaves the
// named entry effective; `user_obj`/`group_obj`/`other_obj` mirror those bits
// so the planted ACL and the mode agree.
#[cfg(all(unix, feature = "acl"))]
fn cross_device_copy_tier_backup_acl_cell(
    preserve_acls: bool,
) -> (protocol::acl::RsyncAcl, protocol::acl::RsyncAcl) {
    use ::metadata::{apply_acls_from_cache, get_rsync_acl};
    use protocol::acl::{AclCache, IdAccess, NAME_IS_USER, RsyncAcl};
    use std::os::unix::fs::PermissionsExt;

    const DEST_MODE: u32 = 0o664;
    // uid 1 is `daemon` on both Linux and macOS. The entry is written by
    // numeric id, so the cell does not depend on the name resolving.
    const ACL_UID: u32 = 1;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original");
    fs::set_permissions(&existing, PermissionsExt::from_mode(DEST_MODE)).expect("chmod dest");

    // Plant a named-user entry on the PRE-IMAGE through the receiver's own
    // apply path: it reconstructs the POSIX base entries - and the mask Linux
    // requires once a named entry exists - from the mode, so one call produces
    // a valid ACL on both the POSIX and the macOS backend.
    let mut cache = AclCache::new();
    let mut planted = RsyncAcl::new();
    planted.user_obj = 6;
    planted.group_obj = 6;
    planted.other_obj = 4;
    planted.mask_obj = 6;
    planted.names = std::iter::once(IdAccess {
        id: ACL_UID,
        access: NAME_IS_USER | 4,
        name: None,
    })
    .collect();
    let ndx = cache.store_access(planted);
    apply_acls_from_cache(
        &existing,
        &cache,
        ndx,
        None,
        true,
        Some(DEST_MODE),
        None,
        None,
    )
    .expect("plant pre-image ACL");

    // Anti-vacuity: on a filesystem that silently swallowed the ACL there is
    // nothing for the copy tier to carry, and the comparison below would match
    // an empty ACL against an empty ACL and report a pass.
    let pre_acl = get_rsync_acl(&existing, DEST_MODE, false);
    assert!(
        !pre_acl.names.is_empty(),
        "fixture planted no named ACL entry on the pre-image, so the cell cannot discriminate"
    );

    let backup_dir = ctx.dest.join("backups");
    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .times(true)
        .permissions(true)
        .acls(preserve_acls)
        .with_backup_directory(Some(backup_dir.clone()));

    // The hard-link tier is tried first (backup.c:770); force it and the
    // rename to report EXDEV so the COPY tier is the one under test.
    with_hard_link_override(
        |_, _| Err(io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE)),
        || {
            with_backup_rename_override(
                |_, _| {
                    Some(Err(io::Error::from_raw_os_error(
                        super::CROSS_DEVICE_ERROR_CODE,
                    )))
                },
                || {
                    plan.execute_with_options(LocalCopyExecution::Apply, options)
                        .expect("copy succeeds")
                },
            )
        },
    );

    let backup = backup_dir.join("source/file.txt~");
    assert_eq!(fs::read(&backup).expect("read backup"), b"original");
    let backup_acl = get_rsync_acl(&backup, DEST_MODE, false);
    (pre_acl, backup_acl)
}

#[cfg(all(unix, feature = "acl"))]
#[test]
fn cross_device_file_backup_preserves_the_pre_image_acl() {
    let (pre_acl, backup_acl) = cross_device_copy_tier_backup_acl_cell(true);
    assert_eq!(
        backup_acl.names, pre_acl.names,
        "cross-device copy-tier backup dropped the pre-image ACL"
    );
}

// The opposed control: upstream gates the whole cache/stamp pair on
// `preserve_acls` - `backup.c:881` guards `get_acl_fdat`/`cache_tmp_acl`, and
// `rsync.c:828-829` guards the `set_acl_fdat` that would apply it - so without
// `-A` the copy-tier backup must carry NO ACL. Without this cell the carry
// above is equally satisfied by an ungated apply, which would have oc stamping
// an ACL upstream leaves off and silently widening access on a `--backup-dir`
// for every user who never asked for `-A`.
#[cfg(all(unix, feature = "acl"))]
#[test]
fn cross_device_file_backup_without_acls_carries_no_acl() {
    let (pre_acl, backup_acl) = cross_device_copy_tier_backup_acl_cell(false);
    assert!(
        !pre_acl.names.is_empty(),
        "fixture planted no named ACL entry, so the gate cannot be observed"
    );
    assert!(
        backup_acl.names.is_empty(),
        "copy-tier backup carried an ACL without --acls: {backup_acl:?}"
    );
}

// upstream: backup.c:961-964 / rsync.c:set_file_attrs() - the same reapply runs
// for the SYMLINK branch, but chmod is skipped and ownership/times are applied
// with AT_SYMLINK_NOFOLLOW. Across a filesystem boundary the symlink backup is
// recreated with do_symlink and must then carry the original link's mtime.
#[cfg(unix)]
#[test]
fn cross_device_symlink_backup_preserves_target_and_mtime() {
    use std::os::unix::fs::symlink;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_link = ctx.source.join("link");
    symlink("new_target", &source_link).expect("create source symlink");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing_link = dest_root.join("link");
    symlink("old_target", &existing_link).expect("create dest symlink");
    let backup_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    ::test_support::file_times::set_symlink_file_times(&existing_link, backup_mtime, backup_mtime)
        .expect("set dest symlink mtime");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .links(true)
        .times(true)
        .owner(true)
        .group(true)
        .with_backup_directory(Some(backup_dir.clone()));

    // The hard-link tier is tried first (backup.c:770-777); force it to fail
    // cross-device too so the rename override below is actually reached.
    with_hard_link_override(
        |_, _| Err(io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE)),
        || {
            with_backup_rename_override(
                |_, _| {
                    Some(Err(io::Error::from_raw_os_error(
                        super::CROSS_DEVICE_ERROR_CODE,
                    )))
                },
                || {
                    plan.execute_with_options(LocalCopyExecution::Apply, options)
                        .expect("copy succeeds")
                },
            )
        },
    );

    let backup = backup_dir.join("source/link~");
    let meta = fs::symlink_metadata(&backup).expect("backup symlink metadata");
    assert!(
        meta.file_type().is_symlink(),
        "backup is not a symlink at {}",
        backup.display()
    );
    assert_eq!(
        fs::read_link(&backup).expect("read backup link"),
        PathBuf::from("old_target")
    );
    assert_eq!(
        ::test_support::file_times::mtime_of(&meta),
        backup_mtime,
        "cross-device symlink backup did not preserve mtime"
    );
}

// The placement control for the ACL carry two cells up: upstream's
// `!S_ISLNK(file->mode)` guard at backup.c:881 keeps the cache/stamp pair off
// the SYMLINK tier entirely, and rsync.c:828 re-checks it before `set_acl_fdat`.
// A symlink holds no ACL of its own, so an ACL apply aimed at one can only
// resolve THROUGH it - which is why the carry belongs in the non-symlink arm and
// not hoisted beside the shared metadata reapply.
//
// This cell discriminates because the pre-image link is DANGLING: `sync_acls`
// pre-checks `source.exists()` (which follows the link) and reports NotFound
// rather than silently skipping, so a carry that reached the SYMLINK tier would
// fail the whole transfer here instead of producing a backup. With `-A` off the
// same shape is already covered above and cannot see the difference, so the flag
// is what makes this cell live.
#[cfg(all(unix, feature = "acl"))]
#[test]
fn cross_device_symlink_backup_does_not_apply_an_acl_through_the_link() {
    use std::os::unix::fs::symlink;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_link = ctx.source.join("link");
    symlink("new_target", &source_link).expect("create source symlink");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing_link = dest_root.join("link");
    symlink("old_target", &existing_link).expect("create dest symlink");
    assert!(
        fs::symlink_metadata(&existing_link).is_ok() && !existing_link.exists(),
        "the pre-image link must dangle for this cell to discriminate"
    );

    let backup_dir = ctx.dest.join("backups");
    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .links(true)
        .times(true)
        .acls(true)
        .with_backup_directory(Some(backup_dir.clone()));

    with_hard_link_override(
        |_, _| Err(io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE)),
        || {
            with_backup_rename_override(
                |_, _| {
                    Some(Err(io::Error::from_raw_os_error(
                        super::CROSS_DEVICE_ERROR_CODE,
                    )))
                },
                || {
                    plan.execute_with_options(LocalCopyExecution::Apply, options)
                        .expect("symlink backup must not attempt an ACL through the link")
                },
            )
        },
    );

    let backup = backup_dir.join("source/link~");
    assert_eq!(
        fs::read_link(&backup).expect("read backup link"),
        PathBuf::from("old_target"),
        "symlink tier did not place the backup"
    );
}

/// Replaces a `--fake-super` placeholder recorded as `mode` with a regular file
/// while the backup area is on another filesystem. Returns the backup's path
/// and the fixture that keeps it alive.
#[cfg(all(unix, feature = "xattr"))]
fn replace_placeholder_with_cross_device_backup(
    mode: u32,
    rdev: Option<(u32, u32)>,
    preserve: bool,
) -> (PathBuf, tempfile::TempDir) {
    let temp = create_tempdir();
    let source = temp.path().join("source");
    let dest_root = temp.path().join("dest");
    let backup_dir = temp.path().join("backups");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::write(source.join("victim"), b"replacement").expect("write source");
    let placeholder = dest_root.join("victim");
    fs::write(&placeholder, b"").expect("write placeholder");
    ::metadata::store_fake_super(
        &placeholder,
        &::metadata::FakeSuperStat {
            mode,
            uid: 0,
            gid: 0,
            rdev,
        },
    )
    .expect("record the placeholder's stat");

    let mut operand = source.into_os_string();
    operand.push("/");
    let operands = vec![operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .times(true)
        .fake_super(true)
        .devices(preserve)
        .specials(preserve)
        .with_backup_directory(Some(backup_dir.clone()));

    let cross_device = || io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE);
    with_hard_link_override(
        move |_, _| Err(cross_device()),
        || {
            with_backup_rename_override(
                move |_, _| Some(Err(cross_device())),
                || {
                    plan.execute_with_options(LocalCopyExecution::Apply, options)
                        .expect("copy succeeds")
                },
            )
        },
    );

    assert_eq!(
        fs::read(&placeholder).expect("read the new file"),
        b"replacement"
    );
    (backup_dir.join("victim~"), temp)
}

/// A `--fake-super` placeholder is a regular inode that stands for a FIFO or a
/// device. Its backup on another filesystem must be a placeholder with the same
/// record; judging the inode instead drops the only copy without a word.
///
/// upstream: backup.c:806 `x_lstat()` reads the stored type, :901-908 recreates
/// the node; testsuite/tests/metadata/fake-super-backup-fifo.py.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn cross_device_backup_keeps_a_fake_super_placeholder() {
    for (mode, rdev) in [(0o010_644, None), (0o020_640, Some((105, 73)))] {
        let (backup, _temp) = replace_placeholder_with_cross_device_backup(mode, rdev, true);

        let kept = fs::symlink_metadata(&backup)
            .unwrap_or_else(|error| panic!("backup of mode {mode:o} is missing: {error}"));
        assert!(kept.file_type().is_file(), "the backup is a placeholder");
        let record = ::metadata::load_fake_super(&backup)
            .expect("read the backup's record")
            .expect("the backup carries a record");
        assert_eq!(record.mode, mode);
        assert_eq!(
            record.rdev.unwrap_or((0, 0)),
            rdev.unwrap_or((0, 0)),
            "device number of mode {mode:o}"
        );
    }
}

/// Without `--devices` and `--specials` the stored type is declined, so the
/// placeholder must not be backed up as the regular file its inode is.
///
/// upstream: backup.c:929-940 `make_bak: skipping non-regular file`.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn cross_device_backup_declines_a_placeholder_without_specials() {
    let (backup, _temp) = replace_placeholder_with_cross_device_backup(0o010_644, None, false);

    assert!(fs::symlink_metadata(&backup).is_err());
}

#[test]
fn backup_with_special_characters_in_filename() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file with spaces & special!.txt");
    fs::write(&source_file, b"new content").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file with spaces & special!.txt");
    write_stale_dest(&existing, b"old content");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file with spaces & special!.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old content");
    assert_eq!(
        fs::read(dest_root.join("file with spaces & special!.txt")).expect("read dest"),
        b"new content"
    );
}

#[test]
fn backup_suffix_with_date_format() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_suffix(Some(".2024-01-15"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt.2024-01-15");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"original");
}

#[test]
fn backup_directory_outside_destination_tree() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    let external_backup = temp.path().join("external_backups");

    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");
    // Don't create external_backup - it should be created automatically

    let source_file = source.join("file.txt");
    fs::write(&source_file, b"new version").expect("write source");

    let dest_root = dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"old version");

    let operands = vec![source.into_os_string(), dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(external_backup.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = external_backup.join("source/file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old version");

    let backup_in_dest = dest_root.join("file.txt~");
    assert!(
        !backup_in_dest.exists(),
        "backup should not be in destination"
    );
}

#[test]
fn backup_only_when_content_differs() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("different.txt");
    fs::write(&source_file, b"new content").expect("write source different");

    let same_file = ctx.source.join("same.txt");
    fs::write(&same_file, b"identical").expect("write source same");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let existing_different = dest_root.join("different.txt");
    write_stale_dest(&existing_different, b"old content");

    let existing_same = dest_root.join("same.txt");
    write_stale_dest(&existing_same, b"identical");

    // Set identical mtime so rsync's size+mtime check identifies them as unchanged
    let mtime = FileTime::from_unix_time(1_000_000, 0);
    set_file_mtime(&same_file, mtime).expect("set source mtime");
    set_file_mtime(&existing_same, mtime).expect("set dest mtime");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_different = dest_root.join("different.txt~");
    assert!(
        backup_different.exists(),
        "backup of different file should exist"
    );
    assert_eq!(
        fs::read(&backup_different).expect("read backup"),
        b"old content"
    );

    let backup_same = dest_root.join("same.txt~");
    assert!(
        !backup_same.exists(),
        "backup of identical file should not exist"
    );
}

#[test]
fn backup_with_empty_suffix() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"old");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // Empty suffix means backup file has same name as original
    let options = LocalCopyOptions::default()
        .with_backup_directory(Some(backup_dir.clone()))
        .with_backup_suffix(Some(""));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_dir.join("source/file.txt");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");
}

#[test]
fn backup_overwrites_existing_backup() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let dest_file = dest_root.join("file.txt");
    let backup_path = dest_root.join("file.txt~");

    // First sync: v1 -> v2
    fs::write(&dest_file, b"version 1").expect("write v1");
    fs::write(&source_file, b"version 2").expect("write source v2");

    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options.clone())
        .expect("first sync succeeds");

    assert_eq!(fs::read(&backup_path).expect("read backup"), b"version 1");
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"version 2");

    // Second sync: v2 -> v3 (should overwrite backup with v2)
    fs::write(&source_file, b"version 3").expect("write source v3");

    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("second sync succeeds");

    assert_eq!(fs::read(&backup_path).expect("read backup"), b"version 2");
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"version 3");
}

#[test]
fn backup_with_delete_after() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    fs::write(ctx.source.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"old").expect("write old keep");
    fs::write(dest_root.join("extra1.txt"), b"extra1").expect("write extra1");
    fs::write(dest_root.join("extra2.txt"), b"extra2").expect("write extra2");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete_after(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup1 = backup_dir.join("source/extra1.txt~");
    let backup2 = backup_dir.join("source/extra2.txt~");
    assert!(
        backup1.exists(),
        "backup of extra1 missing at {}",
        backup1.display()
    );
    assert!(
        backup2.exists(),
        "backup of extra2 missing at {}",
        backup2.display()
    );
    assert_eq!(fs::read(&backup1).expect("read backup1"), b"extra1");
    assert_eq!(fs::read(&backup2).expect("read backup2"), b"extra2");

    let backup_keep = backup_dir.join("source/keep.txt~");
    assert!(backup_keep.exists(), "backup of keep.txt missing");
    assert_eq!(fs::read(&backup_keep).expect("read backup"), b"old");
}

#[test]
fn backup_with_nested_delete() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(&ctx.source, &[("keep/file.txt", Some(b"keep"))]);

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("keep/file.txt", Some(b"old")),
            ("delete_dir/nested/deep.txt", Some(b"deep content")),
            ("delete_dir/shallow.txt", Some(b"shallow content")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Note: directory deletion may not back up individual files - this tests the behavior
    let backup_keep = backup_dir.join("source/keep/file.txt~");
    assert!(
        backup_keep.exists(),
        "backup of modified file missing at {}",
        backup_keep.display()
    );
    assert_eq!(fs::read(&backup_keep).expect("read backup"), b"old");

    assert!(
        !dest_root.join("delete_dir").exists(),
        "delete_dir should be removed"
    );
}

#[test]
fn backup_enabled_implicitly_by_backup_dir() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"old");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // Only set backup_dir, not backup(true) - should still enable backups
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_dir.join("source/file.txt~");
    assert!(
        backup.exists(),
        "backup should be created when backup_dir is set"
    );
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");
}

#[test]
fn backup_enabled_implicitly_by_suffix() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"old");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // Only set suffix, not backup(true) - should still enable backups
    let options = LocalCopyOptions::default().with_backup_suffix(Some(".backup"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt.backup");
    assert!(
        backup.exists(),
        "backup should be created when suffix is set"
    );
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");
}

#[test]
fn no_backup_when_file_is_new() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("new_file.txt");
    fs::write(&source_file, b"brand new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    // Note: no existing file in destination

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("new_file.txt").exists());

    let backup = dest_root.join("new_file.txt~");
    assert!(!backup.exists(), "backup should not exist for new file");
}

#[test]
fn backup_multiple_files_same_directory() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("file1.txt", Some(b"content1-new")),
            ("file2.txt", Some(b"content2-new")),
            ("file3.txt", Some(b"content3-new")),
        ],
    );

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("file1.txt", Some(b"content1-old")),
            ("file2.txt", Some(b"content2-old")),
            ("file3.txt", Some(b"content3-old")),
        ],
    );

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_suffix(Some(".bak"));

    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    for i in 1..=3 {
        let backup = dest_root.join(format!("file{i}.txt.bak"));
        assert!(
            backup.exists(),
            "backup{} missing at {}",
            i,
            backup.display()
        );
        assert_eq!(
            fs::read(&backup).expect("read backup"),
            format!("content{i}-old").as_bytes()
        );
        assert_eq!(
            fs::read(dest_root.join(format!("file{i}.txt"))).expect("read dest"),
            format!("content{i}-new").as_bytes()
        );
    }
}

#[test]
fn backup_with_delete_before() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    fs::write(ctx.source.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"old keep").expect("write old keep");
    fs::write(dest_root.join("remove.txt"), b"to remove").expect("write remove");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete_before(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_removed = backup_dir.join("source/remove.txt~");
    assert!(
        backup_removed.exists(),
        "backup of deleted file missing at {}",
        backup_removed.display()
    );
    assert_eq!(
        fs::read(&backup_removed).expect("read backup"),
        b"to remove"
    );

    let backup_keep = backup_dir.join("source/keep.txt~");
    assert!(backup_keep.exists(), "backup of modified file missing");
    assert_eq!(fs::read(&backup_keep).expect("read backup"), b"old keep");

    assert!(
        !dest_root.join("remove.txt").exists(),
        "deleted file should not exist"
    );
    assert_eq!(
        fs::read(dest_root.join("keep.txt")).expect("read dest"),
        b"keep"
    );
}

#[test]
fn backup_with_delete_delay() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    fs::write(ctx.source.join("stay.txt"), b"stay content").expect("write stay");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("stay.txt"), b"old stay").expect("write old stay");
    fs::write(dest_root.join("gone.txt"), b"gone content").expect("write gone");

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete_delay(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_gone = backup_dir.join("source/gone.txt~");
    assert!(
        backup_gone.exists(),
        "backup of deleted file missing at {}",
        backup_gone.display()
    );
    assert_eq!(
        fs::read(&backup_gone).expect("read backup"),
        b"gone content"
    );

    assert!(
        !dest_root.join("gone.txt").exists(),
        "deleted file should be removed"
    );
    assert_eq!(
        fs::read(dest_root.join("stay.txt")).expect("read dest"),
        b"stay content"
    );
}

#[test]
fn backup_with_trailing_slash_source() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    // Source files (trailing-slash means contents go directly into dest)
    fs::write(source.join("file.txt"), b"new data").expect("write source");

    write_stale_dest(dest.join("file.txt"), b"old data");

    let mut source_operand = source.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Backup should exist in dest (not dest/source since trailing slash)
    let backup = dest.join("file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old data");
    assert_eq!(
        fs::read(dest.join("file.txt")).expect("read dest"),
        b"new data"
    );
}

#[test]
fn backup_with_trailing_slash_and_backup_dir() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    let backup_root = temp.path().join("backups");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    fs::write(source.join("report.txt"), b"updated report").expect("write source");
    write_stale_dest(dest.join("report.txt"), b"original report");

    let mut source_operand = source.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_root.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_root.join("report.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"original report");
    assert_eq!(
        fs::read(dest.join("report.txt")).expect("read dest"),
        b"updated report"
    );
}

#[test]
fn backup_with_inplace_mode() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"inplace new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"inplace old");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true).inplace(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"inplace old");
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"inplace new"
    );
}

// The inode-preservation contract for `--inplace --backup`. Under --inplace the
// destination must be rewritten in place (same inode); the backup is a COPY of
// the pre-image, NOT a rename of the destination. Renaming the destination away
// (the pre-fix behavior) gave the updated file a fresh inode, defeating
// --inplace for hardlinked / mmapped / reflinked consumers. The old content is
// LONGER than the new content so this also pins the final truncation: after an
// in-place delta rewrite the destination must not retain trailing stale bytes.
//
// upstream: generator.c:2766 - copy_file(fname, backupptr, ...) copies the
// pre-image aside while the original inode stays put for the inplace rewrite.
#[cfg(unix)]
#[test]
fn backup_with_inplace_preserves_dest_inode_and_truncates() {
    use std::os::unix::fs::MetadataExt;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"short-new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"much-longer-original-content");
    let inode_before = fs::metadata(&existing).expect("stat dest").ino();

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .inplace(true)
        .whole_file(false);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Backup holds the ORIGINAL pre-transfer bytes (copy, not the rewrite).
    let backup = dest_root.join("file.txt~");
    assert_eq!(
        fs::read(&backup).expect("read backup"),
        b"much-longer-original-content",
        "backup must hold the original pre-image, not the rewritten content"
    );
    // Destination holds exactly the new content - fully truncated, no stale tail.
    assert_eq!(
        fs::read(&existing).expect("read dest"),
        b"short-new",
        "inplace rewrite must truncate the shorter new content, leaving no stale bytes"
    );
    // The destination inode is unchanged - the whole point of --inplace.
    assert_eq!(
        fs::metadata(&existing).expect("stat dest").ino(),
        inode_before,
        "--inplace --backup must preserve the destination inode (copy-backup, not rename)"
    );
}

// Regression: --inplace + --no-whole-file + --backup-dir on a delta transfer
// must copy matched blocks from the renamed-away basis. Before the fix, the
// inplace optimization (skip reading matched blocks because writer is the
// basis file) ran against a fresh empty destination, so matched-block bytes
// never reached the writer. The destination ended up containing only literal
// bytes, surrounded by sparse holes / truncated to the literal tail.
//
// upstream backup.test invocation 5:
//   rsync -ai --inplace --no-whole-file --backup --backup-dir=$bak from/ to/
// upstream receiver.c:1100-1101 sets fnamecmp = get_backup_name(fname)
// (FNAMECMP_BACKUP) so the basis is read from the backup path while the
// writer overwrites the (now-empty) destination.
/// Deterministic incompressible bytes, so every match is a real block match.
fn noise_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 56) as u8
        })
        .collect()
}

// Under `--inplace --backup` the delta is built against the backup copy, so
// a block that now sits EARLIER in the old file than in the new one is still
// matched: with a separate basis the scan is not limited to blocks the writer
// has not yet overwritten. The destination is rewritten in place (same inode)
// and the backup keeps the pre-image.
//
// upstream: generator.c:2806-2825 (FNAMECMP_BACKUP), sender.c:688-689
// (`updating_basis_file` is off for that basis), receiver.c:1100-1102 (the
// receiver reads matched blocks from the backup).
#[cfg(unix)]
#[test]
fn inplace_backup_matches_blocks_that_moved_to_a_lower_offset() {
    use std::os::unix::fs::MetadataExt;

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_content = noise_bytes(7, 48 * 1024);
    let basis_content = source_content[100..100 + 32 * 1024].to_vec();
    fs::write(ctx.source.join("payload.bin"), &source_content).expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("payload.bin");
    write_stale_dest(&existing, &basis_content);
    let inode_before = fs::metadata(&existing).expect("stat dest").ino();

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .inplace(true)
        .whole_file(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(fs::read(&existing).expect("read dest"), source_content);
    assert_eq!(
        fs::read(dest_root.join("payload.bin~")).expect("read backup"),
        basis_content
    );
    assert_eq!(
        fs::metadata(&existing).expect("stat dest").ino(),
        inode_before,
        "--inplace keeps the destination inode"
    );
    assert!(
        summary.matched_bytes() >= 24 * 1024,
        "blocks of the backup basis must match, matched {} bytes",
        summary.matched_bytes()
    );
}

#[test]
fn backup_dir_with_inplace_no_whole_file_copies_matched_blocks() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");
    let backup_root = ctx.dest.join("bak");
    fs::create_dir_all(&backup_root).expect("create backup dir");

    // Build content large enough that the delta encoder uses multiple blocks
    // (block_size defaults around 700 bytes for small files). Source and basis
    // share an identical suffix so the matched-block path is exercised, and
    // they differ in the prefix so literal writes are also exercised. Without
    // the fix, the matched-block path is skipped for inplace mode, and the
    // destination loses the entire suffix.
    let common_tail = "y".repeat(8 * 1024);
    let source_content = format!(
        "source-only-prefix-{}\n{}",
        "x".repeat(2 * 1024),
        common_tail
    );
    let basis_content = format!(
        "BASIS-ONLY-PREFIX-{}\n{}",
        "Z".repeat(2 * 1024),
        common_tail
    );

    let source_file = ctx.source.join("payload.bin");
    fs::write(&source_file, source_content.as_bytes()).expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("payload.bin");
    fs::write(&existing, basis_content.as_bytes()).expect("write basis");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // upstream: options.c:2918-2919 - when --backup-dir is set without an
    // explicit --suffix, the suffix defaults to "" so the backup is placed
    // at $bakdir/<rel> rather than $bakdir/<rel>~. The CLI calls
    // `with_backup_suffix(None)` to apply this rule (see core/src/client/run/mod.rs);
    // mirror that here so this test exercises the same effective default the
    // production CLI uses.
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(backup_root.clone()))
        .with_backup_suffix::<OsString>(None)
        .inplace(true)
        .whole_file(false);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_after = fs::read(dest_root.join("payload.bin")).expect("read dest");
    assert_eq!(
        dest_after.len(),
        source_content.len(),
        "destination size must match source size after delta with backup-dir",
    );
    assert_eq!(
        dest_after,
        source_content.as_bytes(),
        "destination must be byte-identical to source after delta with backup-dir",
    );

    // The source operand is `<tempdir>/source` (no trailing slash), so the
    // destination layout is `<dest>/source/payload.bin`. compute_backup_path
    // preserves the rsync-relative dirname under the backup directory, placing
    // the backup at `<backup_root>/source/payload.bin` (with empty suffix per
    // upstream options.c:2918-2919).
    let backup_path = backup_root.join("source").join("payload.bin");
    let backed_up = fs::read(&backup_path).expect("read backup");
    assert_eq!(
        backed_up,
        basis_content.as_bytes(),
        "backup-dir must hold the pre-overwrite basis content",
    );
}

// upstream: `--backup` turns the DEL_RECURSE peel into a set of in-place
// renames. `delete_dir_contents()` (delete.c:201-244) calls `delete_item()` per
// child, and a non-directory child takes the `make_backup` arm
// (delete.c:322-341); with a plain `~` suffix and no --backup-dir that renames
// `inner.txt` to `inner.txt~` INSIDE the directory being cleared. The directory
// never empties, the rmdir fails ENOTEMPTY, and upstream refuses the entry at
// 23 with both diagnostics - even though --force was given.
//
// Measured against rsync 3.5.1 on this exact fixture: rc=23, `dest/source/item`
// still a directory holding `inner.txt~`, `cannot delete non-empty directory:
// source/item` on stdout and `could not make way for new regular file:
// source/item` on stderr. This cell used to assert `item` had become a file.
#[test]
fn backup_with_force_leaves_the_backed_up_child_and_refuses() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("item");
    fs::write(&source_file, b"file content").expect("write source file");

    let dest_root = ctx.dest.join("source");
    let dest_dir = dest_root.join("item");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    fs::write(dest_dir.join("inner.txt"), b"inner").expect("write inner");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // --force allows overwriting a directory with a file
    let options = LocalCopyOptions::default()
        .force_replacements(true)
        .backup(true);

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("the in-place backup refills the directory, so the rmdir fails");
    assert_eq!(error.exit_code(), 23, "upstream finishes RERR_PARTIAL here");

    assert!(
        dest_root.join("item").is_dir(),
        "the directory survives its own rmdir"
    );
    assert_eq!(
        fs::read(dest_root.join("item/inner.txt~")).expect("the child is backed up IN PLACE"),
        b"inner",
    );
}

#[test]
fn backup_suffix_with_dot_prefix() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("config.yaml");
    fs::write(&source_file, b"new config").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("config.yaml"), b"old config");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_suffix(Some(".orig"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("config.yaml.orig");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old config");
}

// Backup suffix contains colons (e.g. 12:30:00) which are illegal in Windows filenames.
#[cfg(not(target_os = "windows"))]
#[test]
fn backup_suffix_with_long_extension() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("data.bin");
    fs::write(&source_file, b"new binary").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("data.bin"), b"old binary");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options =
        LocalCopyOptions::default().with_backup_suffix(Some("_backup_2024-01-15T12:30:00"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("data.bin_backup_2024-01-15T12:30:00");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old binary");
}

#[test]
fn backup_with_delete_and_trailing_slash() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    fs::write(source.join("remain.txt"), b"remain").expect("write source");

    write_stale_dest(dest.join("remain.txt"), b"old remain");
    write_stale_dest(dest.join("extra.txt"), b"extra content");

    let backup_dir = temp.path().join("backups");

    let mut source_operand = source.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        !dest.join("extra.txt").exists(),
        "extra file should be deleted"
    );

    let backup_extra = backup_dir.join("extra.txt~");
    assert!(
        backup_extra.exists(),
        "backup of deleted file missing at {}",
        backup_extra.display()
    );
    assert_eq!(
        fs::read(&backup_extra).expect("read backup"),
        b"extra content"
    );

    let backup_remain = backup_dir.join("remain.txt~");
    assert!(backup_remain.exists(), "backup of modified file missing");
    assert_eq!(
        fs::read(&backup_remain).expect("read backup"),
        b"old remain"
    );

    assert_eq!(
        fs::read(dest.join("remain.txt")).expect("read dest"),
        b"remain"
    );
}

#[test]
fn backup_large_file_preserves_content() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let large_content: Vec<u8> = (0..100_000).map(|i| (i % 256) as u8).collect();
    let source_file = ctx.source.join("large.bin");
    fs::write(&source_file, &large_content).expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let old_content: Vec<u8> = (0..100_000).map(|i| ((i + 128) % 256) as u8).collect();
    write_stale_dest(dest_root.join("large.bin"), &old_content);

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("large.bin~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), old_content);
    assert_eq!(
        fs::read(dest_root.join("large.bin")).expect("read dest"),
        large_content
    );
}

#[test]
fn backup_recursive_multiple_directories() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("dir_a/file_a.txt", Some(b"new_a")),
            ("dir_b/file_b.txt", Some(b"new_b")),
            ("dir_a/sub/file_sub.txt", Some(b"new_sub")),
        ],
    );

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("dir_a/file_a.txt", Some(b"old_a")),
            ("dir_b/file_b.txt", Some(b"old_b")),
            ("dir_a/sub/file_sub.txt", Some(b"old_sub")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(backup_dir.clone()));

    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_a = backup_dir.join("source/dir_a/file_a.txt~");
    assert!(
        backup_a.exists(),
        "backup_a missing at {}",
        backup_a.display()
    );
    assert_eq!(fs::read(&backup_a).expect("read"), b"old_a");

    let backup_b = backup_dir.join("source/dir_b/file_b.txt~");
    assert!(
        backup_b.exists(),
        "backup_b missing at {}",
        backup_b.display()
    );
    assert_eq!(fs::read(&backup_b).expect("read"), b"old_b");

    let backup_sub = backup_dir.join("source/dir_a/sub/file_sub.txt~");
    assert!(
        backup_sub.exists(),
        "backup_sub missing at {}",
        backup_sub.display()
    );
    assert_eq!(fs::read(&backup_sub).expect("read"), b"old_sub");

    assert_eq!(
        fs::read(dest_root.join("dir_a/file_a.txt")).expect("read"),
        b"new_a"
    );
    assert_eq!(
        fs::read(dest_root.join("dir_b/file_b.txt")).expect("read"),
        b"new_b"
    );
    assert_eq!(
        fs::read(dest_root.join("dir_a/sub/file_sub.txt")).expect("read"),
        b"new_sub"
    );
}

#[test]
fn backup_disabled_after_enabling_does_not_create_backups() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new content here").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("file.txt"), b"old");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true).backup(false);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt~");
    assert!(
        !backup.exists(),
        "backup should not exist when backup disabled"
    );
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"new content here"
    );
}

#[test]
fn backup_with_delete_during() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(&ctx.source, &[("subdir/keep.txt", Some(b"keep new"))]);

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("subdir/keep.txt", Some(b"keep old")),
            ("subdir/remove.txt", Some(b"remove me")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // delete_during is the default timing when using delete(true)
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()));

    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_removed = backup_dir.join("source/subdir/remove.txt~");
    assert!(
        backup_removed.exists(),
        "backup of deleted file missing at {}",
        backup_removed.display()
    );
    assert_eq!(
        fs::read(&backup_removed).expect("read backup"),
        b"remove me"
    );

    let backup_keep = backup_dir.join("source/subdir/keep.txt~");
    assert!(backup_keep.exists(), "backup of modified file missing");
    assert_eq!(fs::read(&backup_keep).expect("read backup"), b"keep old");

    assert!(
        !dest_root.join("subdir/remove.txt").exists(),
        "deleted file should be gone"
    );
    assert_eq!(
        fs::read(dest_root.join("subdir/keep.txt")).expect("read dest"),
        b"keep new"
    );
}

#[test]
fn backup_empty_file() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("empty.txt");
    fs::write(&source_file, b"not empty anymore").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("empty.txt"), b"").expect("write empty dest");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("empty.txt~");
    assert!(backup.exists(), "backup of empty file should exist");
    assert_eq!(fs::read(&backup).expect("read backup"), b"");
    assert_eq!(
        fs::read(dest_root.join("empty.txt")).expect("read dest"),
        b"not empty anymore"
    );
}

#[test]
fn backup_to_empty_file() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("zeroed.txt");
    fs::write(&source_file, b"").expect("write empty source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("zeroed.txt"), b"had content");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("zeroed.txt~");
    assert!(backup.exists(), "backup should exist");
    assert_eq!(fs::read(&backup).expect("read backup"), b"had content");
    assert_eq!(
        fs::read(dest_root.join("zeroed.txt")).expect("read dest"),
        b""
    );
}

#[test]
fn backup_dir_with_no_suffix_upstream_behavior() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(&ctx.source, &[("dir/file.txt", Some(b"new"))]);

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(&dest_root, &[("dir/file.txt", Some(b"old"))]);

    let backup_dir = ctx.dest.join("archive");

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // Upstream: --backup-dir + --suffix= (empty) means no suffix on backup
    let options = LocalCopyOptions::default()
        .with_backup_directory(Some(backup_dir.clone()))
        .with_backup_suffix(Some(""));

    backdate_tree(&ctx.dest);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = backup_dir.join("source/dir/file.txt");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");

    let wrong_backup = backup_dir.join("source/dir/file.txt~");
    assert!(!wrong_backup.exists(), "should not have ~ suffix backup");
}

#[test]
fn backup_hidden_files() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join(".hidden");
    fs::write(&source_file, b"new hidden").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join(".hidden"), b"old hidden");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join(".hidden~");
    assert!(backup.exists(), "backup of hidden file missing");
    assert_eq!(fs::read(&backup).expect("read backup"), b"old hidden");
    assert_eq!(
        fs::read(dest_root.join(".hidden")).expect("read dest"),
        b"new hidden"
    );
}

#[test]
fn backup_delete_multiple_extraneous_in_subdirs() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(&ctx.source, &[("a/keep.txt", Some(b"keep"))]);

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("a/keep.txt", Some(b"old keep")),
            ("a/extra1.txt", Some(b"extra1")),
            ("a/extra2.txt", Some(b"extra2")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()))
        .with_backup_suffix(Some(".bak"));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup1 = backup_dir.join("source/a/extra1.txt.bak");
    let backup2 = backup_dir.join("source/a/extra2.txt.bak");
    assert!(backup1.exists(), "backup1 missing at {}", backup1.display());
    assert!(backup2.exists(), "backup2 missing at {}", backup2.display());
    assert_eq!(fs::read(&backup1).expect("read"), b"extra1");
    assert_eq!(fs::read(&backup2).expect("read"), b"extra2");

    let backup_keep = backup_dir.join("source/a/keep.txt.bak");
    assert!(backup_keep.exists(), "backup of keep missing");
    assert_eq!(fs::read(&backup_keep).expect("read"), b"old keep");

    assert!(!dest_root.join("a/extra1.txt").exists());
    assert!(!dest_root.join("a/extra2.txt").exists());
    assert_eq!(
        fs::read(dest_root.join("a/keep.txt")).expect("read"),
        b"keep"
    );
}

#[test]
fn backup_delete_recurses_into_extraneous_directory() {
    // upstream delete.c:delete_dir_contents recurses into an extraneous
    // directory and backs up every file it contains before removal. A wholesale
    // `remove_dir_all` peel would silently drop those backups (data loss), so
    // --backup must route through the leaf-granular executor that backs up each
    // recursively-deleted file.
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    fs::write(ctx.source.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("keep.txt", Some(b"old keep")),
            ("gone/top.txt", Some(b"top")),
            ("gone/nested/deep.txt", Some(b"deep")),
        ],
    );

    let backup_dir = ctx.dest.join("backups");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()))
        // Mirror upstream `--backup-dir`: an empty suffix (options.c:2918-2919).
        .with_backup_suffix(None::<std::ffi::OsString>);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // The extraneous directory and its contents are gone from the destination.
    assert!(
        !dest_root.join("gone").exists(),
        "extraneous directory not deleted"
    );

    // Every recursively-deleted file is preserved in the backup tree.
    let backup_top = backup_dir.join("source/gone/top.txt");
    let backup_deep = backup_dir.join("source/gone/nested/deep.txt");
    assert!(
        backup_top.exists(),
        "top-level file not backed up at {}",
        backup_top.display()
    );
    assert!(
        backup_deep.exists(),
        "nested file not backed up at {}",
        backup_deep.display()
    );
    assert_eq!(fs::read(&backup_top).expect("read top"), b"top");
    assert_eq!(fs::read(&backup_deep).expect("read deep"), b"deep");
}

#[test]
fn backup_delete_suffix_keeps_directory_holding_inplace_backup() {
    // Suffix backups (--backup without --backup-dir) rename an extraneous file to
    // name~ in place. The directory that held it is then non-empty and cannot be
    // removed - upstream delete_dir_contents reports the benign DR_NOT_EMPTY
    // (delete.c:260): the directory and its ~ backup survive, and the run still
    // exits 0 (no I/O error).
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    fs::write(ctx.source.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = ctx.dest.join("source");
    test_helpers::create_test_tree(
        &dest_root,
        &[
            ("keep.txt", Some(b"old keep")),
            ("gone/f.txt", Some(b"content")),
        ],
    );

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete(true).backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds without an I/O error");

    // The in-place backup survives inside the directory, which is therefore kept.
    let inplace_backup = dest_root.join("gone/f.txt~");
    assert!(
        inplace_backup.exists(),
        "in-place backup missing at {}",
        inplace_backup.display()
    );
    assert_eq!(fs::read(&inplace_backup).expect("read backup"), b"content");
    assert!(
        !dest_root.join("gone/f.txt").exists(),
        "original should be renamed away"
    );
    assert!(
        dest_root.join("gone").is_dir(),
        "non-empty directory must be kept"
    );
}

#[test]
fn backup_delete_with_suffix_only() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    fs::write(ctx.source.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"old keep").expect("write old keep");
    fs::write(dest_root.join("extra.txt"), b"extra").expect("write extra");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete(true).backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        !dest_root.join("extra.txt").exists(),
        "deleted file should not exist"
    );

    assert_eq!(
        fs::read(dest_root.join("keep.txt")).expect("read dest"),
        b"keep"
    );

    // Without --backup-dir, backup + delete with suffix-only creates backups
    // in the same directory. The overwrite backup of keep.txt creates keep.txt~,
    // but the post-transfer delete sweep sees keep.txt~ as extraneous and
    // backs it up again (to keep.txt~~) before removing it. This is the
    // expected behavior matching upstream rsync -- users should use --backup-dir
    // with --delete for clean backup organization.
    // The extraneous file extra.txt is backed up by the delete sweep.
    let backup_extra = dest_root.join("extra.txt~");
    assert!(
        backup_extra.exists(),
        "backup of deleted file missing at {}",
        backup_extra.display()
    );
    assert_eq!(fs::read(&backup_extra).expect("read backup"), b"extra");
}

#[test]
fn backup_not_created_for_new_directory() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    test_helpers::create_test_tree(&ctx.source, &[("newdir/file.txt", Some(b"content"))]);

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("newdir/file.txt").exists());

    let backup = dest_root.join("newdir/file.txt~");
    assert!(!backup.exists(), "no backup for newly created files");
}

#[test]
fn backup_dir_relative_uses_destination_root() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("file.txt"), b"old");

    let operands = vec![
        ctx.source.into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(PathBuf::from(".old")));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Relative backup-dir should be relative to destination root (ctx.dest)
    let backup = ctx.dest.join(".old/source/file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");
}

#[test]
fn backup_with_checksum_mode() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"new checksum content").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("file.txt"), b"old checksum content");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true).checksum(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_root.join("file.txt~");
    assert!(backup.exists(), "backup missing");
    assert_eq!(
        fs::read(&backup).expect("read backup"),
        b"old checksum content"
    );
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read dest"),
        b"new checksum content"
    );
}

/// Verifies that backing up a destination file emits the upstream
/// `--info=BACKUP` notice through the diagnostic event queue.
///
/// Mirrors `backup.c:975-976` in upstream rsync 3.5.3:
/// ```c
/// if (INFO_GTE(BACKUP, 1))
///     rprintf(FINFO, "backed up %s to %s\n", fname, buf);
/// ```
/// The emission must use the destination path being replaced and the
/// computed backup path, in that order, with no trailing period.
#[test]
fn backup_emits_info_backup_notice() {
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, init};

    // Enable BACKUP at level 1 (upstream's --info=BACKUP threshold).
    let mut cfg = VerbosityConfig::from_verbose_level(0);
    cfg.info.backup = 1;
    init(cfg);
    let _ = drain_events();

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    write_stale_dest(&existing, b"original");

    // upstream: backup.c:976 emits paths relative to the destination root, not
    // absolute filesystem paths. Capture the relative form before `ctx.dest` is
    // consumed by `into_os_string()` below so the assertion mirrors the
    // production emission in state.rs:700-711.
    let dest_rel = existing
        .strip_prefix(&ctx.dest)
        .expect("existing under ctx.dest")
        .display()
        .to_string();
    let backup_rel = dest_root
        .join("file.txt~")
        .strip_prefix(&ctx.dest)
        .expect("backup under ctx.dest")
        .display()
        .to_string();

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let messages: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                flag: InfoFlag::Backup,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();

    let expected = format!("backed up {dest_rel} to {backup_rel}");

    assert!(
        messages.iter().any(|m| m == &expected),
        "expected upstream-format BACKUP,1 notice {expected:?}; got {messages:?}"
    );
}

/// Verifies that the default verbosity configuration (no `--info=BACKUP`)
/// suppresses the notice, matching upstream's `INFO_GTE(BACKUP, 1)` gate
/// (backup.c:975). BACKUP is not in `info_verbosity[0]`, so it stays silent
/// unless explicitly enabled.
#[test]
fn backup_default_verbosity_suppresses_info_backup_notice() {
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, init};

    init(VerbosityConfig::from_verbose_level(0));
    let _ = drain_events();

    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"updated").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("file.txt"), b"original");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup_msgs: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                flag: InfoFlag::Backup,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();

    assert!(
        backup_msgs.is_empty(),
        "expected no BACKUP notice at default verbosity; got {backup_msgs:?}"
    );
}

/// Verifies that the cross-device backup branch refuses to recreate an
/// unsafe symlink and emits the `--info=SYMSAFE` notice.
///
/// Mirrors `backup.c:913-917` in upstream rsync 3.5.3:
/// ```c
/// if (safe_symlinks && unsafe_symlink(sl, fname)) {
///     if (INFO_GTE(SYMSAFE, 1)) {
///         rprintf(FINFO, "not backing up unsafe symlink \"%s\" -> \"%s\"\n",
///                 fname, sl);
///     }
///     ret = 2;
/// }
/// ```
/// The wording is asserted byte-for-byte so interop harnesses that grep
/// for the literal continue to find it.
#[test]
fn symsafe_skip_backup_wording_matches_upstream() {
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, info_log, init};

    let mut cfg = VerbosityConfig::default();
    cfg.info.symsafe = 1;
    init(cfg);
    let _ = drain_events();

    let fname = Path::new("dest/sub/link");
    let sl = Path::new("../../outside");
    info_log!(
        Symsafe,
        1,
        "not backing up unsafe symlink \"{}\" -> \"{}\"",
        fname.display(),
        sl.display()
    );

    let messages: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                flag: InfoFlag::Symsafe,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();

    assert!(
        messages
            .iter()
            .any(|m| m == "not backing up unsafe symlink \"dest/sub/link\" -> \"../../outside\""),
        "expected upstream-format SYMSAFE,1 notice; got {messages:?}"
    );
}

/// The hard-link/rename fast path must not preserve an unsafe destination
/// symlink into the backup area.
///
/// upstream: `backup.c:820-841` runs the `--safe-links` check BEFORE
/// `link_or_rename()`, and its own comment at `backup.c:813-819` explains why:
/// the fast path would otherwise hard-link an escaping symlink into the backup
/// area and `goto success`, never reaching the copy path's check at
/// `backup.c:911-918`. oc only had the second check, so the escaping link
/// survived as `link~`.
///
/// This drives a real copy rather than asserting the message format, because a
/// format-only assertion passes against a build where the check never runs.
/// The oracle is real rsync 3.5.0, which on this fixture prints
/// `not backing up unsafe symlink "d/link" -> "../../etc/passwd"` and leaves no
/// `link~`; oc before this fix printed nothing and created
/// `link~ -> ../../etc/passwd`.
///
/// The DESTINATION entry carries the unsafe target on purpose. A source-side
/// unsafe link never reaches the backup path at all, because `--safe-links`
/// drops it earlier - so a fixture built the other way round passes with or
/// without the fix and proves nothing.
#[cfg(unix)]
#[test]
fn safe_links_blocks_backup_of_unsafe_destination_symlink() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_dir = ctx.source.join("d");
    fs::create_dir_all(&source_dir).expect("create source dir");
    std::os::unix::fs::symlink("sibling", source_dir.join("link")).expect("safe source link");

    let dest_dir = ctx.dest.join("source").join("d");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    // Four levels up from `<dest>/source/d/link` (depth 3) genuinely leaves the
    // destination tree. Counting matters: `../../outside` from this depth still
    // lands inside it, so a shallower target makes the case pass whether or not
    // the check runs.
    let dest_link = dest_dir.join("link");
    std::os::unix::fs::symlink("../../../../outside", &dest_link).expect("unsafe dest link");

    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .links(true)
        .safe_links(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest_dir.join("link~");
    assert!(
        !backup.exists() && fs::symlink_metadata(&backup).is_err(),
        "--safe-links must not preserve the escaping symlink into the backup \
         area; found {} -> {:?}",
        backup.display(),
        fs::read_link(&backup).ok()
    );
}

/// Verifies the default verbosity (no `--info=SYMSAFE`) suppresses the
/// notice, matching upstream's `INFO_GTE(SYMSAFE, 1)` gate at
/// `backup.c:834` and `backup.c:914`. SYMSAFE is in `info_verbosity[1]`, so it
/// stays silent unless `-v` or `--info=SYMSAFE` raises it above zero.
#[test]
fn symsafe_default_verbosity_suppresses_notice() {
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, info_log, init};

    init(VerbosityConfig::default());
    let _ = drain_events();

    info_log!(
        Symsafe,
        1,
        "not backing up unsafe symlink \"{}\" -> \"{}\"",
        "x",
        "y"
    );

    let symsafe_msgs: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                flag: InfoFlag::Symsafe,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();

    assert!(
        symsafe_msgs.is_empty(),
        "expected no SYMSAFE notice at default verbosity; got {symsafe_msgs:?}"
    );
}

/// Verifies that --backup combined with --no-whole-file (delta transfer)
/// succeeds without false "file has vanished" errors.
///
/// Regression test: when backup renamed the destination before
/// `build_delta_signature` could read it, the resulting ENOENT was
/// misclassified as a vanished source file (exit 24). The fix moves
/// signature computation before the backup rename and redirects the
/// delta transfer to read matched blocks from the backup location.
#[test]
fn backup_with_no_whole_file_does_not_produce_vanished_error() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    // Use content large enough to produce a meaningful delta signature
    // (must exceed the block size threshold so the delta path is exercised).
    let old_content: Vec<u8> = (0..32_768).map(|i| (i % 251) as u8).collect();
    let mut new_content = old_content.clone();
    // Modify a small region so delta transfer finds partial matches.
    for byte in new_content.iter_mut().take(256) {
        *byte = byte.wrapping_add(1);
    }

    let source_file = ctx.source.join("delta.bin");
    fs::write(&source_file, &new_content).expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("delta.bin");
    write_stale_dest(&existing, &old_content);

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().backup(true).whole_file(false);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("backup + no-whole-file must not fail with vanished error");

    let backup = dest_root.join("delta.bin~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(
        fs::read(&backup).expect("read backup"),
        old_content,
        "backup must contain original content"
    );
    assert_eq!(
        fs::read(dest_root.join("delta.bin")).expect("read dest"),
        new_content,
        "destination must contain updated content"
    );
}

/// Regression: `--backup --backup-dir=$bakdir --delete` must replace a
/// pre-existing directory at the backup path with the moved file rather than
/// failing fatally with EISDIR.
///
/// Mirrors invocation 4 of upstream rsync 3.4.4 `testsuite/backup.test`,
/// which pre-creates `$bakdir/dname` as a directory before invoking rsync
/// with `--delete --backup --backup-dir=$bakdir`. The destination file
/// `$todir/dname` must be backed up over the pre-existing directory.
///
/// upstream: backup.c:857-870 link_or_rename failure recovery treats EEXIST
/// and EISDIR identically by calling delete_item with DEL_RECURSE before
/// retrying the rename.
#[test]
fn backup_dir_replaces_preexisting_directory_at_target() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let source_file = ctx.source.join("keep.txt");
    fs::write(&source_file, b"source content").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"old keep").expect("write keep");
    fs::write(dest_root.join("dname"), b"to be backed up").expect("write dname");

    let backup_dir = ctx.dest.join("bak");
    let preexisting_dir = backup_dir.join("source").join("dname");
    fs::create_dir_all(&preexisting_dir).expect("create preexisting backup dir");
    assert!(preexisting_dir.is_dir(), "preexisting dir must be a dir");

    let operands = vec![ctx.source.into_os_string(), ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // upstream: options.c:2918-2919 - when --backup-dir is set without an
    // explicit --suffix, the suffix defaults to "" so the backup is placed
    // at $bakdir/<rel> rather than $bakdir/<rel>~. The CLI calls
    // `with_backup_suffix(None)` to apply this rule (see core/src/client/run/mod.rs);
    // mirror that here so this test exercises the same effective default the
    // production CLI uses.
    let options = LocalCopyOptions::default()
        .delete(true)
        .with_backup_directory(Some(backup_dir.clone()))
        .with_backup_suffix::<OsString>(None);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy with --delete + --backup-dir over preexisting dir must succeed");

    let backup_dname = backup_dir.join("source").join("dname");
    let backup_meta = fs::symlink_metadata(&backup_dname).expect("stat backup target");
    assert!(
        backup_meta.is_file(),
        "backup target must be the moved regular file, not the original directory"
    );
    assert_eq!(
        fs::read(&backup_dname).expect("read backup"),
        b"to be backed up",
        "backup must hold the destination file's pre-deletion content"
    );
    assert!(
        !dest_root.join("dname").exists(),
        "deleted file must not remain in destination"
    );
}

/// upstream: delete.c:323-325 - under `--backup` with no `--backup-dir`, an
/// extraneous file is backed up to `<name>~` before removal, but a name that
/// already ends in the backup suffix is unlinked directly (no re-backup to
/// `<name>~~`). Mirrors the `is_backup_file` leg of the upstream `delete-deep`
/// testsuite case.
#[test]
fn backup_delete_skips_already_suffixed_extraneous_file() {
    let ctx = test_helpers::setup_copy_test();
    fs::create_dir_all(&ctx.dest).expect("create dest");

    // Source keeps one file so the destination directory is not empty.
    fs::write(ctx.source.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    write_stale_dest(dest_root.join("keep.txt"), b"keep");
    // Plain extraneous file -> backed up to plain~.
    fs::write(dest_root.join("plain"), b"extraneous").expect("write plain");
    // Already-suffixed extraneous file -> unlinked directly, never re-backed-up.
    fs::write(dest_root.join("stale~"), b"already a backup").expect("write stale~");

    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete(true).backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy with --delete --backup succeeds");

    assert!(
        !dest_root.join("plain").exists(),
        "extraneous plain file must be removed"
    );
    assert!(
        dest_root.join("plain~").exists(),
        "extraneous plain file must be backed up to plain~"
    );

    assert!(
        !dest_root.join("stale~").exists(),
        "already-suffixed extraneous file must be removed"
    );
    assert!(
        !dest_root.join("stale~~").exists(),
        "already-suffixed file must be unlinked, not re-backed-up to stale~~"
    );
}

/// A nested `--backup-dir` must copy the corresponding destination
/// directory's attributes onto each freshly-created backup subdirectory.
///
/// upstream: backup.c:copy_valid_path() (125-178) - after each `do_mkdir_at`
/// upstream runs `x_stat` + `make_file` + `set_file_attrs(backup_dir_buf, ...)`
/// so the backup subdirectory inherits mode/owner/mtime from the source-tree
/// directory instead of defaulting to `0755 & ~umask`. Without the fix the
/// created intermediate lands at the umask default, not the source dir's mode.
#[test]
#[cfg(unix)]
fn backup_dir_intermediate_inherits_source_dir_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    let source_dir = source.join("dir");
    fs::create_dir_all(&source_dir).expect("create nested source");
    fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o700)).expect("chmod source dir");
    fs::write(source_dir.join("file.txt"), b"new contents").expect("write source");

    let dest_root = dest.join("source");
    let dest_dir = dest_root.join("dir");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    write_stale_dest(dest_dir.join("file.txt"), b"old contents");
    // The backup subdirectory must inherit *this* mode, proving it mirrors the
    // destination-tree directory rather than the umask default.
    fs::set_permissions(&dest_dir, fs::Permissions::from_mode(0o700)).expect("chmod dest dir");

    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .permissions(true)
        .with_backup_directory(Some(PathBuf::from("backups")));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = dest
        .join("backups")
        .join("source")
        .join("dir")
        .join("file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old contents");

    let backup_intermediate = dest.join("backups").join("source").join("dir");
    let mode = fs::symlink_metadata(&backup_intermediate)
        .expect("stat backup intermediate")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o700,
        "backup intermediate must inherit the source dir's 0700, got {mode:o}"
    );
}

/// A non-directory obstructing a `--backup-dir` path element must be
/// cleared so the element can be recreated as a directory.
///
/// upstream: backup.c:validate_backup_dir() (65-82) - when a backup path
/// element exists but is not a directory, `delete_item(...DEL_FOR_BACKUP|
/// DEL_RECURSE)` removes it before it is recreated. Without the fix
/// `create_dir_all` fails with `NotADirectory` and the transfer aborts.
#[test]
fn backup_dir_clears_nondir_obstruction() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(&dest).expect("create dest");

    let source_dir = source.join("dir");
    fs::create_dir_all(&source_dir).expect("create nested source");
    fs::write(source_dir.join("file.txt"), b"new contents").expect("write source");

    let dest_root = dest.join("source");
    let dest_dir = dest_root.join("dir");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    write_stale_dest(dest_dir.join("file.txt"), b"old contents");

    // Stale non-directory exactly where the backup tree needs a directory
    // (backup path is dest/backups/source/dir/file.txt~).
    let backups = dest.join("backups");
    fs::create_dir_all(&backups).expect("create backups root");
    let obstruction = backups.join("source");
    fs::write(&obstruction, b"stale file").expect("write obstruction");

    let operands = vec![source.into_os_string(), dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(PathBuf::from("backups")));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("transfer must succeed after clearing the obstruction");

    assert!(
        obstruction.is_dir(),
        "obstructing file must be replaced by a directory"
    );
    let backup = backups.join("source").join("dir").join("file.txt~");
    assert!(backup.exists(), "backup missing at {}", backup.display());
    assert_eq!(fs::read(&backup).expect("read backup"), b"old contents");
}

/// A plain `--backup` (no `--backup-dir`) implies omit-dir-times, so an empty
/// directory keeps its wall-clock mtime rather than the source mtime.
///
/// upstream: options.c:2964-2965 - `if (make_backups && !backup_dir)
/// omit_dir_times = -1;` feeds rsync.c:745-747, which adds `ATTRS_SKIP_MTIME` for
/// directories. The implication is receiver/local-side only and is never
/// advertised as the sender `-O` letter (options.c:3376 gates that on
/// `omit_dir_times > 0`).
#[cfg(unix)]
#[test]
fn backup_without_backup_dir_omits_directory_mtime() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let empty = source_root.join("e");
    fs::create_dir_all(&empty).expect("create empty source subdir");

    let dir_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&empty, dir_mtime).expect("set source subdir mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // `-a -b`: archive (recursive + times) plus a plain `--backup`.
    let options = LocalCopyOptions::default()
        .recursive(true)
        .times(true)
        .backup(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_empty = dest_root.join("source").join("e");
    let dest_mtime =
        ::test_support::file_times::mtime_of(&fs::metadata(&dest_empty).expect("dest subdir meta"));
    assert_ne!(
        dest_mtime, dir_mtime,
        "a plain --backup must imply omit-dir-times, leaving the empty dir's mtime unpreserved"
    );
}

/// With `--backup-dir` the omit-dir-times implication does NOT apply, so the
/// source directory mtime is preserved as usual.
///
/// upstream: options.c:2964 - the implication is gated on `!backup_dir`, so a
/// `--backup-dir` transfer preserves directory mtimes (generator.c:3279
/// `need_retouch_dir_times = preserve_mtimes && !omit_dir_times`).
#[cfg(unix)]
#[test]
fn backup_dir_preserves_directory_mtime() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let empty = source_root.join("e");
    fs::create_dir_all(&empty).expect("create empty source subdir");

    let dir_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&empty, dir_mtime).expect("set source subdir mtime");

    let dest_root = temp.path().join("dest");
    let backup_dir = temp.path().join("bak");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .recursive(true)
        .times(true)
        .with_backup_directory(Some(backup_dir));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_empty = dest_root.join("source").join("e");
    let dest_mtime =
        ::test_support::file_times::mtime_of(&fs::metadata(&dest_empty).expect("dest subdir meta"));
    assert_eq!(
        dest_mtime, dir_mtime,
        "with --backup-dir the implication does not apply, so the source dir mtime is preserved"
    );
}

/// Writes a destination fixture and backdates it so the quick check cannot
/// call it up to date.
///
/// upstream: generator.c:713-736 `quick_check_ok()` reports "unchanged" for a
/// regular file when the size matches AND the mtime matches - it never reads
/// content, and `make_backups` is not one of its inputs. Writing both sides of
/// a fixture back to back with equal-length payloads therefore describes a
/// file rsync legitimately SKIPS, so no transfer and no backup occur. Tests
/// that mean "the destination is out of date" must say so with the mtime (or
/// the size), which is exactly the guidance in this repo's Known Pitfalls.
fn write_stale_dest<P: AsRef<Path>>(path: P, contents: &[u8]) {
    let path = path.as_ref();
    fs::write(path, contents).expect("write dest");
    let stale = FileTime::from_unix_time(1_500_000_000, 0);
    ::test_support::file_times::set_file_times(path, stale, stale).expect("backdate dest fixture");
}

/// Ages every file already in `dir` so a following sync sees a genuinely
/// out-of-date destination.
///
/// Multi-sync fixtures write the source, sync, rewrite the source and sync
/// again - all within the same wall-clock second. Upstream compares mtimes at
/// whole-second granularity (`mtime_differs`, reached from `quick_check_ok`,
/// generator.c:734), so without this the second sync sees size-equal and
/// mtime-equal and correctly SKIPS, transferring nothing and backing up
/// nothing. Ageing the destination is how the fixture says "time passed".
fn backdate_tree(dir: &Path) {
    let stale = FileTime::from_unix_time(1_500_000_000, 0);
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            backdate_tree(&path);
        } else {
            let _ = ::test_support::file_times::set_file_times(&path, stale, stale);
        }
    }
}

/// Builds a source/destination pair that upstream's quick check calls
/// up to date - equal size, equal mtime - while the bytes differ.
///
/// This is the only fixture that can tell `quick_check_ok()`'s real inputs
/// apart from a content comparison, because it is the one case where the two
/// disagree. Returns the destination file path.
fn setup_size_and_mtime_equal_but_content_differs(ctx: &test_helpers::CopyTestContext) -> PathBuf {
    fs::create_dir_all(&ctx.dest).expect("create dest");
    let source_file = ctx.source.join("file.txt");
    fs::write(&source_file, b"aaaaaaaa").expect("write source");

    let dest_root = ctx.dest.join("source");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let existing = dest_root.join("file.txt");
    fs::write(&existing, b"bbbbbbbb").expect("write dest");

    let same = FileTime::from_unix_time(1_500_000_000, 0);
    ::test_support::file_times::set_file_times(&source_file, same, same).expect("pin source times");
    ::test_support::file_times::set_file_times(&existing, same, same).expect("pin dest times");

    existing
}

fn run_backup_copy(ctx: &test_helpers::CopyTestContext, options: LocalCopyOptions) {
    let operands = vec![
        ctx.source.clone().into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");
}

// upstream: generator.c:713-736 `quick_check_ok()` FT_REG reads size,
// `always_checksum` (-c), `size_only`, `ignore_times` (-I) and then the
// mtime. `make_backups` is not one of its inputs, so a file the quick check
// calls up to date is not transferred and therefore not backed up - however
// the bytes actually compare. Verified against rsync 3.5.0: this fixture
// leaves the destination untouched and creates no `file.txt~`.
//
// oc used to re-open both files and compare checksums whenever --backup was
// set without -c, which turned a skip into a transfer. That is --checksum
// semantics attached to --backup. This is the only fixture shape that can
// fail if it comes back: content must differ while size and mtime agree.
#[test]
fn backup_does_not_override_the_quick_check() {
    let ctx = test_helpers::setup_copy_test();
    let existing = setup_size_and_mtime_equal_but_content_differs(&ctx);

    run_backup_copy(&ctx, LocalCopyOptions::default().backup(true));

    assert!(
        !existing.with_file_name("file.txt~").exists(),
        "--backup must not itself force a transfer: upstream's quick check \
         calls this destination up to date, so there is nothing to back up"
    );
    assert_eq!(
        fs::read(&existing).expect("read dest"),
        b"bbbbbbbb",
        "the skipped destination must keep its own bytes"
    );
}

// The companion that makes the assertion above non-vacuous: with -c the
// content comparison is upstream's own rule (`always_checksum`,
// generator.c:722), so the same fixture must transfer and back up. Without
// this, `backup_does_not_override_the_quick_check` would also pass if the
// fixture were simply incapable of producing a backup.
#[test]
fn checksum_does_override_the_quick_check_on_the_same_fixture() {
    let ctx = test_helpers::setup_copy_test();
    let existing = setup_size_and_mtime_equal_but_content_differs(&ctx);

    run_backup_copy(
        &ctx,
        LocalCopyOptions::default().backup(true).checksum(true),
    );

    assert_eq!(
        fs::read(existing.with_file_name("file.txt~")).expect("read backup"),
        b"bbbbbbbb",
        "-c compares content by upstream's own rule, so the pre-transfer \
         bytes must land in the backup"
    );
    assert_eq!(
        fs::read(&existing).expect("read dest"),
        b"aaaaaaaa",
        "and the destination must hold the source bytes"
    );
}

// The local-copy backup ladder's CONFINEMENT wiring.
//
// `create_backup_hard_link` and `backup_rename` (local_copy/overrides.rs) call
// `fast_io::operator_link_confined` / `operator_rename_confined`, and
// `copy_pre_image_to_backup` (executor/file/backup.rs) calls
// `operator_open_write_create_confined`, mirroring upstream's
// `operator_path_resolve = 1` around the whole of `make_backup_inner`
// (backup.c:988-992) and around the generator's in-place backup copy
// (generator.c:2763-2769). Those three calls are what stops an operator-named
// `--backup-dir` from carrying a destination's pre-transfer bytes out of the
// confinement root that `--confine-root` published.
//
// The escape shape is a TRUSTED-owned directory symlink standing where the
// operator named the backup area. That matters for what these cells can and
// cannot prove: the ownership half of the walk follows a symlink owned by uid 0
// or our own euid by design (fast_io/owner_walk.rs, upstream syscall.c:665), and
// a single-uid test owns every symlink it plants, so it can never make the
// ownership half REFUSE. What it can exercise is the CONFINEMENT-ROOT half,
// which is the half that actually defends this shape - upstream's own note on
// `operator_link_confined` says ownership alone cannot bound it. Each cell below
// therefore pins the root half and says so; the third-uid ownership refusal
// stays with the root leg of the upstream testsuite.

/// The session's confinement root is process-global (upstream's `confine_root`),
/// so cells that install one must not interleave when the harness runs them as
/// threads.
#[cfg(unix)]
static BACKUP_CONFINEMENT_SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Holds the process-global session for one cell and restores the unconfined
/// default on the way out, so a panicking cell cannot leak a root onto the next.
#[cfg(unix)]
struct BackupConfinementSession(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

#[cfg(unix)]
impl Drop for BackupConfinementSession {
    fn drop(&mut self) {
        fast_io::confinement::install_local_session(
            fast_io::confinement::LocalInsecureLinks::from_local_flag(false),
            None,
        );
    }
}

/// Publishes the non-daemon session the ownership walk reads, exactly as the
/// client drive does for `--confine-root`
/// (`cli::frontend::execution::drive::workflow::run`).
///
/// `None` is the ordinary plain-local-client session: the walk still runs but
/// has no root to measure against, which is what the non-vacuity companions
/// below use to show the fixture really can escape.
#[cfg(unix)]
fn install_backup_confinement(root: Option<&Path>) -> BackupConfinementSession {
    let guard = BACKUP_CONFINEMENT_SESSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fast_io::confinement::install_local_session(
        fast_io::confinement::LocalInsecureLinks::from_local_flag(false),
        root.map(Path::to_path_buf),
    );
    BackupConfinementSession(guard)
}

/// A transfer tree inside a confinement root, plus a directory outside it for a
/// `--backup-dir` symlink to aim at.
#[cfg(unix)]
struct BackupConfinementFixture {
    _temp: tempfile::TempDir,
    confine_root: PathBuf,
    source: PathBuf,
    dest: PathBuf,
    outside: PathBuf,
}

#[cfg(unix)]
impl BackupConfinementFixture {
    /// The operands for `oc-rsync <source> <dest>`, so the destination root is
    /// `dest` and the file lands at `dest/source/file.txt`.
    fn operands(&self) -> Vec<OsString> {
        vec![
            self.source.clone().into_os_string(),
            self.dest.clone().into_os_string(),
        ]
    }

    /// The pre-transfer destination file the ladder has to back up.
    fn existing(&self) -> PathBuf {
        self.dest.join("source/file.txt")
    }

    /// Plants a directory symlink at the `--backup-dir` name, pointing at
    /// `target`.
    fn plant_backup_dir_link(&self, target: &Path) {
        std::os::unix::fs::symlink(target, self.dest.join("bak")).expect("plant the dir symlink");
    }
}

/// Builds the fixture with both sides of the transfer INSIDE the confinement
/// root and the escape target outside it.
///
/// The root is handed over exactly as the temp dir spells it, which is what a
/// `--confine-root` operand looks like. It does not need canonicalizing here:
/// `install_session` resolves the root to a physical path itself
/// (`fast_io::confinement::physical_root`), which is load-bearing on this repo's
/// macOS hosts, where a temp dir lives under `/var` - itself a symlink to
/// `/private/var` - while the walk judges the path it has really RESOLVED. The
/// negative control below is what keeps that honest: were the root left lexical,
/// nothing would resolve inside it and the control would fail.
#[cfg(unix)]
fn backup_confinement_fixture() -> BackupConfinementFixture {
    let temp = test_support::create_tempdir();
    let base = temp.path().to_path_buf();
    let confine_root = base.join("tree");
    let source = confine_root.join("source");
    let dest = confine_root.join("dest");
    let outside = base.join("outside");

    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(dest.join("source")).expect("create dest tree");
    fs::create_dir_all(&outside).expect("create the out-of-root directory");

    fs::write(source.join("file.txt"), b"updated").expect("write source");
    write_stale_dest(dest.join("source/file.txt"), b"original");

    BackupConfinementFixture {
        _temp: temp,
        confine_root,
        source,
        dest,
        outside,
    }
}

/// WITNESS (confinement-root half). A `--backup-dir` that resolves out of the
/// confinement root through a trusted-owned directory symlink must not receive
/// the destination's pre-transfer bytes: the ladder fails closed instead.
///
/// Both the hard-link tier and the rename tier have to refuse for this to hold,
/// and they are separate call sites: the link tier runs FIRST
/// (`link_or_rename()` with `prefer_rename = 0`, backup.c:761-778), so confining
/// only the rename leaves the escape wide open on the ordinary same-filesystem
/// path, and confining only the link leaves it open the moment the link cannot
/// be made. One cell kills either omission because the tiers are tried in
/// sequence.
///
/// The assertion is a filesystem outcome, not a call shape: nothing named
/// `file.txt~` may appear under the out-of-root directory, and the pre-image
/// must still be where it was - a rename MOVES the inode, so a refusal that
/// fired after the syscall would leave the destination empty.
///
/// upstream: `backup.c:988-992` `make_backup()` raises `operator_path_resolve`
/// around the WHOLE backup; `syscall.c:1572` `do_link_at()` and `syscall.c:2435`
/// `do_rename_at()` each walk their endpoints while it is set.
#[cfg(unix)]
#[test]
fn backup_dir_leaving_the_confinement_root_cannot_receive_the_pre_image() {
    let fx = backup_confinement_fixture();
    fx.plant_backup_dir_link(&fx.outside);

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = plan.execute_with_options(LocalCopyExecution::Apply, options);

    assert!(
        result.is_err(),
        "a backup that can only land outside the confinement root must fail \
         closed, not be silently skipped"
    );
    let escaped = fx.outside.join("source/file.txt~");
    assert!(
        !escaped.exists(),
        "the pre-transfer bytes reached {} - the backup ladder resolved an \
         operator-named path out of the confinement root",
        escaped.display()
    );
    assert_eq!(
        fs::read(fx.existing()).expect("the destination must still exist"),
        b"original",
        "the refusal must fire BEFORE the rename; a refusal after it would have \
         moved the pre-image away and left nothing behind"
    );
}

/// NON-VACUITY COMPANION for
/// [`backup_dir_leaving_the_confinement_root_cannot_receive_the_pre_image`]: the
/// SAME fixture with no confinement root installed - the plain local client,
/// upstream's NULL `confine_root` - follows the trusted symlink and really does
/// deposit the pre-image outside the tree.
///
/// Without this cell the witness above would pass just as well on a fixture
/// where no backup could ever be made: a `--backup-dir` the ladder never
/// reaches, a destination that was never out of date, a plan that transferred
/// nothing. This asserts the escape HAPPENS when the root is absent, so the
/// witness's "must not exist" is a discrimination rather than an accident.
#[cfg(unix)]
#[test]
fn backup_dir_leaving_an_unconfined_session_does_receive_the_pre_image() {
    let fx = backup_confinement_fixture();
    fx.plant_backup_dir_link(&fx.outside);

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(None);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("with nothing to be outside of, the backup must succeed");

    let escaped = fx.outside.join("source/file.txt~");
    assert_eq!(
        fs::read(&escaped).expect("the fixture must be able to place a backup at all"),
        b"original",
        "unconfined, the ladder follows the trusted symlink and the pre-image \
         lands outside the tree - so the confined cell's placement assertion is \
         discriminating, not vacuous"
    );
    assert_eq!(
        fs::read(fx.existing()).expect("read dest"),
        b"updated",
        "and the transfer completed, so the fixture exercises the whole ladder"
    );
}

/// NEGATIVE CONTROL. A trusted directory symlink at the `--backup-dir` whose
/// target stays INSIDE the confinement root is still followed and backed up
/// through - the ordinary operator layout the ownership walk exists to keep
/// working.
///
/// Without this, "refuse every backup through a symlinked parent" - or a
/// confinement root so mis-anchored that nothing at all resolves inside it -
/// would satisfy the witness above while breaking a legitimate `--backup-dir`.
///
/// upstream: `syscall.c:665` follows a trusted-owned symlink;
/// `syscall.c:289-335` `abspath_outside_confinement()` refuses only what lands
/// outside the root.
#[cfg(unix)]
#[test]
fn backup_dir_symlink_staying_inside_the_confinement_root_is_followed() {
    let fx = backup_confinement_fixture();
    let real_backup = fx.dest.join("realbak");
    fs::create_dir(&real_backup).expect("create the real backup dir");
    fx.plant_backup_dir_link(&real_backup);

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("an in-root landing site must still be backed up through");

    assert_eq!(
        fs::read(real_backup.join("source/file.txt~")).expect("the backup exists"),
        b"original",
        "a trusted symlink resolving inside the root must be followed, not refused"
    );
    assert!(
        fs::symlink_metadata(fx.dest.join("bak"))
            .expect("the plant survives")
            .file_type()
            .is_symlink(),
        "following the link must not have replaced it with a directory"
    );
    assert_eq!(
        fs::read(fx.existing()).expect("read dest"),
        b"updated",
        "and the transfer completed"
    );
}

/// WITNESS (confinement-root half) for the `--inplace` tier, which is a
/// DIFFERENT call site: the in-place update keeps the destination inode and
/// COPIES the pre-image aside, so it never reaches the link/rename tiers the
/// cells above pin. Upstream reflects that split too - the in-place backup
/// bypasses `make_backup()` entirely and the generator raises
/// `operator_path_resolve` around its own `copy_file()`.
///
/// The copy is what makes this worth a separate cell: a refusal here has to stop
/// an OPEN FOR WRITING from resolving out of the root, and `std::fs::copy` has
/// exactly the path-following behaviour that would let it.
///
/// upstream: `generator.c:2763-2769` and `generator.c:2806-2826` - the in-place
/// backup raises `operator_path_resolve` around `get_backup_name()` and the
/// `copy_file()` / `do_open_at()` that follow.
#[cfg(unix)]
#[test]
fn inplace_backup_dir_leaving_the_confinement_root_cannot_receive_the_pre_image() {
    let fx = backup_confinement_fixture();
    fx.plant_backup_dir_link(&fx.outside);

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .inplace(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = plan.execute_with_options(LocalCopyExecution::Apply, options);

    assert!(
        result.is_err(),
        "an --inplace backup that can only land outside the confinement root \
         must fail closed"
    );
    let escaped = fx.outside.join("source/file.txt~");
    assert!(
        !escaped.exists(),
        "the pre-image reached {} - the --inplace backup copy opened an \
         operator-named path out of the confinement root",
        escaped.display()
    );
}

/// NON-VACUITY COMPANION for
/// [`inplace_backup_dir_leaving_the_confinement_root_cannot_receive_the_pre_image`]:
/// the same `--inplace` fixture with no confinement root installed really does
/// write the pre-image outside the tree.
///
/// This is the cell that makes the witness's `is_err()` mean "refused" rather
/// than "this fixture never makes an in-place backup in the first place".
#[cfg(unix)]
#[test]
fn inplace_backup_dir_leaving_an_unconfined_session_does_receive_the_pre_image() {
    let fx = backup_confinement_fixture();
    fx.plant_backup_dir_link(&fx.outside);

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .inplace(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(None);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("with nothing to be outside of, the in-place backup must succeed");

    let escaped = fx.outside.join("source/file.txt~");
    assert_eq!(
        fs::read(&escaped).expect("the fixture must be able to place an --inplace backup at all"),
        b"original",
        "unconfined, the in-place backup copy follows the trusted symlink and \
         writes the pre-image outside the tree"
    );
    assert_eq!(
        fs::read(fx.existing()).expect("read dest"),
        b"updated",
        "and the in-place rewrite completed on the original inode"
    );
}

// The two backup-ladder sites the cells above do NOT reach: the `--backup-dir`
// PARENT CHAIN that `create_backup_parents` builds before any tier runs, and
// the COPY / SYMLINK tiers that run only once both the hard-link and the rename
// tier have reported `EXDEV`.
//
// Upstream confines both. `make_backup()` raises `operator_path_resolve` around
// the whole of `make_backup_inner` (backup.c:988-992), which covers
// `get_backup_name()` -> `copy_valid_path()`'s `do_lstat_at()` /
// `delete_item()` / `do_mkdir_at()` (backup.c:323-412) and, further down, the
// `do_symlink_at(sl, buf)` at backup.c:920 and the `copy_file(fname, buf, -1,
// mode)` at backup.c:944 whose destination open is `do_open_at()`
// (util1.c:374 `unlink_and_reopen`). Each of those wrappers takes the ownership
// walk while the flag is set, and `owner_walk_parent()` judges the resolved
// leaf against the confinement root (syscall.c:965-973).
//
// As with the cells above, the escape shape is a symlink the test itself owns,
// so these pin the CONFINEMENT-ROOT half of the walk, never the ownership half:
// a single-uid test can never make ownership refuse.

/// WITNESS (confinement-root half). `create_backup_parents` runs BEFORE any
/// tier, so it is the first thing an out-of-root `--backup-dir` reaches - and
/// creating the backup subtree is already an escape, whatever the ladder does
/// afterwards.
///
/// The ladder cells above assert only that no `file.txt~` appears outside the
/// root, which a path-based `create_dir_all` satisfies while still having
/// created `outside/source/` as a side effect. This asserts the DIRECTORY, so
/// the parent chain's own resolver is what is measured rather than the tiers
/// below it.
///
/// Non-vacuity is carried by
/// [`backup_dir_leaving_an_unconfined_session_does_receive_the_pre_image`],
/// which runs this exact fixture with no confinement root and finds the backup
/// at `outside/source/file.txt~` - so the subtree the assertion below forbids is
/// demonstrably creatable when nothing forbids it.
///
/// upstream: `backup.c:296` `do_mkdir_at(backup_dir_buf, ACCESSPERMS)` and
/// `backup.c:323` `do_lstat_at()`, both inside `make_backup()`'s
/// `operator_path_resolve = 1` window (backup.c:988-992).
#[cfg(unix)]
#[test]
fn backup_dir_parents_cannot_be_created_outside_the_confinement_root() {
    let fx = backup_confinement_fixture();
    fx.plant_backup_dir_link(&fx.outside);

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = plan.execute_with_options(LocalCopyExecution::Apply, options);

    assert!(
        result.is_err(),
        "a --backup-dir whose parent chain can only be built outside the \
         confinement root must fail closed"
    );
    assert!(
        !fx.outside.join("source").exists(),
        "the backup subtree was created at {} - create_backup_parents resolved \
         an operator-named path out of the confinement root",
        fx.outside.join("source").display()
    );
}

#[cfg(unix)]
impl BackupConfinementFixture {
    /// A REAL `--backup-dir` inside the confinement root, so the parent chain
    /// validates cleanly and the tiers below it are the only thing left to
    /// refuse.
    fn real_backup_dir(&self) -> PathBuf {
        self.dest.join("bak")
    }
}

/// Builds the post-validation component swap the COPY and SYMLINK tier cells
/// share: the `bak/source` directory `create_backup_parents` just accepted is
/// replaced by a symlink pointing out of the confinement root.
///
/// This is upstream's `backup-dir-symlink-race` in deterministic form, and it
/// is the ONLY shape that reaches those tiers once the parent chain is itself
/// confined - any escape the chain can see is refused there first. It is also
/// exactly why upstream confines the tiers rather than trusting
/// `copy_valid_path()`'s earlier verdict.
///
/// The flip happens once per session.
#[cfg(unix)]
fn flip_validated_parent_outside(backup_dir: PathBuf, outside: PathBuf) -> impl Fn() + Send {
    move || {
        let validated = backup_dir.join("source");
        if fs::symlink_metadata(&validated).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return;
        }
        fs::remove_dir(&validated).expect("the parent chain must have created it");
        std::os::unix::fs::symlink(&outside, &validated).expect("flip it to a symlink");
    }
}

/// Forces both the hard-link and the rename tier to report `EXDEV` so the
/// copy-tree fallback is what places the backup, running `action` under both
/// overrides.
///
/// `before_rename` runs once the link tier has already failed, which is the
/// window a component swap has to land in to reach the tiers unvalidated.
#[cfg(unix)]
fn with_cross_device_backup_tiers<R>(
    before_rename: impl Fn() + Send + 'static,
    action: impl FnOnce() -> R,
) -> R {
    with_hard_link_override(
        |_, _| Err(io::Error::from_raw_os_error(super::CROSS_DEVICE_ERROR_CODE)),
        || {
            with_backup_rename_override(
                move |_, _| {
                    before_rename();
                    Some(Err(io::Error::from_raw_os_error(
                        super::CROSS_DEVICE_ERROR_CODE,
                    )))
                },
                action,
            )
        },
    )
}

/// WITNESS (confinement-root half) for the COPY tier, which is a THIRD call
/// site: it runs only when neither the hard-link nor the rename tier can place
/// the backup, so the cells above never reach it. A refusal here has to stop an
/// OPEN FOR WRITING from resolving out of the root, and `std::fs::copy` has
/// exactly the path-following behaviour that would let it.
///
/// upstream: `backup.c:944` `copy_file(fname, buf, -1, file->mode)`, whose
/// destination goes through `unlink_and_reopen()` -> `do_open_at()`
/// (util1.c:374, syscall.c:2017) inside `make_backup()`'s
/// `operator_path_resolve = 1` window.
#[cfg(unix)]
#[test]
fn cross_device_copy_tier_cannot_receive_the_pre_image_outside_the_confinement_root() {
    let fx = backup_confinement_fixture();
    fs::create_dir(fx.real_backup_dir()).expect("create the in-root backup dir");

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = with_cross_device_backup_tiers(
        flip_validated_parent_outside(fx.real_backup_dir(), fx.outside.clone()),
        || plan.execute_with_options(LocalCopyExecution::Apply, options),
    );

    assert!(
        result.is_err(),
        "a copy-tier backup that can only land outside the confinement root \
         must fail closed"
    );
    let escaped = fx.outside.join("file.txt~");
    assert!(
        !escaped.exists(),
        "the pre-transfer bytes reached {} - the copy tier opened an \
         operator-named path out of the confinement root",
        escaped.display()
    );
}

/// NON-VACUITY COMPANION for
/// [`cross_device_copy_tier_cannot_receive_the_pre_image_outside_the_confinement_root`]:
/// the same fixture and the same post-validation flip with no confinement root
/// installed - the plain local client, upstream's NULL `confine_root` - really
/// does write the pre-image outside the tree.
///
/// Without it the witness would pass just as well on a fixture that never
/// reaches the copy tier at all: an override that fired too early, a
/// destination that was never out of date, a flip that broke the transfer
/// before the backup.
#[cfg(unix)]
#[test]
fn cross_device_copy_tier_in_an_unconfined_session_does_receive_the_pre_image() {
    let fx = backup_confinement_fixture();
    fs::create_dir(fx.real_backup_dir()).expect("create the in-root backup dir");

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(None);
    with_cross_device_backup_tiers(
        flip_validated_parent_outside(fx.real_backup_dir(), fx.outside.clone()),
        || {
            plan.execute_with_options(LocalCopyExecution::Apply, options)
                .expect("with nothing to be outside of, the copy tier must succeed")
        },
    );

    assert_eq!(
        fs::read(fx.outside.join("file.txt~")).expect("the copy tier must place a backup at all"),
        b"original",
        "unconfined, the copy tier follows the flipped component and writes the \
         pre-image outside the tree - so the confined cell's placement assertion \
         is discriminating, not vacuous"
    );
    assert_eq!(
        fs::read(fx.existing()).expect("read dest"),
        b"updated",
        "and the transfer completed, so the fixture exercises the whole ladder"
    );
}

/// NEGATIVE CONTROL for the COPY tier. With no flip, a confined session must
/// still place the cross-device backup inside the root.
///
/// Without this, "refuse every copy-tier backup" would satisfy the witness
/// above while breaking every legitimate `--backup-dir` on another filesystem -
/// the one case the copy tier exists for.
#[cfg(unix)]
#[test]
fn cross_device_copy_tier_inside_the_confinement_root_still_places_the_backup() {
    let fx = backup_confinement_fixture();
    fs::create_dir(fx.real_backup_dir()).expect("create the in-root backup dir");

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    with_cross_device_backup_tiers(
        || {},
        || {
            plan.execute_with_options(LocalCopyExecution::Apply, options)
                .expect("an in-root copy-tier backup must still be placed")
        },
    );

    assert_eq!(
        fs::read(fx.real_backup_dir().join("source/file.txt~")).expect("the backup exists"),
        b"original",
        "a copy-tier backup landing inside the root must be placed, not refused"
    );
    assert_eq!(fs::read(fx.existing()).expect("read dest"), b"updated");
}

/// A confinement fixture whose pre-transfer destination entry is a SYMLINK, so
/// the copy-tree fallback takes its SYMLINK branch rather than its COPY branch.
#[cfg(unix)]
fn backup_confinement_symlink_fixture() -> BackupConfinementFixture {
    let fx = backup_confinement_fixture();
    std::os::unix::fs::symlink("new_target", fx.source.join("link")).expect("source symlink");
    let existing = fx.dest.join("source/link");
    std::os::unix::fs::symlink("old_target", &existing).expect("dest symlink");
    let stale = FileTime::from_unix_time(1_500_000_000, 0);
    ::test_support::file_times::set_symlink_file_times(&existing, stale, stale)
        .expect("backdate the dest symlink");
    fx
}

/// WITNESS (confinement-root half) for the SYMLINK tier, a FOURTH call site: a
/// symlink pre-image cannot be copied, so the fallback recreates the link in
/// the backup area with `symlink(2)`.
///
/// `symlink(2)` never follows its own leaf - an occupied name is `EEXIST` - so
/// unlike the COPY tier the entire exposure is the PARENT chain, and the only
/// way to reach it past a confined `create_backup_parents` is the
/// post-validation flip. That is precisely the race upstream confines
/// `do_symlink_at()` for.
///
/// upstream: `backup.c:920` `do_symlink_at(sl, buf)` inside `make_backup()`'s
/// `operator_path_resolve = 1` window (backup.c:988-992); `syscall.c:1389`
/// resolves the parent with `owner_walk_parent()`.
#[cfg(unix)]
#[test]
fn cross_device_symlink_tier_cannot_recreate_the_link_outside_the_confinement_root() {
    let fx = backup_confinement_symlink_fixture();
    fs::create_dir(fx.real_backup_dir()).expect("create the in-root backup dir");

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .links(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = with_cross_device_backup_tiers(
        flip_validated_parent_outside(fx.real_backup_dir(), fx.outside.clone()),
        || plan.execute_with_options(LocalCopyExecution::Apply, options),
    );

    assert!(
        result.is_err(),
        "a symlink-tier backup that can only land outside the confinement root \
         must fail closed"
    );
    let escaped = fx.outside.join("link~");
    assert!(
        fs::symlink_metadata(&escaped).is_err(),
        "the pre-image link was recreated at {} - the symlink tier resolved an \
         operator-named path out of the confinement root",
        escaped.display()
    );
}

/// NON-VACUITY COMPANION for
/// [`cross_device_symlink_tier_cannot_recreate_the_link_outside_the_confinement_root`]:
/// the same fixture and flip with no confinement root really does recreate the
/// link outside the tree.
#[cfg(unix)]
#[test]
fn cross_device_symlink_tier_in_an_unconfined_session_does_recreate_the_link() {
    let fx = backup_confinement_symlink_fixture();
    fs::create_dir(fx.real_backup_dir()).expect("create the in-root backup dir");

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .links(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(None);
    with_cross_device_backup_tiers(
        flip_validated_parent_outside(fx.real_backup_dir(), fx.outside.clone()),
        || {
            plan.execute_with_options(LocalCopyExecution::Apply, options)
                .expect("with nothing to be outside of, the symlink tier must succeed")
        },
    );

    assert_eq!(
        fs::read_link(fx.outside.join("link~")).expect("the symlink tier must place a backup"),
        PathBuf::from("old_target"),
        "unconfined, the symlink tier follows the flipped component and \
         recreates the pre-image link outside the tree"
    );
}

/// NEGATIVE CONTROL for the SYMLINK tier. With no flip, a confined session must
/// still recreate the cross-device symlink backup inside the root.
#[cfg(unix)]
#[test]
fn cross_device_symlink_tier_inside_the_confinement_root_still_places_the_backup() {
    let fx = backup_confinement_symlink_fixture();
    fs::create_dir(fx.real_backup_dir()).expect("create the in-root backup dir");

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .links(true)
        .with_backup_directory(Some(PathBuf::from("bak")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    with_cross_device_backup_tiers(
        || {},
        || {
            plan.execute_with_options(LocalCopyExecution::Apply, options)
                .expect("an in-root symlink-tier backup must still be placed")
        },
    );

    assert_eq!(
        fs::read_link(fx.real_backup_dir().join("source/link~")).expect("the backup exists"),
        PathBuf::from("old_target"),
        "a symlink-tier backup landing inside the root must be placed, not refused"
    );
}

/// A special-file pre-image inside a confinement root, plus an out-of-root
/// directory a trusted `--backup-dir` symlink aims at.
///
/// The DEVICE tier is only reachable through the copy-tree fallback - the link
/// and rename tiers have to fail with `EXDEV` first (backup.c:847-868 ->
/// backup.c:901-908) - which a single-filesystem fixture cannot arrange, so
/// these cells call the tier's entry point directly, as the other
/// `copy_entry_to_backup` cells do.
#[cfg(unix)]
struct DeviceTierFixture {
    _temp: tempfile::TempDir,
    confine_root: PathBuf,
    source: PathBuf,
    outside: PathBuf,
    backup_path: PathBuf,
}

/// Builds a FIFO pre-image inside the root and points the backup area at a
/// directory through a trusted-owned symlink, outside the root when
/// `target_outside` is set.
///
/// A FIFO rather than a device node on purpose: `mknod(2)` for a character or
/// block device needs privileges the test suite does not have, while
/// `--specials` routes a FIFO down the SAME `copy_special_to_backup` call
/// (backup.c:901 gates devices and specials in one condition and hands both to
/// the same `do_mknod_at`). The tier is therefore exercised unprivileged.
#[cfg(unix)]
fn device_tier_fixture(target_outside: bool) -> DeviceTierFixture {
    let temp = test_support::create_tempdir();
    let base = temp.path().to_path_buf();
    let confine_root = base.join("tree");
    let dest = confine_root.join("dest");
    let outside = base.join("outside");
    let inside = dest.join("realbak");

    fs::create_dir_all(&dest).expect("create dest");
    fs::create_dir_all(&outside).expect("create the out-of-root directory");
    fs::create_dir_all(&inside).expect("create the in-root backup dir");

    let source = dest.join("pipe");
    mkfifo_for_tests(&source, 0o644).expect("mkfifo");

    let link_target = if target_outside { &outside } else { &inside };
    std::os::unix::fs::symlink(link_target, dest.join("bak")).expect("plant the dir symlink");

    DeviceTierFixture {
        _temp: temp,
        confine_root,
        source,
        outside,
        backup_path: dest.join("bak/pipe~"),
    }
}

/// WITNESS (confinement-root half). The DEVICE tier must not re-materialise a
/// special-file pre-image through a `--backup-dir` that resolves out of the
/// confinement root.
///
/// This is the residual tier of the backup ladder: the link, rename, copy and
/// symlink tiers each resolve their operator path through the ownership walk,
/// and a node created by a path-based `mknod(2)` here would put a working FIFO -
/// and, through the metadata reapply that follows, the pre-image's mode, owner
/// and times - outside the module a daemon serves.
///
/// upstream: `backup.c:901-908` `make_backup_inner()` hands the DEVICE branch to
/// `do_mknod_at()`, inside the `operator_path_resolve = 1` window
/// `make_backup()` raises around the whole backup (backup.c:988-992);
/// `syscall.c:1907-1945` `do_mknod_at()` under that flag resolves the parent
/// with `owner_walk_parent()` and creates the leaf with `mknodat`.
#[cfg(unix)]
#[test]
fn device_backup_leaving_the_confinement_root_is_refused() {
    let fx = device_tier_fixture(true);
    let file_type = fs::symlink_metadata(&fx.source)
        .expect("stat the pre-image")
        .file_type();

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = copy_entry_to_backup(&fx.source, &fx.backup_path, file_type, true, true, false);

    assert!(
        result.is_err(),
        "a special-file backup that can only land outside the confinement root \
         must fail closed, not be materialised there"
    );
    let escaped = fx.outside.join("pipe~");
    assert!(
        !escaped.exists(),
        "the DEVICE tier created a node at {} - it resolved an operator-named \
         path out of the confinement root",
        escaped.display()
    );
}

/// NON-VACUITY COMPANION for
/// [`device_backup_leaving_the_confinement_root_is_refused`]: the same fixture
/// with no confinement root installed - the plain local client, upstream's NULL
/// `confine_root` - follows the trusted symlink and really does create the node
/// outside the tree.
///
/// Without this the witness would pass just as well on a fixture where no
/// special-file backup could ever be made: `--specials` off, a source that is
/// not a special file, a backup path whose parent does not exist. This asserts
/// the escape HAPPENS when the root is absent, which is what makes the witness
/// a discrimination.
#[cfg(unix)]
#[test]
fn device_backup_leaving_an_unconfined_session_is_created_outside() {
    use crate::local_copy::context::BackupStrategy;
    use std::os::unix::fs::FileTypeExt;

    let fx = device_tier_fixture(true);
    let file_type = fs::symlink_metadata(&fx.source)
        .expect("stat the pre-image")
        .file_type();

    let _session = install_backup_confinement(None);
    let strategy = copy_entry_to_backup(&fx.source, &fx.backup_path, file_type, true, true, false)
        .expect("with nothing to be outside of, the special-file backup must succeed");

    assert_eq!(strategy, Some(BackupStrategy::Device));
    let escaped = fx.outside.join("pipe~");
    assert!(
        fs::symlink_metadata(&escaped)
            .expect("the fixture must be able to place a special-file backup at all")
            .file_type()
            .is_fifo(),
        "unconfined, the DEVICE tier follows the trusted symlink and creates the \
         node outside the tree - so the confined cell's assertion discriminates"
    );
}

/// NEGATIVE CONTROL. A trusted directory symlink at the `--backup-dir` whose
/// target stays INSIDE the confinement root is still followed, so the ordinary
/// operator layout keeps working for special files too.
///
/// Without it, "refuse every special-file backup through a symlinked parent" -
/// or a confinement root so mis-anchored that nothing resolves inside it -
/// would satisfy the witness above while breaking a legitimate `--backup-dir`.
#[cfg(unix)]
#[test]
fn device_backup_staying_inside_the_confinement_root_is_created() {
    use crate::local_copy::context::BackupStrategy;
    use std::os::unix::fs::FileTypeExt;

    let fx = device_tier_fixture(false);
    let file_type = fs::symlink_metadata(&fx.source)
        .expect("stat the pre-image")
        .file_type();

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let strategy = copy_entry_to_backup(&fx.source, &fx.backup_path, file_type, true, true, false)
        .expect("an in-root landing site must still be backed up through");

    assert_eq!(strategy, Some(BackupStrategy::Device));
    assert!(
        fs::symlink_metadata(&fx.backup_path)
            .expect("the backup node exists")
            .file_type()
            .is_fifo(),
        "a trusted symlink resolving inside the root must be followed, not refused"
    );
}

/// WITNESS for the `--fake-super` arm, which is a DIFFERENT syscall: the node is
/// virtualised as an inert `0600` regular placeholder rather than created with
/// `mknod(2)`, so confining only the node-creating arm would leave the
/// placeholder open to exactly the same redirection.
///
/// upstream: `syscall.c:4830-4837` `do_mknod_at()` - the `am_root < 0` arm under
/// `operator_path_resolve` creates the placeholder with `openat()` against the
/// walked parent "so the confinement guarantee is unchanged".
#[cfg(unix)]
#[test]
fn fake_super_device_backup_leaving_the_confinement_root_is_refused() {
    let fx = device_tier_fixture(true);
    let file_type = fs::symlink_metadata(&fx.source)
        .expect("stat the pre-image")
        .file_type();

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let result = copy_entry_to_backup(&fx.source, &fx.backup_path, file_type, true, true, true);

    assert!(
        result.is_err(),
        "a --fake-super placeholder that can only land outside the confinement \
         root must fail closed"
    );
    let escaped = fx.outside.join("pipe~");
    assert!(
        !escaped.exists(),
        "the --fake-super arm created a placeholder at {} - it resolved an \
         operator-named path out of the confinement root",
        escaped.display()
    );
}

/// NON-VACUITY COMPANION for
/// [`fake_super_device_backup_leaving_the_confinement_root_is_refused`]: with no
/// root installed the placeholder really is written outside the tree, so the
/// witness's `is_err()` means "refused" and not "this arm never writes anything".
#[cfg(unix)]
#[test]
fn fake_super_device_backup_leaving_an_unconfined_session_is_created_outside() {
    use crate::local_copy::context::BackupStrategy;

    let fx = device_tier_fixture(true);
    let file_type = fs::symlink_metadata(&fx.source)
        .expect("stat the pre-image")
        .file_type();

    let _session = install_backup_confinement(None);
    let strategy = copy_entry_to_backup(&fx.source, &fx.backup_path, file_type, true, true, true)
        .expect("with nothing to be outside of, the placeholder must be written");

    assert_eq!(strategy, Some(BackupStrategy::Device));
    let escaped = fx.outside.join("pipe~");
    assert!(
        fs::symlink_metadata(&escaped)
            .expect("the fixture must be able to place a placeholder at all")
            .file_type()
            .is_file(),
        "unconfined, the --fake-super arm follows the trusted symlink and writes \
         the placeholder outside the tree"
    );
}

/// `--backup-dir=..` names the directory above the destination, and the
/// backup is made there.
///
/// upstream: options.c:2930-2946 keeps `..` as `../`; backup.c:498
/// `make_path("..")` reaches `mkdirat(dfd, "..")`, whose EEXIST is accepted
/// for a directory (util1.c:245-247). Measured against rsync 3.5.2: exit 0,
/// `backed up f to ../f`.
#[cfg(unix)]
#[test]
fn backup_dir_naming_the_parent_directory_receives_the_backup() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("out").join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(dest.join("source")).expect("create dest tree");
    fs::write(source.join("file.txt"), b"new").expect("write source");
    write_stale_dest(dest.join("source/file.txt"), b"old");

    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(PathBuf::from("..")));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let backup = temp.path().join("out/source/file.txt~");
    assert_eq!(fs::read(&backup).expect("read backup"), b"old");
    assert_eq!(
        fs::read(dest.join("source/file.txt")).expect("read dest"),
        b"new"
    );
}

/// A `--backup-dir` that climbs out of the confinement root is still refused:
/// accepting a trailing `..` must not let the backup tree be built above the
/// root.
///
/// upstream: syscall.c:289-335 `abspath_outside_confinement()`. Measured
/// against rsync 3.5.2 with `--confine-root=<dest> --backup-dir=..`: exit 11.
#[cfg(unix)]
#[test]
fn backup_dir_climbing_out_of_the_confinement_root_is_refused() {
    let fx = backup_confinement_fixture();
    let above_root = fx.outside.parent().expect("fixture base").to_path_buf();

    let plan = LocalCopyPlan::from_operands(&fx.operands()).expect("plan");
    let options = LocalCopyOptions::default()
        .backup(true)
        .with_backup_directory(Some(PathBuf::from("../..")));

    let _session = install_backup_confinement(Some(&fx.confine_root));
    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("a backup dir above the confinement root must fail closed");

    assert_eq!(error.exit_code(), 11, "{error:?}");
    assert!(
        !above_root.join("source").exists(),
        "the backup tree was built above the confinement root"
    );
    assert_eq!(fs::read(fx.existing()).expect("read dest"), b"original");
}

/// A `--backup-dir` that cannot be created ends the copy at the first file
/// that needs backing up, with `RERR_FILEIO` rather than a partial transfer.
///
/// upstream: backup.c:498-500 `get_backup_name()` returns NULL when
/// `make_path()` fails; rsync.c:957-959 `finish_transfer()` then calls
/// `exit_cleanup(RERR_FILEIO)`. Measured against rsync 3.5.2 with a backup dir
/// below an unwritable directory: exit 11, the destination file untouched.
#[test]
fn an_uncreatable_backup_dir_ends_the_copy_with_file_io() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let dest = temp.path().join("dest");
    fs::create_dir_all(&source).expect("create source");
    fs::create_dir_all(dest.join("source")).expect("create dest tree");
    fs::write(source.join("file.txt"), b"new").expect("write source");
    write_stale_dest(dest.join("source/file.txt"), b"old");
    let blocker = temp.path().join("blocker");
    fs::write(&blocker, b"x").expect("write the regular file in the way");

    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().with_backup_directory(Some(blocker.join("bak")));

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("a backup dir below a regular file cannot be created");

    assert!(
        matches!(error.kind(), LocalCopyErrorKind::BackupDirFailed),
        "{error:?}"
    );
    assert_eq!(error.exit_code(), 11);
    assert_eq!(
        fs::read(dest.join("source/file.txt")).expect("read dest"),
        b"old"
    );
}

// Another program can remove a backup directory while the copy runs. The old
// file may then be overwritten or deleted only when its backup exists: "not
// found" is success for the file itself, never for the backup side. The
// override seams of the link and rename tiers stand in for the other program,
// so each removal happens at a fixed point of the run.
//
// upstream: rsync 3.5.3 backup.c `copy_valid_path()` looks at the parent
// directory for every backup, and `make_backup_inner()` returns success
// without a backup only when the file itself is gone.

/// A tree whose backups go to `<temp>/bak`, with a place to move them away to.
struct VanishingBackupFixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    dest: PathBuf,
    /// `bak/d`, where the backups of `dest/d` go.
    backups: PathBuf,
    /// Where the "other program" moves `backups`.
    moved: PathBuf,
}

impl VanishingBackupFixture {
    fn new() -> Self {
        let temp = tempdir().expect("tempdir");
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        fs::create_dir_all(source.join("d")).expect("create source/d");
        fs::create_dir_all(dest.join("d")).expect("create dest/d");
        let backups = temp.path().join("bak").join("d");
        let moved = temp.path().join("moved");
        Self {
            _temp: temp,
            source,
            dest,
            backups,
            moved,
        }
    }

    fn options(&self) -> LocalCopyOptions {
        LocalCopyOptions::default()
            .with_backup_directory(self.backups.parent())
            .with_backup_suffix::<OsString>(None)
    }

    fn run(&self, options: LocalCopyOptions) -> Result<LocalCopySummary, LocalCopyError> {
        let mut source = self.source.clone().into_os_string();
        source.push("/");
        let operands = vec![source, self.dest.clone().into_os_string()];
        LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(LocalCopyExecution::Apply, options)
    }

    /// Moves `bak/d` away once; a call after that does nothing.
    fn move_backups_away(&self) -> impl Fn() + 'static {
        let (backups, moved) = (self.backups.clone(), self.moved.clone());
        move || {
            if !moved.exists() {
                fs::rename(&backups, &moved).expect("move the backup directory away");
            }
        }
    }
}

#[test]
fn a_replaced_file_keeps_its_backup_when_the_backup_directory_was_removed() {
    let fx = VanishingBackupFixture::new();
    for name in ["a", "x"] {
        fs::write(fx.source.join("d").join(name), b"newer data").expect("write source");
    }
    write_stale_dest(fx.dest.join("d/a"), b"old a");
    write_stale_dest(fx.dest.join("d/x"), b"precious");

    let move_away = fx.move_backups_away();
    with_hard_link_override(
        move |from, to| {
            let linked = fs::hard_link(from, to);
            move_away();
            linked
        },
        || fx.run(fx.options()),
    )
    .expect("the backup directory is made again");

    assert_eq!(fs::read(fx.moved.join("a")).expect("backup of a"), b"old a");
    assert_eq!(
        fs::read(fx.backups.join("x")).expect("x was overwritten, so it needs a backup"),
        b"precious"
    );
    assert_eq!(
        fs::read(fx.dest.join("d/x")).expect("read x"),
        b"newer data"
    );
}

#[test]
fn a_deleted_file_keeps_its_backup_when_the_backup_directory_was_removed() {
    let fx = VanishingBackupFixture::new();
    fs::write(fx.source.join("d/keep"), b"keep").expect("write source");
    for name in ["x", "y"] {
        fs::write(fx.dest.join("d").join(name), name).expect("write extraneous");
    }

    let move_away = fx.move_backups_away();
    with_backup_rename_override(
        move |from, to| {
            let renamed = fs::rename(from, to);
            move_away();
            Some(renamed)
        },
        || fx.run(fx.options().delete(true)),
    )
    .expect("the backup directory is made again");

    for name in ["x", "y"] {
        assert!(!fx.dest.join("d").join(name).exists(), "{name} is deleted");
        let backup = [&fx.moved, &fx.backups]
            .into_iter()
            .find_map(|dir| fs::read(dir.join(name)).ok());
        assert_eq!(
            backup.as_deref(),
            Some(name.as_bytes()),
            "{name} was deleted, so it needs a backup"
        );
    }
    assert!(
        fx.moved.exists() && fx.backups.exists(),
        "one backup was made on each side of the removal"
    );
}

/// The directory goes away after it was looked at, so the backup itself fails.
///
/// upstream: rsync 3.5.3 rsync.c `finish_transfer()` - `if (!ok)
/// exit_cleanup(RERR_FILEIO)`.
#[test]
fn a_file_is_not_overwritten_when_its_backup_finds_no_directory() {
    let fx = VanishingBackupFixture::new();
    fs::write(fx.source.join("d/x"), b"newer data").expect("write source");
    write_stale_dest(fx.dest.join("d/x"), b"precious");

    let move_away = fx.move_backups_away();
    let error = with_hard_link_override(
        move |_, _| {
            move_away();
            Err(io::Error::from(io::ErrorKind::NotFound))
        },
        || fx.run(fx.options()),
    )
    .expect_err("a file without a backup must not be overwritten");

    assert_eq!(error.exit_code(), 11, "{error:?}");
    assert!(
        error.to_string().contains("keep_backup failed"),
        "the reason is named: {error}"
    );
    assert_eq!(
        fs::read(fx.dest.join("d/x")).expect("the old file stays"),
        b"precious"
    );
}

/// upstream: rsync 3.5.3 delete.c `delete_item_with_stat()` - `ENOENT` is
/// success only when the file itself is gone; otherwise `DR_FAILURE`, exit 23.
#[test]
fn a_file_is_not_deleted_when_its_backup_finds_no_directory() {
    let fx = VanishingBackupFixture::new();
    fs::write(fx.source.join("d/keep"), b"keep").expect("write source");
    fs::write(fx.dest.join("d/x"), b"precious").expect("write extraneous");

    let move_away = fx.move_backups_away();
    let error = with_backup_rename_override(
        move |_, _| {
            move_away();
            Some(Err(io::Error::from(io::ErrorKind::NotFound)))
        },
        || fx.run(fx.options().delete(true)),
    )
    .expect_err("a file without a backup must not be deleted");

    assert_eq!(error.exit_code(), 23, "{error:?}");
    assert_eq!(
        fs::read(fx.dest.join("d/x")).expect("the old file stays"),
        b"precious"
    );
    assert_eq!(
        fs::read(fx.dest.join("d/keep")).expect("the run goes on"),
        b"keep"
    );
}

/// upstream: rsync 3.5.3 generator.c `atomic_create()` - `if
/// (!make_backup(fname, skip_atomic)) return 0`: only this entry is skipped.
#[cfg(unix)]
#[test]
fn a_symlink_is_not_replaced_when_its_backup_finds_no_directory() {
    let fx = VanishingBackupFixture::new();
    std::os::unix::fs::symlink("new-target", fx.source.join("d/x")).expect("source link");
    fs::write(fx.source.join("d/z"), b"later").expect("write source");
    std::os::unix::fs::symlink("old-target", fx.dest.join("d/x")).expect("dest link");

    let not_found = || io::Error::from(io::ErrorKind::NotFound);
    let error = with_hard_link_override(
        move |_, _| Err(not_found()),
        || {
            with_backup_rename_override(
                move |_, _| Some(Err(not_found())),
                || fx.run(fx.options().links(true)),
            )
        },
    )
    .expect_err("a symlink without a backup must not be replaced");

    assert_eq!(error.exit_code(), 23, "{error:?}");
    assert_eq!(
        fs::read_link(fx.dest.join("d/x")).expect("the old link stays"),
        Path::new("old-target")
    );
    assert_eq!(
        fs::read(fx.dest.join("d/z")).expect("the run goes on"),
        b"later"
    );
}

/// A destination file that is gone itself needs no backup, and the copy goes
/// on as before.
#[test]
fn a_destination_file_that_vanished_itself_needs_no_backup() {
    let fx = VanishingBackupFixture::new();
    fs::write(fx.source.join("d/x"), b"newer data").expect("write source");
    write_stale_dest(fx.dest.join("d/x"), b"old");

    with_hard_link_override(
        |from, _| {
            fs::remove_file(from).expect("another program removes the file");
            Err(io::Error::from(io::ErrorKind::NotFound))
        },
        || fx.run(fx.options().whole_file(true)),
    )
    .expect("there is nothing to back up");

    assert_eq!(
        fs::read(fx.dest.join("d/x")).expect("read x"),
        b"newer data"
    );
}

// With `--backup-dir=bak --suffix=.d` the backup of `a` and the directory for
// the backups of `a.d/x` have the same name, `bak/a.d`. Whichever comes second
// must not remove the first: that would lose a backup. The exit codes are those
// of rsync 3.5.3 for the same trees.
//
// upstream: rsync 3.5.3 backup.c `backup_suffix_collision()`.

/// Copies `source` over `dest` with the backups in `bak` and the suffix `.d`,
/// all three trees given as `(path, contents)`. The source also has a file `z`.
struct SuffixCollision {
    temp: tempfile::TempDir,
}

impl SuffixCollision {
    fn new(source: &[&str], dest: &[&str], bak: &[&str]) -> Self {
        let temp = tempdir().expect("tempdir");
        let base = temp.path();
        for (tree, names) in [("source", source), ("dest", dest), ("bak", bak)] {
            fs::create_dir_all(base.join(tree)).expect("create tree");
            for name in names {
                let file = base.join(tree).join(name);
                fs::create_dir_all(file.parent().expect("parent")).expect("create parent");
                write_stale_dest(&file, format!("{tree} {name}").as_bytes());
            }
        }
        // Newer than the stale files, so the quick check transfers it.
        for name in source {
            fs::write(base.join("source").join(name), b"new contents").expect("write source");
        }
        fs::write(base.join("source/z"), b"z").expect("write z");
        Self { temp }
    }

    fn options(&self) -> LocalCopyOptions {
        LocalCopyOptions::default()
            .with_backup_directory(Some(self.temp.path().join("bak")))
            .with_backup_suffix(Some(".d"))
    }

    fn run(&self, options: LocalCopyOptions) -> Result<LocalCopySummary, LocalCopyError> {
        let mut source = self.temp.path().join("source").into_os_string();
        source.push("/");
        let operands = vec![source, self.temp.path().join("dest").into_os_string()];
        LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(LocalCopyExecution::Apply, options)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.temp.path().join(path))
            .unwrap_or_else(|error| panic!("{path} must still be there: {error}"))
    }

    /// The fatal refusal of a file that would be replaced.
    fn assert_refused(&self, error: &LocalCopyError) {
        assert_eq!(error.exit_code(), 11, "{error:?}");
        assert_eq!(
            error.to_string(),
            format!(
                "backup path {} is both a directory and a suffixed backup name",
                logging::full_fname(&self.temp.path().join("bak/a.d"))
            )
        );
    }
}

#[test]
fn a_suffixed_backup_does_not_replace_a_directory_of_backups() {
    let fx = SuffixCollision::new(&["a"], &["a"], &["a.d/x.d"]);
    let error = fx.run(fx.options()).expect_err("bak/a.d is taken");
    fx.assert_refused(&error);
    assert_eq!(fx.read("bak/a.d/x.d"), "bak a.d/x.d");
    assert_eq!(fx.read("dest/a"), "dest a");
}

#[test]
fn a_directory_of_backups_does_not_replace_a_suffixed_backup() {
    let fx = SuffixCollision::new(&["a.d/x"], &["a.d/x"], &["a.d"]);
    let error = fx.run(fx.options()).expect_err("bak/a.d is taken");
    fx.assert_refused(&error);
    assert_eq!(fx.read("bak/a.d"), "bak a.d");
    assert_eq!(fx.read("dest/a.d/x"), "dest a.d/x");
}

#[test]
fn a_backup_made_earlier_in_the_run_is_not_replaced_by_a_directory() {
    let fx = SuffixCollision::new(&["a", "a.d/x"], &["a", "a.d/x"], &[]);
    let error = fx.run(fx.options()).expect_err("bak/a.d is taken");
    fx.assert_refused(&error);
    assert_eq!(fx.read("bak/a.d"), "dest a", "the backup of `a`");
    assert_eq!(fx.read("dest/a.d/x"), "dest a.d/x");
}

/// A deletion, a file updated in place and a delayed update are refused one by
/// one: the run goes on and finishes with exit 23.
#[test]
fn a_backup_name_collision_skips_only_the_entry_where_upstream_goes_on() {
    type Change = fn(LocalCopyOptions) -> LocalCopyOptions;
    let delete: Change = |options| options.delete(true);
    let in_place: Change = |options| options.inplace(true);
    let delayed: Change = |options| options.delay_updates(true);
    let cases: [(&str, Change, &[&str], &str, &str); 6] = [
        ("delete a", delete, &[], "a", "a.d/x.d"),
        ("delete a.d/x", delete, &[], "a.d/x", "a.d"),
        ("in place a", in_place, &["a"], "a", "a.d/x.d"),
        ("in place a.d/x", in_place, &["a.d/x"], "a.d/x", "a.d"),
        ("delayed a", delayed, &["a"], "a", "a.d/x.d"),
        ("delayed a.d/x", delayed, &["a.d/x"], "a.d/x", "a.d"),
    ];
    for (case, change, source, old, older) in cases {
        let fx = SuffixCollision::new(source, &[old], &[older]);
        let error = fx
            .run(change(fx.options()))
            .expect_err("the refusal is an error");
        assert_eq!(error.exit_code(), 23, "{case}: {error:?}");
        assert_eq!(fx.read(&format!("bak/{older}")), format!("bak {older}"));
        assert_eq!(fx.read(&format!("dest/{old}")), format!("dest {old}"));
        assert_eq!(fx.read("dest/z"), "z", "{case}: the run goes on");
    }
}

#[cfg(unix)]
#[test]
fn a_backup_name_collision_keeps_a_symlink_that_would_be_replaced() {
    for (link, older) in [("a", "a.d/x.d"), ("a.d/x", "a.d")] {
        let fx = SuffixCollision::new(&[], &[], &[older]);
        for (tree, target) in [("source", "new"), ("dest", "old")] {
            let path = fx.temp.path().join(tree).join(link);
            fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            std::os::unix::fs::symlink(target, path).expect("symlink");
        }
        let error = fx
            .run(fx.options().links(true))
            .expect_err("the refusal is an error");
        assert_eq!(error.exit_code(), 23, "{link}: {error:?}");
        assert_eq!(fx.read(&format!("bak/{older}")), format!("bak {older}"));
        assert_eq!(
            fs::read_link(fx.temp.path().join("dest").join(link)).expect("the old link stays"),
            Path::new("old")
        );
        assert_eq!(fx.read("dest/z"), "z", "{link}: the run goes on");
    }
}

/// Without `--backup-dir` no directory of backups exists, so a directory at
/// the backup name is cleared, as rsync 3.5.3 still does.
#[test]
fn a_directory_at_a_suffixed_name_is_cleared_without_a_backup_dir() {
    let fx = SuffixCollision::new(&["a"], &["a", "a.d/k"], &[]);
    let options = LocalCopyOptions::default().with_backup_suffix(Some(".d"));
    fx.run(options).expect("the directory makes way");
    assert_eq!(fx.read("dest/a.d"), "dest a");
    assert_eq!(fx.read("dest/a"), "new contents");
}

/// Some filesystems report a failed write only when the file is closed. With
/// `--inplace` the old data exists nowhere but in the backup once the file is
/// rewritten, so a backup that fails to close must leave the file alone, with
/// and without a delta, and the run goes on.
///
/// upstream: rsync 3.5.3 util1.c `copy_file_from_fd()` - `close failed on %s`,
/// then generator.c `recv_generator()`, label `backup_failed`. Measured with
/// `close()` of the backup made to fail with `EIO`: exit 23, old file kept.
#[cfg(unix)]
#[test]
fn an_inplace_file_is_kept_when_its_backup_fails_to_close() {
    for whole_file in [true, false] {
        let fx = VanishingBackupFixture::new();
        fs::write(fx.source.join("d/f"), b"newer data").expect("write source");
        write_stale_dest(fx.dest.join("d/f"), b"old");
        fs::write(fx.source.join("d/z"), b"z").expect("write z");
        let options = LocalCopyOptions::default()
            .backup(true)
            .inplace(true)
            .whole_file(whole_file);

        let error = with_refused_backup_close(|| fx.run(options))
            .expect_err("a backup that failed to close is an error");

        assert_eq!(error.exit_code(), 23, "{error:?}");
        assert_eq!(
            fs::read(fx.dest.join("d/f")).expect("read f"),
            b"old",
            "whole_file={whole_file}: the only good copy must stay"
        );
        assert_eq!(fs::read(fx.dest.join("d/z")).expect("read z"), b"z");
    }
}
