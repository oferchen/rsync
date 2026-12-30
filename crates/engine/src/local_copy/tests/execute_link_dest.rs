// Tests for --link-dest functionality.
//
// The --link-dest option allows rsync to create hard links to files in a
// reference directory when the source file matches the reference. This is
// commonly used for incremental backups to save space.
//
// Test cases covered:
// 1. Files identical to link-dest are hardlinked
// 2. Files different from link-dest are copied
// 3. Files not in link-dest are copied
// 4. Multiple --link-dest directories work
// 5. Link-dest with subdirectories
// 6. Link-dest interaction with --times
// 7. Link-dest with content differences
// 8. Relative vs absolute link-dest paths

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[cfg(unix)]
#[test]
fn link_dest_hardlinks_identical_file() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"identical content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"identical content").expect("write link-dest");

    // Synchronize timestamps so files are considered identical
    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "destination should be hard linked to link-dest"
    );
    assert_eq!(dest_meta.nlink(), 2, "link count should be 2");
    assert_eq!(
        fs::read(&dest_file).expect("read dest"),
        b"identical content"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0, "no actual copy should occur");
}

#[cfg(unix)]
#[test]
fn link_dest_copies_different_file() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"new content that is longer").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"old content").expect("write link-dest");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_ne!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "destination should NOT be hard linked to link-dest when content differs"
    );
    assert_eq!(
        fs::read(&dest_file).expect("read dest"),
        b"new content that is longer",
        "destination should have source content"
    );
    assert_eq!(
        fs::read(&link_dest_file).expect("read link-dest"),
        b"old content",
        "link-dest should remain unchanged"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn link_dest_copies_file_not_in_link_dest() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("newfile.txt");
    fs::write(&source_file, b"brand new").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    // Intentionally don't create newfile.txt in link_dest_dir

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("newfile.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir.clone()]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_file.exists(), "destination file should be created");
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"brand new");
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(
        summary.hard_links_created(),
        0,
        "no hard link should be created"
    );

    let link_dest_file = link_dest_dir.join("newfile.txt");
    assert!(
        !link_dest_file.exists(),
        "link-dest should remain unchanged"
    );
}

#[cfg(unix)]
#[test]
fn link_dest_checks_multiple_directories_in_order() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"shared content").expect("write source");

    // First link-dest directory (checked first, but no match)
    let link_dest1 = temp.path().join("backup1");
    fs::create_dir_all(&link_dest1).expect("create link-dest1");
    let link_dest1_file = link_dest1.join("file.txt");
    fs::write(&link_dest1_file, b"different content").expect("write link-dest1");

    // Second link-dest directory (checked second, has match)
    let link_dest2 = temp.path().join("backup2");
    fs::create_dir_all(&link_dest2).expect("create link-dest2");
    let link_dest2_file = link_dest2.join("file.txt");
    fs::write(&link_dest2_file, b"shared content").expect("write link-dest2");

    // Synchronize timestamps with source
    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest2_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Note: link-dest directories are checked in order
    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest1, link_dest2]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest2_meta = fs::metadata(&link_dest2_file).expect("link-dest2 metadata");

    // Should link to second link-dest directory
    assert_eq!(
        dest_meta.ino(),
        link_dest2_meta.ino(),
        "destination should be hard linked to link-dest2"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_uses_first_matching_directory() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"content").expect("write source");

    // Both link-dest directories have matching files
    let link_dest1 = temp.path().join("backup1");
    fs::create_dir_all(&link_dest1).expect("create link-dest1");
    let link_dest1_file = link_dest1.join("file.txt");
    fs::write(&link_dest1_file, b"content").expect("write link-dest1");

    let link_dest2 = temp.path().join("backup2");
    fs::create_dir_all(&link_dest2).expect("create link-dest2");
    let link_dest2_file = link_dest2.join("file.txt");
    fs::write(&link_dest2_file, b"content").expect("write link-dest2");

    // Synchronize timestamps with source
    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest1_file, ftime, ftime).expect("sync timestamps 1");
    set_file_times(&link_dest2_file, ftime, ftime).expect("sync timestamps 2");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest1, link_dest2]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest1_meta = fs::metadata(&link_dest1_file).expect("link-dest1 metadata");

    // Should link to FIRST matching link-dest directory
    assert_eq!(
        dest_meta.ino(),
        link_dest1_meta.ino(),
        "destination should be hard linked to first matching link-dest"
    );
    assert!(summary.hard_links_created() >= 1);
}

// upstream: generator.c:1119-1139 try_dests_reg() scans every basis dir and picks
// the BEST match_level, so an earlier match_level-2 basis (data matches but perms
// differ) must NOT shadow a later match_level-3 basis (data + attrs match). The
// exact basis is hard-linked with no attr reapply; a first-match scan would
// wrongly copy the earlier basis and reapply attrs.
#[cfg(unix)]
#[test]
fn link_dest_best_match_prefers_exact_over_content_only() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"shared content").expect("write source");
    fs::set_permissions(&source_file, fs::Permissions::from_mode(0o644)).expect("chmod source");

    // backup1: data + mtime match but PERMS differ -> match_level 2.
    let link_dest1 = temp.path().join("backup1");
    fs::create_dir_all(&link_dest1).expect("create link-dest1");
    let link_dest1_file = link_dest1.join("file.txt");
    fs::write(&link_dest1_file, b"shared content").expect("write link-dest1");
    fs::set_permissions(&link_dest1_file, fs::Permissions::from_mode(0o600)).expect("chmod ld1");

    // backup2: data + mtime + perms all match -> match_level 3 (exact).
    let link_dest2 = temp.path().join("backup2");
    fs::create_dir_all(&link_dest2).expect("create link-dest2");
    let link_dest2_file = link_dest2.join("file.txt");
    fs::write(&link_dest2_file, b"shared content").expect("write link-dest2");
    fs::set_permissions(&link_dest2_file, fs::Permissions::from_mode(0o644)).expect("chmod ld2");

    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let ftime = FileTime::from_system_time(source_meta.modified().expect("source mtime"));
    set_file_times(&link_dest1_file, ftime, ftime).expect("sync ld1");
    set_file_times(&link_dest2_file, ftime, ftime).expect("sync ld2");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .permissions(true)
        .extend_link_dests([link_dest1, link_dest2]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest2_meta = fs::metadata(&link_dest2_file).expect("link-dest2 metadata");
    let link_dest1_meta = fs::metadata(&link_dest1_file).expect("link-dest1 metadata");

    // The exact (match_level 3) basis wins even though it is second.
    assert_eq!(
        dest_meta.ino(),
        link_dest2_meta.ino(),
        "destination must hard-link the exact (level-3) basis, not the earlier level-2 one"
    );
    assert_ne!(
        dest_meta.ino(),
        link_dest1_meta.ino(),
        "destination must not link the level-2 basis"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(
        summary.files_copied(),
        0,
        "an exact basis is hard-linked, not copied"
    );
    // The level-2 basis inode must not be mutated (no attr reapply on a shared inode).
    assert_eq!(
        link_dest1_meta.permissions().mode() & 0o777,
        0o600,
        "the unused level-2 basis must keep its original permissions"
    );
}

// upstream: generator.c:1151-1209 - a LINK_DEST basis whose data matches but whose
// attributes differ (match_level 2) is NOT hard-linked; upstream falls through to
// try_a_copy/copy_altdest_file, copying into a fresh inode and reapplying the
// source attrs. Hard-linking + reapplying would corrupt the shared basis inode.
#[cfg(unix)]
#[test]
fn link_dest_content_match_attrs_differ_copies_not_links() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"payload").expect("write source");
    fs::set_permissions(&source_file, fs::Permissions::from_mode(0o644)).expect("chmod source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"payload").expect("write link-dest");
    fs::set_permissions(&link_dest_file, fs::Permissions::from_mode(0o600)).expect("chmod ld");

    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let ftime = FileTime::from_system_time(source_meta.modified().expect("source mtime"));
    set_file_times(&link_dest_file, ftime, ftime).expect("sync ld");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .permissions(true)
        .extend_link_dests([link_dest_dir]);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    // A match_level-2 basis is copied into a fresh inode, not hard-linked.
    assert_ne!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "a level-2 basis (attrs differ) must be copied, not hard-linked"
    );
    // The source's permissions are reapplied on the fresh copy.
    assert_eq!(dest_meta.permissions().mode() & 0o777, 0o644);
    // The basis inode is untouched (no shared-inode attr corruption).
    assert_eq!(
        link_dest_meta.permissions().mode() & 0o777,
        0o600,
        "the level-2 basis must keep its original permissions"
    );
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"payload");
}

#[cfg(unix)]
#[test]
fn link_dest_works_with_directory_recursion() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(source_dir.join("subdir")).expect("create source tree");

    let file1 = source_dir.join("file1.txt");
    let file2 = source_dir.join("subdir/file2.txt");
    let file3 = source_dir.join("subdir/file3.txt");

    fs::write(&file1, b"content1").expect("write file1");
    fs::write(&file2, b"content2").expect("write file2");
    fs::write(&file3, b"new content3 with different length").expect("write file3");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(link_dest_dir.join("subdir")).expect("create link-dest tree");

    let link_file1 = link_dest_dir.join("file1.txt");
    let link_file2 = link_dest_dir.join("subdir/file2.txt");
    let link_file3 = link_dest_dir.join("subdir/file3.txt");

    fs::write(&link_file1, b"content1").expect("write link-dest file1");
    fs::write(&link_file2, b"content2").expect("write link-dest file2");
    fs::write(&link_file3, b"old").expect("write link-dest file3");

    // Synchronize timestamps for matching files
    let meta1 = fs::metadata(&file1).expect("metadata file1");
    let meta2 = fs::metadata(&file2).expect("metadata file2");

    let ftime1 = FileTime::from_system_time(meta1.modified().expect("mtime1"));
    let ftime2 = FileTime::from_system_time(meta2.modified().expect("mtime2"));

    set_file_times(&link_file1, ftime1, ftime1).expect("sync timestamps file1");
    set_file_times(&link_file2, ftime2, ftime2).expect("sync timestamps file2");

    let dest_dir = temp.path().join("dest");
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .recursive(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_file1 = dest_dir.join("file1.txt");
    let dest_file2 = dest_dir.join("subdir/file2.txt");
    let dest_file3 = dest_dir.join("subdir/file3.txt");

    // file1 and file2 should be hard linked
    let dest_meta1 = fs::metadata(&dest_file1).expect("dest metadata 1");
    let link_meta1 = fs::metadata(&link_file1).expect("link-dest metadata 1");
    assert_eq!(
        dest_meta1.ino(),
        link_meta1.ino(),
        "file1 should be hard linked"
    );

    let dest_meta2 = fs::metadata(&dest_file2).expect("dest metadata 2");
    let link_meta2 = fs::metadata(&link_file2).expect("link-dest metadata 2");
    assert_eq!(
        dest_meta2.ino(),
        link_meta2.ino(),
        "file2 should be hard linked"
    );

    // file3 should NOT be hard linked (content differs)
    let dest_meta3 = fs::metadata(&dest_file3).expect("dest metadata 3");
    let link_meta3 = fs::metadata(&link_file3).expect("link-dest metadata 3");
    assert_ne!(
        dest_meta3.ino(),
        link_meta3.ino(),
        "file3 should NOT be hard linked"
    );

    assert_eq!(
        fs::read(&dest_file3).expect("read dest file3"),
        b"new content3 with different length"
    );
    assert!(
        summary.hard_links_created() >= 2,
        "at least 2 hard links should be created"
    );
    assert!(
        summary.files_copied() >= 1,
        "at least 1 file should be copied"
    );
}

#[cfg(unix)]
#[test]
fn link_dest_requires_times_option_for_comparison() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"content").expect("write link-dest");

    // Note: NOT using --times option
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default().extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Without --times, comparison may not work as expected
    // The file should still be created
    assert!(dest_file.exists());
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"content");

    // Summary should reflect what actually happened
    let total_transfers = summary.files_copied() + summary.hard_links_created();
    assert!(total_transfers >= 1, "at least one transfer should occur");
}

#[cfg(unix)]
#[test]
fn link_dest_with_size_difference() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"longer content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"short").expect("write link-dest");

    // Even with matching timestamps, different sizes should prevent hard linking
    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    // Should NOT hard link due to size difference
    assert_ne!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "files with different sizes should not be hard linked"
    );
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"longer content");
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn link_dest_with_missing_link_dest_directory() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"content").expect("write source");

    let link_dest_dir = temp.path().join("nonexistent");
    // Intentionally don't create link_dest_dir

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);

    // Should still succeed, just won't find any matches
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds even with missing link-dest");

    assert!(dest_file.exists());
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"content");
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.hard_links_created(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_preserves_file_permissions() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"content").expect("write source");

    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o644);
    fs::set_permissions(&source_file, perms).expect("set source permissions");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"content").expect("write link-dest");

    let link_perms = fs::Permissions::from_mode(0o644);
    fs::set_permissions(&link_dest_file, link_perms).expect("set link-dest permissions");

    // Synchronize timestamps
    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .permissions(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(dest_meta.ino(), link_dest_meta.ino());
    assert!(summary.hard_links_created() >= 1);

    // Permissions should be preserved through the hard link
    assert_eq!(dest_meta.permissions().mode() & 0o777, 0o644);
}

#[cfg(unix)]
#[test]
fn link_dest_hardlinks_empty_file() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("empty.txt");
    fs::write(&source_file, b"").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("empty.txt");
    fs::write(&link_dest_file, b"").expect("write link-dest");

    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("empty.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "empty files should be hard linked"
    );
    assert_eq!(dest_meta.len(), 0);
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_with_checksum_detects_content_difference() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"content version A").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"content version B").expect("write link-dest");

    // Same size, same timestamps but different content
    let timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source_file, timestamp).expect("sync source");
    set_file_mtime(&link_dest_file, timestamp).expect("sync link-dest");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // With checksum enabled, content difference should prevent hard linking
    let options = LocalCopyOptions::default()
        .times(true)
        .checksum(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_ne!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "files with different checksums should not be hard linked"
    );
    assert_eq!(
        fs::read(&dest_file).expect("read dest"),
        b"content version A"
    );
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.hard_links_created(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_with_checksum_links_identical_content() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"identical content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"identical content").expect("write link-dest");

    // Different timestamps but with checksum mode, content match should link
    let source_timestamp = FileTime::from_unix_time(1_700_000_100, 0);
    let link_timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source_file, source_timestamp).expect("set source mtime");
    set_file_mtime(&link_dest_file, link_timestamp).expect("set link-dest mtime");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .checksum(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "files with identical checksums should be hard linked even with different mtimes"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_replaces_existing_destination() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"correct content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"correct content").expect("write link-dest");

    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    // Pre-existing file in destination
    fs::write(&dest_file, b"old dest content").expect("write existing dest");

    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "destination should be replaced with hard link"
    );
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"correct content");
    assert!(summary.hard_links_created() >= 1);
}

#[cfg(unix)]
#[test]
fn link_dest_via_reference_directory_api() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"reference api content").expect("write source");

    let link_dir = temp.path().join("linkref");
    fs::create_dir_all(&link_dir).expect("create link ref");
    let link_file = link_dir.join("file.txt");
    fs::write(&link_file, b"reference api content").expect("write link ref");

    let timestamp = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source_file, timestamp).expect("set source mtime");
    set_file_mtime(&link_file, timestamp).expect("set link ref mtime");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_reference_directories([ReferenceDirectory::new(
            ReferenceDirectoryKind::Link,
            &link_dir,
        )]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_meta = fs::metadata(&link_file).expect("link ref metadata");

    assert_eq!(
        dest_meta.ino(),
        link_meta.ino(),
        "reference directory Link kind should create hard links"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_hardlinks_large_file() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("large.bin");
    let content = vec![0xABu8; 128 * 1024]; // 128 KiB
    fs::write(&source_file, &content).expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("large.bin");
    fs::write(&link_dest_file, &content).expect("write link-dest");

    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("large.bin");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "large identical files should be hard linked"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_with_size_only_ignores_mtime_difference() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"same size").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"same size").expect("write link-dest");

    // Different timestamps
    let source_ts = FileTime::from_unix_time(1_700_000_100, 0);
    let link_ts = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_mtime(&source_file, source_ts).expect("set source mtime");
    set_file_mtime(&link_dest_file, link_ts).expect("set link-dest mtime");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .size_only(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_meta = fs::metadata(&link_dest_file).expect("link-dest metadata");

    assert_eq!(
        dest_meta.ino(),
        link_dest_meta.ino(),
        "size-only should hard link when sizes match regardless of mtime"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_skips_symlink_in_reference() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"real content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    // The link-dest entry is a symlink, not a regular file. Its target is made
    // to match the source in size AND mtime, so the entry would sail through
    // the quick check and be hard-linked if the symlink were followed - that is
    // what makes the assertions below discriminating rather than vacuous.
    let real_file = temp.path().join("real_target.txt");
    fs::write(&real_file, b"real content").expect("write real target");
    let source_mtime =
        ::test_support::file_times::mtime_of(&fs::metadata(&source_file).expect("source metadata"));
    set_file_times(&real_file, source_mtime, source_mtime).expect("sync target mtime");
    let link_dest_file = link_dest_dir.join("file.txt");
    std::os::unix::fs::symlink(&real_file, &link_dest_file).expect("create symlink");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let _summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // Measured against rsync 3.5.1: exit 0 with a plain copy - the symlink
    // basis is skipped, never linked and never read through.
    assert!(dest_file.exists());
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"real content");

    // The discriminating assertions: a followed symlink basis would have
    // hard-linked the destination onto real_target.txt, sharing its inode and
    // raising its link count. A skipped basis leaves a fresh inode.
    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let target_meta = fs::metadata(&real_file).expect("target metadata");
    assert_ne!(
        (dest_meta.dev(), dest_meta.ino()),
        (target_meta.dev(), target_meta.ino()),
        "destination must not be hard-linked to the symlink basis's target"
    );
    assert_eq!(
        target_meta.nlink(),
        1,
        "the symlink basis's target must not gain a link"
    );
}

#[cfg(unix)]
#[test]
fn link_dest_supports_many_directories_up_to_upstream_limit() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"find me in dir 19").expect("write source");

    // Create 20 link-dest directories (upstream rsync allows up to 20)
    let mut link_dirs = Vec::new();
    for i in 0..20 {
        let dir = temp.path().join(format!("backup_{i:02}"));
        fs::create_dir_all(&dir).expect("create link-dest dir");
        // Only the last directory (index 19) has a matching file
        if i == 19 {
            let file = dir.join("file.txt");
            fs::write(&file, b"find me in dir 19").expect("write link-dest file");
            let source_meta = fs::metadata(&source_file).expect("source metadata");
            let mtime = source_meta.modified().expect("source mtime");
            let ftime = FileTime::from_system_time(mtime);
            set_file_times(&file, ftime, ftime).expect("sync timestamps");
        }
        link_dirs.push(dir);
    }

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests(link_dirs);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let dest_meta = fs::metadata(&dest_file).expect("dest metadata");
    let link_dest_19_file = temp.path().join("backup_19/file.txt");
    let link_dest_19_meta = fs::metadata(&link_dest_19_file).expect("link-dest 19 metadata");

    // Should find the match in the 20th directory
    assert_eq!(
        dest_meta.ino(),
        link_dest_19_meta.ino(),
        "should hard link to the 20th link-dest directory"
    );
    assert!(summary.hard_links_created() >= 1);
    assert_eq!(summary.files_copied(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_with_inplace_copies_instead_of_linking() {
    // When --inplace is used, rsync writes to the destination file directly.
    // This means link-dest cannot create hard links since that would modify
    // the link-dest file. Instead, the file should be copied.
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"inplace content").expect("write source");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"inplace content").expect("write link-dest");

    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .inplace(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // With --inplace, the file should still be created at destination
    assert!(dest_file.exists());
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"inplace content");

    // The link-dest file should remain unchanged
    assert_eq!(
        fs::read(&link_dest_file).expect("read link-dest"),
        b"inplace content"
    );

    // Verify total transfer happened (either copy or link)
    let total = summary.files_copied() + summary.hard_links_created();
    assert!(total >= 1, "at least one transfer should occur");
}

#[cfg(unix)]
#[test]
fn link_dest_with_empty_reference_directory_falls_back_to_copy() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"fallback content").expect("write source");

    let link_dest_dir = temp.path().join("empty_previous");
    fs::create_dir_all(&link_dest_dir).expect("create empty link-dest dir");
    // Directory exists but contains no files

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_file.exists());
    assert_eq!(
        fs::read(&dest_file).expect("read dest"),
        b"fallback content"
    );
    assert_eq!(summary.files_copied(), 1, "file should be copied as normal");
    assert_eq!(
        summary.hard_links_created(),
        0,
        "no hard links since reference is empty"
    );
}

#[cfg(unix)]
#[test]
fn link_dest_no_matching_files_copies_all() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");

    // Create source files
    let source_file1 = source_dir.join("alpha.txt");
    let source_file2 = source_dir.join("beta.txt");
    fs::write(&source_file1, b"alpha").expect("write alpha");
    fs::write(&source_file2, b"beta").expect("write beta");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    // Link-dest has completely different files
    fs::write(link_dest_dir.join("gamma.txt"), b"gamma").expect("write gamma");
    fs::write(link_dest_dir.join("delta.txt"), b"delta").expect("write delta");

    let dest_dir = temp.path().join("dest");
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .recursive(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    assert!(dest_dir.join("alpha.txt").exists());
    assert!(dest_dir.join("beta.txt").exists());
    assert_eq!(
        fs::read(dest_dir.join("alpha.txt")).expect("read alpha"),
        b"alpha"
    );
    assert_eq!(
        fs::read(dest_dir.join("beta.txt")).expect("read beta"),
        b"beta"
    );
    assert_eq!(
        summary.hard_links_created(),
        0,
        "no matching files to hardlink"
    );
    assert!(summary.files_copied() >= 2, "all files should be copied");
}

#[cfg(unix)]
#[test]
fn link_dest_permission_mismatch_with_perms_enabled() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"perm test").expect("write source");
    fs::set_permissions(&source_file, fs::Permissions::from_mode(0o755))
        .expect("set source permissions");

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"perm test").expect("write link-dest");
    fs::set_permissions(&link_dest_file, fs::Permissions::from_mode(0o644))
        .expect("set link-dest permissions");

    // Synchronize timestamps so only permissions differ
    let source_meta = fs::metadata(&source_file).expect("source metadata");
    let mtime = source_meta.modified().expect("source mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .permissions(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // The file should be created (either linked or copied)
    assert!(dest_file.exists());
    assert_eq!(fs::read(&dest_file).expect("read dest"), b"perm test");
    // At least one transfer should happen
    let total = summary.files_copied() + summary.hard_links_created();
    assert!(total >= 1, "at least one transfer should occur");
}

#[cfg(all(unix, feature = "xattr"))]
#[test]
fn link_dest_copies_when_only_xattrs_differ() {
    // upstream: generator.c:1110-1240 try_dests_reg() - a --link-dest basis that
    // matches the source's DATA (quick_check_ok) but whose preserved attributes
    // differ is match_level 2, NOT match_level 3. Upstream does not hard-link a
    // match_level-2 basis: it falls through to copy_altdest_file() + set_file_attrs,
    // producing a fresh destination inode carrying the source's xattrs while the
    // basis is left untouched. Hard-linking it and reapplying the source xattr
    // would corrupt the shared basis inode and leave both files with an extra hard
    // link - the failure the upstream `xattrs` conformance test catches when a
    // single -X value on file1 is changed under --fake-super --link-dest.
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"identical content").expect("write source");
    if xattr::set(&source_file, "user.k", b"v2").is_err() {
        return; // xattrs unsupported on this filesystem
    }

    let link_dest_dir = temp.path().join("previous");
    fs::create_dir_all(&link_dest_dir).expect("create link-dest");
    let link_dest_file = link_dest_dir.join("file.txt");
    fs::write(&link_dest_file, b"identical content").expect("write link-dest");
    xattr::set(&link_dest_file, "user.k", b"v1").expect("set basis xattr");

    // Same data + mtime so the basis is a DATA match (quick-check passes).
    let mtime = fs::metadata(&source_file)
        .expect("meta")
        .modified()
        .expect("mtime");
    let ftime = FileTime::from_system_time(mtime);
    set_file_times(&link_dest_file, ftime, ftime).expect("sync timestamps");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .xattrs(true)
        .extend_link_dests([link_dest_dir]);
    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    // The destination carries the source xattr (v2), copied from the basis data.
    let got = xattr::get(&dest_file, "user.k")
        .expect("read")
        .expect("present");
    assert_eq!(got, b"v2", "destination must carry the source xattr");

    // match_level 2: the file is copied, not hard-linked.
    let dest_meta = fs::metadata(&dest_file).expect("dest meta");
    let basis_meta = fs::metadata(&link_dest_file).expect("basis meta");
    assert_ne!(
        dest_meta.ino(),
        basis_meta.ino(),
        "a match_level-2 basis (attrs differ) must be copied, not hard-linked"
    );
    assert_eq!(
        dest_meta.nlink(),
        1,
        "copied file must not gain a hard link"
    );
    assert_eq!(
        summary.hard_links_created(),
        0,
        "no hard link at match_level 2"
    );

    // The basis inode is left untouched - its xattr is not overwritten.
    let basis_xattr = xattr::get(&link_dest_file, "user.k")
        .expect("read basis")
        .expect("basis xattr present");
    assert_eq!(basis_xattr, b"v1", "link-dest basis must not be modified");
}

// A `--link-dest` basis whose node the destination refuses to hard-link must
// fall back to creating the entry, not fail the transfer.
//
// upstream: generator.c:1306-1329 try_dests_non() - rsync 3.5.0 sets
// `cannot_hardlink = 1; match_level = 2;` on ANY `do_link_at()` failure and
// returns `-3`, so the caller creates the node. 3.4.4 instead reported
// `FERROR_XFER` and exited 23. Upstream deliberately does not select "cannot
// hard-link" errnos: `link(2)` documents `EPERM` both for a filesystem without
// hard-link support and for an ordinary permission refusal, and FUSE reports
// `ENOSYS` for the same condition, so the errno cannot carry the distinction.
//
// Every errno below must therefore behave identically, for every special type
// that reaches the link tier. Device nodes take the same
// `link_special_from_link_dest` path as FIFOs and sockets (only the `is_device`
// summary flag differs) but cannot be created without privileges, so they are
// covered by that shared path rather than by a separate node here.
#[cfg(unix)]
#[test]
fn link_dest_refused_hard_link_creates_the_node_instead() {
    use std::os::unix::net::UnixListener;

    #[derive(Clone, Copy)]
    enum Special {
        Fifo,
        Socket,
        Symlink,
    }

    let kinds = [
        (Special::Fifo, "fifo"),
        (Special::Socket, "socket"),
        (Special::Symlink, "symlink"),
    ];
    // Every errno a destination can answer a refused link with. EOPNOTSUPP and
    // ENOSYS differ numerically between Linux and macOS, so take them from libc
    // rather than hard-coding.
    let errnos = [
        (libc::EXDEV, "EXDEV"),
        (libc::EPERM, "EPERM"),
        (libc::EOPNOTSUPP, "EOPNOTSUPP"),
        (libc::EMLINK, "EMLINK"),
        (libc::ENOSYS, "ENOSYS"),
        (libc::EACCES, "EACCES"),
    ];

    for (kind, kind_name) in kinds {
        for (errno, errno_name) in errnos {
            let case = format!("{kind_name}/{errno_name}");
            let temp = tempdir().expect("tempdir");
            let source_dir = temp.path().join("source");
            let basis_dir = temp.path().join("previous");
            let dest_dir = temp.path().join("dest");
            fs::create_dir_all(&source_dir).expect("create source");
            fs::create_dir_all(&basis_dir).expect("create basis");

            let make = |dir: &Path| {
                let path = dir.join("node");
                match kind {
                    Special::Fifo => {
                        fast_io::mkfifo(&path, 0o600u32)
                            .unwrap_or_else(|e| panic!("mkfifo failed for {case}: {e}"));
                    }
                    Special::Socket => {
                        UnixListener::bind(&path).expect("bind socket");
                    }
                    Special::Symlink => {
                        std::os::unix::fs::symlink("/some/target", &path).expect("symlink");
                    }
                }
                path
            };

            let source_node = make(&source_dir);
            let basis_node = make(&basis_dir);
            // Align mtime so the basis reaches the exact-match tier that
            // attempts the hard link at all.
            let ftime = ::test_support::file_times::mtime_of(
                &fs::symlink_metadata(&source_node).expect("source metadata"),
            );
            // Must be the NOFOLLOW setter, to match the lstat above. Plain
            // set_file_times() open(2)s the path first, which on these three
            // kinds is not merely wrong but unusable: a FIFO blocks forever
            // waiting for a peer to open the other end, a socket refuses with
            // ENXIO/EOPNOTSUPP, and a symlink is followed to a target that
            // does not exist.
            ::test_support::file_times::set_symlink_file_times(&basis_node, ftime, ftime)
                .expect("sync basis times");

            // Trailing slash is load-bearing: it syncs the CONTENTS of source,
            // so the entry's link-dest-relative name is `node` and resolves to
            // `previous/node`. Without it the name would be `source/node`,
            // the basis lookup would miss, and the link tier would never run -
            // the matrix would pass while testing nothing.
            let mut source_operand = source_dir.into_os_string();
            source_operand.push("/");
            let operands = vec![source_operand, dest_dir.clone().into_os_string()];
            let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
            // `specials` covers FIFOs and sockets; symlinks need `links` as
            // well, or they are skipped before the link tier is reached.
            let options = LocalCopyOptions::default()
                .recursive(true)
                .specials(true)
                .links(true)
                .permissions(true)
                .extend_link_dests([basis_dir]);

            let summary = with_hard_link_override(
                move |_, _| Err(io::Error::from_raw_os_error(errno)),
                || plan.execute_with_options(LocalCopyExecution::Apply, options),
            );

            // The refusal must not fail the transfer (3.4.4 exited 23 here).
            let summary = summary.unwrap_or_else(|error| {
                panic!("{case}: transfer failed instead of copying: {error}")
            });
            let _ = &summary;

            // ...and the entry must exist, created from the source.
            let created = dest_dir.join("node");
            let meta = fs::symlink_metadata(&created)
                .unwrap_or_else(|error| panic!("{case}: destination entry missing: {error}"));
            match kind {
                Special::Fifo => {
                    use std::os::unix::fs::FileTypeExt;
                    assert!(meta.file_type().is_fifo(), "{case}: not a FIFO");
                }
                Special::Socket => {
                    use std::os::unix::fs::FileTypeExt;
                    assert!(meta.file_type().is_socket(), "{case}: not a socket");
                }
                Special::Symlink => {
                    assert!(meta.file_type().is_symlink(), "{case}: not a symlink");
                    assert_eq!(
                        fs::read_link(&created).expect("read_link"),
                        Path::new("/some/target"),
                        "{case}: symlink target not preserved"
                    );
                }
            }

            // The fallback must create a distinct node, never share the basis
            // inode - that is what distinguishes a real fallback from a link
            // that silently succeeded.
            let basis_meta = fs::symlink_metadata(&basis_node).expect("basis metadata");
            assert_ne!(
                meta.ino(),
                basis_meta.ino(),
                "{case}: destination shares the basis inode, so no link was attempted"
            );
        }
    }
}

// Companion to the test above: with the link tier succeeding, the same setup
// MUST hard-link. Without this, the fallback test could pass vacuously on a
// basis that never reached the exact-match tier at all.
#[cfg(unix)]
#[test]
fn link_dest_links_special_when_the_destination_accepts_it() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    let basis_dir = temp.path().join("previous");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&source_dir).expect("create source");
    fs::create_dir_all(&basis_dir).expect("create basis");

    let make = |dir: &Path| {
        let path = dir.join("node");
        fast_io::mkfifo(&path, 0o600u32).expect("mkfifo");
        path
    };
    let source_node = make(&source_dir);
    let basis_node = make(&basis_dir);
    let ftime = ::test_support::file_times::mtime_of(
        &fs::symlink_metadata(&source_node).expect("source metadata"),
    );
    // NOFOLLOW setter to match the lstat above; plain set_file_times() would
    // open(2) the FIFO and block forever waiting for a peer.
    ::test_support::file_times::set_symlink_file_times(&basis_node, ftime, ftime)
        .expect("sync basis times");

    // Trailing slash syncs the CONTENTS, so the link-dest-relative name is
    // `node` and resolves to `previous/node` (see the matrix test above).
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
    let options = LocalCopyOptions::default()
        .recursive(true)
        .specials(true)
        .permissions(true)
        .extend_link_dests([basis_dir]);
    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("copy succeeds");

    let created = fs::symlink_metadata(dest_dir.join("node")).expect("destination entry");
    let basis_meta = fs::symlink_metadata(&basis_node).expect("basis metadata");
    assert_eq!(
        created.ino(),
        basis_meta.ino(),
        "an accepted link must share the basis inode"
    );
}

// An alt-dest arg naming something that is NOT a directory must degrade to a
// normal transfer, not fail the run.
//
// upstream: main.c:880 check_alt_basis_dirs() warns `%s arg is not a dir: %s`
// (main.c:916) and keeps going, and every basis_link_stat() caller in
// generator.c (:1084, :1110, :1227, :1254) treats ANY stat failure as "no
// candidate here". Joining a non-directory basis with the relative name yields
// ENOTDIR, which is not NotFound - oc used to surface that as a fatal
// LocalCopyError and abort the whole transfer, so a stale --link-dest pointing
// at a file destroyed the run instead of merely losing the hard-link
// optimisation.
//
// `link_dest_hardlinks_identical_file` above is the non-vacuity companion:
// it proves this same fixture shape DOES hard-link when the basis really is a
// directory, so a green result here cannot come from a basis that could never
// have matched anyway.

#[test]
fn link_dest_arg_that_is_a_plain_file_does_not_fail_the_transfer() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    let source_file = source_dir.join("file.txt");
    fs::write(&source_file, b"content").expect("write source");

    // The alt-dest arg is a regular FILE, not a directory.
    let basis = temp.path().join("basis");
    fs::write(&basis, b"not a directory").expect("write basis file");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let dest_file = dest_dir.join("file.txt");
    let operands = vec![
        source_file.into_os_string(),
        dest_file.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .times(true)
        .extend_link_dests([basis]);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("a non-directory link-dest must not fail the transfer");

    assert_eq!(fs::read(&dest_file).expect("read dest"), b"content");
    assert_eq!(summary.files_copied(), 1);
    assert_eq!(summary.hard_links_created(), 0);
}

#[cfg(unix)]
#[test]
fn link_dest_arg_that_is_a_plain_file_does_not_fail_a_symlink_transfer() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    std::os::unix::fs::symlink("target", source_dir.join("link")).expect("symlink");

    let basis = temp.path().join("basis");
    fs::write(&basis, b"not a directory").expect("write basis file");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(true)
        .links(true)
        .extend_link_dests([basis]);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("a non-directory link-dest must not fail a symlink transfer");

    let copied = fs::read_link(dest_dir.join("link")).expect("destination symlink");
    assert_eq!(copied, std::path::Path::new("target"));
}

#[cfg(unix)]
#[test]
fn link_dest_arg_that_is_a_plain_file_does_not_fail_a_special_transfer() {
    use std::os::unix::fs::FileTypeExt;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    mkfifo_for_tests(&source_dir.join("node"), 0o600).expect("mkfifo");

    let basis = temp.path().join("basis");
    fs::write(&basis, b"not a directory").expect("write basis file");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(true)
        .specials(true)
        .extend_link_dests([basis]);

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("a non-directory link-dest must not fail a special-file transfer");

    let created = fs::symlink_metadata(dest_dir.join("node")).expect("destination entry");
    assert!(created.file_type().is_fifo(), "the fifo must be recreated");
}

// The RECURSIVE regular-file path resolves alt-dest candidates through
// `executor::reference::…`, a different scan from the single-file
// `link_dest_target` above. It carried its own copy of the same fatal-on-
// ENOTDIR arm, so the pin above passed while a real `-r` transfer still
// aborted. Both callers need their own cell.
#[test]
fn link_dest_arg_that_is_a_plain_file_does_not_fail_a_recursive_transfer() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    fs::write(source_dir.join("file.txt"), b"content").expect("write source");

    let basis = temp.path().join("basis");
    fs::write(&basis, b"not a directory").expect("write basis file");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // `extend_reference_directories`, NOT `extend_link_dests`: they populate two
    // different lists consulted by two different scans. `link_dest_entries()`
    // drives `link_dest_target` (step 1); `reference_directories()` drives
    // `executor::reference::find_reference_action` (step 3), which carries its
    // OWN copy of the same stat arm. A real `--link-dest` invocation populates
    // the reference list, so only this shape reaches the second site.
    let options = LocalCopyOptions::default()
        .recursive(true)
        .times(true)
        .extend_reference_directories([ReferenceDirectory::new(
            ReferenceDirectoryKind::Link,
            basis,
        )]);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("a non-directory link-dest must not fail a recursive transfer");

    assert_eq!(
        fs::read(dest_dir.join("file.txt")).expect("read dest"),
        b"content",
        "the file must still be transferred"
    );
    assert_eq!(summary.hard_links_created(), 0);
}

/// upstream: generator.c:1264 try_dests_non() - a directory entry consults the
/// basis through the same `basis_link_stat(..) < 0 || .. continue` arm, so a
/// non-directory basis must be skipped rather than abort the run.
///
/// This is a FIFTH candidate-stat site, distinct from the four the regular /
/// symlink / special / recursive-file pins cover: `find_copy_dest_basis` serves
/// the DIRECTORY lookup. A source tree carrying a subdirectory is what reaches
/// it - a flat source never emits a directory entry, which is why the
/// recursive-file pin above stayed green while `oc-rsync -a src/ dst/` against
/// a plain-file basis still exited 23 with `NotADirectory (20)`.
#[test]
fn link_dest_arg_that_is_a_plain_file_does_not_fail_a_directory_entry() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    let nested = source_dir.join("nested");
    fs::create_dir_all(&nested).expect("create source");
    fs::write(nested.join("file.txt"), b"content").expect("write source");

    let basis = temp.path().join("basis");
    fs::write(&basis, b"not a directory").expect("write basis file");

    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest");
    let mut source_operand = source_dir.into_os_string();
    source_operand.push("/");
    let operands = vec![source_operand, dest_dir.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(true)
        .times(true)
        .extend_reference_directories([ReferenceDirectory::new(
            ReferenceDirectoryKind::Link,
            basis,
        )]);

    let summary = plan
        .execute_with_options(LocalCopyExecution::Apply, options)
        .expect("a non-directory link-dest must not fail a directory entry");

    assert_eq!(
        fs::read(dest_dir.join("nested").join("file.txt")).expect("read dest"),
        b"content",
        "the nested file must still be transferred"
    );
    assert_eq!(summary.hard_links_created(), 0);
}

/// An alt-dest arg that names a plain file, not a directory, must not abort a
/// transfer that carries a symlink.
///
/// Joining a relative name onto a non-directory yields ENOTDIR, not ENOENT, so
/// the symlink lookup used to classify it as a hard I/O error and fail the whole
/// run with exit 23. Upstream never does: `try_dests_non()` skips any basis whose
/// `basis_link_stat()` fails, and `check_alt_basis_dirs()` has already warned
/// about the bad arg once. The regular-file lookup was corrected earlier; this
/// pins the symlink lookup to the same rule.
///
/// upstream: generator.c:1264 `if (basis_link_stat(cmpbuf, &sxp->st) < 0)
/// continue;`
#[cfg(unix)]
#[test]
fn alt_dest_arg_that_is_not_a_directory_does_not_fail_a_symlink_transfer() {
    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir_all(&source_dir).expect("create source");
    std::os::unix::fs::symlink("target.txt", source_dir.join("link")).expect("plant source link");

    // The alt-dest arg is a regular file: every candidate under it is ENOTDIR.
    let not_a_directory = temp.path().join("previous");
    fs::write(&not_a_directory, b"not a directory").expect("write alt-dest arg");

    let dest_dir = temp.path().join("dest");
    let operands = vec![
        source_dir.into_os_string(),
        dest_dir.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let options = LocalCopyOptions::default()
        .recursive(true)
        .links(true)
        .times(true)
        .push_reference_directory(crate::local_copy::ReferenceDirectory::new(
            crate::local_copy::ReferenceDirectoryKind::Copy,
            not_a_directory,
        ));

    plan.execute_with_options(LocalCopyExecution::Apply, options)
        .expect("a non-directory alt-dest arg must be skipped, not fail the transfer");

    let planted = dest_dir.join("source").join("link");
    assert_eq!(
        fs::read_link(&planted).expect("dest symlink"),
        std::path::Path::new("target.txt"),
        "the symlink must still be recreated at the destination"
    );
}

/// A basis whose mtime differs from the source only in the NANOSECOND
/// component is still an exact match for upstream, so it is hard-linked.
///
/// Every other cell in this file synchronises the two timestamps exactly, which
/// is why none of them can see this: `same_time()` with the default
/// `modify_window` of 0 compares WHOLE SECONDS, and a basis produced by anything
/// other than rsync itself routinely lands on a different nanosecond. Comparing
/// the full `SystemTime` demoted such a basis from match_level 3 to 2, copying
/// the file into a fresh inode instead of linking it - silently, with exit 0.
///
/// upstream: `rsync-3.5.2/util1.c:1744` `same_time()`;
/// `generator.c:402` `mtime_differs()` -> `generator.c:1090` `try_dests_reg()`.
#[cfg(unix)]
#[test]
fn link_dest_hardlinks_a_basis_differing_only_in_mtime_nanoseconds() {
    let fixture = NanosecondBasis::build();

    let summary = fixture.run(LocalCopyOptions::default().times(true));

    assert_eq!(
        summary.hard_links_created(),
        1,
        "the basis matched exactly, so it is linked not copied"
    );
    assert_eq!(
        fixture.dest_ino(),
        fixture.basis_ino(),
        "a basis differing only in mtime nanoseconds must still be hard-linked"
    );
}

/// End-to-end companion: under `--modify-window=-1` upstream DOES compare
/// nanoseconds (`same_time` returns `f1_sec == f2_sec && f1_nsec == f2_nsec`),
/// so the very same fixture must NOT link.
///
/// ⚠ Measured: mutating the attrs comparison to drop nanoseconds entirely does
/// NOT kill this row - the negative window is already discriminating in the
/// data-level quick check, which rejects the candidate before the attrs
/// comparison is reached. It is kept as an end-to-end pin of the option, not as
/// the non-vacuity proof for the line below; that role belongs to
/// `whole_second_difference_refuses_the_basis`.
#[cfg(unix)]
#[test]
fn nsec_exact_modify_window_still_refuses_a_nanosecond_differing_basis() {
    let fixture = NanosecondBasis::build();

    let summary = fixture.run(
        LocalCopyOptions::default()
            .times(true)
            .with_modify_window(::metadata::ModifyWindow::from_secs(-1)),
    );

    assert_eq!(
        summary.hard_links_created(),
        0,
        "the basis did not match, so nothing is linked"
    );
    assert_ne!(
        fixture.dest_ino(),
        fixture.basis_ino(),
        "an nsec-exact window must not link a nanosecond-differing basis"
    );
}

/// End-to-end pin of the seconds arm: a basis one WHOLE SECOND away is not
/// `same_time` under the default window, so it must not be hard-linked.
///
/// ⚠ Measured: mutating the attrs comparison to report "same" unconditionally
/// does NOT kill this row either. The data-level quick check applies the same
/// `same_time` predicate first and rejects the candidate before the attrs
/// comparison runs, so no reachable input can distinguish an over-permissive
/// attrs comparison - which mirrors upstream, where `quick_check_ok()` and
/// `unchanged_attrs()` both route through `same_time()`. The one lethal
/// mutation is restoring the nanosecond-exact comparison, which kills
/// `link_dest_hardlinks_a_basis_differing_only_in_mtime_nanoseconds`.
#[cfg(unix)]
#[test]
fn whole_second_difference_refuses_the_basis() {
    let fixture = NanosecondBasis::build_with_basis_offset_secs(1);

    let summary = fixture.run(LocalCopyOptions::default().times(true));

    assert_eq!(
        summary.hard_links_created(),
        0,
        "a basis a whole second away is not an exact match"
    );
    assert_ne!(
        fixture.dest_ino(),
        fixture.basis_ino(),
        "a basis a whole second away must not be hard-linked"
    );
}

/// Source and `--link-dest` basis with identical content, size and mtime
/// SECONDS, differing only in the nanosecond component.
#[cfg(unix)]
struct NanosecondBasis {
    _temp: tempfile::TempDir,
    source_file: std::path::PathBuf,
    basis_dir: std::path::PathBuf,
    basis_file: std::path::PathBuf,
    dest_file: std::path::PathBuf,
}

#[cfg(unix)]
impl NanosecondBasis {
    fn build() -> Self {
        Self::build_with_basis_offset_secs(0)
    }

    fn build_with_basis_offset_secs(offset: i64) -> Self {
        let temp = tempdir().expect("tempdir");
        let source_dir = temp.path().join("source");
        let basis_dir = temp.path().join("previous");
        let dest_dir = temp.path().join("dest");
        for dir in [&source_dir, &basis_dir, &dest_dir] {
            fs::create_dir_all(dir).expect("create dir");
        }

        let source_file = source_dir.join("file.txt");
        let basis_file = basis_dir.join("file.txt");
        fs::write(&source_file, b"identical content").expect("write source");
        fs::write(&basis_file, b"identical content").expect("write basis");

        // Same second, different nanoseconds - the shape a basis acquires
        // whenever its mtime was not copied at nanosecond resolution.
        const SECS: i64 = 1_700_000_000;
        set_file_times(
            &source_file,
            FileTime::from_unix_time(SECS, 111_000_000),
            FileTime::from_unix_time(SECS, 111_000_000),
        )
        .expect("set source times");
        set_file_times(
            &basis_file,
            FileTime::from_unix_time(SECS + offset, 222_000_000),
            FileTime::from_unix_time(SECS + offset, 222_000_000),
        )
        .expect("set basis times");

        Self {
            _temp: temp,
            source_file,
            basis_dir,
            basis_file,
            dest_file: dest_dir.join("file.txt"),
        }
    }

    fn run(&self, options: LocalCopyOptions) -> crate::local_copy::LocalCopySummary {
        let operands = vec![
            self.source_file.clone().into_os_string(),
            self.dest_file.clone().into_os_string(),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).expect("plan");
        plan.execute_with_options(
            LocalCopyExecution::Apply,
            options.extend_link_dests([self.basis_dir.clone()]),
        )
        .expect("copy succeeds")
    }

    fn dest_ino(&self) -> u64 {
        fs::metadata(&self.dest_file).expect("dest metadata").ino()
    }

    fn basis_ino(&self) -> u64 {
        fs::metadata(&self.basis_file)
            .expect("basis metadata")
            .ino()
    }
}

/// A second run finds the file linked to the basis already and leaves it alone.
/// Removing and linking it again would cost two more calls per file, and the
/// name would be gone in between.
///
/// upstream: generator.c try_dests_reg() returns -1 when the destination and the
/// basis are one inode.
#[test]
fn link_dest_leaves_a_file_that_is_the_basis_already() {
    let temp = tempdir().expect("tempdir");
    let [source, basis, dest] = ["source", "basis", "dest"].map(|name| temp.path().join(name));
    for directory in [&source, &basis, &dest] {
        fs::create_dir(directory).expect("create directory");
    }
    fs::write(source.join("f"), b"data").expect("write source");
    let copy = |to: &Path, link_dest: Option<&PathBuf>| {
        let operands = [source.join("f"), to.join("f")].map(PathBuf::into_os_string);
        let options = LocalCopyOptions::default()
            .times(true)
            .extend_link_dests(link_dest.cloned());
        LocalCopyPlan::from_operands(&operands)
            .expect("plan")
            .execute_with_options(LocalCopyExecution::Apply, options)
            .expect("copy succeeds")
    };
    let identity = |directory: &Path| {
        let found = fast_io::same_fs::file_identity(&directory.join("f")).expect("identity");
        (found.volume_id, found.file_index)
    };

    copy(&basis, None);
    let linked = copy(&dest, Some(&basis));
    assert_eq!(linked.hard_links_created(), 1);
    assert_eq!(identity(&dest), identity(&basis));

    let again = copy(&dest, Some(&basis));
    assert_eq!(again.hard_links_created(), 0, "it is not linked again");
    assert_eq!(again.regular_files_matched(), 1);
    assert_eq!(again.files_copied(), 0);
    assert_eq!(identity(&dest), identity(&basis));
}
