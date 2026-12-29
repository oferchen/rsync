#[cfg(unix)]
#[test]
fn execute_with_copy_unsafe_links_materialises_file_target() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("src");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&source_dir).expect("create src dir");
    fs::create_dir_all(&dest_dir).expect("create dest dir");

    let outside_file = temp.path().join("outside.txt");
    fs::write(&outside_file, b"payload").expect("write outside file");

    let link_path = source_dir.join("escape");
    symlink(&outside_file, &link_path).expect("create symlink");
    let destination_path = dest_dir.join("escape");

    let operands = vec![
        link_path.into_os_string(),
        destination_path.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .links(true)
                .safe_links(true)
                .copy_unsafe_links(true),
        )
        .expect("copy succeeds");

    let metadata = fs::symlink_metadata(&destination_path).expect("materialised metadata");
    assert!(metadata.file_type().is_file());
    assert!(!metadata.file_type().is_symlink());
    assert_eq!(
        fs::read(&destination_path).expect("read materialised file"),
        b"payload"
    );
    assert_eq!(summary.symlinks_total(), 1);
    assert_eq!(summary.symlinks_copied(), 0);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn execute_with_copy_unsafe_links_materialises_directory_target() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("src");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&source_dir).expect("create src dir");
    fs::create_dir_all(&dest_dir).expect("create dest dir");

    let outside_dir = temp.path().join("outside-dir");
    fs::create_dir(&outside_dir).expect("create outside dir");
    let outside_file = outside_dir.join("file.txt");
    fs::write(&outside_file, b"external").expect("write outside file");

    let link_path = source_dir.join("dirlink");
    symlink(&outside_dir, &link_path).expect("create dir symlink");
    let destination_path = dest_dir.join("dirlink");

    let operands = vec![
        link_path.into_os_string(),
        destination_path.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .links(true)
                .safe_links(true)
                .copy_unsafe_links(true),
        )
        .expect("copy succeeds");

    let metadata = fs::symlink_metadata(&destination_path).expect("materialised metadata");
    assert!(metadata.file_type().is_dir());
    assert!(!metadata.file_type().is_symlink());
    let copied_file = destination_path.join("file.txt");
    assert_eq!(
        fs::read(&copied_file).expect("read copied file"),
        b"external"
    );
    assert_eq!(summary.symlinks_total(), 1);
    assert_eq!(summary.symlinks_copied(), 0);
    assert!(summary.directories_created() >= 1);
}

#[cfg(unix)]
#[test]
fn execute_with_keep_dirlinks_allows_destination_directory_symlink() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("src-dir");
    fs::create_dir(&source_dir).expect("create source dir");
    fs::write(source_dir.join("file.txt"), b"payload").expect("write source file");

    let actual_destination = temp.path().join("actual-destination");
    fs::create_dir(&actual_destination).expect("create destination dir");
    let destination_link = temp.path().join("dest-link");
    symlink(&actual_destination, &destination_link).expect("create destination link");

    let operands = vec![
        source_dir.into_os_string(),
        destination_link.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().keep_dirlinks(true),
        )
        .expect("copy succeeds");

    let copied_file = actual_destination.join("src-dir").join("file.txt");
    assert_eq!(
        fs::read(&copied_file).expect("read copied file"),
        b"payload"
    );
    assert!(
        fs::symlink_metadata(&destination_link)
            .expect("destination link metadata")
            .file_type()
            .is_symlink()
    );
    assert!(summary.directories_created() >= 1);
}

/// The destination operand is stat'd, not lstat'd, so a symlink to a
/// directory is entered as that directory even without `--keep-dirlinks`.
/// rsync 3.5.2 (`-r src-dir dest-link`): exit 0, the link kept and
/// `actual-destination/src-dir/file.txt` written.
/// upstream: main.c:803 get_local_name() `do_stat(dest_path)`.
#[cfg(unix)]
#[test]
fn execute_without_keep_dirlinks_enters_a_destination_symlink_to_a_directory() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("src-dir");
    fs::create_dir(&source_dir).expect("create source dir");
    fs::write(source_dir.join("file.txt"), b"payload").expect("write source file");

    let actual_destination = temp.path().join("actual-destination");
    fs::create_dir(&actual_destination).expect("create destination dir");
    let destination_link = temp.path().join("dest-link");
    symlink(&actual_destination, &destination_link).expect("create destination link");

    let operands = vec![
        source_dir.into_os_string(),
        destination_link.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(LocalCopyExecution::Apply, LocalCopyOptions::default())
        .expect("copy through the destination link succeeds");

    assert!(
        fs::symlink_metadata(&destination_link)
            .expect("destination metadata")
            .file_type()
            .is_symlink(),
        "the destination link is kept"
    );
    assert_eq!(
        fs::read(actual_destination.join("src-dir").join("file.txt")).expect("read copied file"),
        b"payload"
    );
}

#[cfg(unix)]
#[test]
fn keep_dirlinks_preserves_symlink_subdir_during_recursive_copy() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/file.txt"), b"through-link").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Relative, in-tree target: the only shape upstream's confined walk
    // follows. `ds_descend` refuses any absolute target with ELOOP
    // (syscall.c:3568), so an absolute one exits 23 and writes
    // nothing - the refusal is pinned separately below.
    let real_target = dest_root.join("real-target");
    fs::create_dir(&real_target).expect("create real target");
    symlink("real-target", dest_root.join("subdir")).expect("create symlink subdir");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    )
    .expect("copy with keep_dirlinks succeeds");

    let subdir_meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        subdir_meta.file_type().is_symlink(),
        "subdir should remain a symlink with -K"
    );

    // The file should have been placed through the symlink into the real target
    assert_eq!(
        fs::read(real_target.join("file.txt")).expect("read file through symlink"),
        b"through-link"
    );
}

#[cfg(unix)]
#[test]
fn without_keep_dirlinks_force_replaces_symlink_subdir_with_real_directory() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/file.txt"), b"replaced").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let real_target = temp.path().join("real-target");
    fs::create_dir(&real_target).expect("create real target");
    symlink(&real_target, dest_root.join("subdir")).expect("create symlink subdir");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .keep_dirlinks(false)
            .force_replacements(true),
    )
    .expect("copy with force succeeds");

    // Without -K, --force should replace the symlink with a real directory
    let subdir_meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        subdir_meta.file_type().is_dir(),
        "symlink should be replaced by real directory with --force"
    );
    assert!(
        !subdir_meta.file_type().is_symlink(),
        "should no longer be a symlink"
    );

    // The file should exist in the real directory (not the original symlink target)
    assert_eq!(
        fs::read(dest_root.join("subdir/file.txt")).expect("read file"),
        b"replaced"
    );
    assert!(
        !real_target.join("file.txt").exists(),
        "file should not appear in original symlink target"
    );
}

/// `--keep-dirlinks` only spares a symlink whose target is a *directory*. A
/// symlink to a regular file is an ordinary obstruction: it is removed and a
/// real directory replaces it, leaving the link target untouched.
/// upstream: `generator.c:2275-2278` `delete_item(.., DEL_FOR_DIR)`.
#[cfg(unix)]
#[test]
fn keep_dirlinks_replaces_symlink_to_file_without_force() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/child.txt"), b"data").expect("write child");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Make dest/subdir a symlink to a regular file (not a directory)
    let file_target = temp.path().join("target-file.txt");
    fs::write(&file_target, b"not-a-dir").expect("write target file");
    symlink(&file_target, dest_root.join("subdir")).expect("create symlink-to-file");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    )
    .expect("symlink-to-file is an obstruction, not a dirlink");

    let meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        meta.file_type().is_dir(),
        "symlink replaced by a real directory"
    );
    assert_eq!(
        fs::read(dest_root.join("subdir").join("child.txt")).expect("read copied child"),
        b"data"
    );
    assert_eq!(
        fs::read(&file_target).expect("read link target"),
        b"not-a-dir",
        "the link target must not be written through"
    );
}

#[cfg(unix)]
#[test]
fn keep_dirlinks_force_replaces_symlink_to_file_with_directory() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/child.txt"), b"forced").expect("write child");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Make dest/subdir a symlink to a regular file (not a directory)
    let file_target = temp.path().join("target-file.txt");
    fs::write(&file_target, b"not-a-dir").expect("write target file");
    symlink(&file_target, dest_root.join("subdir")).expect("create symlink-to-file");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .keep_dirlinks(true)
            .force_replacements(true),
    )
    .expect("copy with -K and --force succeeds");

    let meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        meta.file_type().is_dir(),
        "symlink-to-file should be replaced by real directory"
    );
    assert!(
        !meta.file_type().is_symlink(),
        "should no longer be a symlink"
    );
    assert_eq!(
        fs::read(dest_root.join("subdir/child.txt")).expect("read child"),
        b"forced"
    );
}

#[cfg(unix)]
#[test]
fn keep_dirlinks_deeply_nested_parent_symlink_to_dir() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("a/b/c")).expect("create source nested dirs");
    fs::write(source_root.join("a/b/c/deep.txt"), b"deep-payload").expect("write deep file");
    fs::write(source_root.join("a/b/shallow.txt"), b"shallow").expect("write shallow file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(dest_root.join("a")).expect("create dest/a");

    // Make dest/a/b a symlink to a real directory. The target is relative and
    // in-tree because that is the only shape upstream's confined walk follows;
    // an absolute one exits 23 and transfers nothing (measured against rsync
    // 3.5.0, refused at `ds_descend` syscall.c:3568).
    let real_b = dest_root.join("a/real-b");
    fs::create_dir_all(real_b.join("c")).expect("create real-b/c");
    symlink("real-b", dest_root.join("a/b")).expect("create symlink a/b -> real-b");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    )
    .expect("copy with keep_dirlinks succeeds for nested structure");

    let b_meta = fs::symlink_metadata(dest_root.join("a/b")).expect("a/b metadata");
    assert!(
        b_meta.file_type().is_symlink(),
        "a/b should remain a symlink with -K"
    );

    // Files should be placed through the symlink into the real target
    assert_eq!(
        fs::read(real_b.join("shallow.txt")).expect("read shallow"),
        b"shallow"
    );
    assert_eq!(
        fs::read(real_b.join("c/deep.txt")).expect("read deep"),
        b"deep-payload"
    );
}

/// A dry run through an absolute dirlink that leaves the tree reports the
/// refused stat and modifies nothing. rsync 3.5.2 under `-rKn` prints
/// `recv_generator: failed to stat "dest/subdir/file.txt": Too many levels of
/// symbolic links (40)` and exits 23: the secure walk is not gated on
/// `--dry-run` (`syscall.c:2743` `do_xstat_at()`).
#[cfg(unix)]
#[test]
fn keep_dirlinks_dry_run_no_modifications() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/file.txt"), b"new-data").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    let real_target = temp.path().join("real-target");
    fs::create_dir(&real_target).expect("create real target");
    symlink(&real_target, dest_root.join("subdir")).expect("create symlink subdir");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with_options(
        LocalCopyExecution::DryRun,
        LocalCopyOptions::default().keep_dirlinks(true),
    );
    assert!(
        result.is_err(),
        "the refused stat ends the dry run with a partial-transfer error"
    );

    let subdir_meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        subdir_meta.file_type().is_symlink(),
        "symlink should remain after dry-run"
    );

    assert!(
        !real_target.join("file.txt").exists(),
        "file should not be created during dry-run"
    );
}

#[cfg(unix)]
#[test]
fn keep_dirlinks_delete_preserves_symlink_removes_extraneous() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/keep.txt"), b"keep").expect("write keep");
    // The symlink target must exist in the source too, or --delete reaps it as
    // extraneous and takes the symlink down with it - measured against rsync
    // 3.5.0, which then leaves `subdir` a real directory.
    fs::create_dir(source_root.join("real-target")).expect("create source real-target");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // A real directory as the symlink target, with extraneous content. Relative
    // and in-tree: an absolute target is refused outright by upstream's confined
    // walk (syscall.c:3568 `ds_descend`), so that shape exits 23 and
    // deletes nothing - the refusal is pinned separately.
    let real_target = dest_root.join("real-target");
    fs::create_dir(&real_target).expect("create real target");
    fs::write(real_target.join("extra.txt"), b"extraneous").expect("write extraneous file");
    symlink("real-target", dest_root.join("subdir")).expect("create symlink subdir");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().keep_dirlinks(true).delete(true),
        )
        .expect("copy with -K and --delete succeeds");

    let subdir_meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        subdir_meta.file_type().is_symlink(),
        "subdir symlink should be preserved with -K and --delete"
    );

    // The kept file should exist through the symlink
    assert_eq!(
        fs::read(real_target.join("keep.txt")).expect("read keep"),
        b"keep"
    );

    assert!(
        !real_target.join("extra.txt").exists(),
        "extraneous file should be deleted"
    );
    assert!(
        summary.items_deleted() >= 1,
        "should report at least one deletion"
    );
}

#[cfg(unix)]
#[test]
fn keep_dirlinks_mixed_real_and_symlink_subdirs() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("real-sub")).expect("create source real-sub");
    fs::create_dir_all(source_root.join("link-sub")).expect("create source link-sub");
    fs::write(source_root.join("real-sub/r.txt"), b"real-content").expect("write real file");
    fs::write(source_root.join("link-sub/l.txt"), b"link-content").expect("write link file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // real-sub at destination is an actual directory
    fs::create_dir(dest_root.join("real-sub")).expect("create real dest subdir");

    // link-sub at destination is a symlink to a real directory. The target is
    // relative and in-tree because upstream's confined walk refuses an absolute
    // one outright (syscall.c:3568 ds_descend).
    let link_target = dest_root.join("link-target");
    fs::create_dir(&link_target).expect("create link target");
    symlink("link-target", dest_root.join("link-sub")).expect("create symlink link-sub");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    )
    .expect("copy with mixed dirs and symlinks succeeds");

    let real_meta = fs::symlink_metadata(dest_root.join("real-sub")).expect("real-sub metadata");
    assert!(
        real_meta.file_type().is_dir(),
        "real-sub should be a real directory"
    );
    assert!(
        !real_meta.file_type().is_symlink(),
        "real-sub should not be a symlink"
    );
    assert_eq!(
        fs::read(dest_root.join("real-sub/r.txt")).expect("read real file"),
        b"real-content"
    );

    let link_meta = fs::symlink_metadata(dest_root.join("link-sub")).expect("link-sub metadata");
    assert!(
        link_meta.file_type().is_symlink(),
        "link-sub should remain a symlink with -K"
    );
    // File should be placed through the symlink into the real target
    assert_eq!(
        fs::read(link_target.join("l.txt")).expect("read link file"),
        b"link-content"
    );
}

#[cfg(unix)]
#[test]
fn keep_dirlinks_does_not_apply_when_source_sends_file_over_symlink_to_dir() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(&source_root).expect("create source root");
    // Source has "item" as a regular file
    fs::write(source_root.join("item"), b"file-content").expect("write source file");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Destination has "item" as a symlink to a real directory
    let real_dir = temp.path().join("real-item-dir");
    fs::create_dir(&real_dir).expect("create real item dir");
    fs::write(real_dir.join("inside.txt"), b"inside").expect("write inside");
    symlink(&real_dir, dest_root.join("item")).expect("create symlink item -> dir");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // With -K the source sends a file where dest has a symlink-to-dir.
    // -K only applies at the directory-copy level (check_destination_state).
    // The file copy path uses symlink_metadata which sees a symlink (not a dir),
    // so it simply overwrites the symlink with the regular file content.
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().keep_dirlinks(true),
        )
        .expect("file copy over symlink-to-dir succeeds because -K does not affect file copies");

    assert_eq!(summary.files_copied(), 1);

    let meta = fs::symlink_metadata(dest_root.join("item")).expect("item metadata");
    assert!(
        meta.file_type().is_file(),
        "symlink should be replaced by regular file"
    );
    assert!(
        !meta.file_type().is_symlink(),
        "should no longer be a symlink"
    );
    assert_eq!(
        fs::read(dest_root.join("item")).expect("read item"),
        b"file-content"
    );

    assert!(
        real_dir.join("inside.txt").exists(),
        "target contents should be preserved"
    );
}

/// Regression test for upstream rsync 3.4.3 fix: `-K` (copy-dirlinks) must not
/// cause "failed verification -- update discarded" errors when the receiver
/// writes through a directory symlink during a delta transfer.
///
/// Scenario:
/// 1. Source tree has `subdir/file.bin` (a regular directory).
/// 2. Destination has `subdir` as a symlink to a real directory (the `-K` pattern).
/// 3. An initial sync with `-K` populates the file through the symlink.
/// 4. The source file is modified slightly, triggering a delta (not whole-file) transfer.
/// 5. The second sync with `-K` must succeed - the receiver sandbox (RESOLVE_BENEATH)
///    must resolve the path through the directory symlink correctly for verification.
///
/// The symlink target is **relative and in-tree**, which is the shape upstream
/// serves: `ds_descend` follows a relative target and refuses an absolute one.
/// An out-of-tree target is the refusal case, pinned by
/// [`keep_dirlinks_refuses_a_destination_symlink_pointing_outside_the_tree`];
/// the two together are the discriminating pair, since a fixture that merely
/// failed to transfer anything would satisfy the refusal test alone.
///
/// upstream: `syscall.c:3576` `ds_descend()` - measured against the
/// real 3.5.0 binary: this shape exits 0 and updates through the link.
#[cfg(unix)]
#[test]
fn keep_dirlinks_delta_transfer_through_symlink_succeeds() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Relative, in-tree target: the shape upstream's confined walk follows.
    let real_target = dest_root.join("real-target");
    fs::create_dir_all(&real_target).expect("create real target");
    symlink("real-target", dest_root.join("subdir")).expect("create symlink subdir");

    // Write a file large enough to exercise the delta algorithm (>= 2 blocks).
    // The file has a prefix that stays constant and a suffix that changes,
    // forcing the delta engine to emit both COPY and DATA tokens.
    let block_size = 700;
    let prefix = vec![b'A'; block_size];
    let initial_suffix = vec![b'B'; block_size];

    let mut initial_content = Vec::with_capacity(block_size * 2);
    initial_content.extend_from_slice(&prefix);
    initial_content.extend_from_slice(&initial_suffix);

    let source_file = source_root.join("subdir/file.bin");
    fs::write(&source_file, &initial_content).expect("write source file");

    // Step 1: initial sync with -K to establish the baseline through the symlink
    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand.clone(), dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    )
    .expect("initial sync with -K succeeds");

    // Verify the file landed through the symlink into the real target
    let dest_file = real_target.join("file.bin");
    assert_eq!(
        fs::read(&dest_file).expect("read initial file"),
        initial_content,
        "initial file should match source content"
    );

    // Step 2: modify the source file - change the suffix to trigger a delta transfer
    let modified_suffix = vec![b'C'; block_size];
    let mut modified_content = Vec::with_capacity(block_size * 2);
    modified_content.extend_from_slice(&prefix);
    modified_content.extend_from_slice(&modified_suffix);

    fs::write(&source_file, &modified_content).expect("write modified source file");
    set_file_mtime(&source_file, FileTime::from_unix_time(2_000_000, 0)).expect("set source mtime");

    // Backdate the destination file so quick-check does not skip it
    set_file_mtime(&dest_file, FileTime::from_unix_time(1_000_000, 0)).expect("set dest mtime");

    // Step 3: second sync with -K and whole_file(false) to force a delta transfer.
    // This is the critical path - the receiver must resolve the temp file and
    // final rename through the directory symlink without verification failure.
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .keep_dirlinks(true)
                .whole_file(false),
        )
        .expect("delta sync with -K through directory symlink must succeed");

    // Verify the delta transfer actually occurred (not a whole-file copy)
    assert_eq!(summary.files_copied(), 1, "one file should be transferred");
    assert!(
        summary.matched_bytes() > 0,
        "delta transfer should have matched bytes from the unchanged prefix"
    );

    // Verify the file was updated correctly through the symlink
    assert_eq!(
        fs::read(&dest_file).expect("read updated file"),
        modified_content,
        "file through symlink should match modified source"
    );

    let subdir_meta = fs::symlink_metadata(dest_root.join("subdir")).expect("subdir metadata");
    assert!(
        subdir_meta.file_type().is_symlink(),
        "subdir should remain a symlink after delta transfer with -K"
    );
}

/// `-K` must **not** publish through a destination directory symlink whose
/// target is absolute and outside the transfer tree.
///
/// This is the sibling of
/// [`keep_dirlinks_delta_transfer_through_symlink_succeeds`]: the two fixtures
/// differ only in the symlink's target, and upstream 3.5.1 answers them
/// differently. `ds_descend` follows a relative in-tree target and refuses an
/// absolute one with `ELOOP`, so `-K` does not license an escape - it only
/// licenses treating an in-tree symlinked directory as a directory.
///
/// Measured directly against the real `rsync 3.5.1` binary on both macOS and
/// Linux: this shape exits 23 with "Too many levels of symbolic links" and
/// leaves the out-of-tree target byte-for-byte untouched.
///
/// upstream: `syscall.c:3568` `ds_descend()` - "absolute target:
/// refuse".
#[cfg(unix)]
#[test]
fn keep_dirlinks_refuses_a_destination_symlink_pointing_outside_the_tree() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // Absolute target OUTSIDE dest_root - the escape upstream refuses.
    let outside = temp.path().join("outside-target");
    fs::create_dir_all(&outside).expect("create outside target");
    symlink(&outside, dest_root.join("subdir")).expect("create escaping symlink");

    let source_file = source_root.join("subdir/file.bin");
    fs::write(&source_file, b"payload-from-source").expect("write source file");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    );

    assert!(
        result.is_err(),
        "-K must not publish through an out-of-tree destination symlink"
    );
    assert!(
        !outside.join("file.bin").exists(),
        "the payload escaped the destination tree into {}",
        outside.display()
    );
}

/// A refused `-K` commit must leave the out-of-tree target **intact**.
///
/// The refusal is a security decision, not a licence to destroy: upstream
/// 3.5.1 refuses this shape without touching the file (measured - the target
/// survives byte-for-byte at exit 23). An implementation that cleared the
/// destination before discovering the escape would turn a refusal into data
/// loss, which is strictly worse than the escape it prevents.
#[cfg(unix)]
#[test]
fn a_refused_keep_dirlinks_commit_does_not_destroy_the_existing_target() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("source");
    fs::create_dir_all(source_root.join("subdir")).expect("create source subdir");
    fs::write(source_root.join("subdir/file.bin"), b"incoming").expect("write source");

    let dest_root = temp.path().join("dest");
    fs::create_dir_all(&dest_root).expect("create dest root");

    // The out-of-tree target already holds a file under the same name.
    let outside = temp.path().join("outside-target");
    fs::create_dir_all(&outside).expect("create outside target");
    let victim = outside.join("file.bin");
    fs::write(&victim, b"pre-existing payload").expect("write victim");
    symlink(&outside, dest_root.join("subdir")).expect("create escaping symlink");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true),
    );

    assert!(result.is_err(), "the escaping commit must be refused");
    assert_eq!(
        fs::read(&victim).expect("the refused commit must not delete the existing target"),
        b"pre-existing payload",
        "a refused commit must leave the target byte-for-byte unchanged"
    );
}

/// `-K --delete` must not delete anything beyond a destination dirlink whose
/// relative target climbs out of the tree.
///
/// `-K` follows the link only to decide that `a` is a directory. Every name
/// below it - the delete pass's unlink, a file's stat, a subdirectory's mkdir -
/// resolves its parent through the secure walk, which refuses the `..` above
/// the destination with `ELOOP`. rsync 3.5.2 prints
/// `delete_file: unlink(a/extra) failed`, `failed to stat "dst/a/top"` and
/// `mkdir "dst/a/b" failed`, all `ELOOP`, and leaves `outside` untouched.
///
/// upstream: `syscall.c:1250-1289` `do_unlink_at()`,
/// `syscall.c:2743` `do_xstat_at()`, `syscall.c:2610` `do_mkdir_at()` - each
/// takes its parent from `secure_relative_dirfd()` on a receiver.
#[cfg(unix)]
#[test]
fn keep_dirlinks_delete_leaves_files_beyond_an_escaping_dirlink_alone() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("src");
    fs::create_dir_all(source_root.join("a/b")).expect("create source a/b");
    fs::write(source_root.join("a/b/keep"), b"keep").expect("write keep");
    fs::write(source_root.join("a/top"), b"top").expect("write top");

    let outside = temp.path().join("outside");
    fs::create_dir_all(outside.join("b")).expect("create outside/b");
    fs::write(outside.join("extra"), b"x").expect("write extra");
    fs::write(outside.join("b/doomed"), b"x").expect("write doomed");

    let dest_root = temp.path().join("dst");
    fs::create_dir_all(&dest_root).expect("create dst");
    symlink("../outside", dest_root.join("a")).expect("create escaping dirlink");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true).delete(true),
    );

    assert!(
        result.is_err(),
        "the refusals end the run with a partial-transfer error"
    );
    assert!(
        outside.join("extra").exists(),
        "--delete removed a file outside the destination"
    );
    assert!(
        outside.join("b/doomed").exists(),
        "--delete recursed into a directory outside the destination"
    );
    assert!(
        !outside.join("top").exists(),
        "a file was written outside the destination"
    );
    assert!(
        !outside.join("b/keep").exists(),
        "a file was written outside the destination"
    );
}

/// A `-K` dirlink that `--delete` leaves dangling is replaced by a directory.
///
/// The root's delete pass removes `real` (absent from the source) before `a`
/// is reached, so `a -> real` no longer resolves. rsync 3.5.2's `link_stat()`
/// keeps the `lstat` when the follow fails, so `a` is a non-directory to be
/// replaced and the copy completes at exit 0.
///
/// upstream: `flist.c:533-545` `link_stat()`.
#[cfg(unix)]
#[test]
fn keep_dirlinks_replaces_a_dirlink_left_dangling_by_delete() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("tempdir");
    let source_root = temp.path().join("src");
    fs::create_dir_all(source_root.join("a/b")).expect("create source a/b");
    fs::write(source_root.join("a/b/keep"), b"keep").expect("write keep");

    let dest_root = temp.path().join("dst");
    fs::create_dir_all(dest_root.join("real/b")).expect("create dst/real/b");
    fs::write(dest_root.join("real/b/doomed"), b"x").expect("write doomed");
    symlink("real", dest_root.join("a")).expect("create in-tree dirlink");

    let mut source_operand = source_root.into_os_string();
    source_operand.push(std::path::MAIN_SEPARATOR.to_string());
    let operands = vec![source_operand, dest_root.clone().into_os_string()];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default().keep_dirlinks(true).delete(true),
    )
    .expect("the dangling dirlink is replaced and the copy completes");

    let a = fs::symlink_metadata(dest_root.join("a")).expect("dst/a metadata");
    assert!(
        a.file_type().is_dir(),
        "dst/a should now be a real directory"
    );
    assert_eq!(
        fs::read(dest_root.join("a/b/keep")).expect("read keep"),
        b"keep"
    );
    assert!(
        !dest_root.join("real").exists(),
        "real is extraneous and deleted"
    );
}

/// The attributes of a copied file belong to the file that was written. When
/// its directory is moved away right after the file got its name and a symlink
/// takes its place, the file in the moved directory still gets its mode and
/// time, and the file of the same name behind the symlink keeps its own.
#[cfg(target_os = "linux")]
#[test]
fn a_symlink_swapped_in_after_the_rename_does_not_redirect_the_attributes() {
    // The second time is the source's: a comparison that looks at the outside
    // file would then find the time already right and not set it.
    for outside_time in [980_000_000, 1_286_000_000] {
        swap_after_the_rename(outside_time);
    }
}

#[cfg(target_os = "linux")]
fn swap_after_the_rename(outside_time: i64) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempdir().expect("tempdir");
    let at = |name: &str| temp.path().join(name);
    let set_mode = |name: &str, mode: u32| {
        fs::set_permissions(at(name), fs::Permissions::from_mode(mode)).expect("chmod");
    };
    let state = |name: &str| {
        let metadata = fs::symlink_metadata(at(name)).expect("stat");
        let time = ::test_support::file_times::mtime_of(&metadata).unix_seconds();
        (metadata.permissions().mode() & 0o7777, time)
    };
    for dir in ["src/sub", "dst/sub", "out"] {
        fs::create_dir_all(at(dir)).expect("create dir");
    }
    fs::write(at("src/sub/e"), b"new content").expect("write source");
    fs::write(at("dst/sub/e"), b"old").expect("write destination");
    fs::write(at("out/e"), b"private").expect("write outside file");
    // The kept mode differs from the one of a new temp file and from out/e.
    set_mode("src/sub/e", 0o666);
    set_mode("dst/sub/e", 0o640);
    set_mode("out/e", 0o600);
    let time = |seconds| FileTime::from_unix_time(seconds, 0);
    set_file_mtime(at("src/sub/e"), time(1_286_000_000)).expect("source time");
    set_file_mtime(at("dst/sub/e"), time(1_000_000_000)).expect("destination time");
    set_file_mtime(at("out/e"), time(outside_time)).expect("outside time");

    let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = std::rc::Rc::clone(&swapped);
    let (sub, moved, out) = (at("dst/sub"), at("moved"), at("out"));
    super::overrides::set_after_commit_hook(move |path| {
        assert_eq!(path, sub.join("e"), "another file was committed");
        fs::rename(&sub, &moved).expect("move the directory");
        symlink(&out, &sub).expect("plant the symlink");
        seen.set(true);
    });
    let mut source_operand = at("src").into_os_string();
    source_operand.push("/");
    let plan =
        LocalCopyPlan::from_operands(&[source_operand, at("dst").into_os_string()]).expect("plan");
    let result = plan.execute_with_options(
        LocalCopyExecution::Apply,
        LocalCopyOptions::default()
            .recursive(true)
            .times(true)
            .keep_dirlinks(true),
    );

    assert!(
        swapped.get(),
        "the file was not committed through the guard"
    );
    assert_eq!(fs::read(at("moved/e")).expect("read"), b"new content");
    assert_eq!(state("moved/e"), (0o640, 1_286_000_000), "written file");
    assert_eq!(fs::read(at("out/e")).expect("read"), b"private");
    assert_eq!(state("out/e"), (0o600, outside_time), "outside file");
    // rsync 3.5.2 exits 0 here as well.
    result.expect("the run succeeds");
}
