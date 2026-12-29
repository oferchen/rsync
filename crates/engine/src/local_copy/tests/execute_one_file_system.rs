// Tests for --one-file-system flag functionality

#[test]
fn one_file_system_traverses_same_filesystem_directories() {
    // Verify that directories on the same filesystem are fully traversed
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    let dir1 = source_root.join("dir1");
    let dir2 = source_root.join("dir2");
    let nested = dir1.join("nested").join("deep");

    fs::create_dir_all(&nested).expect("create nested");
    fs::create_dir_all(&dir2).expect("create dir2");

    fs::write(dir1.join("file1.txt"), b"content1").expect("write file1");
    fs::write(nested.join("file2.txt"), b"content2").expect("write file2");
    fs::write(dir2.join("file3.txt"), b"content3").expect("write file3");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // All files should be in device 1 (same filesystem)
    let summary = with_device_id_override(
        |_path, _metadata| Some(1),
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().one_file_system(true),
            )
        },
    )
    .expect("copy succeeds");

    // All files should be copied since they're on the same filesystem
    assert_eq!(summary.files_copied(), 3);
    assert!(
        dest_root
            .join("source")
            .join("dir1")
            .join("file1.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("dir1")
            .join("nested")
            .join("deep")
            .join("file2.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("dir2")
            .join("file3.txt")
            .exists()
    );
}

#[test]
fn one_file_system_copies_mount_point_directory_without_its_contents() {
    // upstream: flist.c:1727-1730 - a single `-x` sends a mount point with
    // FLAG_MOUNT_DIR and without FLAG_CONTENT_DIR: the directory is created
    // empty, nothing below it crosses, and nothing is reported as skipped.
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let same_fs_dir = source_root.join("same_fs");
    let mount_point = source_root.join("mount_point");
    let inside_mount = mount_point.join("subdir");

    fs::create_dir_all(&same_fs_dir).expect("create same_fs");
    fs::create_dir_all(&inside_mount).expect("create inside_mount");

    fs::write(same_fs_dir.join("local.txt"), b"same fs").expect("write local");
    fs::write(mount_point.join("mount_root.txt"), b"other fs").expect("write mount_root");
    fs::write(inside_mount.join("nested.txt"), b"other fs nested").expect("write nested");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = with_device_id_override(
        |path, _metadata| {
            // Simulate mount_point being on device 2, everything else on device 1
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount_point"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    assert!(
        dest_root
            .join("source")
            .join("same_fs")
            .join("local.txt")
            .exists()
    );
    let copied_mount = dest_root.join("source").join("mount_point");
    assert!(copied_mount.is_dir(), "-x creates the mount-point dir");
    assert_eq!(
        fs::read_dir(&copied_mount).expect("read mount dir").count(),
        0,
        "-x copies nothing from inside the mount point"
    );
    assert!(
        !report
            .records()
            .iter()
            .any(|record| record.action() == &LocalCopyAction::SkippedMountPoint),
        "-x skips no entry"
    );
}

/// Copies with `-m -x`; every path below a `mount_point` is on another device.
fn copy_with_pruned_mount_points(source: PathBuf, dest: &Path, options: LocalCopyOptions) {
    let operands = vec![source.into_os_string(), dest.as_os_str().to_owned()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    with_device_id_override(
        |path, _metadata| {
            let mounted = path
                .components()
                .any(|c| c.as_os_str() == OsStr::new("mount_point"));
            Some(if mounted { 2 } else { 1 })
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                options.one_file_system(true).prune_empty_dirs(true),
            )
        },
    )
    .expect("copy executes");
}

#[test]
fn one_file_system_with_prune_empty_dirs_leaves_out_mount_points() {
    // upstream: flist.c:3677-3741 - `-m` drops a directory with nothing below
    // it from the list. A `-x` mount point has no contents there, so neither it
    // nor a parent that holds nothing else is created.
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    for dir in ["kept/mount_point", "only/mount_point"] {
        fs::create_dir_all(source_root.join(dir)).expect("mkdir");
        fs::write(source_root.join(dir).join("inside.txt"), b"other fs").expect("write");
    }
    fs::write(source_root.join("kept/local.txt"), b"same fs").expect("write local");
    let dest_root = temp.path().join("dest");

    copy_with_pruned_mount_points(source_root, &dest_root, LocalCopyOptions::default());

    let copied = dest_root.join("source");
    assert!(copied.join("kept/local.txt").exists());
    assert!(!copied.join("kept/mount_point").exists());
    assert!(!copied.join("only").exists());
}

#[cfg(unix)]
#[test]
fn one_file_system_with_prune_empty_dirs_keeps_an_existing_directory_as_it_is() {
    use std::os::unix::fs::PermissionsExt;

    // upstream: flist.c:3677-3741 - the pruned mount point is not in the list,
    // so a directory of its name in the destination never gets its attributes.
    let temp = tempdir().expect("tempdir");
    let mount = temp.path().join("source/mount_point");
    let existing = temp.path().join("dest/source/mount_point");
    for (dir, mode, name) in [(&mount, 0o700, "inside.txt"), (&existing, 0o755, "old.txt")] {
        fs::create_dir_all(dir).expect("mkdir");
        fs::write(dir.join(name), b"content").expect("write");
        fs::set_permissions(dir, fs::Permissions::from_mode(mode)).expect("chmod");
    }
    set_file_mtime(&existing, FileTime::from_unix_time(1_000_000_000, 0)).expect("mtime");
    fs::write(temp.path().join("source/local.txt"), b"same fs").expect("write local");

    copy_with_pruned_mount_points(
        temp.path().join("source"),
        &temp.path().join("dest"),
        LocalCopyOptions::default().permissions(true).times(true),
    );

    assert!(temp.path().join("dest/source/local.txt").exists());
    let metadata = fs::metadata(&existing).expect("stat existing");
    assert_eq!(metadata.permissions().mode() & 0o7777, 0o755);
    assert_eq!(
        metadata.modified().expect("mtime"),
        std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
    );
    assert!(existing.join("old.txt").exists());
    assert!(!existing.join("inside.txt").exists());
}

#[test]
fn one_file_system_with_prune_empty_dirs_keeps_a_file_at_the_name_of_a_mount_point() {
    // upstream: flist.c:3677-3741 - a file is not in the way of a directory
    // that never reaches the generator.
    let temp = tempdir().expect("tempdir");
    fs::create_dir_all(temp.path().join("source/mount_point")).expect("mkdir source");
    fs::write(temp.path().join("source/local.txt"), b"same fs").expect("write local");
    let file = temp.path().join("dest/source/mount_point");
    fs::create_dir_all(temp.path().join("dest/source")).expect("mkdir dest");
    fs::write(&file, b"keep").expect("write file");

    copy_with_pruned_mount_points(
        temp.path().join("source"),
        &temp.path().join("dest"),
        LocalCopyOptions::default(),
    );

    assert!(temp.path().join("dest/source/local.txt").exists());
    assert_eq!(fs::read(&file).expect("read file"), b"keep");
}

#[test]
fn one_file_system_with_prune_empty_dirs_keeps_an_entry_without_recursion() {
    // upstream: flist.c:3677-3741 - with `-d` the contents of a directory are
    // not listed, so `-m` prunes the mount point there as well and an entry of
    // its name in the destination stays.
    for source in ["source/", "source/d/"] {
        let temp = tempdir().expect("tempdir");
        for dir in ["source/mount_point", "source/d/mount_point", "dest"] {
            fs::create_dir_all(temp.path().join(dir)).expect("mkdir");
        }
        let entry = temp.path().join("dest/mount_point");
        let copy = || {
            copy_with_pruned_mount_points(
                temp.path().join(source),
                &temp.path().join("dest"),
                LocalCopyOptions::default().recursive(false).dirs(true),
            );
        };

        fs::write(&entry, b"keep").expect("write file");
        copy();
        assert_eq!(fs::read(&entry).expect("read file"), b"keep", "{source}");

        #[cfg(unix)]
        {
            fs::remove_file(&entry).expect("remove file");
            std::os::unix::fs::symlink("elsewhere", &entry).expect("symlink");
            copy();
            let target = fs::read_link(&entry).expect("read link");
            assert_eq!(target, Path::new("elsewhere"), "{source}");
        }
    }
}

#[test]
fn one_file_system_with_prune_empty_dirs_creates_no_implied_parent_for_a_mount_point() {
    // upstream: flist.c:3677-3741 - `-R` parents that hold only a pruned mount
    // point are pruned with it.
    let temp = tempdir().expect("tempdir");
    fs::create_dir_all(temp.path().join("source/top/only/mount_point")).expect("mkdir");
    let dest_root = temp.path().join("dest");
    fs::create_dir(&dest_root).expect("mkdir dest");

    copy_with_pruned_mount_points(
        temp.path().join("source/./top/only"),
        &dest_root,
        LocalCopyOptions::default().relative_paths(true),
    );

    assert!(!dest_root.join("top").exists());
}

#[test]
fn one_file_system_transfers_files_on_same_filesystem() {
    // Verify that files on the same filesystem are transferred even in deep trees
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    let level1 = source_root.join("level1");
    let level2 = level1.join("level2");
    let level3 = level2.join("level3");

    fs::create_dir_all(&level3).expect("create levels");

    fs::write(source_root.join("root.txt"), b"root").expect("write root");
    fs::write(level1.join("l1.txt"), b"level1").expect("write l1");
    fs::write(level2.join("l2.txt"), b"level2").expect("write l2");
    fs::write(level3.join("l3.txt"), b"level3").expect("write l3");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = with_device_id_override(
        |_path, _metadata| Some(1), // All on same device
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().one_file_system(true),
            )
        },
    )
    .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 4);
    assert_eq!(
        fs::read(dest_root.join("source").join("root.txt")).expect("read root"),
        b"root"
    );
    assert_eq!(
        fs::read(dest_root.join("source").join("level1").join("l1.txt")).expect("read l1"),
        b"level1"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("level1")
                .join("level2")
                .join("l2.txt")
        )
        .expect("read l2"),
        b"level2"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("level1")
                .join("level2")
                .join("level3")
                .join("l3.txt")
        )
        .expect("read l3"),
        b"level3"
    );
}

#[test]
fn one_file_system_respects_flag_during_directory_walking() {
    // Verify that the flag is properly respected during directory tree traversal
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    let dir_a = source_root.join("dir_a");
    let dir_b = source_root.join("dir_b");
    let mount1 = dir_a.join("mount1");
    let mount2 = dir_b.join("mount2");
    let regular_a = dir_a.join("regular");
    let regular_b = dir_b.join("regular");

    fs::create_dir_all(&mount1).expect("create mount1");
    fs::create_dir_all(&mount2).expect("create mount2");
    fs::create_dir_all(&regular_a).expect("create regular_a");
    fs::create_dir_all(&regular_b).expect("create regular_b");

    fs::write(dir_a.join("file_a.txt"), b"a").expect("write a");
    fs::write(mount1.join("mount1_file.txt"), b"m1").expect("write m1");
    fs::write(regular_a.join("reg_a.txt"), b"reg_a").expect("write reg_a");
    fs::write(dir_b.join("file_b.txt"), b"b").expect("write b");
    fs::write(mount2.join("mount2_file.txt"), b"m2").expect("write m2");
    fs::write(regular_b.join("reg_b.txt"), b"reg_b").expect("write reg_b");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = with_device_id_override(
        |path, _metadata| {
            // mount1 is device 2, mount2 is device 3, everything else is device 1
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount1"))
            {
                Some(2)
            } else if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount2"))
            {
                Some(3)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    // Files on device 1 should be copied
    assert!(
        dest_root
            .join("source")
            .join("dir_a")
            .join("file_a.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("dir_a")
            .join("regular")
            .join("reg_a.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("dir_b")
            .join("file_b.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("dir_b")
            .join("regular")
            .join("reg_b.txt")
            .exists()
    );

    // Each nested mount point is created empty (flist.c:1727-1730).
    for mount in [
        dest_root.join("source").join("dir_a").join("mount1"),
        dest_root.join("source").join("dir_b").join("mount2"),
    ] {
        assert!(mount.is_dir(), "{} must be created", mount.display());
        assert_eq!(
            fs::read_dir(&mount).expect("read mount dir").count(),
            0,
            "{} must be empty under -x",
            mount.display()
        );
    }
    let mount_skips = report
        .records()
        .iter()
        .filter(|r| r.action() == &LocalCopyAction::SkippedMountPoint)
        .count();
    assert_eq!(mount_skips, 0, "-x skips no entry");
}

#[test]
fn one_file_system_disabled_crosses_filesystem_boundaries() {
    // Verify that without the flag, all directories are traversed
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let same_fs = source_root.join("same_fs");
    let other_fs = source_root.join("other_fs");

    fs::create_dir_all(&same_fs).expect("create same_fs");
    fs::create_dir_all(&other_fs).expect("create other_fs");

    fs::write(same_fs.join("file1.txt"), b"same").expect("write file1");
    fs::write(other_fs.join("file2.txt"), b"other").expect("write file2");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = with_device_id_override(
        |path, _metadata| {
            // other_fs is on device 2, everything else on device 1
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("other_fs"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().one_file_system(false), // Disabled
            )
        },
    )
    .expect("copy succeeds");

    // Both files should be copied when flag is disabled
    assert_eq!(summary.files_copied(), 2);
    assert!(
        dest_root
            .join("source")
            .join("same_fs")
            .join("file1.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("other_fs")
            .join("file2.txt")
            .exists()
    );
}

#[test]
fn one_file_system_handles_multiple_mount_points_in_single_directory() {
    // Test case with multiple mount points as siblings
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    let local1 = source_root.join("local1");
    let mount1 = source_root.join("mount1");
    let local2 = source_root.join("local2");
    let mount2 = source_root.join("mount2");
    let local3 = source_root.join("local3");

    fs::create_dir_all(&local1).expect("create local1");
    fs::create_dir_all(&mount1).expect("create mount1");
    fs::create_dir_all(&local2).expect("create local2");
    fs::create_dir_all(&mount2).expect("create mount2");
    fs::create_dir_all(&local3).expect("create local3");

    fs::write(local1.join("f1.txt"), b"1").expect("write f1");
    fs::write(mount1.join("m1.txt"), b"m1").expect("write m1");
    fs::write(local2.join("f2.txt"), b"2").expect("write f2");
    fs::write(mount2.join("m2.txt"), b"m2").expect("write m2");
    fs::write(local3.join("f3.txt"), b"3").expect("write f3");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = with_device_id_override(
        |path, _metadata| {
            let path_str = path.to_string_lossy();
            if path_str.contains("mount1") {
                Some(2)
            } else if path_str.contains("mount2") {
                Some(3)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    // Local files should be copied
    assert!(
        dest_root
            .join("source")
            .join("local1")
            .join("f1.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("local2")
            .join("f2.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("local3")
            .join("f3.txt")
            .exists()
    );

    // Sibling mount points are each created empty under -x.
    for name in ["mount1", "mount2"] {
        let mount = dest_root.join("source").join(name);
        assert!(mount.is_dir(), "{name} must be created");
        assert_eq!(
            fs::read_dir(&mount).expect("read mount dir").count(),
            0,
            "{name} must be empty under -x"
        );
    }
    let skip_count = report
        .records()
        .iter()
        .filter(|r| r.action() == &LocalCopyAction::SkippedMountPoint)
        .count();
    assert_eq!(skip_count, 0);
}

#[test]
fn one_file_system_with_empty_directories_on_same_fs() {
    // Test that empty directories on same filesystem are created
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    let empty1 = source_root.join("empty1");
    let empty2 = source_root.join("subdir").join("empty2");
    let with_file = source_root.join("with_file");

    fs::create_dir_all(&empty1).expect("create empty1");
    fs::create_dir_all(&empty2).expect("create empty2");
    fs::create_dir_all(&with_file).expect("create with_file");
    fs::write(with_file.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = with_device_id_override(
        |_path, _metadata| Some(1),
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().one_file_system(true),
            )
        },
    )
    .expect("copy succeeds");

    assert!(dest_root.join("source").join("empty1").is_dir());
    assert!(
        dest_root
            .join("source")
            .join("subdir")
            .join("empty2")
            .is_dir()
    );
    assert!(
        dest_root
            .join("source")
            .join("with_file")
            .join("file.txt")
            .exists()
    );
    assert!(summary.directories_created() >= 3);
}

#[test]
fn double_one_file_system_dry_run_reports_would_skip_mount() {
    // A dry run with `-xx` reports the mount point it would drop.
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let same = source_root.join("same");
    let mount = source_root.join("mount");

    fs::create_dir_all(&same).expect("create same");
    fs::create_dir_all(&mount).expect("create mount");
    fs::write(same.join("local.txt"), b"local").expect("write local");
    fs::write(mount.join("other.txt"), b"other").expect("write other");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::DryRun,
                LocalCopyOptions::default()
                    .with_one_file_system_level(2)
                    .collect_events(true),
            )
        },
    )
    .expect("dry run succeeds");

    // Nothing should actually be copied in dry run
    assert!(!dest_root.exists());

    // But the report should show what would happen
    let records = report.records();
    let would_skip = records.iter().any(|r| {
        r.action() == &LocalCopyAction::SkippedMountPoint
            && r.relative_path().to_string_lossy().contains("mount")
    });
    assert!(
        would_skip,
        "dry run should report mount point would be skipped"
    );
}

#[test]
fn one_file_system_with_include_filter_sends_mount_point_without_contents() {
    // An include rule matching the mount point's files does not pull them
    // across under -x: the mount point is sent without FLAG_CONTENT_DIR
    // (flist.c:1727-1730), so its contents are never listed.
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let mount = source_root.join("mount");

    fs::create_dir_all(&mount).expect("create mount");
    fs::write(mount.join("test.txt"), b"content").expect("write file");
    fs::write(source_root.join("local.txt"), b"local").expect("write local");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Include filter that would match files in mount
    let program = FilterProgram::new([FilterProgramEntry::Rule(FilterRule::include("*.txt"))])
        .expect("compile program");

    let report = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .with_filter_program(Some(program))
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    let copied_mount = dest_root.join("source").join("mount");
    assert!(copied_mount.is_dir(), "-x creates the mount-point dir");
    assert!(!copied_mount.join("test.txt").exists());
    assert!(dest_root.join("source").join("local.txt").exists());
    assert!(
        !report
            .records()
            .iter()
            .any(|r| r.action() == &LocalCopyAction::SkippedMountPoint)
    );
}

#[cfg(unix)]
#[test]
fn one_file_system_with_symlinks_follows_on_same_fs() {
    // Verify that symlinks on the same filesystem are followed appropriately
    use std::os::unix::fs as unix_fs;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let target_dir = source_root.join("target");
    let link_dir = source_root.join("linkdir");

    fs::create_dir_all(&target_dir).expect("create target");
    fs::create_dir_all(&link_dir).expect("create linkdir");
    fs::write(target_dir.join("file.txt"), b"target").expect("write file");

    let link_path = link_dir.join("link");
    unix_fs::symlink(target_dir.join("file.txt"), &link_path).expect("create symlink");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = with_device_id_override(
        |_path, _metadata| Some(1),
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .links(true),
            )
        },
    )
    .expect("copy succeeds");

    // Both the file and symlink should be copied
    assert!(
        dest_root
            .join("source")
            .join("target")
            .join("file.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("linkdir")
            .join("link")
            .exists()
    );
    assert!(summary.files_copied() >= 1);
}

#[test]
fn double_one_file_system_never_skips_an_operand_that_is_a_mount_point() {
    // upstream: flist.c:3000-3001 makes each operand the reference device, and
    // make_file() skips its mount check for operands (`goto skip_filters`),
    // so `-xx` copies a mount-point operand whole. Its child `sub` shares the
    // operand's device and is kept.
    let temp = tempdir().expect("tempdir");
    let parent_dir = temp.path().join("parent");
    let source_root = parent_dir.join("mounted_src");

    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");
    let subdir = source_root.join("sub");
    fs::create_dir_all(&subdir).expect("create subdir");
    fs::write(subdir.join("nested.txt"), b"nested").expect("write nested");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Parent directory is on device 1, source directory is on device 2 (mount point)
    let report = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mounted_src"))
                || path
                    .components()
                    .any(|c| c.as_os_str() == std::ffi::OsStr::new("sub"))
            {
                Some(2) // mount point
            } else {
                Some(1) // parent
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .with_one_file_system_level(2)
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    let copied = dest_root.join("mounted_src");
    assert!(copied.join("file.txt").is_file(), "operand contents copied");
    assert!(
        copied.join("sub").join("nested.txt").is_file(),
        "same-device child of the operand copied"
    );
    assert!(
        !report
            .records()
            .iter()
            .any(|r| r.action() == &LocalCopyAction::SkippedMountPoint),
        "an operand is never skipped as a mount point"
    );
}

/// WHY: `./c` has a parent to compare devices with, and `c` has none, so a
/// check that asks for the parent's device drops the first and copies the
/// second. rsync 3.5.2 never skips an operand, however it is spelled.
///
/// upstream: flist.c:3000-3007 - the operand sets `filesystem_dev` and is sent
/// with FLAG_TOP_DIR, which flist.c:1719-1731 exempts from the mount check
#[test]
fn double_one_file_system_copies_a_mounted_operand_in_every_spelling() {
    let temp = tempdir().expect("tempdir");
    let mounted = temp.path().join("mounted");
    fs::create_dir(&mounted).expect("create source");
    fs::write(mounted.join("f"), b"content").expect("write file");
    let start = std::env::current_dir().expect("current dir");
    std::env::set_current_dir(temp.path()).expect("enter the parent");

    let operands = ["mounted", "./mounted", "mounted/", "./mounted/"].map(OsString::from);
    let skipped = operands
        .into_iter()
        .chain([mounted.into_os_string()])
        .enumerate()
        .filter(|(index, operand)| {
            let dest = temp.path().join(format!("dest{index}"));
            fs::create_dir(&dest).expect("create dest");
            let plan = LocalCopyPlan::from_operands(&[operand.clone(), dest.into_os_string()])
                .expect("plan");
            let summary = with_device_id_override(
                |path, _metadata| Some(1 + u64::from(path.to_string_lossy().contains("mounted"))),
                || {
                    plan.execute_with_options(
                        LocalCopyExecution::Apply,
                        LocalCopyOptions::default().with_one_file_system_level(2),
                    )
                },
            );
            summary.expect("copy executes").files_copied() != 1
        })
        .map(|(_, operand)| operand)
        .collect::<Vec<_>>();
    std::env::set_current_dir(start).expect("leave the parent");

    assert_eq!(skipped, [""; 0], "operands that were not copied");
}

#[test]
fn double_one_file_system_allows_source_on_same_device_as_parent() {
    // With -xx, if the source directory is on the same device as its parent,
    // it should proceed normally (not skipped at root level).
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let subdir = source_root.join("sub");

    fs::create_dir_all(&subdir).expect("create subdir");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");
    fs::write(subdir.join("nested.txt"), b"nested").expect("write nested");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // All on device 1 (same filesystem as parent)
    let summary = with_device_id_override(
        |_path, _metadata| Some(1),
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().with_one_file_system_level(2),
            )
        },
    )
    .expect("copy succeeds");

    // All files should be copied since source is on same device as parent
    assert_eq!(summary.files_copied(), 2);
    assert!(dest_root.join("source").join("file.txt").exists());
    assert!(
        dest_root
            .join("source")
            .join("sub")
            .join("nested.txt")
            .exists()
    );
}

#[test]
fn single_x_does_not_skip_root_mount_point() {
    // With single -x (level 1), a root-level source that is a mount point
    // should still be processed -- only subdirectory crossings are skipped.
    let temp = tempdir().expect("tempdir");
    let parent_dir = temp.path().join("parent");
    let source_root = parent_dir.join("mounted_src");

    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Parent directory on device 1, source on device 2 (mount point),
    // but with single -x, root mount points are NOT skipped.
    let summary = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mounted_src"))
            {
                Some(2) // mount point
            } else {
                Some(1) // parent
            }
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().one_file_system(true), // level 1
            )
        },
    )
    .expect("copy succeeds");

    // With single -x, the root mount point source should NOT be skipped
    assert_eq!(summary.files_copied(), 1);
    assert!(dest_root.join("mounted_src").join("file.txt").exists());
}

#[test]
fn double_one_file_system_still_skips_subdirectory_mount_points() {
    // With -xx, mount points within the source tree should still be skipped
    // (same as single -x behavior for subdirectories).
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let same_fs = source_root.join("same_fs");
    let mount_point = source_root.join("mount_point");

    fs::create_dir_all(&same_fs).expect("create same_fs");
    fs::create_dir_all(&mount_point).expect("create mount_point");

    fs::write(same_fs.join("local.txt"), b"same fs").expect("write local");
    fs::write(mount_point.join("other.txt"), b"other fs").expect("write other");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount_point"))
            {
                Some(2) // different device
            } else {
                Some(1) // same device
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .with_one_file_system_level(2)
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    // File on same filesystem should be copied
    assert!(
        dest_root
            .join("source")
            .join("same_fs")
            .join("local.txt")
            .exists()
    );
    // upstream: flist.c:1721-1726 - `-xx` drops the mount point itself.
    assert!(!dest_root.join("source").join("mount_point").exists());

    // Verify skip was recorded
    let records = report.records();
    let mount_skipped = records
        .iter()
        .any(|r| r.action() == &LocalCopyAction::SkippedMountPoint);
    assert!(
        mount_skipped,
        "subdirectory mount point should still be skipped with -xx"
    );
}

#[test]
fn level_zero_does_not_skip_any_mount_points() {
    // With level 0 (disabled), nothing should be skipped
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let mount = source_root.join("mount");

    fs::create_dir_all(&mount).expect("create mount");
    fs::write(source_root.join("local.txt"), b"local").expect("write local");
    fs::write(mount.join("other.txt"), b"other").expect("write other");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().with_one_file_system_level(0),
            )
        },
    )
    .expect("copy succeeds");

    // Everything should be copied
    assert_eq!(summary.files_copied(), 2);
    assert!(dest_root.join("source").join("local.txt").exists());
    assert!(
        dest_root
            .join("source")
            .join("mount")
            .join("other.txt")
            .exists()
    );
}

/// Runs a local copy of `src/{local.txt, mount_point/mount_root.txt}`, with
/// `mount_point` on device 2, at `--info=MOUNT` level 1 and the given `-x`
/// count, and returns the MOUNT notices. `slash` spells the operand `src/`.
fn mount_notices(level: u8, slash: bool) -> Vec<String> {
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, init};

    let mut cfg = VerbosityConfig::from_verbose_level(0);
    cfg.info.mount = 1;
    init(cfg);
    let _ = drain_events();

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("src");
    let mount_point = source_root.join("mount_point");
    fs::create_dir_all(&mount_point).expect("create mount");
    fs::write(source_root.join("local.txt"), b"same fs").expect("write local");
    fs::write(mount_point.join("mount_root.txt"), b"other fs").expect("write mount_root");

    let mut operand = source_root.into_os_string();
    if slash {
        operand.push("/");
    }
    let operands = vec![operand, temp.path().join("dest").into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount_point"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().with_one_file_system_level(level),
            )
        },
    )
    .expect("copy succeeds");

    drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                flag: InfoFlag::Mount,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect()
}

/// upstream: flist.c:1722-1724 - under `-xx` the dropped mount point is named
/// with `rprintf(FINFO, "[%s] skipping mount-point dir %s\n", who_am_i(),
/// thisname)`, where `thisname` is the file-list name: `mount_point` for the
/// operand `src/`, `src/mount_point` for `src`.
#[test]
fn double_one_file_system_info_mount_notice_names_the_file_list_entry() {
    assert_eq!(
        mount_notices(2, true),
        ["[sender] skipping mount-point dir mount_point"]
    );
    assert_eq!(
        mount_notices(2, false),
        ["[sender] skipping mount-point dir src/mount_point"]
    );
}

/// A single `-x` sends the mount point without its contents and prints no
/// notice: the FINFO line sits only on the `-xx` drop path (flist.c:1721-1725).
#[test]
fn single_x_prints_no_info_mount_notice() {
    assert!(mount_notices(1, true).is_empty());
}

/// Verifies that the default verbosity configuration (no `--info=MOUNT`)
/// suppresses the notice, matching upstream's `INFO_GTE(MOUNT, 1)` gate
/// (flist.c:1718). MOUNT is not in `info_verbosity[0]`, so it stays silent
/// unless explicitly enabled.
#[test]
fn one_file_system_default_verbosity_suppresses_info_mount_notice() {
    use logging::{DiagnosticEvent, InfoFlag, VerbosityConfig, drain_events, init};

    init(VerbosityConfig::from_verbose_level(0));
    let _ = drain_events();

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let mount_point = source_root.join("mount_point");

    fs::create_dir_all(&mount_point).expect("create mount");
    fs::write(source_root.join("local.txt"), b"same fs").expect("write local");
    fs::write(mount_point.join("mount_root.txt"), b"other fs").expect("write mount_root");

    let dest_root = temp.path().join("dest");
    let operands = vec![source_root.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount_point"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default().with_one_file_system_level(2),
            )
        },
    )
    .expect("copy succeeds");

    let mount_msgs: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                flag: InfoFlag::Mount,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();

    assert!(
        mount_msgs.is_empty(),
        "default verbosity should suppress MOUNT notices; got {mount_msgs:?}"
    );
}

/// Mount-point data-loss protection on the delete pass: under
/// `--one-file-system --delete`, a mount point nested inside an otherwise
/// fully-extraneous destination directory must be preserved, and the doomed
/// directory must be pinned (not removed) because it still contains the mount.
///
/// This is the residual the plan-level exclusion alone could not reach: the
/// doomed directory is absent from the source, so the copy walk never recurses
/// into it and never sees the nested mount as a direct child. The wholesale
/// `remove_dir_all` emitter would recurse across the mount boundary and destroy
/// the mounted filesystem. Routing every `--one-file-system` run through the
/// boundary-aware leaf executor closes it: the executor checks the device
/// boundary at each recursion level, so the mount (and its contents) survive
/// while same-device extraneous entries are still removed.
///
/// upstream: generator.c:delete_in_dir() (FLAG_MOUNT_DIR skip) and
/// delete.c:144-150 delete_dir_contents() (a mount point pins the parent).
///
/// Unix-only: the device-boundary skip is gated on `st_dev`, which has no
/// Windows equivalent, so on Windows the boundary check is a no-op and the
/// nested foreign-device entry would not be preserved.
#[cfg(unix)]
#[test]
fn one_file_system_delete_preserves_mount_nested_in_doomed_dir() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("keep.txt"), b"keep").expect("write keep");

    // Pre-seed the destination tree (dest_root/source) with entries absent from
    // the source so the delete pass treats them as extraneous.
    let dest_root = temp.path().join("dest");
    let dest_tree = dest_root.join("source");
    let doomed = dest_tree.join("doomed");
    let mnt = doomed.join("mnt");
    let purge = dest_tree.join("purge");
    fs::create_dir_all(&mnt).expect("create doomed/mnt");
    fs::create_dir_all(&purge).expect("create purge");
    fs::write(doomed.join("regular.txt"), b"same-device").expect("write regular");
    fs::write(mnt.join("data.txt"), b"mounted data").expect("write mounted data");
    fs::write(purge.join("gone.txt"), b"same-device").expect("write gone");

    let operands = vec![source_root.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Report the nested mount (any path component named "mnt") on a foreign
    // device; everything else is on the transfer-root device.
    let summary = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mnt"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .delete(true),
            )
        },
    )
    .expect("copy succeeds");

    // The source file was copied and kept.
    assert!(
        dest_tree.join("keep.txt").exists(),
        "kept source file survives"
    );

    // The nested mount and its contents are preserved: had `remove_dir_all` run
    // across the boundary, `mnt/data.txt` would be gone.
    assert!(mnt.exists(), "nested mount point must be preserved");
    assert!(
        mnt.join("data.txt").exists(),
        "mounted filesystem contents must be intact (no cross-boundary removal)",
    );

    // The doomed directory is pinned by the mount it still contains.
    assert!(
        doomed.exists(),
        "a directory holding a preserved mount must not be removed",
    );

    // Same-device extraneous entries are still removed normally.
    assert!(
        !doomed.join("regular.txt").exists(),
        "a same-device leaf inside the doomed dir must still be deleted",
    );
    assert!(
        !purge.exists(),
        "a fully same-device extraneous directory must be removed",
    );

    // Deletions were counted (regular.txt, purge/gone.txt, purge/); the mount
    // and its contents were not.
    assert!(
        summary.items_deleted() >= 2,
        "same-device extras were deleted"
    );
}

/// On Windows, `--one-file-system` cannot consult a POSIX `st_dev` (Windows has
/// no such field), so `device_identifier` stands in the volume serial number
/// from `GetFileInformationByHandle` (`fast_io::same_fs::volume_id`) as the
/// per-volume identity the planner compares to decide `SkipMountPoint`. This
/// pins the three properties that boundary check relies on, using only real
/// paths under a temp dir so it never depends on a runner-specific second drive
/// letter or UNC share:
///
/// - a real path resolves to a `Some` id (not a stub that returns `None`, which
///   would silently disable the boundary check);
/// - a file, its parent directory, and a nested subdirectory - always one
///   volume - resolve to the same id, so a same-volume descent is never
///   mistaken for a filesystem crossing;
/// - an unresolvable path resolves to `None`, so the planner treats the device
///   as unknown and does not spuriously skip the entry.
///
/// The complementary "different volume -> different id -> stop" half of the
/// semantic is pinned platform-agnostically by
/// `walk::walkdir_impl::tests::boundary_decision_is_pure_and_platform_agnostic`,
/// which drives the pure `crosses_filesystem_boundary` decision on synthetic
/// ids (a real second volume is not available on CI runners). Using the volume
/// serial - not a drive-letter path prefix - is deliberate: it detects a
/// junction or a volume mounted at a directory, a boundary a prefix cannot see.
#[cfg(windows)]
#[test]
fn one_file_system_windows_boundary_uses_volume_serial_identity() {
    use crate::local_copy::overrides::device_identifier;

    let temp = tempdir().expect("tempdir");
    let dir = temp.path().join("root");
    let nested = dir.join("alpha").join("beta");
    fs::create_dir_all(&nested).expect("create nested");
    let file = dir.join("probe");
    fs::write(&file, b"x").expect("write probe");

    // device_identifier ignores its metadata argument on Windows (it resolves
    // the path's volume serial), but the signature still requires one.
    let md = fs::metadata(&file).expect("probe metadata");
    let dev = |p: &Path| device_identifier(p, &md);

    // A real path resolves to a concrete volume identity.
    let dir_id = dev(&dir).expect("an existing dir resolves a volume id");

    // A file, its parent directory, and a nested subdirectory all live on one
    // volume, so they must share that identity - a same-volume descent must
    // never look like a filesystem crossing.
    assert_eq!(dev(&file), Some(dir_id), "a file shares its dir's volume");
    assert_eq!(dev(&nested), Some(dir_id), "a nested dir shares the volume");

    // An unresolvable path yields None, so the planner leaves the boundary
    // check disabled rather than spuriously skipping the entry.
    assert_eq!(
        dev(&dir.join("does-not-exist")),
        None,
        "an unresolvable path has no volume identity"
    );
}

/// A directory obstacle cleared to make room for an incoming file must not be
/// peeled across a `--one-file-system` boundary: a child on another device is
/// a mount point that pins the obstacle, so the make-room fails and the
/// mounted filesystem keeps every file.
///
/// The unbounded peel used to `unlink` straight into the mount, while the
/// `--max-delete` leaf walk already stopped at it. Measured against rsync 3.5.1
/// with a tmpfs mounted inside the obstacle and `-rv --force -x`: exit 23,
/// `deleting obst/plain`, `cannot delete non-empty directory: obst`, `could not
/// make way for new regular file: obst`, and the mount's file intact.
///
/// upstream: delete.c:141-149 delete_dir_contents() skips a FLAG_MOUNT_DIR
/// child (flist.c:1715) and returns DR_NOT_EMPTY, so delete.c:283-285 reports
/// the make-way failure.
#[cfg(unix)]
#[test]
fn one_file_system_make_room_keeps_a_mount_inside_the_obstacle() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("obst"), b"incoming file").expect("write incoming");

    let dest_root = temp.path().join("dest");
    let obstacle = dest_root.join("source").join("obst");
    let mnt = obstacle.join("mnt");
    fs::create_dir_all(&mnt).expect("create obst/mnt");
    fs::write(obstacle.join("plain"), b"same-device").expect("write plain");
    fs::write(mnt.join("data.txt"), b"mounted data").expect("write mounted data");

    let operands = vec![source_root.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let error = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mnt"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .one_file_system(true)
                    .force_replacements(true)
                    .collect_events(true),
            )
        },
    )
    .expect_err("a pinned obstacle cannot make way");

    assert_eq!(
        error.exit_code(),
        23,
        "the make-way failure is RERR_PARTIAL"
    );
    assert!(
        mnt.join("data.txt").exists(),
        "the peel must not cross into the mounted filesystem"
    );
    assert!(obstacle.is_dir(), "the mount pins the obstacle directory");
    assert!(
        !obstacle.join("plain").exists(),
        "a same-device child is still peeled"
    );
    let report = error
        .completed_report()
        .expect("the run finished, so its report survives the exit status");
    assert!(
        report
            .records()
            .iter()
            .any(|record| record.relative_path() == std::path::Path::new("source/obst/plain")),
        "the peeled child is itemized like upstream's `deleting obst/plain`"
    );
}

/// A mount point at the very name of a new file cannot be removed, so emptying
/// it would lose its files and still not deliver the new one. rsync 3.5.2 does
/// that (delete.c:141-149 looks at the children only); here the refusal comes
/// before the first deletion, and the other files are copied.
///
/// The directory is measured against its parent: one that is ordinary, but
/// lies below a mount point, makes way as in rsync 3.5.2, although `--force`
/// alone still has the root's filesystem as its boundary. Without `-x` the
/// filesystems do not matter.
#[cfg(unix)]
#[test]
fn one_file_system_refuses_a_mount_point_at_the_name_of_a_file() {
    use std::ffi::OsStr;

    // (level of -x, name of the mounted directory, the files in the way stay)
    let cells = [
        (1, "obst", true),
        (2, "obst", true),
        (0, "obst", false),
        (1, "sub", false),
        (2, "sub", false),
    ];
    for (level, mounted, kept) in cells {
        for delete in [false, true] {
            let temp = tempdir().expect("tempdir");
            let source = temp.path().join("source");
            fs::create_dir_all(source.join("sub")).expect("create source");
            fs::write(source.join("sub/obst"), b"new").expect("write incoming");
            fs::write(source.join("z"), b"later").expect("write later file");
            let dest = temp.path().join("dest");
            let obstacle = dest.join("source/sub/obst");
            fs::create_dir_all(&obstacle).expect("create obstacle");
            fs::write(obstacle.join("in"), b"kept").expect("write old file");

            let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
            let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
            let below_dest = dest.clone();
            let result = with_device_id_override(
                move |path, _inode| {
                    let inside = path
                        .strip_prefix(&below_dest)
                        .is_ok_and(|rel| rel.iter().any(|name| name == OsStr::new(mounted)));
                    Some(if inside { 2 } else { 1 })
                },
                || {
                    plan.execute_with_options(
                        LocalCopyExecution::Apply,
                        LocalCopyOptions::default()
                            .with_one_file_system_level(level)
                            .force_replacements(!delete)
                            .delete(delete),
                    )
                },
            );

            let cell = (level, mounted, delete);
            if kept {
                let error = result.expect_err("a mount point cannot make way");
                assert_eq!(error.exit_code(), 23, "{cell:?}");
                assert_eq!(fs::read(obstacle.join("in")).expect("kept"), b"kept");
            } else {
                if let Err(error) = result {
                    panic!("{cell:?}: {error}");
                }
                assert_eq!(fs::read(&obstacle).expect("delivered"), b"new");
            }
            assert_eq!(
                fs::read(dest.join("source/z")).expect("later file"),
                b"later",
                "{cell:?}"
            );
        }
    }
}

#[test]
fn double_one_file_system_does_not_apply_to_a_dirs_listing() {
    // upstream: flist.c:1716-1718 checks the device only for an entry with
    // FLAG_CONTENT_DIR, which a child gets only under `-r` (flist.c:2762).
    // `-d -xx src/` therefore lists a child on another device like any other
    // directory: created, without its contents, and never reported skipped.
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let mount_point = source_root.join("mount_point");
    fs::create_dir_all(&mount_point).expect("create mount_point");
    fs::write(source_root.join("top.txt"), b"top").expect("write top");
    fs::write(mount_point.join("inner.txt"), b"inner").expect("write inner");

    let dest_root = temp.path().join("dest");
    let mut source_operand = source_root.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let report = with_device_id_override(
        |path, _metadata| {
            if path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new("mount_point"))
            {
                Some(2)
            } else {
                Some(1)
            }
        },
        || {
            plan.execute_with_report(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .recursive(false)
                    .dirs(true)
                    .with_one_file_system_level(2)
                    .collect_events(true),
            )
        },
    )
    .expect("copy executes");

    assert!(dest_root.join("top.txt").is_file());
    let copied = dest_root.join("mount_point");
    assert!(
        copied.is_dir(),
        "-d lists the child dir even across devices"
    );
    assert_eq!(
        fs::read_dir(&copied).expect("read child dir").count(),
        0,
        "-d never lists a child dir's contents"
    );
    assert!(
        report
            .records()
            .iter()
            .all(|record| record.action() != &LocalCopyAction::SkippedMountPoint),
        "no mount-point check runs without -r"
    );
}
