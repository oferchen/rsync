#[test]
fn execute_with_trailing_separator_copies_contents() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"contents").expect("write file");

    let dest_root = temp.path().join("dest");
    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");
    assert!(dest_root.join("nested").exists());
    assert!(!dest_root.join("source").exists());
    assert!(summary.files_copied() >= 1);
}

#[test]
fn execute_skips_directories_when_recursion_disabled_without_dirs() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested_dir = source_root.join("child");
    fs::create_dir_all(&nested_dir).expect("create nested dir");
    fs::write(nested_dir.join("file.txt"), b"payload").expect("write payload");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(false)
        .dirs(false)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("execution succeeds");
    let summary = report.summary();

    assert_eq!(summary.directories_total(), 1);
    assert_eq!(summary.directories_created(), 0);
    assert_eq!(summary.files_copied(), 0);

    let records = report.records();
    assert!(
        records
            .iter()
            .any(|record| record.action() == &LocalCopyAction::SkippedDirectory),
        "expected skipped directory record, got {records:?}"
    );
    assert!(
        !dest_root.join("source").exists(),
        "destination should not contain skipped directory"
    );
}

#[test]
fn execute_creates_directories_when_dirs_enabled_without_recursion() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested_dir = source_root.join("child");
    fs::create_dir_all(&nested_dir).expect("create nested dir");
    fs::write(nested_dir.join("file.txt"), b"payload").expect("write payload");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(false)
        .dirs(true)
        .collect_events(true);
    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("execution succeeds");
    let summary = report.summary();

    assert_eq!(summary.directories_total(), 1);
    assert_eq!(summary.directories_created(), 1);
    assert_eq!(summary.files_copied(), 0);

    let records = report.records();
    assert!(
        records.iter().any(|record| {
            record.action() == &LocalCopyAction::DirectoryCreated
                && record.relative_path() == std::path::Path::new("source")
        }),
        "expected directory creation record, got {records:?}"
    );
    assert!(dest_root.join("source").is_dir());
    assert!(
        !dest_root.join("source").join("child").exists(),
        "dirs flag should not create nested directories"
    );
}

#[test]
fn execute_into_child_directory_succeeds_without_recursing() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested_dir = source_root.join("dir");
    fs::create_dir_all(&nested_dir).expect("create nested dir");
    fs::write(source_root.join("root.txt"), b"root").expect("write root");
    fs::write(nested_dir.join("child.txt"), b"child").expect("write nested");

    let dest_root = source_root.join("child");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy into child succeeds");

    assert_eq!(
        fs::read(dest_root.join("source").join("root.txt")).expect("read root copy"),
        b"root"
    );
    assert_eq!(
        fs::read(dest_root.join("source").join("dir").join("child.txt")).expect("read nested copy"),
        b"child"
    );
    assert!(
        !dest_root.join("source").join("child").exists(),
        "destination recursion detected at {}",
        dest_root.join("source").join("child").display()
    );
    assert!(summary.files_copied() >= 2);
}

#[test]
fn execute_with_delete_removes_extraneous_entries() {
    let temp = create_tempdir();

    // Write destination FIRST so its mtime is older than source.
    // Both "fresh" and "stale" are 5 bytes, so without distinct mtimes the
    // metadata skip check would consider them identical (matching upstream
    // rsync behavior where size+mtime match → skip).
    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"stale").expect("write stale");
    fs::write(dest_root.join("extra.txt"), b"extra").expect("write extra");
    let past = filetime::FileTime::from_unix_time(1_000_000, 0);
    ::test_support::file_times::set_file_mtime(dest_root.join("keep.txt"), past)
        .expect("set old mtime");

    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("keep.txt"), b"fresh").expect("write keep");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("keep.txt")).expect("read keep"),
        b"fresh"
    );
    assert!(!dest_root.join("extra.txt").exists());
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.items_deleted(), 1);
}

#[test]
fn execute_with_delete_after_removes_extraneous_entries() {
    let temp = create_tempdir();

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"stale").expect("write stale");
    fs::write(dest_root.join("extra.txt"), b"extra").expect("write extra");
    let past = filetime::FileTime::from_unix_time(1_000_000, 0);
    ::test_support::file_times::set_file_mtime(dest_root.join("keep.txt"), past)
        .expect("set old mtime");

    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("keep.txt"), b"fresh").expect("write keep");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete_after(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("keep.txt")).expect("read keep"),
        b"fresh"
    );
    assert!(!dest_root.join("extra.txt").exists());
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.items_deleted(), 1);
}

#[test]
fn execute_with_delete_delay_removes_extraneous_entries() {
    let temp = create_tempdir();

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"stale").expect("write stale");
    fs::write(dest_root.join("extra.txt"), b"extra").expect("write extra");
    let past = filetime::FileTime::from_unix_time(1_000_000, 0);
    ::test_support::file_times::set_file_mtime(dest_root.join("keep.txt"), past)
        .expect("set old mtime");

    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("keep.txt"), b"fresh").expect("write keep");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete_delay(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("keep.txt")).expect("read keep"),
        b"fresh"
    );
    assert!(!dest_root.join("extra.txt").exists());
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.items_deleted(), 1);
}

#[test]
fn execute_with_delete_before_removes_conflicting_entries() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("file"), b"fresh").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(dest_root.join("file")).expect("create conflicting directory");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete_before(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds with delete-before");

    let target = dest_root.join("file");
    assert_eq!(fs::read(&target).expect("read copied file"), b"fresh");
    assert!(target.is_file());
    assert_eq!(summary.files_copied(), 1);
    // upstream: generator.c:2189-2192 clears the conflicting (empty) directory with
    // DEL_FOR_FILE, which delete.c:191 delete_item() removes silently and
    // without a stats.deleted_files bump. The directory has no contents to
    // recurse over, so no deletions are counted for the make-room replacement.
    assert_eq!(summary.items_deleted(), 0);
}

#[test]
fn execute_with_max_delete_limit_enforced() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("keep.txt"), b"fresh").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create destination root");
    fs::write(dest_root.join("keep.txt"), b"stale").expect("write stale");
    fs::write(dest_root.join("extra-1.txt"), b"extra").expect("write extra 1");
    fs::write(dest_root.join("extra-2.txt"), b"extra").expect("write extra 2");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .max_deletions(Some(1));

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("max-delete should stop deletions");

    match error.kind() {
        LocalCopyErrorKind::DeleteLimitExceeded { skipped } => assert_eq!(*skipped, 1),
        other => panic!("unexpected error kind: {other:?}"),
    }

    let remaining = [
        dest_root.join("extra-1.txt").exists(),
        dest_root.join("extra-2.txt").exists(),
    ];
    assert!(remaining.iter().copied().any(|exists| exists));
    assert!(remaining.iter().copied().any(|exists| !exists));
}

#[test]
fn execute_with_max_delete_limit_in_dry_run_reports_error() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("obsolete.txt"), b"extra").expect("write extra");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .max_deletions(Some(0));

    let error = plan
        .execute_with_options(LocalCopyExecution::DryRun, options)
        .expect_err("dry-run should stop deletions when limit is zero");

    match error.kind() {
        LocalCopyErrorKind::DeleteLimitExceeded { skipped } => assert_eq!(*skipped, 1),
        other => panic!("unexpected error kind: {other:?}"),
    }

    assert!(dest_root.join("obsolete.txt").exists());
}

#[test]
fn execute_with_delete_respects_dry_run() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::write(source_root.join("keep.txt"), b"fresh").expect("write keep");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    fs::write(dest_root.join("keep.txt"), b"stale").expect("write stale");
    fs::write(dest_root.join("extra.txt"), b"extra").expect("write extra");
    // Backdate dest so quick-check (same size + mtime) does not skip the file
    let one_hour_ago = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    );
    ::test_support::file_times::set_file_mtime(dest_root.join("keep.txt"), one_hour_ago)
        .expect("backdate dest mtime");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    assert_eq!(
        fs::read(dest_root.join("keep.txt")).expect("read keep"),
        b"stale"
    );
    assert!(dest_root.join("extra.txt").exists());
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.items_deleted(), 1);
}

#[test]
fn execute_with_dry_run_leaves_destination_absent() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"preview").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with(LocalCopyExecution::DryRun)
        .expect("dry-run succeeds");

    assert!(!destination.exists());
}

#[test]
fn execute_without_implied_dirs_requires_existing_parent() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("missing").join("dest.txt");
    fs::write(&source, b"data").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("missing parent should error");

    match error.kind() {
        LocalCopyErrorKind::DestinationEntryFailed {
            entry: DestinationEntry::Parent,
            path,
            ..
        } => {
            assert_eq!(path, destination.parent().expect("parent"));
        }
        other => panic!("unexpected error kind: {other:?}"),
    }
    assert!(!destination.exists());
}

#[test]
fn execute_dry_run_without_implied_dirs_still_enters_the_parent() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("missing").join("dest.txt");
    fs::write(&source, b"data").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let error = plan
        .execute_with_options(LocalCopyExecution::DryRun, options)
        .expect_err("a dry run still enters the destination's parent");
    assert!(matches!(
        error.kind(),
        LocalCopyErrorKind::DestinationEntryFailed {
            entry: DestinationEntry::Parent,
            ..
        }
    ));

    assert!(!destination.exists());
}

// upstream: main.c:714 get_local_name() - --implied-dirs (archive default) does
// NOT auto-create the destination arg's own missing leading prefix; only
// --mkpath does. A single-file transfer to `.../missing/dest.txt` where
// `missing/` is absent must fail with ENOENT and create nothing, exactly like
// --no-implied-dirs (the prefix is strictly above the destination root).
#[test]
fn execute_with_implied_dirs_still_requires_dest_arg_parent() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("missing").join("dest.txt");
    fs::write(&source, b"data").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let error = plan
        .execute()
        .expect_err("missing dest-arg parent should error without --mkpath");

    match error.kind() {
        LocalCopyErrorKind::DestinationEntryFailed {
            entry: DestinationEntry::Parent,
            path,
            source,
        } => {
            assert_eq!(Some(path.as_path()), destination.parent());
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected error kind: {other:?}"),
    }
    assert!(!destination.parent().expect("parent").exists());
    assert!(!destination.exists());
}

#[test]
fn execute_with_mkpath_creates_missing_parents_without_implied_dirs() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("missing").join("dest.txt");
    fs::write(&source, b"data").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false).mkpath(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(destination.exists());
    assert_eq!(fs::read(&destination).expect("read dest"), b"data");
}

#[test]
fn execute_with_dry_run_silently_keeps_directory_on_conflict() {
    // upstream: flist.c:3617-3636 keeps the directory and drops the regular
    // file entry when both share a name. Dry-run reports the same outcome:
    // no error, destination directory preserved.
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    fs::write(&source, b"data").expect("write source");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");
    let conflict_dir = dest_root.join("source.txt");
    fs::create_dir_all(&conflict_dir).expect("create conflicting directory");

    let operands = vec![source.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with(LocalCopyExecution::DryRun)
        .expect("dry-run silently keeps the directory");

    assert!(
        conflict_dir.is_dir(),
        "destination directory should be preserved on conflict"
    );
}

/// `--force` only governs deleting a non-empty directory; it does not let an
/// existing file take a multi-entry file list. rsync 3.5.2 (`-r --force
/// source-dir dest`): `ERROR: destination must be a directory when copying
/// more than 1 file`, exit 3, the file untouched.
/// upstream: main.c:785-790 get_local_name().
#[test]
fn execute_directory_refuses_an_existing_file_even_with_force() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source-dir");
    fs::create_dir_all(&source_root).expect("create source dir");
    fs::write(source_root.join("file.txt"), b"payload").expect("write source file");

    let destination = temp.path().join("dest");
    fs::write(&destination, b"old").expect("write existing file");

    let operands = vec![
        source_root.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let error = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().force_replacements(true),
        )
        .expect_err("--force does not make a file a directory");

    assert!(matches!(
        error.kind(),
        LocalCopyErrorKind::DestinationConflict(DestinationConflict::MoreThanOneFile)
    ));
    assert_eq!(fs::read(&destination).expect("read destination"), b"old");
}

#[cfg(unix)]
#[test]
fn execute_preserves_hard_links() {
    use std::os::unix::fs::MetadataExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    let file_a = source_root.join("file-a");
    let file_b = source_root.join("file-b");
    fs::write(&file_a, b"shared").expect("write source file");
    fs::hard_link(&file_a, &file_b).expect("create hard link");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default().hard_links(true);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_a = dest_root.join("source").join("file-a");
    let dest_b = dest_root.join("source").join("file-b");
    let metadata_a = fs::metadata(&dest_a).expect("metadata a");
    let metadata_b = fs::metadata(&dest_b).expect("metadata b");

    assert_eq!(metadata_a.ino(), metadata_b.ino());
    assert_eq!(metadata_a.nlink(), 2);
    assert_eq!(metadata_b.nlink(), 2);
    assert_eq!(fs::read(&dest_a).expect("read dest a"), b"shared");
    assert_eq!(fs::read(&dest_b).expect("read dest b"), b"shared");
    assert!(summary.hard_links_created() >= 1);
}

#[cfg(unix)]
#[test]
fn execute_without_hard_links_materialises_independent_files() {
    use std::os::unix::fs::MetadataExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    let file_a = source_root.join("file-a");
    let file_b = source_root.join("file-b");
    fs::write(&file_a, b"shared").expect("write source file");
    fs::hard_link(&file_a, &file_b).expect("create hard link");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    let dest_a = dest_root.join("source").join("file-a");
    let dest_b = dest_root.join("source").join("file-b");
    let metadata_a = fs::metadata(&dest_a).expect("metadata a");
    let metadata_b = fs::metadata(&dest_b).expect("metadata b");

    assert_ne!(metadata_a.ino(), metadata_b.ino());
    assert_eq!(metadata_a.nlink(), 1);
    assert_eq!(metadata_b.nlink(), 1);
    assert_eq!(fs::read(&dest_a).expect("read dest a"), b"shared");
    assert_eq!(fs::read(&dest_b).expect("read dest b"), b"shared");
    assert_eq!(summary.hard_links_created(), 0);
}

#[cfg(unix)]
#[test]
fn execute_directory_preserves_mode_777() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o777)).expect("set perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    assert_eq!(dest_metadata.permissions().mode() & 0o777, 0o777);
}

#[cfg(unix)]
#[test]
fn execute_directory_preserves_mode_755() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o755)).expect("set perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    assert_eq!(dest_metadata.permissions().mode() & 0o777, 0o755);
}

#[cfg(unix)]
#[test]
fn execute_directory_preserves_mode_700() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o700)).expect("set perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    assert_eq!(dest_metadata.permissions().mode() & 0o777, 0o700);
}

#[cfg(unix)]
#[test]
fn execute_directory_preserves_mode_750() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o750)).expect("set perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    assert_eq!(dest_metadata.permissions().mode() & 0o777, 0o750);
}

#[cfg(unix)]
#[test]
fn execute_nested_directory_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    let deeply_nested = nested.join("deep");
    fs::create_dir_all(&deeply_nested).expect("create deeply nested");

    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o755)).expect("set root perms");
    fs::set_permissions(&nested, PermissionsExt::from_mode(0o750)).expect("set nested perms");
    fs::set_permissions(&deeply_nested, PermissionsExt::from_mode(0o700)).expect("set deep perms");
    fs::write(deeply_nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_nested = dest_root.join("source").join("nested");
    let dest_deep = dest_nested.join("deep");

    assert_eq!(
        fs::metadata(dest_root.join("source"))
            .expect("root")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(&dest_nested)
            .expect("nested")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(
        fs::metadata(&dest_deep).expect("deep").permissions().mode() & 0o777,
        0o700
    );
}

#[cfg(unix)]
#[test]
fn execute_directory_without_preserve_permissions_uses_default() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o700))
        .expect("set restrictive perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    // No permissions(true) - should not preserve exact mode
    let options = LocalCopyOptions::default();

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    // Without preserve permissions, the mode should NOT be exactly 0o700
    // (it will be modified by umask or use a default)
    let dest_mode = dest_metadata.permissions().mode() & 0o777;
    // The test verifies that when permissions are NOT preserved,
    // the restrictive 0o700 is not necessarily maintained
    assert!(dest_root.is_dir());
    // We don't assert the exact mode since it depends on umask,
    // but we verify the directory was created successfully
    assert!(dest_mode > 0);
}

#[test]
fn execute_recursive_copies_deep_hierarchy() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");

    let deep_path = source_root
        .join("a")
        .join("b")
        .join("c")
        .join("d")
        .join("e");
    fs::create_dir_all(&deep_path).expect("create deep hierarchy");
    fs::write(deep_path.join("deep.txt"), b"deep content").expect("write deep file");
    fs::write(source_root.join("a").join("shallow.txt"), b"shallow").expect("write shallow");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert!(
        dest_root
            .join("source")
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("e")
            .join("deep.txt")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("a")
            .join("shallow.txt")
            .exists()
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("a")
                .join("b")
                .join("c")
                .join("d")
                .join("e")
                .join("deep.txt")
        )
        .expect("read deep"),
        b"deep content"
    );
    assert!(summary.directories_created() >= 5);
}

#[test]
fn execute_recursive_copies_wide_hierarchy() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");

    for i in 0..10 {
        let dir = source_root.join(format!("dir{i:02}"));
        fs::create_dir_all(&dir).expect("create sibling dir");
        fs::write(dir.join("file.txt"), format!("content{i}").as_bytes()).expect("write file");
    }

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    for i in 0..10 {
        let dest_file = dest_root
            .join("source")
            .join(format!("dir{i:02}"))
            .join("file.txt");
        assert!(dest_file.exists(), "file in dir{i:02} should exist");
        assert_eq!(
            fs::read(&dest_file).expect("read file"),
            format!("content{i}").as_bytes()
        );
    }
    assert!(summary.directories_created() >= 10);
    assert_eq!(summary.files_copied(), 10);
}

#[test]
fn execute_recursive_handles_empty_directories() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let empty_dir = source_root.join("empty");
    fs::create_dir_all(&empty_dir).expect("create empty dir");
    // Also create a non-empty sibling to ensure the copy actually runs
    let nonempty = source_root.join("nonempty");
    fs::create_dir_all(&nonempty).expect("create nonempty");
    fs::write(nonempty.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert!(dest_root.join("source").join("empty").is_dir());
    assert!(
        dest_root
            .join("source")
            .join("nonempty")
            .join("file.txt")
            .exists()
    );
    assert!(summary.directories_created() >= 2);
}

#[test]
fn execute_recursive_with_prune_empty_dirs_removes_empty_directories() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let empty_dir = source_root.join("empty");
    fs::create_dir_all(&empty_dir).expect("create empty dir");
    let nonempty = source_root.join("nonempty");
    fs::create_dir_all(&nonempty).expect("create nonempty");
    fs::write(nonempty.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().prune_empty_dirs(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        !dest_root.join("source").join("empty").exists(),
        "empty dir should be pruned"
    );
    assert!(
        dest_root
            .join("source")
            .join("nonempty")
            .join("file.txt")
            .exists()
    );
}

#[test]
fn execute_recursive_disabled_only_copies_single_level() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(source_root.join("root.txt"), b"root").expect("write root file");
    fs::write(nested.join("nested.txt"), b"nested").expect("write nested file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().recursive(false).dirs(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("source").is_dir());
    assert!(
        !dest_root.join("source").join("nested").exists(),
        "nested dir should not be copied"
    );
    assert!(
        !dest_root.join("source").join("root.txt").exists(),
        "files should not be copied without recursion"
    );
}

#[cfg(unix)]
#[test]
fn execute_directory_fails_on_permission_denied_when_creating() {
    use std::os::unix::fs::PermissionsExt;

    // Skip if running as root (root can write anywhere)
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::set_permissions(&dest_root, PermissionsExt::from_mode(0o555)).expect("make readonly");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    fs::set_permissions(&dest_root, PermissionsExt::from_mode(0o755)).expect("restore perms");

    // upstream: generator.c:1910-1924 - the failed mkdir is reported where it
    // happens, its contents are skipped, and the run ends RERR_PARTIAL rather
    // than aborting with the mkdir's own errno.
    let error = result.expect_err("a failed mkdir must still fail the run");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::PartialTransfer),
        "unexpected error kind: {:?}",
        error.kind()
    );
    assert_eq!(error.exit_code(), 23);
    assert!(!dest_root.join("source").exists());
}

#[test]
fn execute_directory_already_exists_succeeds() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("pre-create dest");

    // Use trailing separator to copy contents directly into dest
    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert!(dest_root.join("file.txt").exists());
    assert!(summary.files_copied() >= 1);
}

#[test]
fn execute_directory_nested_already_exists_merges_content() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let source_nested = source_root.join("nested");
    fs::create_dir_all(&source_nested).expect("create source nested");
    fs::write(source_nested.join("new.txt"), b"new content").expect("write new");

    let dest_root = temp.path().join("dest");
    let dest_nested = dest_root.join("nested");
    fs::create_dir_all(&dest_nested).expect("pre-create dest nested");
    fs::write(dest_nested.join("existing.txt"), b"existing content").expect("write existing");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute().expect("copy succeeds");

    assert!(dest_nested.join("new.txt").exists());
    assert!(dest_nested.join("existing.txt").exists());
    assert_eq!(
        fs::read(dest_nested.join("new.txt")).expect("read new"),
        b"new content"
    );
    assert_eq!(
        fs::read(dest_nested.join("existing.txt")).expect("read existing"),
        b"existing content"
    );
}

/// A directory and its child are two entries, which an existing file cannot
/// hold. rsync 3.5.2 (`-r source dest`): `ERROR: destination must be a
/// directory when copying more than 1 file`, exit 3, the file untouched.
/// upstream: main.c:785-790 get_local_name().
#[test]
fn execute_directory_refuses_an_existing_destination_file() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source dir");
    fs::write(source_root.join("child.txt"), b"content").expect("write child");

    let destination = temp.path().join("dest");
    fs::write(&destination, b"existing file").expect("write destination file");

    let operands = vec![
        source_root.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let error = plan
        .execute()
        .expect_err("an existing file cannot hold two entries");

    assert!(matches!(
        error.kind(),
        LocalCopyErrorKind::DestinationConflict(DestinationConflict::MoreThanOneFile)
    ));
    assert_eq!(
        fs::read(&destination).expect("read destination"),
        b"existing file"
    );
}

#[test]
fn execute_dry_run_does_not_create_directory() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with(LocalCopyExecution::DryRun)
        .expect("dry-run succeeds");

    assert!(
        !dest_root.exists(),
        "destination should not be created in dry-run"
    );
    assert!(
        summary.directories_created() >= 1,
        "should report would-be created directories"
    );
}

#[test]
fn execute_dry_run_reports_correct_directory_counts() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("a").join("b").join("c");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with(LocalCopyExecution::DryRun)
        .expect("dry-run succeeds");

    assert!(!dest_root.exists());
    // source + a + b + c = 4 directories
    assert!(summary.directories_total() >= 4);
    assert!(summary.directories_created() >= 4);
}

#[test]
fn execute_dry_run_with_existing_destination_reports_no_creation() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"new content").expect("write source");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("pre-create dest");
    fs::write(dest_root.join("file.txt"), b"old content").expect("write existing");
    // Backdate dest so quick-check (same size + mtime) does not skip the file
    let one_hour_ago = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    );
    ::test_support::file_times::set_file_mtime(dest_root.join("file.txt"), one_hour_ago)
        .expect("backdate dest mtime");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with(LocalCopyExecution::DryRun)
        .expect("dry-run succeeds");

    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read"),
        b"old content"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn execute_dry_run_with_collect_events_records_directory_creation() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().collect_events(true);

    let report = plan
        .execute_with_report(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    let records = report.records();
    let dir_created_count = records
        .iter()
        .filter(|r| r.action() == &LocalCopyAction::DirectoryCreated)
        .count();

    assert!(
        dir_created_count >= 2,
        "should record directory creations, got {dir_created_count}"
    );
    assert!(!dest_root.exists());
}

#[cfg(unix)]
#[test]
fn execute_directory_preserve_times_sets_mtime() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    // Write file first, then set directory mtime
    // (writing files modifies parent directory mtime)
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let fixed_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&source_root, fixed_mtime).expect("set source mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().times(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    let dest_mtime = ::test_support::file_times::mtime_of(&dest_metadata);
    assert_eq!(dest_mtime, fixed_mtime);
}

#[cfg(unix)]
#[test]
fn execute_directory_omit_dir_times_does_not_set_mtime() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    // Write file first, then set directory mtime
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let fixed_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&source_root, fixed_mtime).expect("set source mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().times(true).omit_dir_times(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    let dest_mtime = ::test_support::file_times::mtime_of(&dest_metadata);
    // With omit_dir_times, the directory mtime should NOT be preserved
    assert_ne!(dest_mtime, fixed_mtime);
}

#[cfg(unix)]
#[test]
fn execute_directory_with_chmod_applies_modifiers() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o777)).expect("set full perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Apply chmod modifier to remove write from group and other
    let modifiers = ChmodModifiers::parse("Dgo-w").expect("parse chmod");
    let options = LocalCopyOptions::default()
        .permissions(true)
        .with_chmod(Some(modifiers));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_metadata = fs::metadata(dest_root.join("source")).expect("dest metadata");
    // 0o777 with go-w applied to directories = 0o755
    assert_eq!(dest_metadata.permissions().mode() & 0o777, 0o755);
}

#[test]
fn execute_directory_with_special_characters_in_name() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let special_dir = source_root.join("dir with spaces & special-chars_123");
    fs::create_dir_all(&special_dir).expect("create special dir");
    fs::write(special_dir.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute().expect("copy succeeds");

    assert!(
        dest_root
            .join("source")
            .join("dir with spaces & special-chars_123")
            .join("file.txt")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn execute_directory_with_unicode_name() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let unicode_dir = source_root.join("dir_with_unicode_\u{1F600}_\u{4E2D}\u{6587}");
    fs::create_dir_all(&unicode_dir).expect("create unicode dir");
    fs::write(unicode_dir.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute().expect("copy succeeds");

    assert!(
        dest_root
            .join("source")
            .join("dir_with_unicode_\u{1F600}_\u{4E2D}\u{6587}")
            .join("file.txt")
            .exists()
    );
}

#[test]
fn execute_directory_one_file_system_stays_on_same_device() {
    // This test verifies that the one_file_system option is accepted
    // (actual cross-device testing would require mount points)
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().one_file_system(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest_root
            .join("source")
            .join("nested")
            .join("file.txt")
            .exists()
    );
}

#[test]
fn execute_directory_ignore_existing_skips_existing_dirs() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("new.txt"), b"new content").expect("write new");

    let dest_root = temp.path().join("dest");
    let dest_nested = dest_root.join("nested");
    fs::create_dir_all(&dest_nested).expect("pre-create dest nested");
    fs::write(dest_nested.join("existing.txt"), b"existing").expect("write existing");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().ignore_existing(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_nested.join("existing.txt").exists());
    // Note: ignore_existing affects files, not directories
    // The new.txt should be created since it didn't exist
    assert!(dest_nested.join("new.txt").exists());
}

#[test]
fn execute_directory_existing_only_skips_new_dirs() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let new_dir = source_root.join("new_dir");
    let existing_dir = source_root.join("existing_dir");
    fs::create_dir_all(&new_dir).expect("create new_dir");
    fs::create_dir_all(&existing_dir).expect("create existing_dir");
    fs::write(new_dir.join("file.txt"), b"new").expect("write new");
    fs::write(existing_dir.join("file.txt"), b"existing_src").expect("write existing");

    let dest_root = temp.path().join("dest");
    let dest_existing = dest_root.join("existing_dir");
    fs::create_dir_all(&dest_existing).expect("pre-create existing_dir at dest");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().existing_only(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // new_dir should NOT be created because it doesn't exist at destination
    assert!(!dest_root.join("new_dir").exists());
    // existing_dir exists but file.txt does NOT exist in dest, so it's skipped
    assert!(!dest_existing.join("file.txt").exists());
    // No files should have been copied since none existed at destination
    assert_eq!(summary.files_copied(), 0);
    // The existing_dir was present at destination so it should be counted
    assert!(dest_existing.is_dir());
}

#[test]
fn execute_multiple_source_directories_to_destination() {
    let temp = create_tempdir();
    let source_a = temp.path().join("source_a");
    let source_b = temp.path().join("source_b");
    fs::create_dir_all(&source_a).expect("create source_a");
    fs::create_dir_all(&source_b).expect("create source_b");
    fs::write(source_a.join("a.txt"), b"from a").expect("write a");
    fs::write(source_b.join("b.txt"), b"from b").expect("write b");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        source_a.into_os_string(),
        source_b.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute().expect("copy succeeds");

    assert!(dest_root.join("source_a").join("a.txt").exists());
    assert!(dest_root.join("source_b").join("b.txt").exists());
}

/// Regression: upstream `testsuite/merge.test` runs
/// `rsync -avv from1/ from2/ from3/ to/` where `from1/dir-and-not-dir/` is a
/// directory and `from3/dir-and-not-dir` is a regular file of the same name.
/// Upstream `flist.c:3617-3636 flist_sort_and_clean()` deduplicates the
/// colliding entries by keeping the directory and dropping the regular file,
/// so the regular file never reaches the generator.
///
/// The expected outcome: exit code 0, `to/dir-and-not-dir/` preserved as a
/// directory containing the file from `from1/`, and the conflicting file from
/// `from3/` silently dropped.
#[test]
fn execute_multi_source_merge_dir_wins_over_colliding_file() {
    let temp = create_tempdir();
    let from1 = temp.path().join("from1");
    let from2 = temp.path().join("from2");
    let from3 = temp.path().join("from3");
    fs::create_dir_all(from1.join("dir-and-not-dir")).expect("create from1 dir");
    fs::write(from1.join("dir-and-not-dir").join("inside"), b"extra").expect("write inside");
    fs::create_dir_all(&from2).expect("create from2");
    fs::write(from2.join("two"), b"two").expect("write two");
    fs::create_dir_all(&from3).expect("create from3");
    fs::write(from3.join("dir-and-not-dir"), b"not-dir").expect("write colliding file");

    let dest_root = temp.path().join("to");

    let mut from1_op = from1.into_os_string();
    from1_op.push(std::path::MAIN_SEPARATOR.to_string());
    let mut from2_op = from2.into_os_string();
    from2_op.push(std::path::MAIN_SEPARATOR.to_string());
    let mut from3_op = from3.into_os_string();
    from3_op.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![
        from1_op,
        from2_op,
        from3_op,
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with(LocalCopyExecution::Apply)
        .expect("merge succeeds without --force");

    let collided = dest_root.join("dir-and-not-dir");
    assert!(
        collided.is_dir(),
        "directory contributed by from1 must win over from3's file"
    );
    assert_eq!(
        fs::read(collided.join("inside")).expect("read inside"),
        b"extra",
        "contents from the surviving directory must be preserved"
    );
    assert_eq!(
        fs::read(dest_root.join("two")).expect("read two"),
        b"two",
        "unrelated files from other sources must still merge"
    );
}

/// The directory wins whichever operand names it: here the FILE comes first.
/// upstream `flist.c:3618-3622` keeps the directory "because it might have
/// contents in the list", so keeping the first operand's file would drop the
/// later operand's whole subtree from the destination.
#[test]
fn execute_multi_source_merge_dir_wins_over_an_earlier_file() {
    let temp = create_tempdir();
    let first = temp.path().join("first");
    let second = temp.path().join("second");
    fs::create_dir_all(&first).expect("create first");
    fs::write(first.join("dir-and-not-dir"), b"not-dir").expect("write colliding file");
    fs::write(first.join("plain"), b"first").expect("write plain");
    fs::create_dir_all(second.join("dir-and-not-dir")).expect("create second dir");
    fs::write(second.join("dir-and-not-dir").join("inside"), b"extra").expect("write inside");
    fs::write(second.join("plain"), b"second").expect("write plain");

    let dest_root = temp.path().join("to");
    let mut first_op = first.into_os_string();
    first_op.push(std::path::MAIN_SEPARATOR.to_string());
    let mut second_op = second.into_os_string();
    second_op.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![first_op, second_op, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with(LocalCopyExecution::Apply)
        .expect("merge succeeds");

    let collided = dest_root.join("dir-and-not-dir");
    assert!(
        collided.is_dir(),
        "the later operand's directory must win over the first operand's file"
    );
    assert_eq!(
        fs::read(collided.join("inside")).expect("read inside"),
        b"extra"
    );
    assert_eq!(
        fs::read(dest_root.join("plain")).expect("read plain"),
        b"first",
        "two plain files still keep the first operand's copy"
    );
}

/// Below the destination root the two operands are walked one after the other,
/// so the rule has to hold there too: the file that loses to a directory is
/// never transferred. Copying it first and replacing it afterwards ends with
/// the right tree but reports a transfer rsync 3.5.2 never makes
/// (`flist.c:3618-3622`).
#[test]
fn execute_multi_source_merge_nested_dir_wins_without_copying_the_file() {
    for file_first in [true, false] {
        let temp = create_tempdir();
        let with_file = temp.path().join("with_file");
        let with_dir = temp.path().join("with_dir");
        fs::create_dir_all(with_file.join("d")).expect("create with_file/d");
        fs::write(with_file.join("d").join("n"), b"not-dir").expect("write colliding file");
        fs::write(with_file.join("d").join("p"), b"plain").expect("write plain");
        fs::create_dir_all(with_dir.join("d").join("n")).expect("create with_dir/d/n");
        fs::write(with_dir.join("d").join("n").join("k"), b"inside").expect("write inside");

        let dest_root = temp.path().join("to");
        let mut operands: Vec<_> = [&with_file, &with_dir]
            .into_iter()
            .map(|source| {
                let mut operand = source.clone().into_os_string();
                operand.push(std::path::MAIN_SEPARATOR.to_string());
                operand
            })
            .collect();
        if !file_first {
            operands.reverse();
        }
        operands.push(dest_root.clone().into_os_string());
        let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

        let summary = plan
            .execute_with(LocalCopyExecution::Apply)
            .expect("merge succeeds");

        assert_eq!(
            fs::read(dest_root.join("d").join("n").join("k")).expect("read inside"),
            b"inside",
            "file_first={file_first}: the directory and its contents land"
        );
        assert_eq!(
            summary.files_copied(),
            2,
            "file_first={file_first}: only d/p and d/n/k are transferred"
        );
    }
}

#[test]
fn execute_directory_update_only_copies_newer() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"new content").expect("write source");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::write(dest_root.join("file.txt"), b"old content").expect("write dest");

    let source_file = source_root.join("file.txt");
    let new_time = filetime::FileTime::from_unix_time(2_000_000_000, 0);
    ::test_support::file_times::set_file_mtime(&source_file, new_time).expect("set source mtime");

    let dest_file = dest_root.join("file.txt");
    let old_time = filetime::FileTime::from_unix_time(1_000_000_000, 0);
    ::test_support::file_times::set_file_mtime(&dest_file, old_time).expect("set dest mtime");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().update(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read"),
        b"new content"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn execute_directory_update_skips_older_files() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"old content").expect("write source");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::write(dest_root.join("file.txt"), b"new content").expect("write dest");

    let source_file = source_root.join("file.txt");
    let old_time = filetime::FileTime::from_unix_time(1_000_000_000, 0);
    ::test_support::file_times::set_file_mtime(&source_file, old_time).expect("set source mtime");

    let dest_file = dest_root.join("file.txt");
    let new_time = filetime::FileTime::from_unix_time(2_000_000_000, 0);
    ::test_support::file_times::set_file_mtime(&dest_file, new_time).expect("set dest mtime");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().update(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Dest should keep its newer content
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read"),
        b"new content"
    );
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn execute_directory_archive_mode_preserves_all() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");

    // Write files first, then set directory mtimes
    // (writing files modifies parent directory mtime)
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o755)).expect("set root perms");
    fs::set_permissions(&nested, PermissionsExt::from_mode(0o750)).expect("set nested perms");

    let fixed_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    // Set mtimes after all file operations are complete
    set_file_mtime(&nested, fixed_mtime).expect("set nested mtime");
    set_file_mtime(&source_root, fixed_mtime).expect("set root mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Archive mode: recursive + preserve permissions + preserve times + preserve links
    let options = LocalCopyOptions::default()
        .recursive(true)
        .permissions(true)
        .times(true)
        .links(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_nested = dest_root.join("source").join("nested");

    assert_eq!(
        fs::metadata(dest_root.join("source"))
            .expect("root")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(&dest_nested)
            .expect("nested")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );

    let root_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source")).expect("root"),
    );
    let nested_mtime =
        ::test_support::file_times::mtime_of(&fs::metadata(&dest_nested).expect("nested"));
    assert_eq!(root_mtime, fixed_mtime);
    assert_eq!(nested_mtime, fixed_mtime);
}

#[test]
fn execute_dry_run_with_delete_and_force_reports_all_actions() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("keep.txt"), b"keep").expect("write keep");

    let dest_root = temp.path().join("dest");
    let dest_nested = dest_root.join("nested");
    fs::create_dir_all(&dest_nested).expect("create dest nested");
    fs::write(dest_nested.join("keep.txt"), b"old").expect("write old");
    fs::write(dest_nested.join("extra.txt"), b"extra").expect("write extra");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .delete(true)
        .force_replacements(true)
        .collect_events(true);

    let report = plan
        .execute_with_report(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    let summary = report.summary();

    assert_eq!(
        fs::read(dest_nested.join("keep.txt")).expect("read keep"),
        b"old"
    );
    assert!(dest_nested.join("extra.txt").exists());

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.items_deleted(), 1);
}

#[test]
fn execute_recursive_creates_mixed_content_hierarchy() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("a").join("b").join("c")).expect("create deep");
    fs::create_dir_all(source_root.join("a").join("empty_sibling")).expect("create empty sibling");
    fs::create_dir_all(source_root.join("x").join("y")).expect("create xy");
    fs::write(source_root.join("root.txt"), b"root").expect("write root");
    fs::write(source_root.join("a").join("mid.txt"), b"mid").expect("write mid");
    fs::write(
        source_root.join("a").join("b").join("c").join("deep.txt"),
        b"deep",
    )
    .expect("write deep");
    fs::write(source_root.join("x").join("y").join("leaf.txt"), b"leaf").expect("write leaf");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("source").join("root.txt")).expect("read root"),
        b"root"
    );
    assert_eq!(
        fs::read(dest_root.join("source").join("a").join("mid.txt")).expect("read mid"),
        b"mid"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("a")
                .join("b")
                .join("c")
                .join("deep.txt")
        )
        .expect("read deep"),
        b"deep"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("x")
                .join("y")
                .join("leaf.txt")
        )
        .expect("read leaf"),
        b"leaf"
    );
    assert!(
        dest_root
            .join("source")
            .join("a")
            .join("empty_sibling")
            .is_dir()
    );
    assert_eq!(summary.files_copied(), 4);
    // source + a + b + c + empty_sibling + x + y = 7
    assert!(summary.directories_created() >= 7);
}

#[test]
fn execute_recursive_creates_only_subdirs_no_files() {
    // Source has a tree of directories with no files at all
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("a").join("b")).expect("create a/b");
    fs::create_dir_all(source_root.join("c")).expect("create c");
    fs::create_dir_all(source_root.join("d").join("e").join("f")).expect("create d/e/f");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert!(dest_root.join("source").join("a").join("b").is_dir());
    assert!(dest_root.join("source").join("c").is_dir());
    assert!(
        dest_root
            .join("source")
            .join("d")
            .join("e")
            .join("f")
            .is_dir()
    );
    assert_eq!(summary.files_copied(), 0);
    // source + a + b + c + d + e + f = 7
    assert!(summary.directories_created() >= 7);
}

#[test]
fn execute_recursive_files_at_every_level() {
    // Files at each nesting level to ensure all are copied
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("l1").join("l2").join("l3")).expect("create dirs");
    fs::write(source_root.join("f0.txt"), b"level0").expect("write f0");
    fs::write(source_root.join("l1").join("f1.txt"), b"level1").expect("write f1");
    fs::write(source_root.join("l1").join("l2").join("f2.txt"), b"level2").expect("write f2");
    fs::write(
        source_root.join("l1").join("l2").join("l3").join("f3.txt"),
        b"level3",
    )
    .expect("write f3");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("source").join("f0.txt")).expect("read f0"),
        b"level0"
    );
    assert_eq!(
        fs::read(dest_root.join("source").join("l1").join("f1.txt")).expect("read f1"),
        b"level1"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("l1")
                .join("l2")
                .join("f2.txt")
        )
        .expect("read f2"),
        b"level2"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("l1")
                .join("l2")
                .join("l3")
                .join("f3.txt")
        )
        .expect("read f3"),
        b"level3"
    );
    assert_eq!(summary.files_copied(), 4);
}

#[test]
fn execute_recursive_idempotent_second_run() {
    // Running the same copy twice should succeed; second run copies nothing new
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_file_with_mtime(
        &ctx.source.join("sub").join("file.txt"),
        b"content",
        test_helpers::TEST_TIMESTAMP,
    );

    let operands = ctx.operands_with_trailing_separator();
    let options = LocalCopyOptions::default().times(true);

    // First run: copies the file and creates directories
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan1");
    let summary1 = plan
        .execute_with_options(LocalCopyExecution::Apply, options.clone())
        .expect("first copy succeeds");
    assert_eq!(summary1.files_copied(), 1);
    assert!(summary1.directories_created() >= 1);

    // Second run: file is unchanged (same size + mtime) so should not be re-copied
    let plan2 = LocalCopyPlan::from_operands(&operands).expect("plan2");
    let summary2 = plan2
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("second copy succeeds");

    assert_eq!(summary2.files_copied(), 0);
    assert_eq!(summary2.directories_created(), 0);
    assert_eq!(ctx.read_dest("sub/file.txt"), b"content");
}

#[test]
fn execute_trailing_separator_with_nested_empty_dirs() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("empty1")).expect("create empty1");
    fs::create_dir_all(source_root.join("empty2").join("nested_empty"))
        .expect("create nested empty");
    fs::write(source_root.join("file.txt"), b"root file").expect("write root file");

    let dest_root = temp.path().join("dest");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert!(dest_root.join("empty1").is_dir());
    assert!(dest_root.join("empty2").join("nested_empty").is_dir());
    assert_eq!(
        fs::read(dest_root.join("file.txt")).expect("read"),
        b"root file"
    );
    assert!(
        !dest_root.join("source").exists(),
        "should not contain source dir itself"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn execute_mkpath_creates_deeply_nested_missing_parents() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    fs::write(&source, b"mkpath deep").expect("write source");

    let destination = temp
        .path()
        .join("a")
        .join("b")
        .join("c")
        .join("d")
        .join("dest.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false).mkpath(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(destination.exists());
    assert_eq!(fs::read(&destination).expect("read dest"), b"mkpath deep");
}

#[test]
fn execute_mkpath_with_directory_source_creates_parents() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("nested").join("deep").join("dest");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false).mkpath(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.is_dir());
    assert!(dest_root.join("source").join("file.txt").exists());
    assert_eq!(
        fs::read(dest_root.join("source").join("file.txt")).expect("read"),
        b"content"
    );
}

// upstream: main.c:817 get_local_name() - without --mkpath the destination
// root is created with a single do_mkdir(dest_path); when a leading directory is
// absent that mkdir fails with ENOENT (mkdir_error -> RERR_FILEIO). A recursive
// directory source into a dest with 2+ missing ancestor levels must therefore
// error and create nothing, NOT silently materialise the whole chain the way
// --mkpath would. Regression guard for the local executor over-creating parents.
#[test]
fn execute_directory_source_deep_missing_dest_errors_without_mkpath() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let missing_prefix = temp.path().join("new");
    let dest_root = missing_prefix.join("deep").join("path");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default();

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("deep missing dest parent must error without --mkpath");

    match error.kind() {
        LocalCopyErrorKind::DestinationMkdirFailed { path, source } => {
            assert_eq!(path, &dest_root);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("unexpected error kind: {other:?}"),
    }
    assert_eq!(error.exit_code(), 11, "mkdir_error exits RERR_FILEIO");
    assert!(
        !missing_prefix.exists(),
        "no ancestor chain must be created"
    );
    assert!(!dest_root.exists());
}

// upstream: main.c:817 - a single missing final component is created by the lone
// do_mkdir(dest_path) even without --mkpath (rsync always makes the immediate
// destination directory). Only a missing PARENT is fatal.
#[test]
fn execute_directory_source_single_missing_dest_succeeds_without_mkpath() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("new");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default();

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("single missing final component succeeds without --mkpath");

    assert!(dest_root.is_dir());
    assert!(dest_root.join("source").join("file.txt").exists());
}

#[test]
fn execute_mkpath_dry_run_does_not_create_parents() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    fs::write(&source, b"mkpath dry").expect("write source");

    let destination = temp.path().join("missing").join("deep").join("dest.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false).mkpath(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    assert!(!destination.exists());
    assert!(!temp.path().join("missing").exists());
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn execute_mkpath_with_existing_parents_succeeds() {
    let temp = create_tempdir();
    let source = temp.path().join("source.txt");
    fs::write(&source, b"data").expect("write source");

    let parent = temp.path().join("already").join("exists");
    fs::create_dir_all(&parent).expect("create parent");
    let destination = parent.join("dest.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false).mkpath(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(fs::read(&destination).expect("read"), b"data");
}

#[test]
fn execute_prune_empty_dirs_nested_hierarchy_file_at_bottom() {
    // Deep nesting: only the very deepest directory has a file
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let deep = source_root.join("a").join("b").join("c").join("d");
    fs::create_dir_all(&deep).expect("create deep");
    fs::write(deep.join("bottom.txt"), b"bottom").expect("write bottom");
    fs::create_dir_all(source_root.join("a").join("empty_branch")).expect("create empty branch");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().prune_empty_dirs(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest_root
            .join("source")
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("bottom.txt")
            .exists()
    );
    assert!(
        !dest_root
            .join("source")
            .join("a")
            .join("empty_branch")
            .exists(),
        "empty branch should be pruned"
    );
}

#[test]
fn execute_prune_empty_dirs_with_trailing_separator_and_nested() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("populated").join("sub")).expect("create populated");
    fs::create_dir_all(source_root.join("barren").join("sub")).expect("create barren");
    fs::write(
        source_root.join("populated").join("sub").join("data.txt"),
        b"data",
    )
    .expect("write data");

    let dest_root = temp.path().join("dest");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().prune_empty_dirs(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest_root
            .join("populated")
            .join("sub")
            .join("data.txt")
            .exists()
    );
    assert!(
        !dest_root.join("barren").exists(),
        "barren directory tree should be pruned"
    );
}

#[test]
fn execute_prune_empty_dirs_preserves_dir_with_only_subdirs_containing_files() {
    // Parent dir has no files of its own, but grandchild does
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("parent").join("child")).expect("create dirs");
    fs::write(
        source_root.join("parent").join("child").join("file.txt"),
        b"deep",
    )
    .expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().prune_empty_dirs(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest_root.join("source").join("parent").is_dir(),
        "parent should be kept because grandchild has files"
    );
    assert!(
        dest_root
            .join("source")
            .join("parent")
            .join("child")
            .join("file.txt")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn execute_omit_dir_times_nested_dirs_preserves_file_times_at_all_levels() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("sub1").join("sub2");
    fs::create_dir_all(&nested).expect("create nested");

    let file_root = source_root.join("f_root.txt");
    let file_sub1 = source_root.join("sub1").join("f_sub1.txt");
    let file_sub2 = nested.join("f_sub2.txt");
    fs::write(&file_root, b"root").expect("write root file");
    fs::write(&file_sub1, b"sub1").expect("write sub1 file");
    fs::write(&file_sub2, b"sub2").expect("write sub2 file");

    let root_file_mtime = FileTime::from_unix_time(1_400_000_000, 0);
    let sub1_file_mtime = FileTime::from_unix_time(1_450_000_000, 0);
    let sub2_file_mtime = FileTime::from_unix_time(1_500_000_000, 0);
    let dir_mtime = FileTime::from_unix_time(1_600_000_000, 0);

    set_file_mtime(&file_root, root_file_mtime).expect("set root file mtime");
    set_file_mtime(&file_sub1, sub1_file_mtime).expect("set sub1 file mtime");
    set_file_mtime(&file_sub2, sub2_file_mtime).expect("set sub2 file mtime");
    set_file_mtime(&nested, dir_mtime).expect("set sub2 dir mtime");
    set_file_mtime(nested.parent().unwrap(), dir_mtime).expect("set sub1 dir mtime");
    set_file_mtime(&source_root, dir_mtime).expect("set root dir mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().times(true).omit_dir_times(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // File times should be preserved
    let dest_root_file_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("f_root.txt")).expect("root file metadata"),
    );
    let dest_sub1_file_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("sub1").join("f_sub1.txt"))
            .expect("sub1 file metadata"),
    );
    let dest_sub2_file_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(
            dest_root
                .join("source")
                .join("sub1")
                .join("sub2")
                .join("f_sub2.txt"),
        )
        .expect("sub2 file metadata"),
    );
    assert_eq!(dest_root_file_mtime, root_file_mtime);
    assert_eq!(dest_sub1_file_mtime, sub1_file_mtime);
    assert_eq!(dest_sub2_file_mtime, sub2_file_mtime);

    // Directory times should NOT be preserved
    let dest_root_dir_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source")).expect("root dir metadata"),
    );
    let dest_sub1_dir_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("sub1")).expect("sub1 dir metadata"),
    );
    let dest_sub2_dir_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("sub1").join("sub2"))
            .expect("sub2 dir metadata"),
    );
    assert_ne!(dest_root_dir_mtime, dir_mtime);
    assert_ne!(dest_sub1_dir_mtime, dir_mtime);
    assert_ne!(dest_sub2_dir_mtime, dir_mtime);
}

#[cfg(unix)]
#[test]
fn execute_omit_dir_times_with_trailing_separator() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("sub");
    fs::create_dir_all(&nested).expect("create sub");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let file_mtime = FileTime::from_unix_time(1_500_000_000, 0);
    let dir_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(nested.join("file.txt"), file_mtime).expect("set file mtime");
    set_file_mtime(&nested, dir_mtime).expect("set sub dir mtime");
    set_file_mtime(&source_root, dir_mtime).expect("set root dir mtime");

    let dest_root = temp.path().join("dest");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().times(true).omit_dir_times(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // File time preserved
    let dest_file_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("sub").join("file.txt")).expect("file metadata"),
    );
    assert_eq!(dest_file_mtime, file_mtime);

    // Directory time NOT preserved
    let dest_sub_dir_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("sub")).expect("sub metadata"),
    );
    assert_ne!(dest_sub_dir_mtime, dir_mtime);
}

#[cfg(unix)]
#[test]
fn execute_directory_permissions_with_chmod_nested_applies_to_all_dirs() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("a").join("b");
    fs::create_dir_all(&nested).expect("create nested");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o777)).expect("set root perms");
    fs::set_permissions(
        source_root.join("a").as_path(),
        PermissionsExt::from_mode(0o777),
    )
    .expect("set a perms");
    fs::set_permissions(&nested, PermissionsExt::from_mode(0o777)).expect("set b perms");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Remove write from group and other on directories: 0o777 -> 0o755
    let modifiers = ChmodModifiers::parse("Dgo-w").expect("parse chmod");
    let options = LocalCopyOptions::default()
        .permissions(true)
        .with_chmod(Some(modifiers));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::metadata(dest_root.join("source"))
            .expect("root")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("a"))
            .expect("a")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("a").join("b"))
            .expect("b")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}

#[cfg(unix)]
#[test]
fn execute_directory_preserves_mixed_permissions_in_hierarchy() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let public_dir = source_root.join("public");
    let private_dir = source_root.join("private");
    let shared_dir = source_root.join("shared");
    fs::create_dir_all(&public_dir).expect("create public");
    fs::create_dir_all(&private_dir).expect("create private");
    fs::create_dir_all(&shared_dir).expect("create shared");

    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o755)).expect("set root");
    fs::set_permissions(&public_dir, PermissionsExt::from_mode(0o755)).expect("set public");
    fs::set_permissions(&private_dir, PermissionsExt::from_mode(0o700)).expect("set private");
    fs::set_permissions(&shared_dir, PermissionsExt::from_mode(0o750)).expect("set shared");

    fs::write(public_dir.join("pub.txt"), b"pub").expect("write pub");
    fs::write(private_dir.join("priv.txt"), b"priv").expect("write priv");
    fs::write(shared_dir.join("sh.txt"), b"sh").expect("write sh");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::metadata(dest_root.join("source"))
            .expect("root")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("public"))
            .expect("public")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("private"))
            .expect("private")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("shared"))
            .expect("shared")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
}

#[cfg(unix)]
#[test]
fn execute_directory_permissions_with_dry_run_does_not_set() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o700)).expect("set perms");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::DryRun, options)
        .expect("dry-run succeeds");

    assert!(
        !dest_root.exists(),
        "destination should not be created in dry-run"
    );
    assert!(summary.directories_created() >= 1);
}

#[test]
fn execute_nested_hierarchy_with_overlapping_names() {
    // Test directories with similar names at different levels
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("dir").join("dir").join("dir"))
        .expect("create same-name dirs");
    fs::write(source_root.join("dir").join("file.txt"), b"level1").expect("write level1");
    fs::write(
        source_root.join("dir").join("dir").join("file.txt"),
        b"level2",
    )
    .expect("write level2");
    fs::write(
        source_root
            .join("dir")
            .join("dir")
            .join("dir")
            .join("file.txt"),
        b"level3",
    )
    .expect("write level3");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("source").join("dir").join("file.txt")).expect("l1"),
        b"level1"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("dir")
                .join("dir")
                .join("file.txt")
        )
        .expect("l2"),
        b"level2"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("dir")
                .join("dir")
                .join("dir")
                .join("file.txt")
        )
        .expect("l3"),
        b"level3"
    );
    assert_eq!(summary.files_copied(), 3);
}

#[test]
fn execute_nested_hierarchy_mixed_empty_and_populated() {
    // Verify that a hierarchy with intermixed empty and populated directories works
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    // populated -> empty -> populated
    fs::create_dir_all(source_root.join("top").join("empty").join("bottom")).expect("create dirs");
    fs::write(source_root.join("top").join("top.txt"), b"top").expect("write top");
    fs::write(
        source_root
            .join("top")
            .join("empty")
            .join("bottom")
            .join("bottom.txt"),
        b"bottom",
    )
    .expect("write bottom");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    assert_eq!(
        fs::read(dest_root.join("source").join("top").join("top.txt")).expect("read top"),
        b"top"
    );
    assert!(
        dest_root.join("source").join("top").join("empty").is_dir(),
        "intermediate empty dir should be created"
    );
    assert_eq!(
        fs::read(
            dest_root
                .join("source")
                .join("top")
                .join("empty")
                .join("bottom")
                .join("bottom.txt")
        )
        .expect("read bottom"),
        b"bottom"
    );
    assert_eq!(summary.files_copied(), 2);
}

#[test]
fn execute_directory_with_many_siblings() {
    // Stress test with many sibling directories
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let count = 50;
    for i in 0..count {
        let dir = source_root.join(format!("dir_{i:04}"));
        fs::create_dir_all(&dir).expect("create dir");
        fs::write(dir.join("f.txt"), format!("content_{i}").as_bytes()).expect("write file");
    }

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    for i in 0..count {
        let dest_file = dest_root
            .join("source")
            .join(format!("dir_{i:04}"))
            .join("f.txt");
        assert!(dest_file.exists(), "dir_{i:04}/f.txt should exist");
        assert_eq!(
            fs::read(&dest_file).expect("read"),
            format!("content_{i}").as_bytes()
        );
    }
    assert_eq!(summary.files_copied(), count);
    assert!(summary.directories_created() > count); // source + N dirs
}

#[cfg(unix)]
#[test]
fn execute_directory_prune_empty_dirs_with_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let kept = source_root.join("kept");
    let pruned = source_root.join("pruned");
    fs::create_dir_all(&kept).expect("create kept");
    fs::create_dir_all(&pruned).expect("create pruned");
    fs::set_permissions(&kept, PermissionsExt::from_mode(0o750)).expect("set kept perms");
    fs::set_permissions(&pruned, PermissionsExt::from_mode(0o700)).expect("set pruned perms");
    fs::write(kept.join("file.txt"), b"data").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .prune_empty_dirs(true)
        .permissions(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("source").join("kept").is_dir());
    assert_eq!(
        fs::metadata(dest_root.join("source").join("kept"))
            .expect("kept")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert!(
        !dest_root.join("source").join("pruned").exists(),
        "empty pruned dir should not exist"
    );
}

#[cfg(unix)]
#[test]
fn execute_directory_prune_empty_dirs_with_omit_dir_times() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let kept = source_root.join("kept");
    let pruned = source_root.join("pruned");
    fs::create_dir_all(&kept).expect("create kept");
    fs::create_dir_all(&pruned).expect("create pruned");
    fs::write(kept.join("file.txt"), b"data").expect("write file");

    let dir_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&kept, dir_mtime).expect("set kept mtime");
    set_file_mtime(&source_root, dir_mtime).expect("set root mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .prune_empty_dirs(true)
        .times(true)
        .omit_dir_times(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("source").join("kept").is_dir());
    assert!(!dest_root.join("source").join("pruned").exists());

    // Directory time should NOT be preserved because of omit_dir_times
    let dest_kept_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("kept")).expect("kept metadata"),
    );
    assert_ne!(dest_kept_mtime, dir_mtime);
}

#[test]
fn execute_directory_mkpath_with_prune_empty_dirs() {
    // mkpath creates missing parents, prune removes empty dirs from source
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("kept")).expect("create kept");
    fs::create_dir_all(source_root.join("empty")).expect("create empty");
    fs::write(source_root.join("kept").join("file.txt"), b"data").expect("write file");

    let dest_root = temp.path().join("missing_parent").join("dest");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .mkpath(true)
        .prune_empty_dirs(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(
        dest_root
            .join("source")
            .join("kept")
            .join("file.txt")
            .exists()
    );
    assert!(
        !dest_root.join("source").join("empty").exists(),
        "empty dir should be pruned even with mkpath"
    );
}

#[test]
fn execute_directory_collect_events_records_all_directory_operations() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let nested = source_root.join("a").join("b");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    let operands = vec![source_root.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().collect_events(true);

    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let records = report.records();
    let dir_records: Vec<_> = records
        .iter()
        .filter(|r| r.action() == &LocalCopyAction::DirectoryCreated)
        .collect();

    // Should have created: source, a, b (3 directories)
    assert!(
        dir_records.len() >= 3,
        "expected at least 3 directory creation records, got {}",
        dir_records.len()
    );

    let file_records = records
        .iter()
        .filter(|r| matches!(r.action(), LocalCopyAction::DataCopied))
        .count();
    assert_eq!(file_records, 1);
}

#[test]
fn execute_directory_delete_removes_extraneous_subdirs() {
    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("keep")).expect("create keep");
    fs::write(source_root.join("keep").join("file.txt"), b"data").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(dest_root.join("keep")).expect("pre-create keep");
    fs::write(dest_root.join("keep").join("file.txt"), b"old").expect("write old");
    fs::create_dir_all(dest_root.join("extra_dir")).expect("create extraneous dir");
    fs::write(dest_root.join("extra_dir").join("old.txt"), b"extra").expect("write extra");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().delete(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("keep").join("file.txt").exists());
    assert!(
        !dest_root.join("extra_dir").exists(),
        "extraneous subdir should be deleted"
    );
    assert!(summary.items_deleted() >= 1);
}

#[cfg(unix)]
#[test]
fn execute_directory_archive_preserves_permissions_and_times_nested() {
    use ::test_support::file_times::set_file_mtime;
    use filetime::FileTime;
    use std::os::unix::fs::PermissionsExt;

    let temp = create_tempdir();
    let source_root = temp.path().join("source");
    let sub_a = source_root.join("a");
    let sub_b = sub_a.join("b");
    fs::create_dir_all(&sub_b).expect("create nested");
    fs::write(sub_b.join("file.txt"), b"deep").expect("write file");

    fs::set_permissions(&source_root, PermissionsExt::from_mode(0o755)).expect("set root");
    fs::set_permissions(&sub_a, PermissionsExt::from_mode(0o750)).expect("set a");
    fs::set_permissions(&sub_b, PermissionsExt::from_mode(0o700)).expect("set b");

    let root_mtime = FileTime::from_unix_time(1_600_000_000, 0);
    let a_mtime = FileTime::from_unix_time(1_650_000_000, 0);
    let b_mtime = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&sub_b, b_mtime).expect("set b mtime");
    set_file_mtime(&sub_a, a_mtime).expect("set a mtime");
    set_file_mtime(&source_root, root_mtime).expect("set root mtime");

    let dest_root = temp.path().join("dest");
    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .recursive(true)
        .permissions(true)
        .times(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert_eq!(
        fs::metadata(dest_root.join("source"))
            .expect("root")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("a"))
            .expect("a")
            .permissions()
            .mode()
            & 0o777,
        0o750
    );
    assert_eq!(
        fs::metadata(dest_root.join("source").join("a").join("b"))
            .expect("b")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let dest_root_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source")).expect("root"),
    );
    let dest_a_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("a")).expect("a"),
    );
    let dest_b_mtime = ::test_support::file_times::mtime_of(
        &fs::metadata(dest_root.join("source").join("a").join("b")).expect("b"),
    );
    assert_eq!(dest_root_mtime, root_mtime);
    assert_eq!(dest_a_mtime, a_mtime);
    assert_eq!(dest_b_mtime, b_mtime);
}

#[test]
fn execute_single_nonempty_dir_without_trailing_slash_keeps_source_name() {
    // Regression: copying a single non-empty directory
    // without a trailing slash to a not-yet-existing destination must keep the
    // source directory name as a path component (`a` -> `n/a/...`), matching
    // upstream rsync's get_local_name (file_total > 1). Previously oc-rsync
    // dropped the name and produced `n/b` (the trailing-slash "copy contents"
    // layout) for both `a` and `a/`.
    let temp = create_tempdir();
    let source = temp.path().join("a");
    fs::create_dir_all(&source).expect("create source dir");
    fs::write(source.join("b"), b"b").expect("write b");
    fs::write(source.join("c"), b"c").expect("write c");

    let dest = temp.path().join("n");
    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    plan.execute().expect("copy single dir succeeds");

    assert_eq!(
        fs::read(dest.join("a").join("b")).expect("read n/a/b"),
        b"b"
    );
    assert_eq!(
        fs::read(dest.join("a").join("c")).expect("read n/a/c"),
        b"c"
    );
    assert!(
        !dest.join("b").exists(),
        "source directory name was dropped: found n/b instead of n/a/b"
    );
}

#[test]
fn execute_single_empty_dir_without_trailing_slash_drops_source_name() {
    // Counterpart to the test above: an EMPTY directory source (upstream file_total == 1)
    // takes the single-entry path and is materialised AS the destination, with
    // its own name dropped (`rsync -r empty n` -> `n/`). This must be preserved
    // when fixing the non-empty case above.
    let temp = create_tempdir();
    let source = temp.path().join("empty");
    fs::create_dir_all(&source).expect("create empty source dir");

    let dest = temp.path().join("n");
    let operands = vec![source.into_os_string(), dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    plan.execute().expect("copy empty dir succeeds");

    assert!(dest.is_dir(), "destination directory should be created");
    assert!(
        !dest.join("empty").exists(),
        "empty source name should be dropped, not nested as n/empty"
    );
}
