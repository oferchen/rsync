use super::*;
#[cfg(unix)]
use crate::id_lookup::{map_gid, map_uid};
use filetime::FileTime;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::path::Path;
use test_support::file_times::set_file_times;

#[cfg(unix)]
fn current_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path).expect("metadata").permissions().mode()
}

#[test]
fn file_permissions_and_times_are_preserved() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source.txt");
    let dest = temp.path().join("dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&source, PermissionsExt::from_mode(0o640)).expect("set source perms");
    }

    let atime = FileTime::from_unix_time(1_700_000_000, 111_000_000);
    let mtime = FileTime::from_unix_time(1_700_000_100, 222_000_000);
    set_file_times(&source, atime, mtime).expect("set source times");

    let metadata = fs::metadata(&source).expect("metadata");
    apply_file_metadata(&dest, &metadata).expect("apply file metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_atime = test_support::file_times::atime_of(&dest_meta);
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    // upstream: rsync.c:751-752 - without --atimes the destination access time
    // is left unchanged (ATTRS_SKIP_ATIME); it must NOT be clobbered with the
    // source atime. The default options preserve times but not atimes.
    assert_ne!(
        dest_atime, atime,
        "atime must not be written to the source value without --atimes"
    );
    assert_eq!(dest_mtime, mtime);

    #[cfg(unix)]
    {
        assert_eq!(current_mode(&dest) & 0o777, 0o640);
    }
}

#[cfg(unix)]
#[test]
fn file_ownership_is_preserved_when_requested() {
    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-owner.txt");
    let dest = temp.path().join("dest-owner.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let owner = 12_345;
    let group = 54_321;
    std::os::unix::fs::chown(&source, Some(owner), Some(group)).expect("assign ownership");

    let metadata = fs::metadata(&source).expect("metadata");
    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_owner(true)
            .preserve_group(true),
    )
    .expect("preserve metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(dest_meta.uid(), owner);
    assert_eq!(dest_meta.gid(), group);
}

#[cfg(unix)]
#[test]
fn file_permissions_respect_toggle() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-perms.txt");
    let dest = temp.path().join("dest-perms.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    fs::set_permissions(&source, PermissionsExt::from_mode(0o750)).expect("set source perms");
    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new().preserve_permissions(false),
    )
    .expect("apply metadata");

    let mode = current_mode(&dest) & 0o777;
    assert_ne!(mode, 0o750);
}

#[cfg(unix)]
#[test]
fn file_executability_can_be_preserved_without_other_bits() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-exec.txt");
    let dest = temp.path().join("dest-exec.txt");

    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    fs::set_permissions(&source, PermissionsExt::from_mode(0o751)).expect("set source perms");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o620)).expect("set dest perms");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_executability(true),
    )
    .expect("apply metadata");

    // upstream: rsync.c:477-485 - source has exec bits and dest has none,
    // so dest gets exec granted to whoever can already read: 0o620 has
    // owner-read so owner-exec is added, group has only write, other has
    // nothing. Result is 0o720, not 0o731 / 0o751.
    let mode = current_mode(&dest) & 0o777;
    assert_eq!(mode, 0o720);
}

#[cfg(unix)]
#[test]
fn file_executability_matches_upstream_dest_mode_fixture() {
    // upstream testsuite/executability.test (rsync 3.4.4) check_perms 3:
    // source mode 0o601, dest mode 0o604, expected 0o705 after `-E`.
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-2");
    let dest = temp.path().join("dest-2");

    fs::write(&source, b"#!/bin/sh\necho Program Two!\n").expect("write source");
    fs::write(&dest, b"#!/bin/sh\necho Program Two!\n").expect("write dest");

    fs::set_permissions(&source, PermissionsExt::from_mode(0o601)).expect("set source perms");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o604)).expect("set dest perms");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_executability(true)
            .preserve_times(false),
    )
    .expect("apply metadata");

    let mode = current_mode(&dest) & 0o777;
    assert_eq!(mode, 0o705, "expected 0o705 per upstream rsync.c:477-485");
}

#[test]
fn file_times_respect_toggle() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-times.txt");
    let dest = temp.path().join("dest-times.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let atime = FileTime::from_unix_time(1_700_050_000, 100_000_000);
    let mtime = FileTime::from_unix_time(1_700_060_000, 200_000_000);
    set_file_times(&source, atime, mtime).expect("set source times");
    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new().preserve_times(false),
    )
    .expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_ne!(dest_mtime, mtime);
}

#[test]
fn metadata_options_numeric_ids_toggle() {
    let opts = MetadataOptions::new().numeric_ids(true);
    assert!(opts.numeric_ids_enabled());
    assert!(!MetadataOptions::new().numeric_ids_enabled());
}

#[cfg(unix)]
#[test]
fn map_uid_round_trips_current_user_without_numeric_flag() {
    let uid = rustix::process::geteuid().as_raw();
    let mapped = map_uid(uid, false).expect("uid");
    assert_eq!(mapped, uid);
}

#[cfg(unix)]
#[test]
fn map_gid_round_trips_current_group_without_numeric_flag() {
    let gid = rustix::process::getegid().as_raw();
    let mapped = map_gid(gid, false).expect("gid");
    assert_eq!(mapped, gid);
}

#[test]
fn directory_permissions_and_times_are_preserved() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-dir");
    let dest = temp.path().join("dest-dir");
    fs::create_dir(&source).expect("create source dir");
    fs::create_dir(&dest).expect("create dest dir");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&source, PermissionsExt::from_mode(0o751)).expect("set source perms");
    }

    let atime = FileTime::from_unix_time(1_700_010_000, 0);
    let mtime = FileTime::from_unix_time(1_700_020_000, 333_000_000);
    set_file_times(&source, atime, mtime).expect("set source times");

    let metadata = fs::metadata(&source).expect("metadata");
    apply_directory_metadata(&dest, &metadata).expect("apply dir metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_atime = test_support::file_times::atime_of(&dest_meta);
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    // upstream: rsync.c:751-752 - `!atimes_ndx || S_ISDIR` always sets
    // ATTRS_SKIP_ATIME for directories, so a directory's access time is never
    // written (not even under --atimes).
    assert_ne!(
        dest_atime, atime,
        "directory atime must never be written (ATTRS_SKIP_ATIME for S_ISDIR)"
    );
    assert_eq!(dest_mtime, mtime);

    #[cfg(unix)]
    {
        assert_eq!(current_mode(&dest) & 0o777, 0o751);
    }
}

#[cfg(unix)]
#[test]
fn symlink_times_are_preserved_without_following_target() {
    use std::os::unix::fs::symlink;
    use test_support::file_times::set_symlink_file_times;

    let temp = test_support::create_tempdir();
    let target = temp.path().join("target.txt");
    fs::write(&target, b"data").expect("write target");

    let source_link = temp.path().join("source-link");
    let dest_link = temp.path().join("dest-link");
    symlink(&target, &source_link).expect("create source link");
    symlink(&target, &dest_link).expect("create dest link");

    let atime = FileTime::from_unix_time(1_700_030_000, 444_000_000);
    let mtime = FileTime::from_unix_time(1_700_040_000, 555_000_000);
    set_symlink_file_times(&source_link, atime, mtime).expect("set link times");

    let metadata = fs::symlink_metadata(&source_link).expect("metadata");
    apply_symlink_metadata(&dest_link, &metadata).expect("apply symlink metadata");

    let dest_meta = fs::symlink_metadata(&dest_link).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    // upstream: rsync.c:751-752 - without --atimes the symlink's access time is
    // left unchanged; only its mtime is written (via lutimes, without following
    // the target).
    assert_eq!(dest_mtime, mtime);

    let dest_target = fs::read_link(&dest_link).expect("read dest link");
    assert_eq!(dest_target, target);
}

#[cfg(unix)]
#[test]
fn symlink_metadata_with_options_no_times() {
    use std::os::unix::fs::symlink;

    let temp = test_support::create_tempdir();
    let target = temp.path().join("target.txt");
    fs::write(&target, b"data").expect("write target");

    let source_link = temp.path().join("source-link2");
    let dest_link = temp.path().join("dest-link2");
    symlink(&target, &source_link).expect("create source link");
    symlink(&target, &dest_link).expect("create dest link");

    let metadata = fs::symlink_metadata(&source_link).expect("metadata");

    apply_symlink_metadata_with_options(
        &dest_link,
        &metadata,
        &MetadataOptions::new().preserve_times(false),
    )
    .expect("apply symlink metadata");

    assert!(fs::symlink_metadata(&dest_link).is_ok());
}

#[cfg(unix)]
#[test]
fn directory_metadata_with_options_no_times() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-dir-notime");
    let dest = temp.path().join("dest-dir-notime");
    fs::create_dir(&source).expect("create source dir");
    fs::create_dir(&dest).expect("create dest dir");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_directory_metadata_with_options(
        &dest,
        &metadata,
        MetadataOptions::new().preserve_times(false),
        None,
    )
    .expect("apply dir metadata");

    assert!(fs::metadata(&dest).is_ok());
}

#[test]
fn file_metadata_with_all_options_disabled() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-noop.txt");
    let dest = temp.path().join("dest-noop.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_times(false)
            .preserve_permissions(false)
            .preserve_owner(false)
            .preserve_group(false),
    )
    .expect("apply metadata");

    assert!(fs::metadata(&dest).is_ok());
}

#[cfg(unix)]
#[test]
fn executability_not_applied_to_directory() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-exec-dir");
    let dest = temp.path().join("dest-exec-dir");
    fs::create_dir(&source).expect("create source dir");
    fs::create_dir(&dest).expect("create dest dir");

    fs::set_permissions(&source, PermissionsExt::from_mode(0o755)).expect("set source perms");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o700)).expect("set dest perms");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_executability(true)
            .preserve_times(false),
    )
    .expect("apply metadata");

    assert!(fs::metadata(&dest).is_ok());
}

#[cfg(unix)]
#[test]
fn executability_removed_when_source_not_executable() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-noexec.txt");
    let dest = temp.path().join("dest-noexec.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    fs::set_permissions(&source, PermissionsExt::from_mode(0o644)).expect("set source perms");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o755)).expect("set dest perms");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_permissions(false)
            .preserve_executability(true)
            .preserve_times(false),
    )
    .expect("apply metadata");

    let mode = current_mode(&dest) & 0o111;
    assert_eq!(mode, 0);
}

#[cfg(unix)]
#[test]
fn owner_override_takes_precedence() {
    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-override.txt");
    let dest = temp.path().join("dest-override.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_owner(true)
            .with_owner_override(Some(1000))
            .preserve_times(false),
    )
    .expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(dest_meta.uid(), 1000);
}

#[cfg(unix)]
#[test]
fn group_override_takes_precedence() {
    if rustix::process::geteuid().as_raw() != 0 {
        return;
    }

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-grp-override.txt");
    let dest = temp.path().join("dest-grp-override.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&source).expect("metadata");

    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_group(true)
            .with_group_override(Some(1000))
            .preserve_times(false),
    )
    .expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(dest_meta.gid(), 1000);
}

// GAP M8: upstream never distinguishes an explicit `--chown`/`--usermap`
// override from the `-o`/`-a` preserve path - both set `preserve_uid` and are
// gated by the same `change_uid = am_root && ...` check (rsync.c:667,
// options.c:706,2227,2267). A non-root process that cannot chown must have the
// attempt skipped, not surfaced as a fatal EPERM (exit code 23). Before this
// fix `owner_override`/`group_override` bypassed the gate and propagated the
// kernel's EPERM as a fatal `MetadataError`.
#[cfg(unix)]
#[test]
fn owner_override_non_root_chown_is_skipped_not_fatal() {
    if rustix::process::geteuid().is_root() {
        // Root behaviour is exercised by owner_override_takes_precedence above.
        return;
    }

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-nonroot-override.txt");
    let dest = temp.path().join("dest-nonroot-override.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&source).expect("metadata");
    let original_uid = fs::metadata(&dest).expect("dest metadata").uid();

    // Explicit `--chown=root:...` (uid 0) as a non-root process: upstream
    // never attempts this chown (change_uid requires am_root), so oc-rsync
    // must complete without error and leave ownership untouched.
    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_owner(true)
            .with_owner_override(Some(0))
            .preserve_times(false),
    )
    .expect("non-root --chown to an unreachable uid must be skipped, not fatal");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(
        dest_meta.uid(),
        original_uid,
        "ownership must be unchanged when the chown was skipped for lack of privilege"
    );
}

#[cfg(unix)]
#[test]
fn group_override_non_root_chown_to_foreign_group_is_skipped_not_fatal() {
    if rustix::process::geteuid().is_root() {
        // Root behaviour is exercised by group_override_takes_precedence above.
        return;
    }

    // Pick a gid the current process is provably not a member of (neither its
    // effective gid nor a supplementary group), reusing the same membership
    // check the production gate uses.
    let egid = rustix::process::getegid().as_raw();
    let foreign_gid = (1u32..=4096)
        .map(|delta| egid.wrapping_add(delta))
        .find(|candidate| !super::ownership::process_in_group(*candidate))
        .expect("must find a gid outside the process's groups");

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source-nonroot-grp-override.txt");
    let dest = temp.path().join("dest-nonroot-grp-override.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&source).expect("metadata");
    let original_gid = fs::metadata(&dest).expect("dest metadata").gid();

    // Explicit `--chown=:<foreign-group>` as a non-root process: upstream's
    // FLAG_SKIP_GROUP gate (uidlist.c:317) drops this before it ever reaches
    // do_lchown, so oc-rsync must complete without error and leave the group
    // untouched rather than surface the kernel's EPERM as fatal.
    apply_file_metadata_with_options(
        &dest,
        &metadata,
        &MetadataOptions::new()
            .preserve_group(true)
            .with_group_override(Some(foreign_gid))
            .preserve_times(false),
    )
    .expect("non-root --chown to a foreign group must be skipped, not fatal");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(
        dest_meta.gid(),
        original_gid,
        "group must be unchanged when the chgrp was skipped for lack of privilege"
    );
}

// GAP M8b: the symlink ownership path (apply_symlink_ownership_from_entry) is a
// distinct code path from the regular-file one - it targets the link itself via
// AT_SYMLINK_NOFOLLOW and skips fake-super xattr storage - but shares the same
// privilege gate. A non-root process must have an explicit --chown on a symlink
// skipped, not surfaced as a fatal EPERM. (On BSD/macOS a symlink carries its
// own owner, so lchown is meaningful there; the am_root gate short-circuits
// before it on every Unix, so the observable result - link owner unchanged, no
// error - is identical across platforms.)
#[cfg(unix)]
#[test]
fn symlink_owner_override_non_root_chown_is_skipped_not_fatal() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::symlink;

    if rustix::process::geteuid().is_root() {
        // Root can lchown freely; this test asserts the non-root gate only.
        return;
    }

    let temp = test_support::create_tempdir();
    let target = temp.path().join("target.txt");
    let dest_link = temp.path().join("dest-link");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &dest_link).expect("create dest link");

    let original_uid = fs::symlink_metadata(&dest_link)
        .expect("dest link metadata")
        .uid();
    let cached_meta = fs::symlink_metadata(&dest_link).ok();

    // owner_override bypasses the entry's own uid, so the entry is a placeholder.
    let entry = FileEntry::new_symlink("dest-link".into(), 0o777, "target.txt".into());

    // Explicit `--chown=root:...` (uid 0) as non-root: upstream never attempts
    // the do_lchown (change_uid requires am_root), so oc-rsync must complete
    // without error and leave the link's ownership untouched.
    super::ownership::apply_symlink_ownership_from_entry(
        &dest_link,
        &entry,
        &MetadataOptions::new()
            .preserve_owner(true)
            .with_owner_override(Some(0)),
        cached_meta.map(fast_io::EntryMetadata::from).as_ref(),
    )
    .expect("non-root symlink --chown to an unreachable uid must be skipped, not fatal");

    let dest_meta = fs::symlink_metadata(&dest_link).expect("dest link metadata");
    assert_eq!(
        dest_meta.uid(),
        original_uid,
        "symlink ownership must be unchanged when the lchown was skipped for lack of privilege"
    );
}

#[cfg(unix)]
#[test]
fn symlink_group_override_non_root_chown_to_foreign_group_is_skipped_not_fatal() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::symlink;

    if rustix::process::geteuid().is_root() {
        return;
    }

    // Pick a gid the current process is provably not a member of, reusing the
    // same membership check the production gate uses.
    let egid = rustix::process::getegid().as_raw();
    let foreign_gid = (1u32..=4096)
        .map(|delta| egid.wrapping_add(delta))
        .find(|candidate| !super::ownership::process_in_group(*candidate))
        .expect("must find a gid outside the process's groups");

    let temp = test_support::create_tempdir();
    let target = temp.path().join("target-grp.txt");
    let dest_link = temp.path().join("dest-link-grp");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &dest_link).expect("create dest link");

    let original_gid = fs::symlink_metadata(&dest_link)
        .expect("dest link metadata")
        .gid();
    let cached_meta = fs::symlink_metadata(&dest_link).ok();

    let entry = FileEntry::new_symlink("dest-link-grp".into(), 0o777, "target-grp.txt".into());

    // Explicit `--chown=:<foreign-group>` as non-root: FLAG_SKIP_GROUP drops the
    // do_lchown before it runs, so the link's group must be left untouched.
    super::ownership::apply_symlink_ownership_from_entry(
        &dest_link,
        &entry,
        &MetadataOptions::new()
            .preserve_group(true)
            .with_group_override(Some(foreign_gid)),
        cached_meta.map(fast_io::EntryMetadata::from).as_ref(),
    )
    .expect("non-root symlink --chown to a foreign group must be skipped, not fatal");

    let dest_meta = fs::symlink_metadata(&dest_link).expect("dest link metadata");
    assert_eq!(
        dest_meta.gid(),
        original_gid,
        "symlink group must be unchanged when the lchown was skipped for lack of privilege"
    );
}

// Sub-100ns nanosecond preservation requires filesystem granularity finer than
// NTFS's 100ns FILETIME, so the exact-equality assertion is Unix-only.
#[cfg(unix)]
#[test]
fn apply_metadata_from_file_entry_with_timestamps() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("entry-dest.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("entry-dest.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 123_456_789);

    let opts = MetadataOptions::new().preserve_times(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(
        dest_mtime,
        FileTime::from_unix_time(1_700_000_000, 123_456_789)
    );
}

/// upstream: rsync.c:809 `set_times()` runs before rsync.c:843 `do_chmod_at()`,
/// so timestamps are applied ahead of the (possibly read-only) target mode. This
/// test drives the full `apply_metadata_with_attrs_flags_and_pre_transfer` path
/// with both `-p` and `-t` and a read-only target mode: the resulting file must
/// carry BOTH the requested mtime AND the read-only mode. If the chmod preceded
/// the time set (the pre-fix order), a mode that forbids owner-write would leave
/// the mtime unset on any platform that requires write access for utimes - so
/// the surviving mtime encodes the upstream times-before-chmod ordering.
#[cfg(unix)]
#[test]
fn apply_metadata_sets_times_before_readonly_chmod() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("times-then-chmod.txt");
    fs::write(&dest, b"data").expect("write dest");
    // Start writable so the failure mode is solely about the apply ordering.
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o644)).expect("seed dest perms");

    let mut entry = FileEntry::new_file("times-then-chmod.txt".into(), 4, 0o444);
    entry.set_mtime(1_700_000_000, 123_456_789);

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    // The mtime must have been written even though the final mode is read-only.
    assert_eq!(
        test_support::file_times::mtime_of(&dest_meta),
        FileTime::from_unix_time(1_700_000_000, 123_456_789),
        "mtime must survive: times are set before the read-only chmod"
    );
    // And the read-only mode must be the final on-disk state.
    assert_eq!(
        current_mode(&dest) & 0o777,
        0o444,
        "read-only target mode must be applied after the times"
    );
}

#[test]
fn apply_metadata_from_file_entry_no_times() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("entry-notime.txt");
    fs::write(&dest, b"data").expect("write dest");

    let entry = FileEntry::new_file("entry-notime.txt".into(), 4, 0o644);

    let opts = MetadataOptions::new().preserve_times(false);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry");

    assert!(fs::metadata(&dest).is_ok());
}

#[cfg(unix)]
#[test]
fn apply_permissions_from_entry_respects_permissions_flag() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("entry-perms.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o666)).expect("set dest perms");

    let entry = FileEntry::new_file("entry-perms.txt".into(), 4, 0o755);

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(false);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry");

    let mode = current_mode(&dest) & 0o777;
    assert_eq!(mode, 0o755);
}

#[cfg(unix)]
#[test]
fn apply_permissions_from_entry_no_change_when_disabled() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("entry-noperms.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o666)).expect("set dest perms");

    let entry = FileEntry::new_file("entry-noperms.txt".into(), 4, 0o755);

    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry");

    let mode = current_mode(&dest) & 0o777;
    assert_eq!(mode, 0o666);
}

/// Remote-pull regression: on a transfer WITHOUT `--perms`, a newly-created
/// destination file must land at the SOURCE entry's mode masked by the umask
/// (upstream `rsync.c:dest_mode()` `exists=false` branch), NOT the temp
/// file's `0o600` creation mode. The receiver commit paths (pipelined
/// disk-commit, streaming sync) pass `cached_meta = None` to signal a fresh
/// commit and `pre_transfer_meta = None` for a brand-new file; the
/// chmod-on-commit `dest_mode()` must still fire. Before the fix these files
/// silently kept the temp file's `0o600` mode over ssh/daemon (e.g. a source
/// 0o644 file corrupted to 0o600), while a local copy and upstream both land
/// the umask-masked source mode.
// upstream: rsync.c:469-492 dest_mode() + rsync.c:509-893 set_file_attrs().
#[cfg(unix)]
#[test]
fn no_perms_new_file_from_entry_gets_umask_masked_source_mode() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    // Pin the umask so the expected dest_mode is deterministic under nextest's
    // process-per-test isolation (the crate caches the umask on first read).
    let prev = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));

    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false);

    // (source entry mode, expected on-disk mode == source & (~CHMOD_BITS | 0o755))
    for (src_mode, want) in [
        (0o644, 0o644),
        (0o640, 0o640),
        (0o600, 0o600),
        (0o777, 0o755),
    ] {
        let temp = test_support::create_tempdir();
        let dest = temp.path().join("newfile.bin");
        fs::write(&dest, b"payload").expect("write dest");
        // Seed the temp file's O_TMPFILE creation mode the receiver commits.
        fs::set_permissions(&dest, PermissionsExt::from_mode(0o600)).expect("seed temp mode");

        let entry = FileEntry::new_file("newfile.bin".into(), 7, src_mode);
        // cached_meta = None (fresh commit), pre_transfer_meta = None (new file).
        apply_metadata_with_cached_stat(&dest, &entry, &opts, None).expect("apply from entry");

        let got = current_mode(&dest) & 0o7777;
        assert_eq!(
            got, want,
            "no-perms new file from entry 0o{src_mode:o} must land 0o{want:o} \
             (dest_mode under umask 022), got 0o{got:o}",
        );
    }

    rustix::process::umask(prev);
}

/// Companion to the new-file regression: on a `--no-perms` transfer over an
/// EXISTING destination the receiver must KEEP the destination's prior
/// permission bits (upstream `dest_mode()` `exists=true` branch), threading
/// the pre-transfer stat so the temp file's `0o600` never leaks through.
// upstream: rsync.c:475-476 dest_mode() exists branch.
#[cfg(unix)]
#[test]
fn no_perms_existing_file_from_entry_keeps_prior_mode() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    // The committed (post-rename) file carries the temp file's 0o600 mode.
    let dest = temp.path().join("existing.bin");
    fs::write(&dest, b"payload").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o600)).expect("seed temp mode");

    // The destination existed pre-transfer at 0o755 (captured before rename).
    let pre = temp.path().join("pre.bin");
    fs::write(&pre, b"old").expect("write pre");
    fs::set_permissions(&pre, PermissionsExt::from_mode(0o755)).expect("seed pre mode");
    let pre_meta = fs::metadata(&pre).expect("pre metadata");

    let entry = FileEntry::new_file("existing.bin".into(), 7, 0o644);
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false);

    apply_metadata_with_pre_transfer_stat(&dest, &entry, &opts, None, Some(pre_meta.into()))
        .expect("apply from entry");

    assert_eq!(
        current_mode(&dest) & 0o7777,
        0o755,
        "no-perms existing file must keep its prior 0o755 mode, not adopt temp 0o600 or source 0o644",
    );
}

/// `--chmod` without `--perms` over an EXISTING destination: upstream tweaks
/// the flist mode at build time (flist.c:1244-1245) and `dest_mode()`
/// (rsync.c:475-476) then discards the tweak in favour of the destination's
/// own permission bits. Applying the tweak to the destination is the inverted
/// composition this pin guards against.
// upstream: flist.c:1244-1245 tweak_mode + rsync.c:469-491 dest_mode().
#[cfg(unix)]
#[test]
fn chmod_without_perms_existing_file_from_entry_keeps_prior_mode() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("existing.bin");
    fs::write(&dest, b"payload").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o620)).expect("seed temp mode");

    // The destination existed pre-transfer at 0o600.
    let pre = temp.path().join("pre.bin");
    fs::write(&pre, b"old").expect("write pre");
    fs::set_permissions(&pre, PermissionsExt::from_mode(0o600)).expect("seed pre mode");
    let pre_meta = fs::metadata(&pre).expect("pre metadata");

    let entry = FileEntry::new_file("existing.bin".into(), 7, 0o644);
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false)
        .with_chmod(Some(crate::ChmodModifiers::parse("F604").expect("parse")));

    apply_metadata_with_pre_transfer_stat(&dest, &entry, &opts, None, Some(pre_meta.into()))
        .expect("apply from entry");

    assert_eq!(
        current_mode(&dest) & 0o7777,
        0o600,
        "an existing destination keeps its own bits; the F604 tweak is discarded",
    );
}

/// `--chmod` without `--perms` on a NEW destination: the tweak lands first
/// and `dest_mode()`'s fresh arm then masks it by `dflt_perms` (umask 022 ->
/// 0o755), so `F666` yields 0o644 - never the unmasked 0o666 the inverted
/// composition (tweak after collapse) produces.
// upstream: flist.c:1244-1245 tweak_mode + rsync.c:488-490 dest_mode() fresh arm.
#[cfg(unix)]
#[test]
fn chmod_without_perms_new_file_from_entry_masks_tweak_by_umask() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    // Pin the umask so the expected dest_mode is deterministic under nextest's
    // process-per-test isolation (the crate caches the umask on first read).
    let prev = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("newfile.bin");
    fs::write(&dest, b"payload").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o600)).expect("seed temp mode");

    let entry = FileEntry::new_file("newfile.bin".into(), 7, 0o644);
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false)
        .with_chmod(Some(crate::ChmodModifiers::parse("F666").expect("parse")));

    // cached_meta = None (fresh commit), pre_transfer_meta = None (new file).
    apply_metadata_with_cached_stat(&dest, &entry, &opts, None).expect("apply from entry");

    let got = current_mode(&dest) & 0o7777;
    rustix::process::umask(prev);
    assert_eq!(
        got, 0o644,
        "a new destination masks the F666 tweak by dflt_perms (0o666 & 0o755)",
    );
}

/// Local-copy analogue of the two entry-path pins, through
/// `apply_dest_mode_pre_transfer`: a `--chmod` without `--perms` must ride
/// the exists split (existing keeps its bits) instead of bypassing it.
// upstream: receiver.c:1350 dest_mode() invocation + rsync.c:469-491.
#[cfg(unix)]
#[test]
fn chmod_without_perms_pre_transfer_rides_the_exists_split() {
    use std::os::unix::fs::PermissionsExt;

    let prev = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));

    let temp = test_support::create_tempdir();
    let source = temp.path().join("source.bin");
    fs::write(&source, b"payload").expect("write source");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o644)).expect("chmod source");
    let source_meta = fs::metadata(&source).expect("source metadata");

    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false)
        .with_chmod(Some(crate::ChmodModifiers::parse("F604").expect("parse")));

    // Existing destination (pre-transfer 0o600): the tweak is discarded.
    let dest = temp.path().join("existing.bin");
    fs::write(&dest, b"payload").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o620)).expect("seed temp mode");
    let pre = temp.path().join("pre.bin");
    fs::write(&pre, b"old").expect("write pre");
    fs::set_permissions(&pre, PermissionsExt::from_mode(0o600)).expect("seed pre mode");
    let pre_meta = fs::metadata(&pre).expect("pre metadata");
    apply_dest_mode_pre_transfer(
        &dest,
        &source_meta,
        &opts,
        Some(&fast_io::EntryMetadata::from(pre_meta)),
        None,
    )
    .expect("apply dest_mode");
    let existing_got = current_mode(&dest) & 0o7777;

    // Fresh destination: the tweak is masked by dflt_perms (0o604 & 0o755).
    let fresh = temp.path().join("fresh.bin");
    fs::write(&fresh, b"payload").expect("write fresh");
    fs::set_permissions(&fresh, PermissionsExt::from_mode(0o600)).expect("seed temp mode");
    apply_dest_mode_pre_transfer(&fresh, &source_meta, &opts, None, None).expect("apply dest_mode");
    let fresh_got = current_mode(&fresh) & 0o7777;

    rustix::process::umask(prev);
    assert_eq!(
        existing_got, 0o600,
        "existing destination keeps its pre-transfer bits under --chmod without --perms",
    );
    assert_eq!(
        fresh_got, 0o604,
        "fresh destination lands the tweaked mode masked by dflt_perms",
    );
}

/// Directory arm of the composition: an existing directory keeps its own
/// bits under `--chmod` without `--perms` (upstream never rewrites it),
/// while a directory this transfer created composes tweak-then-collapse and
/// then keeps the during-transfer owner-`rwx` grant when the owner can
/// write (generator.c:2341-2342 fixup; touch_up_dirs only restores a mode
/// lacking owner write).
// upstream: generator.c:2292 dest_mode() for dirs + generator.c:2341-2358.
#[cfg(unix)]
#[test]
fn chmod_without_perms_directory_rides_the_exists_split() {
    use std::os::unix::fs::PermissionsExt;

    let prev = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));

    let temp = test_support::create_tempdir();
    let src = temp.path().join("src_dir");
    fs::create_dir(&src).expect("create src dir");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).expect("chmod src");
    let src_meta = fs::symlink_metadata(&src).expect("stat src");

    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false)
        .with_chmod(Some(crate::ChmodModifiers::parse("644").expect("parse")));

    // Existing directory (pre-transfer 0o711): untouched.
    let existing = temp.path().join("existing_dir");
    fs::create_dir(&existing).expect("create existing dir");
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o711)).expect("chmod existing");
    let pre_meta = fs::symlink_metadata(&existing).expect("stat existing");
    apply_directory_metadata_with_options(
        &existing,
        &src_meta,
        opts.clone(),
        Some(&fast_io::EntryMetadata::from(pre_meta)),
    )
    .expect("apply dir metadata");
    let existing_got = fs::symlink_metadata(&existing).expect("restat").mode() & 0o7777;

    // Fresh directory: 0o755 tweaked to 0o644, masked by dflt (no-op), then
    // the owner-rwx transfer grant sticks because 0o644 keeps owner write.
    let fresh = temp.path().join("fresh_dir");
    fs::create_dir(&fresh).expect("create fresh dir");
    apply_directory_metadata_with_options(&fresh, &src_meta, opts, None)
        .expect("apply dir metadata");
    let fresh_got = fs::symlink_metadata(&fresh).expect("restat").mode() & 0o7777;
    let fresh_want = crate::directory_transfer_mode(0o644, crate::am_root());

    rustix::process::umask(prev);
    assert_eq!(
        existing_got, 0o711,
        "an existing directory keeps its own bits under --chmod without --perms",
    );
    assert_eq!(
        fresh_got, fresh_want,
        "a fresh directory lands the composed mode plus the owner-rwx grant",
    );
}

/// Non-vacuity companion: with `--perms` the tweak applies to the source
/// mode EXACTLY - `dest_mode()` never runs (receiver.c:1339) - so the
/// exists split above cannot be satisfied by simply never chmodding.
// upstream: flist.c:1244-1245 tweak_mode; preserve_perms skips dest_mode().
#[cfg(unix)]
#[test]
fn chmod_with_perms_applies_tweaked_source_mode_exactly() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("existing.bin");
    fs::write(&dest, b"payload").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o600)).expect("seed dest mode");

    let pre = temp.path().join("pre.bin");
    fs::write(&pre, b"old").expect("write pre");
    fs::set_permissions(&pre, PermissionsExt::from_mode(0o600)).expect("seed pre mode");
    let pre_meta = fs::metadata(&pre).expect("pre metadata");

    let entry = FileEntry::new_file("existing.bin".into(), 7, 0o644);
    let opts = MetadataOptions::new()
        .preserve_times(false)
        .with_chmod(Some(crate::ChmodModifiers::parse("F604").expect("parse")));

    apply_metadata_with_pre_transfer_stat(&dest, &entry, &opts, None, Some(pre_meta.into()))
        .expect("apply from entry");

    assert_eq!(
        current_mode(&dest) & 0o7777,
        0o604,
        "--perms + --chmod applies the tweaked source mode, existing dest notwithstanding",
    );
}

#[test]
fn epoch_timestamp_zero_seconds_is_preserved() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("epoch-source.txt");
    let dest = temp.path().join("epoch-dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let epoch_time = FileTime::from_unix_time(0, 0);
    set_file_times(&source, epoch_time, epoch_time).expect("set epoch time");

    let metadata = fs::metadata(&source).expect("metadata");
    apply_file_metadata(&dest, &metadata).expect("apply file metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_atime = test_support::file_times::atime_of(&dest_meta);
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    // upstream: rsync.c:751-752 - without --atimes the access time is left
    // unchanged; only the epoch mtime must round-trip.
    assert_ne!(
        dest_atime, epoch_time,
        "atime must not be written without --atimes"
    );
    assert_eq!(dest_mtime, epoch_time, "mtime should be preserved at epoch");
}

// NTFS FILETIME has 100ns granularity, so 123_456_789ns truncates to
// 123_456_700ns and breaks the equality round-trip on Windows.
#[cfg(unix)]
#[test]
fn epoch_timestamp_with_nanoseconds_is_preserved() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("epoch-nsec-source.txt");
    let dest = temp.path().join("epoch-nsec-dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let epoch_time = FileTime::from_unix_time(0, 123_456_789);
    set_file_times(&source, epoch_time, epoch_time).expect("set epoch time with nsec");

    let metadata = fs::metadata(&source).expect("metadata");
    apply_file_metadata(&dest, &metadata).expect("apply file metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    assert_eq!(
        dest_mtime, epoch_time,
        "mtime with nanoseconds should be preserved at epoch"
    );
}

// NTFS FILETIME has 100ns granularity, so 999_999_999ns truncates to
// 999_999_900ns and breaks the equality round-trip on Windows.
#[cfg(unix)]
#[test]
fn epoch_timestamp_round_trip_file() {
    let temp = test_support::create_tempdir();
    let file1 = temp.path().join("epoch-rt1.txt");
    let file2 = temp.path().join("epoch-rt2.txt");
    let file3 = temp.path().join("epoch-rt3.txt");
    fs::write(&file1, b"data").expect("write file1");
    fs::write(&file2, b"data").expect("write file2");
    fs::write(&file3, b"data").expect("write file3");

    let epoch_time = FileTime::from_unix_time(0, 999_999_999);
    set_file_times(&file1, epoch_time, epoch_time).expect("set file1 epoch time");

    let meta1 = fs::metadata(&file1).expect("metadata file1");
    apply_file_metadata(&file2, &meta1).expect("apply to file2");

    let meta2 = fs::metadata(&file2).expect("metadata file2");
    apply_file_metadata(&file3, &meta2).expect("apply to file3");

    let time1 = test_support::file_times::mtime_of(&meta1);
    let time2 = test_support::file_times::mtime_of(&meta2);
    let time3 = test_support::file_times::mtime_of(&fs::metadata(&file3).expect("metadata file3"));

    assert_eq!(time1, epoch_time);
    assert_eq!(time2, epoch_time);
    assert_eq!(time3, epoch_time);
}

#[test]
fn epoch_timestamp_directory_preserved() {
    let temp = test_support::create_tempdir();
    let source_dir = temp.path().join("epoch-source-dir");
    let dest_dir = temp.path().join("epoch-dest-dir");
    fs::create_dir(&source_dir).expect("create source dir");
    fs::create_dir(&dest_dir).expect("create dest dir");

    let epoch_time = FileTime::from_unix_time(0, 0);
    set_file_times(&source_dir, epoch_time, epoch_time).expect("set dir epoch time");

    let metadata = fs::metadata(&source_dir).expect("metadata");
    apply_directory_metadata(&dest_dir, &metadata).expect("apply directory metadata");

    let dest_meta = fs::metadata(&dest_dir).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    assert_eq!(
        dest_mtime, epoch_time,
        "directory mtime should be preserved at epoch"
    );
}

#[cfg(unix)]
#[test]
fn epoch_timestamp_symlink_preserved() {
    use std::os::unix::fs::symlink;
    use test_support::file_times::set_symlink_file_times;

    let temp = test_support::create_tempdir();
    let target = temp.path().join("epoch-target.txt");
    let source_link = temp.path().join("epoch-source-link");
    let dest_link = temp.path().join("epoch-dest-link");
    fs::write(&target, b"target data").expect("write target");
    symlink(&target, &source_link).expect("create source link");
    symlink(&target, &dest_link).expect("create dest link");

    let epoch_time = FileTime::from_unix_time(0, 500_000_000);
    set_symlink_file_times(&source_link, epoch_time, epoch_time).expect("set link epoch time");

    let metadata = fs::symlink_metadata(&source_link).expect("metadata");
    apply_symlink_metadata(&dest_link, &metadata).expect("apply symlink metadata");

    let dest_meta = fs::symlink_metadata(&dest_link).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    assert_eq!(
        dest_mtime, epoch_time,
        "symlink mtime should be preserved at epoch"
    );
}

#[test]
fn epoch_timestamp_from_file_entry() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("epoch-entry.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("epoch-entry.txt".into(), 4, 0o644);
    entry.set_mtime(0, 0);

    let opts = MetadataOptions::new().preserve_times(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry with epoch");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    assert_eq!(
        dest_mtime,
        FileTime::from_unix_time(0, 0),
        "FileEntry epoch timestamp should be preserved"
    );
}

// NTFS FILETIME has 100ns granularity, so 987_654_321ns truncates to
// 987_654_300ns and breaks the equality assertion on Windows.
#[cfg(unix)]
#[test]
fn epoch_timestamp_from_file_entry_with_nanoseconds() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("epoch-entry-nsec.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("epoch-entry-nsec.txt".into(), 4, 0o644);
    entry.set_mtime(0, 987_654_321);

    let opts = MetadataOptions::new().preserve_times(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry with epoch nsec");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    assert_eq!(
        dest_mtime,
        FileTime::from_unix_time(0, 987_654_321),
        "FileEntry epoch timestamp with nanoseconds should be preserved"
    );
}

#[test]
fn epoch_timestamp_formatting_is_correct() {
    let epoch_zero = FileTime::from_unix_time(0, 0);
    let epoch_nsec = FileTime::from_unix_time(0, 123_456_789);
    let one_second = FileTime::from_unix_time(1, 0);

    assert!(epoch_zero < one_second);
    assert!(epoch_zero < epoch_nsec);
    assert!(epoch_nsec < one_second);

    assert_eq!(epoch_zero, FileTime::from_unix_time(0, 0));
    assert_ne!(epoch_zero, epoch_nsec);

    let debug_str = format!("{epoch_zero:?}");
    assert!(!debug_str.is_empty());
}

#[test]
fn epoch_timestamp_edge_case_one_nanosecond() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("epoch-one-nsec-source.txt");
    let dest = temp.path().join("epoch-one-nsec-dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let one_nsec = FileTime::from_unix_time(0, 1);
    set_file_times(&source, one_nsec, one_nsec).expect("set one nsec time");

    let metadata = fs::metadata(&source).expect("metadata");
    apply_file_metadata(&dest, &metadata).expect("apply file metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);

    // Some filesystems may not support nanosecond precision,
    // so we check that we at least preserved the second (0)
    assert_eq!(dest_mtime.unix_seconds(), 0, "seconds should be zero");
}

#[test]
fn attrs_flags_empty_applies_mtime_normally() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-empty.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("attrs-empty.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 0);

    let opts = MetadataOptions::new().preserve_times(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::empty())
        .expect("apply with empty flags");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(dest_mtime.unix_seconds(), 1_700_000_000);
}

#[test]
fn attrs_flags_skip_mtime_prevents_mtime_application() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-skip-mtime.txt");
    fs::write(&dest, b"data").expect("write dest");

    let original_mtime = test_support::file_times::mtime_of(&fs::metadata(&dest).expect("meta"));

    let mut entry = FileEntry::new_file("attrs-skip-mtime.txt".into(), 4, 0o644);
    entry.set_mtime(1_600_000_000, 0);

    let opts = MetadataOptions::new().preserve_times(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_MTIME)
        .expect("apply with SKIP_MTIME");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(dest_mtime, original_mtime);
}

#[test]
fn attrs_flags_skip_crtime_prevents_crtime_application() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-skip-crtime.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("attrs-skip-crtime.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_crtime(1_600_000_000);

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_crtimes(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_CRTIME)
        .expect("apply with SKIP_CRTIME");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(dest_mtime.unix_seconds(), 1_700_000_000);
}

/// Birth time of `path` in whole seconds since the Unix epoch.
#[cfg(target_os = "macos")]
fn birthtime_secs(path: &std::path::Path) -> i64 {
    let created = fs::metadata(path)
        .expect("dest metadata")
        .created()
        .expect("birth time");
    match created.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).expect("birth time fits i64"),
        Err(e) => -i64::try_from(e.duration().as_secs()).expect("birth time fits i64"),
    }
}

/// An incoming crtime of 0 must be stamped, not silently ignored.
///
/// Zero is a legitimate value on the wire rather than a marker for "absent".
/// Upstream's `get_create_time()` returned 0 when the sender was a daemon running
/// without chroot (`syscall.c`, 3.4.3-3.4.4), so every file list produced by such a
/// daemon carries crtime 0 - and upstream stamps it, because `rsync.c:777-795`
/// gates only on `crtimes_ndx && !(flags & ATTRS_SKIP_CRTIME)` and then on
/// `same_time()`, with no zero test anywhere.
///
/// oc previously carried an extra `entry.crtime() != 0` conjunct, so it left the
/// destination's own birth time in place while upstream wrote 0 - measured as a
/// real divergence pulling from an upstream 3.4.4 daemon. Guarding the whole
/// behaviour rather than the removed conjunct: this fails if the zero test comes
/// back in any form.
#[cfg(target_os = "macos")]
#[test]
fn incoming_zero_crtime_is_applied_rather_than_treated_as_absent() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("zero-crtime.txt");
    fs::write(&dest, b"data").expect("write dest");

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_crtimes(true);

    // Give the destination a nonzero birth time, so a later zero is a real
    // change rather than a no-op the assertion could pass on by accident.
    let mut seeded = FileEntry::new_file("zero-crtime.txt".into(), 4, 0o644);
    seeded.set_mtime(1_700_000_000, 0);
    seeded.set_crtime(1_600_000_000);
    apply_metadata_with_attrs_flags(&dest, &seeded, &opts, None, AttrsFlags::empty())
        .expect("seed crtime");
    assert_eq!(
        birthtime_secs(&dest),
        1_600_000_000,
        "precondition: destination must carry a nonzero birth time"
    );

    // Now the daemon-sourced shape: crtime 0 alongside a normal mtime.
    let mut entry = FileEntry::new_file("zero-crtime.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_crtime(0);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::empty())
        .expect("apply zero crtime");

    assert_eq!(
        birthtime_secs(&dest),
        0,
        "an incoming crtime of 0 must be stamped, not skipped as if absent"
    );
}

/// The zero-crtime rule must still yield to `SKIP_CRTIME`, which is the one
/// conjunct upstream does have alongside `crtimes_ndx`.
#[cfg(target_os = "macos")]
#[test]
fn skip_crtime_still_suppresses_an_incoming_zero_crtime() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("zero-crtime-skipped.txt");
    fs::write(&dest, b"data").expect("write dest");

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_crtimes(true);

    let mut seeded = FileEntry::new_file("zero-crtime-skipped.txt".into(), 4, 0o644);
    seeded.set_mtime(1_700_000_000, 0);
    seeded.set_crtime(1_600_000_000);
    apply_metadata_with_attrs_flags(&dest, &seeded, &opts, None, AttrsFlags::empty())
        .expect("seed crtime");

    let mut entry = FileEntry::new_file("zero-crtime-skipped.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_crtime(0);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_CRTIME)
        .expect("apply with SKIP_CRTIME");

    assert_eq!(
        birthtime_secs(&dest),
        1_600_000_000,
        "SKIP_CRTIME must suppress the write even for a zero crtime"
    );
}

#[test]
fn attrs_flags_skip_all_times_prevents_all_time_application() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-skip-all.txt");
    fs::write(&dest, b"data").expect("write dest");

    let original_mtime = test_support::file_times::mtime_of(&fs::metadata(&dest).expect("meta"));

    let mut entry = FileEntry::new_file("attrs-skip-all.txt".into(), 4, 0o644);
    entry.set_mtime(1_600_000_000, 0);
    entry.set_crtime(1_500_000_000);

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true)
        .preserve_crtimes(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_ALL_TIMES)
        .expect("apply with SKIP_ALL_TIMES");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(dest_mtime, original_mtime);
}

#[test]
fn attrs_flags_skip_mtime_with_atime_still_applies_atime() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-skip-mtime-keep-atime.txt");
    fs::write(&dest, b"data").expect("write dest");

    let original_mtime = test_support::file_times::mtime_of(&fs::metadata(&dest).expect("meta"));

    let mut entry = FileEntry::new_file("attrs-skip-mtime-keep-atime.txt".into(), 4, 0o644);
    entry.set_mtime(1_600_000_000, 0);
    entry.set_atime(1_650_000_000);

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_MTIME)
        .expect("apply with SKIP_MTIME only");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(dest_mtime, original_mtime);

    let dest_atime = test_support::file_times::atime_of(&dest_meta);
    assert_eq!(dest_atime.unix_seconds(), 1_650_000_000);
}

#[test]
fn attrs_flags_delegating_function_matches_direct_call() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest1 = temp.path().join("delegate1.txt");
    let dest2 = temp.path().join("delegate2.txt");
    fs::write(&dest1, b"data").expect("write");
    fs::write(&dest2, b"data").expect("write");

    let mut entry = FileEntry::new_file("test.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 0);

    let opts = MetadataOptions::new().preserve_times(true);

    apply_metadata_with_cached_stat(&dest1, &entry, &opts, None).expect("apply cached");
    apply_metadata_with_attrs_flags(&dest2, &entry, &opts, None, AttrsFlags::empty())
        .expect("apply flags");

    let m1 = test_support::file_times::mtime_of(&fs::metadata(&dest1).expect("m1"));
    let m2 = test_support::file_times::mtime_of(&fs::metadata(&dest2).expect("m2"));
    assert_eq!(m1, m2);
}

#[test]
fn attrs_flags_skip_atime_alone_does_not_affect_mtime() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-skip-atime-only.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("attrs-skip-atime-only.txt".into(), 4, 0o644);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_atime(1_650_000_000);

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_ATIME)
        .expect("apply with SKIP_ATIME");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    assert_eq!(dest_mtime.unix_seconds(), 1_700_000_000);
}

#[cfg(unix)]
#[test]
fn attrs_flags_skip_mtime_does_not_affect_permissions() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("attrs-perms.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o666)).expect("set dest perms");

    let entry = FileEntry::new_file("attrs-perms.txt".into(), 4, 0o755);

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, None, AttrsFlags::SKIP_MTIME)
        .expect("apply with SKIP_MTIME");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(dest_meta.permissions().mode() & 0o777, 0o755);
}

#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_writes_rsync_stat_xattr_for_regular_file() {
    use crate::fake_super::{FAKE_SUPER_XATTR, FakeSuperStat};
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("fakesuper-regular.txt");
    fs::write(&dest, b"data").expect("write dest");

    let mut entry = FileEntry::new_file("fakesuper-regular.txt".into(), 4, 0o100_644);
    entry.set_uid(4242);
    entry.set_gid(4343);

    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true);

    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply with fake-super");

    let raw = match xattr::get(&dest, FAKE_SUPER_XATTR) {
        Ok(Some(value)) => value,
        Ok(None) => {
            // Filesystem without xattr support (e.g. tmpfs without user_xattr).
            return;
        }
        Err(_) => return,
    };
    let decoded =
        FakeSuperStat::decode(std::str::from_utf8(&raw).expect("xattr utf-8")).expect("decode");

    assert_eq!(decoded.mode, 0o100_644);
    assert_eq!(decoded.uid, 4242);
    assert_eq!(decoded.gid, 4343);
    assert_eq!(decoded.rdev, None);
}

#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_does_not_chown_destination() {
    use crate::fake_super::FAKE_SUPER_XATTR;
    use protocol::flist::FileEntry;
    use std::os::unix::fs::MetadataExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("fakesuper-nochown.txt");
    fs::write(&dest, b"data").expect("write dest");

    let original_uid = fs::metadata(&dest).expect("metadata").uid();
    let original_gid = fs::metadata(&dest).expect("metadata").gid();

    let mut entry = FileEntry::new_file("fakesuper-nochown.txt".into(), 4, 0o100_644);
    // Use a uid/gid the unprivileged test process cannot assume directly.
    entry.set_uid(original_uid + 1000);
    entry.set_gid(original_gid + 1000);

    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true);

    apply_metadata_from_file_entry(&dest, &entry, &opts)
        .expect("fake-super apply must not fail without root");

    let after = fs::metadata(&dest).expect("metadata");
    assert_eq!(
        after.uid(),
        original_uid,
        "fake-super must not invoke chown on the inode"
    );
    assert_eq!(
        after.gid(),
        original_gid,
        "fake-super must not invoke chown on the inode"
    );

    // Sanity: the xattr was written when the filesystem supports it.
    if let Ok(Some(_)) = xattr::get(&dest, FAKE_SUPER_XATTR) {
        // Nothing else to assert; existence proves the wire-up.
    }
}

// upstream: xattrs.c:set_stat_xattr() under am_root<0 - a `--fake-super
// --chmod=a=` directory keeps a self-accessible real mode (0700) while the
// intended mode (040000) lands in the `user.rsync.%stat` xattr. Without the
// deflection the local-copy path chmods the real dir to 000 and every later
// open of it fails, mirroring the `xattrs` conformance-test failure.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_chmod_deflects_directory_real_mode() {
    use crate::chmod::ChmodModifiers;
    use crate::fake_super::load_fake_super;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let src = temp.path().join("src_dir");
    let dst = temp.path().join("dst_dir");
    fs::create_dir(&src).expect("create src dir");
    fs::create_dir(&dst).expect("create dst dir");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o700)).expect("chmod src");

    let src_meta = fs::symlink_metadata(&src).expect("stat src");
    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true)
        .preserve_permissions(true)
        .with_chmod(Some(ChmodModifiers::parse("a=").expect("parse a=")));

    apply_directory_metadata_with_options(&dst, &src_meta, opts, None).expect("apply dir metadata");

    // The real directory mode must stay self-accessible (0700), never 000.
    let real = fs::metadata(&dst).expect("stat dst").mode() & 0o777;
    assert_eq!(real, 0o700, "real dir mode must be deflected to 0700");
    // Without xattr backing (e.g. tmpfs sans user_xattr) only the real mode
    // is checkable; with it, assert the full upstream contract.
    if let Ok(Some(stat)) = load_fake_super(&dst) {
        assert_eq!(
            stat.mode, 0o040_000,
            "xattr must record the chmod-applied mode (040000), not the source mode"
        );
    }
}

// upstream: xattrs.c:1367 - regular files are deflected to 0600 (not 0700).
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_chmod_deflects_regular_file_real_mode() {
    use crate::chmod::ChmodModifiers;
    use crate::fake_super::load_fake_super;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let src = temp.path().join("src.txt");
    let dst = temp.path().join("dst.txt");
    fs::write(&src, b"data").expect("write src");
    fs::write(&dst, b"data").expect("write dst");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).expect("chmod src");

    let src_meta = fs::symlink_metadata(&src).expect("stat src");
    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true)
        .preserve_permissions(true)
        .with_chmod(Some(ChmodModifiers::parse("a=").expect("parse a=")));

    apply_file_metadata_with_options(&dst, &src_meta, &opts).expect("apply file metadata");

    let real = fs::metadata(&dst).expect("stat dst").mode() & 0o777;
    assert_eq!(real, 0o600, "real file mode must be deflected to 0600");
    if let Ok(Some(stat)) = load_fake_super(&dst) {
        assert_eq!(
            stat.mode, 0o100_000,
            "xattr must record the chmod-applied file mode (100000)"
        );
    }
}

// upstream: xattrs.c:1387-1397 - when the real mode/uid/gid already faithfully
// represent the intended values (a plain 0755 dir owned by the copying user),
// set_stat_xattr writes no shim and removes any stale %stat. An unprivileged
// same-owner fake-super copy of such a directory must leave no %stat behind.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_faithful_directory_writes_no_stat_xattr() {
    use crate::fake_super::load_fake_super;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let src = temp.path().join("src_dir");
    let dst = temp.path().join("dst_dir");
    fs::create_dir(&src).expect("create src dir");
    fs::create_dir(&dst).expect("create dst dir");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).expect("chmod src");

    let src_meta = fs::symlink_metadata(&src).expect("stat src");
    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true)
        .preserve_permissions(true);

    apply_directory_metadata_with_options(&dst, &src_meta, opts, None).expect("apply dir metadata");

    // Same-owner 0755 dir: the real 0755 mode already conveys the intent, so no
    // %stat shim is written (matching upstream's write-or-remove rule).
    assert!(
        matches!(load_fake_super(&dst), Ok(None)),
        "faithful same-owner dir must carry no rsync.%stat xattr"
    );
    let real = fs::metadata(&dst).expect("stat dst").mode() & 0o777;
    assert_eq!(real, 0o755, "real dir mode preserved");
}

#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_skips_rewrite_when_xattr_already_matches() {
    use crate::fake_super::{FAKE_SUPER_XATTR, FakeSuperStat, store_fake_super};
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("fakesuper-skip.txt");
    fs::write(&dest, b"data").expect("write dest");

    let stat = FakeSuperStat {
        mode: 0o100_640,
        uid: 7777,
        gid: 8888,
        rdev: None,
    };
    if store_fake_super(&dest, &stat).is_err() {
        // Filesystem without xattr support; skip silently.
        return;
    }
    let raw_before = xattr::get(&dest, FAKE_SUPER_XATTR)
        .expect("xattr get")
        .expect("xattr present");

    let mut entry = FileEntry::new_file("fakesuper-skip.txt".into(), 4, 0o100_640);
    entry.set_uid(7777);
    entry.set_gid(8888);

    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true);

    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply with fake-super");

    let raw_after = xattr::get(&dest, FAKE_SUPER_XATTR)
        .expect("xattr get")
        .expect("xattr present");
    assert_eq!(raw_before, raw_after, "xattr must remain byte-identical");
}

/// Confirms the local-copy path also writes `user.rsync.%stat` under
/// `--fake-super`. This exercises `apply_file_metadata_with_options`, which
/// takes an `fs::Metadata` directly rather than a wire-protocol `FileEntry`.
// upstream: xattrs.c:set_stat_xattr() under am_root < 0
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_writes_stat_xattr_via_local_metadata() {
    use crate::fake_super::{FAKE_SUPER_XATTR, FakeSuperStat};

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("fakesuper-localmeta.txt");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&dest).expect("dest metadata");

    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true)
        .preserve_permissions(true);

    apply_file_metadata_with_options(&dest, &metadata, &opts)
        .expect("apply with fake-super via fs::Metadata");

    let Ok(Some(raw)) = xattr::get(&dest, FAKE_SUPER_XATTR) else {
        return;
    };
    let decoded =
        FakeSuperStat::decode(std::str::from_utf8(&raw).expect("xattr utf-8")).expect("decode");

    assert_eq!(decoded.mode, metadata.mode());
    assert_eq!(decoded.uid, metadata.uid());
    assert_eq!(decoded.gid, metadata.gid());
    assert_eq!(decoded.rdev, None, "regular file must not carry rdev");
}

/// Without `--fake-super`, the local-copy ownership path must not synthesise
/// the `user.rsync.%stat` xattr.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_off_does_not_write_stat_xattr_via_local_metadata() {
    use crate::fake_super::FAKE_SUPER_XATTR;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("fakesuper-off.txt");
    fs::write(&dest, b"data").expect("write dest");

    let metadata = fs::metadata(&dest).expect("dest metadata");

    let opts = MetadataOptions::new()
        .preserve_owner(true)
        .preserve_group(true)
        .preserve_permissions(true);

    apply_file_metadata_with_options(&dest, &metadata, &opts).expect("apply without fake-super");

    let raw = xattr::get(&dest, FAKE_SUPER_XATTR).ok().flatten();
    assert!(
        raw.is_none(),
        "user.rsync.%stat must not appear without --fake-super; got {raw:?}"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_true_when_all_attrs_match() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("unchanged.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let mut entry = FileEntry::new_file("unchanged.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .preserve_owner(true)
        .preserve_group(true);

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return true when all attributes match"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_false_on_permission_mismatch() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("perm-mismatch.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    // Use different permissions than what's on disk
    let disk_mode = meta.mode() & 0o7777;
    let different_mode = disk_mode ^ 0o020; // flip group write bit

    let mut entry = FileEntry::new_file("perm-mismatch.txt".into(), 4, different_mode);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .preserve_owner(true)
        .preserve_group(true);

    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return false when permissions differ"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_false_on_mtime_mismatch() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("mtime-mismatch.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");

    let mut entry = FileEntry::new_file("mtime-mismatch.txt".into(), 4, meta.mode() & 0o7777);
    // Set a different mtime
    entry.set_mtime(1_600_000_000, 0);
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .preserve_owner(true)
        .preserve_group(true);

    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return false when mtime differs"
    );
}

/// upstream: generator.c:465 `mtime_differs()` -> util1.c:1867 `same_time()` -
/// `unchanged_attrs()` must treat two mtimes within `--modify-window` as equal.
/// Before threading the window, oc compared the mtime exactly, so a
/// within-window destination was mis-classified as changed and its metadata was
/// re-applied even though upstream would skip it. The default zero window keeps
/// the whole-second exact comparison.
#[cfg(unix)]
#[test]
fn metadata_unchanged_honors_modify_window() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("window.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let base = meta.mtime();

    let mut entry = FileEntry::new_file("window.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .preserve_owner(true)
        .preserve_group(true);

    // Source mtime 1s newer than the destination: inside a 2s window it is
    // "the same" (upstream same_time returns 1), so nothing changed.
    entry.set_mtime(base + 1, 0);
    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta.clone()),
            crate::ModifyWindow::from_secs(2)
        ),
        "mtime delta (1s) <= window (2s) must be unchanged, mirroring same_time()"
    );
    // The default zero window keeps the exact whole-second comparison, so the
    // same 1s drift is reported as changed.
    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta.clone()),
            crate::ModifyWindow::ZERO
        ),
        "window 0 must stay exact: a 1s drift is a change"
    );

    // A drift larger than the window is a change regardless of tolerance.
    entry.set_mtime(base + 3, 0);
    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::from_secs(2)
        ),
        "mtime delta (3s) > window (2s) must be changed"
    );
}

/// WHY: On Windows the only permission bit the apply path preserves is the
/// read-only attribute, derived from the sender's owner-write bit (0o200).
/// `windows_readonly_differs` is the pure compare that the `cfg(not(unix))`
/// quick-check gates on; if it were wrong (or absent) a dest differing ONLY in
/// the read-only attribute would be judged unchanged and never re-stamped. This
/// runs on Linux to lock the mapping (0o200 clear == read-only) independent of
/// any Windows filesystem, mirroring upstream `perms_differ()` (generator.c:502).
#[test]
fn windows_readonly_differs_maps_owner_write_bit() {
    // Sender mode is writable (0o644): a read-only dest differs, a writable
    // dest matches.
    assert!(
        crate::apply::windows_readonly_differs(0o644, true),
        "writable source vs read-only dest must differ"
    );
    assert!(
        !crate::apply::windows_readonly_differs(0o644, false),
        "writable source vs writable dest must match"
    );

    // Sender mode is read-only (0o444, 0o200 clear): a writable dest differs, a
    // read-only dest matches.
    assert!(
        crate::apply::windows_readonly_differs(0o444, false),
        "read-only source vs writable dest must differ"
    );
    assert!(
        !crate::apply::windows_readonly_differs(0o444, true),
        "read-only source vs read-only dest must match"
    );
}

/// WHY: `set_permissions_like` / `apply_permissions_from_entry` re-stamp the
/// Windows read-only attribute under `--perms`, so the quick-check must report
/// a file that differs ONLY in that attribute as changed - otherwise the update
/// is silently skipped. Runs in the Windows CI job for the metadata crate.
#[cfg(windows)]
#[test]
fn metadata_unchanged_detects_readonly_difference() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("ro.txt");
    fs::write(&dest, b"data").expect("write dest");

    // Destination is writable on disk.
    let meta = fs::metadata(&dest).expect("metadata");
    assert!(!meta.permissions().readonly(), "dest starts writable");
    let mtime = test_support::file_times::mtime_of(&meta);

    // Sender entry carries a read-only mode (owner-write bit 0o200 cleared);
    // every other preserved attribute matches the destination.
    let mut entry = FileEntry::new_file("ro.txt".into(), 4, 0o444);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());

    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);

    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "a read-only-only difference must be reported as changed"
    );

    // Applying the entry must re-stamp the read-only attribute.
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply from entry");
    let applied = fs::metadata(&dest).expect("re-stat");
    assert!(
        applied.permissions().readonly(),
        "read-only attribute must be applied to the destination"
    );

    // Now the destination matches: the quick-check reports unchanged.
    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(applied),
            crate::ModifyWindow::ZERO
        ),
        "matching read-only attribute must be reported as unchanged"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_ignores_perms_when_not_preserved() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("no-perms.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    // Permissions differ but preservation is disabled
    let mut entry = FileEntry::new_file("no-perms.txt".into(), 4, 0o777);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(true)
        .preserve_owner(true)
        .preserve_group(true);

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return true when perms differ but preservation is off"
    );
}

/// upstream: generator.c:502-511 perms_differ() - without --perms,
/// --executability must flag an executability-presence mismatch so the
/// receiver's quick-check skip path still runs the attribute pass. Before the
/// fix the network attr-only path left an up-to-date 0644 file at 0644 when
/// the source was 0755 under `-rtE`.
#[cfg(unix)]
#[test]
fn metadata_unchanged_detects_executability_presence_mismatch() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("exec-mismatch.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).expect("chmod dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let mut entry = FileEntry::new_file("exec-mismatch.txt".into(), 4, 0o755);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());

    // MetadataOptions::new() defaults preserve_permissions to true; -E
    // without -p means it must be explicitly off here, otherwise the perms
    // leg masks the executability leg and the test passes pre-fix.
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_executability(true)
        .preserve_times(true);

    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "executable source vs non-executable dest must force the attr pass"
    );

    // The reverse direction (source lost its exec bits) must also differ.
    let mut entry = FileEntry::new_file("exec-mismatch.txt".into(), 4, 0o600);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).expect("chmod dest");
    let meta = fs::metadata(&dest).expect("metadata");
    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "non-executable source vs executable dest must force the attr pass"
    );
}

/// upstream: generator.c:507-508 - perms_differ() under --executability
/// compares only exec-bit PRESENCE; read/write differences and matching
/// presence must not trigger the attribute pass, and non-regular entries are
/// never tweaked by dest_mode() (rsync.c:477 S_ISREG check).
#[cfg(unix)]
#[test]
fn metadata_unchanged_executability_ignores_matching_presence_and_non_files() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("exec-match.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o654)).expect("chmod dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_executability(true)
        .preserve_times(true);

    // Both sides executable (any exec bit counts) with differing rw bits.
    let mut entry = FileEntry::new_file("exec-match.txt".into(), 4, 0o700);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "matching exec presence must not force the attr pass"
    );

    // A directory whose exec presence differs is out of scope for -E.
    let dir = temp.path().join("subdir");
    fs::create_dir(&dir).expect("create dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o600)).expect("chmod dir");
    let dir_meta = fs::metadata(&dir).expect("dir metadata");
    let dir_mtime = test_support::file_times::mtime_of(&dir_meta);
    let mut dir_entry = FileEntry::new_directory("subdir".into(), 0o755);
    dir_entry.set_mtime(dir_mtime.unix_seconds(), dir_mtime.nanoseconds());
    assert!(
        metadata_unchanged(
            &dir_entry,
            &opts,
            &fast_io::EntryMetadata::from(dir_meta),
            crate::ModifyWindow::ZERO
        ),
        "-E never applies to directories"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_false_when_chmod_would_change_mode() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("chmod-changes.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o644)).expect("set perms");

    let meta = fs::metadata(&dest).expect("metadata");

    let entry = FileEntry::new_file("chmod-changes.txt".into(), 4, 0o644);

    // With --perms, u+x tweaks the flist mode 0o644 to 0o744 (flist.c:2039),
    // which differs from the destination's 0o644.
    let chmod = crate::ChmodModifiers::parse("u+x").expect("parse chmod");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .with_chmod(Some(chmod));

    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return false when the tweaked flist mode differs under --perms"
    );
}

/// Without `--perms`, `dest_mode()` (rsync.c:475-476) keeps an existing
/// destination's own permission bits - the `--chmod` tweak is discarded - so
/// the quick-check must report the metadata unchanged even though the tweak
/// would alter the mode.
#[cfg(unix)]
#[test]
fn metadata_unchanged_ignores_chmod_without_perms_on_existing_dest() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("chmod-no-perms.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o600)).expect("set perms");

    let meta = fs::metadata(&dest).expect("metadata");

    let entry = FileEntry::new_file("chmod-no-perms.txt".into(), 4, 0o644);

    let chmod = crate::ChmodModifiers::parse("u+x").expect("parse chmod");
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false)
        .with_chmod(Some(chmod));

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "an existing destination keeps its own bits when --perms is off"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_true_when_chmod_is_noop() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("chmod-noop.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o755)).expect("set perms");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let mut entry = FileEntry::new_file("chmod-noop.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    // u+x on a file that already has u+x is a no-op
    let chmod = crate::ChmodModifiers::parse("u+x").expect("parse chmod");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .preserve_owner(true)
        .preserve_group(true)
        .with_chmod(Some(chmod));

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return true when chmod modifier does not change mode"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_true_when_owner_override_matches() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("owner-match.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let mut entry = FileEntry::new_file("owner-match.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    // Set owner override to current UID - no actual change needed
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .with_owner_override(Some(meta.uid()));

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return true when owner override matches current uid"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_false_when_owner_override_differs() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("owner-differ.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let mut entry = FileEntry::new_file("owner-differ.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    // Set owner override to a different UID
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .super_mode(Some(true))
        .with_owner_override(Some(meta.uid() + 1));

    assert!(
        !metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return false when owner override differs from current uid"
    );
}

#[cfg(unix)]
#[test]
fn metadata_unchanged_returns_true_when_group_override_matches() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("group-match.txt");
    fs::write(&dest, b"data").expect("write dest");

    let meta = fs::metadata(&dest).expect("metadata");
    let mtime = test_support::file_times::mtime_of(&meta);

    let mut entry = FileEntry::new_file("group-match.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(mtime.unix_seconds(), mtime.nanoseconds());
    entry.set_uid(meta.uid());
    entry.set_gid(meta.gid());

    // Set group override to current GID - no actual change needed
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true)
        .with_group_override(Some(meta.gid()));

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "should return true when group override matches current gid"
    );
}

/// WHY: a push or pull asks this function whether a file of a reference directory
/// can stand for the source's.
///
/// An ordinary user's backup never has the owner of
/// somebody else's file, so counting it would copy the file at every backup.
#[cfg(unix)]
#[test]
fn metadata_unchanged_counts_only_ids_that_can_be_set() {
    use protocol::flist::FileEntry;

    /// No process is in this group.
    const FOREIGN: u32 = 4_000_000_000;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("ids.txt");
    fs::write(&dest, b"data").expect("write dest");
    let meta = fs::metadata(&dest).expect("metadata");
    let (uid, gid) = (meta.uid(), meta.gid());
    let found = fast_io::EntryMetadata::from(meta);

    for (entry_uid, entry_gid) in [(uid ^ 1, gid), (uid, FOREIGN)] {
        let mut entry = FileEntry::new_file("ids.txt".into(), 4, 0o644);
        entry.set_uid(entry_uid);
        entry.set_gid(entry_gid);
        for root in [false, true] {
            let options = MetadataOptions::new()
                .preserve_permissions(false)
                .preserve_times(false)
                .preserve_owner(true)
                .preserve_group(true)
                .super_mode(Some(root));
            assert_eq!(
                metadata_unchanged(&entry, &options, &found, crate::ModifyWindow::ZERO),
                !root,
                "{entry_uid}:{entry_gid}, root {root}"
            );
        }
    }
}

/// `metadata_unchanged` mirrors upstream `unchanged_attrs()`
/// (generator.c:552-590), which never compares atime. A differing atime must
/// not demote a `--link-dest` basis or turn an `--ignore-existing` notice into
/// "(attr change)".
#[cfg(unix)]
#[test]
fn metadata_unchanged_ignores_atime() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("atime-only.txt");
    fs::write(&dest, b"data").expect("write dest");
    let mtime = FileTime::from_unix_time(1_700_000_000, 0);
    set_file_times(
        &dest,
        FileTime::from_unix_time(1_600_000_000, 500_000_000),
        mtime,
    )
    .expect("set dest times");
    let meta = fs::metadata(&dest).expect("metadata");

    let mut entry = FileEntry::new_file("atime-only.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_atime(1_650_000_000);
    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);

    assert!(
        metadata_unchanged(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::ZERO
        ),
        "an atime-only difference is not an unchanged_attrs difference"
    );
}

/// Builds a file entry and a destination whose atime is `dest_atime`, with
/// matching whole-second mtimes, returning `(tempdir, dest, entry, stat)`.
#[cfg(unix)]
fn atime_fixture(
    dest_atime: FileTime,
    entry_atime: i64,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    protocol::flist::FileEntry,
    fs::Metadata,
) {
    let temp = test_support::create_tempdir();
    let dest = temp.path().join("atime.txt");
    fs::write(&dest, b"data").expect("write dest");
    set_file_times(
        &dest,
        dest_atime,
        FileTime::from_unix_time(1_700_000_000, 0),
    )
    .expect("set dest times");
    let meta = fs::metadata(&dest).expect("metadata");
    let mut entry =
        protocol::flist::FileEntry::new_file("atime.txt".into(), 4, meta.mode() & 0o7777);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_atime(entry_atime);
    (temp, dest, entry, meta)
}

#[cfg(unix)]
fn atime_of(path: &Path) -> (i64, i64) {
    let meta = fs::metadata(path).expect("metadata");
    (meta.atime(), meta.atime_nsec())
}

/// upstream: rsync.c:767-769 - the atime leg of set_file_attrs() compares
/// `same_time(st_atime, 0, file_atime, 0)`: whole seconds, window-aware, with
/// ATTRS_ACCURATE_TIME forcing the stamp and directories always skipped.
#[cfg(unix)]
#[test]
fn atime_needs_set_mirrors_set_file_attrs_atime_leg() {
    let opts = MetadataOptions::new().preserve_atimes(true);
    let accurate = AttrsFlags::ACCURATE_TIME;
    let none = AttrsFlags::empty();
    let w0 = crate::ModifyWindow::ZERO;

    let (_t, _d, entry, meta) =
        atime_fixture(FileTime::from_unix_time(1_650_000_000, 7), 1_650_000_000);
    assert!(
        !atime_needs_set(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta.clone()),
            w0,
            none
        ),
        "sub-second only: equal"
    );
    assert!(
        atime_needs_set(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta.clone()),
            w0,
            accurate
        ),
        "ACCURATE_TIME forces"
    );
    assert!(
        !atime_needs_set(
            &entry,
            &MetadataOptions::new(),
            &fast_io::EntryMetadata::from(meta.clone()),
            w0,
            accurate
        ),
        "no --atimes, no atime"
    );
    assert!(
        !atime_needs_set(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            w0,
            accurate | AttrsFlags::SKIP_ATIME
        ),
        "SKIP_ATIME wins"
    );

    let (_t, _d, entry, meta) =
        atime_fixture(FileTime::from_unix_time(1_649_999_999, 0), 1_650_000_000);
    assert!(
        atime_needs_set(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta.clone()),
            w0,
            none
        ),
        "whole seconds differ"
    );
    assert!(
        !atime_needs_set(
            &entry,
            &opts,
            &fast_io::EntryMetadata::from(meta),
            crate::ModifyWindow::from_secs(2),
            none
        ),
        "a positive --modify-window tolerates the drift"
    );

    let temp = test_support::create_tempdir();
    let dir_meta = fs::metadata(temp.path()).expect("dir metadata");
    let mut dir_entry = protocol::flist::FileEntry::new_directory("d".into(), 0o755);
    dir_entry.set_atime(1);
    assert!(
        !atime_needs_set(
            &dir_entry,
            &opts,
            &fast_io::EntryMetadata::from(dir_meta),
            w0,
            accurate
        ),
        "a directory is never atime-stamped (rsync.c:757 S_ISDIR)"
    );
}

/// upstream: generator.c:2726 passes ATTRS_ACCURATE_TIME on a -c match, so
/// rsync.c:769 re-stamps atime even when the stat taken before the checksum
/// read already matched. The read itself may have bumped atime since, so the
/// apply must not trust that stale stat to skip the utimes.
#[cfg(unix)]
#[test]
fn accurate_time_restamps_atime_despite_a_matching_stale_stat() {
    let (_t, dest, entry, stale) =
        atime_fixture(FileTime::from_unix_time(1_650_000_000, 0), 1_650_000_000);
    // The "checksum read" moved atime after the stat was taken.
    test_support::file_times::set_file_atime(&dest, FileTime::from_unix_time(1_690_000_000, 0))
        .expect("bump atime");

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    apply_metadata_with_attrs_flags(
        &dest,
        &entry,
        &opts,
        Some(stale.into()),
        AttrsFlags::ACCURATE_TIME,
    )
    .expect("apply");
    assert_eq!(atime_of(&dest), (1_650_000_000, 0));
}

/// upstream: rsync.c:749-750 sets only ATTRS_SKIP_MTIME without --times; the
/// atime leg (rsync.c:767-776) still runs, and set_times() writes the
/// destination's own mtime back unchanged.
#[cfg(unix)]
#[test]
fn skip_mtime_accurate_time_restamps_atime_and_keeps_mtime() {
    let (_t, dest, entry, stale) =
        atime_fixture(FileTime::from_unix_time(1_650_000_000, 0), 1_650_000_000);
    test_support::file_times::set_file_times(
        &dest,
        FileTime::from_unix_time(1_690_000_000, 0),
        FileTime::from_unix_time(1_700_000_000, 0),
    )
    .expect("bump atime");

    let opts = MetadataOptions::new().preserve_atimes(true);
    apply_metadata_with_attrs_flags(
        &dest,
        &entry,
        &opts,
        Some(stale.into()),
        AttrsFlags::SKIP_MTIME | AttrsFlags::ACCURATE_TIME,
    )
    .expect("apply");
    assert_eq!(atime_of(&dest), (1_650_000_000, 0));
    assert_eq!(fs::metadata(&dest).expect("meta").mtime(), 1_700_000_000);
}

/// Without ATTRS_ACCURATE_TIME a sub-second-only atime difference is equal
/// under rsync.c:769 `same_time(st_atime, 0, file_atime, 0)`, so the apply must
/// leave it alone rather than re-stamp nanoseconds away.
#[cfg(unix)]
#[test]
fn subsecond_atime_difference_is_not_restamped() {
    let (_t, dest, entry, stat) = atime_fixture(
        FileTime::from_unix_time(1_650_000_000, 500_000_000),
        1_650_000_000,
    );
    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, Some(stat.into()), AttrsFlags::empty())
        .expect("apply");
    assert_eq!(atime_of(&dest), (1_650_000_000, 500_000_000));
}

/// An atime of 0 (the epoch) is a real value on the wire, not "absent":
/// upstream skips the atime only for directories (rsync.c:751-752), so a file whose
/// sender atime is 0 gets it.
#[cfg(unix)]
#[test]
fn epoch_atime_is_stamped() {
    let (_t, dest, entry, stat) = atime_fixture(FileTime::from_unix_time(1_650_000_000, 0), 0);
    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    apply_metadata_with_attrs_flags(&dest, &entry, &opts, Some(stat.into()), AttrsFlags::empty())
        .expect("apply");
    assert_eq!(atime_of(&dest), (0, 0));
}

/// A directory entry is never atime-stamped, even under ATTRS_ACCURATE_TIME
/// and even if its entry somehow carries an atime (rsync.c:751-752).
#[cfg(unix)]
#[test]
fn directory_atime_is_never_stamped() {
    let temp = test_support::create_tempdir();
    let dir = temp.path().join("d");
    fs::create_dir(&dir).expect("mkdir");
    let original = FileTime::from_unix_time(1_650_000_000, 250_000_000);
    set_file_times(&dir, original, FileTime::from_unix_time(1_700_000_000, 0)).expect("times");
    let mut entry = protocol::flist::FileEntry::new_directory("d".into(), 0o755);
    entry.set_mtime(1_700_000_000, 0);
    entry.set_atime(1_600_000_000);

    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    for flags in [
        AttrsFlags::ACCURATE_TIME,
        AttrsFlags::SKIP_MTIME | AttrsFlags::ACCURATE_TIME,
    ] {
        apply_metadata_with_attrs_flags(&dir, &entry, &opts, None, flags).expect("apply");
        assert_eq!(atime_of(&dir), (1_650_000_000, 250_000_000), "{flags:?}");
    }
}

/// A destination dir whose mtime matches the entry to the second but not the
/// nanosecond.
fn subsecond_skewed_dir() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    protocol::flist::FileEntry,
    fs::Metadata,
) {
    let temp = test_support::create_tempdir();
    let dir = temp.path().join("d");
    fs::create_dir(&dir).expect("mkdir");
    test_support::file_times::set_file_mtime(
        &dir,
        FileTime::from_unix_time(1_700_000_000, 400_000_000),
    )
    .expect("set mtime");
    let meta = fs::metadata(&dir).expect("metadata");
    let mut entry = protocol::flist::FileEntry::new_directory("d".into(), 0o755);
    entry.set_mtime(1_700_000_000, 0);
    (temp, dir, entry, meta)
}

/// upstream: rsync.c:759 skips the utimes when same_mtime() holds, and without
/// ATTRS_ACCURATE_TIME that is util1.c:1867 same_time() under --modify-window:
/// a default (0) window compares whole seconds only. Re-stamping here would be
/// a utimes upstream never issues, which fails with EPERM for a non-owner.
#[test]
fn mtime_within_modify_window_is_not_restamped() {
    let (_t, dir, entry, stat) = subsecond_skewed_dir();
    let opts = MetadataOptions::new().with_modify_window(ModifyWindow::ZERO);
    apply_metadata_with_attrs_flags(&dir, &entry, &opts, Some(stat.into()), AttrsFlags::empty())
        .expect("apply");
    let actual = test_support::file_times::mtime_of(&fs::metadata(&dir).expect("meta"));
    assert_eq!(actual, FileTime::from_unix_time(1_700_000_000, 400_000_000));
}

/// upstream: rsync.c:503-504 - ATTRS_ACCURATE_TIME bypasses --modify-window and
/// demands the exact seconds and nanoseconds, so the sub-second skew is fixed.
#[test]
fn accurate_time_restamps_a_subsecond_mtime_skew() {
    let (_t, dir, entry, stat) = subsecond_skewed_dir();
    let opts = MetadataOptions::new().with_modify_window(ModifyWindow::ZERO);
    apply_metadata_with_attrs_flags(
        &dir,
        &entry,
        &opts,
        Some(stat.into()),
        AttrsFlags::ACCURATE_TIME,
    )
    .expect("apply");
    let actual = test_support::file_times::mtime_of(&fs::metadata(&dir).expect("meta"));
    assert_eq!(actual, FileTime::from_unix_time(1_700_000_000, 0));
}

/// Callers that never set a window keep nanosecond-exact stamping, so a
/// sub-second skew is still corrected.
#[test]
fn default_options_restamp_a_subsecond_mtime_skew() {
    let (_t, dir, entry, stat) = subsecond_skewed_dir();
    apply_metadata_with_attrs_flags(
        &dir,
        &entry,
        &MetadataOptions::new(),
        Some(stat.into()),
        AttrsFlags::empty(),
    )
    .expect("apply");
    let actual = test_support::file_times::mtime_of(&fs::metadata(&dir).expect("meta"));
    assert_eq!(actual, FileTime::from_unix_time(1_700_000_000, 0));
}

/// UTS-16.b: applying permissions through a destination path whose parent
/// component is a symlink to an outside directory must NOT chmod the
/// outside target. Upstream `syscall.c:do_chmod_at()` (rsync 3.4.3+)
/// opens the parent under `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` so a
/// symlink swapped into any parent component is rejected.
///
/// Regression coverage for the testsuite `chdir-symlink-race` failure on
/// the `-r --size-only into upload/ root` flavour: the symlinked
/// `subdir` was being chased by the path-based chmod, flipping the
/// outside sentinel from 0o600 to 0o666.
#[cfg(unix)]
#[test]
fn apply_permissions_from_entry_refuses_parent_symlink_escape() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let module = temp.path().join("module");
    let outside = temp.path().join("outside");
    fs::create_dir(&module).expect("create module");
    fs::create_dir(&outside).expect("create outside");

    // Outside-the-module sentinel the attacker is trying to chmod via
    // the symlink-traversed path.
    let outside_target = outside.join("target.txt");
    fs::write(&outside_target, b"OUTSIDE_SECRET_DATA").expect("write outside");
    fs::set_permissions(&outside_target, PermissionsExt::from_mode(0o600))
        .expect("set outside mode");

    // Attacker plants a symlink at module/subdir -> outside, then the
    // receiver tries to chmod module/subdir/target.txt (which resolves
    // to outside/target.txt via the symlink).
    std::os::unix::fs::symlink(&outside, module.join("subdir")).expect("plant symlink");

    let dest = module.join("subdir").join("target.txt");
    let entry = FileEntry::new_file("target.txt".into(), 19, 0o666);
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(false);

    let result = apply_metadata_from_file_entry(&dest, &entry, &opts);
    assert!(
        result.is_err(),
        "chmod through a symlinked parent must fail, not silently succeed"
    );

    let outside_mode = fs::metadata(&outside_target)
        .expect("stat outside")
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(
        outside_mode, 0o600,
        "outside file mode must remain 0o600 after refused chmod escape (got {outside_mode:o})"
    );
}

/// A destination with `alpha`, a symlink to `target`, and the file `a.txt`
/// (mode 600) in each of `dest/real` and `outside`.
#[cfg(unix)]
fn dirlink_fixture(target: &str) -> (tempfile::TempDir, MetadataOptions, fs::Metadata) {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("dest");
    for dir in ["dest/real", "outside"] {
        let dir = temp.path().join(dir);
        fs::create_dir_all(&dir).expect("create directory");
        fs::write(dir.join("a.txt"), b"alpha").expect("write file");
        fs::set_permissions(dir.join("a.txt"), PermissionsExt::from_mode(0o600)).expect("chmod");
    }
    std::os::unix::fs::symlink(target, dest.join("alpha")).expect("symlink alpha");
    let source = temp.path().join("source");
    fs::write(&source, b"alpha").expect("write source");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o644)).expect("source mode");
    let source_meta = fs::metadata(&source).expect("stat source");
    let options = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(false)
        .with_destination_root(Some(std::sync::Arc::new(crate::DestinationRoot::new(dest))));
    (temp, options, source_meta)
}

#[cfg(unix)]
fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("stat").permissions().mode() & 0o7777
}

/// With `--keep-dirlinks` a file is written behind a destination symlink that
/// stays inside the tree, and its mode lands there without any option saying so.
/// upstream: rsync.c:556 `held_dfd_for()`, syscall.c:3576 `ds_descend()`
#[cfg(unix)]
#[test]
fn a_file_behind_an_inside_directory_symlink_gets_its_mode() {
    let (temp, options, source) = dirlink_fixture("real");
    let file = temp.path().join("dest/alpha/a.txt");
    apply_file_metadata_with_options(&file, &source, &options).expect("chmod inside");
    assert_eq!(mode_of(&temp.path().join("dest/real/a.txt")), 0o644);
}

/// A directory that was swapped for a symlink out of the destination: the file
/// behind it belongs to somebody else and keeps its mode, `ELOOP` is reported.
/// upstream: syscall.c:3510-3513 `ds_descend()`
#[cfg(unix)]
#[test]
fn a_file_behind_a_leaving_directory_symlink_keeps_its_mode() {
    let (temp, options, source) = dirlink_fixture("../outside");
    let file = temp.path().join("dest/alpha/a.txt");
    apply_file_metadata_with_options(&file, &source, &options).expect_err("refused");
    assert_eq!(mode_of(&temp.path().join("outside/a.txt")), 0o600);
}

/// `--insecure-links` turns the confinement off for the attributes too.
/// upstream: syscall.c:145-146 `secure_relpath_active()`
#[cfg(unix)]
#[test]
fn insecure_links_follows_a_leaving_directory_symlink() {
    use fast_io::confinement::{LocalInsecureLinks, install_local_session};

    let (temp, options, source) = dirlink_fixture("../outside");
    let file = temp.path().join("dest/alpha/a.txt");
    install_local_session(LocalInsecureLinks::from_local_flag(true), None);
    let applied = apply_file_metadata_with_options(&file, &source, &options);
    install_local_session(LocalInsecureLinks::default(), None);
    applied.expect("followed");
    assert_eq!(mode_of(&temp.path().join("outside/a.txt")), 0o644);
}

/// The directory that `--keep-dirlinks` leaves behind a symlink keeps its own
/// mode and time. The refused mode is an error; the time goes to the symlink.
/// upstream: syscall.c:2162 `do_fchmodat_nofollow()`, util1.c:126 `set_times()`
#[cfg(unix)]
#[test]
fn a_directory_behind_a_symlink_keeps_its_mode_and_time() {
    assert_eq!(
        apply_directory_to_symlink(false, false),
        (false, 0o755, REAL_TIME, SOURCE_TIME)
    );
}

/// Applies a source directory (mode 711, time in 2001) to `name` in the
/// fixture's destination and returns the outcome with the resulting mode and
/// time of `dest/real` and the time of the symlink itself.
#[cfg(unix)]
fn apply_directory_to_symlink(insecure: bool, root: bool) -> (bool, u32, FileTime, FileTime) {
    use fast_io::confinement::{LocalInsecureLinks, install_local_session};
    use std::os::unix::fs::PermissionsExt;
    use test_support::file_times::{mtime_of, set_file_mtime, set_symlink_file_times};

    let (temp, options, _) = dirlink_fixture("real");
    let (real, link) = (
        temp.path().join("dest/real"),
        temp.path().join("dest/alpha"),
    );
    let source = temp.path().join("source.d");
    fs::create_dir(&source).expect("create source");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o711)).expect("chmod");
    fs::set_permissions(&real, PermissionsExt::from_mode(0o755)).expect("chmod");
    set_file_mtime(&source, SOURCE_TIME).expect("time");
    set_file_mtime(&real, REAL_TIME).expect("time");
    set_symlink_file_times(&link, LINK_TIME, LINK_TIME).expect("time");
    let options = options.preserve_times(true);
    let options = if root {
        options.with_destination_root(Some(std::sync::Arc::new(crate::DestinationRoot::new(
            link.clone(),
        ))))
    } else {
        options
    };

    install_local_session(LocalInsecureLinks::from_local_flag(insecure), None);
    let source = fs::metadata(&source).expect("stat source");
    let applied = apply_directory_metadata_with_options(&link, &source, options, None);
    install_local_session(LocalInsecureLinks::default(), None);
    (
        applied.is_ok(),
        mode_of(&real),
        mtime_of(&fs::metadata(&real).expect("stat")),
        mtime_of(&fs::symlink_metadata(&link).expect("lstat")),
    )
}

#[cfg(unix)]
const SOURCE_TIME: FileTime = FileTime::from_unix_time(1_000_000_000, 0);
#[cfg(unix)]
const REAL_TIME: FileTime = FileTime::from_unix_time(1_010_000_000, 0);
#[cfg(unix)]
const LINK_TIME: FileTime = FileTime::from_unix_time(1_020_000_000, 0);

/// The destination argument may be a symlink to a directory. That directory is
/// the root of the transfer and gets the source's mode and time; the symlink
/// keeps its own time.
/// upstream: main.c:810 `change_dir()`; the root's attributes go to `.`
#[cfg(unix)]
#[test]
fn a_symlinked_destination_root_gets_the_attributes() {
    for insecure in [false, true] {
        assert_eq!(
            apply_directory_to_symlink(insecure, true),
            (true, 0o711, SOURCE_TIME, LINK_TIME),
            "insecure-links {insecure}"
        );
    }
}

/// Below the root the opt-out follows the name for the mode only.
/// upstream: syscall.c:2329 `do_chmod_at()` ends in `chmod()`, while
/// util1.c:126 `set_times()` never follows
#[cfg(unix)]
#[test]
fn insecure_links_reaches_a_directory_symlink_for_the_mode_only() {
    assert_eq!(
        apply_directory_to_symlink(true, false),
        (true, 0o711, REAL_TIME, SOURCE_TIME)
    );
}

/// The operator-named destination ROOT is followed even without
/// `--insecure-links`.
///
/// upstream: `main.c:810` resolves the destination exactly once via
/// `change_dir(dest_path, CD_NORMAL)` - a plain `chdir` for a non-daemon
/// receiver - and then works relative to it, so the root never reappears as a
/// path component and the per-entry syscalls always meet a real directory
/// (`do_lchown` is a bare `lchown(2)` with no sandbox at all). oc keeps
/// absolute paths, so without this the root re-enters the dirfd walk on every
/// entry and is refused.
///
/// This is the exact companion of
/// `a_file_behind_a_leaving_directory_symlink_keeps_its_mode` above, which pins
/// the other half of the rule: a CHILD of the destination root that leaves it
/// stays refused. Only the root itself is operator-named, so only the root is
/// trusted.
#[cfg(unix)]
#[test]
fn operator_destination_root_symlink_is_followed() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let real = temp.path().join("real");
    fs::create_dir(&real).expect("create real");

    // The operator's destination argument IS the symlink.
    let dest_root = temp.path().join("backup");
    std::os::unix::fs::symlink(&real, &dest_root).expect("symlink dest root");

    let source = temp.path().join("a.txt");
    fs::write(&source, b"alpha").expect("write source");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o644)).expect("source mode");

    // Directly under the root - the only depth the two-level walk inspects.
    let dest_file = dest_root.join("a.txt");
    fs::write(&dest_file, b"alpha").expect("write dest through the root symlink");
    fs::set_permissions(&dest_file, PermissionsExt::from_mode(0o600)).expect("dest mode");

    let source_meta = fs::metadata(&source).expect("stat source");
    let options = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(false)
        .with_destination_root(Some(std::sync::Arc::new(crate::DestinationRoot::new(
            dest_root,
        ))));

    apply_file_metadata_with_options(&dest_file, &source_meta, &options)
        .expect("the operator's own destination root must be followed");

    let landed_mode = fs::metadata(real.join("a.txt"))
        .expect("stat real/a.txt")
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(
        landed_mode, 0o644,
        "the chmod must land through the root symlink on real/a.txt (got {landed_mode:o})",
    );
}

/// A mode change behind a directory symlink succeeds on Windows, where it sets
/// at most the read-only attribute.
#[cfg(windows)]
#[test]
fn a_file_behind_a_directory_symlink_accepts_its_mode() {
    let temp = test_support::create_tempdir();
    let real = temp.path().join("real");
    fs::create_dir(&real).expect("create real");
    fs::create_dir(temp.path().join("dest")).expect("create dest");
    let link = temp.path().join("dest").join("alpha");
    std::os::windows::fs::symlink_dir(&real, &link).expect("symlink_dir alpha");
    let source = temp.path().join("a.txt");
    fs::write(&source, b"alpha").expect("write source");
    fs::write(link.join("a.txt"), b"alpha").expect("write dest through symlink");

    let options = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(false);
    let source_meta = fs::metadata(&source).expect("stat source");
    apply_file_metadata_with_options(&link.join("a.txt"), &source_meta, &options)
        .expect("apply through the symlink");
    assert!(real.join("a.txt").is_file());
}

// Mirrors upstream rsync's `change_uid`/`change_gid` privilege gates
// (rsync.c:667): a non-root process must not attempt to set a file's owner
// uid, and may only set its group to one it belongs to. Before this gate,
// oc-rsync attempted the chown unconditionally and surfaced the resulting
// EPERM as a fatal exit-code-23 error (e.g. under `-aR` when an implied parent
// directory is owned by root).
#[cfg(unix)]
#[test]
fn non_root_ownership_gate_drops_owner_keeps_member_group() {
    if rustix::process::geteuid().is_root() {
        // As root the gate is a no-op; root behaviour is exercised by the
        // geteuid()==0 chown tests above.
        return;
    }

    let owner = Some(0);
    let group = Some(rustix::process::getegid().as_raw());

    let gated_owner = super::ownership::gate_preserved_owner(owner, false);
    let gated_group = super::ownership::gate_preserved_group(group, false);

    assert!(
        gated_owner.is_none(),
        "non-root must not attempt to set the owner uid"
    );
    assert!(
        gated_group.is_some(),
        "non-root may set the group to its own effective gid"
    );
}

// Task #168 regression coverage: directory permissions without -p over the
// entry/network path, atime omission without --atimes, directory atime skip,
// inherited setgid preservation, and zeroed atime nanoseconds under --atimes.

#[cfg(unix)]
#[test]
fn dir_without_perms_over_entry_path_lands_source_mode() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dir = temp.path().join("d");
    fs::create_dir(&dir).expect("create dir");
    // Simulate the receiver's mkdirat(0o777) umask-default result.
    fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).expect("chmod 0755");

    let entry = FileEntry::new_directory("d".into(), 0o700);
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false);
    apply_metadata_from_file_entry(&dir, &entry, &opts).expect("apply dir entry");

    // upstream: generator.c:2292 + rsync.c:489 - a new directory
    // without -p lands the source mode masked by dflt_perms, so a 0700 source
    // dir stays 0700 rather than the mkdir umask default 0755.
    assert_eq!(
        current_mode(&dir) & 0o777,
        0o700,
        "new directory without -p must land the source mode, not 0755"
    );
}

#[cfg(unix)]
#[test]
fn dir_without_perms_over_entry_path_keeps_existing_dir_mode() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let dir = temp.path().join("d");
    fs::create_dir(&dir).expect("create dir");
    fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)).expect("chmod 0700");
    let pre_transfer = fs::metadata(&dir).expect("pre-transfer stat");

    let entry = FileEntry::new_directory("d".into(), 0o777);
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false);
    // pre_transfer = Some means the dir already existed: upstream keeps its own
    // permission bits (dest_mode exists=true), never rewriting them.
    apply_metadata_with_pre_transfer_stat(&dir, &entry, &opts, None, Some(pre_transfer.into()))
        .expect("apply dir entry");

    assert_eq!(
        current_mode(&dir) & 0o777,
        0o700,
        "an existing directory without -p must keep its own permission bits"
    );
}

#[test]
fn entry_path_omits_atime_without_atimes() {
    use protocol::flist::FileEntry;

    let temp = test_support::create_tempdir();
    let dest = temp.path().join("f.txt");
    fs::write(&dest, b"data").expect("write dest");
    let before = test_support::file_times::atime_of(&fs::metadata(&dest).expect("pre meta"));

    let mut entry = FileEntry::new_file("f.txt".into(), 4, 0o644);
    entry.set_mtime(1_600_000_000, 0);
    entry.set_atime(1_650_000_000);

    let opts = MetadataOptions::new().preserve_times(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply entry");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_atime = test_support::file_times::atime_of(&dest_meta);
    let dest_mtime = test_support::file_times::mtime_of(&dest_meta);
    // upstream: rsync.c:751-752 - without --atimes the access time is left
    // unchanged (UTIME_OMIT); only the mtime is written.
    assert_eq!(
        dest_mtime,
        FileTime::from_unix_time(1_600_000_000, 0),
        "mtime must be written from the entry"
    );
    assert_eq!(
        dest_atime, before,
        "atime must be left unchanged without --atimes"
    );
    assert_ne!(
        dest_atime.unix_seconds(),
        1_650_000_000,
        "atime must not be clobbered with the entry atime without --atimes"
    );
}

#[cfg(unix)]
#[test]
fn setgid_parent_new_dir_keeps_inherited_sgid() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let parent = temp.path().join("sgid-parent");
    fs::create_dir(&parent).expect("create parent");
    // Mark the parent setgid so a child directory inherits S_ISGID at mkdir.
    fs::set_permissions(&parent, PermissionsExt::from_mode(0o2755)).expect("chmod g+s parent");

    let child = parent.join("child");
    fs::create_dir(&child).expect("create child");

    // Only meaningful when the filesystem propagated the setgid bit at mkdir.
    let inherited = fs::metadata(&child)
        .expect("stat child")
        .permissions()
        .mode()
        & 0o2000
        != 0;
    if !inherited {
        return;
    }

    let entry = FileEntry::new_directory("child".into(), 0o755);
    let opts = MetadataOptions::new()
        .preserve_permissions(false)
        .preserve_times(false);
    apply_metadata_from_file_entry(&child, &entry, &opts).expect("apply dir entry");

    // upstream: rsync.c:653-657 - a freshly-created dir keeps an inherited
    // S_ISGID even though dest_mode() strips it from the non-preserved mode.
    assert_ne!(
        current_mode(&child) & 0o2000,
        0,
        "inherited setgid must be preserved on a new directory without -p"
    );
}

#[cfg(unix)]
#[test]
fn local_atimes_zeroes_atime_nsec() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("src.txt");
    let dest = temp.path().join("dst.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");

    let atime = FileTime::from_unix_time(1_700_000_000, 123_456_789);
    let mtime = FileTime::from_unix_time(1_700_000_100, 0);
    set_file_times(&source, atime, mtime).expect("set source times");

    let metadata = fs::metadata(&source).expect("metadata");
    let opts = MetadataOptions::new()
        .preserve_times(true)
        .preserve_atimes(true);
    apply_file_metadata_with_options(&dest, &metadata, &opts).expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let dest_atime = test_support::file_times::atime_of(&dest_meta);
    // upstream: rsync.c:772 - the applied access time's nanosecond field is 0.
    assert_eq!(
        dest_atime.unix_seconds(),
        1_700_000_000,
        "atime seconds preserved"
    );
    assert_eq!(
        dest_atime.nanoseconds(),
        0,
        "upstream zeroes the atime nanosecond field"
    );
}

// Symlink-mode application only exists where the OS can chmod a link
// (`CAN_CHMOD_SYMLINK` = macOS/BSD). The two tests below encode WHY it matters:
// a receiver/local-copy that reports a `p` column for a symlink must also apply
// that mode, or report and action would drift (upstream rsync.c:837-853 chmods
// every file type; syscall.c:2125 do_chmod() uses lchmod/setattrlist for
// symlinks). They fail on pre-fix code, which skipped the symlink chmod.
#[cfg(target_os = "macos")]
#[test]
fn symlink_own_mode_applied_from_entry_under_preserve_perms() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::{PermissionsExt, symlink};

    assert!(
        crate::CAN_CHMOD_SYMLINK,
        "macOS must advertise symlink chmod support"
    );

    let temp = test_support::create_tempdir();
    let target = temp.path().join("target.txt");
    let link = temp.path().join("link");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &link).expect("create link");

    // Seed the link at a mode that differs from the sender's, so a correct
    // apply is observable as a state change rather than a no-op.
    fast_io::secure_chmod_at(&link, 0o777, false).expect("seed link mode");
    assert_eq!(
        fs::symlink_metadata(&link).unwrap().permissions().mode() & 0o7777,
        0o777
    );

    let mut entry = FileEntry::new_symlink("link".into(), 0o777, "target.txt".into());
    entry.set_mode(0o120741);

    super::apply_symlink_metadata_from_entry(
        &link,
        &entry,
        &MetadataOptions::new().preserve_permissions(true),
    )
    .expect("apply symlink metadata");

    assert_eq!(
        fs::symlink_metadata(&link).unwrap().permissions().mode() & 0o7777,
        0o741,
        "the link's own mode must track the sender under -p"
    );
    // The chmod must not have followed the link into its target.
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o644,
        "the symlink chmod must not touch the target file"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn symlink_own_mode_applied_from_source_metadata_local_copy() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = test_support::create_tempdir();
    let target = temp.path().join("t.txt");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &src).expect("create src link");
    symlink(&target, &dst).expect("create dst link");

    fast_io::secure_chmod_at(&src, 0o714, false).expect("seed src mode");
    fast_io::secure_chmod_at(&dst, 0o777, false).expect("seed dst mode");

    let src_meta = fs::symlink_metadata(&src).expect("src link metadata");
    super::apply_symlink_metadata_with_options(
        &dst,
        &src_meta,
        &MetadataOptions::new().preserve_permissions(true),
    )
    .expect("apply symlink metadata");

    assert_eq!(
        fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o7777,
        0o714,
        "local-copy must carry the source link's own mode where the OS allows"
    );
}

// A `--chmod` spec must never reach a symlink's own mode. Upstream tweaks a
// mode with `tweak_mode()` at exactly three sites and every one is gated on
// `!S_ISLNK`:
//
//   flist.c:2039-2040  send_file_name()   - the sender's flist rewrite
//   flist.c:1244-1245    recv_file_entry()  - the receiver's flist read
//   rsync.c:659-660    set_file_attrs()   - the daemon `outgoing chmod`
//
// so `set_file_attrs()` (rsync.c:517 `mode_t new_mode = file->mode;`) chmods a
// link to the mode the `-p` / `-E` compare produced and nothing else. Measured
// against the pinned 3.5.0 binary on macOS: `-a --chmod=go-rwx` over a
// `link -> file.txt` seeded at 0755 leaves the destination link at 0755, while
// the same run drops the regular file to 0600 and the directory to 0700.
//
// These tests only have a subject where the OS can chmod a link at all
// (`CAN_CHMOD_SYMLINK` = macOS/BSD); on Linux the whole arm is compiled out and
// this surface does not exist.
#[cfg(target_os = "macos")]
#[test]
fn symlink_chmod_spec_is_ignored_without_preserve_perms_local_copy() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = test_support::create_tempdir();
    let target = temp.path().join("t.txt");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &src).expect("create src link");
    symlink(&target, &dst).expect("create dst link");

    fast_io::secure_chmod_at(&src, 0o714, false).expect("seed src mode");
    fast_io::secure_chmod_at(&dst, 0o777, false).expect("seed dst mode");

    let chmod = crate::ChmodModifiers::parse("go-rwx").expect("parse chmod");
    let src_meta = fs::symlink_metadata(&src).expect("src link metadata");
    super::apply_symlink_metadata_with_options(
        &dst,
        &src_meta,
        &MetadataOptions::new()
            .preserve_permissions(false)
            .with_chmod(Some(chmod)),
    )
    .expect("apply symlink metadata");

    assert_eq!(
        fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o7777,
        0o777,
        "--chmod alone must not touch a link's mode (upstream flist.c:2039-2040 \
         gates the tweak on !S_ISLNK); the link must keep its own 0o777"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn symlink_chmod_spec_does_not_compose_with_preserve_perms_local_copy() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = test_support::create_tempdir();
    let target = temp.path().join("t.txt");
    let src = temp.path().join("src");
    let dst = temp.path().join("dst");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &src).expect("create src link");
    symlink(&target, &dst).expect("create dst link");

    fast_io::secure_chmod_at(&src, 0o714, false).expect("seed src mode");
    fast_io::secure_chmod_at(&dst, 0o777, false).expect("seed dst mode");

    let chmod = crate::ChmodModifiers::parse("go-rwx").expect("parse chmod");
    let src_meta = fs::symlink_metadata(&src).expect("src link metadata");
    super::apply_symlink_metadata_with_options(
        &dst,
        &src_meta,
        &MetadataOptions::new()
            .preserve_permissions(true)
            .with_chmod(Some(chmod)),
    )
    .expect("apply symlink metadata");

    assert_eq!(
        fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o7777,
        0o714,
        "under -p the link takes the SOURCE link's bits verbatim; layering \
         go-rwx on top would have produced 0o700"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn symlink_chmod_spec_does_not_compose_with_preserve_perms_from_entry() {
    use protocol::flist::FileEntry;
    use std::os::unix::fs::{PermissionsExt, symlink};

    // The receiver path already ignores `--chmod` for a link; pin it so the two
    // paths keep sharing the one rule in `permissions::symlink_target_mode`.
    let temp = test_support::create_tempdir();
    let target = temp.path().join("target.txt");
    let link = temp.path().join("link");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &link).expect("create link");
    fast_io::secure_chmod_at(&link, 0o777, false).expect("seed link mode");

    let mut entry = FileEntry::new_symlink("link".into(), 0o777, "target.txt".into());
    entry.set_mode(0o120741);

    let chmod = crate::ChmodModifiers::parse("go-rwx").expect("parse chmod");
    super::apply_symlink_metadata_from_entry(
        &link,
        &entry,
        &MetadataOptions::new()
            .preserve_permissions(true)
            .with_chmod(Some(chmod)),
    )
    .expect("apply symlink metadata");

    assert_eq!(
        fs::symlink_metadata(&link).unwrap().permissions().mode() & 0o7777,
        0o741,
        "the receiver path must chmod the link to the sender's bits, untweaked"
    );
}

/// Non-vacuity control for the two `--chmod`-on-a-link tests above: the very
/// same `go-rwx` spec, on a REGULAR file, MUST still strip the group/other
/// bits. Without this a broken `ChmodModifiers::parse` would make the symlink
/// pins pass for the wrong reason.
#[cfg(unix)]
#[test]
fn chmod_spec_used_by_the_symlink_pins_still_tweaks_a_regular_file() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let src = temp.path().join("src.txt");
    let dst = temp.path().join("dst.txt");
    fs::write(&src, b"data").expect("write src");
    fs::write(&dst, b"data").expect("write dst");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o714)).expect("chmod src");
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o777)).expect("chmod dst");

    let chmod = crate::ChmodModifiers::parse("go-rwx").expect("parse chmod");
    let src_meta = fs::metadata(&src).expect("src metadata");
    super::apply_file_metadata_with_options(
        &dst,
        &src_meta,
        &MetadataOptions::new()
            .preserve_permissions(true)
            .with_chmod(Some(chmod)),
    )
    .expect("apply file metadata");

    assert_eq!(
        fs::metadata(&dst).unwrap().permissions().mode() & 0o7777,
        0o700,
        "the go-rwx spec must be live: a regular file DOES get tweaked"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn symlink_own_mode_is_noop_on_linux() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    // On Linux a symlink's st_mode is a fixed 0o777 and fchmodat rejects
    // AT_SYMLINK_NOFOLLOW, so the capability const is false and the apply must
    // neither error nor change anything - report and action stay silent as one.
    const { assert!(!crate::CAN_CHMOD_SYMLINK) };

    let temp = test_support::create_tempdir();
    let target = temp.path().join("t.txt");
    let dst = temp.path().join("dst");
    fs::write(&target, b"data").expect("write target");
    symlink(&target, &dst).expect("create dst link");

    let src_meta = fs::symlink_metadata(&dst).expect("dst link metadata");
    super::apply_symlink_metadata_with_options(
        &dst,
        &src_meta,
        &MetadataOptions::new().preserve_permissions(true),
    )
    .expect("apply must be a no-op, not an error, on Linux");

    assert_eq!(
        fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o7777,
        0o777,
        "a Linux symlink keeps its fixed 0o777 mode"
    );
}

/// upstream: rsync.c:797-819 - `set_file_attrs()` applies the times before the
/// rsync.c:837-853 chmod, so a target mode that forbids owner-write can never
/// block the utimes that precede it. The local-copy (`fs::Metadata`-based) file
/// arm must land BOTH the requested mtime AND the read-only mode; a chmod-first
/// order would leave the mtime unset on any platform whose time-set needs write
/// access (the non-Unix `filetime` arm opens the file).
#[cfg(unix)]
#[test]
fn apply_file_metadata_sets_times_before_readonly_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("ro-source.txt");
    let dest = temp.path().join("ro-dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o444)).expect("chmod source");
    let mtime = FileTime::from_unix_time(1_700_000_000, 123_456_789);
    set_file_times(&source, mtime, mtime).expect("set source times");
    // Start writable so the outcome depends only on the apply ordering.
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o644)).expect("seed dest perms");

    let metadata = fs::metadata(&source).expect("source metadata");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    apply_file_metadata_with_options(&dest, &metadata, &opts).expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(
        test_support::file_times::mtime_of(&dest_meta),
        mtime,
        "mtime must survive: times are set before the read-only chmod"
    );
    assert_eq!(current_mode(&dest) & 0o777, 0o444);
}

/// Order pin for the local-copy file arm: on a missing destination the FIRST
/// failing attribute operation names itself in the error. upstream
/// `set_file_attrs()` reaches its times set (rsync.c:797-819) before its chmod
/// (rsync.c:837-853), so the reported failure must be the timestamps one -
/// a permissions-flavoured error here means the chmod ran first.
#[cfg(unix)]
#[test]
fn apply_file_metadata_reports_times_failure_before_chmod() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("order-source.txt");
    fs::write(&source, b"data").expect("write source");
    let metadata = fs::metadata(&source).expect("source metadata");

    let missing = temp.path().join("missing-dest.txt");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    let error = apply_file_metadata_with_options(&missing, &metadata, &opts)
        .expect_err("apply on a missing destination must fail");
    assert!(
        error.to_string().contains("preserve timestamps"),
        "times must be attempted before the chmod; got: {error}"
    );
}

/// Directory counterpart of the read-only ordering pin: an `r-x` (0o555)
/// target mode and the source mtime must BOTH land. upstream: rsync.c:797-819
/// (times) before rsync.c:837-853 (chmod).
#[cfg(unix)]
#[test]
fn apply_directory_metadata_sets_times_before_readonly_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("ro-src-dir");
    let dest = temp.path().join("ro-dst-dir");
    fs::create_dir(&source).expect("mkdir source");
    fs::create_dir(&dest).expect("mkdir dest");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o555)).expect("chmod source");
    let mtime = FileTime::from_unix_time(1_700_000_200, 42_000_000);
    set_file_times(&source, mtime, mtime).expect("set source times");

    let pre = fs::metadata(&dest).expect("pre-transfer dest metadata");
    let metadata = fs::metadata(&source).expect("source metadata");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    apply_directory_metadata_with_options(
        &dest,
        &metadata,
        opts,
        Some(&fast_io::EntryMetadata::from(pre)),
    )
    .expect("apply directory metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    let landed_mtime = test_support::file_times::mtime_of(&dest_meta);
    let landed_mode = current_mode(&dest) & 0o777;
    // Restore writability so tempdir cleanup can remove the tree.
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o755)).expect("unlock dest");
    assert_eq!(
        landed_mtime, mtime,
        "directory mtime must survive: times are set before the r-x chmod"
    );
    assert_eq!(landed_mode, 0o555);
}

/// Order pin for the local-copy directory arm, mirroring
/// [`apply_file_metadata_reports_times_failure_before_chmod`]: the missing
/// destination must be reported by the times set, which upstream reaches
/// (rsync.c:797-819) before the chmod (rsync.c:837-853).
#[cfg(unix)]
#[test]
fn apply_directory_metadata_reports_times_failure_before_chmod() {
    let temp = test_support::create_tempdir();
    let source = temp.path().join("order-src-dir");
    fs::create_dir(&source).expect("mkdir source");
    let metadata = fs::metadata(&source).expect("source metadata");

    let missing = temp.path().join("missing-dst-dir");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    let error = apply_directory_metadata_with_options(&missing, &metadata, opts, None)
        .expect_err("apply on a missing destination must fail");
    assert!(
        error.to_string().contains("preserve timestamps"),
        "times must be attempted before the chmod; got: {error}"
    );
}

/// fd-arm counterpart of the read-only ordering pin: `futimens` and `fchmod`
/// must run in upstream's times-then-chmod order (rsync.c:797-819 before
/// rsync.c:837-853) and both attributes must land.
#[cfg(unix)]
#[test]
fn apply_file_metadata_with_fd_sets_times_before_readonly_chmod() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("fd-ro-source.txt");
    let dest = temp.path().join("fd-ro-dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o444)).expect("chmod source");
    let mtime = FileTime::from_unix_time(1_700_000_300, 7_000_000);
    set_file_times(&source, mtime, mtime).expect("set source times");

    let metadata = fs::metadata(&source).expect("source metadata");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    let file = fs::File::open(&dest).expect("open dest");
    apply_file_metadata_with_fd(&dest, &metadata, &opts, file.as_fd()).expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(
        test_support::file_times::mtime_of(&dest_meta),
        mtime,
        "mtime must survive: times are set before the read-only chmod"
    );
    assert_eq!(current_mode(&dest) & 0o777, 0o444);
}

/// if-changed-arm counterpart of the read-only ordering pin.
#[cfg(unix)]
#[test]
fn apply_file_metadata_if_changed_sets_times_before_readonly_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_support::create_tempdir();
    let source = temp.path().join("ic-ro-source.txt");
    let dest = temp.path().join("ic-ro-dest.txt");
    fs::write(&source, b"data").expect("write source");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&source, PermissionsExt::from_mode(0o444)).expect("chmod source");
    let mtime = FileTime::from_unix_time(1_700_000_400, 9_000_000);
    set_file_times(&source, mtime, mtime).expect("set source times");
    fs::set_permissions(&dest, PermissionsExt::from_mode(0o644)).expect("seed dest perms");

    let existing = fs::metadata(&dest).expect("existing dest metadata");
    let metadata = fs::metadata(&source).expect("source metadata");
    let opts = MetadataOptions::new()
        .preserve_permissions(true)
        .preserve_times(true);
    apply_file_metadata_if_changed(
        &dest,
        &metadata,
        &fast_io::EntryMetadata::from(existing),
        &opts,
    )
    .expect("apply metadata");

    let dest_meta = fs::metadata(&dest).expect("dest metadata");
    assert_eq!(
        test_support::file_times::mtime_of(&dest_meta),
        mtime,
        "mtime must survive: times are set before the read-only chmod"
    );
    assert_eq!(current_mode(&dest) & 0o777, 0o444);
}

/// Reports whether the filesystem under `dir` accepts user xattrs; the
/// fake-super tests skip when it does not.
#[cfg(all(unix, feature = "xattr"))]
fn fake_super_xattrs_supported(dir: &Path) -> bool {
    let probe = dir.join(".fake_super_probe");
    fs::write(&probe, b"").expect("write probe");
    let supported = xattr::set(&probe, "user.probe", b"1").is_ok();
    fs::remove_file(&probe).expect("remove probe");
    supported
}

// upstream: rsync.c:732-734 - set_file_attrs() calls set_stat_xattr() for
// every file under am_root < 0, so a receive without --owner or --group
// still records the mode, with ids of 0. A receiver that records nothing
// loses the 0444 mode, which only the %stat can carry.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_entry_records_the_stat_without_owner_or_group() {
    use crate::fake_super::{FakeSuperStat, load_fake_super};
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;
    let temp = test_support::create_tempdir();
    if !fake_super_xattrs_supported(temp.path()) {
        return;
    }
    let dest = temp.path().join("ro.txt");
    fs::write(&dest, b"data").expect("write dest");
    let mut entry = FileEntry::new_file("ro.txt".into(), 4, 0o100_444);
    entry.set_uid(4242);
    entry.set_gid(4343);
    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(false)
        .preserve_group(false)
        .preserve_permissions(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply with fake-super");
    assert_eq!(
        fs::metadata(&dest).expect("stat dest").permissions().mode() & 0o7777,
        0o644,
        "the real mode gains owner rw (xattrs.c:1365-1367)"
    );
    assert_eq!(
        load_fake_super(&dest).expect("read %stat"),
        Some(FakeSuperStat {
            mode: 0o100_444,
            uid: 0,
            gid: 0,
            rdev: None,
        }),
        "an unpreserved id is recorded as 0"
    );
}

// upstream: xattrs.c:1387-1397 - when the real mode, owner and group already
// carry the intended stat, set_stat_xattr() writes none and removes a stale
// one. A daemon `fake super = yes` module used to keep `100644 0,0 uid:gid`
// on every same-owner 0644 file.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_entry_removes_a_redundant_stat() {
    use crate::fake_super::{FakeSuperStat, load_fake_super, store_fake_super};
    use protocol::flist::FileEntry;
    use std::os::unix::fs::PermissionsExt;
    let temp = test_support::create_tempdir();
    if !fake_super_xattrs_supported(temp.path()) {
        return;
    }
    let dest = temp.path().join("plain.txt");
    fs::write(&dest, b"data").expect("write dest");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).expect("chmod dest");
    let owner = fs::metadata(&dest).expect("stat dest");
    let stale = FakeSuperStat {
        mode: 0o100_600,
        uid: owner.uid(),
        gid: owner.gid(),
        rdev: None,
    };
    store_fake_super(&dest, &stale).expect("plant a stale %stat");
    let mut entry = FileEntry::new_file("plain.txt".into(), 4, 0o100_644);
    entry.set_uid(owner.uid());
    entry.set_gid(owner.gid());
    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(true)
        .preserve_group(true)
        .preserve_permissions(true);
    apply_metadata_from_file_entry(&dest, &entry, &opts).expect("apply with fake-super");
    assert_eq!(
        load_fake_super(&dest).expect("read %stat"),
        None,
        "a same-owner 0644 file is represented by its real stat"
    );
}

// The local-copy path records the stat after forcing owner rw, as
// set_stat_xattr() does, so a 0444 destination does not refuse the xattr
// write, and an unpreserved id is recorded as 0.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_local_copy_records_the_stat_of_a_read_only_file() {
    use crate::fake_super::{FakeSuperStat, load_fake_super};
    use std::os::unix::fs::PermissionsExt;
    let temp = test_support::create_tempdir();
    if !fake_super_xattrs_supported(temp.path()) {
        return;
    }
    let src = temp.path().join("src.txt");
    let dst = temp.path().join("dst.txt");
    fs::write(&src, b"data").expect("write src");
    fs::write(&dst, b"data").expect("write dst");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).expect("chmod src");
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o444)).expect("chmod dst");
    let src_meta = fs::metadata(&src).expect("stat src");
    let opts = MetadataOptions::new()
        .fake_super(true)
        .preserve_owner(false)
        .preserve_group(false)
        .preserve_permissions(true);
    apply_file_metadata_with_options(&dst, &src_meta, &opts).expect("apply file metadata");
    assert_eq!(
        fs::metadata(&dst).expect("stat dst").permissions().mode() & 0o7777,
        0o644
    );
    assert_eq!(
        load_fake_super(&dst).expect("read %stat"),
        Some(FakeSuperStat {
            mode: 0o100_444,
            uid: 0,
            gid: 0,
            rdev: None,
        })
    );
}

// upstream: xattrs.c:1315-1347 - set_stat_xattr() works through a held
// O_NOFOLLOW descriptor, so a directory swapped for a symlink to a tree
// outside the destination cannot redirect the %stat write. The swap is
// planted before the call: the path-based ops followed it on every run, so
// no timing window is needed to show the escape.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_stat_refuses_a_parent_swapped_for_a_symlink() {
    use crate::fake_super::{FakeSuperStat, load_fake_super};
    use std::os::unix::fs::PermissionsExt;
    let temp = test_support::create_tempdir();
    if !fake_super_xattrs_supported(temp.path()) {
        return;
    }
    let root = temp.path().join("root");
    let outside = temp.path().join("outside");
    fs::create_dir(&root).expect("create root");
    fs::create_dir(&outside).expect("create outside");
    let victim = outside.join("f");
    fs::write(&victim, b"keep").expect("write victim");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).expect("chmod victim");
    std::os::unix::fs::symlink(&outside, root.join("sub")).expect("swap sub for a symlink");
    let owner = fs::metadata(&victim).expect("stat victim");
    // 0644 needs no chmod, so only the xattr op can reach the victim.
    let intended = FakeSuperStat {
        mode: 0o100_644,
        uid: owner.uid().wrapping_add(1),
        gid: owner.gid(),
        rdev: None,
    };
    let options = MetadataOptions::new()
        .fake_super(true)
        .with_destination_root(Some(std::sync::Arc::new(crate::DestinationRoot::new(
            root.clone(),
        ))));
    // upstream: rsync.c:584-599 - neither the held pin nor the secure re-pin
    // opens the leaf, so xattr_refuse skips the %stat ops; a 0644 file needs
    // no chmod, so nothing else runs either.
    let _ = apply_fake_super_stat(&root.join("sub").join("f"), &intended, &options, None);
    assert_eq!(
        load_fake_super(&victim).expect("read victim %stat"),
        None,
        "no %stat may land outside the destination"
    );
    assert_eq!(
        fs::metadata(&victim)
            .expect("stat victim")
            .permissions()
            .mode()
            & 0o7777,
        0o644
    );
}

// The leaf itself is held with O_NOFOLLOW: a destination swapped for a
// symlink is not followed into its target.
#[cfg(all(unix, feature = "xattr"))]
#[test]
fn fake_super_stat_does_not_follow_a_leaf_symlink() {
    use crate::fake_super::{FakeSuperStat, load_fake_super};
    use std::os::unix::fs::PermissionsExt;
    let temp = test_support::create_tempdir();
    if !fake_super_xattrs_supported(temp.path()) {
        return;
    }
    let root = temp.path().join("root");
    fs::create_dir(&root).expect("create root");
    let victim = temp.path().join("victim");
    fs::write(&victim, b"keep").expect("write victim");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o444)).expect("chmod victim");
    let leaf = root.join("f");
    std::os::unix::fs::symlink(&victim, &leaf).expect("swap the leaf for a symlink");
    let intended = FakeSuperStat {
        mode: 0o100_444,
        uid: 0,
        gid: 0,
        rdev: None,
    };
    let options = MetadataOptions::new()
        .fake_super(true)
        .with_destination_root(Some(std::sync::Arc::new(crate::DestinationRoot::new(root))));
    let _ = apply_fake_super_stat(&leaf, &intended, &options, None);
    assert_eq!(
        fs::metadata(&victim)
            .expect("stat victim")
            .permissions()
            .mode()
            & 0o7777,
        0o444,
        "the symlink target's mode must not change"
    );
    assert_eq!(load_fake_super(&victim).expect("read victim %stat"), None);
}

/// A destination outside the transfer root - the temp file under an absolute
/// `--temp-dir` - has no held dirfd, so upstream pins it through the ownership
/// walk (`rsync.c:619-637` `op_pin`, set by `rsync.c:965-975`
/// `finish_transfer()`): a directory symlink owned by root or the receiving
/// user is followed, any other owner is refused with `ELOOP`.
#[cfg(unix)]
mod outside_root_parent {
    use super::confined_parent;
    use crate::DestinationRoot;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    const LINK: &str = "tmp";

    /// `<t>/dst` is the root; `<t>/tmp -> <t>/tmp-real` is the operator's
    /// temp dir, outside it.
    fn fixture() -> (tempfile::TempDir, DestinationRoot, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(temp.path().join("dst")).expect("dst");
        std::fs::create_dir(temp.path().join("tmp-real")).expect("tmp-real");
        std::os::unix::fs::symlink(temp.path().join("tmp-real"), temp.path().join(LINK))
            .expect("symlink");
        let root = DestinationRoot::new(temp.path().join("dst"));
        let file = temp.path().join(LINK).join("f.T");
        (temp, root, file)
    }

    fn foreign_uid() -> u32 {
        let euid = rustix::process::geteuid().as_raw();
        (1..=8u32)
            .find(|candidate| *candidate != euid)
            .expect("at least one of uids 1..=8 differs from the euid")
    }

    #[test]
    fn a_temp_dir_behind_a_trusted_symlink_is_followed() {
        let (temp, root, file) = fixture();
        let parent = confined_parent(&file, Some(&root))
            .expect("trusted-owner symlink is followed")
            .expect("a parent");
        let fd_ino = rustix::fs::fstat(&*parent).expect("fstat").st_ino;
        let want = std::fs::metadata(temp.path().join("tmp-real"))
            .expect("tmp-real")
            .ino();
        assert_eq!(fd_ino as u64, want, "parent must be the link's target");
    }

    #[test]
    fn a_temp_dir_behind_a_foreign_owned_symlink_is_refused() {
        let (_temp, root, file) = fixture();
        let _owner = fast_io::test_seams::judge_symlink_owner(LINK, foreign_uid());
        let error = confined_parent(&file, Some(&root)).expect_err("foreign-owned link");
        assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP));
    }
}

/// A file with time 900000000 and mode 640, a symlink to it with time
/// 950000000, and the entry of that symlink with time 1000000000.
#[cfg(unix)]
fn link_and_outside_file(
    dir: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    protocol::flist::FileEntry,
) {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let outside = dir.join("outside");
    fs::write(&outside, b"data").expect("write outside");
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o640)).expect("chmod outside");
    let old = FileTime::from_unix_time(900_000_000, 0);
    set_file_times(&outside, old, old).expect("time of outside");
    let link = dir.join("link");
    symlink(&outside, &link).expect("create link");
    let time = FileTime::from_unix_time(950_000_000, 0);
    test_support::file_times::set_symlink_file_times(&link, time, time).expect("time of link");
    let mut entry = protocol::flist::FileEntry::new_symlink("link".into(), 0o777, outside.clone());
    entry.set_mtime(1_000_000_000, 0);
    (link, outside, entry)
}

#[cfg(unix)]
fn mtime_itself(path: &Path) -> i64 {
    fs::symlink_metadata(path).expect("lstat").mtime()
}

/// The receiver gives every entry whose xattrs arrive late to the function for
/// files. A symlink must get the attributes itself there: following it changes
/// a file outside the destination, and fails with `ELOOP` under `--perms`.
#[cfg(unix)]
#[test]
fn a_symlink_entry_changes_the_link_and_not_its_target() {
    for perms in [false, true] {
        for omit in [false, true] {
            let temp = test_support::create_tempdir();
            let (link, outside, entry) = link_and_outside_file(temp.path());
            let options = MetadataOptions::new()
                .preserve_permissions(perms)
                .omit_link_times(omit);
            let flags = AttrsFlags::empty();
            apply_metadata_with_attrs_flags(&link, &entry, &options, None, flags)
                .expect("apply to the link");
            let row = format!("perms {perms}, omit {omit}");
            let expected = if omit { 950_000_000 } else { 1_000_000_000 };
            assert_eq!(mtime_itself(&link), expected, "{row}");
            assert_eq!(mtime_itself(&outside), 900_000_000, "{row}");
            assert_eq!(current_mode(&outside) & 0o7777, 0o640, "{row}");
        }
    }
}

/// The caller can forbid the times of one call, for a link as for a file.
#[cfg(unix)]
#[test]
fn the_skip_flags_of_a_call_hold_for_a_symlink_entry() {
    let temp = test_support::create_tempdir();
    let (link, _, entry) = link_and_outside_file(temp.path());
    let options = MetadataOptions::new();
    let flags = AttrsFlags::SKIP_ALL_TIMES;
    apply_metadata_with_attrs_flags(&link, &entry, &options, None, flags)
        .expect("apply to the link");
    assert_eq!(mtime_itself(&link), 950_000_000);
}

/// The step that sets times does not follow a symlink entry either, so that a
/// caller that reaches it another way cannot change the target.
#[cfg(unix)]
#[test]
fn the_time_step_does_not_follow_a_symlink_entry() {
    let temp = test_support::create_tempdir();
    let (link, outside, entry) = link_and_outside_file(temp.path());
    let options = MetadataOptions::new();
    timestamps::apply_timestamps_from_entry(&link, &entry, &options, None, false, None)
        .expect("set the time");
    assert_eq!(mtime_itself(&link), 1_000_000_000);
    assert_eq!(mtime_itself(&outside), 900_000_000);
}

/// Under `--fake-super` Linux keeps a symlink as a regular file. That file
/// still takes the path of files, which records the link in its `%stat`
/// xattr, and `--omit-link-times` holds for it as for a real link.
#[cfg(all(target_os = "linux", feature = "xattr"))]
#[test]
fn a_fake_super_placeholder_keeps_the_path_of_a_file() {
    use crate::fake_super::load_fake_super;

    for omit in [false, true] {
        let temp = test_support::create_tempdir();
        let place = temp.path().join("link");
        fs::write(&place, b"target").expect("write placeholder");
        let old = FileTime::from_unix_time(900_000_000, 0);
        set_file_times(&place, old, old).expect("time of the placeholder");
        let mut entry =
            protocol::flist::FileEntry::new_symlink("link".into(), 0o777, "target".into());
        entry.set_mtime(1_000_000_000, 0);
        let options = MetadataOptions::new()
            .fake_super(true)
            .omit_link_times(omit);
        let flags = AttrsFlags::empty();
        apply_metadata_with_attrs_flags(&place, &entry, &options, None, flags)
            .expect("apply to the placeholder");
        let expected = if omit { 900_000_000 } else { 1_000_000_000 };
        assert_eq!(mtime_itself(&place), expected, "omit {omit}");
        let stat = load_fake_super(&place)
            .expect("read %stat")
            .expect("the placeholder has a %stat");
        assert_eq!(stat.mode & 0o170_000, 0o120_000, "omit {omit}");
    }
}
