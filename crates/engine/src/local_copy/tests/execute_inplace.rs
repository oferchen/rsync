// Comprehensive tests for --inplace flag behavior
//
// The --inplace flag tells rsync to update destination files directly without
// using temporary files. This is useful when:
// - The destination is on a filesystem that doesn't support temp files
// - Space is limited and you can't afford to have two copies of a file
// - You need to preserve hard links to the destination file
//
// Key behaviors tested:
// 1. File is updated in place (no temp file created)
// 2. Partial updates work correctly
// 3. Works with delta transfer
// 4. Works with whole-file transfer
// 5. File permissions preserved during update
// 6. Inode preservation (unlike temp file replacement)

#[test]
fn execute_inplace_updates_file_directly() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"new content here").expect("write source");
    fs::write(&destination, b"old content").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"new content here"
    );
}

#[test]
fn execute_inplace_creates_new_file_when_destination_missing() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("new_dest.txt");

    fs::write(&source, b"brand new file").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert!(destination.exists());
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"brand new file"
    );
}

#[cfg(unix)]
#[test]
fn execute_inplace_preserves_inode() {
    use std::os::unix::fs::MetadataExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"replacement content").expect("write source");
    fs::write(&destination, b"original").expect("write destination");

    let original_inode = fs::metadata(&destination)
        .expect("destination metadata")
        .ino();

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let updated_inode = fs::metadata(&destination)
        .expect("destination metadata")
        .ino();

    assert_eq!(
        updated_inode, original_inode,
        "inplace update should preserve inode"
    );
    assert_eq!(
        fs::read(&destination).expect("read destination"),
        b"replacement content"
    );
}

#[cfg(unix)]
#[test]
fn execute_without_inplace_changes_inode() {
    use std::os::unix::fs::MetadataExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    let destination = dest_dir.join("file.txt");

    fs::write(&source, b"new content").expect("write source");
    fs::write(&destination, b"original").expect("write destination");

    let original_inode = fs::metadata(&destination)
        .expect("destination metadata")
        .ino();

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, LocalCopyOptions::default())
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let new_inode = fs::metadata(&destination)
        .expect("destination metadata")
        .ino();

    assert_ne!(
        new_inode, original_inode,
        "non-inplace update should change inode (uses temp file)"
    );
}

#[test]
fn execute_inplace_does_not_leave_temp_files() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    let destination = dest_dir.join("target.txt");

    fs::write(&source, b"data").expect("write source");
    fs::write(&destination, b"old").expect("write destination");

    let operands = vec![source.into_os_string(), destination.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().inplace(true),
    )
    .expect("copy succeeds");

    // Verify no temp files (patterns: .rsync-tmp-*, .~tmp~, .*.XXXXXX)
    let entries: Vec<_> = fs::read_dir(&dest_dir)
        .expect("list dest dir")
        .filter_map(std::result::Result::ok)
        .collect();

    assert_eq!(entries.len(), 1, "only destination file should exist");
    assert_eq!(entries[0].file_name().to_string_lossy(), "target.txt");
}

#[test]
fn execute_inplace_partial_update_small_to_large() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Source is larger than destination
    let large_content = vec![b'X'; 10000];
    fs::write(&source, &large_content).expect("write large source");
    fs::write(&destination, b"small").expect("write small destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), large_content);
    assert_eq!(fs::metadata(&destination).expect("metadata").len(), 10000);
}

#[test]
fn execute_inplace_partial_update_large_to_small() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Source is smaller than destination
    fs::write(&source, b"tiny").expect("write small source");
    let large_content = vec![b'Y'; 10000];
    fs::write(&destination, &large_content).expect("write large destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), b"tiny");
    // File should be truncated to new size
    assert_eq!(fs::metadata(&destination).expect("metadata").len(), 4);
}

#[test]
fn execute_inplace_with_whole_file_transfer() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let content = b"whole file transfer content";
    fs::write(&source, content).expect("write source");
    fs::write(&destination, b"existing").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).whole_file(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), content);
}

#[test]
fn execute_inplace_with_whole_file_large_file() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("large.bin");
    let destination = temp.path().join("dest.bin");

    // Create a file larger than typical copy buffer (256KB)
    let large_content: Vec<u8> = (0..=255).cycle().take(300 * 1024).collect();
    fs::write(&source, &large_content).expect("write large source");
    fs::write(&destination, b"placeholder").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).whole_file(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.bytes_copied(), 300 * 1024);
    assert_eq!(fs::read(&destination).expect("read dest"), large_content);
}

#[cfg(unix)]
#[test]
fn execute_inplace_preserves_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"new content").expect("write source");
    let mut perms = fs::metadata(&source).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&source, perms).expect("set source perms");

    fs::write(&destination, b"original").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).permissions(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let dest_perms = fs::metadata(&destination)
        .expect("dest metadata")
        .permissions();
    assert_eq!(dest_perms.mode() & 0o777, 0o755);
}

#[cfg(unix)]
#[test]
fn execute_inplace_preserves_restricted_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"secret data").expect("write source");
    let mut perms = fs::metadata(&source).expect("metadata").permissions();
    perms.set_mode(0o600); // rw-------
    fs::set_permissions(&source, perms).expect("set source perms");

    fs::write(&destination, b"old secret").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).permissions(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let dest_perms = fs::metadata(&destination)
        .expect("dest metadata")
        .permissions();
    assert_eq!(dest_perms.mode() & 0o777, 0o600);
}

#[test]
fn execute_inplace_preserves_timestamps() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"timestamped content").expect("write source");
    let past_time = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&source, past_time).expect("set source mtime");

    fs::write(&destination, b"old").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).times(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);

    let dest_mtime =
        ::test_support::file_times::mtime_of(&fs::metadata(&destination).expect("dest metadata"));
    assert_eq!(dest_mtime, past_time);
}

#[test]
fn execute_inplace_with_empty_source() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("empty.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"").expect("write empty source");
    fs::write(&destination, b"has content").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), b"");
    assert_eq!(fs::metadata(&destination).expect("metadata").len(), 0);
}

#[test]
fn execute_inplace_with_empty_destination() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("empty.txt");

    fs::write(&source, b"content to write").expect("write source");
    fs::write(&destination, b"").expect("write empty destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        fs::read(&destination).expect("read dest"),
        b"content to write"
    );
}

#[test]
fn execute_inplace_identical_files_skips_copy() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let content = b"identical content";
    fs::write(&source, content).expect("write source");
    fs::write(&destination, content).expect("write destination");

    // Set identical timestamps
    let timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source, timestamp).expect("set source mtime");
    set_file_mtime(&destination, timestamp).expect("set dest mtime");

    let operands = vec![source.into_os_string(), destination.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).times(true),
        )
        .expect("copy succeeds");

    // File should be skipped (size and mtime match)
    assert_eq!(summary.files_copied(), 0);
}

#[test]
fn execute_inplace_recursive_directory() {
    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    let dest_root = temp.path().join("dest");

    fs::create_dir_all(source_root.join("subdir")).expect("create subdir");
    fs::write(source_root.join("file1.txt"), b"content1").expect("write file1");
    fs::write(source_root.join("subdir/file2.txt"), b"content2").expect("write file2");

    fs::create_dir_all(dest_root.join("subdir")).expect("create dest subdir");
    fs::write(dest_root.join("file1.txt"), b"old1").expect("write dest file1");
    fs::write(dest_root.join("subdir/file2.txt"), b"old2").expect("write dest file2");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());

    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 2);
    assert_eq!(
        fs::read(dest_root.join("file1.txt")).expect("read"),
        b"content1"
    );
    assert_eq!(
        fs::read(dest_root.join("subdir/file2.txt")).expect("read"),
        b"content2"
    );
}

#[cfg(unix)]
#[test]
fn execute_inplace_in_read_only_directory() {
    use rustix::fs::{Mode, chmod};
    use std::os::unix::fs::MetadataExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let dest_dir = temp.path().join("readonly");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    let destination = dest_dir.join("file.txt");

    fs::write(&source, b"update").expect("write source");
    fs::write(&destination, b"original").expect("write destination");

    let original_inode = fs::metadata(&destination)
        .expect("destination metadata")
        .ino();

    // Make directory read-only (blocks creating temp files)
    let readonly = Mode::from_bits_truncate(0o555);
    chmod(&dest_dir, readonly).expect("restrict directory");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // With --inplace, this should succeed because we update in place
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("inplace copy succeeds in read-only dir");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read"), b"update");

    let updated_inode = fs::metadata(&destination)
        .expect("destination metadata")
        .ino();
    assert_eq!(updated_inode, original_inode);

    // Restore permissions for cleanup
    let restore = Mode::from_bits_truncate(0o755);
    chmod(&dest_dir, restore).expect("restore directory");
}

#[cfg(unix)]
#[test]
fn execute_without_inplace_fails_in_read_only_directory() {
    use rustix::fs::{Mode, chmod};

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let dest_dir = temp.path().join("readonly");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    let destination = dest_dir.join("file.txt");

    fs::write(&source, b"update").expect("write source");
    fs::write(&destination, b"original").expect("write destination");

    // Make directory read-only (blocks creating temp files)
    let readonly = Mode::from_bits_truncate(0o555);
    chmod(&dest_dir, readonly).expect("restrict directory");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Without --inplace, this should fail because we can't create temp file
    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().inplace(false),
    );

    // Expect failure due to permission denied creating temp file
    assert!(
        result.is_err(),
        "should fail without inplace in read-only dir"
    );

    assert_eq!(fs::read(&destination).expect("read"), b"original");

    // Restore permissions for cleanup
    let restore = Mode::from_bits_truncate(0o755);
    chmod(&dest_dir, restore).expect("restore directory");
}

#[test]
fn execute_inplace_combined_with_checksum() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let content = b"checksum verified content";
    fs::write(&source, content).expect("write source");
    fs::write(&destination, b"different content").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).checksum(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), content);
}

#[test]
fn execute_inplace_combined_with_size_only() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Same size, different content
    fs::write(&source, b"AAAA").expect("write source");
    fs::write(&destination, b"BBBB").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).size_only(true),
        )
        .expect("copy succeeds");

    // Should skip because sizes are identical
    assert_eq!(summary.files_copied(), 0);
    assert_eq!(fs::read(&destination).expect("read dest"), b"BBBB");
}

#[test]
fn execute_inplace_combined_with_ignore_times() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let content = b"content";
    fs::write(&source, content).expect("write source");
    fs::write(&destination, content).expect("write destination");

    // Set identical timestamps
    let timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source, timestamp).expect("set source mtime");
    set_file_mtime(&destination, timestamp).expect("set dest mtime");

    let operands = vec![source.into_os_string(), destination.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).ignore_times(true),
        )
        .expect("copy succeeds");

    // With ignore_times, should copy even though size/mtime match
    assert_eq!(summary.files_copied(), 1);
}

#[test]
fn execute_inplace_with_binary_content() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("binary.bin");
    let destination = temp.path().join("dest.bin");

    // Binary content with null bytes and all byte values
    let binary_content: Vec<u8> = (0..=255).collect();
    fs::write(&source, &binary_content).expect("write binary source");
    fs::write(&destination, b"text placeholder").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), binary_content);
}

#[test]
fn execute_inplace_records_copy_event() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"event data").expect("write source");
    fs::write(&destination, b"old").expect("write destination");

    let operands = vec![source.into_os_string(), destination.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .inplace(true)
        .collect_events(true);

    let report = plan
        .execute_with_report(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let records = report.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].action(), &LocalCopyAction::DataCopied);
    assert_eq!(records[0].bytes_transferred(), 10);
}

#[test]
fn execute_inplace_with_delta_transfer_skips_matched_blocks() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    let dest_content =
        b"Hello world! This is a test file with some content that will be partially reused.";
    fs::write(&destination, dest_content).expect("write destination");

    // Create a source file that reuses some blocks from destination
    let source_content = b"Hello world! This is a NEW test file with DIFFERENT content that will be partially reused.";
    fs::write(&source, source_content).expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).whole_file(false), // Enable delta transfer
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), source_content);
}

#[test]
fn execute_inplace_with_delta_transfer_updates_existing_file() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Create a simpler test case - just modify the middle of a file
    let dest_content = b"AAAAAAAAAA BBBBBBBBBB CCCCCCCCCC DDDDDDDDDD";
    fs::write(&destination, dest_content).expect("write destination");

    // Set destination to an older time to ensure copy happens
    let old_time = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&destination, old_time).expect("set dest mtime");

    // Source keeps the A's and D's but changes B's and C's
    let source_content = b"AAAAAAAAAA XXXXXXXXXX YYYYYYYYYY DDDDDDDDDD";
    fs::write(&source, source_content).expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).whole_file(false), // Enable delta transfer
        )
        .expect("copy succeeds");

    assert_eq!(summary.files_copied(), 1, "File should be copied");

    let final_content = fs::read(&destination).expect("read dest");
    assert_eq!(
        final_content, source_content,
        "Content should match after inplace delta transfer"
    );
}

#[test]
fn execute_inplace_with_delta_preserves_inode() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let temp = tempdir().expect("tempdir");
        let source = temp.path().join("source.txt");
        let destination = temp.path().join("dest.txt");

        let dest_content = b"Original file content with some data";
        fs::write(&destination, dest_content).expect("write destination");

        let original_inode = fs::metadata(&destination)
            .expect("destination metadata")
            .ino();

        let source_content = b"Modified file content with different data";
        fs::write(&source, source_content).expect("write source");

        let operands = vec![
            source.into_os_string(),
            destination.clone().into_os_string(),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

        plan.execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true).whole_file(false), // Enable delta transfer
        )
        .expect("copy succeeds");

        let updated_inode = fs::metadata(&destination)
            .expect("destination metadata")
            .ino();

        assert_eq!(
            updated_inode, original_inode,
            "inplace with delta should preserve inode"
        );
        assert_eq!(fs::read(&destination).expect("read dest"), source_content);
    }
}

#[test]
fn execute_inplace_with_delta_truncates_when_smaller() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    // Large destination
    let dest_content = b"This is a very long destination file with lots of content that will be replaced by a much smaller file.";
    fs::write(&destination, dest_content).expect("write destination");

    // Small source
    let source_content = b"Small file";
    fs::write(&source, source_content).expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().inplace(true).whole_file(false), // Enable delta transfer
    )
    .expect("copy succeeds");

    let final_content = fs::read(&destination).expect("read dest");
    assert_eq!(final_content, source_content);
    assert_eq!(
        fs::metadata(&destination).expect("metadata").len(),
        source_content.len() as u64,
        "file should be truncated to new size"
    );
}

// Regression test for read-after-write basis corruption in `--inplace
// --no-whole-file` when the source is shorter than the destination basis.
//
// Repro from `testsuite/backup.test` (upstream) line 60:
//   oc-rsync -ai --inplace --no-whole-file "$fromdir/" "$bakdir/"
// where `$bakdir/deep/name1` was longer than `$fromdir/deep/name1`.
//
// Failure mode (pre-fix): the matched block copy seeked the writer to the
// current output position then read the basis bytes back through a separate
// file handle. In inplace mode the basis IS the destination, so an earlier
// literal flush at offset 0 had already overwritten the basis region the
// matched block needed. The matched block copy therefore wrote the
// just-written literal bytes again, scrambling the file from the first match
// onward.
#[test]
fn execute_inplace_no_whole_file_shorter_source_matches_content() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    // Block sizing: rsync's `derive_block_length` picks 700 bytes for files up
    // to ~490 KB. Choose distinct full blocks so each one signature-matches
    // exactly one basis block.
    const BLOCK: usize = 700;
    let mut dest_content = Vec::with_capacity(BLOCK * 2);
    dest_content.extend(std::iter::repeat_n(b'B', BLOCK));
    dest_content.extend(std::iter::repeat_n(b'D', BLOCK));
    fs::write(&destination, &dest_content).expect("write destination");

    // Source carries new blocks (A, C) interleaved with blocks that recur in
    // the basis (B, D). The source is *longer* than the basis and shares the
    // matched blocks at strictly larger output offsets - the precise shape
    // that drives read-after-write into the overwritten basis region.
    let mut source_content = Vec::with_capacity(BLOCK * 4);
    source_content.extend(std::iter::repeat_n(b'A', BLOCK));
    source_content.extend(std::iter::repeat_n(b'B', BLOCK));
    source_content.extend(std::iter::repeat_n(b'C', BLOCK));
    source_content.extend(std::iter::repeat_n(b'D', BLOCK));
    fs::write(&source, &source_content).expect("write source");

    // Backdate destination so quick-check forces a transfer.
    let old_time = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&destination, old_time).expect("set dest mtime");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().inplace(true).whole_file(false),
    )
    .expect("copy succeeds");

    let final_content = fs::read(&destination).expect("read dest");
    assert_eq!(
        final_content.len(),
        source_content.len(),
        "destination size must match source after --inplace --no-whole-file",
    );
    assert_eq!(
        final_content, source_content,
        "destination content must equal source after --inplace --no-whole-file",
    );
}

// Regression test: source is *shorter* than the basis, so the final
// ftruncate must clip the tail. Also exercises the matched-block path with
// basis_offset != output_position so the read-after-write hazard is covered
// in the size-shrinking direction too.
#[test]
fn execute_inplace_no_whole_file_truncates_tail() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.bin");
    let destination = temp.path().join("dest.bin");

    const BLOCK: usize = 700;
    // Basis has extra leading content + a shared trailing block.
    let mut dest_content = Vec::with_capacity(BLOCK * 3);
    dest_content.extend(std::iter::repeat_n(b'X', BLOCK));
    dest_content.extend(std::iter::repeat_n(b'Y', BLOCK));
    dest_content.extend(std::iter::repeat_n(b'Z', BLOCK));
    fs::write(&destination, &dest_content).expect("write destination");

    // Source is shorter: a fresh leading block plus the basis trailing block.
    let mut source_content = Vec::with_capacity(BLOCK * 2);
    source_content.extend(std::iter::repeat_n(b'N', BLOCK));
    source_content.extend(std::iter::repeat_n(b'Z', BLOCK));
    fs::write(&source, &source_content).expect("write source");

    let old_time = FileTime::from_unix_time(1_600_000_000, 0);
    set_file_mtime(&destination, old_time).expect("set dest mtime");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().inplace(true).whole_file(false),
    )
    .expect("copy succeeds");

    let final_content = fs::read(&destination).expect("read dest");
    assert_eq!(
        final_content.len(),
        source_content.len(),
        "destination size must shrink to source size",
    );
    assert_eq!(final_content, source_content);
}

#[test]
fn execute_inplace_dry_run_does_not_modify() {
    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");

    fs::write(&source, b"new content").expect("write source");
    fs::write(&destination, b"original").expect("write destination");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::DryRun,
            LocalCopyOptions::default().inplace(true),
        )
        .expect("dry run succeeds");

    assert_eq!(summary.files_copied(), 1);
    assert_eq!(fs::read(&destination).expect("read dest"), b"original");
}

/// Bytes with no zero, except a 1 MiB zero run in the middle: a sparse copy has
/// a hole to make, and a lost byte cannot read as a kept one. Larger than any
/// copy buffer, so a cut at open cannot hide behind the first read.
fn dense_with_a_zero_run(tag: u8) -> Vec<u8> {
    const MIB: usize = 1024 * 1024;
    let mut data: Vec<u8> = (0..3 * MIB)
        .map(|i| ((i.wrapping_mul(31) % 127) as u8 + 1) | tag)
        .collect();
    data[MIB..2 * MIB].fill(0);
    data
}

/// Runs `operands` with `--ignore-times --inplace` plus `options`.
fn rewrite_in_place(
    operands: [&Path; 2],
    options: LocalCopyOptions,
) -> Result<LocalCopySummary, LocalCopyError> {
    let operands = operands.map(|operand| operand.as_os_str().to_os_string());
    LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options(
            LocalCopyExecution::Apply,
            options.inplace(true).ignore_times(true),
        )
}

/// A file that is source and destination at once keeps its contents: the
/// in-place output is opened without `O_TRUNC` and cut only after the data has
/// been written. With `--sparse` rsync 3.5.2 cuts first and loses all it has not
/// read yet; that loss is not copied.
// upstream: receiver.c:1221-1225 (open), :664-671 (final length), :501-503
// (sparse).
#[test]
fn inplace_keeps_a_file_that_is_its_own_source() {
    let data = dense_with_a_zero_run(0);
    let variants = [
        ("plain", LocalCopyOptions::default()),
        ("sparse", LocalCopyOptions::default().sparse(true)),
        ("preallocate", LocalCopyOptions::default().preallocate(true)),
        (
            "sparse and preallocate",
            LocalCopyOptions::default().sparse(true).preallocate(true),
        ),
    ];
    let mut failures = Vec::new();
    for (name, options) in variants {
        for layout in ["hard link", "linked dest", "same dir", "same file"] {
            let temp = tempdir().expect("tempdir");
            let source_dir = temp.path().join("src");
            let dest_dir = temp.path().join("dest");
            let file = source_dir.join("f");
            fs::create_dir(&source_dir).expect("create source");
            fs::write(&file, &data).expect("write source");
            // The trailing separator copies the contents of the directory.
            let contents = source_dir.join("");
            let result = match layout {
                "hard link" => {
                    fs::create_dir(&dest_dir).expect("create dest");
                    fs::hard_link(&file, dest_dir.join("f")).expect("link");
                    rewrite_in_place([&contents, &dest_dir], options.clone())
                }
                "linked dest" => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink("src", &dest_dir).expect("symlink");
                    #[cfg(windows)]
                    std::os::windows::fs::symlink_dir("src", &dest_dir).expect("symlink");
                    rewrite_in_place([&contents, &dest_dir], options.clone())
                }
                "same dir" => rewrite_in_place([&contents, &source_dir], options.clone()),
                _ => rewrite_in_place([&file, &file], options.clone()),
            };
            if let Err(error) = result {
                failures.push(format!("{name}, {layout}: {error}"));
            }
            if fs::read(&file).expect("read") != data {
                failures.push(format!("{name}, {layout}: the file lost data"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The final length is the new file's, whichever way the size changes and
/// whatever a reservation did to it.
// upstream: receiver.c:492 (reservation), :664-671 (final length).
#[test]
fn inplace_sets_the_length_of_the_new_file() {
    let new = dense_with_a_zero_run(0);
    for old_len in [0, 1, new.len() - 1, new.len(), new.len() + 1, 2 * new.len()] {
        for (sparse, preallocate) in [(false, false), (false, true), (true, false), (true, true)] {
            let temp = tempdir().expect("tempdir");
            let source = temp.path().join("source");
            let destination = temp.path().join("dest");
            fs::write(&source, &new).expect("write source");
            fs::write(&destination, vec![0xCC; old_len]).expect("write destination");
            rewrite_in_place(
                [&source, &destination],
                LocalCopyOptions::default()
                    .sparse(sparse)
                    .preallocate(preallocate),
            )
            .expect("copy succeeds");
            assert!(
                fs::read(&destination).expect("read") == new,
                "old length {old_len}, sparse {sparse}, preallocate {preallocate}"
            );
        }
    }
}

/// Asks for a stop once the first chunk has been written.
struct StopAfterFirstChunk(Option<u64>);

impl LocalCopyRecordHandler for StopAfterFirstChunk {
    fn handle(&mut self, _record: LocalCopyRecord) {}

    fn handle_progress(&mut self, progress: LocalCopyProgress<'_>) {
        if self.0.is_none() && progress.bytes_transferred() > 0 {
            self.0 = Some(progress.bytes_transferred());
            fast_io::signal::mark_shutdown();
        }
    }
}

/// An interrupted `--inplace` copy keeps the part of the old file it has not
/// overwritten yet: the length changes only after the last byte.
// upstream: receiver.c:664-671 is reached after the token loop only.
#[test]
fn an_interrupted_inplace_copy_keeps_the_rest_of_the_old_file() {
    struct ClearStop;
    impl Drop for ClearStop {
        fn drop(&mut self) {
            fast_io::signal::reset_shutdown_for_testing();
        }
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let destination = temp.path().join("dest");
    let new = dense_with_a_zero_run(0);
    let old = vec![0xCC_u8; new.len() + 4096];
    fs::write(&source, &new).expect("write source");
    fs::write(&destination, &old).expect("write destination");

    let operands = [source, destination.clone()].map(PathBuf::into_os_string);
    let mut stop = StopAfterFirstChunk(None);
    let _clear = ClearStop;
    let error = LocalCopyPlan::from_operands(&operands)
        .expect("plan")
        .execute_with_options_and_handler(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().inplace(true),
            Some(&mut stop),
        )
        .expect_err("the copy was asked to stop");
    assert!(
        matches!(error.kind(), LocalCopyErrorKind::Interrupted),
        "{error:?}"
    );

    let written = usize::try_from(stop.0.expect("a chunk was written")).expect("fits");
    assert!(written < new.len(), "the stop came before the end");
    let left = fs::read(&destination).expect("read");
    assert_eq!(left.len(), old.len(), "the old length stays");
    assert!(left[..written] == new[..written], "the new data so far");
    assert!(
        left[written..] == old[written..],
        "the rest of the old file"
    );
}

/// A `--partial-dir` entry is rewritten in place too. An entry that is a hard
/// link of the source must not cut the source, and `--sparse` must not leave the
/// entry's old bytes where the new file has zeros.
// upstream: receiver.c:1283 passes `inplace || one_inplace` as inplace_sizing.
#[test]
fn a_partial_dir_entry_is_rewritten_like_an_inplace_file() {
    let new = dense_with_a_zero_run(0);
    for sparse in [false, true] {
        for whole_file in [false, true] {
            for linked in [false, true] {
                let case = format!("sparse {sparse}, whole file {whole_file}, linked {linked}");
                let temp = tempdir().expect("tempdir");
                let source = temp.path().join("source");
                let destination = temp.path().join("dest");
                let partial = temp.path().join(".partial");
                let entry = partial.join("dest");
                fs::write(&source, &new).expect("write source");
                fs::create_dir(&partial).expect("create partial dir");
                if linked {
                    fs::hard_link(&source, &entry).expect("link");
                } else {
                    fs::write(&entry, vec![0xCC; new.len() + 4096]).expect("write entry");
                }

                let operands = [source.clone(), destination.clone()].map(PathBuf::into_os_string);
                LocalCopyPlan::from_operands(&operands)
                    .expect("plan")
                    .execute_with_options(
                        LocalCopyExecution::Apply,
                        LocalCopyOptions::default()
                            .sparse(sparse)
                            .whole_file(whole_file)
                            .partial(true)
                            .with_partial_directory(Some(".partial")),
                    )
                    .expect("copy succeeds");
                assert!(!entry.exists(), "{case}: the entry was not used");
                assert!(fs::read(&source).expect("read") == new, "{case}: source");
                assert!(
                    fs::read(&destination).expect("read") == new,
                    "{case}: destination"
                );
            }
        }
    }
}

/// Whether `--hard-links` links the second name of a file that was written in
/// place. Off Unix the first name is not recorded there, because
/// `fs::Metadata` holds no file identity to record it under, so the second
/// name gets a full copy of its own.
const INPLACE_COPY_IS_LINKED: bool = cfg!(unix);

/// A destination whose length could not be set is not a copy of its source, so
/// `--remove-source-files` keeps the source and every name linked to that
/// destination. A name that got a full copy of its own may go.
/// rsync 3.5.2 removes them after a refused final cut; that loss is not copied.
// upstream: receiver.c:664-671 (the refusal is only reported), :1344-1347
// (MSG_SUCCESS); sender.c successful_send() removes the source.
#[test]
fn a_refused_length_keeps_the_source_of_remove_source_files() {
    let new = dense_with_a_zero_run(0);
    let old = vec![0xCC_u8; new.len() + 4096];
    let variants = [
        ("plain", LocalCopyOptions::default(), true),
        (
            "delta",
            LocalCopyOptions::default().whole_file(false),
            false,
        ),
        ("sparse", LocalCopyOptions::default().sparse(true), false),
    ];
    for (name, options, goes_on) in variants {
        for names in ["one name", "two names", "two names, linked before"] {
            let case = format!("{name}, {names}");
            let one_file = match names {
                "one name" => false,
                "two names" => INPLACE_COPY_IS_LINKED,
                _ => true,
            };
            let temp = tempdir().expect("tempdir");
            let source = temp.path().join("src");
            let dest = temp.path().join("dest");
            fs::create_dir(&source).expect("create source");
            fs::create_dir(&dest).expect("create dest");
            fs::write(source.join("a"), &new).expect("write source");
            fs::write(dest.join("a"), &old).expect("write destination");
            if names != "one name" {
                fs::hard_link(source.join("a"), source.join("b")).expect("link source");
            }
            if names == "two names, linked before" {
                fs::hard_link(dest.join("a"), dest.join("b")).expect("link destination");
            }

            let mut operand = source.clone().into_os_string();
            operand.push(std::path::MAIN_SEPARATOR_STR);
            let operands = [operand, dest.clone().into_os_string()];
            let run = |options: LocalCopyOptions| {
                LocalCopyPlan::from_operands(&operands)
                    .expect("plan")
                    .execute_with_options(
                        LocalCopyExecution::Apply,
                        options
                            .inplace(true)
                            .ignore_times(true)
                            .hard_links(true)
                            .remove_source_files(true),
                    )
            };

            let error = with_refused_output_length(|| run(options.clone()))
                .expect_err("the refusal must be reported");
            assert_eq!(error.exit_code(), 23, "{case}: {error:?}");
            assert!(
                fs::read(source.join("a")).expect("source kept") == new,
                "{case}: a"
            );
            if names != "one name" {
                let kept = source.join("b").exists();
                let delivered = fs::read(dest.join("b")).is_ok_and(|data| data == new);
                assert!(kept || delivered, "{case}: b is lost");
                assert!(kept || !(goes_on && one_file), "{case}: b is a link of a");
            }
            if goes_on {
                let left = fs::read(dest.join("a")).expect("read");
                assert!(left[..new.len()] == new[..], "{case}: the new data");
                assert!(
                    left[new.len()..] == old[new.len()..],
                    "{case}: the old tail"
                );
                if one_file {
                    assert!(
                        fs::read(dest.join("b")).expect("the run went on") == left,
                        "{case}: b has the data of a"
                    );
                }
            }

            run(options.clone()).expect("the next run succeeds");
            assert!(
                fs::read(dest.join("a")).expect("read") == new,
                "{case}: next run"
            );
            assert!(!source.join("a").exists(), "{case}: a is moved");
            assert!(!source.join("b").exists(), "{case}: b is moved");
        }
    }
}
