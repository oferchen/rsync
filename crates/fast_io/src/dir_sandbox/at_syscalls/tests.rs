//! Unit tests for the dirfd-anchored `*at` syscall helpers.
//!
//! These are Unix syscall tests (`fstatat`/`unlinkat`/`renameat`/...);
//! they exercise both the sandbox-anchored fast path and the
//! path-based fallback for every SEC-1 cutover family.

use crate::EntryMetadata;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use super::*;
use crate::dir_sandbox::DirSandbox;
use crate::secure_dir::secure_open_dir;

#[test]
fn fstatat_nofollow_stats_regular_file() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("file"), b"hello").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    let meta = fstatat_nofollow(dirfd.as_fd(), OsStr::new("file")).expect("fstatat");
    assert!(meta.is_file());
    assert!(!meta.is_symlink());
    assert!(!meta.is_dir());
    assert_eq!(meta.size(), 5);
}

#[test]
fn fstatat_nofollow_stats_directory() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir");
    let dirfd = secure_open_dir(&root).expect("open root");

    let meta = fstatat_nofollow(dirfd.as_fd(), OsStr::new("sub")).expect("fstatat");
    assert!(meta.is_dir());
    assert!(!meta.is_file());
    assert!(!meta.is_symlink());
}

#[test]
fn fstatat_nofollow_rejects_symlink_leaf() {
    // SEC-1.f core invariant: the helper must observe the symlink
    // itself rather than the entry it points at. A path-based
    // `fs::metadata` would follow and report the target.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("target"), b"contents").expect("write target");
    symlink(root.join("target"), root.join("link")).expect("symlink");

    let dirfd = secure_open_dir(&root).expect("open root");
    let meta = fstatat_nofollow(dirfd.as_fd(), OsStr::new("link")).expect("fstatat link");

    assert!(
        meta.is_symlink(),
        "AT_SYMLINK_NOFOLLOW must report the symlink itself, not its target"
    );
    assert!(!meta.is_file());
}

#[test]
fn fstatat_nofollow_reports_enoent_for_missing_leaf() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dirfd = secure_open_dir(&root).expect("open root");

    let err = fstatat_nofollow(dirfd.as_fd(), OsStr::new("does-not-exist"))
        .expect_err("missing leaf must error");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn fstatat_nofollow_exposes_dev_and_ino() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    let meta = fstatat_nofollow(dirfd.as_fd(), OsStr::new("file")).expect("fstatat");
    let std_meta = std::fs::symlink_metadata(&path).expect("symlink_metadata");
    assert_eq!(meta.ino(), std_meta.ino());
    assert_eq!(meta.dev(), std_meta.dev());
}

#[test]
fn lstat_via_sandbox_takes_at_path_for_single_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("file"), b"hello").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("file");
    let link = root.join(leaf);
    let outcome = lstat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &link).expect("lstat");
    assert!(matches!(outcome, EntryMetadata::At(_)));
}

#[test]
fn lstat_via_sandbox_multi_component_is_anchored() {
    // A multi-component relative path resolves its parent beneath the
    // sandbox anchor, via openat2(RESOLVE_BENEATH) or the portable
    // per-component walk, and never degrades to the path-based fallback.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    std::fs::write(root.join("sub/file"), b"hello").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("sub/file");
    let link = root.join(rel);
    let outcome = lstat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &link).expect("lstat");

    assert!(
        matches!(outcome, EntryMetadata::At(_)),
        "multi-component paths must anchor beneath the sandbox root"
    );

    let std_meta = std::fs::symlink_metadata(&link).expect("std stat");
    assert_eq!(outcome.dev(), std_meta.dev());
    assert_eq!(outcome.ino(), std_meta.ino());
}

#[test]
fn lstat_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("file"), b"hello").expect("write");

    let leaf = Path::new("file");
    let link = root.join(leaf);
    let outcome = lstat_via_sandbox_or_fallback(None, &root, leaf, &link).expect("lstat");
    assert!(matches!(outcome, EntryMetadata::Std(_)));
}

#[test]
fn lstat_via_sandbox_outcome_matches_dev_ino_across_paths() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("file");
    let via_at =
        lstat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &path).expect("at-path lstat");
    let via_std = lstat_via_sandbox_or_fallback(None, &root, leaf, &path).expect("std lstat");
    assert_eq!(via_at.dev(), via_std.dev());
    assert_eq!(via_at.ino(), via_std.ino());
}

#[test]
fn unlinkat_removes_regular_file() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("victim");
    std::fs::write(&path, b"data").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    unlinkat(dirfd.as_fd(), OsStr::new("victim"), UnlinkFlags::File).expect("unlinkat");
    assert!(!path.exists(), "leaf must be gone after unlinkat");
}

#[test]
fn unlinkat_removes_empty_dir_with_at_removedir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("empty");
    std::fs::create_dir(&path).expect("mkdir");
    let dirfd = secure_open_dir(&root).expect("open root");

    unlinkat(dirfd.as_fd(), OsStr::new("empty"), UnlinkFlags::Dir).expect("unlinkat dir");
    assert!(
        !path.exists(),
        "empty directory must be gone after unlinkat"
    );
}

#[test]
fn unlinkat_returns_eperm_or_eisdir_on_dir_without_at_removedir() {
    // SEC-1.g invariant: removing a directory without `AT_REMOVEDIR`
    // must fail rather than silently succeed. Linux reports `EISDIR`,
    // BSDs and macOS report `EPERM` per the `unlink(2)` contract.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("dir");
    std::fs::create_dir(&path).expect("mkdir");
    let dirfd = secure_open_dir(&root).expect("open root");

    let err = unlinkat(dirfd.as_fd(), OsStr::new("dir"), UnlinkFlags::File)
        .expect_err("must refuse to unlink a directory");
    let code = err.raw_os_error();
    assert!(
        code == Some(libc::EISDIR) || code == Some(libc::EPERM),
        "expected EISDIR or EPERM for unlink of a directory, got {code:?}"
    );
    assert!(path.exists(), "directory must survive a failed unlink");
}

#[test]
fn unlinkat_returns_enotempty_on_non_empty_dir_with_at_removedir() {
    // SEC-1.g invariant: `AT_REMOVEDIR` mirrors `rmdir(2)` exactly,
    // refusing to remove a non-empty directory.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dir = root.join("non-empty");
    std::fs::create_dir(&dir).expect("mkdir");
    std::fs::write(dir.join("inner"), b"x").expect("write inner");
    let dirfd = secure_open_dir(&root).expect("open root");

    let err = unlinkat(dirfd.as_fd(), OsStr::new("non-empty"), UnlinkFlags::Dir)
        .expect_err("must refuse to remove a non-empty directory");
    let code = err.raw_os_error();
    assert!(
        code == Some(libc::ENOTEMPTY) || code == Some(libc::EEXIST),
        "expected ENOTEMPTY or EEXIST for rmdir of non-empty directory, got {code:?}"
    );
    assert!(
        dir.exists(),
        "non-empty directory must survive a failed rmdir"
    );
}

#[test]
fn unlinkat_rejects_symlink_traversal() {
    // SEC-1 TOCTOU invariant: even when an attacker swaps the leaf
    // for a symlink to a sensitive sibling, `unlinkat(File)` removes
    // the symlink itself rather than the target it points at. The
    // syscall is hard-coded to never follow a terminal symlink, but
    // this test pins that contract against future regressions.
    let (_keep, root) = test_support::create_canonical_tempdir();
    // Sensitive target lives outside any path the receiver names.
    let sensitive = root.join("sensitive");
    std::fs::write(&sensitive, b"do-not-delete").expect("write sensitive");
    // The receiver decides to delete `leaf`; meanwhile the attacker
    // swaps it for a symlink pointing at `sensitive`.
    let leaf = root.join("leaf");
    std::os::unix::fs::symlink(&sensitive, &leaf).expect("symlink");

    let dirfd = secure_open_dir(&root).expect("open root");
    unlinkat(dirfd.as_fd(), OsStr::new("leaf"), UnlinkFlags::File).expect("unlinkat leaf");

    assert!(
        !leaf.exists(),
        "the symlink itself must be removed, target chase is forbidden"
    );
    assert!(
        sensitive.exists(),
        "unlinkat must never follow the terminal symlink; the target must survive"
    );
}

#[test]
fn unlinkat_reports_enoent_for_missing_leaf() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dirfd = secure_open_dir(&root).expect("open root");

    let err = unlinkat(dirfd.as_fd(), OsStr::new("absent"), UnlinkFlags::File)
        .expect_err("missing leaf must error");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn unlink_via_sandbox_takes_at_path_for_single_component_file() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("file");
    unlink_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &path, UnlinkFlags::File)
        .expect("unlink");
    assert!(
        !path.exists(),
        "single-component file must be removed via sandbox dirfd"
    );
}

#[test]
fn unlink_via_sandbox_takes_at_path_for_single_component_dir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("empty");
    std::fs::create_dir(&path).expect("mkdir");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("empty");
    unlink_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &path, UnlinkFlags::Dir)
        .expect("rmdir");
    assert!(
        !path.exists(),
        "single-component dir must be removed via sandbox dirfd"
    );
}

#[test]
fn unlink_via_sandbox_removes_multi_component_end_to_end() {
    // A multi-component path anchors its parent under RESOLVE_BENEATH
    // where supported and falls back to std::fs::remove_file otherwise;
    // in both cases the leaf must be removed end-to-end.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let path = root.join("sub/file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("sub/file");
    unlink_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &path, UnlinkFlags::File)
        .expect("unlink multi-component");
    assert!(
        !path.exists(),
        "multi-component leaf must be removed (anchored or fallback)"
    );
}

#[test]
fn unlink_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");

    let leaf = Path::new("file");
    unlink_via_sandbox_or_fallback(None, &root, leaf, &path, UnlinkFlags::File)
        .expect("unlink fallback");
    assert!(
        !path.exists(),
        "absent-sandbox path must fall back to std::fs::remove_file"
    );
}

#[test]
fn unlink_via_sandbox_dispatches_rmdir_in_fallback() {
    // Without a sandbox the helper must still pick the correct std
    // call from `UnlinkFlags`: `remove_dir`, not `remove_file`.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let path = root.join("sub/inner");
    std::fs::create_dir(&path).expect("mkdir inner");

    let rel = Path::new("sub/inner");
    unlink_via_sandbox_or_fallback(None, &root, rel, &path, UnlinkFlags::Dir)
        .expect("rmdir fallback");
    assert!(
        !path.exists(),
        "Dir flag must dispatch std::fs::remove_dir on fallback"
    );
}

#[test]
fn fchmodat_sets_mode_on_regular_file() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("seed perms");
    let dirfd = secure_open_dir(&root).expect("open root");

    fchmodat(dirfd.as_fd(), OsStr::new("file"), 0o640, true).expect("fchmodat");
    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(meta.permissions().mode() & 0o777, 0o640);
}

#[test]
fn fchmodat_reports_enoent_for_missing_leaf() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dirfd = secure_open_dir(&root).expect("open root");
    let err = fchmodat(dirfd.as_fd(), OsStr::new("absent"), 0o644, true)
        .expect_err("missing leaf must error");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn fchmodat_does_not_follow_symlink_under_nofollow() {
    // SEC-1.i invariant: with AT_SYMLINK_NOFOLLOW the chmod must
    // either no-op on the link itself (Linux: EOPNOTSUPP) or affect
    // only the link; the target's mode must not change.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let target = root.join("target");
    std::fs::write(&target, b"x").expect("write target");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).expect("seed target");
    let link = root.join("link");
    symlink(&target, &link).expect("symlink");

    let dirfd = secure_open_dir(&root).expect("open root");
    // Some platforms reject AT_SYMLINK_NOFOLLOW chmod with EOPNOTSUPP;
    // either way the target's mode must survive.
    let _ = fchmodat(dirfd.as_fd(), OsStr::new("link"), 0o777, false);
    let target_meta = std::fs::metadata(&target).expect("stat target");
    assert_eq!(
        target_meta.permissions().mode() & 0o777,
        0o600,
        "AT_SYMLINK_NOFOLLOW must never chase the symlink to the target"
    );
}

#[test]
fn fchmodat_via_sandbox_takes_at_path_for_single_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("seed perms");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("file");
    fchmodat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &path, 0o640, true)
        .expect("fchmodat");
    assert_eq!(
        std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn fchmodat_via_sandbox_anchors_a_multi_component_path() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let path = root.join("sub/file");
    std::fs::write(&path, b"x").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("seed perms");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("sub/file");
    fchmodat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &path, 0o640, true)
        .expect("fchmodat fallback");
    assert_eq!(
        std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn fchmodat_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("seed perms");

    let leaf = Path::new("file");
    fchmodat_via_sandbox_or_fallback(None, &root, leaf, &path, 0o644, true)
        .expect("fchmodat fallback");
    assert_eq!(
        std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn secure_chmod_at_changes_mode_on_clean_path() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("seed perms");

    super::secure_chmod_at(&path, 0o640, true).expect("secure chmod");
    assert_eq!(
        std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn secure_chmod_at_refuses_symlinked_parent_leaf() {
    // chdir-symlink-race regression: a symlink swapped into the
    // immediate parent component of `path` must reject the chmod
    // rather than chase the link to an outside target. `O_NOFOLLOW`
    // on the parent `secure_open_dir` is enough to surface ELOOP on
    // every Unix target (Linux 5.6+ additionally rejects any
    // symlink anywhere in the parent path via openat2).
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    let module = root.join("module");
    std::fs::create_dir(&outside).expect("mkdir outside");
    std::fs::create_dir(&module).expect("mkdir module");
    let outside_target = outside.join("target");
    std::fs::write(&outside_target, b"OUTSIDE").expect("write outside");
    std::fs::set_permissions(&outside_target, std::fs::Permissions::from_mode(0o600))
        .expect("seed outside");
    // module/subdir -> outside (parent-component symlink trap).
    symlink(&outside, module.join("subdir")).expect("plant symlink");

    let dest = module.join("subdir").join("target");
    let err = super::secure_chmod_at(&dest, 0o666, true)
        .expect_err("chmod through symlinked parent must error");
    // Platform-dependent: Linux + openat2 surfaces ELOOP or EXDEV;
    // O_NOFOLLOW | O_DIRECTORY on a symlinked leaf surfaces ELOOP on
    // Linux without openat2 and ENOTDIR on macOS. All three confirm
    // the parent open was refused before any chmod issued.
    let raw = err.raw_os_error();
    assert!(
        matches!(raw, Some(libc::ELOOP | libc::EXDEV | libc::ENOTDIR)),
        "expected ELOOP/EXDEV/ENOTDIR, got {raw:?}"
    );
    let outside_mode = std::fs::metadata(&outside_target)
        .expect("stat")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        outside_mode, 0o600,
        "outside file must keep 0o600 after refused chmod escape"
    );
}

#[test]
fn secure_chmod_at_dirfd_changes_mode_via_shared_parent() {
    // The metadata-dedup fast path resolves the parent ONCE through
    // `secure_open_dir` and reuses the borrowed dirfd for chmod. Prove the
    // shared-dirfd chmod lands the same mode `secure_chmod_at` would.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("seed perms");

    let parent = secure_open_dir(&root).expect("resolve parent once");
    secure_chmod_at_dirfd(parent.as_fd(), std::ffi::OsStr::new("file"), 0o640, true)
        .expect("shared-dirfd chmod");
    assert_eq!(
        std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn secure_chmod_at_dirfd_does_not_follow_symlinked_leaf() {
    // Confinement backstop for the shared-dirfd path: with `follow = false`
    // a symlink swapped in at the LEAF must not be chased to an outside
    // target. The parent dirfd is still the hardened `secure_open_dir`
    // result, so ancestor confinement is unchanged; this pins the leaf guard.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside_target");
    std::fs::write(&outside, b"OUTSIDE").expect("write outside");
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600))
        .expect("seed outside");
    symlink(&outside, root.join("leaf")).expect("plant leaf symlink");

    let parent = secure_open_dir(&root).expect("resolve parent");
    // NOFOLLOW on the leaf: on Linux chmod-on-symlink is a no-op/EOPNOTSUPP,
    // never a follow. Either way the OUTSIDE target must keep its mode.
    let _ = secure_chmod_at_dirfd(parent.as_fd(), std::ffi::OsStr::new("leaf"), 0o777, false);
    assert_eq!(
        std::fs::symlink_metadata(&outside)
            .expect("stat outside")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "a symlinked leaf must never redirect the shared-dirfd chmod to the target"
    );
}

/// Plant `root/leaf -> root/outside_target` (mode 0600) and return the target.
fn plant_escaping_leaf(root: &Path) -> std::path::PathBuf {
    let outside = root.join("outside_target");
    std::fs::write(&outside, b"OUTSIDE").expect("write outside");
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600))
        .expect("seed outside");
    symlink(&outside, root.join("leaf")).expect("plant leaf symlink");
    outside
}

fn mode_of(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .expect("stat")
        .permissions()
        .mode()
        & 0o7777
}

#[test]
fn secure_chmod_at_dirfd_refuses_symlinked_leaf_for_an_entry_mode() {
    // upstream: t_chmod_secure.c Scenario E - a confined chmod whose leaf is a
    // symlink to an outside file must leave the target alone. 3.5.2's
    // do_fchmodat_nofollow() refuses with ELOOP before any chmod is issued.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = plant_escaping_leaf(&root);
    let parent = secure_open_dir(&root).expect("resolve parent");

    let err = secure_chmod_at_dirfd(parent.as_fd(), std::ffi::OsStr::new("leaf"), 0o666, true)
        .expect_err("a symlinked leaf must be refused");
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    assert_eq!(
        mode_of(&outside),
        0o600,
        "the outside target must keep its mode"
    );
}

#[test]
fn secure_chmod_at_refuses_symlinked_leaf_for_an_entry_mode() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = plant_escaping_leaf(&root);

    let err = secure_chmod_at(&root.join("leaf"), 0o666, true)
        .expect_err("a symlinked leaf must be refused");
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    assert_eq!(
        mode_of(&outside),
        0o600,
        "the outside target must keep its mode"
    );
}

#[test]
fn secure_chmod_at_sets_mode_on_an_unreadable_file() {
    // An owner-only 0000 file cannot be opened O_RDONLY by its owner, so the
    // descriptor path fails with EACCES and upstream falls through to
    // fchmodat(AT_SYMLINK_NOFOLLOW); the mode must still land.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let file = root.join("locked");
    std::fs::write(&file, b"x").expect("write");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).expect("lock");

    secure_chmod_at(&file, 0o640, true).expect("chmod an unreadable file");
    assert_eq!(mode_of(&file), 0o640);
}

#[test]
fn secure_chmod_at_sets_mode_on_a_directory_and_a_fifo() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dir = root.join("d");
    std::fs::create_dir(&dir).expect("mkdir");
    let fifo = root.join("p");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_retain(0o600)).expect("mkfifo");

    secure_chmod_at(&dir, 0o750, true).expect("chmod directory");
    secure_chmod_at(&fifo, 0o640, true).expect("chmod fifo without blocking");
    assert_eq!(mode_of(&dir), 0o750);
    assert_eq!(mode_of(&fifo), 0o640);
}

#[test]
fn secure_utimes_at_dirfd_sets_mtime_via_shared_parent() {
    // The shared-dirfd utimes must land the mtime the per-attribute
    // `secure_utimes_at` would, with a `None` atime slot left untouched.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");

    let mtime = filetime::FileTime::from_unix_time(1_500_000_000, 0);
    let parent = secure_open_dir(&root).expect("resolve parent");
    secure_utimes_at_dirfd(
        parent.as_fd(),
        std::ffi::OsStr::new("file"),
        None,
        Some(mtime),
        true,
    )
    .expect("shared-dirfd utimes");
    assert_eq!(
        test_support::file_times::mtime_of(&std::fs::metadata(&path).expect("stat")),
        mtime
    );
}

#[test]
fn secure_chown_at_dirfd_neg1_sentinel_is_noop_via_shared_parent() {
    // The (-1, -1) sentinel leaves ownership unchanged; real reowning needs
    // CAP_CHOWN/root which CI lacks. Proves the shared-dirfd chown reaches the
    // libc `fchownat` symbol (fakeroot-visible) without erroring.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let before = std::fs::metadata(&path).expect("stat");

    let parent = secure_open_dir(&root).expect("resolve parent");
    secure_chown_at_dirfd(
        parent.as_fd(),
        std::ffi::OsStr::new("file"),
        u32::MAX,
        u32::MAX,
        true,
    )
    .expect("shared-dirfd chown neg1");

    let after = std::fs::metadata(&path).expect("stat");
    assert_eq!(after.uid(), before.uid());
    assert_eq!(after.gid(), before.gid());
}

#[test]
fn fchownat_no_change_when_uid_gid_are_neg1_sentinel() {
    // Passing the (-1, -1) sentinel must succeed and leave the
    // existing uid/gid unchanged. Exercising real reowning requires
    // CAP_CHOWN / root which CI workers do not have.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");
    let before = std::fs::metadata(&path).expect("stat");

    fchownat(dirfd.as_fd(), OsStr::new("file"), u32::MAX, u32::MAX, true).expect("fchownat neg1");

    let after = std::fs::metadata(&path).expect("stat");
    assert_eq!(after.uid(), before.uid());
    assert_eq!(after.gid(), before.gid());
}

#[test]
fn fchownat_via_sandbox_takes_at_path_for_single_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("file");
    // (-1, -1) leaves uid/gid alone; the point of the assertion is
    // that the helper took the *at fast path without erroring.
    fchownat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        leaf,
        &path,
        u32::MAX,
        u32::MAX,
        false,
    )
    .expect("fchownat sandbox");
}

#[test]
fn fchownat_via_sandbox_falls_back_for_multi_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let path = root.join("sub/file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("sub/file");
    fchownat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &path, u32::MAX, u32::MAX, false)
        .expect("fchownat fallback");
}

#[test]
fn fchownat_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");

    let leaf = Path::new("file");
    fchownat_via_sandbox_or_fallback(None, &root, leaf, &path, u32::MAX, u32::MAX, false)
        .expect("fchownat fallback");
}

#[test]
fn utimensat_sets_atime_and_mtime() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    let atime = FileTime::from_unix_time(1_000_000, 0);
    let mtime = FileTime::from_unix_time(2_000_000, 0);
    utimensat(dirfd.as_fd(), OsStr::new("file"), atime, mtime, true).expect("utimensat");

    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(test_support::file_times::mtime_of(&meta), mtime);
    assert_eq!(test_support::file_times::atime_of(&meta), atime);
}

#[test]
fn utimensat_reports_enoent_for_missing_leaf() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dirfd = secure_open_dir(&root).expect("open root");
    let atime = FileTime::from_unix_time(1, 0);
    let mtime = FileTime::from_unix_time(2, 0);
    let err = utimensat(dirfd.as_fd(), OsStr::new("absent"), atime, mtime, true)
        .expect_err("missing leaf must error");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn utimensat_via_sandbox_takes_at_path_for_single_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let atime = FileTime::from_unix_time(1_000_000, 0);
    let mtime = FileTime::from_unix_time(2_000_000, 0);
    let leaf = Path::new("file");
    utimensat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        leaf,
        &path,
        Some(atime),
        Some(mtime),
        true,
    )
    .expect("utimensat sandbox");

    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(test_support::file_times::mtime_of(&meta), mtime);
}

#[test]
fn utimensat_via_sandbox_anchors_a_multi_component_path() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let path = root.join("sub/file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let atime = FileTime::from_unix_time(3_000_000, 0);
    let mtime = FileTime::from_unix_time(4_000_000, 0);
    let rel = Path::new("sub/file");
    utimensat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &path,
        Some(atime),
        Some(mtime),
        true,
    )
    .expect("utimensat fallback");

    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(test_support::file_times::mtime_of(&meta), mtime);
}

#[test]
fn utimensat_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");

    let atime = FileTime::from_unix_time(5_000_000, 0);
    let mtime = FileTime::from_unix_time(6_000_000, 0);
    let leaf = Path::new("file");
    utimensat_via_sandbox_or_fallback(None, &root, leaf, &path, Some(atime), Some(mtime), true)
        .expect("utimensat fallback");

    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(test_support::file_times::mtime_of(&meta), mtime);
}

#[test]
fn utimensat_via_sandbox_symlink_no_follow_preserves_target_mtime() {
    // SEC-1.i invariant: with `follow_symlinks = false` the helper
    // must affect the symlink itself, not the target it points at.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let target = root.join("target");
    std::fs::write(&target, b"x").expect("write target");
    let initial_target_mtime = FileTime::from_unix_time(100, 0);
    test_support::file_times::set_file_times(&target, initial_target_mtime, initial_target_mtime)
        .expect("seed target mtime");
    let link = root.join("link");
    symlink(&target, &link).expect("symlink");

    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let new_atime = FileTime::from_unix_time(9_000_000, 0);
    let new_mtime = FileTime::from_unix_time(9_500_000, 0);
    utimensat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("link"),
        &link,
        Some(new_atime),
        Some(new_mtime),
        false,
    )
    .expect("utimensat lutimes");

    let target_meta = std::fs::metadata(&target).expect("stat target");
    assert_eq!(
        test_support::file_times::mtime_of(&target_meta),
        initial_target_mtime,
        "AT_SYMLINK_NOFOLLOW must never chase the symlink to the target"
    );
}

#[test]
fn renameat_renames_regular_file_in_same_dir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"payload").expect("write src");

    let dirfd = secure_open_dir(&root).expect("open root");
    renameat(
        dirfd.as_fd(),
        OsStr::new("src"),
        dirfd.as_fd(),
        OsStr::new("dst"),
        true,
    )
    .expect("renameat");

    assert!(!src.exists(), "source must be gone after renameat");
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"payload");
}

#[test]
fn renameat_reports_enoent_for_missing_source() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dirfd = secure_open_dir(&root).expect("open root");
    let err = renameat(
        dirfd.as_fd(),
        OsStr::new("absent"),
        dirfd.as_fd(),
        OsStr::new("target"),
        true,
    )
    .expect_err("missing source must error");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn renameat_at_fdcwd_interop() {
    // AT_FDCWD passed via BorrowedFd::borrow_raw must behave like a
    // path-based rename(2). Sanity check: rename inside a tempdir
    // referenced by relative path with the process cwd set there.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let original_cwd = std::env::current_dir().expect("getcwd");
    std::env::set_current_dir(&root).expect("chdir");
    let src_relative = OsStr::new("at_fdcwd_src");
    let dst_relative = OsStr::new("at_fdcwd_dst");
    std::fs::write(root.join("at_fdcwd_src"), b"x").expect("write src");

    // SAFETY: AT_FDCWD is a kernel-defined sentinel, not a real fd,
    // but `BorrowedFd::borrow_raw` accepts negative ints for exactly
    // this use case.
    #[allow(unsafe_code)]
    let cwd_fd = unsafe { BorrowedFd::borrow_raw(libc::AT_FDCWD) };
    let result = renameat(cwd_fd, src_relative, cwd_fd, dst_relative, true);
    // Restore cwd before any assertion so a failure does not leave
    // the test binary in the tempdir.
    std::env::set_current_dir(&original_cwd).expect("restore cwd");
    result.expect("renameat AT_FDCWD");

    assert!(!root.join("at_fdcwd_src").exists());
    assert_eq!(
        std::fs::read(root.join("at_fdcwd_dst")).expect("read"),
        b"x"
    );
}

#[test]
fn renameat_across_two_distinct_dirfds() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("from")).expect("mkdir from");
    std::fs::create_dir(root.join("to")).expect("mkdir to");
    std::fs::write(root.join("from").join("file"), b"cross").expect("write");

    let from_fd = secure_open_dir(&root.join("from")).expect("open from");
    let to_fd = secure_open_dir(&root.join("to")).expect("open to");
    renameat(
        from_fd.as_fd(),
        OsStr::new("file"),
        to_fd.as_fd(),
        OsStr::new("file"),
        true,
    )
    .expect("renameat cross-dir");

    assert!(!root.join("from").join("file").exists());
    assert_eq!(
        std::fs::read(root.join("to").join("file")).expect("read dst"),
        b"cross"
    );
}

#[test]
fn renameat_via_sandbox_takes_at_path_for_single_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"sandboxed").expect("write src");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let src_rel = Path::new("src");
    let dst_rel = Path::new("dst");
    renameat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        src_rel,
        &src,
        &root,
        dst_rel,
        &dst,
        true,
    )
    .expect("renameat sandbox");

    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"sandboxed");
}

#[test]
fn renameat_via_sandbox_falls_back_for_multi_component_source() {
    // A multi-component source paired with a single-component dest must
    // take the path-based fallback: the nested anchor only engages when
    // BOTH endpoints resolve their parents, never mixing an anchored and
    // an ambient endpoint. The dest here is single-component, so the
    // helper drops to std::fs::rename regardless of openat2 support.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let src = root.join("sub").join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"fallback-src").expect("write src");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    renameat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("sub/src"),
        &src,
        &root,
        Path::new("dst"),
        &dst,
        true,
    )
    .expect("renameat fallback");

    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"fallback-src");
}

#[test]
fn renameat_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"no-sandbox").expect("write src");

    renameat_via_sandbox_or_fallback(
        None,
        &root,
        Path::new("src"),
        &src,
        &root,
        Path::new("dst"),
        &dst,
        true,
    )
    .expect("renameat no-sandbox");

    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"no-sandbox");
}

#[test]
fn renameat_via_sandbox_falls_back_when_paths_cross_sandbox_boundary() {
    // When `dest_dir` does not match the `link_path`'s actual parent
    // the single-component-leaf check fails and the helper falls
    // back to std::fs::rename. This is the safety net for callers
    // that pass a mismatched (dest_dir, link_path) pair.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("mkdir elsewhere");
    let src = elsewhere.join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"cross-boundary").expect("write src");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    // dest_dir = root, relative_path = "src", but link_path = root/elsewhere/src.
    // The helper rejects the leaf shortcut and falls through.
    renameat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("src"),
        &src,
        &root,
        Path::new("dst"),
        &dst,
        true,
    )
    .expect("renameat cross-boundary fallback");

    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"cross-boundary");
}

#[test]
fn renameat_overwrites_existing_destination_by_default() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"new").expect("write src");
    std::fs::write(&dst, b"old").expect("write dst");
    let dirfd = secure_open_dir(&root).expect("open root");

    renameat(
        dirfd.as_fd(),
        OsStr::new("src"),
        dirfd.as_fd(),
        OsStr::new("dst"),
        true,
    )
    .expect("renameat overwrite");

    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).expect("read dst"), b"new");
}

#[test]
#[cfg(target_os = "linux")]
fn renameat_noreplace_refuses_existing_destination_on_linux() {
    // On Linux 3.15+ RENAME_NOREPLACE returns EEXIST when the
    // destination is present. Older kernels return ENOSYS / EINVAL
    // and the helper falls back to overwriting; on that path the
    // assertion below would fail, so this test is Linux-only and
    // tolerates the fallback path by accepting overwrite as well.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::write(&src, b"new").expect("write src");
    std::fs::write(&dst, b"old").expect("write dst");
    let dirfd = secure_open_dir(&root).expect("open root");

    match renameat(
        dirfd.as_fd(),
        OsStr::new("src"),
        dirfd.as_fd(),
        OsStr::new("dst"),
        false,
    ) {
        Err(err) if err.raw_os_error() == Some(libc::EEXIST) => {
            assert!(src.exists(), "src must remain after EEXIST");
            assert_eq!(std::fs::read(&dst).expect("read dst"), b"old");
        }
        Ok(()) => {
            // Pre-3.15 kernel or filesystem without RENAME_NOREPLACE
            // support: helper transparently overwrote.
            assert!(!src.exists());
            assert_eq!(std::fs::read(&dst).expect("read dst"), b"new");
        }
        Err(err) => panic!("unexpected error: {err}"),
    }
}

#[test]
fn renameat_via_sandbox_succeeds_with_sandbox_secondary_dirs() {
    // Confirm the sandbox path works when the same dest_dir is used
    // for both endpoints (the common receiver case where temp file
    // and final file share a parent).
    let (_keep, root) = test_support::create_canonical_tempdir();
    let temp = root.join(".final.XXXXXX");
    let final_path = root.join("final");
    std::fs::write(&temp, b"committed").expect("write temp");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    renameat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new(".final.XXXXXX"),
        &temp,
        &root,
        Path::new("final"),
        &final_path,
        true,
    )
    .expect("renameat sandbox temp commit");

    assert!(!temp.exists());
    assert_eq!(std::fs::read(&final_path).expect("read"), b"committed");
}

#[test]
fn openat_raw_returns_file_for_existing_path() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"hello").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    let mut file =
        openat(dirfd.as_fd(), OsStr::new("file"), libc::O_RDONLY, 0).expect("openat existing");
    use std::io::Read;
    let mut buf = String::new();
    file.read_to_string(&mut buf).expect("read");
    assert_eq!(buf, "hello");
}

#[test]
fn openat_raw_returns_enoent_for_missing_name() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let dirfd = secure_open_dir(&root).expect("open root");

    let err = openat(dirfd.as_fd(), OsStr::new("absent"), libc::O_RDONLY, 0)
        .expect_err("missing leaf must error");
    assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
}

#[test]
fn openat_via_sandbox_fast_path_succeeds_on_leaf() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("created");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("created");
    let file = openat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        leaf,
        &path,
        libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW,
        0o600,
    )
    .expect("openat sandbox create");
    drop(file);

    assert!(path.exists(), "single-component leaf must be created");
    let meta = std::fs::metadata(&path).expect("stat");
    // The kernel applies the active umask to the requested mode, so
    // the exact bits depend on the test environment. Asserting that
    // no group/other write bits leaked beyond the umask-filtered
    // request is enough to confirm the mode argument was honoured.
    let mode = meta.permissions().mode() & 0o777;
    assert!(
        mode & 0o066 == 0,
        "mode 0o600 must not grant group/other access, got {mode:o}"
    );
}

/// Positive control for the receiver's hardened destination open
/// (`temp_guard.rs:236`, flags `O_WRONLY|O_CREAT|O_EXCL|O_NOFOLLOW`).
/// The symlink-race guard (`O_NOFOLLOW`) must not break a normal upload:
/// a non-malicious leaf is created, written through the returned fd, and
/// the payload must land intact at the real path as a regular file (never
/// a symlink). This complements the negative
/// `sandbox_anchored_guard_resists_symlink_swap_on_parent` and the
/// upstream `bare-do-open-symlink-race.test` (which assert only the
/// rejection side). Mirrors upstream `syscall.c:do_open_at` line 2059,
/// where `O_NOFOLLOW` is a no-op on a real leaf and the create succeeds.
#[test]
fn openat_via_sandbox_nofollow_create_lands_payload_at_real_path() {
    use std::io::Write;

    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("upload.bin");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("upload.bin");
    let mut file = openat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        leaf,
        &path,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )
    .expect("hardened create must succeed for a normal (non-symlink) leaf");

    let payload = b"hardened upload payload";
    file.write_all(payload).expect("write through hardened fd");
    file.flush().expect("flush");
    drop(file);

    // The bytes must land at the real path - not redirected through a
    // symlink, and not silently dropped by the O_NOFOLLOW guard.
    let meta = std::fs::symlink_metadata(&path).expect("stat real path");
    assert!(
        meta.file_type().is_file(),
        "hardened create must land a regular file, got {:?}",
        meta.file_type()
    );
    assert!(
        !meta.file_type().is_symlink(),
        "the real path must never be a symlink after a hardened create"
    );
    assert_eq!(
        std::fs::read(&path).expect("read back real path"),
        payload,
        "payload written through the hardened fd must round-trip intact"
    );
}

#[test]
fn openat_via_sandbox_fallback_for_multi_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let path = root.join("sub").join("created");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("sub/created");
    let file = openat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &path,
        libc::O_WRONLY | libc::O_CREAT,
        0o644,
    )
    .expect("openat fallback create");
    drop(file);

    assert!(
        path.exists(),
        "multi-component path must fall back to std OpenOptions"
    );
}

#[test]
fn openat_via_sandbox_or_fallback_with_no_sandbox() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"present").expect("write");

    let leaf = Path::new("file");
    let mut file = openat_via_sandbox_or_fallback(None, &root, leaf, &path, libc::O_RDONLY, 0)
        .expect("openat no-sandbox fallback");
    use std::io::Read;
    let mut buf = String::new();
    file.read_to_string(&mut buf).expect("read");
    assert_eq!(buf, "present");
}

#[test]
fn readlinkat_returns_target_for_symlink() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let target = root.join("target");
    std::fs::write(&target, b"x").expect("write target");
    let link = root.join("link");
    symlink(&target, &link).expect("symlink");

    let dirfd = secure_open_dir(&root).expect("open root");
    let got = readlinkat(dirfd.as_fd(), OsStr::new("link")).expect("readlinkat");
    assert_eq!(got, target);
}

#[test]
fn readlinkat_returns_einval_for_non_symlink() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("file"), b"x").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    let err = readlinkat(dirfd.as_fd(), OsStr::new("file")).expect_err("non-symlink must error");
    assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
}

#[test]
fn readlinkat_via_sandbox_returns_target_for_symlink() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let target = root.join("target");
    std::fs::write(&target, b"x").expect("write target");
    let link = root.join("link");
    symlink(&target, &link).expect("symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("link");
    let got = readlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &link)
        .expect("readlinkat sandbox");
    assert_eq!(got, target);
}

#[test]
fn readlinkat_via_sandbox_returns_einval_for_non_symlink() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("file");
    std::fs::write(&path, b"x").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("file");
    let err = readlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &path)
        .expect_err("non-symlink must error");
    assert_eq!(err.raw_os_error(), Some(libc::EINVAL));
}

#[test]
fn readlinkat_via_sandbox_falls_back_for_multi_component() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("sub")).expect("mkdir sub");
    let target = root.join("sub").join("target");
    std::fs::write(&target, b"x").expect("write target");
    let link = root.join("sub").join("link");
    symlink(&target, &link).expect("symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("sub/link");
    let got = readlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &link)
        .expect("readlinkat fallback");
    assert_eq!(got, target);
}

// recursive_unlinkat_via_sandbox_or_fallback tests (SEC-1.s)

fn build_three_deep_tree(root: &Path, leaf: &str) {
    let l1 = root.join(leaf);
    let l2 = l1.join("b");
    let l3 = l2.join("c");
    std::fs::create_dir_all(&l3).expect("mkdir -p");
    std::fs::write(l1.join("sibling-file"), b"sibling").expect("sibling file");
    std::fs::write(l2.join("mid-file"), b"mid").expect("mid file");
    std::fs::write(l3.join("file"), b"leaf-bytes").expect("leaf file");
    symlink(Path::new("../mid-file"), l3.join("symlink-to-mid")).expect("symlink in leaf");
}

#[test]
fn recursive_unlinkat_removes_three_deep_tree() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    build_three_deep_tree(&root, "tree");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("tree");
    let target = root.join(leaf);
    recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &target, false)
        .expect("recursive unlinkat");

    assert!(!target.exists(), "tree must be gone");
    let remaining: Vec<_> = std::fs::read_dir(&root)
        .expect("read root")
        .map(|e| e.expect("dirent").file_name())
        .collect();
    assert!(remaining.is_empty(), "root must be empty: {remaining:?}");
}

/// upstream: delete.c:151-241 delete_dir_contents() removes one entry at a
/// time, so a signal leaves every entry it had not reached, and the directory.
#[test]
fn recursive_unlinkat_until_stops_before_the_next_entry() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Lets the descent enter the root and remove one child.
    fn stop_at_third_question() -> bool {
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        ASKED.fetch_add(1, Ordering::Relaxed) >= 2
    }

    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("tree");
    std::fs::create_dir(&tree).expect("mkdir");
    for name in ["a", "b", "c"] {
        std::fs::write(tree.join(name), b"x").expect("write");
    }
    let dirfd = secure_open_dir(&root).expect("open root");

    let error = recursive_unlinkat_until(
        dirfd.as_fd(),
        OsStr::new("tree"),
        false,
        stop_at_third_question,
    )
    .expect_err("the descent stops");

    assert!(crate::signal::is_shutdown_error(&error), "{error}");
    assert_eq!(std::fs::read_dir(&tree).expect("read").count(), 2);
}

/// The directory is empty, but the stop came before its `rmdir`.
#[test]
fn recursive_unlinkat_until_keeps_the_directory_after_a_stop() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn stop_at_third_question() -> bool {
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        ASKED.fetch_add(1, Ordering::Relaxed) >= 2
    }

    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("tree");
    std::fs::create_dir(&tree).expect("mkdir");
    std::fs::write(tree.join("only"), b"x").expect("write");
    let dirfd = secure_open_dir(&root).expect("open root");

    let error = recursive_unlinkat_until(
        dirfd.as_fd(),
        OsStr::new("tree"),
        false,
        stop_at_third_question,
    )
    .expect_err("the descent stops");

    assert!(crate::signal::is_shutdown_error(&error), "{error}");
    assert_eq!(std::fs::read_dir(&tree).expect("kept").count(), 0);
}

#[test]
fn recursive_unlinkat_treats_missing_root_as_success() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("does-not-exist");
    let target = root.join(leaf);
    recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &target, false)
        .expect("missing leaf must be idempotent success");
}

#[test]
fn recursive_unlinkat_refuses_to_follow_symlink_at_descent_root() {
    // SEC-1.s core invariant: a symlink at the descent root must
    // never be dereferenced; the helper must refuse with ELOOP and
    // leave the symlink target intact.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, b"do-not-touch").expect("sentinel");

    let link = root.join("link-to-outside");
    symlink(&outside, &link).expect("symlink outside");

    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let leaf = Path::new("link-to-outside");
    let err = recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &link, false)
        .expect_err("symlink at root must be refused");
    // Linux returns ENOTDIR when O_DIRECTORY + O_NOFOLLOW races a symlink
    // (the kernel checks the symlink-not-a-directory class before the
    // O_NOFOLLOW refusal), while POSIX-strict implementations return
    // ELOOP. Either is acceptable: neither follows the symlink.
    let errno = err.raw_os_error();
    assert!(
        errno == Some(libc::ELOOP) || errno == Some(libc::ENOTDIR),
        "expected ELOOP or ENOTDIR (symlink not followed), got {err:?}"
    );
    assert!(sentinel.exists(), "sentinel must be intact");
    assert!(outside.exists(), "outside dir must be intact");
}

#[test]
fn recursive_unlinkat_unlinks_symlinks_inside_tree_without_following() {
    // Symlinks beneath the descent root must be unlinked as files
    // (their inode goes away) without the helper following them
    // into the link target. We assert the target survives.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    let sentinel = outside.join("sentinel");
    std::fs::write(&sentinel, b"do-not-touch").expect("sentinel");

    let tree = root.join("tree");
    std::fs::create_dir(&tree).expect("mkdir tree");
    symlink(&outside, tree.join("escape")).expect("symlink escape");
    std::fs::write(tree.join("file"), b"x").expect("file");

    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let leaf = Path::new("tree");
    recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &tree, false)
        .expect("recursive unlinkat");
    assert!(!tree.exists(), "tree must be gone");
    assert!(
        sentinel.exists(),
        "escape symlink must not have been followed"
    );
    assert!(outside.exists(), "outside directory must still exist");
}

#[test]
fn recursive_unlinkat_fallback_matches_std_remove_dir_all() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    build_three_deep_tree(&root, "sandbox_tree");
    build_three_deep_tree(&root, "control_tree");

    // Fallback path: pass `None` for the sandbox so the helper
    // delegates to `std::fs::remove_dir_all`.
    let sandbox_target = root.join("sandbox_tree");
    recursive_unlinkat_via_sandbox_or_fallback(
        None,
        &root,
        Path::new("sandbox_tree"),
        &sandbox_target,
        false,
    )
    .expect("fallback remove");

    // Control: directly call std::fs::remove_dir_all.
    let control_target = root.join("control_tree");
    std::fs::remove_dir_all(&control_target).expect("std remove");

    assert!(!sandbox_target.exists());
    assert!(!control_target.exists());
}

#[test]
fn recursive_unlinkat_fallback_treats_missing_root_as_success() {
    // Fallback path mirrors the sandbox path's idempotent-ENOENT
    // policy so callers can rely on a single error contract
    // regardless of which path is taken.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let leaf = Path::new("does-not-exist");
    let target = root.join(leaf);
    recursive_unlinkat_via_sandbox_or_fallback(None, &root, leaf, &target, false)
        .expect("fallback must absorb ENOENT on root");
}

#[test]
fn recursive_unlinkat_removes_multi_component_relative_end_to_end() {
    // Multi-component relative paths anchor their parent under
    // RESOLVE_BENEATH where supported and fall back to the path-based
    // walk otherwise; either way the helper must remove the subtree
    // end-to-end while leaving the parent directory intact.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("outer")).expect("mkdir outer");
    let inner = root.join("outer").join("inner");
    std::fs::create_dir(&inner).expect("mkdir inner");
    std::fs::write(inner.join("file"), b"x").expect("write");

    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let rel = Path::new("outer/inner");
    recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &inner, false)
        .expect("multi-component fallback");

    assert!(!inner.exists(), "inner tree must be gone");
    assert!(root.join("outer").exists(), "outer must remain");
}

#[test]
fn recursive_unlinkat_propagates_enotdir_for_non_directory_leaf() {
    // A non-directory at the descent root surfaces ENOTDIR
    // verbatim from openat(O_DIRECTORY).
    let (_keep, root) = test_support::create_canonical_tempdir();
    let path = root.join("not-a-dir");
    std::fs::write(&path, b"hello").expect("write file");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let leaf = Path::new("not-a-dir");
    let err = recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &path, false)
        .expect_err("non-directory leaf must error");
    assert_eq!(
        err.raw_os_error(),
        Some(libc::ENOTDIR),
        "expected ENOTDIR, got {err:?}"
    );
    // The non-directory entry must survive the failed call.
    assert!(path.exists(), "non-dir leaf must be untouched on ENOTDIR");
}

#[test]
fn recursive_unlinkat_handles_wide_directory() {
    // Exercises the `read_dir_entries` collect loop with enough
    // entries that the `readdir(3)` walk wraps several internal
    // buffer-fill rounds.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("wide");
    std::fs::create_dir(&tree).expect("mkdir wide");
    for i in 0..256 {
        std::fs::write(tree.join(format!("file-{i:03}")), b"x").expect("write");
    }
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let leaf = Path::new("wide");
    recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &tree, false)
        .expect("recursive unlinkat wide");
    assert!(!tree.exists());
}

#[test]
fn recursive_unlinkat_via_sandbox_or_fallback_with_no_sandbox_removes_tree() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    build_three_deep_tree(&root, "tree");
    let leaf = Path::new("tree");
    let target = root.join(leaf);
    recursive_unlinkat_via_sandbox_or_fallback(None, &root, leaf, &target, false)
        .expect("no-sandbox fallback");
    assert!(!target.exists());
}

/// `true` when the test runs as root, in which case every permission
/// bit is bypassed and the `DEL_NO_UID_WRITE` chmod-before-delete fix
/// below is both meaningless and untestable.
fn running_as_root() -> bool {
    // SAFETY: `geteuid(2)` is a pure accessor with no arguments and no
    // failure mode.
    #[allow(unsafe_code)]
    let euid = unsafe { libc::geteuid() };
    euid == 0
}

// DEL_NO_UID_WRITE chmod-before-delete tests (upstream delete.c:229-230 /
// 291-292): a directory we own but cannot write to must still be emptied
// and removed under --delete rather than failing with EACCES.

#[test]
fn recursive_unlinkat_removes_owned_read_only_directory() {
    if running_as_root() {
        return;
    }

    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("readonly");
    std::fs::create_dir(&tree).expect("mkdir");
    std::fs::write(tree.join("extraneous"), b"x").expect("write");
    std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o555)).expect("chmod 0555");

    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let leaf = Path::new("readonly");
    let result =
        recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &tree, false);
    // Defensive restore so a failed assertion below still leaves the
    // tempdir removable by the `TempDir` drop.
    let _ = std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755));

    result.expect("a read-only owned directory must be removable, matching upstream");
    assert!(!tree.exists(), "read-only directory must be gone");
}

#[test]
fn recursive_unlinkat_removes_nested_owned_read_only_directory() {
    // Exercises the recursive (non-top-level) call site: upstream's
    // delete_dir_contents() chmods a doomed child before descending into
    // it, not just the top-level delete_item() candidate.
    if running_as_root() {
        return;
    }

    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("tree");
    let nested = tree.join("readonly-child");
    std::fs::create_dir_all(&nested).expect("mkdir -p");
    std::fs::write(nested.join("extraneous"), b"x").expect("write");
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o555)).expect("chmod 0555");

    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let leaf = Path::new("tree");
    let result =
        recursive_unlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, leaf, &tree, false);
    let _ = std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755));

    result.expect("a nested owned read-only directory must not block removal");
    assert!(!tree.exists());
}

#[test]
fn recursive_unlinkat_fallback_removes_owned_read_only_directory() {
    // Same fix exercised through the no-sandbox std::fs::remove_dir_all
    // retry path (recursive_unlinkat_via_sandbox_or_fallback's fallback
    // arm).
    if running_as_root() {
        return;
    }

    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("readonly");
    std::fs::create_dir(&tree).expect("mkdir");
    std::fs::write(tree.join("extraneous"), b"x").expect("write");
    std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o555)).expect("chmod 0555");

    let result = recursive_unlinkat_via_sandbox_or_fallback(
        None,
        &root,
        Path::new("readonly"),
        &tree,
        false,
    );
    let _ = std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755));

    result.expect("the no-sandbox fallback must also honor DEL_NO_UID_WRITE");
    assert!(!tree.exists());
}

/// Under a non-zero am_root (`--super` or `--fake-super` as non-root)
/// rsync 3.5.2 withholds the owner-write grant (delete.c:229 `!am_root`),
/// so the read-only directory and its entry survive and the delete fails.
fn assert_am_root_keeps_owned_read_only_directory(use_sandbox: bool) {
    if running_as_root() {
        return;
    }

    let (_keep, root) = test_support::create_canonical_tempdir();
    let tree = root.join("readonly");
    std::fs::create_dir(&tree).expect("mkdir");
    std::fs::write(tree.join("extraneous"), b"x").expect("write");
    std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o555)).expect("chmod 0555");

    let sandbox = use_sandbox.then(|| DirSandbox::open_root(&root).expect("sandbox"));
    let result = recursive_unlinkat_via_sandbox_or_fallback(
        sandbox.as_ref(),
        &root,
        Path::new("readonly"),
        &tree,
        true,
    );
    let mode = std::fs::metadata(&tree)
        .expect("tree kept")
        .permissions()
        .mode()
        & 0o777;
    let _ = std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755));

    assert!(result.is_err(), "the delete must fail without the grant");
    assert_eq!(mode, 0o555, "no owner-write bit may be added");
    assert!(tree.join("extraneous").exists(), "the entry must survive");
}

#[test]
fn recursive_unlinkat_am_root_keeps_owned_read_only_directory() {
    assert_am_root_keeps_owned_read_only_directory(true);
}

#[test]
fn recursive_unlinkat_fallback_am_root_keeps_owned_read_only_directory() {
    assert_am_root_keeps_owned_read_only_directory(false);
}

// read_dir_via_sandbox_or_fallback tests (SEC-1.q2)

fn collect_names(outcome: ReadDirOutcome) -> Vec<std::ffi::OsString> {
    outcome
        .map(|res| res.expect("dir entry").into_file_name())
        .collect()
}

#[test]
fn read_dir_via_sandbox_lists_root_when_relative_is_empty() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("a"), b"x").expect("write a");
    std::fs::create_dir(root.join("b")).expect("mkdir b");
    symlink(root.join("a"), root.join("c")).expect("symlink c");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let outcome = read_dir_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new(""),
        &root,
        SymlinkedDir::Refuse,
    )
    .expect("read_dir");
    assert!(matches!(outcome, ReadDirOutcome::At(_)));

    let mut names: Vec<_> = collect_names(outcome)
        .into_iter()
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["a", "b", "c"]);
}

#[test]
fn read_dir_via_sandbox_lists_single_component_subdir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let sub = root.join("sub");
    std::fs::create_dir(&sub).expect("mkdir sub");
    std::fs::write(sub.join("file"), b"x").expect("write file");
    std::fs::create_dir(sub.join("nested")).expect("mkdir nested");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let outcome = read_dir_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("sub"),
        &sub,
        SymlinkedDir::Refuse,
    )
    .expect("read_dir");
    assert!(matches!(outcome, ReadDirOutcome::At(_)));

    let entries: Vec<_> = outcome.map(|res| res.expect("entry")).collect();
    assert_eq!(entries.len(), 2);
    let mut by_name: std::collections::HashMap<_, _> = entries
        .into_iter()
        .map(|e| (e.file_name().to_os_string(), e.file_type()))
        .collect();
    let file_kind = by_name.remove(OsStr::new("file")).expect("file present");
    let nested_kind = by_name
        .remove(OsStr::new("nested"))
        .expect("nested present");
    assert_eq!(file_kind, Some(EntryKind::Other));
    assert_eq!(nested_kind, Some(EntryKind::Dir));
}

#[test]
fn read_dir_via_sandbox_anchors_a_multi_component_path() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let nested = root.join("a/b");
    std::fs::create_dir_all(&nested).expect("mkdir -p");
    std::fs::write(nested.join("leaf"), b"x").expect("write leaf");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let outcome = read_dir_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("a/b"),
        &nested,
        SymlinkedDir::Refuse,
    )
    .expect("read_dir");
    assert!(
        matches!(outcome, ReadDirOutcome::At(_)),
        "multi-component path must be listed beneath the sandback"
    );
    let names = collect_names(outcome);
    assert_eq!(names.len(), 1);
    assert_eq!(names[0], OsStr::new("leaf"));
}

// upstream: flist.c:2413 - get_dirlist() lists through a plain opendir(), so
// a symlinked parent is followed. Listing is not the confinement boundary:
// the removal of each listed name is what the secure walk refuses.
#[test]
fn read_dir_via_sandbox_follows_a_symlinked_parent_like_opendir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir_all(outside.join("b")).expect("mkdir outside/b");
    std::fs::write(outside.join("b/secret"), b"x").expect("secret");
    let dest = root.join("dest");
    std::fs::create_dir(&dest).expect("mkdir dest");
    symlink(&outside, dest.join("a")).expect("swap a for a symlink");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");

    let nested = dest.join("a/b");
    let outcome = read_dir_via_sandbox_or_fallback(
        Some(&sandbox),
        &dest,
        Path::new("a/b"),
        &nested,
        SymlinkedDir::Follow,
    )
    .expect("opendir follows the link");
    assert_eq!(collect_names(outcome), ["secret"]);

    let victim = nested.join("secret");
    let error = unlink_via_sandbox_or_fallback(
        Some(&sandbox),
        &dest,
        Path::new("a/b/secret"),
        &victim,
        UnlinkFlags::File,
    )
    .expect_err("the removal stays confined");
    assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    assert!(victim.exists(), "the file outside must survive");
}

#[test]
fn read_dir_via_sandbox_falls_back_when_sandbox_absent() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::write(root.join("file"), b"x").expect("write");

    let outcome =
        read_dir_via_sandbox_or_fallback(None, &root, Path::new(""), &root, SymlinkedDir::Refuse)
            .expect("read_dir");
    assert!(matches!(outcome, ReadDirOutcome::Std(_)));
    let names = collect_names(outcome);
    assert_eq!(names.len(), 1);
    assert_eq!(names[0], OsStr::new("file"));
}

// upstream: flist.c:2413 - a directory symlink that leaves the destination
// is still listed (plain opendir()); only removals below it are refused.
#[test]
fn read_dir_via_sandbox_lists_through_an_escaping_symlink_leaf() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    std::fs::write(outside.join("sentinel"), b"do-not-touch").expect("sentinel");
    let dest = root.join("dest");
    std::fs::create_dir(&dest).expect("mkdir dest");
    let link = dest.join("link");
    symlink(&outside, &link).expect("symlink");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");

    let outcome = read_dir_via_sandbox_or_fallback(
        Some(&sandbox),
        &dest,
        Path::new("link"),
        &link,
        SymlinkedDir::Follow,
    )
    .expect("opendir follows the link");
    assert_eq!(collect_names(outcome), ["sentinel"]);
}

// upstream: flist.c:2413 - get_dirlist() opens with a following opendir(),
// so `--keep-dirlinks --delete` sweeps the directory an in-tree symlink names.
// A refused listing here leaves that directory's extraneous files in place.
#[test]
fn read_dir_via_sandbox_lists_through_an_in_tree_symlink_leaf() {
    let (_keep, dest) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(dest.join("real/sub")).expect("mkdir real/sub");
    std::fs::write(dest.join("real/extraneous"), b"x").expect("write extraneous");
    symlink("real", dest.join("link")).expect("symlink link -> real");
    symlink("../../real", dest.join("real/sub/up")).expect("symlink up -> ../../real");
    let sandbox = DirSandbox::open_root(&dest).expect("open sandbox");

    for relative in ["link", "real/sub/up"] {
        let outcome = read_dir_via_sandbox_or_fallback(
            Some(&sandbox),
            &dest,
            Path::new(relative),
            &dest.join(relative),
            SymlinkedDir::Follow,
        )
        .unwrap_or_else(|error| panic!("{relative}: {error}"));
        let mut names = collect_names(outcome);
        names.sort();
        assert_eq!(names, ["extraneous", "sub"], "{relative}");
    }
}

/// WHY: without `--keep-dirlinks` a symlink is not the directory the delete
/// pass wants to sweep, wherever it points; listing through it deletes files
/// that belong to another name, or to no part of the destination. The caller
/// has no sandbox under `--insecure-links`, so that arm must refuse as well.
///
/// upstream: generator.c:451-453 `do_delete_pass()`.
#[test]
fn read_dir_refuses_what_is_not_a_directory_with_and_without_a_sandbox() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    let dest = root.join("dest");
    std::fs::create_dir_all(dest.join("real/sub")).expect("mkdir real/sub");
    std::fs::write(dest.join("file"), b"x").expect("write file");
    symlink("real", dest.join("inside")).expect("symlink inside");
    symlink(&outside, dest.join("leaving")).expect("symlink leaving");
    symlink("nowhere", dest.join("dangling")).expect("symlink dangling");
    symlink("..", dest.join("real/sub/up")).expect("symlink up");
    let sandbox = DirSandbox::open_root(&dest).expect("open sandbox");

    for sandbox in [Some(&sandbox), None] {
        for relative in ["file", "inside", "leaving", "dangling", "real/sub/up"] {
            let error = read_dir_via_sandbox_or_fallback(
                sandbox,
                &dest,
                Path::new(relative),
                &dest.join(relative),
                SymlinkedDir::Refuse,
            )
            .expect_err(relative);
            assert!(
                matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)),
                "{relative}, sandbox {}: {error:?}",
                sandbox.is_some()
            );
        }
        let outcome = read_dir_via_sandbox_or_fallback(
            sandbox,
            &dest,
            Path::new("real"),
            &dest.join("real"),
            SymlinkedDir::Refuse,
        )
        .expect("a directory is listed");
        assert_eq!(collect_names(outcome), ["sub"]);
    }
}

/// The destination argument itself may be a symlink the operator named.
#[test]
fn read_dir_without_a_sandbox_follows_the_destination_root() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("real/sub")).expect("mkdir real/sub");
    let dest = root.join("dest");
    symlink("real", &dest).expect("symlink dest");

    let outcome =
        read_dir_via_sandbox_or_fallback(None, &dest, Path::new(""), &dest, SymlinkedDir::Refuse)
            .expect("the named root is followed");
    assert_eq!(collect_names(outcome), ["sub"]);
}

#[test]
fn read_dir_view_via_sandbox_matches_std_for_subdir_listing() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let sub = root.join("sub");
    std::fs::create_dir(&sub).expect("mkdir sub");
    std::fs::write(sub.join("a"), b"a").expect("write a");
    std::fs::write(sub.join("b"), b"b").expect("write b");
    std::fs::create_dir(sub.join("c")).expect("mkdir c");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let via_at = read_dir_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("sub"),
        &sub,
        SymlinkedDir::Refuse,
    )
    .expect("via at");
    let mut at_names = collect_names(via_at);
    at_names.sort();

    let via_std =
        read_dir_via_sandbox_or_fallback(None, &root, Path::new("sub"), &sub, SymlinkedDir::Refuse)
            .expect("via std");
    let mut std_names = collect_names(via_std);
    std_names.sort();

    assert_eq!(at_names, std_names, "sandbox and std listings must agree");
}

// SEC nested-path parent anchoring (RESOLVE_BENEATH) tests.
//
// These cover the interior-directory TOCTOU gap the single-component
// fast path could not close: for `dest/a/b/leaf` the leaf op must be
// confined to a parent resolved beneath the sandbox root, so a swapped
// interior symlink (`a/b -> outside`) cannot redirect the op. The kernel
// refuses the escape where it has `openat2`, the portable per-component
// walk everywhere else; both report ELOOP.

#[test]
fn nested_symlinkat_via_sandbox_creates_under_interior_dir() {
    // Legitimate nested create: `a/b/link` with real interior dirs must
    // succeed and place the symlink exactly under the resolved parent.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/b/link");
    let link_path = root.join(rel);
    symlinkat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &link_path,
        Path::new("../target"),
    )
    .expect("nested symlinkat");

    let meta = std::fs::symlink_metadata(&link_path).expect("stat link");
    assert!(meta.is_symlink(), "nested symlink must be created");
}

#[test]
fn nested_symlinkat_via_sandbox_allows_legit_intree_symlink() {
    // RESOLVE_BENEATH must NOT reject an in-tree symlink along the path:
    // `a/blink -> b` (both inside root) is legitimate and the create at
    // `a/blink/link` must resolve through it to `a/b/link`.
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    // In-tree relative symlink a/blink -> b.
    symlink("b", root.join("a/blink")).expect("plant in-tree symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/blink/link");
    let link_path = root.join(rel);
    symlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &link_path, Path::new("t"))
        .expect("create through in-tree symlink must succeed");

    // The real entry lands under the resolved directory a/b.
    let resolved = root.join("a/b/link");
    assert!(
        std::fs::symlink_metadata(&resolved).is_ok(),
        "entry must exist under the symlink target dir a/b"
    );
}

#[test]
fn nested_symlinkat_via_sandbox_refuses_interior_symlink_escape() {
    // The keystone security assertion: an interior directory swapped for
    // a symlink pointing OUTSIDE the root must not let the create escape.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    std::fs::create_dir(root.join("a")).expect("mkdir a");
    // a/evil -> ../outside : an interior-component symlink that escapes
    // beneath the sandbox root.
    symlink(&outside, root.join("a/evil")).expect("plant escaping symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/evil/pwned");
    let link_path = root.join(rel);
    let result = symlinkat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &link_path,
        Path::new("payload"),
    );

    let err = result.expect_err("interior symlink escape must be refused");
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err}");
    assert!(
        !outside.join("pwned").exists(),
        "no entry may be created outside the root"
    );
}

#[test]
fn nested_unlinkat_via_sandbox_refuses_interior_symlink_escape() {
    // Deleting `a/evil/victim` where `a/evil -> outside` must not reach
    // the outside file when anchoring is live.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    let victim = outside.join("victim");
    std::fs::write(&victim, b"keep me").expect("write victim");
    std::fs::create_dir(root.join("a")).expect("mkdir a");
    symlink(&outside, root.join("a/evil")).expect("plant escaping symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/evil/victim");
    let link_path = root.join(rel);
    let result =
        unlink_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &link_path, UnlinkFlags::File);

    let err = result.expect_err("unlink through interior symlink escape must be refused");
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err}");
    assert!(
        victim.exists(),
        "outside victim must survive a refused unlink"
    );
}

#[test]
fn nested_mkdirat_via_sandbox_creates_under_interior_dir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/b/newdir");
    let dir_path = root.join(rel);
    mkdirat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &dir_path, 0o755)
        .expect("nested mkdirat");

    assert!(dir_path.is_dir(), "nested directory must be created");
}

/// The `S_IFIFO` type bits ORed with the requested permission bits, as
/// upstream's `do_mknod_at()` receives `file->mode`.
fn fifo_mode() -> u32 {
    // POSIX `S_IFIFO` octal literal rather than `libc::S_IFIFO as u32`: the
    // constant is `u32` on Linux (so the cast trips `unnecessary_cast`) but
    // `u16` on Apple targets. Pinned to libc by `s_if_type_bits_match_libc`.
    0o010000 | 0o644
}

/// Non-vacuity companion for the FIFO-confinement pin (single-component
/// arm): a safe leaf directly under the sandbox anchor still materialises the
/// node, so a refusal in the escape test below is a real defence and not a
/// helper that refuses everything.
#[test]
fn fifo_via_sandbox_creates_single_component_leaf() {
    use std::os::unix::fs::FileTypeExt;

    let (_keep, root) = test_support::create_canonical_tempdir();
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("pipe");
    let node_path = root.join(rel);
    mknodat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &node_path,
        fifo_mode(),
        0,
        false,
    )
    .expect("single-component FIFO must be created beneath the anchor");

    let meta = std::fs::symlink_metadata(&node_path).expect("stat fifo");
    assert!(meta.file_type().is_fifo(), "a FIFO node must be created");
}

/// Non-vacuity companion for the nested arm: a FIFO named through real
/// interior directories lands exactly under the resolved parent.
#[test]
fn nested_fifo_via_sandbox_creates_under_interior_dir() {
    use std::os::unix::fs::FileTypeExt;

    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/b/pipe");
    let node_path = root.join(rel);
    mknodat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &node_path,
        fifo_mode(),
        0,
        false,
    )
    .expect("nested FIFO must be created beneath the resolved parent");

    let meta = std::fs::symlink_metadata(&node_path).expect("stat fifo");
    assert!(
        meta.file_type().is_fifo(),
        "a nested FIFO node must be created"
    );
}

/// The keystone FIFO-confinement pin: an interior directory component swapped
/// for a symlink pointing OUTSIDE the sandbox root must not let the node
/// creation escape. This is the structural TOCTOU `do_mknod_at()`'s
/// secure_relpath arm closes (`syscall.c:1914-1931`); reverting the wrapper's
/// anchored create to a path-based `mknod` on the full path lets the symlink be
/// followed and the node appear at the outside target, reddening this test.
#[test]
fn nested_fifo_via_sandbox_refuses_interior_symlink_escape() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).expect("mkdir outside");
    std::fs::create_dir(root.join("a")).expect("mkdir a");
    // a/evil -> ../outside : an interior-component symlink that escapes the root.
    symlink(&outside, root.join("a/evil")).expect("plant escaping symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/evil/pwned");
    let node_path = root.join(rel);
    let result = mknodat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        rel,
        &node_path,
        fifo_mode(),
        0,
        false,
    );

    let err = result.expect_err("interior symlink escape must be refused");
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err}");
    assert!(
        !outside.join("pwned").exists(),
        "no FIFO node may be created outside the sandbox root"
    );
}

/// The `S_IFSOCK` type bits with permission bits, see [`fifo_mode`].
fn socket_mode() -> u32 {
    crate::path_node::S_IFSOCK | 0o755
}

/// Creates the socket `rel` beneath `root` through a sandbox on it.
fn create_socket(root: &Path, rel: &str) -> std::io::Result<()> {
    let sandbox = DirSandbox::open_root(root).expect("sandbox");
    mknodat_via_sandbox_or_fallback(
        Some(&sandbox),
        root,
        Path::new(rel),
        &root.join(rel),
        socket_mode(),
        0,
        false,
    )
}

/// A socket behind a leaving link is refused with the walk's own error, and
/// the outside entry of that name stays. `EOPNOTSUPP` would make the caller
/// skip it with exit 0.
#[test]
fn nested_socket_via_sandbox_refuses_interior_symlink_escape() {
    let (_keep, base) = test_support::create_canonical_tempdir();
    let (root, outside) = (base.join("root"), base.join("outside"));
    std::fs::create_dir(&root).expect("mkdir root");
    std::fs::create_dir(&outside).expect("mkdir outside");
    std::fs::write(outside.join("e"), "kept").expect("outside file");
    symlink("../outside", root.join("evil")).expect("plant escaping symlink");

    let error = create_socket(&root, "evil/e").expect_err("the escape must be refused");
    assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{error}");
    let kept = std::fs::read(outside.join("e")).expect("outside file");
    assert_eq!(kept, b"kept");
}

/// `mknodat(2)` makes every type on Linux, nested or not.
#[cfg(target_os = "linux")]
#[test]
fn socket_via_sandbox_is_created_at_every_depth() {
    use std::os::unix::fs::FileTypeExt;

    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("a")).expect("mkdir a");
    for rel in ["e", "a/e"] {
        create_socket(&root, rel).expect(rel);
        let stat = std::fs::symlink_metadata(root.join(rel)).expect("stat socket");
        assert!(stat.file_type().is_socket(), "{rel}");
    }
}

/// An entry that is in the way is never removed here. A top-level socket keeps
/// the kernel's error, a nested one is `EOPNOTSUPP` (syscall.c:4851-4865).
#[test]
fn failed_socket_via_sandbox_keeps_the_entry_in_the_way() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("a")).expect("mkdir a");
    for rel in ["e", "a/e"] {
        std::fs::write(root.join(rel), "kept").expect("old file");
        let error = create_socket(&root, rel).expect_err(rel);
        if rel == "a/e" {
            assert_eq!(
                error.raw_os_error(),
                Some(libc::EOPNOTSUPP),
                "{rel}: {error}"
            );
        }
        #[cfg(target_os = "linux")]
        if rel == "e" {
            assert_eq!(error.raw_os_error(), Some(libc::EEXIST), "{rel}: {error}");
        }
        assert_eq!(std::fs::read(root.join(rel)).expect("old file"), b"kept");
    }
}

#[test]
fn nested_lstat_via_sandbox_stats_under_interior_dir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    std::fs::write(root.join("a/b/file"), b"hi").expect("write");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/b/file");
    let full = root.join(rel);
    let outcome =
        lstat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &full).expect("nested lstat");
    // dev/ino must match the real entry regardless of which path served.
    let std_meta = std::fs::symlink_metadata(&full).expect("std stat");
    assert_eq!(outcome.dev(), std_meta.dev());
    assert_eq!(outcome.ino(), std_meta.ino());
}

#[test]
fn nested_renameat_via_sandbox_commits_under_interior_dir() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    std::fs::write(root.join("a/b/tmp"), b"payload").expect("write tmp");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let old_rel = Path::new("a/b/tmp");
    let new_rel = Path::new("a/b/final");
    let old_full = root.join(old_rel);
    let new_full = root.join(new_rel);
    renameat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        old_rel,
        &old_full,
        &root,
        new_rel,
        &new_full,
        true,
    )
    .expect("nested renameat");

    assert!(!old_full.exists(), "temp name must be gone after rename");
    assert_eq!(
        std::fs::read(&new_full).expect("read final"),
        b"payload",
        "final name must hold the renamed payload"
    );
}

#[test]
fn single_component_symlinkat_unchanged_by_nested_path() {
    // Regression guard: the common single-component case must still take
    // the existing fast path and behave byte-identically.
    let (_keep, root) = test_support::create_canonical_tempdir();
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("link");
    let link_path = root.join(rel);
    symlinkat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &link_path, Path::new("target"))
        .expect("single-component symlinkat");
    assert!(
        std::fs::symlink_metadata(&link_path)
            .expect("stat")
            .is_symlink(),
        "single-component symlink must still be created"
    );
}

/// `anchor_confined_endpoint` must pick the resolver by the endpoint's
/// provenance, mirroring upstream's three arms in `do_rename_at()`.
///
/// The absolute-outside-root arm is the one that was missing: it degraded to
/// `Ambient` (`AT_FDCWD` + the whole path), which re-resolves an operator
/// `--temp-dir` at commit time and lets a flipped foreign-owned parent
/// substitute attacker content into the destination. Its refusal needs a
/// second uid to observe, so the behavioural proof is the root leg of the
/// upstream 3.5.1 suite (`temp-dir-symlink-injection`); what is pinned here is
/// that the ownership walk is *selected* at all.
///
/// upstream: `syscall.c:2470` (absolute -> `owner_walk_parent`),
/// `:2489` (relative-with-slash -> `secure_relative_open`), `:2493` (slashless
/// -> `AT_FDCWD`).
mod endpoint_provenance {
    use super::super::rename::{ConfinedEndpoint, anchor_confined_endpoint};
    use std::path::Path;

    #[test]
    fn an_endpoint_beneath_the_root_takes_the_confined_walk() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        std::fs::create_dir(root.join("sub")).expect("mkdir");

        let path = root.join("sub/f");
        let endpoint = anchor_confined_endpoint(&root, &path).expect("anchor");

        assert!(
            matches!(endpoint, ConfinedEndpoint::Anchored { .. }),
            "a transfer path must be confined beneath the root, not owner-walked"
        );
    }

    #[test]
    fn an_absolute_endpoint_outside_the_root_takes_the_ownership_walk() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let (_keep_out, outside) = test_support::create_canonical_tempdir();

        let path = outside.join("f0.tmp");
        let endpoint = anchor_confined_endpoint(&root, &path).expect("anchor");

        assert!(
            matches!(endpoint, ConfinedEndpoint::OwnerWalked { .. }),
            "an absolute operator path must be resolved by the ownership walk, \
             not left to ambient path resolution"
        );
    }

    #[test]
    fn a_bare_relative_endpoint_stays_ambient() {
        let (_keep, root) = test_support::create_canonical_tempdir();

        let endpoint = anchor_confined_endpoint(&root, Path::new("f0.tmp")).expect("anchor");

        assert!(
            matches!(endpoint, ConfinedEndpoint::Ambient(_)),
            "a slashless name resolves against AT_FDCWD, as upstream does"
        );
    }
}

/// The `sandbox = None` tail of every `*_via_sandbox_or_fallback` helper.
///
/// These are the ONLY cells that reach that tail. Measured: reverting all five
/// tails to their old `std::fs` form killed nothing in fast_io (1140/1140),
/// transfer (2761/2761) or engine - the routing shipped uncovered until these
/// existed. Each cell asserts the out-of-root VICTIM survives, not merely that
/// the call returned `Err`, because an unwritable parent would produce `Err`
/// too and could not tell a refusal from an unrelated failure.
#[cfg(unix)]
mod no_sandbox_tail {
    use super::*;
    use crate::UnlinkFlags;
    use crate::confinement::{
        Activation, DaemonState, LocalInsecureLinks, ModuleInsecureLinks, ModuleState, Role,
        install_daemon_session, install_session,
    };
    use std::path::{Path, PathBuf};

    struct Fx {
        _keep: tempfile::TempDir,
        root: PathBuf,
        /// Spelled inside the root, lands outside it through a euid-owned
        /// symlink the walk trusts and therefore FOLLOWS.
        escape: PathBuf,
        /// What `escape` really resolves to.
        victim: PathBuf,
        /// The out-of-root directory `escape`'s parent resolves to.
        outside: PathBuf,
    }

    fn fixture() -> Fx {
        let (keep, temp) = test_support::create_canonical_tempdir();
        let root = temp.join("module");
        std::fs::create_dir(&root).expect("mkdir module");
        let outside = temp.join("outside");
        std::fs::create_dir(&outside).expect("mkdir outside");
        let victim = outside.join("secret");
        std::fs::write(&victim, b"OUTSIDE").expect("write victim");
        symlink("../outside", root.join("esc")).expect("symlink esc");
        // The root half of the confinement predicate only fires once a session
        // supplies a root; without it the ownership walk FOLLOWS our own
        // symlink and the tail is inert. See ConfinedFallback's
        // `an_escape_is_not_refused_until_a_confinement_session_installs_a_root`.
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(root.clone()),
        });
        Fx {
            _keep: keep,
            escape: root.join("esc").join("secret"),
            root,
            victim,
            outside,
        }
    }

    #[test]
    fn unlink_tail_refuses_an_escaping_path() {
        let fx = fixture();
        unlink_via_sandbox_or_fallback(
            None,
            &fx.root,
            Path::new("esc/secret"),
            &fx.escape,
            UnlinkFlags::File,
        )
        .expect_err("the tail must apply the three-arm contract, not unlink()");
        assert!(fx.victim.exists(), "the out-of-root victim must survive");
    }

    #[test]
    fn recursive_unlink_tail_refuses_an_escaping_tree() {
        let fx = fixture();
        let victim_dir = fx.outside.join("subdir");
        std::fs::create_dir(&victim_dir).expect("mkdir subdir");
        std::fs::write(victim_dir.join("child"), b"CHILD").expect("write child");
        recursive_unlinkat_via_sandbox_or_fallback(
            None,
            &fx.root,
            Path::new("esc/subdir"),
            &fx.root.join("esc").join("subdir"),
            false,
        )
        .expect_err("the recursive tail must refuse an escaping root");
        assert!(
            victim_dir.join("child").exists(),
            "the out-of-root tree must survive"
        );
    }

    #[test]
    fn mkdir_tail_refuses_an_escaping_path() {
        let fx = fixture();
        let planted = fx.root.join("esc").join("planted");
        mkdirat_via_sandbox_or_fallback(None, &fx.root, Path::new("esc/planted"), &planted, 0o777)
            .expect_err("the tail must refuse an escaping directory name");
        assert!(
            !fx.outside.join("planted").exists(),
            "no directory may appear outside the root"
        );
    }

    #[test]
    fn symlink_tail_refuses_an_escaping_path() {
        let fx = fixture();
        let planted = fx.root.join("esc").join("planted");
        symlinkat_via_sandbox_or_fallback(
            None,
            &fx.root,
            Path::new("esc/planted"),
            &planted,
            Path::new("/etc/passwd"),
        )
        .expect_err("the tail must refuse an escaping link name");
        assert!(
            fx.outside.join("planted").symlink_metadata().is_err(),
            "no link may appear outside the root"
        );
    }

    /// The DAEMON session, which is where this routing is live today.
    ///
    /// `install_daemon_session` always supplies `module.root`, so `root()` is
    /// `Some` and the root half of the predicate fires - unlike
    /// `install_local_session`, whose root is `None` unless the operator named
    /// `--confine-root`. Without this cell the suite would pin only the shape
    /// that a test fixture arranges, never the one production actually
    /// reaches first.
    /// The open tail dropped `O_NOFOLLOW` silently, so a caller asking not to
    /// follow the leaf got a FOLLOWING open and no error.
    ///
    /// The assertion is on WHAT WAS OPENED, not merely that the call failed:
    /// the companion below opens the same link without `O_NOFOLLOW` and reads
    /// the target, which proves the fixture really does have a followable
    /// symlink. Without that pair, a broken fixture would satisfy the refusal
    /// cell for the wrong reason.
    ///
    /// upstream: `syscall.c:2023` - `openat(dfd, bname,
    /// flags | O_NOFOLLOW, mode)`.
    #[test]
    fn open_tail_honours_o_nofollow_on_the_leaf() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        std::fs::write(root.join("target"), b"TARGET").expect("write target");
        symlink("target", root.join("leaf")).expect("symlink leaf");
        let leaf = root.join("leaf");
        assert_eq!(
            std::fs::read_to_string(&leaf).expect("fixture link resolves"),
            "TARGET",
            "the fixture must be a followable symlink, or the refusal below \
             would hold for the wrong reason"
        );
        let err = openat_via_sandbox_or_fallback(
            None,
            &root,
            Path::new("leaf"),
            &leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW,
            0,
        )
        .expect_err("O_NOFOLLOW must reach the syscall, not be dropped");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    }

    /// Non-vacuity companion, and the pin on the rest of the flag word:
    /// `O_DIRECTORY` against a REGULAR file. The deleted translator dropped it
    /// exactly as it dropped `O_NOFOLLOW`, so the open succeeded; a real
    /// `openat(2)` reports `ENOTDIR`.
    ///
    /// This is the companion rather than "the same leaf without `O_NOFOLLOW`":
    /// arm 2 adds `O_NOFOLLOW` on the caller's behalf whatever the caller
    /// asked for (`syscall.c:2023`), so a follow could not be
    /// observed here without contradicting upstream. `O_DIRECTORY` is not
    /// added by either side, so it isolates the flag word itself.
    #[test]
    fn open_tail_honours_o_directory_on_a_regular_file() {
        let (_keep, root) = test_support::create_canonical_tempdir();
        let file = root.join("plain");
        std::fs::write(&file, b"BODY").expect("write plain");
        assert_eq!(
            std::fs::read_to_string(&file).expect("fixture readable"),
            "BODY",
            "the fixture must be an ordinarily openable regular file"
        );
        let err = openat_via_sandbox_or_fallback(
            None,
            &root,
            Path::new("plain"),
            &file,
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        )
        .expect_err("O_DIRECTORY must reach the syscall, not be dropped");
        assert_eq!(err.raw_os_error(), Some(libc::ENOTDIR));
    }

    /// And the same escape shape the other four tails pin, for the open tail.
    #[test]
    fn open_tail_refuses_an_escaping_path() {
        let fx = fixture();
        openat_via_sandbox_or_fallback(
            None,
            &fx.root,
            Path::new("esc/secret"),
            &fx.escape,
            libc::O_RDONLY,
            0,
        )
        .expect_err("the tail must refuse a path escaping the root");
        assert_eq!(
            std::fs::read_to_string(&fx.victim).expect("victim readable"),
            "OUTSIDE",
            "the out-of-root victim must be untouched"
        );
    }

    #[test]
    fn daemon_session_refuses_an_escaping_unlink() {
        let (keep, temp) = test_support::create_canonical_tempdir();
        let root = temp.join("module");
        std::fs::create_dir(&root).expect("mkdir module");
        let outside = temp.join("outside");
        std::fs::create_dir(&outside).expect("mkdir outside");
        let victim = outside.join("secret");
        std::fs::write(&victim, b"OUTSIDE").expect("write victim");
        symlink("../outside", root.join("esc")).expect("symlink esc");
        install_daemon_session(ModuleState {
            root: Some(root.clone()),
            chrooted: false,
            selected: true,
            insecure_links: ModuleInsecureLinks::default(),
        });
        unlink_via_sandbox_or_fallback(
            None,
            &root,
            Path::new("esc/secret"),
            &root.join("esc").join("secret"),
            UnlinkFlags::File,
        )
        .expect_err("a daemon session must refuse a module escape");
        assert!(victim.exists(), "the out-of-module victim must survive");
        drop(keep);
    }

    #[test]
    fn rename_tail_refuses_an_escaping_destination() {
        let fx = fixture();
        let inside = fx.root.join("payload");
        std::fs::write(&inside, b"INSIDE").expect("write inside");
        let landing = fx.root.join("esc").join("moved");
        renameat_via_sandbox_or_fallback(
            None,
            &fx.root,
            Path::new("payload"),
            &inside,
            &fx.root,
            Path::new("esc/moved"),
            &landing,
            true,
        )
        .expect_err("an escaping destination must refuse the whole rename");
        assert!(
            !fx.outside.join("moved").exists(),
            "nothing may land outside the root"
        );
        assert!(inside.exists(), "and the source must be left alone");
    }
}

/// The held parent directory the receiver reuses across a run of files.
///
/// upstream: `syscall.c:4200-4203` - a held ancestor "raced/
/// replaced ... resolves to the original inode the fd holds -- the held-dirfd
/// race-safety property". A symlink swapped in for a directory AFTER it was
/// resolved must therefore never be followed: operations keep landing in the
/// original inode.
mod held_parent {
    use super::*;
    use std::path::PathBuf;

    const CREATE: i32 = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;

    /// `root/a/b` plus an `outside` directory beside the root.
    fn tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (keep, base) = test_support::create_canonical_tempdir();
        let root = base.join("root");
        std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
        let outside = base.join("outside");
        std::fs::create_dir(&outside).expect("mkdir outside");
        (keep, root, outside)
    }

    fn create(sandbox: &DirSandbox, root: &Path, relative: &str) -> std::io::Result<std::fs::File> {
        openat_via_sandbox_or_fallback(
            Some(sandbox),
            root,
            Path::new(relative),
            &root.join(relative),
            CREATE,
            0o600,
        )
    }

    fn commit(
        sandbox: Option<&DirSandbox>,
        root: &Path,
        from: &str,
        to: &str,
    ) -> std::io::Result<()> {
        renameat_via_sandbox_or_fallback(
            sandbox,
            root,
            Path::new(from),
            &root.join(from),
            root,
            Path::new(to),
            &root.join(to),
            true,
        )
    }

    /// Consecutive files in one directory reuse one descriptor: the whole
    /// point of the cache. Asserted on descriptor identity, so a cache that
    /// silently re-resolved per call would fail here.
    #[test]
    fn a_run_of_files_in_one_directory_shares_one_held_descriptor() {
        let (_keep, root, _outside) = tree();
        let sandbox = DirSandbox::open_root(&root).expect("sandbox");
        let first = sandbox.held_parent(Path::new("a/b")).expect("held");
        let again = sandbox.held_parent(Path::new("a/b")).expect("held again");
        assert!(std::sync::Arc::ptr_eq(&first, &again));
        let other = sandbox.held_parent(Path::new("a")).expect("held a");
        assert!(!std::sync::Arc::ptr_eq(&first, &other));
    }

    /// The cache itself never resolves through a symlink, in-tree or not, so
    /// it can never admit what a stricter per-operation resolver refuses; the
    /// caller keeps its own resolver there.
    #[test]
    fn a_symlinked_directory_is_never_held() {
        let (_keep, root, outside) = tree();
        symlink(&outside, root.join("esc")).expect("escaping symlink");
        symlink("a", root.join("inside")).expect("in-tree symlink");
        let sandbox = DirSandbox::open_root(&root).expect("sandbox");
        assert!(sandbox.held_parent(Path::new("esc")).is_none());
        assert!(sandbox.held_parent(Path::new("inside/b")).is_none());
        assert!(sandbox.held_parent(Path::new("a/../a")).is_none());
    }

    /// The swap race on the temp create: `a/b` is held, then renamed away and
    /// replaced by a symlink to `outside`. The next temp in `a/b` must land in
    /// the original directory, never through the planted symlink.
    #[test]
    fn a_symlink_swapped_in_after_caching_is_not_followed_by_the_create() {
        let (_keep, root, outside) = tree();
        let sandbox = DirSandbox::open_root(&root).expect("sandbox");
        create(&sandbox, &root, "a/b/.t1").expect("first temp holds a/b");

        std::fs::rename(root.join("a/b"), root.join("a/b.aside")).expect("move a/b aside");
        symlink(&outside, root.join("a/b")).expect("plant symlink");

        create(&sandbox, &root, "a/b/.t2").expect("second temp");
        assert!(
            !outside.join(".t2").exists(),
            "the create must not follow the swapped-in symlink out of the tree"
        );
        assert!(
            root.join("a/b.aside/.t2").exists(),
            "it lands in the held inode"
        );
    }

    /// The same race on the commit rename: both sides resolve through the held
    /// descriptor, so the committed file stays in the original directory.
    #[test]
    fn a_symlink_swapped_in_after_caching_is_not_followed_by_the_rename() {
        let (_keep, root, outside) = tree();
        let sandbox = DirSandbox::open_root(&root).expect("sandbox");
        create(&sandbox, &root, "a/b/.t1").expect("temp holds a/b");

        std::fs::rename(root.join("a/b"), root.join("a/b.aside")).expect("move a/b aside");
        symlink(&outside, root.join("a/b")).expect("plant symlink");

        commit(Some(&sandbox), &root, "a/b/.t1", "a/b/final").expect("commit rename");
        assert!(
            !outside.join("final").exists(),
            "nothing may land outside the root"
        );
        assert!(root.join("a/b.aside/final").exists());
    }

    /// A directory that was never held is resolved fresh, and a planted escape
    /// is refused exactly as before the cache existed.
    #[test]
    fn a_symlink_planted_before_caching_is_refused_by_the_rename() {
        let (_keep, root, outside) = tree();
        std::fs::write(root.join("a/b/.t1"), b"x").expect("temp");
        std::fs::rename(root.join("a/b"), root.join("a/b.aside")).expect("move a/b aside");
        symlink(&outside, root.join("a/b")).expect("plant symlink");
        std::fs::write(outside.join(".t1"), b"attacker").expect("decoy");

        let sandbox = DirSandbox::open_root(&root).expect("sandbox");
        commit(Some(&sandbox), &root, "a/b/.t1", "a/b/final")
            .expect_err("an escaping parent must refuse the rename");
        assert!(!outside.join("final").exists());
        assert!(outside.join(".t1").exists());
    }

    /// A held directory that vanished is not a verdict: the failed create
    /// releases it and the uncached resolver reports the outcome, here the
    /// recreated directory.
    #[test]
    fn a_held_directory_that_was_replaced_is_resolved_again_after_a_failure() {
        let (_keep, root, _outside) = tree();
        let sandbox = DirSandbox::open_root(&root).expect("sandbox");
        create(&sandbox, &root, "a/b/.t1").expect("temp holds a/b");
        std::fs::remove_file(root.join("a/b/.t1")).expect("rm temp");
        std::fs::remove_dir(root.join("a/b")).expect("rmdir a/b");
        std::fs::create_dir(root.join("a/b")).expect("recreate a/b");

        create(&sandbox, &root, "a/b/.t2").expect("create in the recreated dir");
        assert!(root.join("a/b/.t2").exists());
    }
}

// upstream: receiver.c:1356-1385 - the `EACCES` recovery arms reopen through
// the same resolver as the first arm. A read-only destination in the pinned
// tree makes the first anchored open fail with `EACCES`; the recovery must
// open that pinned file, never the decoy a path retry would reach through the
// swapped destination root.
#[test]
fn inplace_eacces_recovery_stays_beneath_the_pinned_destination() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let (_keep, root) = test_support::create_canonical_tempdir();
    let dest = root.join("dest");
    let pinned = root.join("dest.pinned");
    let outside = root.join("outside");
    std::fs::create_dir_all(dest.join("sub")).expect("mkdir dest/sub");
    std::fs::create_dir_all(outside.join("sub")).expect("mkdir outside/sub");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");
    std::fs::rename(&dest, &pinned).expect("move dest aside");
    symlink(&outside, &dest).expect("swap the destination root");
    let pinned_file = pinned.join("sub/f");
    std::fs::write(&pinned_file, b"pinned").expect("pinned file");
    std::fs::set_permissions(&pinned_file, std::fs::Permissions::from_mode(0o444))
        .expect("read-only");
    std::fs::write(outside.join("sub/f"), b"decoy").expect("decoy");

    let full = dest.join("sub/f");
    let mut file = open_inplace_output_via_sandbox_or_fallback(
        Some(&sandbox),
        &dest,
        Path::new("sub/f"),
        &full,
        false,
    )
    .expect("the read-only recovery opens the pinned file");
    file.write_all(b"PINNED").expect("write");
    drop(file);

    assert_eq!(std::fs::read(&pinned_file).unwrap(), b"PINNED");
    assert_eq!(std::fs::read(outside.join("sub/f")).unwrap(), b"decoy");
    assert_eq!(
        std::fs::metadata(&pinned_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444,
        "the recovery restores the prior mode"
    );
}

// The held parent's `ENOENT` is authoritative (upstream: syscall.c:4416-4433
// held_dfd_for): a missing leaf under the held parent is answered by the one
// `*at` call against the held dirfd, never by re-resolving the parent. The
// held `a/b` is renamed away and a fresh `a/b` holding the leaf takes its
// place; a re-resolve would find that leaf, the held answer does not.
#[test]
fn missing_leaf_under_a_held_parent_is_not_re_resolved() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    std::fs::write(root.join("a/b/present"), b"x").expect("present");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    lstat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("a/b/present"),
        &root.join("a/b/present"),
    )
    .expect("present leaf primes the held a/b");

    std::fs::rename(root.join("a/b"), root.join("a/held")).expect("move held a/b aside");
    std::fs::create_dir(root.join("a/b")).expect("fresh a/b");
    std::fs::write(root.join("a/b/missing"), b"y").expect("leaf only in the fresh a/b");

    let err = lstat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        Path::new("a/b/missing"),
        &root.join("a/b/missing"),
    )
    .expect_err("the held parent answers ENOENT");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

/// A leaf below 1024 parents is refused before any syscall, as upstream's
/// secure walk refuses it; one parent fewer reaches the filesystem and gets
/// the ordinary missing-entry answer. The parents need not exist, so the
/// refusal is the ceiling's alone - a walk that tried them would say ENOENT.
///
/// upstream: syscall.c:3478-3484 `ds_push()`
#[test]
fn a_leaf_below_1024_parents_is_refused_with_enomem() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let below = |parents: usize| -> std::path::PathBuf {
        std::iter::repeat_n("d", parents).chain(["f"]).collect()
    };

    let walkable = below(crate::walk_depth::SECURE_WALK_MAX_DEPTH - 1);
    let err =
        lstat_via_sandbox_or_fallback(Some(&sandbox), &root, &walkable, &root.join(&walkable))
            .expect_err("missing parents");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");

    let too_deep = below(crate::walk_depth::SECURE_WALK_MAX_DEPTH);
    for follow in [false, true] {
        let full = root.join(&too_deep);
        let err = if follow {
            stat_via_sandbox_or_fallback(Some(&sandbox), &root, &too_deep, &full)
        } else {
            lstat_via_sandbox_or_fallback(Some(&sandbox), &root, &too_deep, &full)
        }
        .expect_err("past the ceiling");
        assert_eq!(
            err.raw_os_error(),
            Some(libc::ENOMEM),
            "follow={follow}: {err}"
        );
    }
    let err = mkdirat_via_sandbox_or_fallback(
        Some(&sandbox),
        &root,
        &too_deep,
        &root.join(&too_deep),
        0o700,
    )
    .expect_err("past the ceiling");
    assert_eq!(err.raw_os_error(), Some(libc::ENOMEM), "mkdir: {err}");
}

/// The sandbox-anchored in-place create uses upstream's 0600 too, so the
/// anchored and path arms leave the same mode on a fresh target.
///
/// upstream: receiver.c:1365-1370 - `O_WRONLY|O_CREAT, 0600`.
#[test]
fn inplace_create_beneath_the_sandbox_is_owner_only() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let full = root.join("fresh");

    drop(
        open_inplace_output_via_sandbox_or_fallback(
            Some(&sandbox),
            &root,
            std::path::Path::new("fresh"),
            &full,
            false,
        )
        .expect("created beneath the sandbox"),
    );

    assert_eq!(
        std::fs::metadata(&full).unwrap().permissions().mode() & 0o7777,
        test_support::umask_masked(0o600)
    );
}

// linkat_via_sandbox_or_fallback tests

fn inode(path: &Path) -> u64 {
    std::fs::symlink_metadata(path).expect("stat").ino()
}

#[test]
fn linkat_via_sandbox_links_at_the_root_and_in_a_nested_directory() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("a")).expect("mkdir a");
    std::fs::create_dir(root.join("b")).expect("mkdir b");
    let leader = root.join("a/leader");
    std::fs::write(&leader, b"x").expect("write leader");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    for name in ["b/one", "b/two", "top"] {
        linkat_via_sandbox_or_fallback(
            Some(&sandbox),
            &leader,
            &root,
            Path::new(name),
            &root.join(name),
        )
        .unwrap_or_else(|e| panic!("link {name}: {e}"));
        assert_eq!(inode(&root.join(name)), inode(&leader), "{name}");
    }
}

/// The leader is looked up beneath the pinned root, not by walking the
/// destination's absolute path again: after the path is re-pointed at
/// another directory, the link is still made from the leader in the pinned
/// one, beside it.
#[test]
fn linkat_via_sandbox_finds_the_leader_beneath_the_pinned_root() {
    let (_keep, base) = test_support::create_canonical_tempdir();
    let dest = base.join("dest");
    std::fs::create_dir_all(dest.join("sub")).expect("mkdir dest/sub");
    std::fs::write(dest.join("leader"), b"x").expect("write leader");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");

    let pinned = base.join("pinned");
    std::fs::rename(&dest, &pinned).expect("move the pinned directory aside");
    std::fs::create_dir_all(dest.join("sub")).expect("a different directory at the path");

    linkat_via_sandbox_or_fallback(
        Some(&sandbox),
        &dest.join("leader"),
        &dest,
        Path::new("sub/new"),
        &dest.join("sub/new"),
    )
    .expect("the leader is found beneath the pinned root");
    assert_eq!(
        inode(&pinned.join("sub/new")),
        inode(&pinned.join("leader"))
    );
    assert!(
        !dest.join("sub/new").exists(),
        "nothing lands at the re-pointed path"
    );
}

#[test]
fn linkat_via_sandbox_links_a_leader_outside_the_destination() {
    let (_keep, base) = test_support::create_canonical_tempdir();
    let dest = base.join("dest");
    std::fs::create_dir_all(dest.join("sub")).expect("mkdir dest/sub");
    let leader = base.join("elsewhere");
    std::fs::write(&leader, b"x").expect("write leader");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");

    linkat_via_sandbox_or_fallback(
        Some(&sandbox),
        &leader,
        &dest,
        Path::new("sub/new"),
        &dest.join("sub/new"),
    )
    .expect("link from outside the destination");
    assert_eq!(inode(&dest.join("sub/new")), inode(&leader));
}

/// A refusal through the held parent is reported as the kernel gave it, and
/// the directory stays usable for the next name.
#[test]
fn linkat_via_sandbox_reports_an_existing_name_and_carries_on() {
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir(root.join("d")).expect("mkdir d");
    let leader = root.join("d/leader");
    std::fs::write(&leader, b"x").expect("write leader");
    std::fs::write(root.join("d/taken"), b"other").expect("write taken");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");
    let link = |name: &str| {
        linkat_via_sandbox_or_fallback(
            Some(&sandbox),
            &leader,
            &root,
            Path::new(name),
            &root.join(name),
        )
    };

    link("d/first").expect("first link");
    let err = link("d/taken").expect_err("an existing name is refused");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(root.join("d/taken")).expect("read"), b"other");
    link("d/second").expect("the directory is still usable");
    assert_eq!(inode(&root.join("d/second")), inode(&leader));
}

/// A held parent is a descriptor on the directory it was opened on, so it
/// names that inode whatever its old path names later. After the directory
/// is renamed away and a symlink to a directory outside the destination is
/// put in its place, the next link through the same relative path still
/// lands in the original directory: nothing is created through the symlink.
#[test]
fn linkat_via_sandbox_held_parent_is_not_redirected_by_a_symlink_swap() {
    let (_keep, base) = test_support::create_canonical_tempdir();
    let dest = base.join("dest");
    let outside = base.join("outside");
    std::fs::create_dir_all(dest.join("d")).expect("mkdir dest/d");
    std::fs::create_dir(&outside).expect("mkdir outside");
    let leader = dest.join("leader");
    std::fs::write(&leader, b"x").expect("write leader");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");
    let link = |name: &str| {
        linkat_via_sandbox_or_fallback(
            Some(&sandbox),
            &leader,
            &dest,
            Path::new(name),
            &dest.join(name),
        )
    };

    link("d/first").expect("first link, which holds the parent");
    std::fs::rename(dest.join("d"), dest.join("moved")).expect("rename the parent away");
    symlink(&outside, dest.join("d")).expect("symlink in its place");

    link("d/second").expect("the held directory still takes the link");
    assert_eq!(
        inode(&dest.join("moved/second")),
        inode(&leader),
        "the link lands in the directory the descriptor pins"
    );
    assert_eq!(
        std::fs::read_dir(&outside).expect("read outside").count(),
        0,
        "nothing is created outside the destination"
    );
}

/// Without `openat2` a nested name is still created, renamed and removed
/// beneath the pinned destination: a parent swapped for a symlink out of it
/// is refused, and one that is a real directory works.
///
/// WHY: a kernel before 5.6, or a seccomp filter, must cost the kernel's own
/// resolver only, not the confinement: a removal that went by the plain path
/// deleted the outside file (#9493).
///
/// upstream: syscall.c:3506-3580 `ds_descend()`
#[cfg(target_os = "linux")]
#[test]
fn nested_names_stay_beneath_the_destination_without_openat2() {
    struct Unpin;
    impl Drop for Unpin {
        fn drop(&mut self) {
            crate::confinement::clear_destination_root();
        }
    }

    crate::linux_capabilities::pretend_openat2_is_missing();
    let (_keep, root) = test_support::create_canonical_tempdir();
    let (dest, outside) = (root.join("dest"), root.join("outside"));
    std::fs::create_dir_all(dest.join("d/m")).expect("mkdir dest");
    std::fs::create_dir(&outside).expect("mkdir outside");
    let anchor = std::fs::File::open(&dest).expect("open dest");
    crate::confinement::pin_destination_root(&dest, anchor.into()).expect("pin dest");
    let _unpin = Unpin;
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");
    let create = |rel: &str| {
        create_new_via_sandbox_or_fallback(
            Some(&sandbox),
            &dest,
            Path::new(rel),
            &dest.join(rel),
            0o600,
        )
    };
    let rename = |from: &str, to: &str| {
        renameat_via_sandbox_or_fallback(
            Some(&sandbox),
            &dest,
            Path::new(from),
            &dest.join(from),
            &dest,
            Path::new(to),
            &dest.join(to),
            true,
        )
    };
    let unlink = |rel: &str| {
        unlink_via_sandbox_or_fallback(
            Some(&sandbox),
            &dest,
            Path::new(rel),
            &dest.join(rel),
            UnlinkFlags::File,
        )
    };

    create("d/m/temp").expect("create in a real directory");
    rename("d/m/temp", "d/m/name").expect("rename in a real directory");
    unlink("d/m/name").expect("unlink in a real directory");
    create("d/temp").expect("the file to move");

    std::fs::rename(dest.join("d/m"), root.join("moved")).expect("move aside");
    symlink(&outside, dest.join("d/m")).expect("plant");
    std::fs::write(outside.join("kept"), b"kept").expect("bait");

    for (what, refused) in [
        ("create", create("d/m/temp").map(drop)),
        ("rename", rename("d/temp", "d/m/name")),
        ("unlink", unlink("d/m/kept")),
    ] {
        let error = refused.expect_err(what);
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{what}: {error}");
    }
    let left: Vec<_> = std::fs::read_dir(&outside)
        .expect("read outside")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, ["kept"]);
}

/// The other operations on a nested name give the same answer without
/// `openat2`: a new directory, symlink, FIFO, socket or hard link, a stat, and the
/// removal of a directory, none of which may leave the destination.
///
/// WHY: each has its own path-based fallback, and one that is still reached
/// follows the planted symlink with exit 0.
#[cfg(target_os = "linux")]
#[test]
fn no_nested_operation_follows_an_escaping_parent_without_openat2() {
    crate::linux_capabilities::pretend_openat2_is_missing();
    let (_keep, root) = test_support::create_canonical_tempdir();
    let (dest, outside) = (root.join("dest"), root.join("outside"));
    std::fs::create_dir_all(dest.join("d")).expect("mkdir dest");
    std::fs::create_dir_all(outside.join("kept")).expect("mkdir outside");
    std::fs::write(dest.join("leader"), b"x").expect("leader");
    symlink(&outside, dest.join("d/m")).expect("plant");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");
    let sandbox = Some(&sandbox);
    let (new, new_path) = (Path::new("d/m/new"), dest.join("d/m/new"));
    let (kept, kept_path) = (Path::new("d/m/kept"), dest.join("d/m/kept"));

    for (what, refused) in [
        (
            "mkdir",
            mkdirat_via_sandbox_or_fallback(sandbox, &dest, new, &new_path, 0o755),
        ),
        (
            "symlink",
            symlinkat_via_sandbox_or_fallback(sandbox, &dest, new, &new_path, Path::new("t")),
        ),
        (
            "mkfifo",
            mknodat_via_sandbox_or_fallback(sandbox, &dest, new, &new_path, fifo_mode(), 0, false),
        ),
        (
            "socket",
            mknodat_via_sandbox_or_fallback(
                sandbox,
                &dest,
                new,
                &new_path,
                socket_mode(),
                0,
                false,
            ),
        ),
        (
            "link",
            linkat_via_sandbox_or_fallback(sandbox, &dest.join("leader"), &dest, new, &new_path),
        ),
        (
            "lstat",
            lstat_via_sandbox_or_fallback(sandbox, &dest, kept, &kept_path).map(drop),
        ),
        (
            "rmdir",
            unlink_via_sandbox_or_fallback(sandbox, &dest, kept, &kept_path, UnlinkFlags::Dir),
        ),
    ] {
        let error = refused.expect_err(what);
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{what}: {error}");
    }
    let left: Vec<_> = std::fs::read_dir(&outside)
        .expect("read outside")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, ["kept"]);
}

/// The walk that stands in for `openat2` still follows a symlink that stays
/// inside the destination, as rsync 3.5.2 does (syscall.c:3506-3580).
#[cfg(target_os = "linux")]
#[test]
fn a_nested_name_behind_an_inner_symlink_works_without_openat2() {
    crate::linux_capabilities::pretend_openat2_is_missing();
    let (_keep, root) = test_support::create_canonical_tempdir();
    std::fs::create_dir_all(root.join("a/b")).expect("mkdir a/b");
    symlink("b", root.join("a/blink")).expect("inner symlink");
    let sandbox = DirSandbox::open_root(&root).expect("sandbox");

    let rel = Path::new("a/blink/new");
    mkdirat_via_sandbox_or_fallback(Some(&sandbox), &root, rel, &root.join(rel), 0o755)
        .expect("mkdir through the inner symlink");

    assert!(root.join("a/b/new").is_dir());
}

/// A `--fake-super` file is created with a plain open, so the open itself must
/// not follow a symlink out of the sandbox, not even the user's own.
///
/// upstream: syscall.c:1408-1454 do_symlink_at()
#[test]
fn openat_via_sandbox_stays_below_the_sandbox_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).expect("canonicalize");
    let (dest, outside) = (base.join("dst"), base.join("out"));
    std::fs::create_dir_all(dest.join("real")).expect("create dst");
    std::fs::create_dir(&outside).expect("create out");
    std::fs::write(outside.join("e"), "kept").expect("outside file");
    std::os::unix::fs::symlink("../out", dest.join("leaves")).expect("leaving link");
    std::os::unix::fs::symlink("real", dest.join("stays")).expect("inner link");
    let sandbox = DirSandbox::open_root(&dest).expect("sandbox");
    let create = |relative: &str| {
        openat_via_sandbox_or_fallback(
            Some(&sandbox),
            &dest,
            Path::new(relative),
            &dest.join(relative),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
            0o600,
        )
    };

    for relative in ["leaves/e", "leaves/new"] {
        let error = create(relative).expect_err("the link leaves the root");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{relative}");
    }
    assert_eq!(std::fs::read(outside.join("e")).expect("outside"), b"kept");
    assert!(!outside.join("new").exists());
    create("stays/new").expect("a link that stays inside is followed");
    assert!(dest.join("real/new").is_file());
}
