// Tests for --no-implied-dirs flag
//
// The --no-implied-dirs flag changes directory creation behavior:
// - With implied dirs (default): parent directories are created automatically
// - Without implied dirs: only explicitly listed directories are created

#[test]
#[ignore = "--no-implied-dirs not fully implemented; intermediate directories are still created implicitly"]
fn no_implied_dirs_does_not_create_intermediate_directories() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let deep_dir = source_root.join("level1").join("level2").join("level3");
    fs::create_dir_all(&deep_dir).expect("create deep directory");
    fs::write(deep_dir.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");

    let operands = vec![
        deep_dir.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("should fail without parent directories");

    match error.kind() {
        LocalCopyErrorKind::Io { action, .. } => {
            assert_eq!(*action, "create directory");
        }
        other => panic!("unexpected error kind: {other:?}"),
    }

    // Destination should not exist since parent wasn't created
    assert!(!dest_root.exists());
}

#[test]
fn no_implied_dirs_creates_only_explicit_directories() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    let dir1 = source_root.join("dir1");
    let dir2 = source_root.join("dir2");
    let nested = source_root.join("dir3").join("nested");

    fs::create_dir_all(&dir1).expect("create dir1");
    fs::create_dir_all(&dir2).expect("create dir2");
    fs::create_dir_all(&nested).expect("create nested");

    fs::write(dir1.join("file1.txt"), b"content1").expect("write file1");
    fs::write(dir2.join("file2.txt"), b"content2").expect("write file2");
    fs::write(nested.join("file3.txt"), b"content3").expect("write file3");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Copy only dir1 and dir2, not dir3
    let operands = vec![
        dir1.into_os_string(),
        dir2.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Only explicitly listed directories should exist
    assert!(dest_root.join("dir1").exists());
    assert!(dest_root.join("dir2").exists());
    assert!(dest_root.join("dir1").join("file1.txt").exists());
    assert!(dest_root.join("dir2").join("file2.txt").exists());

    // dir3 should not have been created implicitly
    assert!(!dest_root.join("dir3").exists());

    assert!(summary.files_copied() >= 2);
}

#[test]
fn no_implied_dirs_works_with_relative_paths() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("dir1").join("dir2");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Use relative mode to preserve structure
    let mut source_operand = source_root.into_os_string();
    source_operand.push("/./");
    source_operand.push("dir1/dir2/file.txt");

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // With --relative and --no-implied-dirs the implied leading dirs are still
    // materialized on demand (upstream generator.c:1755-1759 make_path), but
    // without the source's attributes. The deep file must transfer.
    let options = LocalCopyOptions::default()
        .relative_paths(true)
        .implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("relative --no-implied-dirs creates leading dirs on demand");

    assert!(dest_root.join("dir1").join("dir2").exists());
    let copied = dest_root.join("dir1").join("dir2").join("file.txt");
    assert!(copied.exists());
    assert_eq!(fs::read(&copied).expect("read file"), b"content");
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn no_implied_dirs_with_relative_creates_explicit_dirs_only() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let dir1 = source_root.join("dir1");
    let dir2 = dir1.join("dir2");
    fs::create_dir_all(&dir2).expect("create nested");
    fs::write(dir1.join("file1.txt"), b"content1").expect("write file1");
    fs::write(dir2.join("file2.txt"), b"content2").expect("write file2");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Use relative mode with explicit directory in source list
    let mut source_dir_operand = source_root.into_os_string();
    source_dir_operand.push("/./");
    source_dir_operand.push("dir1");

    let operands = vec![source_dir_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .relative_paths(true)
        .implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds with explicit directory");

    // dir1 should exist because it was explicitly listed
    assert!(dest_root.join("dir1").exists());
    assert!(dest_root.join("dir1").join("file1.txt").exists());

    // Nested directories should also exist because recursion includes them
    assert!(dest_root.join("dir1").join("dir2").exists());
    assert!(
        dest_root
            .join("dir1")
            .join("dir2")
            .join("file2.txt")
            .exists()
    );

    assert!(summary.files_copied() >= 2);
}

#[test]
fn no_implied_dirs_files_in_deep_paths_still_work_with_existing_dirs() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let deep_dir = source_root.join("a").join("b").join("c");
    fs::create_dir_all(&deep_dir).expect("create deep directory");
    fs::write(deep_dir.join("file.txt"), b"deep content").expect("write file");

    let dest_root = temp.path().join("dest");

    // Pre-create the parent directory structure
    let dest_deep = dest_root.join("a").join("b").join("c");
    fs::create_dir_all(&dest_deep).expect("create dest structure");

    let operands = vec![
        deep_dir.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds with existing directories");

    assert!(dest_root.join("c").exists());
    assert!(dest_root.join("c").join("file.txt").exists());
    assert_eq!(
        fs::read(dest_root.join("c").join("file.txt")).expect("read file"),
        b"deep content"
    );

    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn no_implied_dirs_with_relative_and_deep_file() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let deep_dir = source_root.join("a").join("b").join("c");
    fs::create_dir_all(&deep_dir).expect("create deep directory");
    fs::write(deep_dir.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Use relative mode with a deep file
    let mut source_operand = source_root.into_os_string();
    source_operand.push("/./");
    source_operand.push("a/b/c/file.txt");

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .relative_paths(true)
        .implied_dirs(false);

    // upstream generator.c:1755-1759: relative + --no-implied-dirs still
    // make_path()s the missing leading dirs (a/b/c) with default attrs and
    // transfers the deep file. This is exactly the relative-implied testsuite
    // scenario that previously errored with "file has vanished".
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("relative --no-implied-dirs materializes deep parents");

    let copied = dest_root.join("a").join("b").join("c").join("file.txt");
    assert!(copied.exists());
    assert_eq!(fs::read(&copied).expect("read file"), b"content");
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn no_implied_dirs_with_mkpath_creates_missing_parents() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    fs::write(&source, b"content").expect("write source");

    let dest_root = temp.path().join("dest");
    let destination = dest_root.join("a").join("b").join("dest.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // --mkpath overrides --no-implied-dirs
    let options = LocalCopyOptions::default().implied_dirs(false).mkpath(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds with mkpath");

    assert!(destination.exists());
    assert_eq!(fs::read(&destination).expect("read"), b"content");
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn no_implied_dirs_recursive_copy_with_nested_structure() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("parent").join("child");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(source_root.join("root.txt"), b"root").expect("write root");
    fs::write(nested.join("nested.txt"), b"nested").expect("write nested");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let operands = vec![
        source_root.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("recursive copy succeeds");

    assert!(dest_root.join("source").exists());
    assert!(dest_root.join("source").join("root.txt").exists());

    // Nested structure should also be created as part of recursion
    assert!(
        dest_root
            .join("source")
            .join("parent")
            .join("child")
            .exists()
    );
    assert!(
        dest_root
            .join("source")
            .join("parent")
            .join("child")
            .join("nested.txt")
            .exists()
    );

    assert!(summary.files_copied() >= 2);
    assert!(summary.directories_created() >= 3);
}

#[test]
fn no_implied_dirs_dry_run_still_enters_the_parent() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    fs::write(&source, b"content").expect("write source");

    let destination = temp.path().join("missing").join("dest.txt");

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

// Regression: a recursive dry-run into a not-yet-existing destination directory
// must succeed with --no-implied-dirs (the default when relative paths are off).
// Upstream `do_mkdir` returns 0 under `dry_run` (syscall.c:2256), so the missing
// destination root and its subdirs never fail a dry run regardless of implied
// dirs. This mirrors `--only-write-batch` (which forces dry_run) copying into a
// missing dest dir; previously the missing root was misclassified as a vanished
// file (exit 24).
#[test]
fn no_implied_dirs_recursive_dry_run_into_missing_dest_succeeds() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("subdir");
    fs::create_dir_all(&nested).expect("create nested source");
    fs::write(source_root.join("file.txt"), b"hello").expect("write file");
    fs::write(nested.join("inner.txt"), b"nested").expect("write nested file");

    // Existing parent, missing final destination directory, trailing slash so
    // the source contents are copied into `dest/missing/`.
    let dest_parent = temp.path().join("dest");
    fs::create_dir_all(&dest_parent).expect("create dest parent");
    let dest_missing = dest_parent.join("missing");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let mut dest_operand = dest_missing.clone().into_os_string();
    dest_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest_operand];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::DryRun, options)
        .expect("recursive dry-run into missing dest must succeed");

    assert_eq!(summary.files_copied(), 2);
    assert!(
        !dest_missing.exists(),
        "dry run must not create the destination directory"
    );
}

#[test]
fn no_implied_dirs_with_trailing_slash_copies_contents() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Use trailing separator to copy contents
    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("nested").exists());
    assert!(dest_root.join("nested").join("file.txt").exists());
    assert!(!dest_root.join("source").exists());

    assert!(summary.files_copied() >= 1);
}

#[test]
fn no_implied_dirs_single_file_requires_existing_parent() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("file.txt");
    fs::write(&source, b"content").expect("write source");

    let destination = temp.path().join("subdir").join("file.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let error = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect_err("should fail without parent directory");

    match error.kind() {
        LocalCopyErrorKind::DestinationEntryFailed {
            entry: DestinationEntry::Parent,
            path,
            ..
        } => {
            assert_eq!(Some(path.as_path()), destination.parent());
        }
        other => panic!("unexpected error kind: {other:?}"),
    }

    assert!(!destination.exists());
}

#[test]
fn no_implied_dirs_succeeds_with_existing_parent() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("file.txt");
    fs::write(&source, b"content").expect("write source");

    let dest_dir = temp.path().join("subdir");
    fs::create_dir_all(&dest_dir).expect("create destination directory");
    let destination = dest_dir.join("file.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds with existing parent");

    assert!(destination.exists());
    assert_eq!(fs::read(&destination).expect("read"), b"content");
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn no_implied_dirs_with_multiple_sources_to_existing_dest() {
    let temp = tempdir().expect("tempdir");
    let source1 = temp.path().join("file1.txt");
    let source2 = temp.path().join("file2.txt");
    fs::write(&source1, b"content1").expect("write source1");
    fs::write(&source2, b"content2").expect("write source2");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        source1.into_os_string(),
        source2.into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().implied_dirs(false);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_root.join("file1.txt").exists());
    assert!(dest_root.join("file2.txt").exists());
    assert_eq!(summary.files_copied(), 2);
}

#[test]
fn no_implied_dirs_collection_reports_correct_events() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![source_root.into_os_string(), dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .implied_dirs(false)
        .collect_events(true);

    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let records = report.records();

    assert!(
        records
            .iter()
            .any(|r| r.action() == &LocalCopyAction::DirectoryCreated)
    );
    assert!(records.iter().any(|r| matches!(
        r.action(),
        LocalCopyAction::DataCopied | LocalCopyAction::MetadataReused
    )));
}

// Mirrors the upstream `relative-implied` testsuite `--no-implied-dirs` half:
// `-aR --no-implied-dirs b/c/file dst/` must transfer dst/b/c/file, creating
// the implied leading dirs with the default mode - upstream's make_path()
// passes ACCESSPERMS (0777) to do_mkdir_at, so the umask decides - rather than
// the source dir's distinctive 0750. Previously oc-rsync errored with
// "file has vanished". upstream: generator.c:1755-1759 make_path().
#[cfg(unix)]
#[test]
fn relative_no_implied_dirs_creates_leading_dirs_with_default_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let base = temp.path().join("rbase").join("a");
    let deep = base.join("b").join("c");
    fs::create_dir_all(&deep).expect("create deep source");
    // Distinctive mode on the implied dir `b`, mirroring the testsuite.
    fs::set_permissions(base.join("b"), fs::Permissions::from_mode(0o750))
        .expect("chmod implied dir");
    fs::write(deep.join("file"), b"data\n").expect("write file");

    let dest_root = temp.path().join("to");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Operand `b/c/file` relative to `rbase/a` via the `./` anchor.
    let mut source_operand = base.into_os_string();
    source_operand.push("/./b/c/file");

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .recursive(true)
        .relative_paths(true)
        .implied_dirs(false)
        .permissions(true);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("relative-implied --no-implied-dirs half succeeds");

    let copied = dest_root.join("b").join("c").join("file");
    assert!(copied.exists());
    assert_eq!(fs::read(&copied).expect("read"), b"data\n");
    assert_eq!(summary.files_copied(), 1);

    // The implied dir `b` must carry the DEFAULT mode, not the source's 0750.
    let b_mode = fs::metadata(dest_root.join("b"))
        .expect("stat implied dir")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        b_mode,
        // `::` because `local_copy::test_support` shadows the crate name here.
        ::test_support::umask_masked(0o777),
        "--no-implied-dirs must give the implied dir the umask-applied default \
         mode, not the source's 0750"
    );
}

// upstream: main.c:865-868 get_local_name() - without --mkpath a missing leading
// prefix of the destination ARGUMENT is never auto-created; entering it fails
// `change_dir#3` with ENOENT and RERR_FILESELECT (3). Archive defaults enable --implied-dirs, which only governs
// source-relative subdirs created UNDER an existing destination root, NOT the
// destination arg's own missing parent. This is the negative control the
// upstream `mkpath` conformance test relies on: a transfer WITHOUT --mkpath
// must NOT create the missing intermediate path.
#[test]
fn default_does_not_create_missing_dest_arg_parent() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("file.txt");
    fs::write(&source, b"content").expect("write source");

    // `a` is the top of the destination arg's own missing leading prefix
    // (strictly above the destination root `.../a/b/c/file.txt`).
    let missing_prefix = temp.path().join("a");
    let destination = temp.path().join("a").join("b").join("c").join("file.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Default options (archive-like: implied_dirs enabled, mkpath disabled).
    let error = plan
        .execute()
        .expect_err("transfer must fail without --mkpath when parent is missing");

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
    assert_eq!(error.exit_code(), 3);

    // Nothing may be created along the missing prefix.
    assert!(!missing_prefix.exists());
    assert!(!destination.exists());
}

// upstream: main.c:759 make_path(dest_path, MKP_DROP_NAME) - --mkpath creates
// the destination arg's leading directories (dropping the final name) and the
// transfer then proceeds. Mirrors the `mkpath` conformance test's positive leg.
#[test]
fn mkpath_creates_missing_dest_arg_parent() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("file.txt");
    fs::write(&source, b"content").expect("write source");

    let destination = temp.path().join("a").join("b").join("c").join("file.txt");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Default implied_dirs stays enabled; --mkpath is what unlocks dest-arg
    // prefix creation.
    let options = LocalCopyOptions::default().mkpath(true);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds with mkpath");

    assert!(destination.exists());
    assert_eq!(fs::read(&destination).expect("read"), b"content");
    assert_eq!(summary.files_copied(), 1);
}

/// Builds `dest/` holding `path` as a symlink to a real sibling directory, and
/// the `src/./path/file` operand that targets it.
#[cfg(unix)]
fn dest_with_symlinked_path_element(temp: &Path, name: &str) -> (OsString, PathBuf) {
    let source_root = temp.join(format!("{name}-src"));
    let listed = source_root.join("path");
    fs::create_dir_all(&listed).expect("create source path dir");
    fs::write(listed.join("file"), b"NEW\n").expect("write source file");

    let dest_root = temp.join(format!("{name}-dest"));
    fs::create_dir_all(dest_root.join("real")).expect("create real dest dir");
    std::os::unix::fs::symlink("real", dest_root.join("path")).expect("plant dest symlink");

    let mut source_operand = source_root.into_os_string();
    source_operand.push("/./");
    source_operand.push("path/file");
    (source_operand, dest_root)
}

/// `--relative --no-implied-dirs` FOLLOWS an existing destination symlink used
/// as a path element, so the write is redirected through it.
///
/// upstream: `generator.c:1755-1756` gates the on-demand `make_path()` on
/// `do_stat_at(dn, &sx.st) < 0` - a FOLLOW-stat. A parent that already resolves
/// to a directory makes that arm dead, leaving the symlink in place, and the
/// later open of `path/file` traverses it. rsync(1) documents the consequence
/// under `--no-implied-dirs`: the receiver "updates path/foo/file using the
/// existing path elements, which means that the file ends up being created in
/// path/bar".
#[cfg(unix)]
#[test]
fn no_implied_dirs_follows_an_existing_dest_symlink_path_element() {
    let temp = tempdir().expect("tempdir");
    let (source_operand, dest_root) = dest_with_symlinked_path_element(temp.path(), "follow");

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .relative_paths(true)
        .implied_dirs(false);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("--no-implied-dirs follows the existing dest symlink");

    assert!(
        dest_root
            .join("path")
            .symlink_metadata()
            .expect("stat path")
            .file_type()
            .is_symlink(),
        "--no-implied-dirs must KEEP the dest symlink, not replace it"
    );
    let through = dest_root.join("real").join("file");
    assert_eq!(
        fs::read(&through).expect("read through the symlink"),
        b"NEW\n",
        "the write must be redirected through the kept symlink into real/"
    );
}

/// Non-vacuity companion, and the guard on the trap: with implied dirs (the
/// default) the SAME fixture must still delete the symlink and recreate it as a
/// real directory. Without this, a fix that simply followed every symlinked
/// path element would also pass the test above.
///
/// upstream: `generator.c:1877-1879` - the implied parent arrives as its own
/// file-list entry, finds a non-directory in its place, and takes the
/// unconditional `delete_item(.., DEL_FOR_DIR)`.
#[cfg(unix)]
#[test]
fn implied_dirs_replaces_the_same_dest_symlink_with_a_real_directory() {
    let temp = tempdir().expect("tempdir");
    let (source_operand, dest_root) = dest_with_symlinked_path_element(temp.path(), "replace");

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().relative_paths(true);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("default implied dirs recreates the path element");

    let planted = dest_root.join("path");
    assert!(
        !planted
            .symlink_metadata()
            .expect("stat path")
            .file_type()
            .is_symlink(),
        "the default must REPLACE the dest symlink with a real directory"
    );
    assert_eq!(
        fs::read(planted.join("file")).expect("read the recreated dir"),
        b"NEW\n",
        "the file must land in the recreated real directory"
    );
    assert!(
        !dest_root.join("real").join("file").exists(),
        "nothing may be written through the replaced symlink"
    );
}

/// A parent that the confined lookup did not find is a symlink to a missing
/// name. Its target can appear, or the symlink can be changed, before the copy
/// acts on that result; following it then would write to a place nobody checked.
///
/// upstream: syscall.c:3655-3659 secure_mkstemp() - no parent, no temp file.
#[cfg(unix)]
#[test]
fn relative_no_implied_dirs_does_not_open_below_a_parent_that_was_missing() {
    type Later = fn(&Path);
    let appears: Later = |root| fs::create_dir(root.join("dst/nowhere")).expect("create nowhere");
    let repointed: Later = |root| {
        fs::remove_file(root.join("dst/sub")).expect("unlink sub");
        std::os::unix::fs::symlink("../out", root.join("dst/sub")).expect("symlink out");
    };
    let base = || {
        LocalCopyOptions::default()
            .relative_paths(true)
            .implied_dirs(false)
            .keep_dirlinks(true)
    };
    let variants = [
        ("plain", base()),
        ("--partial", base().partial(true)),
        ("--inplace", base().inplace(true)),
    ];
    for (options_name, options) in variants {
        for (later_name, later) in [("appears", appears), ("repointed", repointed)] {
            let case = format!("{options_name}, target {later_name}");
            let temp = tempdir().expect("tempdir");
            let root = temp.path().to_path_buf();
            for dir in ["src/sub", "dst", "out"] {
                fs::create_dir_all(root.join(dir)).expect("create dir");
            }
            fs::write(root.join("src/sub/f"), b"new").expect("write f");
            std::os::unix::fs::symlink("nowhere", root.join("dst/sub")).expect("symlink nowhere");
            let ran = std::rc::Rc::new(std::cell::Cell::new(false));
            crate::local_copy::context::set_after_refused_parent({
                let (root, ran) = (root.clone(), std::rc::Rc::clone(&ran));
                move || {
                    later(&root);
                    ran.set(true);
                }
            });

            let operands =
                [root.join("src/./sub/f"), root.join("dst")].map(PathBuf::into_os_string);
            let error = LocalCopyPlan::from_operands(&operands)
                .expect("plan")
                .execute_with_options(LocalCopyExecution::Apply, options.clone())
                .expect_err("the file cannot be created");

            assert!(ran.get(), "{case}: the lookup was not reached");
            assert_eq!(error.exit_code(), 23, "{case}: {error}");
            for dir in ["out", "dst/nowhere"] {
                let entries = fs::read_dir(root.join(dir)).map_or(0, Iterator::count);
                assert_eq!(entries, 0, "{case}: created below {dir}");
            }
        }
    }
}
