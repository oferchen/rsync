// Tests for --remove-source-files flag

#[test]
fn remove_source_files_removes_successfully_transferred_file() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("file.txt"), b"content").expect("write file");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().remove_source_files(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.sources_removed(), 1);
    assert!(
        !ctx.source.join("file.txt").exists(),
        "source file should be removed"
    );
    assert_eq!(
        fs::read(ctx.dest.join("file.txt")).expect("read dest"),
        b"content"
    );
}

#[test]
fn remove_source_files_removes_multiple_files() {
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("file1.txt", Some(b"content1")),
            ("file2.txt", Some(b"content2")),
            ("file3.txt", Some(b"content3")),
        ],
    );
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().remove_source_files(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 3);
    assert_eq!(summary.sources_removed(), 3);
    assert!(!ctx.source.join("file1.txt").exists());
    assert!(!ctx.source.join("file2.txt").exists());
    assert!(!ctx.source.join("file3.txt").exists());
    assert!(ctx.dest.join("file1.txt").exists());
    assert!(ctx.dest.join("file2.txt").exists());
    assert!(ctx.dest.join("file3.txt").exists());
}

#[test]
fn remove_source_files_preserves_unchanged_files() {
    let ctx = test_helpers::setup_copy_test();
    let content = b"unchanged";
    fs::write(ctx.source.join("file.txt"), content).expect("write source");
    fs::create_dir_all(&ctx.dest).expect("create dest");
    fs::write(ctx.dest.join("file.txt"), content).expect("write dest");

    // Set same mtime on both files so they're considered identical
    let timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_times(ctx.source.join("file.txt"), timestamp, timestamp).expect("set source times");
    set_file_times(ctx.dest.join("file.txt"), timestamp, timestamp).expect("set dest times");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .times(true),
        )
        .expect("execution succeeds");

    assert_eq!(summary.files_copied(), 0, "file should not be copied");
    assert_eq!(
        summary.sources_removed(),
        0,
        "unchanged files should not be removed"
    );
    assert!(ctx.source.join("file.txt").exists(), "source should remain");
    assert!(ctx.dest.join("file.txt").exists(), "dest should remain");
}

#[test]
fn remove_source_files_does_not_remove_directories() {
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("dir1/file.txt", Some(b"content1")),
            ("dir2/file.txt", Some(b"content2")),
        ],
    );
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().remove_source_files(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 2);
    assert_eq!(summary.sources_removed(), 2);
    assert!(!ctx.source.join("dir1/file.txt").exists());
    assert!(!ctx.source.join("dir2/file.txt").exists());
    assert!(
        ctx.source.join("dir1").is_dir(),
        "directory should not be removed"
    );
    assert!(
        ctx.source.join("dir2").is_dir(),
        "directory should not be removed"
    );
}

#[test]
fn remove_source_files_with_filter_only_removes_transferred() {
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("include.txt", Some(b"included")),
            ("exclude.log", Some(b"excluded")),
        ],
    );
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let filters = FilterSet::from_rules([FilterRule::exclude("*.log")]).expect("compile filters");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .filters(Some(filters)),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.sources_removed(), 1);
    assert!(!ctx.source.join("include.txt").exists());
    // Excluded file should remain (wasn't transferred)
    assert!(ctx.source.join("exclude.log").exists());
    assert!(ctx.dest.join("include.txt").exists());
    assert!(!ctx.dest.join("exclude.log").exists());
}

#[test]
fn remove_source_files_with_update_preserves_newer_dest() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("file.txt"), b"old content").expect("write source");
    fs::create_dir_all(&ctx.dest).expect("create dest");
    fs::write(ctx.dest.join("file.txt"), b"new content").expect("write dest");

    // Make source older than dest
    let old_time = FileTime::from_unix_time(1_600_000_000, 0);
    let new_time = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_times(ctx.source.join("file.txt"), old_time, old_time).expect("set source times");
    set_file_times(ctx.dest.join("file.txt"), new_time, new_time).expect("set dest times");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .update(true)
                .times(true),
        )
        .expect("execution succeeds");

    assert_eq!(
        summary.files_copied(),
        0,
        "older file should not overwrite newer"
    );
    assert_eq!(
        summary.sources_removed(),
        0,
        "source should not be removed when not transferred"
    );
    assert!(ctx.source.join("file.txt").exists(), "source should remain");
    assert_eq!(
        fs::read(ctx.dest.join("file.txt")).expect("read dest"),
        b"new content",
        "dest should not be modified"
    );
}

#[test]
fn remove_source_files_with_ignore_existing_preserves_source() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("file.txt"), b"source content").expect("write source");
    fs::create_dir_all(&ctx.dest).expect("create dest");
    fs::write(ctx.dest.join("file.txt"), b"existing content").expect("write dest");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .ignore_existing(true),
        )
        .expect("execution succeeds");

    assert_eq!(
        summary.files_copied(),
        0,
        "file should not be copied when dest exists"
    );
    assert_eq!(
        summary.sources_removed(),
        0,
        "source should not be removed when not transferred"
    );
    assert!(ctx.source.join("file.txt").exists(), "source should remain");
    assert_eq!(
        fs::read(ctx.dest.join("file.txt")).expect("read dest"),
        b"existing content",
        "dest should not be modified"
    );
}

#[test]
fn remove_source_files_dry_run_does_not_remove() {
    let ctx = test_helpers::setup_copy_test_with_dest();
    fs::write(ctx.source.join("file.txt"), b"content").expect("write file");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::DryRun,
            LocalCopyOptions::default().remove_source_files(true),
        )
        .expect("dry run succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        summary.sources_removed(),
        0,
        "dry run should not remove sources"
    );
    assert!(
        ctx.source.join("file.txt").exists(),
        "source should remain in dry run"
    );
    assert!(
        !ctx.dest.join("file.txt").exists(),
        "dest should not exist in dry run"
    );
}

#[test]
fn remove_source_files_with_inplace_removes_after_update() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("file.txt"), b"updated content").expect("write source");
    fs::create_dir_all(&ctx.dest).expect("create dest");
    fs::write(ctx.dest.join("file.txt"), b"old content").expect("write dest");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.sources_removed(), 1);
    assert!(!ctx.source.join("file.txt").exists());
    assert_eq!(
        fs::read(ctx.dest.join("file.txt")).expect("read dest"),
        b"updated content"
    );
}

#[test]
fn remove_source_files_removes_nested_files() {
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("a/b/c/file1.txt", Some(b"deep1")),
            ("a/b/file2.txt", Some(b"mid")),
            ("a/file3.txt", Some(b"shallow")),
        ],
    );
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().remove_source_files(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 3);
    assert_eq!(summary.sources_removed(), 3);
    assert!(!ctx.source.join("a/b/c/file1.txt").exists());
    assert!(!ctx.source.join("a/b/file2.txt").exists());
    assert!(!ctx.source.join("a/file3.txt").exists());
    assert!(ctx.source.join("a").is_dir());
    assert!(ctx.source.join("a/b").is_dir());
    assert!(ctx.source.join("a/b/c").is_dir());
    assert!(ctx.dest.join("a/b/c/file1.txt").exists());
    assert!(ctx.dest.join("a/b/file2.txt").exists());
    assert!(ctx.dest.join("a/file3.txt").exists());
}

#[cfg(unix)]
#[test]
fn remove_source_files_removes_symlinks() {
    use std::os::unix::fs::symlink;

    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("target.txt"), b"target").expect("write target");
    symlink(ctx.source.join("target.txt"), ctx.source.join("link.txt")).expect("create symlink");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let operands = vec![
        ctx.source.join("link.txt").into_os_string(),
        ctx.dest.join("link.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .links(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.symlinks_copied(), 1);
    assert_eq!(summary.sources_removed(), 1);
    assert!(
        !ctx.source.join("link.txt").exists(),
        "symlink should be removed"
    );
    assert!(
        ctx.source.join("target.txt").exists(),
        "target should remain"
    );
    assert!(
        ctx.dest.join("link.txt").exists(),
        "symlink should be copied"
    );
}

#[test]
fn remove_source_files_with_whole_file_removes_after_copy() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("file.txt"), b"content").expect("write source");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .whole_file(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.sources_removed(), 1);
    assert!(!ctx.source.join("file.txt").exists());
    assert!(ctx.dest.join("file.txt").exists());
}

#[test]
fn remove_source_files_with_min_size_only_removes_matching() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("small.txt"), b"x").expect("write small");
    fs::write(ctx.source.join("large.txt"), b"x".repeat(1024)).expect("write large");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .min_file_size(Some(100)),
        )
        .expect("copy succeeds");

    assert_eq!(
        summary.files_copied(),
        1,
        "only large file should be copied"
    );
    assert_eq!(
        summary.sources_removed(),
        1,
        "only large file should be removed"
    );
    assert!(
        ctx.source.join("small.txt").exists(),
        "small file should remain"
    );
    assert!(
        !ctx.source.join("large.txt").exists(),
        "large file should be removed"
    );
    assert!(!ctx.dest.join("small.txt").exists());
    assert!(ctx.dest.join("large.txt").exists());
}

#[test]
fn remove_source_files_with_max_size_only_removes_matching() {
    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("small.txt"), b"x").expect("write small");
    fs::write(ctx.source.join("large.txt"), b"x".repeat(1024)).expect("write large");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .max_file_size(Some(100)),
        )
        .expect("copy succeeds");

    assert_eq!(
        summary.files_copied(),
        1,
        "only small file should be copied"
    );
    assert_eq!(
        summary.sources_removed(),
        1,
        "only small file should be removed"
    );
    assert!(
        !ctx.source.join("small.txt").exists(),
        "small file should be removed"
    );
    assert!(
        ctx.source.join("large.txt").exists(),
        "large file should remain"
    );
    assert!(ctx.dest.join("small.txt").exists());
    assert!(!ctx.dest.join("large.txt").exists());
}

#[test]
fn remove_source_files_with_existing_only_when_updated() {
    let ctx = test_helpers::setup_copy_test();
    // Use different sizes to trigger transfer
    fs::write(ctx.source.join("update.txt"), b"new_data").expect("write update");
    fs::write(ctx.source.join("new.txt"), b"new file").expect("write new");
    fs::create_dir_all(&ctx.dest).expect("create dest");
    fs::write(ctx.dest.join("update.txt"), b"old_value").expect("write old");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .existing_only(true),
        )
        .expect("copy succeeds");

    assert_eq!(
        summary.files_copied(),
        1,
        "only existing file should be updated"
    );
    assert_eq!(
        summary.sources_removed(),
        1,
        "only updated file should be removed"
    );
    assert!(
        !ctx.source.join("update.txt").exists(),
        "updated file should be removed"
    );
    assert!(
        ctx.source.join("new.txt").exists(),
        "new file should remain (not transferred)"
    );
    assert!(ctx.dest.join("update.txt").exists());
    assert!(!ctx.dest.join("new.txt").exists());
}

#[cfg(unix)]
#[test]
fn remove_source_files_with_permissions_removes_after_copy() {
    use std::os::unix::fs::PermissionsExt;

    let ctx = test_helpers::setup_copy_test();
    fs::write(ctx.source.join("file.txt"), b"content").expect("write source");

    let mut perms = fs::metadata(ctx.source.join("file.txt"))
        .expect("source metadata")
        .permissions();
    perms.set_mode(0o600);
    fs::set_permissions(ctx.source.join("file.txt"), perms).expect("set source perms");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let operands = vec![
        ctx.source.join("file.txt").into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .permissions(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.sources_removed(), 1);
    assert!(!ctx.source.join("file.txt").exists());

    let dest_perms = fs::metadata(ctx.dest.join("file.txt"))
        .expect("dest metadata")
        .permissions();
    assert_eq!(
        dest_perms.mode() & 0o777,
        0o600,
        "permissions should be preserved"
    );
}

#[test]
fn remove_source_files_summary_tracks_count() {
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("file1.txt", Some(b"one")),
            ("file2.txt", Some(b"two")),
            ("file3.txt", Some(b"three")),
        ],
    );
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let mut source_operand = ctx.source.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, ctx.dest.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().remove_source_files(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.sources_removed(), 3);
    assert_eq!(summary.files_copied(), 3);
}

#[cfg(unix)]
#[test]
fn remove_source_files_unlink_failure_exits_partial() {
    use std::os::unix::fs::PermissionsExt;

    // Data safety: a source we cannot unlink must be left in place and the run
    // must finish RERR_PARTIAL (23) without aborting, mirroring upstream
    // successful_send() where a failed do_unlink() sets got_xfer_error.
    if rustix::process::geteuid().as_raw() == 0 {
        return; // root bypasses the directory write bit, so the unlink succeeds
    }

    let ctx = test_helpers::setup_copy_test();
    let locked = ctx.source.join("locked");
    fs::create_dir_all(&locked).expect("create locked dir");
    let src_file = locked.join("file.txt");
    fs::write(&src_file, b"content").expect("write source");
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let operands = vec![
        src_file.clone().into_os_string(),
        ctx.dest.join("file.txt").into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Deny write on the source's parent directory so its unlink fails (EACCES).
    fs::set_permissions(&locked, PermissionsExt::from_mode(0o555)).expect("lock dir");

    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().remove_source_files(true),
    );

    // Restore permissions so the tempdir can be cleaned up regardless of outcome.
    let _ = fs::set_permissions(&locked, PermissionsExt::from_mode(0o755));

    let error = result.expect_err("a failed source unlink must surface an error");
    assert_eq!(
        error.exit_code(),
        23,
        "a failed source unlink must exit RERR_PARTIAL (23)"
    );
    assert!(
        src_file.exists(),
        "the source must remain when its unlink failed"
    );
    assert!(
        ctx.dest.join("file.txt").exists(),
        "the destination copy must still be written"
    );
}

#[test]
fn remove_source_files_with_relative_paths() {
    let ctx = test_helpers::setup_copy_test();
    test_helpers::create_test_tree(
        &ctx.source,
        &[
            ("dir1/file1.txt", Some(b"content1")),
            ("dir2/file2.txt", Some(b"content2")),
        ],
    );
    fs::create_dir_all(&ctx.dest).expect("create dest");

    let operands = vec![
        ctx.source
            .join(".")
            .join("dir1")
            .join("file1.txt")
            .into_os_string(),
        ctx.source
            .join(".")
            .join("dir2")
            .join("file2.txt")
            .into_os_string(),
        ctx.dest.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .remove_source_files(true)
                .relative_paths(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 2);
    assert_eq!(summary.sources_removed(), 2);
    assert!(!ctx.source.join("dir1/file1.txt").exists());
    assert!(!ctx.source.join("dir2/file2.txt").exists());
    assert!(ctx.dest.join("dir1/file1.txt").exists());
    assert!(ctx.dest.join("dir2/file2.txt").exists());
}

/// Runs a local `-r --remove-source-files` copy of `<root>/op/` and calls
/// `change` once, when the first file `a` has been copied.
#[cfg(unix)]
fn remove_source_copy_with_change(
    root: &Path,
    options: LocalCopyOptions,
    change: impl FnOnce(),
) -> Result<LocalCopySummary, LocalCopyError> {
    let mut source = root.join("op").into_os_string();
    source.push("/");
    let plan =
        LocalCopyPlan::from_operands(&[source, root.join("dst").into_os_string()]).expect("plan");
    let mut change = Some(change);
    let mut handler = |record: LocalCopyRecord| {
        if record.relative_path() == Path::new("a")
            && let Some(change) = change.take()
        {
            change();
        }
    };
    let result = plan.execute_with_options_and_handler(
        LocalCopyExecution::Apply,
        options.recursive(true).remove_source_files(true),
        Some(&mut handler),
    );
    assert!(change.is_none(), "the source never changed");
    result
}

/// `op` and `other` with the same names, sizes and times.
#[cfg(unix)]
fn twin_source_trees() -> tempfile::TempDir {
    let temp = tempdir().expect("tempdir");
    let time = FileTime::from_unix_time(1_700_000_000, 0);
    for (dir, data) in [("op", b"listed"), ("other", b"unsent")] {
        fs::create_dir_all(temp.path().join(dir).join("sub")).expect("create");
        for name in ["a", "b", "sub/f"] {
            let path = temp.path().join(dir).join(name);
            fs::write(&path, data).expect("write");
            set_file_times(&path, time, time).expect("set times");
        }
    }
    temp
}

/// upstream: a local copy's sender is in the operand directory it listed
/// (flist.c:3006-3014), so a symlink that takes its name does not redirect the
/// removal to files that were never copied.
#[cfg(unix)]
#[test]
fn remove_source_files_keeps_to_the_operand_directory_it_listed() {
    let temp = twin_source_trees();
    let root = temp.path();
    let summary = remove_source_copy_with_change(root, LocalCopyOptions::default(), || {
        fs::rename(root.join("op"), root.join("moved")).expect("move op");
        std::os::unix::fs::symlink("other", root.join("op")).expect("link op");
    })
    .expect("copy succeeds");

    for name in ["a", "b", "sub/f"] {
        assert!(root.join("other").join(name).exists(), "other/{name}");
        assert!(!root.join("moved").join(name).exists(), "moved/{name}");
        assert_eq!(
            fs::read(root.join("dst").join(name)).expect("copy"),
            b"listed"
        );
    }
    assert_eq!(summary.sources_removed(), 3);
}

/// upstream: sender.c:86-207 - a directory below the operand that became a
/// link out of it is not followed for a removal.
#[cfg(unix)]
#[test]
fn remove_source_files_does_not_follow_a_replaced_subdirectory() {
    let temp = twin_source_trees();
    let root = temp.path();
    let _ = remove_source_copy_with_change(root, LocalCopyOptions::default(), || {
        fs::rename(root.join("op/sub"), root.join("moved")).expect("move sub");
        std::os::unix::fs::symlink("../other/sub", root.join("op/sub")).expect("link sub");
    });
    assert!(root.join("other/sub/f").exists(), "never copied");
}

/// upstream: sender.c:441 - the re-check uses `do_stat()` under --copy-links,
/// so a symlink copied as its file still matches, and the link is removed.
#[cfg(unix)]
#[test]
fn remove_source_files_with_copy_links_removes_the_link() {
    let temp = tempdir().expect("tempdir");
    let root = temp.path();
    fs::create_dir(root.join("op")).expect("create op");
    fs::write(root.join("target"), b"content").expect("write target");
    std::os::unix::fs::symlink("../target", root.join("op/link")).expect("link");
    let mut source = root.join("op").into_os_string();
    source.push("/");
    let summary = LocalCopyPlan::from_operands(&[source, root.join("dst").into_os_string()])
        .expect("plan")
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .recursive(true)
                .copy_links(true)
                .remove_source_files(true),
        )
        .expect("copy succeeds");
    assert_eq!(summary.sources_removed(), 1);
    assert!(root.join("op/link").symlink_metadata().is_err());
    assert_eq!(fs::read(root.join("target")).expect("target"), b"content");
}

/// Copies `operands` with `--remove-source-files` and lets a link to `other`
/// take the name `op` once the first operand's `a` is copied.
#[cfg(unix)]
fn copy_with_second_operand_replaced(
    operands: [&str; 2],
) -> (tempfile::TempDir, Result<LocalCopySummary, LocalCopyError>) {
    let temp = twin_source_trees();
    let root = temp.path().to_path_buf();
    fs::create_dir(root.join("first")).expect("create first");
    fs::create_dir(root.join("dst")).expect("create dst");
    fs::rename(root.join("op/a"), root.join("first/a")).expect("move a");
    let [first, second] = operands;
    let operands = [first, second, "dst"].map(|name| root.join(name).into_os_string());
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let mut changed = false;
    let mut handler = |record: LocalCopyRecord| {
        if record.relative_path().ends_with("a") && !changed {
            changed = true;
            fs::rename(root.join("op"), root.join("moved")).expect("move op");
            std::os::unix::fs::symlink("other", root.join("op")).expect("link op");
        }
    };
    let result = plan.execute_with_options_and_handler(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .recursive(true)
            .remove_source_files(true),
        Some(&mut handler),
    );
    assert!(changed, "the source never changed");
    (temp, result)
}

/// upstream: every operand is listed before the first file is sent
/// (flist.c:3006-3067), and a directory that became another one since is
/// refused (flist.c:334-338), with or without a trailing slash: nothing of the
/// new directory is copied or removed, and neither is the link itself.
#[cfg(unix)]
#[test]
fn remove_source_files_refuses_a_second_operand_replaced_during_the_copy() {
    for operands in [["first/", "op/"], ["first", "op"]] {
        let (temp, result) = copy_with_second_operand_replaced(operands);
        let root = temp.path();
        let error = result.expect_err("the replaced operand is an error");
        assert_eq!(error.exit_code(), 23, "{operands:?}: {error}");
        for name in ["b", "sub/f"] {
            assert!(root.join("other").join(name).exists(), "other/{name}");
            assert!(root.join("moved").join(name).exists(), "moved/{name}");
        }
        assert!(root.join("op").is_symlink(), "{operands:?}: link removed");
        for name in ["b", "sub", "op"] {
            let copied = root.join("dst").join(name);
            assert!(copied.symlink_metadata().is_err(), "{operands:?}: {name}");
        }
    }
}

/// upstream: flist.c:3065-3067 - without `--relative` a file operand pins no
/// directory, so its parent is entered under the name it has by then. The file
/// that is copied is the one that is removed.
#[cfg(unix)]
#[test]
fn remove_source_files_removes_the_file_operand_it_copied() {
    let (temp, result) = copy_with_second_operand_replaced(["first/a", "op/b"]);
    let root = temp.path();
    let summary = result.expect("copy succeeds");
    assert_eq!(fs::read(root.join("dst/b")).expect("copy"), b"unsent");
    assert!(!root.join("other/b").exists(), "copied, so removed");
    assert!(root.join("moved/b").exists(), "never copied");
    assert_eq!(summary.sources_removed(), 2);
}

/// Renames `new`, a file with the size and time of `op/<name>`, over it.
#[cfg(unix)]
fn rename_twin_over(root: &Path, name: &str) {
    let new = root.join("new");
    fs::write(&new, b"unsent").expect("write new");
    let time = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_times(&new, time, time).expect("set times");
    fs::rename(&new, root.join("op").join(name)).expect("rename over");
}

/// 3.5.2 compares only size and time before the removal (sender.c:457-466) and
/// would remove a file that was never copied. A deliberate difference: it is
/// not the file that was opened, so it is kept and the run exits 23.
/// `--delay-updates` puts the change between the copy and the removal.
#[cfg(unix)]
#[test]
fn remove_source_files_keeps_a_file_renamed_over_after_it_was_copied() {
    let temp = twin_source_trees();
    let root = temp.path();
    let result = remove_source_copy_with_change(
        root,
        LocalCopyOptions::default().delay_updates(true),
        || rename_twin_over(root, "a"),
    );

    assert_eq!(fs::read(root.join("op/a")).expect("kept"), b"unsent");
    assert_eq!(fs::read(root.join("dst/a")).expect("copy"), b"listed");
    assert!(!root.join("op/b").exists(), "copied and removed");
    let error = result.expect_err("the kept source is an error");
    assert_eq!(error.exit_code(), 23, "{error}");
}

/// A file that took the name before it was opened is the file copied, so it is
/// removed, as in 3.5.2.
#[cfg(unix)]
#[test]
fn remove_source_files_removes_a_file_renamed_over_before_it_was_copied() {
    let temp = twin_source_trees();
    let root = temp.path();
    let summary = remove_source_copy_with_change(root, LocalCopyOptions::default(), || {
        rename_twin_over(root, "b");
    })
    .expect("copy succeeds");

    assert_eq!(fs::read(root.join("dst/b")).expect("copy"), b"unsent");
    assert!(!root.join("op/b").exists(), "copied, so removed");
    assert_eq!(summary.sources_removed(), 3);
}

/// The directory of the entry is entered by name again (upstream:
/// sender.c:427), so it is the new `op` that is looked at. Its file was never
/// copied, so it stays, with exit 23: size, time and inode must all be those of
/// the copied file, as in
/// `remove_source_files_keeps_a_file_renamed_over_after_it_was_copied`.
#[cfg(unix)]
#[test]
fn a_late_removal_keeps_the_file_of_a_replaced_start_directory() {
    for files_from in [false, true] {
        for content in [&b"unsent"[..], b"longer than before"] {
            let temp = twin_source_trees();
            let root = temp.path();
            fs::create_dir(root.join("dst")).expect("create dst");
            let new = root.join("other/a");
            fs::write(&new, content).expect("write new");
            let time = FileTime::from_unix_time(1_700_000_000, 0);
            set_file_times(&new, time, time).expect("set times");
            let operands = ["op/./a", "op/sub/./f", "dst"].map(|name| root.join(name).into());
            let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
            let mut changed = false;
            let mut handler = |record: LocalCopyRecord| {
                if record.relative_path().ends_with("f") && !changed {
                    changed = true;
                    fs::rename(root.join("op"), root.join("moved")).expect("move op");
                    fs::rename(root.join("other"), root.join("op")).expect("replace op");
                }
            };
            let result = plan.execute_with_options_and_handler(
                LocalCopyExecution::Apply,
                LocalCopyOptions::default()
                    .relative_paths(true)
                    .files_from(files_from)
                    .delay_updates(true)
                    .remove_source_files(true),
                Some(&mut handler),
            );

            let cell = format!("files_from {files_from}, {} bytes", content.len());
            assert!(changed, "{cell}: the source never changed");
            assert_eq!(
                fs::read(root.join("op/a")).expect("kept"),
                content,
                "{cell}"
            );
            assert!(root.join("moved/a").exists(), "{cell}: the old file");
            assert_eq!(
                fs::read(root.join("dst/a")).expect("a"),
                b"listed",
                "{cell}"
            );
            let error = result.expect_err("the kept source is an error");
            assert_eq!(error.exit_code(), 23, "{cell}: {error}");
        }
    }
}

/// The start directory is gone, or a file, when the late removals enter it
/// again. Each file that starts there is reported and stays where it is; a
/// missing directory does not mean that its files were removed already.
///
/// The test runs itself once per case, to read what the copy prints.
///
/// upstream: sender.c:427-428, flist.c:710-718
#[cfg(unix)]
#[test]
fn a_late_removal_reports_a_start_directory_it_cannot_enter() {
    const CASE: &str = "OC_RSYNC_TEST_START_DIR";
    if let Some(root) = std::env::var_os(CASE) {
        return remove_late_from_a_lost_start(Path::new(&root));
    }
    let (_crate, module) = module_path!().split_once("::").expect("a module");
    let test = format!("{module}::a_late_removal_reports_a_start_directory_it_cannot_enter");
    for (case, reason) in [
        ("gone", "No such file or directory (2)"),
        ("file", "Not a directory (20)"),
    ] {
        let temp = twin_source_trees();
        let root = temp.path().join(case);
        fs::create_dir(&root).expect("create case");
        for name in ["op", "other"] {
            fs::rename(temp.path().join(name), root.join(name)).expect("move tree");
        }
        let output = std::process::Command::new(std::env::current_exe().expect("test program"))
            .args(["--exact", &test, "--nocapture"])
            .env(CASE, &root)
            .output()
            .expect("run this test");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{case}: {stderr}");
        let line = format!(
            "rsync: [sender] change_dir \"{}\" failed: {reason}",
            root.join("op").display()
        );
        let reports = stderr.lines().filter(|printed| *printed == line).count();
        assert_eq!(reports, 2, "{case}: {stderr}");
    }
}

/// Copies `op/a`, `op/b` and `other/sub/f`, and takes `op` away before the late
/// removals. A file takes its place when `root` ends in `file`.
#[cfg(unix)]
fn remove_late_from_a_lost_start(root: &Path) {
    fs::create_dir(root.join("dst")).expect("create dst");
    let operands = ["op/./a", "op/./b", "other/sub/./f", "dst"].map(|name| root.join(name).into());
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let mut handler = |record: LocalCopyRecord| {
        if record.relative_path().ends_with("f") && root.join("op").is_dir() {
            fs::rename(root.join("op"), root.join("moved")).expect("move op");
            if root.ends_with("file") {
                fs::write(root.join("op"), "a file").expect("replace op");
            }
        }
    };
    let error = plan
        .execute_with_options_and_handler(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .relative_paths(true)
                .delay_updates(true)
                .remove_source_files(true),
            Some(&mut handler),
        )
        .expect_err("the directory cannot be entered");
    assert_eq!(error.exit_code(), 23, "{error}");
    for name in ["a", "b"] {
        assert!(root.join("moved").join(name).exists(), "{name} is kept");
        assert!(root.join("dst").join(name).exists(), "{name} is copied");
    }
    assert!(!root.join("other/sub/f").exists(), "copied and removed");
}
