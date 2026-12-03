use super::apply::apply_acls_from_cache;
use super::default_perms::default_perms_for_dir;
use super::error::is_unsupported_error;
use super::perms::rsync_perms_to_exacl;
use super::reconstruct::{reconstruct_acl, rsync_acl_to_entries};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use super::reset::clear_default_acl;
use super::reset::reset_acl_from_mode;
use super::sync::{sync_acls, sync_acls_via_fake_super};

use exacl::{AclEntryKind, Perm};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use exacl::{AclOption, setfacl};
use protocol::acl::{AclCache, RsyncAcl};
use std::fs::File;

#[test]
fn sync_acls_skips_when_not_following_symlinks() {
    let dir = test_support::create_tempdir();
    let source = dir.path().join("src");
    let destination = dir.path().join("dst");
    File::create(&source).expect("create src");
    File::create(&destination).expect("create dst");

    let result = sync_acls(&source, &destination, false);
    assert!(result.is_ok());
}

#[test]
fn sync_acls_copies_between_regular_files() {
    let dir = test_support::create_tempdir();
    let source = dir.path().join("src");
    let destination = dir.path().join("dst");
    File::create(&source).expect("create src");
    File::create(&destination).expect("create dst");

    let result = sync_acls(&source, &destination, true);
    assert!(result.is_ok());
}

#[test]
fn sync_acls_works_with_directories() {
    let dir = test_support::create_tempdir();
    let source = dir.path().join("src_dir");
    let destination = dir.path().join("dst_dir");
    std::fs::create_dir(&source).expect("create src_dir");
    std::fs::create_dir(&destination).expect("create dst_dir");

    let result = sync_acls(&source, &destination, true);
    assert!(result.is_ok());
}

#[test]
fn sync_acls_via_fake_super_skips_when_not_following_symlinks() {
    let dir = test_support::create_tempdir();
    let source = dir.path().join("src");
    let destination = dir.path().join("dst");
    File::create(&source).expect("create src");
    File::create(&destination).expect("create dst");

    let result = sync_acls_via_fake_super(&source, &destination, false, true);
    assert!(result.is_ok());
}

// upstream: acls.c:599-607 - a local `--fake-super` copy runs its sender under
// am_root < 0 too, so it sends the source's `%aacl` stash and never the real
// filesystem ACL. A real named entry therefore reaches the destination neither
// as a stash nor as a real ACL, while a stashed one is carried over.
#[cfg(feature = "xattr")]
#[test]
fn sync_acls_via_fake_super_carries_the_stash_not_the_real_acl() {
    use crate::fake_super::{FAKE_SUPER_ACCESS_ACL_XATTR, load_fake_super_acl};

    let dir = test_support::create_tempdir();
    let source = dir.path().join("src");
    let destination = dir.path().join("dst");
    File::create(&source).expect("create src");
    File::create(&destination).expect("create dst");

    // Skip on filesystems without user xattr support (matches other
    // fake-super tests in this crate).
    if load_fake_super_acl(&source, true).is_err() {
        return;
    }

    let entries = vec![exacl::AclEntry::allow_user(
        "1000",
        Perm::READ | Perm::WRITE,
        None,
    )];
    if exacl::setfacl(&[&source], &entries, None).is_err() {
        return;
    }

    sync_acls_via_fake_super(&source, &destination, true, true).expect("sync");
    assert_eq!(
        load_fake_super_acl(&destination, true).expect("load"),
        None,
        "the real named entry must not be stashed"
    );
    let real_acl = exacl::getfacl(&destination, None).unwrap_or_default();
    assert!(
        !real_acl
            .iter()
            .any(|e| e.kind == AclEntryKind::User && e.name == "1000"),
        "fake-super must not apply a real ACL to the destination"
    );

    // A stash on the source is what travels.
    let stash: [u8; 24] = [
        0x80, 0, 0, 0, 0x80, 0, 0, 0, 0x04, 0, 0, 0, 0x80, 0, 0, 0, 0xfe, 0xff, 0, 0, 0x04, 0, 0,
        0x80,
    ];
    if xattr::set(&source, FAKE_SUPER_ACCESS_ACL_XATTR, &stash).is_err() {
        return;
    }
    sync_acls_via_fake_super(&source, &destination, true, true).expect("sync");
    let stashed = load_fake_super_acl(&destination, true)
        .expect("load")
        .expect("the source stash is carried");
    assert!(!stashed.names.is_empty());
}

// upstream: pipe.c:144-149 local_child() appends `-M--fake-super` to the
// forked receiver's argv only, so the sender reads the source's real ACL
// (acls.c:609-631) and the receiver stashes it in `%aacl` (acls.c:933-971).
// MEASURED: the 3.5.1 testsuite's fake-super-acl-xattr leg 1, a local
// `-rA -M--fake-super`, needs `%aacl` on the destination.
#[cfg(feature = "xattr")]
#[test]
fn a_receiver_only_fake_super_stashes_the_real_source_acl() {
    use crate::fake_super::load_fake_super_acl;

    let dir = test_support::create_tempdir();
    let source = dir.path().join("src");
    let destination = dir.path().join("dst");
    File::create(&source).expect("create src");
    File::create(&destination).expect("create dst");
    if load_fake_super_acl(&source, true).is_err() {
        return;
    }
    let entries = vec![
        exacl::AclEntry::allow_user("", Perm::READ | Perm::WRITE, None),
        exacl::AclEntry::allow_user("1000", Perm::READ | Perm::WRITE, None),
        exacl::AclEntry::allow_group("", Perm::READ, None),
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        exacl::AclEntry::allow_mask(Perm::READ | Perm::WRITE, None),
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        exacl::AclEntry::allow_other(Perm::empty(), None),
    ];
    if exacl::setfacl(&[&source], &entries, None).is_err() {
        return;
    }

    sync_acls_via_fake_super(&source, &destination, true, false).expect("sync");
    let stashed = load_fake_super_acl(&destination, true)
        .expect("load")
        .expect("the real named entry is stashed");
    assert!(!stashed.names.is_empty());
}

#[test]
fn reset_acl_from_mode_works() {
    let dir = test_support::create_tempdir();
    let file = dir.path().join("test");
    File::create(&file).expect("create file");

    let result = reset_acl_from_mode(&file);
    assert!(result.is_ok());
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn clear_default_acl_works_on_directory() {
    let dir = test_support::create_tempdir();
    let subdir = dir.path().join("subdir");
    std::fs::create_dir(&subdir).expect("create subdir");

    let result = clear_default_acl(&subdir);
    assert!(result.is_ok());
}

#[test]
fn is_unsupported_error_detects_common_messages() {
    let patterns = [
        "operation not supported",
        "Invalid argument",
        "No data available",
    ];

    for pattern in patterns {
        let err = std::io::Error::other(pattern);
        assert!(
            is_unsupported_error(&err),
            "should detect '{pattern}' as unsupported"
        );
    }
}

#[cfg(unix)]
#[test]
fn is_unsupported_error_detects_os_error_codes() {
    // upstream: lib/sysacls.c:2922-2944 - no_acl_syscall_error swallows
    // ENOSYS, ENOTSUP, EINVAL; ENOENT only on macOS.
    let codes = [
        fast_io::errno::ENOTSUP,
        fast_io::errno::ENOSYS,
        fast_io::errno::EINVAL,
        fast_io::errno::ENODATA,
    ];

    for code in codes {
        let err = std::io::Error::from_raw_os_error(code);
        assert!(
            is_unsupported_error(&err),
            "should detect OS error code {code} as unsupported"
        );
    }
}

#[cfg(unix)]
#[test]
fn is_unsupported_error_surfaces_eperm() {
    // upstream: acls.c:1352-1355 - EPERM from sys_acl_set_file surfaces via
    // rsyserr(FERROR_XFER, ...) rather than being swallowed. Without this,
    // a non-root receiver carrying an unmappable UID in a named ACL entry
    // would silently drop the entire ACL apply.
    let err = std::io::Error::from_raw_os_error(fast_io::errno::EPERM);
    assert!(
        !is_unsupported_error(&err),
        "EPERM must propagate to caller as a real ACL apply failure"
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn is_unsupported_error_surfaces_enoent_on_linux_freebsd() {
    // upstream: lib/sysacls.c:2924-2927 - the ENOENT swallow is macOS-only.
    let err = std::io::Error::from_raw_os_error(fast_io::errno::ENOENT);
    assert!(
        !is_unsupported_error(&err),
        "ENOENT must propagate on Linux/FreeBSD (macOS-only quirk upstream)"
    );
}

#[test]
fn rsync_perms_to_exacl_all_bits() {
    assert_eq!(rsync_perms_to_exacl(0x00), Perm::empty());
    assert_eq!(rsync_perms_to_exacl(0x01), Perm::EXECUTE);
    assert_eq!(rsync_perms_to_exacl(0x02), Perm::WRITE);
    assert_eq!(rsync_perms_to_exacl(0x04), Perm::READ);
    assert_eq!(
        rsync_perms_to_exacl(0x07),
        Perm::READ | Perm::WRITE | Perm::EXECUTE
    );
    assert_eq!(rsync_perms_to_exacl(0x05), Perm::READ | Perm::EXECUTE);
}

#[test]
fn rsync_acl_to_entries_empty_acl() {
    let acl = RsyncAcl::new();
    let entries = rsync_acl_to_entries(&acl, None);
    assert!(entries.is_empty());
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn rsync_acl_to_entries_base_entries() {
    let acl = RsyncAcl::from_mode(0o754);
    let entries = rsync_acl_to_entries(&acl, None);

    // user_obj(rwx) + group_obj(r-x) + other_obj(r--)
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].kind, AclEntryKind::User);
    assert_eq!(entries[0].name, "");
    assert_eq!(entries[0].perms, Perm::READ | Perm::WRITE | Perm::EXECUTE);
    assert_eq!(entries[1].kind, AclEntryKind::Group);
    assert_eq!(entries[1].name, "");
    assert_eq!(entries[1].perms, Perm::READ | Perm::EXECUTE);
    assert_eq!(entries[2].kind, AclEntryKind::Other);
    assert_eq!(entries[2].name, "");
    assert_eq!(entries[2].perms, Perm::READ);
}

#[test]
fn rsync_acl_to_entries_named_user_and_group() {
    use protocol::acl::IdAccess;

    let mut acl = RsyncAcl::from_mode(0o755);
    acl.names.push(IdAccess::user(1000, 0x07));
    acl.names.push(IdAccess::group(100, 0x05));

    let entries = rsync_acl_to_entries(&acl, None);

    // Find named entries (skip base entries on Linux/FreeBSD)
    let named: Vec<_> = entries.iter().filter(|e| !e.name.is_empty()).collect();
    assert_eq!(named.len(), 2);
    assert_eq!(named[0].kind, AclEntryKind::User);
    assert_eq!(named[0].name, "1000");
    assert_eq!(named[0].perms, Perm::READ | Perm::WRITE | Perm::EXECUTE);
    assert_eq!(named[1].kind, AclEntryKind::Group);
    assert_eq!(named[1].name, "100");
    assert_eq!(named[1].perms, Perm::READ | Perm::EXECUTE);
}

#[test]
fn reconstruct_access_acl_preserves_full_mask_over_narrower_named_entry() {
    // Regression: the receiver narrowed the ACL mask to a named entry's perms
    // instead of the transmitted (mode-derived) mask, silently downgrading
    // group access (exit 0, no error).
    //
    // Fixture (mirrors the interop repro): source mode 0o664 with
    // `user:root:r--`, `group::rw-`, `mask::rw-`. The sender strips the mask and
    // group_obj because both equal the mode's group bits (rw-), so the received
    // wire ACL carries only the named user (r--) with mask/base entries unset.
    // reconstruct_acl() must restore the mask from the mode group bits
    // ((0o664 >> 3) & 7 = 0o6 = rw-), NOT collapse it to the named user's r--.
    // upstream: acls.c:1000-1006 recv_rsync_acl(type=ACCESS).
    use protocol::acl::{IdAccess, NO_ENTRY};

    let mut wire = RsyncAcl::new();
    // Named user root with r-- only. Its access bits (0x04) are what the buggy
    // decode collapsed the mask onto.
    wire.names.push(IdAccess::user(0, 0x04));
    // Everything else arrives stripped (inferred from the mode).
    assert_eq!(wire.mask_obj, NO_ENTRY);

    let reconstructed = reconstruct_acl(&wire, Some(0o664));

    // The mask must equal the transmitted union mask rw- (0x06), pinned by
    // value - proving it is not narrowed to the named user's r-- (0x04).
    assert_eq!(
        reconstructed.mask_obj, 0x06,
        "mask must be restored from mode group bits (rw-), not the named entry (r--)"
    );
    assert_eq!(
        reconstructed.group_obj, 0x06,
        "group_obj rw- reconstructed from mode"
    );
    assert_eq!(reconstructed.user_obj, 0x06);
    assert_eq!(reconstructed.other_obj, 0x04);
}

#[test]
fn reconstruct_access_acl_keeps_explicit_transmitted_mask_verbatim() {
    // When the mask is not strippable (it differs from the mode group bits) the
    // sender transmits it explicitly and reconstruct_acl() must leave it
    // untouched rather than recomputing from the mode. Mask r-x (0x05), mode
    // group bits rw- (0x06): the two differ, so a recompute would corrupt it.
    use protocol::acl::IdAccess;

    let mut wire = RsyncAcl::new();
    wire.names.push(IdAccess::user(0, 0x04));
    wire.mask_obj = 0x05; // explicit r-x on the wire

    let reconstructed = reconstruct_acl(&wire, Some(0o664));
    assert_eq!(
        reconstructed.mask_obj, 0x05,
        "an explicitly transmitted mask is preserved verbatim"
    );
}

#[test]
fn rsync_acl_to_entries_remaps_named_ids_via_id_map() {
    // WHY: on a cross-host `-A` transfer the sender ships the ACL entry's own
    // namespace uid/gid (1000). Without the id-list remap the ACL would land on
    // whatever principal owns 1000 on the receiver. The AclIdMapper (built from
    // the received uid/gid id-lists) must convert 1000 -> 2000, exactly as
    // upstream match_acl_ids()/match_uid() do for file owners.
    // upstream: acls.c:1438-1441, uidlist.c:485-486.
    use crate::AclIdMapper;
    use protocol::acl::IdAccess;
    use std::collections::HashMap;

    let mut uid = HashMap::new();
    uid.insert(1000u32, 2000u32);
    let mut gid = HashMap::new();
    gid.insert(1000u32, 3000u32);

    #[cfg(unix)]
    let mapper = AclIdMapper::new(uid, gid, None, None, false);
    #[cfg(not(unix))]
    let mapper = AclIdMapper::new(uid, gid, false);

    let mut acl = RsyncAcl::from_mode(0o755);
    // No wire name: the non-inc_recurse path relies entirely on the id-list.
    acl.names.push(IdAccess::user(1000, 0x07));
    acl.names.push(IdAccess::group(1000, 0x05));

    let entries = rsync_acl_to_entries(&acl, Some(&mapper));
    let named: Vec<_> = entries.iter().filter(|e| !e.name.is_empty()).collect();
    assert_eq!(named.len(), 2);
    assert_eq!(named[0].kind, AclEntryKind::User);
    assert_eq!(
        named[0].name, "2000",
        "named user id must be remapped through the id-list (1000 -> 2000)"
    );
    assert_eq!(named[1].kind, AclEntryKind::Group);
    assert_eq!(
        named[1].name, "3000",
        "named group id must be remapped through the id-list (1000 -> 3000)"
    );
}

#[test]
fn rsync_acl_to_entries_id_map_numeric_ids_passthrough() {
    // WHY: with --numeric-ids upstream exchanges no id-list and applies ids
    // verbatim (recv_id_list guard `numeric_ids <= 0`). The mapper must be a
    // no-op even when a stale table is present.
    use crate::AclIdMapper;
    use protocol::acl::IdAccess;
    use std::collections::HashMap;

    let mut uid = HashMap::new();
    uid.insert(1000u32, 2000u32);

    #[cfg(unix)]
    let mapper = AclIdMapper::new(uid, HashMap::new(), None, None, true);
    #[cfg(not(unix))]
    let mapper = AclIdMapper::new(uid, HashMap::new(), true);

    let mut acl = RsyncAcl::from_mode(0o755);
    acl.names.push(IdAccess::user(1000, 0x07));

    let entries = rsync_acl_to_entries(&acl, Some(&mapper));
    let named: Vec<_> = entries.iter().filter(|e| !e.name.is_empty()).collect();
    assert_eq!(named.len(), 1);
    assert_eq!(
        named[0].name, "1000",
        "numeric-ids must keep the raw wire id (no remap)"
    );
}

#[cfg(unix)]
#[test]
fn rsync_acl_to_entries_preserves_unmappable_named_user() {
    // upstream: uidlist.c:282 - recv_add_id falls back to id2 = id when
    // user_to_uid(name, ...) fails, and acls.c:405-408 hands that raw id to
    // sys_acl_set_info(). The entry must reach setfacl, not be dropped.
    use protocol::acl::IdAccess;

    // Pick a UID that is overwhelmingly unlikely to exist locally.
    let unmappable_uid = 0x7FFF_FF42_u32;
    let unknown_name = b"oc_rsync_test_no_such_user_zzz".to_vec();

    let mut acl = RsyncAcl::from_mode(0o755);
    acl.names
        .push(IdAccess::user_with_name(unmappable_uid, 0x07, unknown_name));

    let entries = rsync_acl_to_entries(&acl, None);
    let named: Vec<_> = entries.iter().filter(|e| !e.name.is_empty()).collect();
    assert_eq!(
        named.len(),
        1,
        "named user with unresolvable wire name must not be dropped"
    );
    assert_eq!(named[0].kind, AclEntryKind::User);
    assert_eq!(
        named[0].name,
        unmappable_uid.to_string(),
        "unmappable wire UID must pass through verbatim (upstream id2 = id)"
    );
    assert_eq!(named[0].perms, Perm::READ | Perm::WRITE | Perm::EXECUTE);
}

#[cfg(unix)]
#[test]
fn rsync_acl_to_entries_remap_emits_own_debug() {
    // upstream: uidlist.c:287-291 - DEBUG_GTE(OWN, 2) emits
    // "uid %u(%s) maps to %u" / "gid %u(%s) maps to %u" for every
    // remap attempt, including the unmappable-id fallthrough.
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
    use protocol::acl::IdAccess;

    let mut cfg = VerbosityConfig::default();
    cfg.debug.own = 2;
    init(cfg);
    let _ = drain_events();

    let unmappable_uid = 0x7FFF_FF11_u32;
    let unmappable_gid = 0x7FFF_FF22_u32;

    let mut acl = RsyncAcl::from_mode(0o755);
    acl.names.push(IdAccess::user_with_name(
        unmappable_uid,
        0x07,
        b"oc_rsync_test_ghost_user".to_vec(),
    ));
    acl.names.push(IdAccess::group_with_name(
        unmappable_gid,
        0x05,
        b"oc_rsync_test_ghost_group".to_vec(),
    ));

    let _ = rsync_acl_to_entries(&acl, None);

    let messages: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Debug {
                flag: DebugFlag::Own,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    let expected_uid =
        format!("uid {unmappable_uid}(oc_rsync_test_ghost_user) maps to {unmappable_uid}");
    let expected_gid =
        format!("gid {unmappable_gid}(oc_rsync_test_ghost_group) maps to {unmappable_gid}");
    assert!(
        messages.iter().any(|m| m == &expected_uid),
        "missing UID remap emission {expected_uid:?}: {messages:?}"
    );
    assert!(
        messages.iter().any(|m| m == &expected_gid),
        "missing GID remap emission {expected_gid:?}: {messages:?}"
    );
}

#[test]
fn apply_acls_from_cache_skips_symlinks() {
    let dir = test_support::create_tempdir();
    let file = dir.path().join("test");
    File::create(&file).expect("create file");

    let cache = AclCache::new();
    let result = apply_acls_from_cache(&file, &cache, 0, None, false, None, None, None);
    assert!(result.is_ok());
}

#[test]
fn apply_acls_from_cache_applies_basic_acl() {
    let dir = test_support::create_tempdir();
    let file = dir.path().join("test");
    File::create(&file).expect("create file");

    let mut cache = AclCache::new();
    let acl = RsyncAcl::from_mode(0o644);
    let ndx = cache.store_access(acl);

    let result = apply_acls_from_cache(&file, &cache, ndx, None, true, Some(0o644), None, None);
    assert!(result.is_ok());
}

#[test]
fn apply_acls_from_cache_empty_acl_resets() {
    let dir = test_support::create_tempdir();
    let file = dir.path().join("test");
    File::create(&file).expect("create file");

    let mut cache = AclCache::new();
    let acl = RsyncAcl::new();
    let ndx = cache.store_access(acl);

    let result = apply_acls_from_cache(&file, &cache, ndx, None, true, Some(0o644), None, None);
    assert!(result.is_ok());
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn apply_acls_from_cache_directory_with_default() {
    let dir = test_support::create_tempdir();
    let subdir = dir.path().join("subdir");
    std::fs::create_dir(&subdir).expect("create subdir");

    let mut cache = AclCache::new();
    let access = RsyncAcl::from_mode(0o755);
    let default = RsyncAcl::from_mode(0o755);
    let access_ndx = cache.store_access(access);
    let default_ndx = cache.store_default(default);

    let result = apply_acls_from_cache(
        &subdir,
        &cache,
        access_ndx,
        Some(default_ndx),
        true,
        Some(0o755),
        None,
        None,
    );
    assert!(result.is_ok());
}

#[test]
fn apply_acls_from_cache_missing_index_is_noop() {
    let dir = test_support::create_tempdir();
    let file = dir.path().join("test");
    File::create(&file).expect("create file");

    let cache = AclCache::new();
    let result = apply_acls_from_cache(&file, &cache, 99, None, true, Some(0o644), None, None);
    assert!(result.is_ok());
}

#[test]
fn reconstruct_acl_masks_special_bits_from_mode() {
    // WHY: setuid/setgid/sticky are not representable in a POSIX ACL. When the
    // receiver rebuilds stripped base entries from the mode it must use only
    // the low 0o777 bits, so the special bits never leak into an ACL entry -
    // they are restored separately via chmod after the ACL is applied.
    // upstream: acls.c:1162 change_sacl_perms() returns
    // `(old_mode & ~ACCESSPERMS) | (mode & ACCESSPERMS)`.
    use protocol::acl::{IdAccess, NO_ENTRY};

    let mut wire = RsyncAcl::new();
    // A named entry forces the mask to be reconstructed from the mode too.
    wire.names.push(IdAccess::user(1000, 0x07));
    assert_eq!(wire.user_obj, NO_ENTRY);

    // 0o6755 carries setuid+setgid on top of 0o755; the reconstructed base
    // entries must be identical to plain 0o755.
    let plain = reconstruct_acl(&wire, Some(0o755));
    let setid = reconstruct_acl(&wire, Some(0o6755));

    assert_eq!(setid.user_obj, plain.user_obj);
    assert_eq!(setid.group_obj, plain.group_obj);
    assert_eq!(setid.other_obj, plain.other_obj);
    assert_eq!(setid.mask_obj, plain.mask_obj);
    // Pin the values so a regression that let a high bit bleed into rwx fails.
    assert_eq!(setid.user_obj, 0x07);
    assert_eq!(setid.group_obj, 0x05);
    assert_eq!(setid.other_obj, 0x05);
    assert_eq!(setid.mask_obj, 0x05);
}

#[test]
fn apply_acls_from_cache_preserves_setgid_and_sticky() {
    // WHY: applying a POSIX access ACL via setfacl re-derives the permission
    // bits from the ACL's base entries and clears setuid/setgid/sticky, which
    // are not representable in the ACL. Upstream restores them after set_acl
    // (acls.c:1087-1162, rsync.c:806-820). Dropping setgid silently downgrades a
    // setgid binary or directory - a metadata-fidelity and security regression.
    // This must hold for an ordinary (non-root) user.
    use protocol::acl::IdAccess;
    use std::os::unix::fs::PermissionsExt;

    let dir = test_support::create_tempdir();
    let file = dir.path().join("setgid_sticky");
    File::create(&file).expect("create file");

    // setgid + sticky on a user-owned file are settable without root.
    let mode = 0o3755u32;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode))
        .expect("chmod special bits");

    // Only assert survival of the bits the filesystem actually accepted, so the
    // test is robust across filesystems with differing special-bit support.
    let precondition = std::fs::metadata(&file).expect("stat").permissions().mode() & 0o7000;
    assert_ne!(
        precondition, 0,
        "filesystem must accept at least one special bit for this test to be meaningful"
    );

    // A named-user entry forces setfacl to write an extended ACL that
    // re-derives (and, on POSIX-ACL filesystems, clears) the special bits.
    let mut acl = RsyncAcl::from_mode(mode & 0o777);
    acl.names.push(IdAccess::user(0, 0x04));
    let mut cache = AclCache::new();
    let ndx = cache.store_access(acl);

    apply_acls_from_cache(&file, &cache, ndx, None, true, Some(mode), None, None)
        .expect("apply ACL from cache");

    let after = std::fs::metadata(&file).expect("stat").permissions().mode() & 0o7000;
    assert_eq!(
        after, precondition,
        "setuid/setgid/sticky must survive ACL application (upstream restores them)"
    );
}

#[test]
fn default_perms_for_dir_no_acl_returns_umask_default() {
    // No default ACL: upstream returns ACCESSPERMS & ~orig_umask without
    // emitting `DEBUG_GTE(ACL, 1)`.
    let dir = test_support::create_tempdir();
    let target = dir.path().join("no_default_acl");
    std::fs::create_dir(&target).expect("create dir");

    assert_eq!(default_perms_for_dir(&target, 0o022), 0o755);
    assert_eq!(default_perms_for_dir(&target, 0o077), 0o700);
    assert_eq!(default_perms_for_dir(&target, 0), 0o777);
}

#[test]
fn default_perms_for_dir_missing_dir_returns_umask_default() {
    // getfacl error path: upstream falls back to umask-derived default
    // and never emits. Verify the same here.
    let dir = test_support::create_tempdir();
    let missing = dir.path().join("nonexistent");

    assert_eq!(default_perms_for_dir(&missing, 0o022), 0o755);
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn default_perms_for_dir_emits_when_default_acl_present() {
    // upstream: acls.c:1500-1503 - DEBUG_GTE(ACL, 1) fires when the
    // directory's default ACL unpacked into a user_obj entry.
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};

    let dir = test_support::create_tempdir();
    let target = dir.path().join("with_default_acl");
    std::fs::create_dir(&target).expect("create dir");

    // Install a default ACL: user::rwx, group::r-x, other::r-x.
    let default_entries = vec![
        exacl::AclEntry::allow_user("", Perm::READ | Perm::WRITE | Perm::EXECUTE, None),
        exacl::AclEntry::allow_group("", Perm::READ | Perm::EXECUTE, None),
        exacl::AclEntry::allow_other(Perm::READ | Perm::EXECUTE, None),
    ];
    if setfacl(&[&target], &default_entries, Some(AclOption::DEFAULT_ACL)).is_err() {
        // Filesystem doesn't support default ACLs (e.g., tmpfs without acl mount).
        // Skip the emission assertion; this is the same fallback upstream takes.
        return;
    }

    let mut cfg = VerbosityConfig::default();
    cfg.debug.acl = 1;
    init(cfg);
    let _ = drain_events();

    let perms = default_perms_for_dir(&target, 0o022);
    assert_eq!(perms, 0o755);

    let messages: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Debug {
                flag: DebugFlag::Acl,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    let expected = format!(
        "got ACL-based default perms 755 for directory {}",
        target.display()
    );
    assert!(
        messages.iter().any(|m| m == &expected),
        "expected emission {expected:?}, got {messages:?}"
    );
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn default_perms_for_dir_no_emission_when_disabled() {
    // upstream: DEBUG_GTE(ACL, 1) is gated; level 0 suppresses the line
    // even when the default ACL unpacks successfully.
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};

    let dir = test_support::create_tempdir();
    let target = dir.path().join("with_default_acl_silent");
    std::fs::create_dir(&target).expect("create dir");

    let default_entries = vec![
        exacl::AclEntry::allow_user("", Perm::READ | Perm::WRITE | Perm::EXECUTE, None),
        exacl::AclEntry::allow_group("", Perm::READ, None),
        exacl::AclEntry::allow_other(Perm::empty(), None),
    ];
    if setfacl(&[&target], &default_entries, Some(AclOption::DEFAULT_ACL)).is_err() {
        return;
    }

    let mut cfg = VerbosityConfig::default();
    cfg.debug.acl = 0;
    init(cfg);
    let _ = drain_events();

    let _ = default_perms_for_dir(&target, 0o022);
    let messages: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Debug {
                flag: DebugFlag::Acl,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        messages.is_empty(),
        "ACL debug must be suppressed at level 0, got {messages:?}"
    );
}

/// A destination whose default ACL (`user::rwx,group::r-x,other::---`) gives
/// 0o750, pinned and then swapped for a symlink to a directory without one,
/// whose umask default under 0o022 would be 0o755. `None` when the filesystem
/// takes no default ACL.
#[cfg(target_os = "linux")]
fn pinned_default_acl_dir_swapped() -> Option<(tempfile::TempDir, std::path::PathBuf)> {
    let temp = test_support::create_tempdir();
    let base = std::fs::canonicalize(temp.path()).expect("canonicalize");
    let dest = base.join("dest");
    std::fs::create_dir(&dest).expect("mkdir dest");
    std::fs::create_dir(base.join("outside")).expect("mkdir outside");
    let default_entries = vec![
        exacl::AclEntry::allow_user("", Perm::READ | Perm::WRITE | Perm::EXECUTE, None),
        exacl::AclEntry::allow_group("", Perm::READ | Perm::EXECUTE, None),
        exacl::AclEntry::allow_other(Perm::empty(), None),
    ];
    if setfacl(&[&dest], &default_entries, Some(AclOption::DEFAULT_ACL)).is_err() {
        return None;
    }
    let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
    fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
    std::fs::rename(&dest, base.join("entered")).expect("move dest aside");
    std::os::unix::fs::symlink(base.join("outside"), &dest).expect("plant symlink");
    Some((temp, dest))
}

/// Clears the process-wide pin when a test ends, even on a failed assertion.
#[cfg(target_os = "linux")]
struct PinGuard;

#[cfg(target_os = "linux")]
impl Drop for PinGuard {
    fn drop(&mut self) {
        fast_io::confinement::clear_destination_root();
    }
}

/// The default ACL is read from the directory the receiver entered, as
/// upstream's cwd-relative `sys_acl_get_file()` reads it (acls.c:1464), not
/// from where a swapped-in symlink points.
#[cfg(target_os = "linux")]
#[test]
fn default_perms_for_dir_reads_the_pinned_directory_after_a_swap() {
    let Some((_temp, dest)) = pinned_default_acl_dir_swapped() else {
        return;
    };
    let _guard = PinGuard;

    assert_eq!(default_perms_for_dir(&dest, 0o022), 0o750);
}

/// Without a `/proc/self/fd` spelling of the pin, the default ACL is read
/// through a descriptor opened beneath the pin, as upstream's
/// `xacl_get_fd()` reads it (lib/acl.c:317-342), never replaced by the
/// umask default.
#[cfg(target_os = "linux")]
#[test]
fn default_acl_beneath_pin_reads_the_pinned_directory_after_a_swap() {
    let Some((_temp, dest)) = pinned_default_acl_dir_swapped() else {
        return;
    };
    let _guard = PinGuard;

    let object = super::default_perms::default_acl_beneath_pin(&dest).expect("read default ACL");

    assert_eq!(object.perms(), Some(0o750));
}

/// Diagnostic events of one kind emitted since the last drain.
#[cfg(target_os = "linux")]
fn drained_messages(want: fn(&logging::DiagnosticEvent) -> Option<String>) -> Vec<String> {
    logging::drain_events().iter().filter_map(want).collect()
}

/// Pins a fresh destination and returns it, its tempdir and the pin guard.
#[cfg(target_os = "linux")]
fn pinned_destination() -> (tempfile::TempDir, std::path::PathBuf, PinGuard) {
    let temp = test_support::create_tempdir();
    let dest = std::fs::canonicalize(temp.path())
        .expect("canonicalize")
        .join("dest");
    std::fs::create_dir(&dest).expect("mkdir dest");
    let anchor = fast_io::operator_open_destination(&dest).expect("walk dest");
    fast_io::confinement::pin_destination_root(&dest, anchor).expect("pin dest");
    (temp, dest, PinGuard)
}

/// An unreadable default ACL warns with upstream's text before the umask
/// default applies (acls.c:1483-1485), naming the directory as upstream's
/// `dn` - relative to the destination it entered (receiver.c:1201) - and
/// `ENOENT` outside a dry run is not one of the silent errnos.
#[cfg(target_os = "linux")]
#[test]
fn default_perms_for_dir_warns_when_the_default_acl_cannot_be_read() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, init};

    let (_temp, dest, _guard) = pinned_destination();
    std::fs::create_dir(dest.join("sub")).expect("mkdir sub");
    init(VerbosityConfig::default());
    let _ = logging::drain_events();

    assert_eq!(
        default_perms_for_dir(&dest.join("sub/missing"), 0o022),
        0o755
    );

    let warnings = drained_messages(|event| match event {
        DiagnosticEvent::Info {
            code: LogCode::Warning,
            message,
            ..
        } => Some(message.clone()),
        _ => None,
    });
    assert_eq!(
        warnings,
        vec![format!(
            "default_perms_for_dir: sys_acl_get_file(sub/missing, ACL_TYPE_DEFAULT): {}, falling back on umask",
            logging::strerror(fast_io::errno::ENOENT)
        )]
    );
}

/// `--debug=ACL` names the directory as upstream's `dn`: `.` for the
/// destination itself and its relative name below it (acls.c:1502-1503,
/// generator.c:1777).
#[cfg(target_os = "linux")]
#[test]
fn default_perms_trace_names_the_directory_relative_to_the_destination() {
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, init};

    let (_temp, dest, _guard) = pinned_destination();
    let sub = dest.join("sub");
    std::fs::create_dir(&sub).expect("mkdir sub");
    let default_entries = vec![
        exacl::AclEntry::allow_user("", Perm::READ | Perm::WRITE | Perm::EXECUTE, None),
        exacl::AclEntry::allow_group("", Perm::READ | Perm::EXECUTE, None),
        exacl::AclEntry::allow_other(Perm::empty(), None),
    ];
    if setfacl(
        &[&dest, &sub],
        &default_entries,
        Some(AclOption::DEFAULT_ACL),
    )
    .is_err()
    {
        return;
    }
    let mut cfg = VerbosityConfig::default();
    cfg.debug.acl = 1;
    init(cfg);
    let _ = logging::drain_events();

    assert_eq!(default_perms_for_dir(&dest, 0o022), 0o750);
    assert_eq!(default_perms_for_dir(&sub, 0o022), 0o750);

    let lines = drained_messages(|event| match event {
        DiagnosticEvent::Debug {
            flag: DebugFlag::Acl,
            message,
            ..
        } => Some(message.clone()),
        _ => None,
    });
    assert_eq!(
        lines,
        vec![
            "got ACL-based default perms 750 for directory .".to_owned(),
            "got ACL-based default perms 750 for directory sub".to_owned(),
        ]
    );
}

/// An exacl error keeps only its ErrorKind (failx.rs `path_err()`): the
/// kinds of ENOTSUP, ENOSYS and EINVAL stay silent like those errnos
/// (acls.c:1471-1477), and any other kind still warns.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn a_kind_only_default_acl_error_warns_unless_it_is_unsupported() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, init};
    use std::io::{Error, ErrorKind};

    let dir = test_support::create_tempdir();
    init(VerbosityConfig::default());
    let _ = logging::drain_events();

    for kind in [ErrorKind::Unsupported, ErrorKind::InvalidInput] {
        super::default_perms::warn_unreadable_default_acl(dir.path(), &Error::new(kind, "acl"));
    }
    super::default_perms::warn_unreadable_default_acl(
        dir.path(),
        &Error::new(ErrorKind::PermissionDenied, "acl"),
    );

    let warnings: Vec<String> = logging::drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                code: LogCode::Warning,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(
        warnings,
        vec![format!(
            "default_perms_for_dir: sys_acl_get_file({}, ACL_TYPE_DEFAULT): {}, falling back on umask",
            dir.path().display(),
            ErrorKind::PermissionDenied
        )]
    );
}

/// upstream: generator.c:1729-1733 and receiver.c:1201-1205 read the default
/// ACL when the entry's directory changes, not per file: 3 dirs x 50 children
/// cost 3 reads, where one read per child costs 150.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn default_perms_for_dir_reads_once_per_directory_not_per_file() {
    use super::default_perms::DEFAULT_ACL_READS;

    let dir = test_support::create_tempdir();
    let dirs: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|name| {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).expect("mkdir");
            path
        })
        .collect();
    let before = DEFAULT_ACL_READS.get();
    for parent in &dirs {
        for _ in 0..50 {
            let _ = default_perms_for_dir(parent, 0o022);
        }
    }
    assert_eq!(
        DEFAULT_ACL_READS.get() - before,
        dirs.len(),
        "the default ACL must be read once per directory, not once per file"
    );
}

/// The cached bits are the ones read for the directory's first child, even if
/// its default ACL changes before the next child - 3.5.2 reuses `dflt_perms`
/// until `dn` changes (generator.c:1729-1733), so it has the same window.
/// Another directory in between makes the next call read it afresh.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn default_perms_for_dir_reuses_the_bits_until_the_directory_changes() {
    fn set_default_acl(dir: &std::path::Path, other: Perm) {
        let entries = [
            exacl::AclEntry::allow_user("", Perm::READ | Perm::WRITE | Perm::EXECUTE, None),
            exacl::AclEntry::allow_group("", Perm::READ | Perm::EXECUTE, None),
            exacl::AclEntry::allow_other(other, None),
        ];
        if let Err(error) = setfacl(&[dir], &entries, Some(AclOption::DEFAULT_ACL)) {
            panic!(
                "cannot set a default ACL on {} ({error}); this test needs a \
                 filesystem with POSIX default ACLs, such as ext4",
                dir.display()
            );
        }
    }

    let dir = test_support::create_tempdir();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    std::fs::create_dir(&a).expect("mkdir a");
    std::fs::create_dir(&b).expect("mkdir b");

    set_default_acl(&a, Perm::empty());
    assert_eq!(default_perms_for_dir(&a, 0o022), 0o750, "first read of a");
    set_default_acl(&a, Perm::READ | Perm::EXECUTE);
    assert_eq!(
        default_perms_for_dir(&a, 0o022),
        0o750,
        "a second child of a reuses the bits read for the first"
    );
    let _ = default_perms_for_dir(&b, 0o022);
    assert_eq!(
        default_perms_for_dir(&a, 0o022),
        0o755,
        "returning to a after b reads a again"
    );
}

/// upstream keeps one last parent (generator.c:1398, :1731), not a map:
/// children of two directories in alternating order read the default ACL at
/// every switch, 20 reads for 10 rounds of a then b.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn default_perms_for_dir_rereads_when_two_directories_alternate() {
    use super::default_perms::DEFAULT_ACL_READS;

    let dir = test_support::create_tempdir();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    std::fs::create_dir(&a).expect("mkdir a");
    std::fs::create_dir(&b).expect("mkdir b");
    let before = DEFAULT_ACL_READS.get();
    for _ in 0..10 {
        let _ = default_perms_for_dir(&a, 0o022);
        let _ = default_perms_for_dir(&b, 0o022);
    }
    assert_eq!(
        DEFAULT_ACL_READS.get() - before,
        20,
        "one cached parent: every switch between a and b reads again"
    );
}
