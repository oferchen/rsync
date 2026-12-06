// Comprehensive tests for owner and group preservation.
//
// These tests cover the --owner and --group flags which control whether
// source file ownership is preserved when copying files. The tests verify:
//
// 1. Basic owner preservation with --owner flag
// 2. Basic group preservation with --group flag
// 3. Combined owner and group preservation
// 4. Non-root behavior and limitations
// 5. Edge cases and interactions with other options
//
// Note: Most ownership tests require root privileges to actually change
// file ownership. Tests that require root will skip when not running as root.

#[cfg(unix)]
#[test]
fn owner_flag_preserves_source_uid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"owner test content").expect("write source");

    let test_uid = 1234;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        None,
        AtFlags::empty(),
    )
    .expect("set source uid");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(
        metadata.uid(),
        test_uid,
        "destination should have source UID"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_flag_disabled_does_not_preserve_uid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"no owner test").expect("write source");

    let test_uid = 5678;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        None,
        AtFlags::empty(),
    )
    .expect("set source uid");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(false),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    // Without owner flag, destination should have current user's UID (root = 0)
    assert_ne!(
        metadata.uid(),
        test_uid,
        "destination should not preserve source UID"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_flag_with_root_uid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"root owner test").expect("write source");

    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(0)),
        None,
        AtFlags::empty(),
    )
    .expect("set source to root");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), 0, "destination should be owned by root");
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn group_flag_preserves_source_gid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"group test content").expect("write source");

    let test_gid = 4321;
    chownat(
        rustix::fs::CWD,
        &source,
        None,
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set source gid");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(
        metadata.gid(),
        test_gid,
        "destination should have source GID"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn group_flag_disabled_does_not_preserve_gid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"no group test").expect("write source");

    let test_gid = 8765;
    chownat(
        rustix::fs::CWD,
        &source,
        None,
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set source gid");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().group(false),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_ne!(
        metadata.gid(),
        test_gid,
        "destination should not preserve source GID"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn group_flag_with_root_gid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"root group test").expect("write source");

    chownat(
        rustix::fs::CWD,
        &source,
        None,
        Some(unix_ids::gid(0)),
        AtFlags::empty(),
    )
    .expect("set source to root group");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.gid(), 0, "destination should belong to root group");
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_and_group_flags_preserve_both() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"combined ownership test").expect("write source");

    let test_uid = 1111;
    let test_gid = 2222;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set source ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true).group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(
        metadata.uid(),
        test_uid,
        "destination should have source UID"
    );
    assert_eq!(
        metadata.gid(),
        test_gid,
        "destination should have source GID"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_only_preserves_uid_but_not_gid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"owner only test").expect("write source");

    let test_uid = 3333;
    let test_gid = 4444;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set source ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true).group(false),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), test_uid, "UID should be preserved");
    // GID is not preserved because group(false), so it will be the default
    assert_ne!(metadata.gid(), test_gid, "GID should not be preserved");
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn group_only_preserves_gid_but_not_uid() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"group only test").expect("write source");

    let test_uid = 5555;
    let test_gid = 6666;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set source ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(false).group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    // UID is not preserved because owner(false)
    assert_ne!(metadata.uid(), test_uid, "UID should not be preserved");
    assert_eq!(metadata.gid(), test_gid, "GID should be preserved");
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_and_group_preserved_on_directory() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source_dir");
    let dest_dir = temp.path().join("dest_dir");
    fs::create_dir(&source_dir).expect("create source dir");

    let test_uid = 7777;
    let test_gid = 8888;
    chownat(
        rustix::fs::CWD,
        &source_dir,
        Some(unix_ids::uid(test_uid)),
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set directory ownership");

    let operands = vec![
        source_dir.into_os_string(),
        dest_dir.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .owner(true)
                .group(true)
                .dirs(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(dest_dir.join("source_dir")).expect("dest metadata");
    assert!(metadata.is_dir());
    assert_eq!(metadata.uid(), test_uid);
    assert_eq!(metadata.gid(), test_gid);
    assert!(summary.directories_created() >= 1);
}

#[cfg(unix)]
#[test]
fn owner_preserved_recursively_in_directory_tree() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    let dest_dir = temp.path().join("dest");
    fs::create_dir_all(&source_dir).expect("create source dir");

    let file1 = source_dir.join("file1.txt");
    let subdir = source_dir.join("subdir");
    fs::create_dir(&subdir).expect("create subdir");
    let file2 = subdir.join("file2.txt");
    fs::write(&file1, b"file1").expect("write file1");
    fs::write(&file2, b"file2").expect("write file2");

    let test_uid = 9000;
    let test_gid = 9001;
    for path in [&source_dir, &file1, &subdir, &file2] {
        chownat(
            rustix::fs::CWD,
            path,
            Some(unix_ids::uid(test_uid)),
            Some(unix_ids::gid(test_gid)),
            AtFlags::empty(),
        )
        .expect("set ownership");
    }

    let operands = vec![
        source_dir.into_os_string(),
        dest_dir.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .owner(true)
                .group(true)
                .recursive(true),
        )
        .expect("copy succeeds");

    let dest_file1 = dest_dir.join("source").join("file1.txt");
    let dest_subdir = dest_dir.join("source").join("subdir");
    let dest_file2 = dest_subdir.join("file2.txt");

    assert_eq!(
        fs::metadata(dest_dir.join("source")).expect("dir").uid(),
        test_uid
    );
    assert_eq!(
        fs::metadata(dest_dir.join("source")).expect("dir").gid(),
        test_gid
    );
    assert_eq!(fs::metadata(&dest_file1).expect("file1").uid(), test_uid);
    assert_eq!(fs::metadata(&dest_file1).expect("file1").gid(), test_gid);
    assert_eq!(fs::metadata(&dest_subdir).expect("subdir").uid(), test_uid);
    assert_eq!(fs::metadata(&dest_subdir).expect("subdir").gid(), test_gid);
    assert_eq!(fs::metadata(&dest_file2).expect("file2").uid(), test_uid);
    assert_eq!(fs::metadata(&dest_file2).expect("file2").gid(), test_gid);
    assert!(summary.files_copied() >= 2);
}

#[cfg(unix)]
#[test]
fn owner_and_group_preserved_on_symlink() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::{MetadataExt, symlink};

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    fs::create_dir(&source_dir).expect("create source dir");

    let target_file = source_dir.join("target.txt");
    fs::write(&target_file, b"target content").expect("write target");

    let symlink_path = source_dir.join("link");
    symlink("target.txt", &symlink_path).expect("create symlink");

    let test_uid = 11111;
    let test_gid = 22222;
    chownat(
        rustix::fs::CWD,
        &symlink_path,
        Some(unix_ids::uid(test_uid)),
        Some(unix_ids::gid(test_gid)),
        AtFlags::SYMLINK_NOFOLLOW,
    )
    .expect("set symlink ownership");

    let dest_dir = temp.path().join("dest");
    let operands = vec![
        source_dir.into_os_string(),
        dest_dir.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .owner(true)
                .group(true)
                .links(true)
                .recursive(true),
        )
        .expect("copy succeeds");

    let dest_link = dest_dir.join("source").join("link");
    let metadata = fs::symlink_metadata(&dest_link).expect("symlink metadata");
    assert!(metadata.is_symlink());
    assert_eq!(metadata.uid(), test_uid);
    assert_eq!(metadata.gid(), test_gid);
    assert!(summary.symlinks_copied() >= 1);
}

// upstream's `change_uid = am_root && ...` gate (rsync.c:655) applies
// to explicit `--chown`/`--usermap` overrides exactly as to `-o`/`-a` preserve.
// A non-root process that cannot set the target uid skips the chown and
// finishes the transfer - it does not surface the kernel's EPERM as fatal.
#[cfg(unix)]
#[test]
fn non_root_owner_override_to_different_user_is_skipped_not_fatal() {
    use std::os::unix::fs::MetadataExt;

    // Only run this test when NOT root
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"non-root test").expect("write source");

    let current_uid = fs::metadata(&source).expect("metadata").uid();
    // uid 0 (root) is always present and always unreachable for a non-root
    // caller, so the gate must skip the chown regardless of platform.
    let different_uid = 0;

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().with_owner_override(Some(different_uid)),
        )
        .expect("a non-root --chown to an unreachable uid must be skipped, not fatal");

    assert_eq!(summary.files_copied(), 1);
    let dest_uid = fs::metadata(&destination).expect("dest metadata").uid();
    assert_ne!(
        dest_uid, different_uid,
        "the unreachable uid must never be applied - the chown must be skipped"
    );
    assert_eq!(
        dest_uid, current_uid,
        "ownership must be unchanged when the chown was skipped for lack of privilege"
    );
}

// upstream's `FLAG_SKIP_GROUP` gate (uidlist.c:284) drops a non-member
// group before `do_lchown`, whether the gid came from `-g`/`-a` preserve or an
// explicit `--chown`/`--groupmap` override.
#[cfg(unix)]
#[test]
fn non_root_group_override_to_non_member_is_skipped_not_fatal() {
    use std::os::unix::fs::MetadataExt;

    // Only run this test when NOT root
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    // Pick a gid the process is provably not a member of. A hardcoded
    // "unlikely" gid is not robust on macOS/BSD, where the default group set
    // and getgroups membership differ from Linux; probe the real group list
    // via rustix (portable, no unsafe).
    let mut member_gids: Vec<u32> = rustix::process::getgroups()
        .expect("getgroups")
        .into_iter()
        .map(rustix::fs::Gid::as_raw)
        .collect();
    member_gids.push(rustix::process::getegid().as_raw());
    let foreign_gid = (1u32..=1_000_000)
        .find(|candidate| !member_gids.contains(candidate))
        .expect("must find a gid outside the process's groups");

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"non-root group test").expect("write source");

    let original_gid = fs::metadata(&source).expect("metadata").gid();

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().with_group_override(Some(foreign_gid)),
        )
        .expect("a non-root chgrp to a non-member group must be skipped, not fatal");

    assert_eq!(summary.files_copied(), 1);
    let dest_gid = fs::metadata(&destination).expect("dest metadata").gid();
    assert_ne!(
        dest_gid, foreign_gid,
        "the non-member group must never be applied - the chgrp must be skipped"
    );
    assert_eq!(
        dest_gid, original_gid,
        "group must be unchanged when the chgrp was skipped for lack of privilege"
    );
}

#[cfg(unix)]
#[test]
fn non_root_can_preserve_own_uid() {
    use std::os::unix::fs::MetadataExt;

    // Only run this test when NOT root
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"own uid test").expect("write source");

    let current_uid = rustix::process::geteuid().as_raw();

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Preserving ownership when source is owned by current user should succeed
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), current_uid);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn non_root_can_preserve_own_gid() {
    use std::os::unix::fs::MetadataExt;

    // Only run this test when NOT root
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"own gid test").expect("write source");

    let current_gid = rustix::process::getegid().as_raw();

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Preserving group when source belongs to current group should succeed
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.gid(), current_gid);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_with_permissions_and_times() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"all metadata test").expect("write source");

    let test_uid = 12000;
    let test_gid = 13000;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set ownership");

    fs::set_permissions(&source, PermissionsExt::from_mode(0o640)).expect("set perms");
    let mtime = FileTime::from_unix_time(1_700_000_000, 123_000_000);
    let atime = FileTime::from_unix_time(1_700_000_100, 456_000_000);
    set_file_times(&source, atime, mtime).expect("set times");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .owner(true)
                .group(true)
                .permissions(true)
                .times(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), test_uid);
    assert_eq!(metadata.gid(), test_gid);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
    let dest_mtime = ::test_support::file_times::mtime_of(&metadata);
    assert_eq!(dest_mtime, mtime);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_with_archive_options() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    let dest_dir = temp.path().join("dest");
    fs::create_dir(&source_dir).expect("create source dir");

    let file_path = source_dir.join("file.txt");
    fs::write(&file_path, b"archive mode test").expect("write file");

    let test_uid = 14000;
    let test_gid = 15000;
    for path in [&source_dir, &file_path] {
        chownat(
            rustix::fs::CWD,
            path,
            Some(unix_ids::uid(test_uid)),
            Some(unix_ids::gid(test_gid)),
            AtFlags::empty(),
        )
        .expect("set ownership");
        fs::set_permissions(path, PermissionsExt::from_mode(0o755)).expect("set perms");
    }

    let operands = vec![
        source_dir.into_os_string(),
        dest_dir.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Archive mode typically enables: recursive, links, permissions, times, owner, group
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .recursive(true)
                .links(true)
                .permissions(true)
                .times(true)
                .owner(true)
                .group(true),
        )
        .expect("copy succeeds");

    let dest_file = dest_dir.join("source").join("file.txt");
    let metadata = fs::metadata(&dest_file).expect("dest metadata");
    assert_eq!(metadata.uid(), test_uid);
    assert_eq!(metadata.gid(), test_gid);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o755);
    assert!(summary.files_copied() >= 1);
}

#[cfg(unix)]
#[test]
fn owner_preserved_with_existing_destination() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"new content").expect("write source");
    fs::write(&destination, b"old content").expect("write dest");
    // Backdate dest so quick-check (same size + mtime) does not skip the file
    let one_hour_ago = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    );
    ::test_support::file_times::set_file_mtime(&destination, one_hour_ago)
        .expect("backdate dest mtime");

    let source_uid = 16000;
    let dest_uid = 17000;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(source_uid)),
        None,
        AtFlags::empty(),
    )
    .expect("set source ownership");
    chownat(
        rustix::fs::CWD,
        &destination,
        Some(unix_ids::uid(dest_uid)),
        None,
        AtFlags::empty(),
    )
    .expect("set dest ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(
        metadata.uid(),
        source_uid,
        "destination should have source UID, not original dest UID"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_and_group_with_different_ids_on_source_and_dest() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"different ids test").expect("write source");
    fs::write(&destination, b"existing content").expect("write dest");

    let source_uid = 18000;
    let source_gid = 18001;
    let dest_uid = 19000;
    let dest_gid = 19001;

    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(source_uid)),
        Some(unix_ids::gid(source_gid)),
        AtFlags::empty(),
    )
    .expect("set source ownership");
    chownat(
        rustix::fs::CWD,
        &destination,
        Some(unix_ids::uid(dest_uid)),
        Some(unix_ids::gid(dest_gid)),
        AtFlags::empty(),
    )
    .expect("set dest ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true).group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), source_uid);
    assert_eq!(metadata.gid(), source_gid);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn owner_preserved_on_multiple_files() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source_dir = temp.path().join("source");
    let dest_dir = temp.path().join("dest");
    fs::create_dir(&source_dir).expect("create source dir");
    fs::create_dir(&dest_dir).expect("create dest dir");

    let file1 = source_dir.join("file1.txt");
    let file2 = source_dir.join("file2.txt");
    let file3 = source_dir.join("file3.txt");
    fs::write(&file1, b"content1").expect("write file1");
    fs::write(&file2, b"content2").expect("write file2");
    fs::write(&file3, b"content3").expect("write file3");

    let uid1 = 20001;
    let uid2 = 20002;
    let uid3 = 20003;

    chownat(
        rustix::fs::CWD,
        &file1,
        Some(unix_ids::uid(uid1)),
        None,
        AtFlags::empty(),
    )
    .expect("set file1 owner");
    chownat(
        rustix::fs::CWD,
        &file2,
        Some(unix_ids::uid(uid2)),
        None,
        AtFlags::empty(),
    )
    .expect("set file2 owner");
    chownat(
        rustix::fs::CWD,
        &file3,
        Some(unix_ids::uid(uid3)),
        None,
        AtFlags::empty(),
    )
    .expect("set file3 owner");

    let operands = vec![
        source_dir.into_os_string(),
        dest_dir.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true).recursive(true),
        )
        .expect("copy succeeds");

    let dest_file1 = dest_dir.join("source").join("file1.txt");
    let dest_file2 = dest_dir.join("source").join("file2.txt");
    let dest_file3 = dest_dir.join("source").join("file3.txt");

    assert_eq!(fs::metadata(&dest_file1).expect("m1").uid(), uid1);
    assert_eq!(fs::metadata(&dest_file2).expect("m2").uid(), uid2);
    assert_eq!(fs::metadata(&dest_file3).expect("m3").uid(), uid3);
    assert_eq!(summary.files_copied(), 3);
}

#[cfg(unix)]
#[test]
fn ownership_default_behavior_without_flags() {
    use std::os::unix::fs::MetadataExt;

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"default behavior test").expect("write source");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan.execute().expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    // By default, the file should be owned by the current user/group
    let current_uid = rustix::process::geteuid().as_raw();
    let current_gid = rustix::process::getegid().as_raw();
    assert_eq!(metadata.uid(), current_uid);
    assert_eq!(metadata.gid(), current_gid);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn ownership_preserved_with_zero_ids() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"root ownership test").expect("write source");

    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(0)),
        Some(unix_ids::gid(0)),
        AtFlags::empty(),
    )
    .expect("set root ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true).group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), 0);
    assert_eq!(metadata.gid(), 0);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn ownership_preserved_with_high_ids() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"high ids test").expect("write source");

    // Use high UID/GID values (near u32 max but reasonable)
    let high_uid = 65534; // commonly 'nobody'
    let high_gid = 65534; // commonly 'nogroup'
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(high_uid)),
        Some(unix_ids::gid(high_gid)),
        AtFlags::empty(),
    )
    .expect("set high ownership");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default().owner(true).group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    assert_eq!(metadata.uid(), high_uid);
    assert_eq!(metadata.gid(), high_gid);
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn no_owner_overrides_archive_mode_owner() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"no-owner test").expect("write source");

    let test_uid = 21000;
    chownat(
        rustix::fs::CWD,
        &source,
        Some(unix_ids::uid(test_uid)),
        None,
        AtFlags::empty(),
    )
    .expect("set source owner");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Simulate archive mode (-a) but with --no-owner
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .recursive(true)
                .links(true)
                .permissions(true)
                .times(true)
                .owner(false)
                .group(true),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    // Owner should NOT be preserved due to --no-owner
    assert_ne!(
        metadata.uid(),
        test_uid,
        "owner should not be preserved with --no-owner"
    );
    assert_eq!(summary.files_copied(), 1);
}

#[cfg(unix)]
#[test]
fn no_group_overrides_archive_mode_group() {
    use rustix::fs::{AtFlags, chownat};
    use std::os::unix::fs::MetadataExt;

    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = tempdir().expect("tempdir");
    let source = temp.path().join("source.txt");
    let destination = temp.path().join("dest.txt");
    fs::write(&source, b"no-group test").expect("write source");

    let test_gid = 22000;
    chownat(
        rustix::fs::CWD,
        &source,
        None,
        Some(unix_ids::gid(test_gid)),
        AtFlags::empty(),
    )
    .expect("set source group");

    let operands = vec![
        source.into_os_string(),
        destination.clone().into_os_string(),
    ];
    let plan = LocalCopyPlan::from_operands(&operands).expect("plan");

    // Simulate archive mode (-a) but with --no-group
    let summary = plan
        .execute_with_options(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .recursive(true)
                .links(true)
                .permissions(true)
                .times(true)
                .owner(true)
                .group(false),
        )
        .expect("copy succeeds");

    let metadata = fs::metadata(&destination).expect("dest metadata");
    // Group should NOT be preserved due to --no-group
    assert_ne!(
        metadata.gid(),
        test_gid,
        "group should not be preserved with --no-group"
    );
    assert_eq!(summary.files_copied(), 1);
}
