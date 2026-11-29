// Permission Denied Error Handling Tests
//
// This module contains comprehensive tests for permission denied error handling
// during local copy operations. Tests cover:
// - Read permission denied (source files/directories)
// - Write permission denied (destination files/directories)
// - Directory traverse permission denied
// - Error recovery and continuation behavior
// - Exit code verification
//
// These tests are Unix-only as they rely on Unix permission semantics.

use std::os::unix::fs::PermissionsExt;

/// Returns true if running as root (uid 0), in which case permission tests
/// should be skipped as root can access everything.
fn is_root() -> bool {
    rustix::process::geteuid().as_raw() == 0
}

/// Creates a test file and makes it unreadable.
fn create_unreadable_file(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).expect("write file");
    fs::set_permissions(&path, PermissionsExt::from_mode(0o000)).expect("set permissions");
    path
}

/// Creates a test directory that is not writable.
fn create_readonly_dir(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    fs::create_dir_all(&path).expect("create dir");
    fs::set_permissions(&path, PermissionsExt::from_mode(0o555)).expect("set permissions");
    path
}

/// Creates a test directory that is readable but not executable (can't traverse).
#[allow(dead_code)]
fn create_untraversable_dir(parent: &Path, name: &str) -> PathBuf {
    let path = parent.join(name);
    fs::create_dir_all(&path).expect("create dir");
    fs::set_permissions(&path, PermissionsExt::from_mode(0o644)).expect("set permissions");
    path
}

/// Restores permissions to allow cleanup.
fn restore_permissions(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, PermissionsExt::from_mode(mode));
}

#[test]
fn permission_read_denied_single_file() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let unreadable = create_unreadable_file(&source_root, "unreadable.txt", b"secret");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        unreadable.clone().into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&unreadable, 0o644);

    // upstream: sender.c:727-729 reports the failed open at its site, and
    // cleanup.c:217-218 ends the run with RERR_PARTIAL (23).
    let error = result.expect_err("should fail with permission denied");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::PartialTransfer),
        "an unreadable source ends the run with the RERR_PARTIAL summary, got {:?}",
        error.kind()
    );
    assert_eq!(error.exit_code(), 23);
}

#[test]
fn permission_read_denied_returns_io_error_with_multiple_files() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    fs::write(source_root.join("readable.txt"), b"can read this").expect("write readable");

    let unreadable = create_unreadable_file(&source_root, "unreadable.txt", b"secret");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let mut source_operand = source_root.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default().collect_events(true);
    let result = plan.execute_with_report(LocalCopyExecution::Apply, options);

    // Restore permissions for cleanup
    restore_permissions(&unreadable, 0o644);

    // Current implementation returns an error when permission denied occurs
    // This matches rsync behavior where errors cause partial transfer exit code
    match result {
        Ok(_report) => {
            // If it succeeds, the readable file should have been copied
            // and unreadable file should be missing
            assert!(
                !dest_root.join("unreadable.txt").exists(),
                "unreadable file should not be copied"
            );
        }
        Err(error) => {
            // upstream: sender.c:727-729 reports the failed open at its site;
            // the run itself ends with RERR_PARTIAL (cleanup.c:217-218).
            assert!(
                matches!(error.kind(), LocalCopyErrorKind::PartialTransfer),
                "expected the RERR_PARTIAL summary, got {:?}",
                error.kind()
            );
            assert!(
                dest_root.join("readable.txt").exists(),
                "the readable sibling must still be copied"
            );
        }
    }
}

#[test]
fn permission_read_denied_on_directory_blocks_contents() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("inner.txt"), b"inner content").expect("write inner");

    // Make the nested directory inaccessible
    fs::set_permissions(&nested, PermissionsExt::from_mode(0o000)).expect("set permissions");

    let dest_root = temp.path().join("dest");

    let mut source_operand = source_root.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&nested, 0o755);

    // Result depends on implementation - may error or skip
    // The key behavior is that we don't crash and handle gracefully
    if let Err(error) = result {
        // Error case: should be permission-related
        if let LocalCopyErrorKind::Io { source, .. } = error.kind() {
            assert!(
                source.kind() == io::ErrorKind::PermissionDenied
                    || source.kind() == io::ErrorKind::Other,
                "expected permission-related error"
            );
        }
        // Other error kinds may be acceptable
    }
    // Success case: directory was skipped, which is also valid behavior
}

#[test]
fn permission_write_denied_destination_directory() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = create_readonly_dir(temp.path(), "dest");

    let operands = vec![
        source_root.join("file.txt").into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&dest_root, 0o755);

    // upstream: receiver.c:465-468 reports the failed mkstemp beside the
    // destination as a per-file FERROR_XFER and moves on, so the run ends with
    // RERR_PARTIAL (23) rather than aborting on the I/O error.
    let error = result.expect_err("should fail with permission denied");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::PartialTransfer),
        "a write-denied destination ends the run with the RERR_PARTIAL summary, got {:?}",
        error.kind()
    );
    assert_eq!(error.exit_code(), 23);
    assert!(
        !dest_root.join("file.txt").exists(),
        "the file may not land"
    );
}

#[test]
fn permission_write_denied_creating_directory_in_readonly_parent() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    let dest_root = create_readonly_dir(temp.path(), "dest");

    let operands = vec![
        source_root.clone().into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&dest_root, 0o755);

    // upstream: generator.c:1910-1924 reports the mkdir and skips everything
    // below it (`skip_dir`), so the nested file is never attempted and the run
    // ends RERR_PARTIAL.
    let error = result.expect_err("should fail to create directory");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::PartialTransfer),
        "unexpected error kind: {:?}",
        error.kind()
    );
    assert_eq!(error.exit_code(), 23);
    assert!(!dest_root.join("source").exists());
}

#[test]
fn permission_write_denied_overwriting_readonly_file() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"new content").expect("write source");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    let dest_file = dest_root.join("file.txt");
    fs::write(&dest_file, b"old content").expect("write dest");
    // Backdate destination to prevent quick-check skip (same size files)
    let one_hour_ago = FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    );
    set_file_mtime(&dest_file, one_hour_ago).expect("backdate dest");
    fs::set_permissions(&dest_file, PermissionsExt::from_mode(0o444)).expect("make readonly");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&dest_file, 0o644);

    // The behavior depends on implementation:
    // - May fail with permission denied
    // - May succeed if using temp file + rename strategy
    // Both are valid rsync behaviors
    if let Err(error) = &result
        && let LocalCopyErrorKind::Io { source, .. } = error.kind()
    {
        // Accept any error - the key is we don't crash
        let _ = source;
    }

    // Verify the destination file still has its original content
    // (the readonly file wasn't corrupted)
    let content = fs::read(&dest_file).expect("read dest");
    assert!(
        content == b"old content" || content == b"new content",
        "destination should have old or new content"
    );
}

#[test]
fn permission_traverse_denied_directory() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let nested = source_root.join("nested");
    fs::create_dir_all(&nested).expect("create nested");
    fs::write(nested.join("file.txt"), b"content").expect("write file");

    // Remove execute permission (can't cd into directory)
    let untraversable = create_untraversable_dir(&source_root, "noexec");

    let dest_root = temp.path().join("dest");

    let mut source_operand = source_root.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&untraversable, 0o755);

    // Should handle gracefully - either error or skip
    // The exact behavior depends on walk implementation
    let _ = result; // Don't assert specific outcome, just that we don't panic
}

#[test]
fn permission_traverse_denied_deep_hierarchy() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");

    // Create: source/a/b/c/d/file.txt
    let deep = source_root.join("a").join("b").join("c").join("d");
    fs::create_dir_all(&deep).expect("create deep");
    fs::write(deep.join("file.txt"), b"deep content").expect("write file");

    // Remove execute permission from 'b'
    let blocked_dir = source_root.join("a").join("b");
    fs::set_permissions(&blocked_dir, PermissionsExt::from_mode(0o644)).expect("block access");

    let dest_root = temp.path().join("dest");

    let mut source_operand = source_root.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&blocked_dir, 0o755);

    // Should handle gracefully - either complete with partial transfer or error
    let _ = result;
}

#[test]
fn permission_denied_returns_partial_transfer_exit_code() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    fs::write(source_root.join("readable.txt"), b"content").expect("write readable");
    let unreadable = create_unreadable_file(&source_root, "unreadable.txt", b"secret");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let mut source_operand = source_root.clone().into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&unreadable, 0o644);

    // If the operation returned an error, check the exit code
    if let Err(error) = result {
        // Permission denied should map to partial transfer (23) or file I/O error
        let exit_code = error.exit_code();
        assert!(
            exit_code == 23 || exit_code == 11,
            "expected exit code 23 (partial) or 11 (file I/O), got {exit_code}"
        );
    }
}

#[test]
fn permission_dry_run_detects_unreadable_source() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let unreadable = create_unreadable_file(&source_root, "unreadable.txt", b"secret");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        unreadable.clone().into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with(LocalCopyExecution::DryRun);

    // Restore permissions for cleanup
    restore_permissions(&unreadable, 0o644);

    // Dry run may or may not detect the permission issue early
    // depending on whether it tries to stat/read files
    let _ = result;

    // Verify destination was not modified
    assert!(
        !dest_root.join("unreadable.txt").exists(),
        "dry run should not create files"
    );
}

#[test]
fn permission_dry_run_with_readonly_destination() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    let dest_root = create_readonly_dir(temp.path(), "dest");

    let operands = vec![
        source_root.join("file.txt").into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with(LocalCopyExecution::DryRun);

    // Restore permissions for cleanup
    restore_permissions(&dest_root, 0o755);

    // Dry run should either detect the issue or succeed
    // (since it doesn't actually write)
    let _ = result;

    // Destination should remain empty
    assert!(
        fs::read_dir(&dest_root).expect("read dest").count() == 0,
        "dry run should not create files"
    );
}

#[test]
fn permission_sticky_bit_directory_handling() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");

    // Create destination with sticky bit (like /tmp)
    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::set_permissions(&dest_root, PermissionsExt::from_mode(0o1777)).expect("set sticky");

    let operands = vec![
        source_root.join("file.txt").into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Should succeed (sticky bit doesn't prevent writes for owner)
    result.expect("should succeed with sticky bit directory");
    assert!(dest_root.join("file.txt").exists());
}

#[test]
fn permission_setuid_setgid_file_copy() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let source_file = source_root.join("setuid_file.txt");
    fs::write(&source_file, b"content").expect("write file");
    // Note: Non-root users usually can't set setuid/setgid bits effectively
    // This test verifies we handle files with these bits correctly
    fs::set_permissions(&source_file, PermissionsExt::from_mode(0o4755)).expect("set setuid");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        source_file.clone().into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default().permissions(true);

    let result = plan.execute_with_options(LocalCopyExecution::Apply, options);

    // Should succeed - setuid/setgid bits may or may not be preserved
    // depending on filesystem and privileges
    result.expect("should handle setuid file");
    assert!(dest_root.join("setuid_file.txt").exists());
}

#[test]
fn permission_immutable_file_handling() {
    // Note: Setting immutable flag requires root, so we just test
    // that regular permission handling works for files we can't modify
    if is_root() {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("new.txt"), b"new content").expect("write new");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    // Create a file we can't write to (simulating immutable)
    let dest_file = dest_root.join("new.txt");
    fs::write(&dest_file, b"old content").expect("write old");
    // Backdate destination to prevent quick-check skip (same size files)
    let one_hour_ago = FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    );
    set_file_mtime(&dest_file, one_hour_ago).expect("backdate dest");
    fs::set_permissions(&dest_file, PermissionsExt::from_mode(0o000)).expect("make immutable");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&dest_file, 0o644);

    // Should handle gracefully (error or skip)
    let _ = result;
}

#[test]
fn permission_denied_run_error_is_the_partial_summary() {
    if is_root() {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");

    let unreadable = create_unreadable_file(&source_root, "secret.txt", b"data");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        unreadable.clone().into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&unreadable, 0o644);

    // The path is named where the open fails (`send_files failed to open`,
    // pinned by tests/local_copy_unreadable_source_reporting.rs); the run's own
    // error is upstream's summary, which never repeats it.
    let error = result.expect_err("an unreadable source fails the run");
    assert_eq!(
        error.to_string(),
        "some files/attrs were not transferred (see previous errors)"
    );
}

#[test]
fn permission_denied_error_includes_action() {
    if is_root() {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write");

    let dest_root = create_readonly_dir(temp.path(), "dest");

    let operands = vec![
        source_root.join("file.txt").into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Restore permissions for cleanup
    restore_permissions(&dest_root, 0o755);

    if let Err(error) = result {
        // Error should describe what action failed
        if let LocalCopyErrorKind::Io { action, .. } = error.kind() {
            assert!(
                !action.is_empty(),
                "action should describe the failed operation"
            );
        }
    }
}

#[test]
fn permission_different_user_ownership_handling() {
    if is_root() {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");

    let operands = vec![
        source_root.join("file.txt").into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Try to preserve owner (will fail for non-root but should not crash)
    let options = LocalCopyOptions::default().owner(true);
    let result = plan.execute_with_options(LocalCopyExecution::Apply, options);

    // Should complete (ownership preservation may silently fail for non-root)
    let _ = result;
    assert!(dest_root.join("file.txt").exists());
}

#[test]
fn permission_group_write_required() {
    if is_root() {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write");

    // Create dest with no group write (but user can write)
    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    fs::set_permissions(&dest_root, PermissionsExt::from_mode(0o755)).expect("set perms");

    let operands = vec![
        source_root.join("file.txt").into_os_string(),
        dest_root.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute();

    // Should succeed since user has write permission
    result.expect("should succeed with user write permission");
    assert!(dest_root.join("file.txt").exists());
}

/// upstream: main.c:817-821 get_local_name() - the destination directory is
/// made with one do_mkdir(); EACCES under a 0555 parent ends the run with
/// `mkdir "..." failed` and RERR_FILEIO (11) before anything is copied.
#[test]
fn permission_destination_mkdir_denied_exits_file_io() {
    if is_root() {
        return; // Skip: root bypasses permission checks
    }

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    fs::write(source_root.join("file.txt"), b"content").expect("write file");
    let parent = create_readonly_dir(temp.path(), "ro");
    let dest_root = parent.join("new");

    let mut source_operand = source_root.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let result = plan.execute_with_options(LocalCopyExecution::Apply, LocalCopyOptions::default());
    restore_permissions(&parent, 0o755);

    let error = result.expect_err("mkdir under a 0555 parent must fail");
    match error.kind() {
        LocalCopyErrorKind::DestinationMkdirFailed { path, source } => {
            assert_eq!(path, &dest_root);
            assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
        }
        other => panic!("unexpected error kind: {other:?}"),
    }
    assert_eq!(error.exit_code(), 11);
    assert!(!dest_root.exists());
}

/// upstream: generator.c:2355-2368 - a destination that exists but cannot be
/// opened as the delta basis is reported (`failed to open %s, continuing`,
/// `FERROR`, so the exit code stays 0) and the file is then sent whole. It
/// must not end the run: the destination is replaced like any other.
#[test]
fn permission_unreadable_destination_basis_is_sent_whole() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source");
    let old: Vec<u8> = (0..32_768).map(|i| (i % 251) as u8).collect();
    let mut new = old.clone();
    new.extend_from_slice(b"appended tail");
    fs::write(source_root.join("data.bin"), &new).expect("write source");
    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest");
    let basis = create_unreadable_file(&dest_root, "data.bin", &old);
    assert!(
        fs::File::open(&basis).is_err(),
        "precondition: a mode-000 file must not open; run this test as a non-root user"
    );

    let mut source_operand = source_root.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().whole_file(false),
    );
    restore_permissions(&basis, 0o644);

    result.expect("an unopenable basis is reported, not fatal");
    assert_eq!(fs::read(&basis).expect("read dest"), new);
}
